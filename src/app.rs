//! Desktop controller. Workers exchange bounded pages, immutable plans and
//! validated edits. Only the UI thread publishes a new document or view.
mod cache;
mod cell_bar;
mod columns;
mod conditions;
mod grid;
mod import;
mod menu;
mod page;
mod preview;
mod profile;
mod search;
mod settings;
mod sort;
mod stats;
mod status;
mod table;
mod theme;
mod toolbar;

use self::cache::{CachePanel, OpenSettings};
use self::cell_bar::{CellEditorState, LoadedCell};
use self::columns::GridState;
use self::conditions::FilterEditor;
use self::import::{ImportAction, ImportConfig, ImportSession};
use self::menu::Panels;
use self::page::{read_bitmap_page, read_page};
use self::profile::{ColumnPrefs, RecentFile, UserProfile};
use self::search::QuickSearch;
use self::settings::SettingsState;
use self::stats::{OpKind, SessionStats};
use self::table::{OpenProgress, SqlSession, Table};
use self::theme::MUTED;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, RwLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::Result;
use eframe::egui;
use exeditor::{
    delta::{DeltaBuffer, DeltaSnapshot},
    filter::{CompiledFilter, Condition},
    index::{NavigationStatus, SparseIndex},
    jobs::{self, IoMode, JobControl, JobProgress, SearchHit, SearchQuery, SearchState},
    records::{RecordCursor, RecordSource},
    storage::{CsvDialect, CsvOptions, Encoding, Source},
};

const PAGE_ROWS: usize = 128;
const PREVIEW_CHARS: usize = 180;
const MAX_EDIT_BYTES: usize = 1024 * 1024;
const PAGE_REFRESH_INTERVAL: Duration = Duration::from_millis(300);
const DELTA_BYTES: usize = 32 * 1024 * 1024;
const HISTORY_BYTES: usize = 16 * 1024 * 1024;
type SharedIndex = Arc<RwLock<SparseIndex>>;

struct PageRow {
    number: u64,
    offset: u64,
    cells: Vec<String>,
    truncated: Vec<bool>,
    column_count: usize,
}

struct Page {
    start: u64,
    columns: Vec<usize>,
    filtered: bool,
    rows: Vec<PageRow>,
    eof: bool,
}

struct Opened {
    sql: Option<Box<SqlSession>>,
    header: bool,
    source: Arc<Source>,
    index: SharedIndex,
    headings: Vec<String>,
    page: Page,
}

/// The page worker only needs table-local positions and a record codec.
struct PageRequest<S = Source, H = SearchHit> {
    source: Arc<S>,
    index: SharedIndex,
    start: u64,
    column: usize,
    header: bool,
    hits: Option<Vec<H>>,
}

#[derive(Clone)]
struct EditValue {
    row: u64,
    offset: u64,
    column: usize,
    original: String,
    value: String,
}

enum ForegroundResult {
    Opened(Opened),
    PickedFile(Option<PathBuf>, bool),
    Page(Page),
    Cell(LoadedCell),
    CopyName(String),
    ValidatedEdit(EditValue, Option<bool>),
    Rechecked(u64, bool),
    Compiled(CompiledFilter),
    Destination(Option<PathBuf>, bool),
    CacheFolder(bool, Option<PathBuf>),
    Noop,
}

struct Foreground {
    page: bool,
    opening: Option<Arc<OpenProgress>>,
    receiver: mpsc::Receiver<Result<ForegroundResult>>,
    cancel: Arc<AtomicBool>,
}

enum JobTask {
    Index {
        source: Arc<Source>,
        index: SharedIndex,
    },
    Search {
        source: Arc<Table>,
        index: SharedIndex,
        delta: DeltaSnapshot,
        query: CompiledFilter,
        state: Arc<Mutex<SearchState>>,
    },
    Sort(Box<sort::SortTask>),
    Export {
        sorted: Option<(Arc<exeditor::sort::Order>, SharedIndex)>,
        source: Arc<Table>,
        delta: DeltaSnapshot,
        query: Option<CompiledFilter>,
        header: bool,
        destination: PathBuf,
    },
}

struct Background {
    handle: JoinHandle<()>,
    control: Arc<JobControl>,
    progress: Arc<Mutex<JobProgress>>,
    search: Option<Arc<Mutex<SearchState>>>,
    label: &'static str,
    started: Instant,
    user_paused: bool,
}

impl Background {
    fn progress(&self) -> JobProgress {
        if let Some(state) = &self.search {
            state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .progress
                .clone()
        } else {
            self.progress
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }
}

#[derive(Clone)]
struct ReopenParams {
    path: PathBuf,
    delimiter: u8,
    encoding: Encoding,
    dialect: CsvDialect,
    header: bool,
}

struct PendingOpenPrefs {
    hidden_cols: HashSet<usize>,
    saved_cols: HashMap<usize, ColumnPrefs>,
    saved_sql_table: Option<String>,
}

enum DiscardAction {
    Open,
    OpenDirect,
    Import(PathBuf),
    OpenLast(PathBuf),
    Reopen(ReopenParams),
    Exit,
}

/// Source identity, navigation and active SQL catalog always switch together.
/// A failed open leaves these handles and the live edits intact.
struct DocumentSession {
    source: Option<Arc<Source>>,
    sql: Option<Box<SqlSession>>,
    index: SharedIndex,
    header: bool,
}

pub struct ExeditorApp {
    document: DocumentSession,
    grid: GridState,
    cell: CellEditorState,
    panels: Panels,
    quick: QuickSearch,
    cache: CachePanel,
    sort: sort::SortPanel,
    headings: Vec<String>,
    delta: DeltaBuffer,
    foreground: Option<Foreground>,
    pending_page: bool,
    background: Option<Background>,
    pending_job: Option<JobTask>,
    page: Option<Page>,
    page_start: u64,
    jump: String,
    filter: bool,
    search: FilterEditor,
    pending_filter: Option<Vec<Vec<Condition>>>,
    search_state: Option<Arc<Mutex<SearchState>>>,
    applied_query: Option<SearchQuery>,
    applied_expression: Option<CompiledFilter>,
    search_revision: u64,
    editor: Option<EditValue>,
    delimiter: u8,
    encoding: Encoding,
    dialect: CsvDialect,
    header: bool,
    extra_columns: bool,
    preview_limit: usize,
    mode: IoMode,
    profile: UserProfile,
    profile_dirty: bool,
    import: Option<ImportSession>,
    pending_prefs: Option<PendingOpenPrefs>,
    settings: bool,
    settings_ui: SettingsState,
    discard: Option<DiscardAction>,
    allow_close: bool,
    closing: bool,
    error: Option<String>,
    notice: String,
    page_poll: Instant,
    stats: SessionStats,
    startup_path: Option<PathBuf>,
}

fn preview(value: &str) -> (String, bool) {
    let mut chars = value.chars();
    let out: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    let truncated = chars.next().is_some();
    (out.replace(['\r', '\n'], " ↵ "), truncated)
}

/// Running searches batch page reads; the final batch must load immediately
/// because no worker may remain to trigger another UI repaint.
fn filtered_page_refresh_delay(
    wanted: usize,
    loaded: usize,
    done: bool,
    elapsed: Duration,
) -> Option<Duration> {
    (wanted > loaded).then(|| {
        if done {
            Duration::ZERO
        } else {
            PAGE_REFRESH_INTERVAL.saturating_sub(elapsed)
        }
    })
}

fn bytes(value: u64) -> String {
    let units = ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ"];
    let mut n = value as f64;
    let mut unit = 0;
    while n >= 1024.0 && unit < units.len() - 1 {
        n /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} {}", units[unit])
    } else {
        format!("{n:.1} {}", units[unit])
    }
}

