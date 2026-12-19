//! Streaming publication of independent group blocks. Only the small sealed
//! trailer is needed to seek. Readers bind every block to its own descriptor
//! before decoding. The temporary file never crosses volumes.

use super::format::{self, word, Input, CHUNK, ROWS};
use super::{Group, Layout};
use crate::budget::{Reservation, MIB};
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use tempfile::NamedTempFile;

const DIRECTORY_LIMIT: usize = 4 * MIB;
const ENTRY: usize = 36 + 8 + 32;
pub(super) const MAX_RAW: usize = 12 * MIB;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Rows,
    Summary,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rows => "rows.pack",
            Self::Summary => "search.idx",
        }
    }

    fn header(self, layout: &Layout<'_>, rows: u64, end: u64) -> Vec<u8> {
        let mut bytes = match self {
            Self::Rows => Vec::from(*b"EXROWS\x01\n"),
            Self::Summary => Vec::from(*b"EXSRCH\x01\n"),
        };
        let key = match self {
            Self::Rows => layout.key,
            Self::Summary => layout.search_key(),
        };
        bytes.extend_from_slice(&key);
        bytes.extend_from_slice(&rows.to_le_bytes());
        bytes.extend_from_slice(&end.to_le_bytes());
        bytes
    }
}

pub(super) fn temporary(layout: &Layout<'_>) -> Result<NamedTempFile> {
    std::fs::create_dir_all(&layout.paths.primary)?;
    let parent = layout.paths.primary.canonicalize()?;
    Ok(tempfile::Builder::new()
        .suffix(".partial")
        .tempfile_in(parent)?)
}

pub(super) fn finish(
    file: NamedTempFile,
    name: &str,
    layout: &Layout<'_>,
    mut tick: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    tick(0)?;
    file.as_file().sync_all()?;
    let path = file.path().with_file_name(name);
    layout.source.validate_generation()?;
    tick(0)?;
    file.persist(path)?;
    Ok(())
}

pub(super) struct Writer {
    kind: Kind,
    file: NamedTempFile,
    dir: Vec<u8>,
    pub written: u64,
}

impl Writer {
    pub fn new(kind: Kind, layout: &Layout<'_>, rows: u64, end: u64) -> Result<Self> {
        Ok(Self {
            kind,
            file: temporary(layout)?,
            dir: kind.header(layout, rows, end),
            written: 0,
        })
    }

    /// Equal lengths mean raw storage. LZ4 is used only if strictly smaller.
    pub fn push(
        &mut self,
        group: Group,
        data: &[u8],
        raw_size: usize,
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            !data.is_empty() && data.len() <= raw_size && raw_size <= MAX_RAW,
            "Размер блока кеша"
        );
        ensure!(
            self.dir.len() + ENTRY + 36 <= DIRECTORY_LIMIT,
            "Слишком много групп"
        );
        for value in [group.first, group.start, group.end, group.bytes] {
            self.dir.extend_from_slice(&value.to_le_bytes());
        }
        word(&mut self.dir, group.count);
        word(&mut self.dir, data.len());
        word(&mut self.dir, raw_size);
        let mut hash = blake3::Hasher::new();
        for piece in data.chunks(CHUNK) {
            tick(0)?;
            hash.update(piece);
            self.file.write_all(piece)?;
            tick(piece.len())?;
        }
        self.written += data.len() as u64;
        self.dir.extend_from_slice(hash.finalize().as_bytes());
        Ok(())
    }

    pub fn publish(
        mut self,
        layout: &Layout<'_>,
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let length = self.dir.len();
        word(&mut self.dir, length);
        format::seal(&mut self.dir);
        for piece in self.dir.chunks(CHUNK) {
            tick(0)?;
            self.file.write_all(piece)?;
            tick(piece.len())?;
        }
        finish(self.file, self.kind.name(), layout, tick)
    }
}

struct Block {
    group: Group,
    offset: u64,
    stored: usize,
    raw: usize,
    hash: [u8; 32],
}

pub(super) struct Archive {
    file: BufReader<File>,
    position: Option<u64>,
    blocks: Vec<Block>,
    _memory: Reservation,
}

