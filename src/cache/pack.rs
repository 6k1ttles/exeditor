//! Versioned generation reader. One manifest binds the table, row count,
//! final locator, immutable directory digest and exact pack length.

use super::column::{self, MAX_BLOCK};
use super::format::{self, Input, CHUNK, ROWS};
use super::Layout;
use crate::budget::{Reservation, MIB};
use crate::csv::MAX_FIELDS;
use crate::filter::{CompiledFilter, Projection};
use crate::jobs::JobControl;
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

pub(super) const MANIFEST: &[u8; 8] = b"EXCOLM\x01\n";
pub(super) const DIRECTORY: &[u8; 8] = b"EXCOLG\x01\n";
pub(super) const DIR_LIMIT: usize = 48 * MIB;
const DIR_HEADER: usize = 40;
const ENTRY: usize = 4 + 32;

/// Source locators use byte positions for CSV and tuple ordinals for SQL.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Group {
    pub first: u64,
    pub start: u64,
    pub end: u64,
    pub bytes: u64,
    pub count: usize,
}

impl Group {
    fn read<'a>(input: &mut Input<'a>) -> Result<(Self, &'a [u8])> {
        let group = Self {
            first: input.long()?,
            start: input.long()?,
            end: input.long()?,
            bytes: input.long()?,
            count: input.word()? as usize,
        };
        let width = input.word()? as usize;
        ensure!(
            (1..=ROWS).contains(&group.count) && (1..=MAX_FIELDS).contains(&width),
            "Размер группы"
        );
        Ok((group, input.take(width * ENTRY)?))
    }
}

pub(crate) struct Pack {
    _memory: Reservation,
    file: File,
    dir: Vec<u8>,
    pub(super) folder: String,
}

impl Pack {
    /// Validate every descriptor before returning any result. Payload hashes
    /// are checked lazily so unselected columns never require disk reads.
    pub fn open(
        layout: &Layout<'_>,
        rows: u64,
        end: u64,
        mut checkpoint: impl FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        let mut header = Vec::from(*MANIFEST);
        header.extend_from_slice(&layout.key);
        header.extend_from_slice(&rows.to_le_bytes());
        header.extend_from_slice(&end.to_le_bytes());
        for path in layout.paths.candidates("manifest") {
            if let Ok(bytes) = format::load(&path, 512, &header, &mut checkpoint) {
                let body = &bytes[header.len()..];
                if let Ok(pack) = Self::resolve(layout, body, rows, end, &mut checkpoint) {
                    return Ok(pack);
                }
            }
        }
        anyhow::bail!("Нет проверенного поколоночного кеша")
    }

    fn resolve(
        layout: &Layout<'_>,
        bytes: &[u8],
        rows: u64,
        end: u64,
        checkpoint: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        let mut input = Input(bytes);
        let size = input.long()?;
        let expected = input.take(32)?;
        let folder = input.string()?;
        input.done()?;
        ensure!(
            folder.len() == 20
                && folder.starts_with("gen-")
                && folder[4..].bytes().all(|c| c.is_ascii_alphanumeric()),
            "Имя поколения"
        );
        let file = File::open(layout.paths.primary.join(folder).join("columns.pack"))?;
        ensure!(file.metadata()?.len() == size, "Размер columns.pack");
        let memory = layout.source.policy().budget.reserve(128 * MIB)?;
        let mut prefix = Vec::from(*DIRECTORY);
        prefix.extend_from_slice(&layout.key);
        for path in layout.paths.candidates(&format!("{folder}/groups.dir")) {
            if let Ok(dir) = format::load(&path, DIR_LIMIT, &prefix, checkpoint) {
                if blake3::hash(&dir).as_bytes() == expected
                    && validate(&dir[DIR_HEADER..], rows, end, size).is_ok()
                {
                    return Ok(Self {
                        _memory: memory,
                        file,
                        dir,
                        folder: folder.to_owned(),
                    });
                }
            }
        }
        anyhow::bail!("Нет корректного groups.dir")
    }

