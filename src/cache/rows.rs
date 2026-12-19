//! Packed logical records retain native CSV payloads and SQL tuple frames.
//! A cursor keeps just one decoded group and uses the original table for any
//! missing, over-budget or damaged block.

use super::archive::{Archive, Kind, Writer, MAX_RAW};
use super::format::{word, Input};
use super::{Group, Layout, TableId};
use crate::records::{Record, RecordCursor, RecordRef, RecordSource};
use anyhow::{ensure, Context, Result};
use lz4_flex::block::compress;
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Buffer(Vec<u8>);

impl Buffer {
    pub fn push(&mut self, record: RecordRef<'_>, csv: bool) -> Result<()> {
        ensure!(
            record.bytes.len() + 5 <= MAX_RAW - self.0.len(),
            "Размер rows.pack"
        );
        let ending = if csv {
            (record.next_offset - record.offset)
                .checked_sub(record.bytes.len() as u64)
                .context("Размер CSV")?
        } else {
            0
        };
        ensure!(ending <= 2, "Неверный конец записи");
        word(&mut self.0, record.bytes.len());
        self.0.push(ending as u8);
        self.0.extend_from_slice(record.bytes);
        Ok(())
    }

    pub fn flush(
        &mut self,
        writer: &mut Writer,
        group: Group,
        tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let sample = &self.0[..self.0.len().min(32 * 1024)];
        let compressed = (sample.len() >= 64 && compress(sample).len() * 10 < sample.len() * 9)
            .then(|| compress(&self.0));
        let data = compressed
            .as_ref()
            .filter(|v| v.len() < self.0.len())
            .unwrap_or(&self.0);
        writer.push(group, data, self.0.len(), tick)?;
        self.0.clear();
        Ok(())
    }
}

struct Entry {
    locator: u64,
    start: usize,
    end: usize,
}

/// Offsets into the decompressed bytes are reconstructed once per group.
pub(crate) struct RowBlock {
    data: Vec<u8>,
    entries: Vec<Entry>,
    end: u64,
}

impl RowBlock {
    fn parse(data: Vec<u8>, group: Group, csv: bool, end: u64) -> Result<Self> {
        let mut input = Input(&data);
        let mut entries = Vec::with_capacity(group.count);
        let mut locator = group.start;
        for _ in 0..group.count {
            let len = input.word()? as usize;
            let ending = input.take(1)?[0];
            let start = data.len() - input.0.len();
            input.take(len)?;
            entries.push(Entry {
                locator,
                start,
                end: start + len,
            });
            let step = if csv {
                ensure!(ending <= 2, "Окончание строки");
                len as u64 + u64::from(ending)
            } else {
                ensure!(ending == 0, "Окончание SQL");
                1
            };
            locator = locator.checked_add(step).context("Смещение записи")?;
            ensure!(
                step > 0 && (!csv || ending != 0 || locator == end),
                "Граница записи"
            );
        }
        input.done()?;
        ensure!(locator == group.end, "Граница rows.pack");
        Ok(Self {
            data,
            entries,
            end: locator,
        })
    }

    pub fn record(&self, row: usize) -> RecordRef<'_> {
        let entry = &self.entries[row];
        Record {
            offset: entry.locator,
            next_offset: self.entries.get(row + 1).map_or(self.end, |e| e.locator),
            bytes: &self.data[entry.start..entry.end],
        }
    }

    fn find(&self, offset: u64) -> Option<RecordRef<'_>> {
        let i = self
            .entries
            .binary_search_by_key(&offset, |entry| entry.locator)
            .ok()?;
        Some(self.record(i))
    }
}

pub(crate) struct Rows {
    archive: Archive,
    csv: bool,
    end: u64,
}

impl Rows {
    pub fn open(
        layout: &Layout<'_>,
        table: &impl RecordSource,
        rows: Option<u64>,
        tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        let end = table.end_offset();
        let kind = Kind::Rows;
        let path = layout.paths.primary.join(kind.name());
        let archive = Archive::open(&path, kind, layout, rows, end, tick)?;
        let csv = matches!(table.cache_origin(), Some((_, TableId::Csv)));
        Ok(Self { archive, csv, end })
    }

    pub fn group(&self, index: usize) -> Option<Group> {
        self.archive.group(index)
    }

    pub fn read(
        &mut self,
        index: usize,
        tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<RowBlock> {
        let group = self.group(index).context("Нет группы rows.pack")?;
        RowBlock::parse(self.archive.read(index, tick)?, group, self.csv, self.end)
    }
}

struct Cursor<R, F> {
    original: R,
    rows: Option<Rows>,
    current: Option<usize>,
    block: Option<RowBlock>,
    tick: F,
}

impl<R: RecordCursor, F: FnMut() -> Result<()>> RecordCursor for Cursor<R, F> {
    fn set_sequential(&mut self, enabled: bool) {
        self.original.set_sequential(enabled);
    }

    fn read_at(&mut self, offset: u64) -> Result<Option<RecordRef<'_>>> {
        if let Some(rows) = &mut self.rows {
            let i = rows.archive.locate(offset);
            if self.current != Some(i) {
                self.block = None;
                self.block = rows.read(i, |_| (self.tick)()).ok();
                (self.tick)()?;
                self.current = Some(i);
            }
            if let Some(record) = self.block.as_ref().and_then(|block| block.find(offset)) {
                return Ok(Some(record));
            }
        }
        self.original.read_at(offset)
    }
}

/// Prefer packed groups for export and wide pages. Ordinary small random
/// reads can opt out to avoid decompressing a group for a single short cell.
pub fn cursor<S: RecordSource, F: FnMut() -> Result<()>>(
    table: &Arc<S>,
    prefer_pack: bool,
    mut checkpoint: F,
) -> Result<impl RecordCursor + use<S, F>> {
    checkpoint()?;
    let rows = if prefer_pack {
        if let Some(layout) = Layout::new(table.as_ref()) {
            layout.source.validate_generation()?;
            Rows::open(&layout, table.as_ref(), None, |_| checkpoint()).ok()
        } else {
            None
        }
    } else {
        None
    };
    checkpoint()?;
    Ok(Cursor {
        original: table.cursor(),
        rows,
        current: None,
        block: None,
        tick: checkpoint,
    })
}
