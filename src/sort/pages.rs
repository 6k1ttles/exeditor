//! Optional HDD-only native frames carried through the same sort as RowIds.
//! A page normally serves the whole grid in one read. Very wide records
//! shorten it. Neither filter state nor edited values are persisted.

use super::order::{trailer, AtomicFile, Target, CHUNK};
use super::Tick;
use crate::budget::{Budget, Reservation, MIB};
use crate::records::{Record, RecordRef};
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

pub(super) const MAX_FRAME: usize = 12 * MIB;
const DIR_LIMIT: usize = 32 * MIB;
const PAGE: usize = 128;

fn header(key: blake3::Hash, rows: u64) -> Vec<u8> {
    let mut bytes = Vec::from(*b"EXPAGE\x01\n");
    bytes.extend_from_slice(key.as_bytes());
    bytes.extend_from_slice(&rows.to_le_bytes());
    bytes
}

fn hash(key: blake3::Hash, first: u64, bytes: &[u8]) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    h.update(key.as_bytes());
    h.update(&first.to_le_bytes());
    h.update(bytes);
    h.finalize()
}

pub(super) fn frame(record: RecordRef<'_>, out: &mut Vec<u8>) -> Result<()> {
    ensure!(
        record.bytes.len() + 16 <= MAX_FRAME,
        "Слишком большая запись для страниц HDD"
    );
    out.clear();
    out.extend_from_slice(&record.offset.to_le_bytes());
    out.extend_from_slice(&record.next_offset.to_le_bytes());
    out.extend_from_slice(record.bytes);
    Ok(())
}

pub(super) struct PageWriter {
    file: AtomicFile,
    key: blake3::Hash,
    dir: Vec<u8>,
    data: Vec<u8>,
    first: u64,
    offset: u64,
}

impl PageWriter {
    pub fn new(target: &Target<'_>) -> Result<Self> {
        Ok(Self {
            file: AtomicFile::create(target, &target.pages)?,
            key: target.key,
            dir: Vec::new(),
            data: Vec::new(),
            first: 0,
            offset: 0,
        })
    }

    pub fn push(&mut self, rank: u64, row: u64, payload: &[u8], tick: Tick<'_>) -> Result<()> {
        ensure!(
            (16..=MAX_FRAME).contains(&payload.len()),
            "Размер кадра страницы"
        );
        if !self.data.is_empty()
            && (rank.is_multiple_of(PAGE as u64) || self.data.len() + payload.len() + 12 > CHUNK)
        {
            self.flush(tick)?;
            self.first = rank;
        }
        self.data.extend_from_slice(&row.to_le_bytes());
        self.data
            .extend_from_slice(&(payload.len() as u32).to_le_bytes());
        self.data.extend_from_slice(payload);
        Ok(())
    }

    fn flush(&mut self, tick: Tick<'_>) -> Result<()> {
        ensure!(self.dir.len() < DIR_LIMIT, "Лимит каталога страниц HDD");
        self.dir.extend_from_slice(&self.first.to_le_bytes());
        self.dir.extend_from_slice(&self.offset.to_le_bytes());
        let digest = hash(self.key, self.first, &self.data);
        self.data.extend_from_slice(digest.as_bytes());
        self.file.write(&self.data, tick)?;
        self.offset += self.data.len() as u64;
        self.data.clear();
        Ok(())
    }

    pub fn publish(mut self, target: &Target<'_>, tick: Tick<'_>) -> Result<()> {
        if !self.data.is_empty() {
            self.flush(tick)?;
        }
        let count = self.dir.len() as u64 / 16;
        self.dir.extend_from_slice(&count.to_le_bytes());
        let prefix = header(self.key, target.rows - target.skip);
        self.file.publish(target, &prefix, &self.dir, tick)
    }
}

pub(super) struct PageFile {
    path: PathBuf,
    key: blake3::Hash,
    dir: Vec<u8>,
    rows: u64,
    body: u64,
    _memory: Reservation,
}

fn long(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("fixed-width field"))
}

