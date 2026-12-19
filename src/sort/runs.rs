//! Bounded external merge. There is one flat byte arena per run, no heap
//! allocation per row. Sort small slices to bound cancellation latency,
//! then merge these slices directly into a sequential temporary stream.

use super::key::KEY_LIMIT;
use super::order::{Output, CHUNK};
use super::pages::{self, MAX_FRAME};
use super::{Tick, Work};
use crate::budget::MIB;
use crate::records::{RecordCursor, RecordSource};
use anyhow::{ensure, Context, Result};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;
use tempfile::{NamedTempFile, TempPath};

const PIECE: usize = 65_536;
const FAN_IN: usize = 24;

/// The path deletes the run on drop, including partial multi-pass merges.
pub(super) struct Run {
    path: TempPath,
    count: u64,
    hash: blake3::Hash,
    largest: usize,
}

impl Run {
    /// An already ordered dictionary list requires no heap or comparisons.
    pub fn replay(
        self,
        tick: Tick<'_>,
        mut emit: impl FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut head = Head::open(self)?;
        while head.advance(tick)? {
            emit(head.row, &head.data[head.key_len..])?;
        }
        Ok(())
    }
}

pub(super) struct Spool {
    file: BufWriter<NamedTempFile>,
    hash: blake3::Hasher,
    count: u64,
    pending: usize,
    largest: usize,
}

impl Spool {
    pub fn new(dir: &Path) -> Result<Self> {
        Ok(Self {
            file: BufWriter::with_capacity(CHUNK / 2, NamedTempFile::new_in(dir)?),
            hash: blake3::Hasher::new(),
            count: 0,
            pending: 0,
            largest: 0,
        })
    }

    fn bytes(&mut self, data: &[u8], tick: Tick<'_>) -> Result<()> {
        for part in data.chunks(CHUNK) {
            self.file.write_all(part)?;
            self.hash.update(part);
            self.pending += part.len();
            if self.pending >= CHUNK / 2 {
                tick(self.pending)?;
                self.pending = 0;
            }
        }
        Ok(())
    }

    pub fn push(&mut self, key: &[u8], row: u64, payload: &[u8], tick: Tick<'_>) -> Result<()> {
        let mut header = [0; 16];
        header[..8].copy_from_slice(&row.to_le_bytes());
        header[8..12].copy_from_slice(&(key.len() as u32).to_le_bytes());
        header[12..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        self.bytes(&header, tick)?;
        self.bytes(key, tick)?;
        self.bytes(payload, tick)?;
        self.count += 1;
        self.largest = self.largest.max(key.len() + payload.len());
        Ok(())
    }

    pub fn finish(self, tick: Tick<'_>) -> Result<Run> {
        tick(self.pending)?;
        let file = self.file.into_inner().map_err(|e| e.into_error())?;
        Ok(Run {
            path: file.into_temp_path(),
            count: self.count,
            largest: self.largest,
            hash: self.hash.finalize(),
        })
    }
}

/// Keep only one checked head per input, reusing its allocation.
struct Head {
    file: BufReader<File>,
    run: Run,
    data: Vec<u8>,
    key_len: usize,
    row: u64,
    pending: usize,
    hash: blake3::Hasher,
}

impl Head {
    fn open(run: Run) -> Result<Self> {
        Ok(Self {
            file: BufReader::with_capacity(CHUNK / 2, File::open(&run.path)?),
            run,
            data: Vec::new(),
            key_len: 0,
            row: 0,
            pending: 0,
            hash: blake3::Hasher::new(),
        })
    }

