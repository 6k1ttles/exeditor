//! Low-priority, table-local column builder. It reads no edit snapshots.
//! Each generation gets an immutable directory. Readers only follow a sealed
//! manifest, so even a crash between the two publications cannot mix files.

use super::archive::{Kind, Writer};
use super::column::Column;
use super::format::{self, string, word, Boundary, CHUNK};
use super::pack::{DIRECTORY, DIR_LIMIT, MANIFEST};
use super::summary::Summary;
use super::Group;
use super::{IoScheduler, Layout, Pack, Paths, TableId};
use crate::budget::MIB;
use crate::csv::MAX_FIELDS;
use crate::jobs::JobControl;
use crate::records::{RecordCursor, RecordSource};
use anyhow::{ensure, Context, Result};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Only completed groups advance the counters shown by the GUI.
#[derive(Default)]
pub struct BuildProgress {
    pub rows: AtomicU64,
    pub written: AtomicU64,
}

pub struct BuildOutcome {
    pub reused: bool,
    /// Both hot metadata copies were admitted under the SSD quotas.
    pub mirrored: bool,
    /// The primary group summaries are available for this table.
    pub summary_ready: bool,
}

struct Builder<'a> {
    output: BufWriter<File>,
    directory: Vec<u8>,
    columns: Vec<Column>,
    summary: Option<Summary>,
    group: Boundary,
    first: u64,
    start: u64,
    bytes: u64,
    csv: bool,
    progress: &'a BuildProgress,
    scheduler: &'a IoScheduler,
    control: &'a JobControl,
}

impl Builder<'_> {
    fn flush_group(&mut self, end: u64) -> Result<()> {
        if self.group.rows == 0 {
            return Ok(());
        }
        let needed = self.directory.len() + 40 + 36 * self.columns.len() + 32;
        ensure!(needed <= DIR_LIMIT, "Лимит каталога групп (48 МиБ)");
        if needed > self.directory.capacity() {
            let capacity = needed.max(self.directory.capacity() * 2).min(DIR_LIMIT);
            self.directory
                .reserve_exact(capacity - self.directory.len());
        }
        self.directory.extend_from_slice(&self.first.to_le_bytes());
        self.directory.extend_from_slice(&self.start.to_le_bytes());
        self.directory.extend_from_slice(&end.to_le_bytes());
        self.directory.extend_from_slice(&self.bytes.to_le_bytes());
        word(&mut self.directory, self.group.rows);
        word(&mut self.directory, self.columns.len());
        if let Some(summary) = &mut self.summary {
            let group = Group {
                first: self.first,
                start: self.start,
                end,
                bytes: self.bytes,
                count: self.group.rows,
            };
            let tick = |bytes| self.scheduler.idle(self.control, bytes);
            if summary.flush_columns(group, &self.columns, tick).is_err() {
                tick(0)?;
                self.summary = None;
            }
        }
        let mut bytes = 0;
        for column in self.columns.drain(..) {
            self.scheduler.idle(self.control, 0)?;
            let block = column.encode(self.group.rows);
            word(&mut self.directory, block.len());
            self.directory
                .extend_from_slice(blake3::hash(&block).as_bytes());
            for chunk in block.chunks(CHUNK) {
                self.scheduler.idle(self.control, 0)?;
                self.output.write_all(chunk)?;
                bytes += chunk.len();
                if bytes >= CHUNK {
                    self.scheduler.idle(self.control, bytes)?;
                    bytes = 0;
                }
            }
        }
        self.scheduler.idle(self.control, bytes)?;
        self.output.flush()?;
        self.first += self.group.rows as u64;
        self.start = end;
        self.group = Boundary::default();
        self.progress
            .written
            .store(self.output.get_ref().metadata()?.len(), Ordering::Relaxed);
        self.progress.rows.store(self.first, Ordering::Relaxed);
        Ok(())
    }

    fn scan<S: RecordSource>(&mut self, table: &Arc<S>) -> Result<()> {
        let mut cursor = table.cursor();
        cursor.set_sequential(true);
        let mut locator = 0;
        let mut pending = 0;
        loop {
            self.scheduler.idle(self.control, pending)?;
            pending = 0;
            loop {
                let Some(record) = cursor.read_at(locator)? else {
                    self.scheduler.idle(self.control, pending)?;
                    return self.flush_group(locator);
                };
                let weight = table.group_weight(record);
                if self.group.closes_before(weight) {
                    self.scheduler.idle(self.control, pending)?;
                    pending = 0;
                    self.flush_group(locator)?;
                }
                let fields = table.decode(record)?;
                ensure!((1..=MAX_FIELDS).contains(&fields.len()), "Размер строки");
                if let Some(summary) = &mut self.summary {
                    let text = crate::records::record_text(table.as_ref(), record, &fields)?;
                    summary.record(&text);
                }
                if fields.len() > self.columns.len() {
                    self.columns.resize_with(fields.len(), Column::default);
                }
                for (column, field) in self.columns.iter_mut().zip(fields) {
                    column.push(self.group.rows, &field)?;
                }
                self.bytes += (if self.csv { weight } else { record.bytes.len() }) as u64;
                self.group.add(weight);
                locator = record.next_offset;
                pending += weight;
                if pending >= 256 * 1024 || self.group.rows.is_multiple_of(1024) {
                    break;
                }
            }
        }
    }
}