impl PageFile {
    pub fn open(
        path: PathBuf,
        key: blake3::Hash,
        rows: u64,
        budget: &Budget,
        tick: Tick<'_>,
    ) -> Result<Self> {
        let mut file = File::open(&path)?;
        file.seek(SeekFrom::End(-40))?;
        let mut bytes = [0; 8];
        file.read_exact(&mut bytes)?;
        let count = u64::from_le_bytes(bytes);
        ensure!(count <= (DIR_LIMIT / 16) as u64, "Размер каталога страниц");
        let size = count as usize * 16 + 8;
        let prefix = header(key, rows);
        let body = file
            .metadata()?
            .len()
            .checked_sub((prefix.len() + size + 32) as u64)
            .context("Неполные страницы")?;
        let memory = budget.reserve(size)?;
        let mut dir = trailer(&path, body, &prefix, size, tick)?;
        dir.truncate(size - 8);
        let mut next = (rows, body);
        for entry in dir.as_chunks::<16>().0.iter().rev() {
            let at = (long(entry), long(&entry[8..]));
            ensure!(
                at.0 < next.0
                    && next.0 - at.0 <= PAGE as u64
                    && at.1 < next.1
                    && (60..=MAX_FRAME as u64 + 44).contains(&(next.1 - at.1)),
                "Границы страниц HDD"
            );
            next = at;
        }
        ensure!(next == (0, 0), "Неполная карта страниц");
        Ok(Self {
            path,
            key,
            dir,
            rows,
            body,
            _memory: memory,
        })
    }

    pub fn reader(&self, budget: &Budget) -> Result<PageReader<'_>> {
        Ok(PageReader {
            pages: self,
            file: File::open(&self.path)?,
            first: 0,
            entries: Vec::new(),
            data: Vec::new(),
            _memory: budget.reserve(26 * MIB)?,
        })
    }
}

pub(super) struct PageReader<'a> {
    pages: &'a PageFile,
    file: File,
    first: u64,
    entries: Vec<(u64, usize, usize)>,
    data: Vec<u8>,
    _memory: Reservation,
}

impl PageReader<'_> {
    fn load(&mut self, rank: u64, tick: Tick<'_>) -> Result<()> {
        let spans = self.pages.dir.as_chunks::<16>().0;
        let n = spans.partition_point(|entry| long(entry) <= rank);
        ensure!(n > 0 && rank < self.pages.rows, "Нет страницы HDD");
        let first = long(&spans[n - 1]);
        let offset = long(&spans[n - 1][8..]);
        let (end, limit) = spans
            .get(n)
            .map_or((self.pages.rows, self.pages.body), |entry| {
                (long(entry), long(&entry[8..]))
            });
        self.file.seek(SeekFrom::Start(offset))?;
        self.data.resize((limit - offset) as usize - 32, 0);
        for part in self.data.chunks_mut(CHUNK) {
            tick(0)?;
            self.file.read_exact(part)?;
            tick(part.len())?;
        }
        let mut checksum = [0; 32];
        self.file.read_exact(&mut checksum)?;
        ensure!(
            hash(self.pages.key, first, &self.data).as_bytes() == &checksum,
            "Битая страница HDD"
        );
        self.first = first;
        self.entries.clear();
        let mut pos = 0;
        for _ in first..end {
            ensure!(pos + 12 <= self.data.len(), "Неполный кадр");
            let row = long(&self.data[pos..]);
            let len = u32::from_le_bytes(self.data[pos + 8..pos + 12].try_into()?) as usize;
            pos += 12;
            ensure!(len >= 16 && len <= self.data.len() - pos, "Размер кадра");
            self.entries.push((row, pos, pos + len));
            pos += len;
        }
        ensure!(pos == self.data.len(), "Лишние байты страницы");
        Ok(())
    }

    pub fn get(&mut self, rank: u64, row: u64, tick: Tick<'_>) -> Result<Record> {
        if rank < self.first || rank - self.first >= self.entries.len() as u64 {
            self.load(rank, tick)?;
        }
        let &(id, start, end) = self
            .entries
            .get((rank - self.first) as usize)
            .context("Нет кадра")?;
        let frame = &self.data[start..end];
        ensure!(
            id == row && long(frame) < long(&frame[8..]),
            "Другая запись страницы"
        );
        Ok(Record {
            offset: long(frame),
            next_offset: long(&frame[8..]),
            bytes: frame[16..].to_vec(),
        })
    }
}