fn number(value: u64) -> String {
    let raw = value.to_string();
    let mut out = String::new();
    for (i, c) in raw.chars().enumerate() {
        if i > 0 && (raw.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

fn open_source(
    path: PathBuf,
    options: impl Into<OpenSettings>,
    header: bool,
    cancelled: &AtomicBool,
) -> Result<ForegroundResult> {
    let options = options.into();
    let source = Source::open_with_policy(&path, options.csv, options.policy)?;
    let index = Arc::new(RwLock::new(SparseIndex::open(&source)));
    let mut headings = Vec::new();
    if header {
        let mut reader = source.cursor();
        if let Some(record) = reader.read_at(0)? {
            headings = source
                .decode(record)?
                .iter()
                .map(|s| preview(s).0)
                .collect();
            index
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .observe(0, 0, record.next_offset);
        }
    }
    let page = read_page(
        PageRequest {
            source: source.clone(),
            index: index.clone(),
            start: 0,
            column: 0,
            header,
            hits: None,
        },
        cancelled,
    )?;
    Ok(ForegroundResult::Opened(Opened {
        sql: None,
        header,
        source,
        index,
        headings,
        page,
    }))
}

/// Validate the entire prospective row, including other edits in the snapshot.
fn validate_edit<S: RecordSource>(
    source: Arc<S>,
    delta: DeltaSnapshot,
    edit: EditValue,
) -> Result<(EditValue, Vec<String>)> {
    source.validate()?;
    let mut reader = source.cursor();
    let record = reader
        .read_at(edit.offset)?
        .ok_or_else(|| anyhow::anyhow!("Строка больше не существует"))?;
    let mut fields = source.fields_with_edits(edit.row, record, &delta)?;
    let target = fields
        .get_mut(edit.column)
        .ok_or_else(|| anyhow::anyhow!("Ячейка отсутствует в этой строке"))?;
    *target = edit.value.clone();
    source.validate_fields(&fields)?;
    Ok((edit, fields))
}

impl ExeditorApp {
    pub fn new(cc: &eframe::CreationContext<'_>, path: Option<PathBuf>) -> Self {
        theme::install(&cc.egui_ctx);
        let profile = UserProfile::load();
        let mut cache = CachePanel::default();
        profile.apply_to_cache(&mut cache);
        let mode = profile.io_mode;
        Self {
            document: DocumentSession {
                source: None,
                sql: None,
                index: Arc::new(RwLock::new(SparseIndex::new(65_536))),
                header: true,
            },
            grid: GridState::default(),
            cell: CellEditorState::default(),
            panels: Panels::default(),
            quick: QuickSearch::default(),
            cache,
            sort: sort::SortPanel::default(),
            headings: Vec::new(),
            delta: DeltaBuffer::new(DELTA_BYTES, HISTORY_BYTES),
            foreground: None,
            pending_page: false,
            background: None,
            pending_job: None,
            page: None,
            page_start: 0,
            jump: "1".into(),
            filter: false,
            search: FilterEditor::default(),
            pending_filter: None,
            search_state: None,
            applied_query: None,
            applied_expression: None,
            search_revision: 0,
            editor: None,
            delimiter: profile.default_delimiter,
            encoding: profile.default_encoding,
            dialect: profile.default_dialect,
            header: profile.default_header,
            extra_columns: true,
            preview_limit: profile.default_preview_limit,
            mode,
            profile,
            profile_dirty: false,
            import: None,
            pending_prefs: None,
            settings: false,
            settings_ui: SettingsState::default(),
            discard: None,
            allow_close: false,
            closing: false,
            error: None,
            notice: "Готов к работе".into(),
            page_poll: Instant::now(),
            stats: SessionStats::default(),
            startup_path: path,
        }
    }

    fn spawn_foreground<F>(&mut self, ctx: &egui::Context, task: F)
    where
        F: FnOnce(Arc<AtomicBool>) -> Result<ForegroundResult> + Send + 'static,
    {
        if self.foreground.is_some() || self.closing {
            return;
        }
        if let Some(job) = &self.background {
            job.control.set_paused(true);
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let context = ctx.clone();
        let claim = self.cache.scheduler.foreground();
        thread::spawn(move || {
            let result = task(worker_cancel);
            drop(claim);
            let _ = sender.send(result);
            context.request_repaint();
        });
        self.foreground = Some(Foreground {
            page: false,
            receiver,
            cancel,
            opening: None,
        });
    }

    fn options(&self) -> CsvOptions {
        CsvOptions {
            delimiter: self.delimiter,
            encoding: self.encoding,
            dialect: self.dialect,
            ..Default::default()
        }
    }

    pub(super) fn sync_extra_columns(&mut self) {
        self.grid.max_visible_cols = (self.document.sql.is_none()
            && !self.extra_columns
            && self.document.header
            && !self.headings.is_empty())
        .then_some(self.headings.len());
        self.grid.rebuild();
    }

    pub(super) fn set_extra_columns(&mut self, enabled: bool) {
        if self.extra_columns != enabled {
            self.extra_columns = enabled;
            self.sync_extra_columns();
            self.mark_profile_dirty();
        }
    }

    pub(super) fn mark_profile_dirty(&mut self) {
        self.profile_dirty = true;
    }

    fn save_active_profile(&mut self) {
        self.profile.capture_cache(&self.cache);
        self.profile.io_mode = self.mode;
        if let Some(source) = &self.document.source {
            let mut entry = RecentFile {
                path: source.path.clone(),
                delimiter: source.options.delimiter,
                encoding: source.options.encoding,
                dialect: source.options.dialect,
                header: self.document.header,
                extra_columns: self.extra_columns,
                preview_limit: self.preview_limit,
                sql_table: self
                    .document
                    .sql
                    .as_ref()
                    .map(|sql| sql.table().name().to_owned()),
                columns: if self.document.sql.is_none() {
                    self.grid.export_prefs()
                } else {
                    HashMap::new()
                },
            };
            if self.document.sql.is_some() {
                if let Some(prev) = self.profile.find(&source.path) {
                    entry.delimiter = prev.delimiter;
                    entry.dialect = prev.dialect;
                    entry.header = prev.header;
                }
            }
            self.profile.upsert_recent(entry);
        }
        self.profile.save();
        self.profile_dirty = false;
    }

    fn active_table(&self) -> Option<Arc<Table>> {
        Some(Arc::new(match &self.document.sql {
            Some(session) => Table::Sql(session.table().clone()),
            None => Table::Csv(self.document.source.clone()?),
        }))
    }

    fn total_changes(&self) -> usize {
        self.delta.len()
            + self
                .document
                .sql
                .as_ref()
                .map_or(0, |sql| sql.parked_changes)
    }

    /// Discard table-local work before changing row identity. In-flight search
    /// results are isolated in their old state until the worker exits.
    fn reset_view(&mut self) {
        self.cache.switch();
        self.stats.reset_file();
        self.sort = sort::SortPanel::default();
        if let Some(job) = &self.background {
            job.control.cancel();
        }
        self.pending_job = None;
        self.pending_page = false;
        if let Some(task) = self.foreground.as_ref().filter(|task| task.page) {
            task.cancel.store(true, Ordering::Relaxed);
        }
        self.editor = None;
        self.filter = false;
        self.applied_query = None;
        self.applied_expression = None;
        self.pending_filter = None;
        self.search_state = None;
        self.search = FilterEditor::default();
        self.page_start = 0;
        self.grid = GridState {
            session: self.grid.session.wrapping_add(1),
            ..GridState::default()
        };
        self.cell = CellEditorState::default();
        self.quick = QuickSearch::default();
        self.panels = Panels::default();
        self.jump = "1".into();
        self.page = None;
        self.error = None;
    }

    fn switch_table(&mut self, id: usize, ctx: &egui::Context) {
        let Some(sql) = self.document.sql.as_mut() else {
            return;
        };
        if id == sql.active
            || self.foreground.as_ref().is_some_and(|task| !task.page)
            || self.editor.is_some()
        {
            return;
        }
        if let Err(error) = sql.switch(id, &mut self.delta) {
            self.error = Some(error.to_string());
            return;
        }
        let table = sql.table().clone();
        self.reset_view();
        self.document.index = Arc::new(RwLock::new(table.navigation()));
        self.headings = table::headings(&table);
        self.notice = format!("{} · {} строк", table.name(), number(table.row_count()));
        self.mark_profile_dirty();
        self.request_page(ctx);
    }

    /// Open Screen 1 (import preview) for a chosen path, or open the file picker first.
    fn request_open(&mut self, path: Option<PathBuf>, ctx: &egui::Context) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        if self.total_changes() > 0 {
            self.discard = Some(
                path.map(DiscardAction::Import)
                    .unwrap_or(DiscardAction::Open),
            );
            return;
        }
        match path {
            Some(path) => {
                if self.profile.skip_import_for_known && self.profile.find(&path).is_some() {
                    self.open_with_last_settings(&path, ctx);
                } else {
                    self.begin_import(path, ctx);
                }
            }
            None => self.pick_file_dialog(false, ctx),
        }
    }

    /// Skip Screen 1 and immediately open with the file's last saved profile settings.
    fn request_open_last(&mut self, path: Option<PathBuf>, ctx: &egui::Context) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        if self.total_changes() > 0 {
            self.discard = Some(
                path.map(DiscardAction::OpenLast)
                    .unwrap_or(DiscardAction::OpenDirect),
            );
            return;
        }
        match path {
            Some(path) => self.open_with_last_settings(&path, ctx),
            None => self.pick_file_dialog(true, ctx),
        }
    }

    fn pick_file_dialog(&mut self, skip_preview: bool, ctx: &egui::Context) {
        self.spawn_foreground(ctx, move |_| {
            let path = rfd::FileDialog::new()
                .add_filter("Табличные данные", &["csv", "tsv", "txt", "sql"])
                .add_filter("SQL-дамп", &["sql"])
                .add_filter("Все файлы", &["*"])
                .pick_file();
            Ok(ForegroundResult::PickedFile(path, skip_preview))
        });
    }

    fn begin_import(&mut self, path: PathBuf, ctx: &egui::Context) {
        let saved = self.profile.find(&path).cloned();
        self.import = Some(ImportSession::start(
            path,
            saved.as_ref(),
            &self.profile,
            ctx,
        ));
        self.error = None;
        ctx.request_repaint();
    }

    fn open_with_last_settings(&mut self, path: &Path, ctx: &egui::Context) {
        if let Some(saved) = self.profile.find(path).cloned() {
            self.delimiter = saved.delimiter;
            self.encoding = saved.encoding;
            self.dialect = saved.dialect;
            self.header = saved.header;
            self.extra_columns = saved.extra_columns;
            self.preview_limit = saved.preview_limit;
            let hidden_cols = saved
                .columns
                .iter()
                .filter_map(|(&idx, prefs)| prefs.hidden.then_some(idx))
                .collect();
            self.pending_prefs = Some(PendingOpenPrefs {
                hidden_cols,
                saved_cols: saved.columns,
                saved_sql_table: saved.sql_table,
            });
        } else {
            self.delimiter = if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
                && self.profile.default_delimiter == b','
            {
                b'\t'
            } else {
                self.profile.default_delimiter
            };
            self.encoding = self.profile.default_encoding;
            self.dialect = self.profile.default_dialect;
            self.header = self.profile.default_header;
            self.extra_columns = true;
            self.preview_limit = self.profile.default_preview_limit;
            self.pending_prefs = None;
        }
        self.import = None;
        self.open_now(Some(path.to_path_buf()), ctx);
    }

    fn apply_import_config(&mut self, config: ImportConfig, ctx: &egui::Context) {
        // Release the preview buffer immediately before opening the full Source.
        self.import = None;
        self.delimiter = config.delimiter;
        self.encoding = config.encoding;
        self.dialect = config.dialect;
        self.header = config.header;
        self.extra_columns = config.extra_columns;
        self.preview_limit = config.preview_limit;
        self.pending_prefs = Some(PendingOpenPrefs {
            hidden_cols: config.hidden_cols,
            saved_cols: config.saved_cols,
            saved_sql_table: config.saved_sql_table,
        });
        self.open_now(Some(config.path), ctx);
    }

    /// Safely reopen the current document with updated CSV/SQL parameters from Screen 2.
    /// Existing caches under the old `navigation_key` stay untouched on disk.
    pub(super) fn request_reopen_settings(
        &mut self,
        delimiter: u8,
        encoding: Encoding,
        dialect: CsvDialect,
        header: bool,
        ctx: &egui::Context,
    ) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        let Some(source) = &self.document.source else {
            return;
        };
        let is_sql = self.document.sql.is_some();
        let unchanged = if is_sql {
            source.options.encoding == encoding
        } else {
            source.options.delimiter == delimiter
                && source.options.encoding == encoding
                && source.options.dialect == dialect
                && self.document.header == header
        };
        if unchanged {
            return;
        }
        let params = ReopenParams {
            path: source.path.clone(),
            delimiter,
            encoding,
            dialect,
            header,
        };
        if self.total_changes() > 0 {
            self.discard = Some(DiscardAction::Reopen(params));
            return;
        }
        self.execute_reopen(params, ctx);
    }

    fn execute_reopen(&mut self, params: ReopenParams, ctx: &egui::Context) {
        let is_sql = params
            .path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sql"));
        if !is_sql {
            let keep_col_prefs = self.document.source.as_ref().is_some_and(|s| {
                s.options.delimiter == params.delimiter && s.options.dialect == params.dialect
            });
            if keep_col_prefs {
                let saved_cols = self.grid.export_prefs();
                let hidden_cols = saved_cols
                    .iter()
                    .filter_map(|(&idx, p)| p.hidden.then_some(idx))
                    .collect();
                self.pending_prefs = Some(PendingOpenPrefs {
                    hidden_cols,
                    saved_cols,
                    saved_sql_table: None,
                });
            } else {
                self.pending_prefs = None;
            }
            self.delimiter = params.delimiter;
            self.dialect = params.dialect;
            self.header = params.header;
        } else {
            self.pending_prefs = self.document.sql.as_ref().map(|sql| PendingOpenPrefs {
                hidden_cols: HashSet::new(),
                saved_cols: HashMap::new(),
                saved_sql_table: Some(sql.table().name().to_owned()),
            });
        }
        self.encoding = params.encoding;
        self.import = None;
        self.open_now(Some(params.path), ctx);
    }

    fn open_now(&mut self, path: Option<PathBuf>, ctx: &egui::Context) {
        let options = self.cache.options(self.options());
        let header = self.header;
        self.stats.open_started = path.is_some().then(Instant::now);
        self.notice = "Открытие файла…".into();
        let progress = Arc::new(OpenProgress {
            policy: options.policy.clone(),
            ..Default::default()
        });
        let worker_progress = progress.clone();
        self.spawn_foreground(ctx, move |cancel| {
            let path = path.or_else(|| {
                rfd::FileDialog::new()
                    .add_filter("Табличные данные", &["csv", "tsv", "txt", "sql"])
                    .add_filter("SQL-дамп", &["sql"])
                    .add_filter("Все файлы", &["*"])
                    .pick_file()
            });
            match path {
                Some(path)
                    if path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("sql")) =>
                {
                    table::open_sql(path, options.csv.encoding, &cancel, &worker_progress)
                }
                Some(path) => open_source(path, options, header, &cancel),
                None => Ok(ForegroundResult::Noop),
            }
        });
        if let Some(foreground) = &mut self.foreground {
            foreground.opening = Some(progress);
        }
    }

    /// Only the latest page is needed. Resolve its membership after an edit
    /// or table change, never from a snapshot queued before that operation.
    fn request_page(&mut self, ctx: &egui::Context) {
        if let Some(task) = &self.foreground {
            self.pending_page = true;
            if task.page {
                task.cancel.store(true, Ordering::Relaxed);
            }
            return;
        }
        self.pending_page = false;
        if self.closing {
            return;
        }
        let Some(source) = self.active_table() else {
            return;
        };
        if self.sort_stale() {
            self.page = None;
            return;
        }
        let sorted = self.sort.view().cloned();
        let filtered = self.filter;
        let hits = if filtered && sorted.is_none() {
            let Some(state) = &self.search_state else {
                return;
            };
            let state = state.lock().unwrap_or_else(|p| p.into_inner());
            let end = state.bitmap.count().min(self.page_start + PAGE_ROWS as u64);
            Some(
                (self.page_start..end)
                    .filter_map(|rank| state.bitmap.select(rank))
                    .collect(),
            )
        } else {
            None
        };
        let columns = self.grid.projection.clone();
        let request = PageRequest {
            source,
            index: self.document.index.clone(),
            start: self.page_start,
            column: columns.first().copied().unwrap_or(0),
            header: self.document.header,
            hits,
        };
        self.spawn_foreground(ctx, move |cancel| {
            match sorted {
                Some(view) => page::read_sorted(request, columns, &view, filtered, &cancel),
                None => read_bitmap_page(request, columns, &cancel),
            }
            .map(ForegroundResult::Page)
        });
        if let Some(task) = &mut self.foreground {
            task.page = true;
        }
    }

    fn queue_job(&mut self, task: JobTask) {
        if let Some(job) = &self.background {
            job.control.cancel();
        }
        if let Some(JobTask::Search { state, .. }) = self.pending_job.replace(task) {
            let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
            state.progress.done = true;
            state.progress.error = Some("Операция отменена".into());
        }
    }

    fn start_pending_job(&mut self, ctx: &egui::Context) {
        if self.background.is_some() {
            return;
        }
        let Some(task) = self.pending_job.take() else {
            return;
        };
        let control = Arc::new(JobControl::new(self.mode));
        if matches!(&task, JobTask::Search { .. }) {
            control.set_interactive(true);
        }
        let progress = Arc::new(Mutex::new(JobProgress::default()));
        let (label, search) = match &task {
            JobTask::Index { .. } => ("Индексирование", None),
            JobTask::Search { state, .. } => ("Поиск", Some(state.clone())),
            JobTask::Export { .. } => ("Экспорт", None),
            JobTask::Sort(_) => (sort::LABEL, None),
        };
        let worker_control = control.clone();
        let worker_progress = progress.clone();
        let worker_search = search.clone();
        let context = ctx.clone();
        let claim = self.cache.scheduler.job();
        let handle = thread::spawn(move || {
            let _claim = claim;
            let result = match task {
                JobTask::Index { source, index } => jobs::run_index(
                    source,
                    index,
                    worker_control.clone(),
                    worker_progress.clone(),
                ),
                JobTask::Search {
                    source,
                    index,
                    delta,
                    query,
                    state,
                } => match source.as_ref() {
                    Table::Csv(file) => jobs::run_search(
                        file.clone(),
                        index,
                        delta,
                        query,
                        0,
                        worker_control.clone(),
                        state,
                    ),
                    Table::Sql(table) => jobs::run_table_search(
                        table.clone(),
                        delta,
                        query,
                        0,
                        worker_control.clone(),
                        state,
                    ),
                },
                JobTask::Sort(task) => task.run(&worker_control, &worker_progress),
                JobTask::Export {
                    sorted: Some((order, index)),
                    source,
                    delta,
                    query,
                    destination,
                    ..
                } => jobs::run_sorted_export(
                    jobs::SortedExport {
                        table: source,
                        index,
                        order,
                        delta,
                        filter: query,
                    },
                    destination,
                    worker_control.clone(),
                    worker_progress.clone(),
                ),
                JobTask::Export {
                    sorted: None,
                    source,
                    delta,
                    query,
                    header,
                    destination,
                } => match source.as_ref() {
                    Table::Csv(file) => jobs::run_filtered_export(
                        file.clone(),
                        delta,
                        query,
                        header,
                        destination,
                        worker_control.clone(),
                        worker_progress.clone(),
                    ),
                    Table::Sql(table) => jobs::run_filtered_sql_export(
                        table.clone(),
                        delta,
                        query,
                        destination,
                        worker_control.clone(),
                        worker_progress.clone(),
                    ),
                },
            };
            let error = result.err().map(|e| {
                if worker_control.is_cancelled() {
                    "Операция отменена".to_owned()
                } else {
                    format!("{e:#}")
                }
            });
            if let Some(state) = worker_search {
                let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
                state.progress.done = true;
                state.progress.error = error;
            } else {
                let mut state = worker_progress.lock().unwrap_or_else(|p| p.into_inner());
                state.done = true;
                state.error = error;
            }
            context.request_repaint();
        });
        control.set_paused(self.foreground.is_some());
        self.background = Some(Background {
            handle,
            control,
            progress,
            search,
            label,
            started: Instant::now(),
            user_paused: false,
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(source) = &self.document.source {
            self.stats.observe_budget(source.policy().budget.used());
        }
        let result = self
            .foreground
            .as_ref()
            .and_then(|f| match f.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(anyhow::anyhow!("Поток загрузки завершился неожиданно")))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = result {
            let task = self
                .foreground
                .take()
                .expect("received a foreground result");
            let cancelled = task.cancel.load(Ordering::Relaxed);
            if let Some(job) = &self.background {
                job.control.set_paused(job.user_paused);
            }
            match result {
                _ if cancelled && task.page => {}
                _ if cancelled => {
                    self.stats.open_started = None;
                    self.notice = "Операция отменена".into();
                }
                Ok(ForegroundResult::PickedFile(path, skip_preview)) => {
                    if let Some(path) = path {
                        if skip_preview
                            || (self.profile.skip_import_for_known
                                && self.profile.find(&path).is_some())
                        {
                            self.open_with_last_settings(&path, ctx);
                        } else {
                            self.begin_import(path, ctx);
                        }
                    } else {
                        self.notice = "Открытие отменено".into();
                    }
                }
                Ok(ForegroundResult::Opened(opened)) => {
                    let open_elapsed = self.stats.open_started.take().map(|t| t.elapsed());
                    self.import = None;
                    self.reset_view();
                    self.document.header = opened.header;
                    self.document.source = Some(opened.source.clone());
                    self.document.sql = opened.sql;
                    self.document.index = opened.index.clone();
                    self.headings = opened.headings;
                    self.page = Some(opened.page);
                    self.delta = DeltaBuffer::new(DELTA_BYTES, HISTORY_BYTES);
                    let mut restore_sql_table = None;
                    if let Some(prefs) = self.pending_prefs.take() {
                        if self.document.sql.is_none() {
                            self.grid.apply_prefs(&prefs.saved_cols, &prefs.hidden_cols);
                        } else {
                            restore_sql_table = prefs.saved_sql_table;
                        }
                    }
                    self.sync_extra_columns();
                    if let (Some(sql), Some(target_name)) = (&self.document.sql, restore_sql_table)
                    {
                        if let Some(id) = sql
                            .dump
                            .tables()
                            .iter()
                            .position(|t| t.name() == target_name)
                        {
                            if id != sql.active {
                                self.switch_table(id, ctx);
                            }
                        }
                    }
                    self.save_active_profile();
                    let (needs_index, nav, open_rows) = {
                        let index = opened.index.read().unwrap_or_else(|p| p.into_inner());
                        (index.needs_index_job(), index.navigation(), index.rows())
                    };
                    let open_source = match nav {
                        NavigationStatus::NativeHit => {
                            self.stats.used_rows_nav = true;
                            self.stats.nav_hits += 1;
                            self.stats.cache_hits += 1;
                            "из rows.nav (токен)"
                        }
                        NavigationStatus::DigestHit => {
                            self.stats.used_rows_nav = true;
                            self.stats.nav_hits += 1;
                            self.stats.cache_hits += 1;
                            "из rows.nav (хеш)"
                        }
                        NavigationStatus::Saved => {
                            self.stats.used_rows_nav = true;
                            "rows.nav создан"
                        }
                        NavigationStatus::Pending => {
                            self.stats.nav_misses += 1;
                            self.stats.cache_misses += 1;
                            "с нуля"
                        }
                        NavigationStatus::Unavailable => "только память",
                        NavigationStatus::MemoryOnly if self.document.sql.is_some() => "SQL-дамп",
                        NavigationStatus::MemoryOnly => "только память",
                    };
                    self.stats.open_elapsed = open_elapsed;
                    self.stats.open_source = open_source.to_owned();
                    self.stats
                        .observe_budget(opened.source.policy().budget.used());
                    if let Some(elapsed) = open_elapsed {
                        self.stats.record(
                            OpKind::Open,
                            elapsed,
                            Some(open_rows),
                            open_source.to_owned(),
                        );
                    }
                    let dur_tail = open_elapsed
                        .map(|d| format!(" за {}", stats::fmt_duration_sec(d)))
                        .unwrap_or_default();
                    if let Some(sql) = &self.document.sql {
                        self.notice = format!(
                            "Открыто таблиц SQL — {}{dur_tail}. Правки сохраняются при переключении.",
                            sql.dump.tables().len()
                        );
                    } else if needs_index {
                        self.notice = format!(
                            "Файл открыт{dur_tail}. Изменения хранятся в памяти до экспорта."
                        );
                        self.queue_job(JobTask::Index {
                            source: opened.source,
                            index: opened.index,
                        });
                    } else {
                        self.notice = format!(
                            "Карта строк загружена ({open_source}){dur_tail}. Доступна навигация по всему файлу."
                        );
                    }
                }
                Ok(ForegroundResult::Page(page)) => {
                    self.page = Some(page);
                }
                Ok(ForegroundResult::Cell(loaded)) => self.receive_cell(loaded, ctx),
                Ok(ForegroundResult::CopyName(text)) => ctx.copy_text(text),
                Ok(ForegroundResult::Compiled(plan)) => {
                    self.applied_query = None;
                    self.applied_expression = Some(plan);
                    self.start_search(ctx);
                }
                Ok(ForegroundResult::Rechecked(row, matched)) => {
                    self.revise_match(row, matched, ctx);
                }
                Ok(ForegroundResult::ValidatedEdit(edit, matched)) => {
                    match self
                        .delta
                        .set(edit.row, edit.column, &edit.original, edit.value)
                    {
                        Ok(()) => {
                            self.notice =
                                "Правка сохранена в памяти. Ctrl/Cmd+Z — отменить.".into();
                            if let Some(matched) = matched {
                                self.revise_match(edit.row, matched, ctx);
                            }
                            self.finish_edit_saved(ctx);
                        }
                        Err(error) => {
                            self.error = Some(format!("{error:#}"));
                            self.fail_pending_switch();
                        }
                    }
                }
                Ok(ForegroundResult::CacheFolder(hot, path)) => {
                    if let Some(path) = path {
                        self.cache.set_folder(hot, path);
                        self.mark_profile_dirty();
                    }
                }
                Ok(ForegroundResult::Destination(Some(destination), filtered)) => {
                    if let Some(source) = self.active_table() {
                        let query = if filtered {
                            let Some(plan) = self.active_filter() else {
                                self.error = Some("Фильтр больше не активен".into());
                                return;
                            };
                            Some(plan)
                        } else {
                            None
                        };
                        if self
                            .sort
                            .view()
                            .is_none_or(|view| !view.order().has_pages())
                        {
                            self.cache.request_rows();
                        }
                        self.queue_job(JobTask::Export {
                            sorted: self
                                .sort
                                .view()
                                .map(|view| (view.order().clone(), self.document.index.clone())),
                            source,
                            delta: self.delta.snapshot(),
                            query,
                            header: self.document.header,
                            destination,
                        });
                        self.notice =
                            "Экспорт использует снимок текущих правок; оригинал не изменяется."
                                .into();
                    }
                }
                Ok(_) => {
                    self.notice = "Готов к работе".into();
                }
                Err(error) => {
                    self.stats.open_started = None;
                    self.error = Some(format!("{error:#}"));
                    self.fail_pending_switch();
                    if task.page && self.sort.view().is_some() {
                        self.sort.clear();
                        self.page = None;
                        self.page_start = 0;
                        self.jump = "1".into();
                        self.pending_page = true;
                    }
                    if self.search_state.is_some() && self.search_revision != self.delta.revision()
                    {
                        self.clear_search(ctx);
                    }
                }
            }
        }
        if self.foreground.is_none() && !self.closing {
            self.prepare_search(ctx);
            if self.pending_page && self.foreground.is_none() {
                self.request_page(ctx);
            }
        }
        if self
            .background
            .as_ref()
            .is_some_and(|job| job.handle.is_finished())
        {
            let job = self.background.take().unwrap();
            let elapsed = job.started.elapsed();
            let dur_s = stats::fmt_duration_sec(elapsed);
            let progress = job.progress();
            let job_kind = match job.label {
                "Экспорт" => OpKind::Export,
                "Поиск" if self.filter => OpKind::Filter,
                "Поиск" => OpKind::Search,
                sort::LABEL => OpKind::Sort,
                _ => OpKind::Index,
            };
            if let Some(error) = &progress.error {
                if !job.control.is_cancelled() {
                    self.error = Some(error.clone());
                    self.stats.record(job_kind, elapsed, None, "ошибка".into());
                } else {
                    self.stats
                        .record(job_kind, elapsed, None, "отменено".into());
                }
            } else if !job.control.is_cancelled() {
                self.notice = match job.label {
                    "Экспорт" => {
                        self.stats.record(
                            OpKind::Export,
                            elapsed,
                            Some(progress.rows),
                            "экспорт CSV".into(),
                        );
                        format!(
                            "Экспорт завершён ({} строк) за {dur_s}. Новый файл сохранён; правки остаются доступны для Undo.",
                            number(progress.rows)
                        )
                    }
                    "Поиск" => {
                        let (origin, matches, total_groups, pruned_groups, trigrams_used) = job
                            .search
                            .as_ref()
                            .map(|s| {
                                let st = s.lock().unwrap_or_else(|e| e.into_inner());
                                let header_hit =
                                    self.document.header && st.bitmap.get(0) == Some(true);
                                (
                                    st.origin,
                                    st.bitmap.count().saturating_sub(u64::from(header_hit)),
                                    st.total_groups,
                                    st.pruned_groups,
                                    st.trigrams_used,
                                )
                            })
                            .unwrap_or((
                                exeditor::jobs::SearchOrigin::Source,
                                progress.matches,
                                0,
                                0,
                                0,
                            ));
                        let base_note = self.stats.record_search_origin(origin);
                        let note = if total_groups > 0 && (pruned_groups > 0 || trigrams_used > 0) {
                            if trigrams_used > 0 {
                                format!("{base_note} (триграммы: {pruned_groups}/{total_groups})")
                            } else {
                                format!("{base_note} (Bloom: {pruned_groups}/{total_groups})")
                            }
                        } else {
                            base_note.to_owned()
                        };
                        self.stats.record(job_kind, elapsed, Some(matches), note);
                        let verb = if self.filter {
                            "Фильтр"
                        } else {
                            "Поиск"
                        };
                        format!("{verb} завершён: {} совпадений за {dur_s}", number(matches))
                    }
                    sort::LABEL => format!("Сортировка завершена за {dur_s}."),
                    _ => {
                        let (nav, indexed_rows) = {
                            let index = self
                                .document
                                .index
                                .read()
                                .unwrap_or_else(|p| p.into_inner());
                            (index.navigation(), index.rows())
                        };
                        let (note, msg) = match nav {
                            NavigationStatus::DigestHit => {
                                self.stats.used_rows_nav = true;
                                self.stats.nav_hits += 1;
                                self.stats.cache_hits += 1;
                                (
                                    "из rows.nav (хеш)",
                                    format!(
                                        "Карта строк проверена по содержимому файла за {dur_s}."
                                    ),
                                )
                            }
                            NavigationStatus::Unavailable => {
                                self.stats.nav_misses += 1;
                                self.stats.cache_misses += 1;
                                (
                                    "только память (диск недоступен)",
                                    format!(
                                        "Индексация завершена за {dur_s} (в памяти, карту записать не удалось)."
                                    ),
                                )
                            }
                            _ => {
                                self.stats.used_rows_nav = true;
                                self.stats.nav_misses += 1;
                                self.stats.cache_misses += 1;
                                (
                                    "rows.nav построен",
                                    format!(
                                        "Индекс готов ({} строк) за {dur_s}. Доступна навигация по всему файлу.",
                                        number(indexed_rows)
                                    ),
                                )
                            }
                        };
                        self.stats.index_elapsed = Some(elapsed);
                        self.stats.index_source = note.into();
                        self.stats
                            .record(OpKind::Index, elapsed, Some(indexed_rows), note.into());
                        msg
                    }
                };
            }
            let joined = job.handle.join().is_ok();
            if !joined {
                self.error = Some("Ошибка фонового потока".into());
            }
            if job.label == sort::LABEL && !self.closing {
                self.finish_sort(
                    joined && progress.error.is_none() && !job.control.is_cancelled(),
                    elapsed,
                    ctx,
                );
            }
        }
        self.sync_sort(ctx);
        self.start_pending_job(ctx);
        if self.sort.view().is_none()
            && self.filter
            && self.foreground.is_none()
            && self.error.is_none()
            && !self.closing
        {
            let (wanted, done) = self
                .search_state
                .as_ref()
                .map(|s| {
                    let state = s.lock().unwrap_or_else(|p| p.into_inner());
                    (
                        state
                            .bitmap
                            .count()
                            .saturating_sub(self.page_start)
                            .min(PAGE_ROWS as u64) as usize,
                        state.progress.done,
                    )
                })
                .unwrap_or((0, true));
            let loaded = self
                .page
                .as_ref()
                .filter(|p| {
                    p.filtered && p.start == self.page_start && p.columns == self.grid.projection
                })
                .map_or(0, |p| p.rows.len());
            if let Some(delay) =
                filtered_page_refresh_delay(wanted, loaded, done, self.page_poll.elapsed())
            {
                if delay.is_zero() {
                    self.page_poll = Instant::now();
                    self.request_page(ctx);
                } else {
                    // A fast job may finish before the next 300 ms refresh.
                    // Keep that refresh scheduled even after the worker exits.
                    ctx.request_repaint_after(delay);
                }
            }
        }
    }

    fn begin_export(&mut self, filtered: bool, ctx: &egui::Context) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        self.spawn_foreground(ctx, move |_| {
            let name = if filtered {
                "filtered.csv"
            } else {
                "edited.csv"
            };
            let destination = rfd::FileDialog::new()
                .set_file_name(name)
                .add_filter("CSV", &["csv"])
                .save_file();
            Ok(ForegroundResult::Destination(destination, filtered))
        });
    }

    fn available_rows(&self) -> u64 {
        if let Some(view) = self.sort.view() {
            return view.len();
        }
        if self.filter {
            self.search_state
                .as_ref()
                .map(|s| s.lock().unwrap_or_else(|p| p.into_inner()).bitmap.count())
                .unwrap_or(0)
        } else {
            self.document
                .index
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .rows()
                .saturating_sub(u64::from(self.document.header))
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        self.settings_window(ctx);
        self.editor_dialog(ctx);
        self.panel_windows(ctx);
        if self.discard.is_some() {
            let mut export_first = false;
            let mut discard = false;
            let mut cancel = false;
            let is_reopen = matches!(self.discard, Some(DiscardAction::Reopen(_)));
            let can_exp = self.document.source.is_some()
                && self.foreground.is_none()
                && self.editor.is_none()
                && !self.sort_stale()
                && !self.closing;
            egui::Window::new("Есть несохранённые правки")
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!(
                        "{} изменённых ячеек в памяти. Исходный файл не изменён.",
                        self.total_changes()
                    ));
                    ui.label(if self.document.sql.is_some() {
                        "Экспортируйте каждую изменённую таблицу в отдельный CSV."
                    } else {
                        "Экспортируйте файл, если хотите сохранить эти правки."
                    });
                    if self.editor.is_some() {
                        ui.label("Есть открытый редактор ячейки. Его текст ещё не применён.");
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(can_exp, egui::Button::new("Экспортировать"))
                            .clicked()
                        {
                            export_first = true;
                        }
                        discard = ui
                            .button(if is_reopen {
                                "Отбросить и переключить"
                            } else {
                                "Продолжить без сохранения"
                            })
                            .clicked();
                        cancel = ui.button("Отмена").clicked();
                    });
                });
            if export_first {
                self.discard = None;
                self.begin_export(self.filter, ctx);
            } else if cancel {
                self.discard = None;
            } else if discard {
                match self.discard.take().unwrap() {
                    DiscardAction::Open => self.pick_file_dialog(false, ctx),
                    DiscardAction::OpenDirect => self.pick_file_dialog(true, ctx),
                    DiscardAction::Import(path) => self.begin_import(path, ctx),
                    DiscardAction::OpenLast(path) => self.open_with_last_settings(&path, ctx),
                    DiscardAction::Reopen(params) => self.execute_reopen(params, ctx),
                    DiscardAction::Exit => {
                        self.allow_close = true;
                        self.closing = true;
                    }
                }
            }
        }
        if let Some(error) = &self.error {
            let mut open = true;
            let mut dismiss = false;
            egui::Window::new("Не удалось выполнить операцию")
                .open(&mut open)
                .collapsible(false)
                .default_width(520.0)
                .show(ctx, |ui| {
                    ui.label(error);
                    ui.add_space(8.0);
                    dismiss = ui.button("Понятно").clicked();
                });
            if !open || dismiss {
                self.error = None;
            }
        }
    }
}