/// Build or reuse the immutable table generation after navigation is complete.
/// Cache failure is non-fatal to the source, grid, search and export jobs.
pub fn build<S: RecordSource>(
    table: Arc<S>,
    rows: u64,
    scheduler: &IoScheduler,
    control: &JobControl,
    progress: &BuildProgress,
) -> Result<BuildOutcome> {
    let layout = Layout::new(table.as_ref()).context("Источник ещё не проверен")?;
    let paths = &layout.paths;
    let idle = |bytes| scheduler.idle(control, bytes);
    idle(0)?;
    layout.source.validate_generation()?;
    if matches!(table.cache_origin(), Some((_, TableId::Csv))) {
        let _ = Paths::new(layout.source).mirror("rows.nav", || idle(0));
    }
    let end = table.end_offset();
    let mirror = |folder: &str| {
        paths.hot.is_some()
            && paths
                .mirror(&format!("{folder}/groups.dir"), || idle(0))
                .is_ok()
            && paths.mirror("manifest", || idle(0)).is_ok()
    };
    fs::create_dir_all(&paths.primary)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(paths.primary.join("build.lock"))?;
    lock.try_lock().context("Кеш таблицы уже строится")?;
    if let Ok(pack) = Pack::open(&layout, rows, end, idle) {
        let mirrored = mirror(&pack.folder);
        drop(pack);
        let summary_ready = super::prepare::upgrade(&layout, &table, rows, progress, idle).is_ok();
        idle(0)?;
        layout.source.validate_generation()?;
        progress.rows.store(rows, Ordering::Relaxed);
        return Ok(BuildOutcome {
            reused: true,
            mirrored,
            summary_ready,
        });
    }

    idle(0)?;
    // Covers the transposed sparse group, cursor, largest decoded row,
    // serialized directory, encoder and one in-flight compressed column.
    // Search summaries reuse the column encoder's scratch allowance.
    let _memory = layout.source.policy().budget.heavy(384 * MIB)?;
    let temp = tempfile::Builder::new()
        .prefix("gen-")
        .rand_bytes(16)
        .tempdir_in(&paths.primary)?;
    let folder = temp
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .context("Поколение")?
        .to_owned();
    let mut directory = Vec::from(*DIRECTORY);
    directory.extend_from_slice(&layout.key);
    let mut builder = Builder {
        output: BufWriter::with_capacity(CHUNK, File::create(temp.path().join("columns.pack"))?),
        directory,
        columns: Vec::new(),
        summary: Writer::new(Kind::Summary, &layout, rows, end)
            .ok()
            .map(Summary::new),
        group: Boundary::default(),
        first: 0,
        start: 0,
        bytes: 0,
        csv: matches!(table.cache_origin(), Some((_, TableId::Csv))),
        progress,
        scheduler,
        control,
    };
    builder.scan(&table)?;
    ensure!(
        builder.first == rows && builder.start == end,
        "Неполная таблица кеша"
    );
    idle(0)?;
    builder.output.flush()?;
    builder.output.get_ref().sync_all()?;
    let size = builder.output.get_ref().metadata()?.len();
    drop(builder.output);

    let mut manifest = Vec::from(*MANIFEST);
    manifest.extend_from_slice(&layout.key);
    manifest.extend_from_slice(&rows.to_le_bytes());
    manifest.extend_from_slice(&end.to_le_bytes());
    manifest.extend_from_slice(&size.to_le_bytes());
    manifest.extend_from_slice(blake3::hash(&builder.directory).as_bytes());
    string(&mut manifest, &folder);
    format::seal(&mut manifest);
    format::seal(&mut builder.directory);
    let validate = || layout.source.validate_generation();
    format::publish(
        paths,
        &format!("{folder}/groups.dir"),
        &builder.directory,
        idle,
        validate,
    )?;
    // A successful manifest rename is the only commit point.
    format::publish(paths, "manifest", &manifest, idle, validate)?;
    let _published = temp.keep();
    let mirrored = mirror(&folder);
    let summary_ready = builder
        .summary
        .is_some_and(|summary| summary.writer.publish(&layout, idle).is_ok());
    if summary_ready {
        let _ = paths.mirror(Kind::Summary.name(), || idle(0));
    }
    idle(0)?;
    Ok(BuildOutcome {
        reused: false,
        mirrored,
        summary_ready,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::format::ROWS;
    use crate::jobs::{run_search, IoMode, SearchQuery, SearchState};
    use crate::records::RecordRef;
    use crate::storage::{CsvOptions, Reader, Source};
    use std::sync::{mpsc, Mutex, RwLock};
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(5);

    struct GatedTable {
        source: Arc<Source>,
        blocked_at: u64,
        entered: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }

    struct GatedReader {
        source: Arc<GatedTable>,
        reader: Reader,
    }

    impl RecordCursor for GatedReader {
        fn read_at(&mut self, offset: u64) -> Result<Option<RecordRef<'_>>> {
            if offset == self.source.blocked_at {
                self.source.entered.send(())?;
                self.source.resume.lock().unwrap().recv_timeout(TIMEOUT)?;
            }
            self.reader.read_at(offset)
        }
    }

    impl RecordSource for GatedTable {
        type Cursor = GatedReader;
        fn cache_origin(&self) -> Option<(&Source, TableId)> {
            self.source.cache_origin()
        }
        fn group_weight(&self, record: RecordRef<'_>) -> usize {
            self.source.group_weight(record)
        }
        fn validate(&self) -> Result<()> {
            self.source.validate()
        }
        fn end_offset(&self) -> u64 {
            self.source.end_offset()
        }
        fn cursor(self: &Arc<Self>) -> GatedReader {
            GatedReader {
                source: self.clone(),
                reader: self.source.reader(),
            }
        }
        fn decode(&self, record: RecordRef<'_>) -> Result<Vec<String>> {
            self.source.decode(record)
        }
        fn validate_fields(&self, fields: &[String]) -> Result<()> {
            self.source.validate_fields(fields)
        }
    }

    #[test]
    fn interrupted_builder_yields_to_page_and_search_after_first_group_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.csv");
        let data = b"x,y\n".repeat(ROWS + 2);
        fs::write(&path, &data).unwrap();
        let source = Source::open(&path, CsvOptions::default()).unwrap();
        source.remember_digest(Some(blake3::hash(&data)));
        let layout = Layout::new(source.as_ref()).unwrap();
        let before = source.policy().budget.used();
        let (entered, after_write) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        let table = Arc::new(GatedTable {
            source: source.clone(),
            blocked_at: ((ROWS + 1) * 4) as u64,
            entered,
            resume: Mutex::new(gate),
        });
        let scheduler = IoScheduler::default();
        let control = Arc::new(JobControl::new(IoMode::Fast));
        let progress = Arc::<BuildProgress>::default();
        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn({
            let (scheduler, control, progress) =
                (scheduler.clone(), control.clone(), progress.clone());
            move || {
                let result = build(table, (ROWS + 2) as u64, &scheduler, &control, &progress);
                done.send(result).ok().unwrap();
            }
        });
        after_write.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(progress.rows.load(Ordering::Relaxed), ROWS as u64);
        assert!(progress.written.load(Ordering::Relaxed) > 0);
        assert_eq!(source.policy().budget.used(), before + 384 * MIB);
        let page = scheduler.foreground();
        let query = scheduler.job();
        resume.send(()).unwrap();
        {
            let mut reader = source.reader();
            assert_eq!(reader.read_at(0).unwrap().unwrap().bytes, b"x,y");
        }
        drop(page);
        let results = Arc::<Mutex<SearchState>>::default();
        run_search(
            source.clone(),
            Arc::new(RwLock::new(crate::index::SparseIndex::new(8))),
            Default::default(),
            SearchQuery {
                text: "y".into(),
                column: Some(1),
                case_sensitive: true,
            },
            0,
            Arc::new(JobControl::new(IoMode::Fast)),
            results.clone(),
        )
        .unwrap();
        assert_eq!(results.lock().unwrap().bitmap.count(), (ROWS + 2) as u64);
        assert!(matches!(
            finished.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        control.cancel();
        let result = finished.recv_timeout(TIMEOUT).unwrap();
        assert!(result.err().unwrap().to_string().contains("отменена"));
        worker.join().unwrap();
        drop((query, results));
        assert_eq!(source.policy().budget.used(), before);
        assert!(!layout.paths.primary.join("manifest").exists());
        for entry in fs::read_dir(&layout.paths.primary).unwrap() {
            assert_eq!(entry.unwrap().file_name(), "build.lock");
        }
        assert!(build(
            source.clone(),
            (ROWS + 2) as u64,
            &IoScheduler::default(),
            &JobControl::new(IoMode::Fast),
            &BuildProgress::default()
        )
        .is_ok());
        assert!(layout.paths.primary.join("manifest").is_file());
    }

    #[test]
    fn cancelled_rows_writer_releases_memory_and_can_publish_on_long_paths() {
        use crate::cache::{prepare, Accelerator, DiskPolicy};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.csv");
        let data = b"x,y\n".repeat(ROWS + 2);
        fs::write(&path, &data).unwrap();
        let policy = DiskPolicy {
            hdd: Some(dir.path().join("h".repeat(128))),
            ..Default::default()
        };
        let source = Source::open_with_policy(&path, CsvOptions::default(), policy).unwrap();
        source.remember_digest(Some(blake3::hash(&data)));
        let layout = Layout::new(source.as_ref()).unwrap();
        let before = source.policy().budget.used();
        let (entered, after_write) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        let table = Arc::new(GatedTable {
            source: source.clone(),
            blocked_at: ((ROWS + 1) * 4) as u64,
            entered,
            resume: Mutex::new(gate),
        });
        let scheduler = IoScheduler::default();
        let control = Arc::new(JobControl::new(IoMode::Fast));
        let progress = Arc::<BuildProgress>::default();
        let (done, finished) = mpsc::channel();
        let rows = (ROWS + 2) as u64;
        let worker = std::thread::spawn({
            let (scheduler, control, progress) =
                (scheduler.clone(), control.clone(), progress.clone());
            move || {
                let result = prepare(
                    table,
                    rows,
                    Accelerator::Rows,
                    &scheduler,
                    &control,
                    &progress,
                );
                done.send(result).ok().unwrap();
            }
        });
        after_write.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(progress.rows.load(Ordering::Relaxed), ROWS as u64);
        assert!(progress.written.load(Ordering::Relaxed) > 0);
        let page = scheduler.foreground();
        let query = scheduler.job();
        resume.send(()).unwrap();
        let mut reader = source.reader();
        assert_eq!(reader.read_at(0).unwrap().unwrap().bytes, b"x,y");
        assert!(matches!(
            finished.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        control.cancel();
        assert!(finished
            .recv_timeout(TIMEOUT)
            .unwrap()
            .err()
            .unwrap()
            .to_string()
            .contains("отменена"));
        worker.join().unwrap();
        drop((page, query, reader));
        assert_eq!(source.policy().budget.used(), before);
        assert_eq!(fs::read_dir(&layout.paths.primary).unwrap().count(), 1);
        assert!(
            build(
                source.clone(),
                rows,
                &IoScheduler::default(),
                &JobControl::new(IoMode::Fast),
                &BuildProgress::default()
            )
            .unwrap()
            .summary_ready
        );
        prepare(
            source.clone(),
            rows,
            Accelerator::Rows,
            &IoScheduler::default(),
            &JobControl::new(IoMode::Fast),
            &BuildProgress::default(),
        )
        .unwrap();
        assert!(layout.paths.primary.join("search.idx").is_file());
        assert!(layout.paths.primary.join("rows.pack").is_file());
        assert_eq!(source.policy().budget.used(), before);
    }
}
