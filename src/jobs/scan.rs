//! One sequential file reader, bounded parallel CSV work, one ordered reducer.
//! Each lane owns exactly one reusable block. Workers never touch the file,
//! navigation lock, result list, bandwidth clock or mutable edit buffer.

use super::{check_control, JobControl, IO_BATCH};
use crate::csv::scan::{self, Framer};
use crate::delta::DeltaSnapshot;
use crate::filter::CompiledFilter;
use crate::records::{RecordSource, RowPosition};
use crate::storage::{CsvDialect, Reader, Source};
use anyhow::{ensure, Context, Result};
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;

/// Bound the number of simultaneous decoders, including their worst-case
/// scratch space for a long Windows-1251 field.
const MAX_LANES: usize = 8;

/// All row indices here are relative until the coordinator receives the block.
/// Ends are absolute, so the sparse index can sample them without conversion.
#[derive(Default)]
pub(super) struct Block {
    base: u64,
    bytes: Vec<u8>,
    quote_free: bool,
    pub(super) ends: Vec<u64>,
    pub(super) selected: Vec<u8>,
}

impl Block {
    /// Copy sequential pieces up to the last safe LF. Leave the suffix in the
    /// mapping for the next block. Only a record crossing every candidate LF
    /// can grow this buffer beyond the usual 256 KiB.
    fn fill(
        &mut self,
        source: &Source,
        reader: &mut Reader,
        control: &JobControl,
        mut offset: u64,
    ) -> Result<u64> {
        self.base = offset;
        self.bytes.clear();
        self.ends.clear();
        self.selected.clear();
        let mut framer = Framer::new(source.options.dialect == CsvDialect::Literal);
        loop {
            check_control(control)?;
            let window = reader.window_from(offset)?;
            let piece = &window[..window.len().min(IO_BATCH)];
            let eof = offset + piece.len() as u64 == source.len;
            let split = framer.split(piece, eof);
            let take = split.unwrap_or(piece.len());
            // Bound retained capacity when a single record barely exceeds a
            // power of two. At most one unfinished record precedes this piece.
            let needed = self.bytes.len() + take;
            if needed > self.bytes.capacity() {
                let cap = source.options.max_record_bytes.saturating_add(IO_BATCH + 1);
                let target = self.bytes.capacity().saturating_mul(2).max(needed).min(cap);
                self.bytes.reserve_exact(target - self.bytes.len());
            }
            self.bytes.extend_from_slice(&piece[..take]);
            offset += take as u64;
            control.checkpoint(take)?;
            if split.is_some() {
                self.quote_free = framer.quote_free();
                return Ok(offset);
            }
            // The possible CR of a split CRLF does not count towards the limit.
            let payload = self.bytes.len() - usize::from(self.bytes.last() == Some(&b'\r'));
            scan::check_length(self.base, payload, source.options.max_record_bytes)?;
        }
    }

    /// The original predicate is independent of row ordinals. Keeping a byte
    /// per result lets ordered reduction patch just the rows present in delta.
    fn parse(
        &mut self,
        source: &Source,
        control: &JobControl,
        matcher: Option<&CompiledFilter>,
        scratch: &mut Vec<u8>,
    ) -> Result<()> {
        scan::visit(
            &self.bytes,
            self.base,
            self.base + self.bytes.len() as u64 == source.len,
            self.quote_free,
            &source.options,
            |record| {
                ensure!(!control.is_cancelled(), "Операция отменена");
                if let Some(matcher) = matcher {
                    let matched = matcher.matches_original(source, record, scratch)?;
                    self.selected.push(u8::from(matched));
                }
                self.ends.push(record.next_offset);
                Ok(())
            },
        )
    }

    /// Position of a local row, or of the following block at the upper bound.
    pub(super) fn offset(&self, local: usize) -> u64 {
        if local == 0 {
            self.base
        } else {
            self.ends[local - 1]
        }
    }

    /// Replace the predicate once per edited row, including both newly
    /// matching rows and rows whose original match has been removed.
    pub(super) fn overlay(
        &mut self,
        first: u64,
        source: &Source,
        matcher: &CompiledFilter,
        delta: &DeltaSnapshot,
        control: &JobControl,
    ) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        let end = first + self.ends.len() as u64;
        let mut previous = None;
        for (&(row, _), _) in delta.range((first, 0)..(end, 0)) {
            if previous == Some(row) {
                continue;
            }
            check_control(control)?;
            previous = Some(row);
            let i = (row - first) as usize;
            let start = self.offset(i);
            let span =
                &self.bytes[(start - self.base) as usize..(self.ends[i] - self.base) as usize];
            let fields = source.fields_with_edits(row, scan::view(start, span), delta)?;
            self.selected[i] = u8::from(matcher.matches_edited(source, &fields)?);
        }
        Ok(())
    }
}