impl eframe::App for ExeditorApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        self.poll_cache(ctx);
        self.poll_settings();
        if let Some(import) = &mut self.import {
            import.poll(ctx);
        }
        if let Some(path) = self.startup_path.take() {
            self.request_open(Some(path), ctx);
        }
        let dropped = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .find_map(|file| file.path.clone())
        });
        if let Some(path) = dropped {
            self.request_open(Some(path), ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.allow_close
                && (self.total_changes() > 0
                    || self
                        .editor
                        .as_ref()
                        .is_some_and(|edit| edit.value != edit.original))
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.discard = Some(DiscardAction::Exit);
            } else {
                self.allow_close = true;
                self.closing = true;
                if self.profile_dirty {
                    self.save_active_profile();
                }
                if self.background.is_some() || self.foreground.is_some() || self.cache.active() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
            }
        }
        if self.closing {
            self.import = None;
            self.cache.cancel();
            self.pending_job = None;
            self.pending_page = false;
            self.pending_filter = None;
            if let Some(job) = &self.background {
                job.control.cancel();
            }
            if let Some(job) = &self.foreground {
                job.cancel.store(true, Ordering::Relaxed);
            }
            if self.background.is_none() && self.foreground.is_none() && !self.cache.active() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            self.notice = "Завершение фоновых операций…".into();
        }
        if !self.closing && self.import.is_none() {
            self.follow_match(ctx);
            self.load_selected_cell(ctx);
        }
        self.shortcuts(ctx);
        self.top_bar(ctx);
        if self.import.is_none() {
            self.status_bar(ctx);
        }
        let mut import_action = ImportAction::None;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(if self.import.is_some() {
                theme::PAPER
            } else {
                theme::GRID
            }))
            .show(ctx, |ui| {
                if let Some(import) = &mut self.import {
                    import_action = import.show(ui, ctx);
                } else if self.document.source.is_some() {
                    self.table(ui, ctx);
                } else {
                    self.welcome(ui, ctx);
                }
            });
        match import_action {
            ImportAction::None => {}
            ImportAction::Cancel => {
                self.import = None;
                self.notice = "Импорт отменён".into();
            }
            ImportAction::Open(config) => {
                self.apply_import_config(config, ctx);
            }
        }
        self.dialogs(ctx);
        if self.profile_dirty && !self.closing {
            self.save_active_profile();
        }
        if self.background.is_some()
            || self.foreground.is_some()
            || self.cache.active()
            || self.import.as_ref().is_some_and(ImportSession::is_busy)
            || self.sort_stale()
            || self.closing
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl Drop for ExeditorApp {
    fn drop(&mut self) {
        self.import = None;
        if self.profile_dirty {
            self.save_active_profile();
        }
        self.cache.cancel();
        if let Some(job) = &self.background {
            job.control.cancel();
        }
        if let Some(job) = &self.foreground {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn completed_fast_search_loads_last_hits_without_waiting_for_input() {
        let elapsed = Duration::from_millis(50);
        assert_eq!(
            filtered_page_refresh_delay(42, 0, false, elapsed),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            filtered_page_refresh_delay(42, 0, true, elapsed),
            Some(Duration::ZERO)
        );
        assert_eq!(
            filtered_page_refresh_delay(42, 30, true, elapsed),
            Some(Duration::ZERO)
        );
        assert_eq!(filtered_page_refresh_delay(42, 42, true, elapsed), None);
        assert_eq!(
            filtered_page_refresh_delay(42, 0, false, Duration::from_millis(400)),
            Some(Duration::ZERO)
        );
    }

    fn source(text: &[u8], options: CsvOptions) -> (tempfile::TempPath, Arc<Source>) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text).unwrap();
        let path = file.into_temp_path();
        let source = Source::open(&path, options).unwrap();
        (path, source)
    }

    #[test]
    fn reopening_with_a_different_header_setting_reuses_physical_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.csv");
        let data = "id,name\n".to_owned() + &"1,example\n".repeat(1023) + "1024,last\n";
        std::fs::write(&path, data).unwrap();
        let cancelled = AtomicBool::new(false);
        let open = |header| {
            let result =
                open_source(path.clone(), CsvOptions::default(), header, &cancelled).unwrap();
            let ForegroundResult::Opened(opened) = result else {
                panic!("expected an open document");
            };
            opened
        };
        let finish = |doc: &Opened| {
            jobs::run_index(
                doc.source.clone(),
                doc.index.clone(),
                Arc::new(JobControl::new(IoMode::Fast)),
                Arc::default(),
            )
            .unwrap();
        };
        let first = open(true);
        assert_eq!(first.headings, ["id", "name"]);
        assert!(first.index.read().unwrap().needs_index_job());
        finish(&first);
        assert_eq!(
            first.index.read().unwrap().navigation(),
            NavigationStatus::Saved
        );
        drop(first);

        let reopened = open(false);
        assert_eq!(reopened.page.rows[0].cells, ["id", "name"]);
        if reopened.index.read().unwrap().needs_index_job() {
            finish(&reopened);
            assert_eq!(
                reopened.index.read().unwrap().navigation(),
                NavigationStatus::DigestHit
            );
        } else {
            assert_eq!(
                reopened.index.read().unwrap().navigation(),
                NavigationStatus::NativeHit
            );
        }
        let page = read_page(
            PageRequest {
                source: reopened.source,
                index: reopened.index,
                start: 1024,
                column: 0,
                header: false,
                hits: None,
            },
            &cancelled,
        )
        .unwrap();
        assert_eq!(page.rows[0].cells, ["1024", "last"]);
        assert!(page.eof);
    }

    #[test]
    fn page_with_header_preserves_exact_original_row_numbers_and_offsets() {
        let mut data = String::from("name,value\n");
        for row in 0..600 {
            data.push_str(&format!("item{row},{row}\n"));
        }
        let (_file, source) = source(data.as_bytes(), CsvOptions::default());
        let opened = open_source(
            source.path.clone(),
            source.options.clone(),
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        let ForegroundResult::Opened(opened) = opened else {
            panic!("expected opened document")
        };
        let page = read_page(
            PageRequest {
                source: source.clone(),
                index: opened.index,
                start: 510,
                column: 0,
                header: true,
                hits: None,
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(page.rows.len(), 90);
        assert_eq!(page.rows[0].number, 511);
        assert_eq!(page.rows[0].cells[0], "item510");
        let record = source
            .reader()
            .next_record(page.rows[0].offset)
            .unwrap()
            .unwrap();
        assert_eq!(record.bytes, b"item510,510");
        assert!(page.eof);
    }

    #[test]
    fn filtered_page_uses_hit_offsets_without_shifting_for_header() {
        let (_file, source) = source(b"name,value\na,1\nb,2\nc,3\n", CsvOptions::default());
        let index = Arc::new(RwLock::new(SparseIndex::new(8)));
        let page = read_page(
            PageRequest {
                source,
                index,
                start: 0,
                column: 1,
                header: true,
                hits: Some(vec![SearchHit { row: 2, offset: 15 }]),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].number, 2);
        assert_eq!(page.rows[0].cells, ["2"]);
    }

    #[test]
    fn cancelled_page_stops_without_returning_stale_data() {
        let (_file, source) = source(b"a,b\nc,d\n", CsvOptions::default());
        let result = read_page(
            PageRequest {
                source,
                index: Arc::new(RwLock::new(SparseIndex::new(8))),
                start: 0,
                column: 0,
                header: false,
                hits: None,
            },
            &AtomicBool::new(true),
        );
        assert!(result.is_err());
    }

    #[test]
    fn commit_checks_whole_record_with_existing_edits_and_escaping() {
        let options = CsvOptions {
            max_record_bytes: 12,
            ..Default::default()
        };
        let (_file, source) = source(b"aaa,bbb", options);
        let mut delta = DeltaBuffer::new(1024, 1024);
        delta.set(0, 0, "aaa", "aaaaa".into()).unwrap();
        let edit = EditValue {
            row: 0,
            offset: 0,
            column: 1,
            original: "bbb".into(),
            value: "\"\"\"".into(),
        };
        assert!(
            validate_edit(source, delta.snapshot(), edit).is_err(),
            "each cell fits but the escaped combined row exceeds 12 bytes"
        );
        assert_eq!(delta.get(0, 0), Some("aaaaa"));
        assert_eq!(delta.get(0, 1), None);
    }

    #[test]
    fn previews_remain_valid_unicode_and_flag_truncation() {
        let text = "я".repeat(PREVIEW_CHARS + 3);
        let (shown, truncated) = preview(&text);
        assert_eq!(shown.chars().count(), PREVIEW_CHARS);
        assert!(truncated);
        assert_eq!(preview("a\nb").0, "a ↵ b");
    }

    fn poll_until_idle(app: &mut ExeditorApp, ctx: &egui::Context) {
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll(ctx);
            if app.foreground.is_none() && app.background.is_none() && app.pending_job.is_none() {
                return;
            }
            assert!(Instant::now() < limit, "document worker did not finish");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn switching_sql_table_cancels_search_and_preserves_local_history_and_close_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("document.SQL");
        std::fs::write(&path, b"CREATE TABLE a (key INT, av TEXT); CREATE TABLE b (key INT, bv TEXT); INSERT INTO a VALUES (0,'old-a'); INSERT INTO b VALUES (0,'old-b');").unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = ExeditorApp::new(&cc, None);
        app.open_now(Some(path.clone()), &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(app.headings, ["key", "av"]);
        let row = &app.page.as_ref().unwrap().rows[0];
        assert_eq!(
            (row.number, row.offset, row.cells[1].as_str()),
            (0, 0, "old-a")
        );
        app.delta.set(0, 1, "old-a", "edit-a".into()).unwrap();
        assert!(app.delta.undo());

        let cancelled = Arc::new(JobControl::new(IoMode::Fast));
        cancelled.set_paused(true);
        let stale_state = Arc::<Mutex<SearchState>>::default();
        let query = SearchQuery {
            text: "old-a".into(),
            column: Some(1),
            case_sensitive: true,
        };
        let handle = thread::spawn({
            let source = app.active_table().unwrap();
            let control = cancelled.clone();
            let state = stale_state.clone();
            let query = query.clone();
            move || {
                let error =
                    jobs::run_table_search(source, Default::default(), query, 10, control, state)
                        .unwrap_err();
                assert!(error.to_string().contains("отменена"));
            }
        });
        app.filter = true;
        app.applied_query = Some(query);
        app.search_state = Some(stale_state.clone());
        app.background = Some(Background {
            handle,
            control: cancelled.clone(),
            progress: Arc::default(),
            search: Some(stale_state.clone()),
            label: "Поиск",
            started: Instant::now(),
            user_paused: true,
        });
        app.switch_table(1, &ctx);
        assert!(cancelled.is_cancelled());
        assert!(!app.filter);
        assert!(app.search_state.is_none());
        assert!(app.applied_query.is_none());
        poll_until_idle(&mut app, &ctx);
        assert!(stale_state.lock().unwrap().progress.error.is_some());
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(app.headings, ["key", "bv"]);
        assert_eq!(app.page.as_ref().unwrap().rows[0].cells, ["0", "old-b"]);
        assert!(app.delta.is_empty());
        assert!(!app.delta.can_redo());

        app.delta.set(0, 1, "old-b", "edit-b".into()).unwrap();
        app.switch_table(0, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.delta.is_empty());
        assert!(app.delta.redo());
        assert_eq!(app.delta.get(0, 1), Some("edit-a"));
        assert_eq!(app.total_changes(), 2);
        app.switch_table(1, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.delta.get(0, 1), Some("edit-b"));
        assert!(app.delta.undo());
        assert!(app.delta.is_empty());
        assert!(app.delta.redo());
        assert_eq!(app.delta.get(0, 1), Some("edit-b"));
        assert!(app.delta.undo());
        assert_eq!(app.total_changes(), 1);

        let mut raw = egui::RawInput::default();
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(raw, |ctx| eframe::App::update(&mut app, ctx, &mut frame));
        assert!(matches!(app.discard, Some(DiscardAction::Exit)));
        assert!(!app.closing);
        assert!(app.delta.is_empty());
    }

    #[test]
    fn cancelled_sql_open_never_publishes_a_catalog_to_the_grid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancel.sql");
        std::fs::write(&path, b"INSERT INTO a VALUES ('test');").unwrap();
        let progress = OpenProgress::default();
        let result = table::open_sql(path, Encoding::Utf8, &AtomicBool::new(true), &progress);
        let error = result.err().expect("cancelled SQL open returned a result");
        assert!(format!("{error:#}").contains("Загрузка отменена"));
        assert!(progress.length.load(Ordering::Relaxed) > 0);
        assert_eq!(progress.scanned.load(Ordering::Relaxed), 0);
    }

    fn stage4_text(operator: exeditor::filter::Operator, value: &str) -> Vec<Vec<Condition>> {
        vec![vec![Condition {
            columns: vec![1],
            operator,
            value: value.into(),
            case_sensitive: true,
        }]]
    }

    fn stage4_edit(app: &mut ExeditorApp, ctx: &egui::Context, edit: EditValue) {
        let source = app.active_table().unwrap();
        let delta = app.delta.snapshot_row(edit.row);
        let filter = app.active_filter().unwrap();
        app.spawn_foreground(ctx, move |_| {
            let (edit, fields) = validate_edit(source, delta, edit)?;
            Ok(ForegroundResult::ValidatedEdit(
                edit,
                Some(filter.matches(&fields)),
            ))
        });
    }

    #[test]
    fn bitmap_grid_pages_past_250000_and_clamps_after_removing_last_match() {
        use exeditor::filter::Operator;
        const LAST: u64 = 250_112;
        const LINE: &[u8] = b"1,keep\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.csv");
        std::fs::write(&path, LINE.repeat(LAST as usize + 1)).unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.mode = IoMode::Fast;
        app.header = false;
        app.open_now(Some(path), &ctx);
        poll_until_idle(&mut app, &ctx);
        app.pending_filter = Some(stage4_text(Operator::Equals, "keep"));
        app.prepare_search(&ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(app.available_rows(), LAST + 1);
        let state = app.search_state.as_ref().unwrap().clone();
        assert!(state.lock().unwrap().hits.is_empty());

        app.page_start = LAST;
        app.request_page(&ctx);
        poll_until_idle(&mut app, &ctx);
        let [row] = app.page.as_ref().unwrap().rows.as_slice() else {
            panic!("expected one row");
        };
        assert_eq!((row.number, row.offset), (LAST, LAST * LINE.len() as u64));
        stage4_edit(
            &mut app,
            &ctx,
            EditValue {
                row: LAST,
                offset: LAST * LINE.len() as u64,
                column: 1,
                original: "keep".into(),
                value: "drop".into(),
            },
        );
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.available_rows(), LAST);
        assert_eq!(app.page_start, LAST - PAGE_ROWS as u64);
        assert_eq!(
            app.page.as_ref().unwrap().rows.last().unwrap().number,
            LAST - 1
        );
        assert!(Arc::ptr_eq(app.search_state.as_ref().unwrap(), &state));

        app.change_history(false, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.delta.is_empty());
        assert_eq!(state.lock().unwrap().bitmap.select(LAST), Some(LAST));
        app.change_history(true, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        let state = state.lock().unwrap();
        assert_eq!(state.bitmap.get(LAST), Some(false));
        assert_eq!(state.progress.matches, LAST);
        assert_eq!(state.bitmap.select(LAST), None);
    }

    #[test]
    fn hidden_sql_filter_tracks_history_during_search_and_exports_applied_query() {
        use exeditor::filter::Operator;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.sql");
        std::fs::write(
            &path,
            "CREATE TABLE t (id INT, status TEXT); INSERT INTO t VALUES (1,'keep'),(2,'drop');",
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.open_now(Some(path), &ctx);
        poll_until_idle(&mut app, &ctx);
        let plan = CompiledFilter::compile(stage4_text(Operator::Regex, "^keep$")).unwrap();
        app.applied_expression = Some(plan.clone());
        let state = Arc::<Mutex<SearchState>>::default();
        let control = Arc::new(JobControl::new(IoMode::Fast));
        control.set_paused(true);
        app.search_state = Some(state.clone());
        app.background = Some(Background {
            handle: thread::spawn({
                let source = app.active_table().unwrap();
                let control = control.clone();
                let state = state.clone();
                move || {
                    jobs::run_table_search(source, Default::default(), plan, 0, control, state)
                        .unwrap()
                }
            }),
            control: control.clone(),
            progress: Arc::default(),
            search: Some(state.clone()),
            label: "Поиск",
            started: Instant::now(),
            user_paused: true,
        });
        assert!(!app.filter);
        let finish_foreground = |app: &mut ExeditorApp| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while app.foreground.is_some() {
                app.poll(&ctx);
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert!(app.error.is_none(), "{:?}", app.error);
        };
        for (row, old, new) in [(0, "keep", "drop"), (1, "drop", "keep")] {
            stage4_edit(
                &mut app,
                &ctx,
                EditValue {
                    row,
                    offset: row,
                    column: 1,
                    original: old.into(),
                    value: new.into(),
                },
            );
            finish_foreground(&mut app);
        }
        for redo in [false, false, true, true] {
            app.change_history(redo, &ctx);
            finish_foreground(&mut app);
            assert_eq!(app.search_revision, app.delta.revision());
            assert_eq!(state.lock().unwrap().bitmap.rows(), 0);
            assert!(!app.filter);
        }
        app.background.as_mut().unwrap().user_paused = false;
        control.set_paused(false);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(state.lock().unwrap().bitmap.select(0), Some(1));
        assert_eq!(state.lock().unwrap().bitmap.count(), 1);

        app.search.dirty = true;
        app.pending_filter = Some(stage4_text(Operator::Regex, "["));
        app.prepare_search(&ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.error.as_ref().unwrap().contains("Regex"));
        assert!(Arc::ptr_eq(app.search_state.as_ref().unwrap(), &state));
        let output = dir.path().join("filtered.csv");
        app.spawn_foreground(&ctx, {
            let output = output.clone();
            move |_| Ok(ForegroundResult::Destination(Some(output), true))
        });
        poll_until_idle(&mut app, &ctx);
        assert_eq!(std::fs::read(output).unwrap(), b"id,status\n2,keep\n");
    }

    #[test]
    fn replacing_query_drops_stale_page_and_cancels_the_paused_generation() {
        use exeditor::filter::Operator;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replace.sql");
        std::fs::write(
            &path,
            "CREATE TABLE t (id INT, status TEXT); INSERT INTO t VALUES (1,'old'),(2,'new');",
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.open_now(Some(path), &ctx);
        poll_until_idle(&mut app, &ctx);
        let stale = Arc::<Mutex<SearchState>>::default();
        let control = Arc::new(JobControl::new(IoMode::Fast));
        control.set_paused(true);
        app.applied_expression =
            Some(CompiledFilter::compile(stage4_text(Operator::Equals, "old")).unwrap());
        app.search_state = Some(stale.clone());
        app.filter = true;
        app.background = Some(Background {
            handle: thread::spawn({
                let source = app.active_table().unwrap();
                let plan = app.active_filter().unwrap();
                let control = control.clone();
                let state = stale.clone();
                move || {
                    assert!(jobs::run_table_search(
                        source,
                        Default::default(),
                        plan,
                        0,
                        control,
                        state
                    )
                    .is_err())
                }
            }),
            control: control.clone(),
            progress: Arc::default(),
            search: Some(stale.clone()),
            label: "Поиск",
            started: Instant::now(),
            user_paused: true,
        });
        let (send, receiver) = mpsc::sync_channel(1);
        app.foreground = Some(Foreground {
            page: true,
            opening: None,
            receiver,
            cancel: Arc::new(AtomicBool::new(true)),
        });
        app.pending_filter = Some(stage4_text(Operator::Equals, "new"));
        app.pending_page = true;
        let mut late = app.page.take().unwrap();
        late.rows.truncate(1);
        late.filtered = true;
        send.send(Ok(ForegroundResult::Page(late))).ok().unwrap();
        app.poll(&ctx);
        assert!(app.page.is_none(), "a cancelled page was published");
        poll_until_idle(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert!(control.is_cancelled());
        assert!(stale.lock().unwrap().progress.error.is_some());
        let current = app.search_state.as_ref().unwrap();
        assert!(!Arc::ptr_eq(current, &stale));
        assert_eq!(current.lock().unwrap().bitmap.select(0), Some(1));
        assert_eq!(app.page.as_ref().unwrap().rows[0].cells, ["2", "new"]);
    }

    #[test]
    fn undo_redo_and_manual_restore_recover_original_optional_quotes() {
        use exeditor::filter::Operator;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quotes.csv");
        std::fs::write(&path, b"\"foo\",x\nbar,x").unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.header = false;
        app.mode = IoMode::Fast;
        app.open_now(Some(path), &ctx);
        poll_until_idle(&mut app, &ctx);
        app.applied_expression = Some(
            CompiledFilter::compile(vec![vec![Condition {
                operator: Operator::RecordContains,
                value: "\"foo\",x".into(),
                case_sensitive: true,
                ..Default::default()
            }]])
            .unwrap(),
        );
        app.start_search(&ctx);
        poll_until_idle(&mut app, &ctx);
        let state = app.search_state.as_ref().unwrap().clone();
        assert_eq!(state.lock().unwrap().bitmap.get(0), Some(true));
        let save = |app: &mut ExeditorApp, value: &str| {
            app.editor = Some(EditValue {
                row: 0,
                offset: 0,
                column: 0,
                original: "foo".into(),
                value: value.into(),
            });
            let modifiers = egui::Modifiers {
                command: true,
                ..Default::default()
            };
            let input = egui::RawInput {
                modifiers,
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| app.dialogs(ctx));
            poll_until_idle(app, &ctx);
            assert!(app.error.is_none(), "{:?}", app.error);
            assert!(app.editor.is_none());
        };
        save(&mut app, "changed");
        assert_eq!(state.lock().unwrap().bitmap.get(0), Some(false));
        app.change_history(false, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(state.lock().unwrap().bitmap.get(0), Some(true));
        app.change_history(true, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(state.lock().unwrap().bitmap.get(0), Some(false));
        save(&mut app, "foo");
        assert!(app.delta.is_empty());
        assert_eq!(state.lock().unwrap().bitmap.get(0), Some(true));
    }

    fn stage7_open(path: PathBuf, encoding: Encoding) -> (egui::Context, ExeditorApp) {
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.header = false;
        app.encoding = encoding;
        app.mode = IoMode::Fast;
        app.open_now(Some(path), &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        (ctx, app)
    }

    fn stage7_frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
        run: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(940.0, 620.0),
            )),
            events,
            modifiers,
            ..Default::default()
        };
        ctx.run(input, run)
    }

    fn stage7_grid(app: &mut ExeditorApp, ctx: &egui::Context, events: Vec<egui::Event>) {
        let _ = stage7_frame(ctx, events, egui::Modifiers::NONE, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.table(ui, ctx));
        });
    }

    fn stage7_click_grid(app: &mut ExeditorApp, ctx: &egui::Context, pos: egui::Pos2) {
        stage7_grid(app, ctx, Vec::new());
        for pressed in [true, false] {
            stage7_grid(
                app,
                ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
    }

    fn stage7_key(
        app: &mut ExeditorApp,
        ctx: &egui::Context,
        key: egui::Key,
        modifiers: egui::Modifiers,
    ) {
        let _ = stage7_frame(
            ctx,
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            modifiers,
            |ctx| app.shortcuts(ctx),
        );
    }

    #[test]
    fn header_click_sets_only_the_next_ctrl_f_scope_and_cell_or_escape_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scope.csv");
        std::fs::write(&path, b"left,needle,other\nright,other,needle\n").unwrap();
        let (ctx, mut app) = stage7_open(path, Encoding::Utf8);
        stage7_grid(&mut app, &ctx, Vec::new());
        let old = Arc::<Mutex<SearchState>>::default();
        let control = Arc::new(JobControl::new(IoMode::Fast));
        control.set_paused(true);
        let handle = thread::spawn({
            let source = app.document.source.clone().unwrap();
            let index = app.document.index.clone();
            let state = old.clone();
            let control = control.clone();
            move || {
                jobs::run_search(
                    source,
                    index,
                    Default::default(),
                    SearchQuery {
                        text: "needle".into(),
                        column: None,
                        case_sensitive: true,
                    },
                    0,
                    control,
                    state,
                )
                .unwrap()
            }
        });
        app.search_state = Some(old.clone());
        app.background = Some(Background {
            handle,
            control: control.clone(),
            progress: Arc::default(),
            search: Some(old.clone()),
            label: "Поиск",
            started: Instant::now(),
            user_paused: true,
        });
        stage7_click_grid(&mut app, &ctx, egui::pos2(315.0, 12.0));
        assert_eq!(app.grid.selected_col, Some(1));
        assert!(Arc::ptr_eq(app.search_state.as_ref().unwrap(), &old));
        assert!(!control.is_cancelled());
        assert!(!old.lock().unwrap().progress.done);
        assert!(app.pending_job.is_none());
        stage7_key(&mut app, &ctx, egui::Key::F, egui::Modifiers::COMMAND);
        assert!(app.quick.focus);
        assert_eq!(app.grid.selected_col, Some(1));
        app.background.as_mut().unwrap().user_paused = false;
        control.set_paused(false);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(old.lock().unwrap().bitmap.count(), 2);

        app.quick.text = "needle".into();
        app.quick_query(true, &ctx);
        poll_until_idle(&mut app, &ctx);
        let scoped = app.search_state.as_ref().unwrap().clone();
        assert_eq!(scoped.lock().unwrap().bitmap.select(0), Some(0));
        assert_eq!(scoped.lock().unwrap().bitmap.count(), 1);
        stage7_key(&mut app, &ctx, egui::Key::Escape, egui::Modifiers::NONE);
        assert_eq!(app.grid.selected_col, None);
        assert!(Arc::ptr_eq(app.search_state.as_ref().unwrap(), &scoped));
        stage7_click_grid(&mut app, &ctx, egui::pos2(315.0, 12.0));
        assert_eq!(app.grid.selected_col, Some(1));
        stage7_click_grid(&mut app, &ctx, egui::pos2(315.0, 37.0));
        assert_eq!(app.grid.selected_col, None);
        assert_eq!(app.cell.target.unwrap().column, 1);
        app.quick_query(true, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(
            app.search_state
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .bitmap
                .count(),
            2
        );
    }

    #[test]
    fn hidden_columns_keep_search_sort_edits_and_export_in_source_coordinates() {
        use exeditor::filter::Operator;
        use exeditor::sort::{Comparison, Direction};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordinates.csv");
        std::fs::write(&path, b"a,left,20,yes\nb,right,10,no\nc,other,30,yes\n").unwrap();
        let (ctx, mut app) = stage7_open(path, Encoding::Utf8);
        stage7_grid(&mut app, &ctx, Vec::new());
        app.grid.columns[0].hidden = true;
        app.grid.columns[1].hidden = true;
        app.grid.columns[3].align = egui::Align::Max;
        app.grid.rebuild();
        assert_eq!(app.grid.visible, [2, 3]);
        app.grid.projection = vec![2, 3];
        app.request_page(&ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.page.as_ref().unwrap().columns, [2, 3]);
        assert_eq!(app.page.as_ref().unwrap().rows[0].cells, ["20", "yes"]);
        stage7_click_grid(&mut app, &ctx, egui::pos2(315.0, 12.0));
        assert_eq!(app.grid.selected_col, Some(3));
        app.quick.text = "yes".into();
        app.quick_query(true, &ctx);
        poll_until_idle(&mut app, &ctx);
        app.quick_sort(2, Comparison::Number, Direction::Asc, &ctx);
        poll_until_idle(&mut app, &ctx);
        let base = app.sort.view().unwrap().order().clone();
        assert_eq!(base.spec().keys[0].column, 2);
        let row = &app.page.as_ref().unwrap().rows[1];
        let target = cell_bar::Target {
            row: row.number,
            offset: row.offset,
            column: 2,
        };
        assert_eq!(target.row, 2);
        app.select_cell(target, "30", false, true, &ctx);
        app.grid.columns[2].hidden = true;
        app.grid.rebuild();
        app.editor.as_mut().unwrap().value = "5".into();
        assert!(app.delta.is_empty());
        let m = egui::Modifiers::COMMAND;
        let _ = stage7_frame(
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: m,
            }],
            m,
            |ctx| app.dialogs(ctx),
        );
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.delta.get(2, 2), Some("5"));
        assert_eq!(app.delta.get(2, 0), None);
        assert_eq!(app.page.as_ref().unwrap().rows[0].number, 2);
        assert!(Arc::ptr_eq(app.sort.view().unwrap().order(), &base));

        app.grid.selected_col = Some(3);
        app.pending_filter = Some(vec![vec![Condition {
            columns: vec![2],
            operator: Operator::Equals,
            value: "5".into(),
            case_sensitive: true,
        }]]);
        app.prepare_search(&ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.available_rows(), 1);
        app.change_history(false, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.delta.is_empty());
        assert_eq!(app.available_rows(), 0);
        app.change_history(true, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.available_rows(), 1);
        assert_eq!(app.page.as_ref().unwrap().rows[0].number, 2);
        assert!(Arc::ptr_eq(app.sort.view().unwrap().order(), &base));
        let output = dir.path().join("output.csv");
        app.spawn_foreground(&ctx, {
            let output = output.clone();
            move |_| Ok(ForegroundResult::Destination(Some(output), true))
        });
        poll_until_idle(&mut app, &ctx);
        assert_eq!(std::fs::read(output).unwrap(), b"c,other,5,yes\n");
        assert!(app.error.is_none(), "{:?}", app.error);
    }

    fn stage7_text_position(
        shapes: &[egui::epaint::ClippedShape],
        label: &str,
    ) -> Option<egui::Pos2> {
        fn find(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|shape| {
            find(&shape.shape, label).filter(|pos| shape.clip_rect.contains(*pos))
        })
    }

    fn stage7_pointer(
        pos: egui::Pos2,
        button: egui::PointerButton,
        pressed: bool,
    ) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn stage7_click_label(
        ctx: &egui::Context,
        label: &str,
        mut paint: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let _ = stage7_frame(ctx, Vec::new(), egui::Modifiers::NONE, &mut paint);
        let frame = stage7_frame(ctx, Vec::new(), egui::Modifiers::NONE, &mut paint);
        let pos = stage7_text_position(&frame.shapes, label).unwrap_or_else(|| {
            panic!(
                "missing visible label {label:?}; painted: {:?}",
                frame
                    .shapes
                    .iter()
                    .filter_map(|s| if let egui::Shape::Text(t) = &s.shape {
                        Some((t.galley.text(), t.pos, s.clip_rect))
                    } else {
                        None
                    })
                    .collect::<Vec<_>>()
            )
        });
        let _ = stage7_frame(
            ctx,
            stage7_pointer(pos, egui::PointerButton::Primary, true),
            egui::Modifiers::NONE,
            &mut paint,
        );
        stage7_frame(
            ctx,
            stage7_pointer(pos, egui::PointerButton::Primary, false),
            egui::Modifiers::NONE,
            paint,
        )
    }

    fn stage7_search_bar(app: &mut ExeditorApp, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| app.search_bar(ui, ctx));
        });
    }

    fn stage7_hits(app: &ExeditorApp) -> Vec<u64> {
        let state = app.search_state.as_ref().unwrap().lock().unwrap();
        (0..state.bitmap.count())
            .map(|i| state.bitmap.select(i).unwrap())
            .collect()
    }

    #[test]
    fn quick_search_widgets_submit_scoped_regex_and_keep_manual_groups_independent() {
        use exeditor::filter::Operator;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quick.csv");
        std::fs::write(&path, "ПРИВЕТ,x\nпривет,y\nother,привет\n").unwrap();
        let (ctx, mut app) = stage7_open(path, Encoding::Utf8);
        app.grid.selected_col = Some(0);
        app.quick.text = "^привет$".into();
        let _ = stage7_click_label(&ctx, "Regex", |ctx| stage7_search_bar(&mut app, ctx));
        stage7_key(&mut app, &ctx, egui::Key::F, egui::Modifiers::COMMAND);
        let _ = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            stage7_search_bar(&mut app, ctx)
        });
        assert!(ctx.memory(|m| m.has_focus(egui::Id::new("search_field"))));
        let _ = stage7_frame(
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
            |ctx| stage7_search_bar(&mut app, ctx),
        );
        poll_until_idle(&mut app, &ctx);
        assert_eq!(stage7_hits(&app), [0, 1]);
        assert!(!app.filter);
        let _ = stage7_click_label(&ctx, "Aa", |ctx| stage7_search_bar(&mut app, ctx));
        let _ = stage7_click_label(&ctx, "Фильтр", |ctx| stage7_search_bar(&mut app, ctx));
        poll_until_idle(&mut app, &ctx);
        assert_eq!(stage7_hits(&app), [1]);
        assert!(app.filter);

        let prior = app.search_state.clone().unwrap();
        app.quick.text = "(".into();
        let _ = stage7_click_label(&ctx, "Фильтр", |ctx| stage7_search_bar(&mut app, ctx));
        poll_until_idle(&mut app, &ctx);
        assert!(app.error.take().is_some(), "invalid regex was accepted");
        assert!(Arc::ptr_eq(app.search_state.as_ref().unwrap(), &prior));
        assert_eq!(stage7_hits(&app), [1]);
        let condition = |column, value: &str| Condition {
            columns: vec![column],
            operator: Operator::Equals,
            value: value.into(),
            case_sensitive: true,
        };
        app.submit_query(
            vec![
                vec![condition(1, "x"), condition(0, "ПРИВЕТ")],
                vec![condition(1, "привет")],
            ],
            true,
            &ctx,
        );
        poll_until_idle(&mut app, &ctx);
        assert_eq!(stage7_hits(&app), [0, 2]);
        assert_eq!(app.grid.selected_col, Some(0));
        let _ = stage7_click_label(&ctx, "Столбец: Столбец 1  ×", |ctx| {
            stage7_search_bar(&mut app, ctx)
        });
        assert_eq!(app.grid.selected_col, None);
        assert_eq!(stage7_hits(&app), [0, 2]);
        let _ = stage7_click_label(&ctx, "Сброс", |ctx| stage7_search_bar(&mut app, ctx));
        assert!(app.search_state.is_none());
        assert!(!app.filter);
        let _ = stage7_click_label(&ctx, "Вся запись", |ctx| {
            stage7_search_bar(&mut app, ctx)
        });
        app.quick.text = "привет,y".into();
        let _ = stage7_click_label(&ctx, "Фильтр", |ctx| stage7_search_bar(&mut app, ctx));
        poll_until_idle(&mut app, &ctx);
        assert_eq!(stage7_hits(&app), [1]);
    }

    #[test]
    fn virtualized_wide_csv_drags_both_scrollbars_and_pages_without_renumbering_ragged_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.csv");
        let wide = (0..4096)
            .map(|id| format!("v{id}"))
            .collect::<Vec<_>>()
            .join(",");
        std::fs::write(
            &path,
            format!("{wide}\nshort,ragged\n{}", "short,row\n".repeat(398)),
        )
        .unwrap();
        let (ctx, mut app) = stage7_open(path, Encoding::Utf8);
        stage7_grid(&mut app, &ctx, Vec::new());
        assert_eq!(app.grid.columns.len(), 4096);
        let drag = |app: &mut ExeditorApp, from, to| {
            stage7_grid(
                app,
                &ctx,
                stage7_pointer(from, egui::PointerButton::Primary, true),
            );
            stage7_grid(app, &ctx, vec![egui::Event::PointerMoved(to)]);
            stage7_grid(
                app,
                &ctx,
                stage7_pointer(to, egui::PointerButton::Primary, false),
            );
            poll_until_idle(app, &ctx);
        };
        drag(&mut app, egui::pos2(110.0, 612.0), egui::pos2(924.0, 612.0));
        assert!(app.grid.x > 700_000.0);
        let page = app.page.as_ref().unwrap();
        let last = page.columns.binary_search(&4095).unwrap();
        assert_eq!(page.rows[0].cells[last], "v4095");
        assert_eq!(page.rows[1].column_count, 2);
        assert!(page.rows[1].cells.is_empty());
        drag(&mut app, egui::pos2(918.0, 612.0), egui::pos2(72.0, 612.0));
        assert_eq!(app.grid.x, 0.0);
        let page = app.page.as_ref().unwrap();
        assert_eq!(page.columns[0], 0);
        assert_eq!(page.rows[1].cells, ["short", "ragged"]);
        drag(&mut app, egui::pos2(932.0, 32.0), egui::pos2(932.0, 604.0));
        assert_eq!(app.grid.top, 400 - app.grid.height as u64);
        assert_eq!(app.page.as_ref().unwrap().rows.last().unwrap().number, 399);
        drag(&mut app, egui::pos2(932.0, 598.0), egui::pos2(932.0, 26.0));
        assert_eq!(app.grid.top, 0);
        for rank in [127, 128, 129] {
            app.navigate(rank, &ctx);
            poll_until_idle(&mut app, &ctx);
            let page = app.page.as_ref().unwrap();
            assert_eq!(page.rows[(rank - page.start) as usize].number, rank);
            assert_eq!(app.grid.top, rank);
        }
        let step = (app.grid.height - 1) as u64;
        stage7_key(&mut app, &ctx, egui::Key::PageDown, egui::Modifiers::NONE);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.grid.top, 129 + step);
        stage7_key(&mut app, &ctx, egui::Key::PageUp, egui::Modifiers::NONE);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.grid.top, 129);
    }

    #[test]
    fn sql_tabs_reset_viewport_widths_alignment_and_selection_at_each_scale() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.sql");
        let mut sql = String::new();
        for (name, width) in [("wide", 4096), ("narrow", 200)] {
            let declarations = (0..width)
                .map(|id| format!("c{id} TEXT"))
                .collect::<Vec<_>>()
                .join(",");
            let values = (0..width)
                .map(|id| format!("'{name}{id}'"))
                .collect::<Vec<_>>()
                .join(",");
            write!(
                sql,
                "CREATE TABLE {name} ({declarations});\nINSERT INTO {name} VALUES ({values});\n"
            )
            .unwrap();
        }
        std::fs::write(&path, sql).unwrap();
        let (ctx, mut app) = stage7_open(path, Encoding::Utf8);
        stage7_grid(&mut app, &ctx, Vec::new());
        assert_eq!(app.grid.columns.len(), 4096);
        app.grid.x = app.grid.content_width() - 819.0;
        stage7_grid(&mut app, &ctx, Vec::new());
        poll_until_idle(&mut app, &ctx);
        let page = app.page.as_ref().unwrap();
        let slot = page.columns.binary_search(&4095).unwrap();
        assert_eq!(page.rows[0].cells[slot], "wide4095");
        app.grid.selected_col = Some(4095);
        app.grid.columns[0].hidden = true;
        app.grid.columns[1].align = egui::Align::Max;
        app.grid.resize_column(2, 300.0);
        app.grid.rebuild();
        let session = app.grid.session;
        let _ = stage7_click_label(&ctx, "narrow", |ctx| app.top_bar(ctx));
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.document.sql.as_ref().unwrap().active, 1);
        assert_ne!(app.grid.session, session);
        assert_eq!(app.grid.selected_col, None);
        assert_eq!(app.grid.x, 0.0);
        assert_eq!(app.grid.top, 0);
        stage7_grid(&mut app, &ctx, Vec::new());
        assert_eq!(app.grid.columns.len(), 200);
        assert_eq!(app.page.as_ref().unwrap().rows[0].cells[0], "narrow0");

        for scale in [1.0, 1.25, 1.5, 2.0] {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(940.0, 620.0) / scale,
                )),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(scale);
            let mut paint = |ctx: &egui::Context| {
                app.top_bar(ctx);
                app.status_bar(ctx);
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.table(ui, ctx));
            };
            let _ = ctx.run(input.clone(), &mut paint);
            let frame = ctx.run(input, paint);
            for label in [
                "Перейти",
                "Regex",
                "Фильтр",
                "Сброс",
                "wide",
                "narrow",
                "Строка",
            ] {
                assert!(
                    stage7_text_position(&frame.shapes, label).is_some(),
                    "missing {label} at {scale}; painted: {:?}",
                    frame
                        .shapes
                        .iter()
                        .filter_map(|s| if let egui::Shape::Text(t) = &s.shape {
                            Some((t.galley.text(), t.pos, s.clip_rect))
                        } else {
                            None
                        })
                        .collect::<Vec<_>>()
                );
            }
        }
        let _ = stage7_click_label(&ctx, "wide", |ctx| app.top_bar(ctx));
        poll_until_idle(&mut app, &ctx);
        stage7_grid(&mut app, &ctx, Vec::new());
        assert_eq!(app.grid.columns.len(), 4096);
        assert!(app.grid.columns.iter().all(|c| !c.hidden
            && c.width == columns::DEFAULT_WIDTH
            && c.align == egui::Align::Min));
        assert_eq!(app.grid.selected_col, None);
        assert_eq!(app.page.as_ref().unwrap().rows[0].cells[0], "wide0");
    }

    fn stage7_popup(app: &mut ExeditorApp, ctx: &egui::Context, pos: egui::Pos2) {
        stage7_grid(app, ctx, Vec::new());
        for pressed in [true, false] {
            stage7_grid(
                app,
                ctx,
                stage7_pointer(pos, egui::PointerButton::Secondary, pressed),
            );
        }
    }

    fn stage7_grid_panel(app: &mut ExeditorApp, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.table(ui, ctx));
    }

    #[test]
    fn header_context_menu_targets_visible_original_column_and_resize_reuses_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("menu.csv");
        std::fs::write(&path, "x,left,20,yes\ny,right,10,no\nz,right,5,yes\n").unwrap();
        let (ctx, mut app) = stage7_open(path, Encoding::Utf8);
        stage7_grid(&mut app, &ctx, Vec::new());
        app.grid.columns[0].hidden = true;
        app.grid.rebuild();
        let header = egui::pos2(315.0, 12.0);
        let border = egui::pos2(420.0, 12.0);
        let grown = egui::pos2(461.0, 12.0);
        stage7_grid(&mut app, &ctx, Vec::new());
        let page_before = app.page.as_ref().unwrap().rows.as_ptr();
        stage7_grid(
            &mut app,
            &ctx,
            stage7_pointer(border, egui::PointerButton::Primary, true),
        );
        stage7_grid(&mut app, &ctx, vec![egui::Event::PointerMoved(grown)]);
        stage7_grid(&mut app, &ctx, vec![egui::Event::PointerMoved(grown)]);
        stage7_grid(
            &mut app,
            &ctx,
            stage7_pointer(grown, egui::PointerButton::Primary, false),
        );
        assert_eq!(app.grid.columns[2].width, columns::DEFAULT_WIDTH + 41.0);
        assert!(app.foreground.is_none());
        assert_eq!(app.page.as_ref().unwrap().rows.as_ptr(), page_before);
        stage7_popup(&mut app, &ctx, header);
        let _ = stage7_click_label(
            &ctx,
            "Выровнять по правому краю",
            |ctx| stage7_grid_panel(&mut app, ctx),
        );
        assert_eq!(app.grid.columns[2].align, egui::Align::Max);
        assert_eq!(app.grid.columns[1].align, egui::Align::Min);
        stage7_popup(&mut app, &ctx, header);
        let _ = stage7_click_label(&ctx, "Сбросить ширину столбца", |ctx| {
            stage7_grid_panel(&mut app, ctx)
        });
        assert_eq!(app.grid.columns[2].width, columns::DEFAULT_WIDTH);
        assert!(app.foreground.is_none());
        assert_eq!(app.page.as_ref().unwrap().rows.as_ptr(), page_before);
        stage7_popup(&mut app, &ctx, header);
        let _ = stage7_click_label(&ctx, "Сортировка", |ctx| {
            stage7_grid_panel(&mut app, ctx)
        });
        let _ = stage7_click_label(
            &ctx,
            "от меньшего к большему  (0-9)",
            |ctx| stage7_grid_panel(&mut app, ctx),
        );
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.sort.view().unwrap().order().spec().keys[0].column, 2);
        let rows: Vec<_> = app
            .page
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .map(|row| row.number)
            .collect();
        assert_eq!(rows, [2, 1, 0]);

        app.quick.text = "20".into();
        stage7_popup(&mut app, &ctx, header);
        let _ = stage7_click_label(
            &ctx,
            "Быстрый фильтр по столбцу…",
            |ctx| stage7_grid_panel(&mut app, ctx),
        );
        let _ = stage7_click_label(&ctx, "Применить фильтр", |ctx| {
            stage7_grid_panel(&mut app, ctx)
        });
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.grid.selected_col, Some(2));
        assert_eq!(stage7_hits(&app), [0]);
    }

    #[test]
    fn cell_bar_copies_cp1251_value_with_crlf_and_only_apply_publishes_the_draft() {
        fn copied(out: &egui::FullOutput) -> Option<&str> {
            out.platform_output
                .commands
                .iter()
                .find_map(|command| match command {
                    egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                    _ => None,
                })
        }
        fn cell_frame(app: &mut ExeditorApp, ctx: &egui::Context) {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| app.cell_bar(ui, ctx));
            });
            app.editor_dialog(ctx);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cp1251.csv");
        let header = format!("{}\r\n{}", "Имя".repeat(90), "ж");
        let input = format!("\"{header}\",other\r\n\"я\r\nё\",text\r\n");
        let (bytes, _, invalid) = encoding_rs::WINDOWS_1251.encode(&input);
        assert!(!invalid);
        std::fs::write(&path, bytes.as_ref()).unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.header = true;
        app.encoding = Encoding::Windows1251;
        app.open_now(Some(path), &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.document.header, "{:?}", app.error);
        stage7_click_grid(&mut app, &ctx, egui::pos2(150.0, 37.0));
        assert_eq!(app.cell_value(), None);
        app.load_selected_cell(&ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.cell_value(), Some("я\r\nё"));
        assert_eq!(app.cell.chars, Some(4));
        let pos = egui::pos2(150.0, 12.0);
        stage7_popup(&mut app, &ctx, pos);
        let out = stage7_click_label(&ctx, "Копировать ячейку", |ctx| {
            stage7_grid_panel(&mut app, ctx)
        });
        assert_eq!(copied(&out), Some("я\r\nё"));
        stage7_popup(&mut app, &ctx, pos);
        let _ = stage7_click_label(&ctx, "Копировать имя столбца", |ctx| {
            stage7_grid_panel(&mut app, ctx)
        });
        let output = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            poll_until_idle(&mut app, ctx)
        });
        assert_eq!(copied(&output), Some(header.as_str()));

        let _ = stage7_click_label(&ctx, "Изменить…", |ctx| cell_frame(&mut app, ctx));
        let _ = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            cell_frame(&mut app, ctx)
        });
        assert!(app.cell.expanded);
        let original = app.editor.as_ref().unwrap().value.clone();
        let _ = stage7_frame(
            &ctx,
            vec![egui::Event::Text(" Ж".into())],
            egui::Modifiers::NONE,
            |ctx| cell_frame(&mut app, ctx),
        );
        assert_ne!(app.editor.as_ref().unwrap().value, original);
        assert!(app.delta.is_empty());
        assert_eq!(app.cell.chars, Some(6));
        let _ = stage7_click_label(&ctx, "Отмена", |ctx| cell_frame(&mut app, ctx));
        assert!(app.editor.is_none());
        assert!(app.delta.is_empty());
        assert_eq!(app.cell.chars, Some(4));

        let _ = stage7_click_label(&ctx, "Изменить…", |ctx| cell_frame(&mut app, ctx));
        let _ = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            cell_frame(&mut app, ctx)
        });
        let _ = stage7_frame(
            &ctx,
            vec![egui::Event::Text(" Ж".into())],
            egui::Modifiers::NONE,
            |ctx| cell_frame(&mut app, ctx),
        );
        let edited = app.editor.as_ref().unwrap().value.clone();
        assert_ne!(edited, original);
        assert!(app.delta.is_empty());
        let _ = stage7_click_label(&ctx, "Применить", |ctx| cell_frame(&mut app, ctx));
        poll_until_idle(&mut app, &ctx);
        assert_eq!(
            app.delta.get(1, 0),
            Some(edited.as_str()),
            "{:?}",
            app.error
        );
        assert_eq!(app.cell.chars, Some(6));
        app.change_history(false, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.delta.is_empty());
        assert_eq!(app.cell.chars, Some(4));
        app.change_history(true, &ctx);
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.delta.get(1, 0), Some(edited.as_str()));
        assert_eq!(app.cell.chars, Some(6));
    }

    #[test]
    fn background_controls_pause_resume_and_cancel_a_running_job() {
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        let control = Arc::new(JobControl::new(IoMode::Fast));
        let (release, wait) = std::sync::mpsc::channel();
        let handle = thread::spawn({
            let control = control.clone();
            move || {
                if wait.recv().is_ok() {
                    assert!(control.checkpoint(0).is_err());
                }
            }
        });
        app.background = Some(Background {
            handle,
            control: control.clone(),
            progress: Arc::default(),
            search: None,
            label: "Поиск",
            started: Instant::now(),
            user_paused: false,
        });
        let _ = stage7_click_label(&ctx, "Пауза", |ctx| app.status_bar(ctx));
        assert!(control.is_paused());
        assert!(app.background.as_ref().unwrap().user_paused);
        let _ = stage7_click_label(&ctx, "Продолжить", |ctx| app.status_bar(ctx));
        assert!(!control.is_paused());
        let _ = stage7_click_label(&ctx, "Пауза", |ctx| app.status_bar(ctx));
        let _ = stage7_click_label(&ctx, "Остановить", |ctx| app.status_bar(ctx));
        assert!(control.is_cancelled());
        release.send(()).unwrap();
        poll_until_idle(&mut app, &ctx);
        assert!(app.background.is_none());
        assert!(app.error.is_none(), "{:?}", app.error);
    }

    #[test]
    fn screen1_avoids_source_and_cache_until_open_and_keeps_buttons_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.csv");
        std::fs::write(&path, b"a,b\n1,hello\n2,\"broken\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.profile.skip_import_for_known = false;
        app.request_open(Some(path.clone()), &ctx);
        assert!(app.import.is_some());
        assert!(app.document.source.is_none());
        assert!(!dir.path().join(".exeditor").exists());
        let frame = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            if let Some(import) = &mut app.import {
                import.poll(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = import.show(ui, ctx);
                });
            }
        });
        assert!(stage7_text_position(&frame.shapes, "Отмена").is_some());
        assert!(stage7_text_position(&frame.shapes, "Открыть").is_some());
    }

    #[test]
    fn stage8_ui_copy_inline_edit_switch_sort_toggle_filter_style_stats_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ux.csv");
        std::fs::write(&path, b"name,val\nalpha,10\nbeta,20\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.header = true;
        app.mode = IoMode::Fast;
        app.open_now(Some(path), &ctx);
        poll_until_idle(&mut app, &ctx);
        stage7_grid(&mut app, &ctx, Vec::new());

        // Select cell (row 1, col 0 -> "alpha") and press Ctrl+C outside input.
        stage7_click_grid(&mut app, &ctx, egui::pos2(120.0, 35.0));
        assert_eq!(app.cell_value(), Some("alpha"));
        let copied = stage7_frame(
            &ctx,
            vec![egui::Event::Copy],
            egui::Modifiers::COMMAND,
            |ctx| app.shortcuts(ctx),
        );
        assert!(copied
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "alpha")));
        assert_eq!(app.notice, "Скопировано");

        // F2 opens inline edit directly in grid; Escape cancels and clears focus.
        stage7_key(&mut app, &ctx, egui::Key::F2, egui::Modifiers::NONE);
        assert!(app.editor.is_some() && app.cell.inline);
        let _ = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            stage7_grid_panel(&mut app, ctx);
            app.editor_dialog(ctx);
        });
        let _ = stage7_frame(
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
            |ctx| app.editor_dialog(ctx),
        );
        assert!(app.editor.is_none() && !app.cell.inline);

        // Unchanged edit switches immediately on click to another cell.
        stage7_key(&mut app, &ctx, egui::Key::F2, egui::Modifiers::NONE);
        assert!(app.editor.is_some());
        stage7_click_grid(&mut app, &ctx, egui::pos2(300.0, 35.0));
        assert!(app.editor.is_none());
        assert_eq!(app.cell_value(), Some("10"));

        // Dirty edit commits and switches on click to another cell.
        stage7_key(&mut app, &ctx, egui::Key::F2, egui::Modifiers::NONE);
        app.editor.as_mut().unwrap().value = "99".into();
        stage7_click_grid(&mut app, &ctx, egui::pos2(120.0, 57.0));
        let _ = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            app.editor_dialog(ctx);
        });
        poll_until_idle(&mut app, &ctx);
        assert_eq!(app.delta.get(1, 1), Some("99"));
        assert_eq!(app.cell_value(), Some("beta"));

        // Live dialect switch with unsaved DeltaBuffer opens confirmation dialog.
        app.request_reopen_settings(b';', Encoding::Utf8, CsvDialect::Literal, true, &ctx);
        assert!(matches!(app.discard, Some(DiscardAction::Reopen(_))));
        app.discard = None;

        // Repeat click on active sort button resets sorting.
        app.grid.selected_col = Some(1);
        app.quick_sort(
            1,
            exeditor::sort::Comparison::Number,
            exeditor::sort::Direction::Asc,
            &ctx,
        );
        poll_until_idle(&mut app, &ctx);
        assert!(app.sort.view().is_some());
        app.reset_order(&ctx);
        poll_until_idle(&mut app, &ctx);
        assert!(app.sort.view().is_none());

        // Filter button fill is neutral when inactive, ACCENT only when active.
        let filter_fill = |app: &mut ExeditorApp| {
            let frame = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.horizontal(|ui| app.search_bar(ui, ctx));
                });
            });
            let pos = stage7_text_position(&frame.shapes, "Фильтр").expect("Фильтр visible");
            frame.shapes.iter().rev().find_map(|s| match &s.shape {
                egui::Shape::Rect(r) if r.rect.contains(pos) => Some(r.fill),
                _ => None,
            })
        };
        assert_ne!(filter_fill(&mut app), Some(theme::ACCENT));
        app.filter = true;
        assert_eq!(filter_fill(&mut app), Some(theme::ACCENT));
        app.filter = false;

        // Cell bar & search bar keep right-side buttons visible across 940x620 scales.
        for scale in [1.0_f32, 1.5, 2.0] {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(940.0, 620.0) / scale,
                )),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(scale);
            let _ = ctx.run(input.clone(), |ctx| app.top_bar(ctx));
            let frame = ctx.run(input, |ctx| app.top_bar(ctx));
            for label in ["Изменить…", "Найти", "Фильтр", "Сброс"] {
                assert!(
                    stage7_text_position(&frame.shapes, label).is_some(),
                    "missing {label} at scale {scale}"
                );
            }
        }

        // Stats and Settings windows render cleanly.
        app.panels.stats = true;
        let _ = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            app.stats_window(ctx);
        });
        let frame = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            app.stats_window(ctx);
        });
        assert!(stage7_text_position(&frame.shapes, "СВОДКА ТЕКУЩЕГО ФАЙЛА").is_some());
        assert!(stage7_text_position(&frame.shapes, "Скопировать отчёт").is_some());
        app.panels.stats = false;

        app.settings = true;
        let _ = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            app.settings_window(ctx);
        });
        let frame = stage7_frame(&ctx, Vec::new(), egui::Modifiers::NONE, |ctx| {
            app.settings_window(ctx);
        });
        assert!(stage7_text_position(&frame.shapes, "ПРОИЗВОДИТЕЛЬНОСТЬ И РЕЖИМ ДИСКА").is_some());
        assert!(stage7_text_position(&frame.shapes, "Обновить размер").is_some());
    }
}
