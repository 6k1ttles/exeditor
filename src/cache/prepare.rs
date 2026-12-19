//! One demand-driven pass per requested accelerator. The existing column
//! writer produces summaries on its first pass. A pre-existing 5A generation
//! can acquire the same summaries without rewriting its columns.

use super::archive::{Archive, Kind, Writer};
use super::format::Boundary;
use super::summary::Summary;
use super::{rows, trigram, BuildOutcome, BuildProgress, Group, IoScheduler, Layout, TableId};
use crate::budget::MIB;
use crate::csv::MAX_FIELDS;
use crate::filter::{CompiledFilter, Hint};
use crate::jobs::JobControl;
use crate::records::{record_text, RecordCursor, RecordSource};
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Optional HDD objects. Column indices are zero-based, local to the table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Accelerator {
    Rows,
    Column(usize),
    Record,
}

/// Explicit column scopes with usable literals, plus the row pack for
/// record operators. Never schedule thousands of columns for "all cells".
pub fn targets(filter: &CompiledFilter) -> Vec<Accelerator> {
    let mut result = Vec::new();
    if filter.needs_record() {
        result.push(Accelerator::Rows);
    }
    let useful = || {
        filter
            .groups
            .iter()
            .flatten()
            .filter(|term| !matches!(term.hint, Hint::Any))
    };
    if useful().any(|term| term.operator.is_record()) {
        result.push(Accelerator::Record);
    }
    // Bound the file handles, posting buffers and HDD seeks per expression.
    let limit = 4 + usize::from(filter.needs_record());
    for term in useful() {
        for &column in &term.columns {
            let target = Accelerator::Column(column);
            if !result.contains(&target) {
                result.push(target);
                if result.len() == limit {
                    return result;
                }
            }
        }
    }
    result
}

enum Sink {
    Rows(Writer, rows::Buffer),
    Summary(Summary),
    Trigrams(Option<usize>, trigram::Builder),
}

impl Sink {
    fn close(
        &mut self,
        group: Group,
        progress: &BuildProgress,
        tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let written = match self {
            Self::Rows(writer, buffer) => {
                buffer.flush(writer, group, tick)?;
                writer.written
            }
            Self::Summary(summary) => {
                summary.flush(group, tick)?;
                summary.writer.written
            }
            Self::Trigrams(_, builder) => {
                builder.close(group, tick)?;
                builder.written
            }
        };
        progress
            .rows
            .store(group.first + group.count as u64, Ordering::Relaxed);
        progress.written.store(written, Ordering::Relaxed);
        Ok(())
    }

    fn scan<S: RecordSource>(
        mut self,
        layout: &Layout<'_>,
        table: &Arc<S>,
        rows: u64,
        progress: &BuildProgress,
        tick: impl Fn(usize) -> Result<()> + Copy,
    ) -> Result<()> {
        let csv = matches!(table.cache_origin(), Some((_, TableId::Csv)));
        let mut reader = rows::cursor(table, !matches!(self, Self::Rows(..)), || tick(0))?;
        reader.set_sequential(true);
        let mut boundary = Boundary::default();
        let mut group = Group {
            first: 0,
            start: 0,
            end: 0,
            bytes: 0,
            count: 0,
        };
        let mut pending = 0;
        while let Some(record) = reader.read_at(group.end)? {
            let weight = table.group_weight(record);
            if boundary.closes_before(weight) {
                tick(pending)?;
                pending = 0;
                self.close(group, progress, tick)?;
                group.first += group.count as u64;
                group.start = group.end;
                group.count = 0;
                boundary = Boundary::default();
            }
            match &mut self {
                Self::Rows(_, buffer) => {
                    // Establish the same input validity as the exact cold path.
                    table.decode(record)?;
                    buffer.push(record, csv)?;
                }
                Self::Summary(summary) => {
                    let fields = table.decode(record)?;
                    let text = record_text(table.as_ref(), record, &fields)?;
                    summary.push(&fields, &text)?;
                }
                Self::Trigrams(Some(column), builder) => {
                    if let Some(value) = table.decode(record)?.get(*column) {
                        builder.push(group.count, value);
                    }
                }
                Self::Trigrams(None, builder) => {
                    let fields = if csv {
                        Vec::new()
                    } else {
                        table.decode(record)?
                    };
                    let text = record_text(table.as_ref(), record, &fields)?;
                    builder.push(group.count, &text);
                }
            }
            boundary.add(weight);
            group.count += 1;
            group.end = record.next_offset;
            group.bytes += if csv { weight } else { record.bytes.len() } as u64;
            pending += weight;
            if pending >= 256 * 1024 || group.count.is_multiple_of(1024) {
                tick(pending)?;
                pending = 0;
            }
        }
        tick(pending)?;
        ensure!(
            group.first + group.count as u64 == rows && group.end == table.end_offset(),
            "Неполная таблица при создании индекса"
        );
        if group.count != 0 {
            self.close(group, progress, tick)?;
        }
        match self {
            Self::Rows(writer, _) => writer.publish(layout, tick),
            Self::Summary(summary) => summary.writer.publish(layout, tick),
            Self::Trigrams(_, builder) => builder.publish(layout, tick),
        }
    }
}