struct Lane {
    input: SyncSender<Block>,
    output: Receiver<(Block, Result<()>)>,
}

impl Lane {
    fn spawn<'scope, 'env>(
        scope: &'scope thread::Scope<'scope, 'env>,
        source: &'scope Source,
        control: &'scope JobControl,
        matcher: Option<&'scope CompiledFilter>,
    ) -> Result<Self> {
        let (input, tasks) = mpsc::sync_channel::<Block>(1);
        let (results, output) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("csv-scan".into())
            .spawn_scoped(scope, move || {
                let mut scratch = Vec::new();
                while let Ok(mut block) = tasks.recv() {
                    let result = block.parse(source, control, matcher, &mut scratch);
                    #[cfg(test)]
                    if let Some(after_parse) = &control.after_block_parse {
                        after_parse(block.base);
                    }
                    if results.send((block, result)).is_err() {
                        break;
                    }
                }
            })
            .context("Не удалось запустить поток разбора CSV")?;
        Ok(Self { input, output })
    }

    fn send(&self, block: Block) -> Result<()> {
        self.input
            .send(block)
            .map_err(|_| anyhow::anyhow!("Поток разбора CSV остановлен"))
    }
}

/// Scan from a known contiguous prefix. Only the coordinator assigns absolute
/// row numbers. A faster lane cannot publish past a slow or malformed block.
/// Dropping the channels on error lets the scoped workers exit before return.
pub(super) fn run(
    source: &Source,
    reader: &mut Reader,
    control: &JobControl,
    mut first: RowPosition,
    matcher: Option<&CompiledFilter>,
    mut consume: impl FnMut(RowPosition, &mut Block) -> Result<()>,
) -> Result<()> {
    check_control(control)?;
    ensure!(
        first.offset <= source.len,
        "Индекс выходит за границы файла"
    );
    let mut offset = first.offset;
    if offset == source.len {
        return Ok(());
    }
    let mut reduce = |block: &mut Block, result: Result<()>| -> Result<()> {
        check_control(control)?;
        result.with_context(|| format!("Строка {}", first.row + block.ends.len() as u64 + 1))?;
        ensure!(block.base == first.offset, "Нарушен порядок блоков CSV");
        consume(first, block)?;
        first.row += block.ends.len() as u64;
        first.offset += block.bytes.len() as u64;
        Ok(())
    };

    let lanes = thread::available_parallelism()
        .map_or(1, usize::from)
        .saturating_sub(1)
        .clamp(1, MAX_LANES);
    #[cfg(test)]
    let lanes = if control.after_block_parse.is_some() {
        2
    } else {
        lanes
    };
    // Admit the peak for each lane before allocating its first reusable
    // block. Indexing has no cell decoder. A search also needs Unicode,
    // regex and folding scratch space per worker.
    let budget = &source.policy().budget;
    let wanted = lanes.min((source.len - offset).div_ceil(IO_BATCH as u64) as usize);
    let mut tickets = Vec::with_capacity(wanted);
    for _ in 0..wanted {
        let record = source.options.max_record_bytes;
        let ticket = if let Some(plan) = matcher {
            // Complete records may need both decoded cells and another
            // Unicode payload with quoting and case conversion.
            let buffers = if plan.needs_record() { 12 } else { 7 };
            budget.reserve(
                record
                    .saturating_mul(buffers)
                    .saturating_add(12 * super::MIB),
            )
        } else {
            budget.heavy(record.saturating_add(8 * super::MIB))
        };
        match ticket {
            Ok(slot) => tickets.push(slot),
            Err(_) if !tickets.is_empty() => break,
            Err(error) => return Err(error),
        }
    }
    let lanes = tickets.len();
    if lanes == 1 {
        let mut block = Block::default();
        let mut scratch = Vec::new();
        while offset < source.len {
            offset = block.fill(source, reader, control, offset)?;
            let result = block.parse(source, control, matcher, &mut scratch);
            reduce(&mut block, result)?;
        }
        return Ok(());
    }

    thread::scope(|scope| {
        let mut pending = VecDeque::with_capacity(lanes);
        while pending.len() < lanes && offset < source.len {
            let mut block = Block::default();
            offset = block.fill(source, reader, control, offset)?;
            let lane = Lane::spawn(scope, source, control, matcher)?;
            lane.send(block)?;
            pending.push_back(lane);
        }
        while let Some(lane) = pending.pop_front() {
            let (mut block, result) = lane.output.recv().context("Поток разбора CSV остановлен")?;
            reduce(&mut block, result)?;
            if offset < source.len {
                offset = block.fill(source, reader, control, offset)?;
                lane.send(block)?;
                pending.push_back(lane);
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{NavigationStatus, SparseIndex};
    use crate::jobs::{run_index, IoMode, JobProgress};
    use crate::storage::CsvOptions;
    use std::fs;
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Duration;

    #[test]
    fn early_lane_blocks_publication_across_pause_and_cancel() {
        const TIMEOUT: Duration = Duration::from_secs(5);
        for cancel in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("ordered.csv");
            fs::write(&path, b"a,b\n".repeat(2 * IO_BATCH / 4)).unwrap();
            let source = Source::open(&path, CsvOptions::default()).unwrap();
            let index = Arc::new(RwLock::new(SparseIndex::open(&source)));
            let progress = Arc::<Mutex<JobProgress>>::default();
            let (release, gate) = mpsc::channel();
            let gate = Mutex::new(gate);
            let (parsed, observed) = mpsc::channel();
            let mut control = JobControl::new(IoMode::Fast);
            control.after_block_parse = Some(Box::new(move |offset| {
                if offset == 0 {
                    gate.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
                }
                parsed.send(offset).unwrap();
            }));
            let control = Arc::new(control);
            let (finished, outcome) = mpsc::channel();
            let worker = thread::spawn({
                let (index, control, progress) = (index.clone(), control.clone(), progress.clone());
                move || {
                    finished
                        .send(run_index(source, index, control, progress))
                        .unwrap()
                }
            });
            let first_parsed = observed.recv_timeout(TIMEOUT);
            let before_pause = index.read().unwrap().scanned_bytes();
            control.set_paused(true);
            release.send(()).unwrap();
            let second_parsed = observed.recv_timeout(TIMEOUT);
            let while_paused = outcome.recv_timeout(Duration::from_millis(100));
            let paused_bytes = index.read().unwrap().scanned_bytes();
            if cancel {
                control.cancel();
            } else {
                control.set_paused(false);
            }
            let result = if matches!(while_paused, Err(mpsc::RecvTimeoutError::Timeout)) {
                outcome.recv_timeout(TIMEOUT).unwrap()
            } else {
                panic!("job finished during pause: {while_paused:?}");
            };
            worker.join().unwrap();
            assert_eq!(first_parsed.unwrap(), IO_BATCH as u64);
            assert_eq!(second_parsed.unwrap(), 0);
            assert_eq!((before_pause, paused_bytes), (0, 0));
            let index = index.read().unwrap();
            let progress = progress.lock().unwrap();
            assert!(progress.done);
            if cancel {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("Операция отменена"));
                assert!(progress.error.is_some());
                assert!(!index.complete());
                assert!(!temp.path().join(".exeditor").exists());
            } else {
                result.unwrap();
                assert_eq!(index.rows(), (2 * IO_BATCH / 4) as u64);
                assert_eq!(index.scanned_bytes(), (2 * IO_BATCH) as u64);
                assert_eq!(
                    index.anchor((IO_BATCH / 4) as u64),
                    ((IO_BATCH / 4) as u64, IO_BATCH as u64)
                );
                assert_eq!(index.navigation(), NavigationStatus::Saved);
            }
        }
    }

    #[test]
    fn csv_search_merges_live_edits_and_undo_redo_on_both_sides_of_publication() {
        verify_live_edits(false);
    }

    #[test]
    fn record_search_merges_live_edits_and_keeps_the_persisted_mask_clean() {
        verify_live_edits(true);
    }

    fn verify_live_edits(record_filter: bool) {
        use crate::delta::DeltaBuffer;
        use crate::filter::{Condition, Operator};
        use crate::jobs::{run_search, SearchOrigin, SearchState};
        use crate::records::RecordCursor;

        const TIMEOUT: Duration = Duration::from_secs(5);
        const WIDTH: usize = b"keep,no\n".len();
        let rows_per_block = (IO_BATCH / WIDTH) as u64;
        let future = rows_per_block + 64;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.csv");
        let mut bytes = b"keep,no\n".repeat(2 * rows_per_block as usize);
        let start = future as usize * WIDTH;
        bytes[start..start + 4].copy_from_slice(b"miss");
        fs::write(&path, bytes).unwrap();
        let source = Source::open(&path, CsvOptions::default()).unwrap();
        let plan = CompiledFilter::compile(vec![vec![
            Condition {
                columns: if record_filter { vec![] } else { vec![0] },
                operator: if record_filter {
                    Operator::RecordContains
                } else {
                    Operator::Equals
                },
                value: if record_filter { "keep," } else { "keep" }.into(),
                case_sensitive: true,
            },
            Condition {
                columns: vec![1],
                operator: Operator::NotEquals,
                value: "xx".into(),
                case_sensitive: true,
            },
        ]])
        .unwrap();
        let state = Arc::<Mutex<SearchState>>::default();
        let update = |delta: &DeltaBuffer| {
            let (row, _) = delta.last_change().unwrap();
            let mut cursor = source.cursor();
            let original = cursor.read_at(row * WIDTH as u64).unwrap().unwrap();
            let fields = source
                .fields_with_edits(row, original, &delta.snapshot_row(row))
                .unwrap();
            state
                .lock()
                .unwrap()
                .revise(row, plan.matches(&fields))
                .unwrap();
        };
        let mut delta = DeltaBuffer::new(4096, 4096);
        delta.set(64, 0, "keep", "miss".into()).unwrap();
        let launch = delta.snapshot();
        delta.set(65, 0, "keep", "miss".into()).unwrap();
        update(&delta);

        let (entered, paused) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        let mut control = JobControl::new(IoMode::Fast);
        control.after_block_parse = Some(Box::new(move |offset| {
            if offset == IO_BATCH as u64 {
                entered.send(()).unwrap();
                let _ = gate.lock().unwrap().recv_timeout(TIMEOUT);
            }
        }));
        let index = Arc::new(RwLock::new(SparseIndex::open(&source)));
        let worker = thread::spawn({
            let (source, plan, state) = (source.clone(), plan.clone(), state.clone());
            move || run_search(source, index, launch, plan, 0, Arc::new(control), state)
        });
        paused.recv_timeout(TIMEOUT).unwrap();
        let deadline = std::time::Instant::now() + TIMEOUT;
        while state.lock().unwrap().bitmap.rows() < rows_per_block {
            assert!(
                std::time::Instant::now() < deadline,
                "first block did not publish"
            );
            thread::sleep(Duration::from_millis(1));
        }
        {
            let state = state.lock().unwrap();
            assert_eq!(state.bitmap.rows(), rows_per_block);
            assert_eq!(state.bitmap.get(64), Some(false));
            assert_eq!(state.bitmap.get(65), Some(false));
            assert_eq!(state.bitmap.get(future), None);
            assert!(!state.progress.done);
        }
        assert!(delta.undo());
        update(&delta);
        assert_eq!(state.lock().unwrap().bitmap.get(65), Some(true));
        assert!(delta.undo());
        assert!(delta.is_empty());
        update(&delta);
        assert_eq!(state.lock().unwrap().bitmap.get(64), Some(true));
        assert!(delta.redo());
        update(&delta);
        assert_eq!(state.lock().unwrap().bitmap.get(64), Some(false));
        delta.set(future, 0, "miss", "keep".into()).unwrap();
        update(&delta);
        delta.set(future, 1, "no", "xx".into()).unwrap();
        update(&delta);
        assert!(delta.undo());
        update(&delta);
        assert!(delta.redo());
        update(&delta);
        assert!(delta.undo());
        update(&delta);
        resume.send(()).unwrap();
        worker.join().unwrap().unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.bitmap.get(future), Some(true));
        assert_eq!(state.bitmap.get(64), Some(false));
        assert_eq!(state.bitmap.get(65), Some(true));
        assert_eq!(state.bitmap.count(), 2 * rows_per_block - 1);
        assert_eq!(state.bitmap.count(), state.progress.matches);
        assert!(state.progress.done);
        assert!(state.hits.is_empty());
        drop(state);

        let reopened = Source::open(&path, CsvOptions::default()).unwrap();
        let index = Arc::new(RwLock::new(SparseIndex::open(&reopened)));
        let control = Arc::new(JobControl::new(IoMode::Fast));
        if index.read().unwrap().needs_index_job() {
            run_index(
                reopened.clone(),
                index.clone(),
                control.clone(),
                Arc::default(),
            )
            .unwrap();
        }
        let clean = Arc::<Mutex<SearchState>>::default();
        run_search(
            reopened,
            index,
            Default::default(),
            plan,
            0,
            control,
            clean.clone(),
        )
        .unwrap();
        let clean = clean.lock().unwrap();
        assert_eq!(clean.origin, SearchOrigin::Mask);
        assert_eq!(clean.bitmap.get(64), Some(true));
        assert_eq!(clean.bitmap.get(65), Some(true));
        assert_eq!(clean.bitmap.get(future), Some(false));
        assert_eq!(clean.bitmap.count(), 2 * rows_per_block - 1);
    }
}