    fn advance(&mut self, tick: Tick<'_>) -> Result<bool> {
        if self.run.count == 0 {
            tick(self.pending)?;
            ensure!(
                self.hash.finalize() == self.run.hash,
                "Повреждён прогон сортировки"
            );
            return Ok(false);
        }
        let mut header = [0; 16];
        self.file.read_exact(&mut header)?;
        self.hash.update(&header);
        self.row = u64::from_le_bytes(header[..8].try_into()?);
        self.key_len = u32::from_le_bytes(header[8..12].try_into()?) as usize;
        let size = u32::from_le_bytes(header[12..].try_into()?) as usize;
        ensure!(
            self.key_len <= KEY_LIMIT
                && size <= MAX_FRAME
                && self.key_len + size <= self.run.largest,
            "Неверная запись прогона"
        );
        let len = self.key_len + size;
        if len > self.data.capacity() {
            self.data.try_reserve_exact(len - self.data.len())?;
        }
        self.data.resize(len, 0);
        self.pending += header.len();
        for piece in self.data.chunks_mut(CHUNK) {
            self.file.read_exact(piece)?;
            self.hash.update(piece);
            self.pending += piece.len();
            if self.pending >= CHUNK / 2 {
                tick(self.pending)?;
                self.pending = 0;
            }
        }
        if self.pending >= CHUNK / 2 {
            tick(self.pending)?;
            self.pending = 0;
        }
        self.run.count -= 1;
        Ok(true)
    }

    fn key(&self) -> (&[u8], u64) {
        (&self.data[..self.key_len], self.row)
    }
}

impl Ord for Head {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}
impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}
impl Eq for Head {}