pub(super) fn upgrade<S: RecordSource>(
    layout: &Layout<'_>,
    table: &Arc<S>,
    rows: u64,
    progress: &BuildProgress,
    tick: impl Fn(usize) -> Result<()> + Copy,
) -> Result<()> {
    let kind = Kind::Summary;
    let end = table.end_offset();
    let path = layout.paths.primary.join(kind.name());
    if Archive::open(&path, kind, layout, Some(rows), end, tick).is_err() {
        tick(0)?;
        let _memory = layout.source.policy().budget.heavy(256 * MIB)?;
        let writer = Writer::new(kind, layout, rows, end)?;
        Sink::Summary(Summary::new(writer)).scan(layout, table, rows, progress, tick)?;
    }
    let _ = layout.paths.mirror(kind.name(), || tick(0));
    tick(0)
}

/// Build a requested row pack or inverted list after navigation completes.
/// Writes use the table lock, shared priority scheduler and heavy RAM pool.
/// Only immutable source records enter an accelerator.
pub fn prepare<S: RecordSource>(
    table: Arc<S>,
    rows: u64,
    target: Accelerator,
    scheduler: &IoScheduler,
    control: &JobControl,
    progress: &BuildProgress,
) -> Result<BuildOutcome> {
    let layout = Layout::new(table.as_ref()).context("Источник ещё не проверен")?;
    let tick = |bytes| scheduler.idle(control, bytes);
    tick(0)?;
    layout.source.validate_generation()?;
    std::fs::create_dir_all(&layout.paths.primary)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(layout.paths.primary.join("build.lock"))?;
    lock.try_lock().context("Кеш таблицы уже строится")?;
    let _memory = layout.source.policy().budget.heavy(256 * MIB)?;
    let end = table.end_offset();
    let sink = match target {
        Accelerator::Rows => {
            if rows::Rows::open(&layout, table.as_ref(), Some(rows), tick).is_ok() {
                None
            } else {
                Some(Sink::Rows(
                    Writer::new(Kind::Rows, &layout, rows, end)?,
                    rows::Buffer::default(),
                ))
            }
        }
        Accelerator::Column(_) | Accelerator::Record => {
            let column = match target {
                Accelerator::Column(i) => {
                    ensure!(i < MAX_FIELDS, "Номер столбца");
                    Some(i)
                }
                _ => None,
            };
            if trigram::Reader::open(&layout, column, rows, end).is_ok() {
                None
            } else {
                Some(Sink::Trigrams(
                    column,
                    trigram::Builder::new(&layout, column, rows, end)?,
                ))
            }
        }
    };
    let reused = sink.is_none();
    if let Some(sink) = sink {
        sink.scan(&layout, &table, rows, progress, tick)?;
    }
    tick(0)?;
    layout.source.validate_generation()?;
    progress.rows.store(rows, Ordering::Relaxed);
    Ok(BuildOutcome {
        reused,
        mirrored: false,
        summary_ready: false,
    })
}
