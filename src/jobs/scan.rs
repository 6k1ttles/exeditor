//! One sequential file reader, bounded parallel CSV work, one ordered reducer.
//! Each lane owns exactly one reusable block. Workers never touch the file,
//! navigation lock, result list, bandwidth clock or mutable edit buffer.

use super::{check_control, JobControl, Matcher, IO_BATCH, ROW_BATCH};
use crate::csv::scan::{self, Framer};
use crate::delta::DeltaSnapshot;
use crate::records::{RecordSource, RowPosition};
use crate::storage::{Reader, Source};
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
        let mut framer = Framer::default();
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
        matcher: Option<&Matcher>,
        scratch: &mut Vec<u8>,
    ) -> Result<()> {
        scan::visit(
            &self.bytes,
            self.base,
            self.base + self.bytes.len() as u64 == source.len,
            self.quote_free,
            &source.options,
            |record| {
                if self.ends.len().is_multiple_of(ROW_BATCH) {
                    ensure!(!control.is_cancelled(), "Операция отменена");
                }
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
        matcher: &Matcher,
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
            self.selected[i] = u8::from(matcher.matches(&fields));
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
        matcher: Option<&'scope Matcher>,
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
    matcher: Option<&Matcher>,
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
    if lanes == 1 || source.len - offset <= IO_BATCH as u64 {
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
}