    /// Stream one verified dictionary projection. Unsupported text groups
    /// let the caller discard the partial buckets and choose external runs.
    pub fn symbols(
        &mut self,
        column: usize,
        tick: &dyn Fn(usize) -> Result<()>,
        mut visit: impl FnMut(Group, &[Option<&str>]) -> Result<()>,
    ) -> Result<()> {
        let mut dir = Input(&self.dir[DIR_HEADER..]);
        let mut offset = 0u64;
        while !dir.0.is_empty() {
            tick(0)?;
            let (group, columns) = Group::read(&mut dir)?;
            let entries = columns.as_chunks::<ENTRY>().0;
            if column >= entries.len() {
                visit(group, &vec![None; group.count])?;
            }
            for (i, entry) in entries.iter().enumerate() {
                let len = u32::from_le_bytes(entry[..4].try_into()?) as usize;
                if column == i {
                    self.file.seek(SeekFrom::Start(offset))?;
                    let mut data = vec![0; len];
                    for part in data.chunks_mut(CHUNK) {
                        self.file.read_exact(part)?;
                        tick(part.len())?;
                    }
                    ensure!(
                        blake3::hash(&data).as_bytes() == &entry[4..],
                        "Повреждён словарь"
                    );
                    visit(group, &column::symbols(&data, group.count)?)?;
                }
                offset += len as u64;
            }
        }
        Ok(())
    }

    /// On a damaged column the caller rereads just that group from the source.
    /// No row of a group becomes visible before all its predicates are known.
    pub fn scan(
        &mut self,
        filter: &CompiledFilter,
        control: &JobControl,
        index: &mut super::SearchIndex,
        mut visit: impl FnMut(Group, Option<Vec<u8>>) -> Result<()>,
    ) -> Result<()> {
        let mut dir = Input(&self.dir[DIR_HEADER..]);
        let mut offset = 0;
        let mut position = Some(0);
        while !dir.0.is_empty() {
            control.checkpoint(0)?;
            let (group, columns) = Group::read(&mut dir)?;
            let candidates = index.candidates(filter, group, control)?;
            if candidates == 0 {
                for entry in columns.as_chunks::<ENTRY>().0 {
                    offset += u32::from_le_bytes(entry[..4].try_into()?) as u64;
                }
                visit(group, Some(vec![0; group.count]))?;
                continue;
            }
            let mut plan = Projection::new(filter, group.count);
            plan.candidates = candidates;
            let mut valid = true;
            for (i, entry) in columns.as_chunks::<ENTRY>().0.iter().enumerate() {
                let len = u32::from_le_bytes(entry[..4].try_into()?) as usize;
                let selected = plan.selected(i);
                if valid && selected != 0 {
                    let result = (|| -> Result<()> {
                        control.checkpoint(0)?;
                        if position != Some(offset) {
                            self.file.seek(SeekFrom::Start(offset))?;
                        }
                        let mut block = vec![0; len];
                        let mut hash = blake3::Hasher::new();
                        for chunk in block.chunks_mut(CHUNK) {
                            self.file.read_exact(chunk)?;
                            hash.update(chunk);
                            control.checkpoint(chunk.len())?;
                        }
                        ensure!(
                            hash.finalize().as_bytes() == &entry[4..],
                            "Повреждён столбец"
                        );
                        column::evaluate(&block, group.count, selected, &mut plan, || {
                            control.checkpoint(0)
                        })
                    })();
                    valid = result.is_ok();
                    position = valid.then_some(offset + len as u64);
                }
                offset += len as u64;
            }
            control.checkpoint(0)?;
            visit(group, valid.then(|| plan.finish()))?;
        }
        Ok(())
    }
}

fn validate(bytes: &[u8], rows: u64, end: u64, size: u64) -> Result<()> {
    let mut input = Input(bytes);
    let (mut row, mut locator, mut offset) = (0, 0, 0u64);
    while !input.0.is_empty() {
        let (group, columns) = Group::read(&mut input)?;
        ensure!(
            group.first == row
                && group.start == locator
                && group.end > locator
                && group.end <= end
                && group.count as u64 <= rows - row,
            "Разрыв групп"
        );
        row += group.count as u64;
        locator = group.end;
        for entry in columns.as_chunks::<ENTRY>().0 {
            let len = u32::from_le_bytes(entry[..4].try_into()?) as usize;
            ensure!((5..=MAX_BLOCK).contains(&len), "Длина блока");
            offset = offset.checked_add(len as u64).context("Длина кеша")?;
        }
    }
    ensure!(
        row == rows && locator == end && offset == size,
        "Неполный кеш"
    );
    Ok(())
}
