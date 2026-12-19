//! Fetch a bounded batch in disk order, then restore its presentation order.
//! A wide batch splits before retaining more than the working-set allowance.

use super::pages::PageReader;
use super::view::Position;
use super::{Tick, View};
use crate::budget::MIB;
use crate::index::SparseIndex;
use crate::records::{Record, RecordCursor, RecordRef, RecordSource};
use anyhow::{ensure, Context, Result};
use std::ops::Range;
use std::sync::{Arc, RwLock};

pub(super) struct Resolver<'a, R> {
    index: &'a RwLock<SparseIndex>,
    reader: R,
    next: (u64, u64),
}

impl<'a, R: RecordCursor> Resolver<'a, R> {
    pub fn new(index: &'a RwLock<SparseIndex>, reader: R) -> Self {
        Self {
            index,
            reader,
            next: (0, 0),
        }
    }

    pub fn read(&mut self, row: u64, tick: Tick<'_>) -> Result<RecordRef<'_>> {
        let (mut current, mut offset) = {
            let index = self.index.read().unwrap_or_else(|e| e.into_inner());
            ensure!(row < index.rows(), "RowId вне таблицы");
            index.anchor(row)
        };
        if (current..=row).contains(&self.next.0) {
            (current, offset) = self.next;
        }
        while current < row {
            if current.is_multiple_of(32) {
                tick(0)?;
            }
            offset = self
                .reader
                .read_at(offset)?
                .context("Нет записи в таблице")?
                .next_offset;
            current += 1;
        }
        let record = self
            .reader
            .read_at(offset)?
            .context("Нет записи в таблице")?;
        self.next = (row + 1, record.next_offset);
        Ok(record)
    }
}

struct Batch<'a, R> {
    source: Resolver<'a, R>,
    pages: Option<PageReader<'a>>,
    tick: Tick<'a>,
}

impl<R: RecordCursor> Batch<'_, R> {
    fn fetch(&mut self, position: Position) -> Result<Record> {
        if let Some(pages) = &mut self.pages {
            if let Ok(record) = pages.get(position.base, position.row, self.tick) {
                return Ok(record);
            }
            (self.tick)(0)?;
            self.pages = None;
        }
        let record = self.source.read(position.row, self.tick)?;
        Ok(Record {
            offset: record.offset,
            next_offset: record.next_offset,
            bytes: record.bytes.to_vec(),
        })
    }

    fn emit(
        &mut self,
        positions: &[Position],
        visit: &mut impl FnMut(u64, RecordRef<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut order: Vec<_> = (0..positions.len()).collect();
        if self.pages.is_some() {
            order.sort_unstable_by_key(|&i| positions[i].base);
        } else {
            // CSV locators increase with RowId, as do SQL tuple ordinals.
            order.sort_unstable_by_key(|&i| positions[i].row);
        }
        let mut data = vec![None; positions.len()];
        let mut held = 0;
        for (number, i) in order.into_iter().enumerate() {
            if number.is_multiple_of(16) {
                (self.tick)(0)?;
            }
            let record = self.fetch(positions[i])?;
            held += record.bytes.len();
            if held > 32 * MIB && positions.len() > 1 {
                drop(record);
                drop(data);
                let (left, right) = positions.split_at(positions.len() / 2);
                self.emit(left, visit)?;
                return self.emit(right, visit);
            }
            data[i] = Some(record);
        }
        for (position, record) in positions.iter().zip(data) {
            let record = record.context("Неполная страница")?;
            visit(
                position.row,
                Record {
                    offset: record.offset,
                    next_offset: record.next_offset,
                    bytes: &record.bytes,
                },
            )?;
        }
        Ok(())
    }
}

impl View {
    /// Stream a half-open range in view order. The callback receives the
    /// original record with a stable RowId, so edits can be overlaid once.
    /// The caller can interrupt both page reads and sparse navigation.
    pub fn visit<S: RecordSource>(
        &self,
        table: &Arc<S>,
        index: &RwLock<SparseIndex>,
        range: Range<u64>,
        checkpoint: impl Fn(usize) -> Result<()>,
        mut visit: impl FnMut(u64, RecordRef<'_>) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            range.start <= range.end && range.end <= self.len(),
            "Границы представления"
        );
        self.order.validate(table.as_ref(), index)?;
        let budget = &table.cache_origin().context("Источник")?.0.policy().budget;
        let _memory = budget.reserve(56 * MIB)?;
        let mut reader = self.order.reader(budget)?;
        let mut batch = Batch {
            source: Resolver::new(index, table.cursor()),
            pages: self
                .order
                .pages
                .as_ref()
                .and_then(|pages| pages.reader(budget).ok()),
            tick: &checkpoint,
        };
        let mut positions = Vec::with_capacity(4096);
        for rank in range {
            if positions.is_empty() {
                checkpoint(0)?;
            }
            positions.push(self.position(&mut reader, rank, &checkpoint)?);
            if positions.len() == 4096 {
                batch.emit(&positions, &mut visit)?;
                positions.clear();
            }
        }
        batch.emit(&positions, &mut visit)?;
        checkpoint(0)?;
        self.order.validate(table.as_ref(), index)
    }
}