impl Archive {
    /// Verify the complete directory and file extent before trusting locators.
    /// A page reader may not yet know the final CSV row count.
    pub fn open(
        path: &Path,
        kind: Kind,
        layout: &Layout<'_>,
        rows: Option<u64>,
        end: u64,
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        tick(0)?;
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let memory = layout.source.policy().budget.reserve(match kind {
            Kind::Rows => 40 * MIB,
            Kind::Summary => 24 * MIB,
        })?;
        file.seek(SeekFrom::End(-36))?;
        let mut tail = [0; 36];
        file.read_exact(&mut tail)?;
        let len = u32::from_le_bytes(tail[..4].try_into()?) as usize;
        ensure!((56..=DIRECTORY_LIMIT).contains(&len), "Размер каталога");
        let body = size.checked_sub(len as u64 + 36).context("Неполный кеш")?;
        file.seek(SeekFrom::Start(body))?;
        let mut dir = vec![0; len];
        let mut hash = blake3::Hasher::new();
        for part in dir.chunks_mut(CHUNK) {
            file.read_exact(part)?;
            hash.update(part);
            tick(part.len())?;
        }
        hash.update(&tail[..4]);
        ensure!(
            hash.finalize().as_bytes() == &tail[4..],
            "Повреждён каталог"
        );
        let total = u64::from_le_bytes(dir[40..48].try_into()?);
        ensure!(
            dir.starts_with(&kind.header(layout, rows.unwrap_or(total), end))
                && (len - 56).is_multiple_of(ENTRY),
            "Версия кеша или таблицы"
        );
        let mut input = Input(&dir[56..]);
        let mut blocks = Vec::with_capacity(input.0.len() / ENTRY);
        let (mut first, mut start, mut offset) = (0, 0, 0);
        while !input.0.is_empty() {
            let group = Group {
                first: input.long()?,
                start: input.long()?,
                end: input.long()?,
                bytes: input.long()?,
                count: input.word()? as usize,
            };
            let stored = input.word()? as usize;
            let raw = input.word()? as usize;
            ensure!(
                (1..=ROWS).contains(&group.count)
                    && group.first == first
                    && group.start == start
                    && start < group.end
                    && group.end <= end
                    && (1..=MAX_RAW).contains(&raw)
                    && (1..=raw).contains(&stored)
                    && (matches!(kind, Kind::Rows) || raw == stored),
                "Повреждено описание группы"
            );
            blocks.push(Block {
                group,
                offset,
                stored,
                raw,
                hash: input.take(32)?.try_into()?,
            });
            offset += stored as u64;
            start = group.end;
            first += group.count as u64;
        }
        ensure!(
            first == total && start == end && offset == body,
            "Неполный архив"
        );
        // Read ahead across small adjacent summaries on the HDD. Seeking
        // after every group would discard the buffer and alternate heads
        // between search.idx and columns.pack on nearly every column.
        let capacity = if matches!(kind, Kind::Summary) {
            CHUNK
        } else {
            0
        };
        Ok(Self {
            file: BufReader::with_capacity(capacity, file),
            position: None,
            blocks,
            _memory: memory,
        })
    }

    pub fn group(&self, index: usize) -> Option<Group> {
        self.blocks.get(index).map(|block| block.group)
    }

    pub fn locate(&self, locator: u64) -> usize {
        self.blocks
            .partition_point(|block| block.group.end <= locator)
    }

    pub fn read(
        &mut self,
        index: usize,
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let block = self.blocks.get(index).context("Нет блока")?;
        tick(0)?;
        if self.position.take() != Some(block.offset) {
            self.file.seek(SeekFrom::Start(block.offset))?;
        }
        let mut data = vec![0; block.stored];
        let mut hash = blake3::Hasher::new();
        for part in data.chunks_mut(CHUNK) {
            self.file.read_exact(part)?;
            hash.update(part);
            tick(part.len())?;
        }
        self.position = Some(block.offset + block.stored as u64);
        ensure!(hash.finalize().as_bytes() == &block.hash, "Повреждён блок");
        if block.raw == block.stored {
            return Ok(data);
        }
        let mut output = vec![0; block.raw];
        ensure!(
            lz4_flex::block::decompress_into(&data, &mut output)? == block.raw,
            "Неверная длина LZ4"
        );
        Ok(output)
    }
}