pub(super) fn merge(
    runs: Vec<Run>,
    tick: Tick<'_>,
    mut visit: impl FnMut(&[u8], u64, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut heap = BinaryHeap::new();
    for run in runs {
        tick(0)?;
        let mut head = Head::open(run)?;
        if head.advance(tick)? {
            heap.push(Reverse(head));
        }
    }
    let mut consumed = 0usize;
    while let Some(Reverse(mut head)) = heap.pop() {
        visit(head.key().0, head.row, &head.data[head.key_len..])?;
        consumed += 1;
        if consumed.is_multiple_of(8192) {
            tick(0)?;
        }
        if head.advance(tick)? {
            heap.push(Reverse(head));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Entry {
    row: u64,
    start: u32,
    split: u32,
    end: u32,
}

struct Arena {
    data: Vec<u8>,
    entries: Vec<Entry>,
}

impl Arena {
    fn new(large: bool) -> Result<Self> {
        let mut data = Vec::new();
        let mut entries = Vec::new();
        data.try_reserve_exact(if large { 224 * MIB } else { 72 * MIB })?;
        entries.try_reserve_exact(if large { 4_000_000 } else { 1_000_000 })?;
        Ok(Self { data, entries })
    }

    fn full(&self, additional: usize) -> bool {
        self.data.len() + additional > self.data.capacity()
            || self.entries.len() == self.entries.capacity()
    }

    fn push(&mut self, row: u64, key: &[u8], payload: &[u8]) {
        let start = self.data.len() as u32;
        self.data.extend_from_slice(key);
        let split = self.data.len() as u32;
        self.data.extend_from_slice(payload);
        self.entries.push(Entry {
            row,
            start,
            split,
            end: self.data.len() as u32,
        });
    }

    fn drain(
        &mut self,
        tick: Tick<'_>,
        mut emit: impl FnMut(&[u8], u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let data = &self.data;
        let key = |entry: &Entry| &data[entry.start as usize..entry.split as usize];
        let mut heap = BinaryHeap::new();
        for (i, part) in self.entries.chunks_mut(PIECE).enumerate() {
            tick(0)?;
            part.sort_unstable_by(|a, b| key(a).cmp(key(b)).then(a.row.cmp(&b.row)));
            heap.push(Reverse((key(&part[0]), part[0].row, i * PIECE)));
        }
        let mut remaining = self.entries.len();
        while let Some(Reverse((bytes, row, position))) = heap.pop() {
            let item = self.entries[position];
            emit(
                bytes,
                row,
                &self.data[item.split as usize..item.end as usize],
            )?;
            remaining -= 1;
            if remaining.is_multiple_of(8192) {
                tick(0)?;
            }
            let next = position + 1;
            if !next.is_multiple_of(PIECE) && next < self.entries.len() {
                let item = &self.entries[next];
                heap.push(Reverse((key(item), item.row, next)));
            }
        }
        drop(heap);
        self.entries.clear();
        self.data.clear();
        Ok(())
    }

    fn spill(&mut self, work: &Work<'_>) -> Result<Run> {
        let mut out = Spool::new(work.dir)?;
        self.drain(work.tick, |k, row, data| out.push(k, row, data, work.tick))?;
        out.finish(work.tick)
    }
}

fn collapse(mut runs: Vec<Run>, work: &Work<'_>) -> Result<Vec<Run>> {
    let max = runs.iter().map(|run| run.largest).max().unwrap_or(1).max(1);
    let fan_in = (96 * MIB / max).clamp(2, FAN_IN);
    while runs.len() > fan_in {
        let mut inputs = runs.into_iter();
        runs = Vec::new();
        while inputs.len() != 0 {
            let chunk: Vec<_> = inputs.by_ref().take(fan_in).collect();
            let mut out = Spool::new(work.dir)?;
            merge(chunk, work.tick, |k, row, bytes| {
                out.push(k, row, bytes, work.tick)
            })?;
            runs.push(out.finish(work.tick)?);
        }
    }
    Ok(runs)
}

pub(super) fn external<S: RecordSource>(table: &Arc<S>, work: &Work<'_>) -> Result<Output> {
    external_in(table, work, Arena::new(work.large)?)
}

fn external_in<S: RecordSource>(
    table: &Arc<S>,
    work: &Work<'_>,
    mut arena: Arena,
) -> Result<Output> {
    let target = work.target;
    let tick = work.tick;
    let mut runs = Vec::new();
    {
        let mut reader = crate::cache::cursor(table, true, || tick(0))?;
        reader.set_sequential(true);
        let mut key = Vec::new();
        let mut payload = Vec::new();
        let mut offset = 0;
        let mut pending = 0;
        for row in 0..target.rows {
            let record = reader
                .read_at(offset)?
                .context("Источник короче карты строк")?;
            offset = record.next_offset;
            pending += record.bytes.len();
            if row >= target.skip {
                target
                    .spec
                    .encode(table.as_ref(), record, row, None, &mut key)?;
                if work.pages {
                    pages::frame(record, &mut payload)?;
                }
                if arena.full(key.len() + payload.len()) {
                    ensure!(runs.len() < 65_536, "Слишком много прогонов");
                    runs.push(arena.spill(work)?);
                }
                arena.push(row, &key, &payload);
            }
            if pending >= CHUNK || row.is_multiple_of(8192) {
                tick(pending)?;
                pending = 0;
                work.report(row, false);
            }
        }
        tick(pending)?;
        ensure!(offset == table.end_offset(), "Изменились границы таблицы");
    }
    let mut output = Output::new(target, work.pages)?;
    let mut done = 0u64;
    let mut emit = |_: &[u8], row: u64, bytes: &[u8]| {
        output.push(row, bytes, tick)?;
        done += 1;
        if done.is_multiple_of(8192) {
            work.report(done, true);
        }
        Ok(())
    };
    if runs.is_empty() {
        arena.drain(tick, emit)?;
    } else {
        if !arena.entries.is_empty() {
            runs.push(arena.spill(work)?);
        }
        drop(arena);
        merge(collapse(runs, work)?, tick, &mut emit)?;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{build, BuildProgress, IoScheduler, Layout};
    use crate::jobs::{run_index, IoMode, JobControl};
    use crate::sort::{Comparison, SortKey, SortOrigin, SortSpec, View};
    use crate::sql::SqlDump;
    use crate::storage::{CsvOptions, Encoding, Source};
    use std::cell::Cell;
    use std::fs;
    use std::sync::{Mutex, RwLock};

    fn check_both_paths<S: RecordSource>(
        table: &Arc<S>,
        map: &RwLock<crate::index::SparseIndex>,
        rows: u64,
    ) {
        let control = JobControl::new(IoMode::Fast);
        build(
            table.clone(),
            rows,
            &IoScheduler::default(),
            &control,
            &BuildProgress::default(),
        )
        .unwrap();
        let layout = Layout::new(table.as_ref()).unwrap();
        let target = super::super::Target::new(
            layout,
            SortSpec {
                keys: vec![SortKey {
                    comparison: Comparison::Number,
                    ..Default::default()
                }],
                header: false,
            },
            rows,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let peak = Cell::new(0);
        let tick = |_| {
            peak.set(peak.get().max(fs::read_dir(dir.path())?.count()));
            Ok(())
        };
        let progress = Mutex::default();
        let work = Work {
            target: &target,
            dir: dir.path(),
            tick: &tick,
            progress: &progress,
            pages: true,
            large: false,
        };
        let tiny = || Arena {
            data: Vec::with_capacity(256),
            entries: Vec::with_capacity(3),
        };
        let mut expected = (0..rows).collect::<Vec<_>>();
        expected.sort_by(|a, b| (a % 7).cmp(&(b % 7)).then(a.cmp(b)));
        let inspect = |origin| {
            let order = Arc::new(target.load(origin, &tick).unwrap());
            assert!(order.has_pages());
            let view =
                View::project(order, table, map, &Default::default(), None, &control).unwrap();
            let mut ids = Vec::new();
            view.visit(table, map, 0..rows, tick, |row, frame| {
                assert_eq!(table.decode(frame)?[0], (row % 7).to_string());
                ids.push(row);
                Ok(())
            })
            .unwrap();
            assert_eq!(ids, expected);
        };
        external_in(table, &work, tiny())
            .unwrap()
            .publish(&target, &tick)
            .unwrap();
        assert!(peak.get() > FAN_IN, "only {} runs", peak.get());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        inspect(SortOrigin::External);

        super::super::dictionary::distribute(table, &work)
            .unwrap()
            .publish(&target, &tick)
            .unwrap();
        inspect(SortOrigin::Dictionary);

        let output = target.layout.paths.primary.join(&target.name);
        let intact = fs::read(&output).unwrap();
        let cancel = JobControl::new(IoMode::Fast);
        // Wait until the first multi-pass merge starts consuming its input runs.
        let maximum = Cell::new(0);
        let wait_for_merge = |_| {
            let count = fs::read_dir(dir.path())?.count();
            if maximum.get() > FAN_IN && count < maximum.get() {
                cancel.cancel();
            }
            maximum.set(maximum.get().max(count));
            cancel.checkpoint(0)
        };
        let work = Work {
            tick: &wait_for_merge,
            ..work
        };
        let result = external_in(table, &work, tiny());
        assert!(result.err().unwrap().to_string().contains("отменена"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(fs::read(output).unwrap(), intact);
    }

    #[test]
    fn forced_multi_pass_merge_matches_stable_dictionary_on_csv_and_sql() {
        const ROWS: u64 = 120;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.csv");
        let csv = (0..ROWS)
            .map(|row| format!("{},row-{row}\n", row % 7))
            .collect::<String>();
        fs::write(&path, csv).unwrap();
        let table = Source::open(&path, CsvOptions::default()).unwrap();
        let nav = Arc::new(RwLock::new(crate::index::SparseIndex::open(&table)));
        run_index(
            table.clone(),
            nav.clone(),
            Arc::new(JobControl::new(IoMode::Fast)),
            Arc::default(),
        )
        .unwrap();
        check_both_paths(&table, &nav, ROWS);

        let path = dir.path().join("runs.sql");
        let tuples = (0..ROWS)
            .map(|row| format!("({},'row-{row}')", row % 7))
            .collect::<Vec<_>>();
        fs::write(
            &path,
            format!(
                "CREATE TABLE t (v INT, id TEXT); INSERT INTO t VALUES {};",
                tuples.join(",")
            ),
        )
        .unwrap();
        let dump = SqlDump::open(&path, Encoding::Utf8).unwrap();
        let table = &dump.tables()[0];
        check_both_paths(table, &RwLock::new(table.navigation()), ROWS);
    }
}
