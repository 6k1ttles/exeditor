//! Table-local restart points. An anchor always points at an opening parenthesis
//! in VALUES, never into another statement. Small catalogs stay entirely in RAM.
//! A dump with many short INSERTs spills full pages to one anonymous scratch file.

use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(super) const ROWS_PER_RUN: usize = 256;
const ENTRY: usize = 16;
const PAGE: usize = 2048 * ENTRY;
const RESIDENT: usize = 32 * 1024 * 1024;
const MAX_PAGES: usize = 1 << 20;

/// Shared across all tables. A reader holds the lock for one index page only.
pub(super) type Scratch = Option<Arc<Mutex<File>>>;

#[derive(Default)]
pub(super) struct Pool {
    pages: usize,
    spilled: u64,
    writer: Option<BufWriter<File>>,
    #[cfg(test)]
    resident_pages: Option<usize>,
}

impl Pool {
    #[cfg(test)]
    pub(super) fn with_resident_pages(pages: usize) -> Self {
        Self {
            resident_pages: Some(pages),
            ..Self::default()
        }
    }

    fn store(&mut self, data: Vec<u8>, path: &Path) -> Result<Location> {
        ensure!(
            self.pages < MAX_PAGES,
            "Превышен бюджет каталога блоков SQL"
        );
        self.pages += 1;
        let resident_pages = RESIDENT / PAGE;
        #[cfg(test)]
        let resident_pages = self.resident_pages.unwrap_or(resident_pages);
        if self.pages <= resident_pages {
            return Ok(Location::Memory(data.into_boxed_slice()));
        }
        if self.writer.is_none() {
            let file = tempfile::tempfile_in(path.parent().unwrap_or(Path::new(".")))
                .or_else(|_| tempfile::tempfile())
                .context("Не удалось создать временный индекс SQL")?;
            self.writer = Some(BufWriter::with_capacity(2 * 1024 * 1024, file));
        }
        let offset = self.spilled;
        self.writer.as_mut().unwrap().write_all(&data)?;
        self.spilled += data.len() as u64;
        Ok(Location::Disk(offset))
    }

    pub fn finish(self) -> Result<Scratch> {
        let Some(writer) = self.writer else {
            return Ok(None);
        };
        let file = writer.into_inner().map_err(|error| error.into_error())?;
        Ok(Some(Arc::new(Mutex::new(file))))
    }
}

enum Location {
    Memory(Box<[u8]>),
    Disk(u64),
}

struct Page {
    first: u64,
    location: Location,
}

#[derive(Default)]
pub(super) struct PageCache {
    at: Option<u64>,
    data: Vec<u8>,
}

impl PageCache {
    fn load(&mut self, scratch: &Scratch, at: u64) -> Result<&[u8]> {
        if self.at != Some(at) {
            self.at = None;
            self.data.resize(PAGE, 0);
            let mut file = scratch
                .as_ref()
                .context("Недоступен индекс SQL")?
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut self.data)?;
            self.at = Some(at);
        }
        Ok(&self.data)
    }
}

/// A range of consecutive tuples belonging to one VALUES list and projection.
pub(super) struct Run {
    pub first: u64,
    pub end: u64,
    pub offset: u64,
    pub layout: u32,
}

#[derive(Default)]
pub(super) struct Index {
    pages: Vec<Page>,
    tail: Vec<u8>,
    tail_first: u64,
    pub rows: u64,
}

impl Index {
    /// Each page spans at most 2048 × 256 rows, so local ordinals fit in u32.
    pub fn anchor(&mut self, offset: u64, layout: u32, pool: &mut Pool, path: &Path) -> Result<()> {
        if self.tail.len() == PAGE {
            let data = std::mem::take(&mut self.tail);
            self.pages.push(Page {
                first: self.tail_first,
                location: pool.store(data, path)?,
            });
            self.tail_first = self.rows;
        }
        let local = u32::try_from(self.rows - self.tail_first)?;
        self.tail.extend_from_slice(&local.to_le_bytes());
        self.tail.extend_from_slice(&layout.to_le_bytes());
        self.tail.extend_from_slice(&offset.to_le_bytes());
        Ok(())
    }

    pub fn find(&self, row: u64, scratch: &Scratch, cache: &mut PageCache) -> Result<Run> {
        ensure!(row < self.rows, "Строка вне таблицы SQL");
        let (first, end, bytes) = if row >= self.tail_first {
            (self.tail_first, self.rows, self.tail.as_slice())
        } else {
            let i = self
                .pages
                .partition_point(|page| page.first <= row)
                .checked_sub(1)
                .context("Отсутствует начальная страница SQL")?;
            let page = &self.pages[i];
            let end = self
                .pages
                .get(i + 1)
                .map_or(self.tail_first, |next| next.first);
            let bytes = match &page.location {
                Location::Memory(bytes) => bytes.as_ref(),
                Location::Disk(at) => cache.load(scratch, *at)?,
            };
            (page.first, end, bytes)
        };
        let entries = bytes.as_chunks::<ENTRY>().0;
        let ordinal = |entry: &[u8; ENTRY]| {
            first + u32::from_le_bytes(entry[0..4].try_into().unwrap()) as u64
        };
        let upper = entries.partition_point(|entry| ordinal(entry) <= row);
        let entry = entries[..upper].last().context("Повреждён индекс SQL")?;
        Ok(Run {
            first: ordinal(entry),
            end: entries.get(upper).map_or(end, ordinal),
            offset: u64::from_le_bytes(entry[8..16].try_into().unwrap()),
            layout: u32::from_le_bytes(entry[4..8].try_into().unwrap()),
        })
    }

    pub fn memory_bytes(&self) -> usize {
        self.tail.capacity()
            + self.pages.capacity() * std::mem::size_of::<Page>()
            + self
                .pages
                .iter()
                .filter(|p| matches!(p.location, Location::Memory(_)))
                .count()
                * PAGE
    }
}
