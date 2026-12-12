//! Cancellable jobs with a single ordered reader per background operation.
//! CSV blocks are decoded in parallel. Export keeps a sequential writer.

mod scan;
mod table;

pub use table::{run_sql_export, run_table_search};

use crate::csv::{encode_record, UTF8_BOM};
use crate::delta::DeltaSnapshot;
use crate::index::{NavigationStatus, SparseIndex};
use crate::records::{RecordCursor, RecordRef, RecordSource, RowPosition};
use crate::storage::{Encoding, Reader, Source};
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const IO_BATCH: usize = 256 * 1024;
const ROW_BATCH: usize = 4096;
const PUBLISH_INTERVAL: Duration = Duration::from_millis(50);
const CONTROL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IoMode {
    Quiet = 0,
    Balanced = 1,
    Fast = 2,
}

/// A cooperative bandwidth limiter. It limits application throughput, not disk utilization:
/// OS readahead, storage latency, other processes and writeback remain outside its control.
pub struct JobControl {
    cancelled: AtomicBool,
    paused: AtomicBool,
    mode: AtomicU8,
    clock: Mutex<Instant>,
    #[cfg(test)]
    after_block_parse: Option<Box<dyn Fn(u64) + Send + Sync>>,
}

impl JobControl {
    pub fn new(mode: IoMode) -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            mode: AtomicU8::new(mode as u8),
            clock: Mutex::new(Instant::now()),
            #[cfg(test)]
            after_block_parse: None,
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn set_mode(&self, mode: IoMode) {
        self.mode.store(mode as u8, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Account for a small completed batch, then wait in interruptible 20 ms slices.
    /// Zero-byte calls are cheap cancellation checks unless paused.
    pub fn checkpoint(&self, bytes: usize) -> Result<()> {
        let mut mode = self.mode.load(Ordering::Relaxed);
        let mut deadline = {
            let mut last = self.clock.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(*last);
            let required = duration_for(bytes, mode);
            // Never accumulate idle-time credits: a resumed job must not burst at full speed.
            let deadline = now + required.saturating_sub(elapsed);
            *last = deadline;
            deadline
        };
        loop {
            if self.is_cancelled() {
                bail!("Операция отменена");
            }
            if self.is_paused() {
                thread::sleep(CONTROL_INTERVAL);
                continue;
            }
            let current_mode = self.mode.load(Ordering::Relaxed);
            if current_mode != mode {
                // Changes take effect promptly even during a long record's throttle wait.
                mode = current_mode;
                deadline = Instant::now() + duration_for(bytes, mode);
            }
            let now = Instant::now();
            if now >= deadline {
                *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = now;
                return Ok(());
            }
            thread::sleep((deadline - now).min(CONTROL_INTERVAL));
        }
    }
}

fn duration_for(bytes: usize, mode: u8) -> Duration {
    let rate = match mode {
        0 => 8 * MIB,
        1 => 40 * MIB,
        _ => return Duration::ZERO,
    };
    Duration::from_secs_f64(bytes as f64 / rate as f64)
}

#[derive(Clone, Debug, Default)]
pub struct JobProgress {
    pub bytes: u64,
    pub rows: u64,
    pub matches: u64,
    pub done: bool,
    pub error: Option<String>,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct SearchQuery {
    pub text: String,
    pub column: Option<usize>,
    pub case_sensitive: bool,
}

/// Search results retain the original table position through filtering.
pub use crate::records::RowPosition as SearchHit;

#[derive(Default)]
pub struct SearchState {
    pub progress: JobProgress,
    pub hits: Vec<SearchHit>,
}

struct Matcher {
    query: SearchQuery,
    needle: String,
}

impl Matcher {
    fn new(query: SearchQuery) -> Self {
        let needle = if query.case_sensitive {
            query.text.clone()
        } else {
            query.text.to_lowercase()
        };
        Self { query, needle }
    }

    fn matches(&self, fields: &[String]) -> bool {
        if self.needle.is_empty() {
            return true;
        }
        let contains = |value: &String| {
            if self.query.case_sensitive {
                memchr::memmem::find(value.as_bytes(), self.needle.as_bytes()).is_some()
            } else {
                value.to_lowercase().contains(&self.needle)
            }
        };
        match self.query.column {
            Some(column) => fields.get(column).is_some_and(contains),
            None => fields.iter().any(contains),
        }
    }

    /// Evaluate immutable source bytes. Plain UTF-8 rows avoid per-cell
    /// allocations. Each lane reuses its own scratch space for ASCII folding.
    fn matches_original(
        &self,
        source: &Source,
        record: RecordRef<'_>,
        scratch: &mut Vec<u8>,
    ) -> Result<bool> {
        let delimiter = source.options.delimiter;
        if source.options.encoding == Encoding::Utf8 {
            let bytes = if record.offset == 0 {
                record.bytes.strip_prefix(UTF8_BOM).unwrap_or(record.bytes)
            } else {
                record.bytes
            };
            if self.plain_eligible(bytes, delimiter)? {
                return Ok(self.matches_plain(bytes, delimiter, scratch));
            }
        }
        Ok(self.matches(&source.decode(record)?))
    }

    fn matches_plain(&self, record: &[u8], delimiter: u8, scratch: &mut Vec<u8>) -> bool {
        if self.needle.is_empty() {
            return true;
        }
        if self.needle.as_bytes().contains(&delimiter) {
            return false;
        }
        let Some(haystack) = self.plain_haystack(record, delimiter) else {
            return false;
        };
        let exact = memchr::memmem::find(haystack, self.needle.as_bytes()).is_some();
        if exact || self.query.case_sensitive {
            return exact;
        }
        scratch.clear();
        scratch.extend_from_slice(haystack);
        scratch.make_ascii_lowercase();
        memchr::memmem::find(scratch, self.needle.as_bytes()).is_some()
    }

    fn plain_eligible(&self, record: &[u8], delimiter: u8) -> Result<bool> {
        if memchr::memchr2(b'"', b'\r', record).is_some()
            || (!self.query.case_sensitive
                && !self.needle.is_empty()
                && (delimiter.is_ascii_alphabetic()
                    || !record.is_ascii()
                    || !self.needle.is_ascii()))
        {
            return Ok(false);
        }
        std::str::from_utf8(record).context("Некорректный UTF-8")?;
        if memchr::memchr_iter(delimiter, record).count() >= crate::csv::MAX_FIELDS {
            bail!("Слишком много столбцов в записи");
        }
        Ok(true)
    }

    fn plain_haystack<'a>(&self, record: &'a [u8], delimiter: u8) -> Option<&'a [u8]> {
        match self.query.column {
            Some(column) => record.split(|byte| *byte == delimiter).nth(column),
            None => Some(record),
        }
    }
}

fn has_delta(delta: &DeltaSnapshot, row: u64) -> bool {
    delta.range((row, 0)..=(row, usize::MAX)).next().is_some()
}

fn finish(progress: &mut JobProgress, result: &Result<()>) {
    progress.done = true;
    progress.error = result.as_ref().err().map(|error| format!("{error:#}"));
}

fn publish(target: &Mutex<JobProgress>, value: &JobProgress) {
    *target.lock().unwrap_or_else(|e| e.into_inner()) = value.clone();
}

/// Publish only a contiguous, complete map. Persistence is best effort, since
/// a read-only CSV directory must still allow navigation and search.
fn finish_index(
    source: &Source,
    index: &RwLock<SparseIndex>,
    reader: &Reader,
    control: &JobControl,
) -> Result<()> {
    check_control(control)?;
    source.validate()?;
    let snapshot = {
        let mut current = index.write().unwrap_or_else(|e| e.into_inner());
        if current.scanned_bytes() != source.len {
            bail!("Индекс не покрывает весь CSV");
        }
        current.finish();
        if current.navigation() != NavigationStatus::Pending {
            return Ok(());
        }
        current.clone()
    };
    let saved = snapshot.persist(source, reader.content_digest()).is_ok();
    index
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .record_persistence(saved);
    source.validate()
}

/// Continue a partial index, or validate a portable cache in the background.
pub fn run_index(
    source: Arc<Source>,
    index: Arc<RwLock<SparseIndex>>,
    control: Arc<JobControl>,
    progress: Arc<Mutex<JobProgress>>,
) -> Result<()> {
    let mut status = JobProgress::default();
    publish(&progress, &status);
    let result = (|| {
        source.validate()?;
        check_control(&control)?;
        let (row, offset, pending) = {
            let current = index.read().unwrap_or_else(|e| e.into_inner());
            (
                current.rows(),
                current.scanned_bytes(),
                current.navigation() == NavigationStatus::Pending,
            )
        };
        if pending && source.version.is_none() {
            let verified = SparseIndex::verify_cached(&source, |bytes| {
                control.checkpoint(bytes)?;
                status.bytes += bytes as u64;
                publish(&progress, &status);
                Ok(())
            })?;
            if let Some(restored) = verified {
                status.rows = restored.rows();
                *index.write().unwrap_or_else(|e| e.into_inner()) = restored;
                return Ok(());
            }
        }
        status.rows = row;
        status.bytes = offset;
        let mut reader = source.reader();
        reader.set_sequential(true);
        if pending && source.version.is_none() {
            reader.hash_prefix(offset, |bytes| control.checkpoint(bytes))?;
        }
        let mut last_publish = Instant::now();
        scan::run(
            &source,
            &mut reader,
            &control,
            RowPosition { row, offset },
            None,
            |first, block| {
                index
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .observe_batch(first, &block.ends);
                status.rows = first.row + block.ends.len() as u64;
                status.bytes = block.offset(block.ends.len());
                if last_publish.elapsed() >= PUBLISH_INTERVAL {
                    publish(&progress, &status);
                    last_publish = Instant::now();
                }
                Ok(())
            },
        )?;
        finish_index(&source, &index, &reader, &control)
    })();
    finish(&mut status, &result);
    publish(&progress, &status);
    result
}

fn check_control(control: &JobControl) -> Result<()> {
    if control.is_cancelled() || control.is_paused() {
        control.checkpoint(0)?;
    }
    Ok(())
}

/// Searches decoded cells, including an immutable snapshot of unsaved edits.
/// The result list is bounded, but scanning and total counting continue after its cap.
pub fn run_search(
    source: Arc<Source>,
    index: Arc<RwLock<SparseIndex>>,
    delta: DeltaSnapshot,
    query: SearchQuery,
    max_hits: usize,
    control: Arc<JobControl>,
    state: Arc<Mutex<SearchState>>,
) -> Result<()> {
    *state.lock().unwrap_or_else(|e| e.into_inner()) = SearchState::default();
    let mut status = JobProgress::default();
    let mut pending_hits = Vec::with_capacity(ROW_BATCH.min(max_hits));
    let mut retained = 0usize;
    let result = (|| {
        source.validate()?;
        let matcher = Matcher::new(query);
        let mut reader = source.reader();
        reader.set_sequential(true);
        let (building, pending) = {
            let current = index.read().unwrap_or_else(|e| e.into_inner());
            (
                current.needs_index_job(),
                current.navigation() == NavigationStatus::Pending,
            )
        };
        if pending && source.version.is_none() {
            reader.hash_prefix(0, |bytes| control.checkpoint(bytes))?;
        }
        let mut last_publish = Instant::now();
        scan::run(
            &source,
            &mut reader,
            &control,
            RowPosition::default(),
            Some(&matcher),
            |first, block| {
                block.overlay(first.row, &source, &matcher, &delta, &control)?;
                if building {
                    index
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .observe_batch(first, &block.ends);
                }
                let mut hits = memchr::memchr_iter(1, &block.selected);
                for i in hits.by_ref().take(max_hits - retained) {
                    pending_hits.push(SearchHit {
                        row: first.row + i as u64,
                        offset: block.offset(i),
                    });
                    retained += 1;
                    status.matches += 1;
                }
                // Count even after the bounded result list has filled.
                status.matches += hits.count() as u64;
                status.truncated = status.matches > max_hits as u64;
                status.rows = first.row + block.ends.len() as u64;
                status.bytes = block.offset(block.ends.len());
                if last_publish.elapsed() >= PUBLISH_INTERVAL || pending_hits.len() >= ROW_BATCH {
                    publish_search(&state, &status, &mut pending_hits, max_hits);
                    last_publish = Instant::now();
                }
                Ok(())
            },
        )?;
        if building {
            finish_index(&source, &index, &reader, &control)
        } else {
            source.validate()
        }
    })();
    finish(&mut status, &result);
    publish_search(&state, &status, &mut pending_hits, max_hits);
    result
}

fn publish_search(
    state: &Mutex<SearchState>,
    status: &JobProgress,
    hits: &mut Vec<SearchHit>,
    max_hits: usize,
) {
    let mut shared = state.lock().unwrap_or_else(|e| e.into_inner());
    let required = shared.hits.len() + hits.len();
    if required > shared.hits.capacity() {
        // Grow geometrically without allocating beyond the result budget.
        let desired = required
            .max(shared.hits.capacity().saturating_mul(2))
            .min(max_hits);
        let additional = desired - shared.hits.len();
        shared.hits.reserve_exact(additional);
    }
    shared.hits.append(hits);
    shared.progress = status.clone();
}

fn check_destination(destination: &Path) -> Result<()> {
    match fs::symlink_metadata(destination) {
        Ok(_) => bail!("Файл назначения уже существует: выберите новое имя"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Не удалось проверить файл назначения"),
    }
}

fn export_file(destination: &Path) -> Result<tempfile::NamedTempFile> {
    check_destination(destination)?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tempfile::Builder::new()
        .prefix(".exeditor-")
        .suffix(".partial")
        .tempfile_in(parent)
        .context("Не удалось создать временный файл экспорта")
}

fn commit_export(
    temporary: tempfile::NamedTempFile,
    destination: &Path,
    control: &JobControl,
) -> Result<()> {
    check_control(control)?;
    temporary
        .as_file()
        .sync_all()
        .context("Не удалось завершить запись экспорта")?;
    check_control(control)?;
    temporary
        .persist_noclobber(destination)
        .map_err(|error| error.error)
        .context("Не удалось сохранить экспорт: имя уже занято или диск недоступен")?;
    Ok(())
}

/// Stream to a sibling temporary file and publish without replacing any existing path.
/// A filtered export rescans ALL matches; it is independent of the preview result cap.
pub fn run_export(
    source: Arc<Source>,
    delta: DeltaSnapshot,
    query: Option<SearchQuery>,
    include_header: bool,
    destination: PathBuf,
    control: Arc<JobControl>,
    progress: Arc<Mutex<JobProgress>>,
) -> Result<()> {
    let mut status = JobProgress::default();
    publish(&progress, &status);
    let result = (|| {
        check_control(&control)?;
        source.validate()?;
        let mut temporary = export_file(&destination)?;
        let matcher = query.map(Matcher::new);
        let mut reader = source.cursor();
        reader.set_sequential(true);
        let mut offset = 0;
        let mut row = 0;
        let mut pending_bytes = 0usize;
        let mut last_publish = Instant::now();
        let mut wrote_bom = false;
        let mut match_scratch = Vec::new();
        {
            let mut writer = BufWriter::with_capacity(IO_BATCH, temporary.as_file_mut());
            loop {
                check_control(&control)?;
                let Some(record) = reader.read_at(offset)? else {
                    break;
                };
                let next_offset = record.next_offset;
                let starts_with_bom =
                    source.options.encoding == Encoding::Utf8 && record.bytes.starts_with(UTF8_BOM);
                let bom = row == 0 && starts_with_bom;
                if bom {
                    writer.write_all(UTF8_BOM)?;
                    pending_bytes += UTF8_BOM.len();
                    wrote_bom = true;
                }
                // A filtered record moved to byte zero may begin with a
                // literal U+FEFF. Quote the field so it survives reopening.
                let protect_initial_bom = status.matches == 0 && !wrote_bom && starts_with_bom;
                let fields = if has_delta(&delta, row) || protect_initial_bom {
                    Some(
                        source
                            .fields_with_edits(row, record, &delta)
                            .with_context(|| format!("Строка {}", row + 1))?,
                    )
                } else {
                    None
                };
                let keep = if row == 0 && include_header {
                    true
                } else if let Some(matcher) = &matcher {
                    match &fields {
                        Some(values) => matcher.matches(values),
                        None => matcher
                            .matches_original(&source, record, &mut match_scratch)
                            .with_context(|| format!("Строка {}", row + 1))?,
                    }
                } else {
                    true
                };
                if keep {
                    let newline_len = next_offset - offset - record.bytes.len() as u64;
                    if let Some(fields) = fields {
                        let encoded = encode_record(&fields, &source.options)?;
                        writer.write_all(&encoded)?;
                        pending_bytes = pending_bytes.saturating_add(encoded.len());
                    } else {
                        let raw = if bom {
                            &record.bytes[UTF8_BOM.len()..]
                        } else {
                            record.bytes
                        };
                        writer.write_all(raw)?;
                        pending_bytes = pending_bytes.saturating_add(raw.len());
                    }
                    match newline_len {
                        0 => {}
                        1 => writer.write_all(b"\n")?,
                        2 => writer.write_all(b"\r\n")?,
                        _ => bail!("Некорректная длина перевода строки"),
                    }
                    pending_bytes = pending_bytes.saturating_add(newline_len as usize);
                    status.matches += 1;
                }
                pending_bytes = pending_bytes.saturating_add((next_offset - offset) as usize);
                offset = next_offset;
                row += 1;
                status.bytes = offset;
                status.rows = row;
                if pending_bytes >= IO_BATCH {
                    control.checkpoint(pending_bytes)?;
                    pending_bytes = 0;
                }
                if last_publish.elapsed() >= PUBLISH_INTERVAL {
                    publish(&progress, &status);
                    last_publish = Instant::now();
                }
            }
            control.checkpoint(pending_bytes)?;
            writer.flush().context("Не удалось записать экспорт")?;
        }
        check_control(&control)?;
        source.validate()?;
        commit_export(temporary, &destination, &control)
    })();
    finish(&mut status, &result);
    publish(&progress, &status);
    result
}
