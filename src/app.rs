mod table;

use self::table::{OpenProgress, SqlSession, Table};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, RwLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{bail, Result};
use eframe::egui::{self, Color32, RichText};
use exeditor::{
    delta::{DeltaBuffer, DeltaSnapshot},
    index::{NavigationStatus, SparseIndex},
    jobs::{self, IoMode, JobControl, JobProgress, SearchHit, SearchQuery, SearchState},
    records::{RecordCursor, RecordSource},
    storage::{CsvOptions, Encoding, Source},
};

const PAGE_ROWS: usize = 128;
const COLUMNS: usize = 12;
const PREVIEW_CHARS: usize = 180;
const MAX_EDIT_BYTES: usize = 1024 * 1024;
const MAX_HITS: usize = 250_000;
const PAGE_REFRESH_INTERVAL: Duration = Duration::from_millis(300);
const DELTA_BYTES: usize = 32 * 1024 * 1024;
const HISTORY_BYTES: usize = 16 * 1024 * 1024;
const ACCENT: Color32 = Color32::from_rgb(65, 212, 180);
const MUTED: Color32 = Color32::from_rgb(142, 157, 174);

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
    column: usize,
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
struct PageRequest<S = Source> {
    source: Arc<S>,
    index: SharedIndex,
    start: u64,
    column: usize,
    header: bool,
    hits: Option<Vec<SearchHit>>,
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
    Page(Page),
    Edit(EditValue),
    ValidatedEdit(EditValue),
    Destination(Option<PathBuf>, bool),
    Noop,
}

struct Foreground {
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
        query: SearchQuery,
        state: Arc<Mutex<SearchState>>,
    },
    Export {
        source: Arc<Table>,
        delta: DeltaSnapshot,
        query: Option<SearchQuery>,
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

enum DiscardAction {
    Open,
    Path(PathBuf),
    Exit,
}

pub struct ExeditorApp {
    source: Option<Arc<Source>>,
    sql: Option<Box<SqlSession>>,
    index: SharedIndex,
    headings: Vec<String>,
    delta: DeltaBuffer,
    foreground: Option<Foreground>,
    pending_page: Option<PageRequest<Table>>,
    background: Option<Background>,
    pending_job: Option<JobTask>,
    page: Option<Page>,
    page_start: u64,
    column_start: usize,
    jump: String,
    filter: bool,
    search_text: String,
    search_column: String,
    case_sensitive: bool,
    search_state: Option<Arc<Mutex<SearchState>>>,
    applied_query: Option<SearchQuery>,
    search_revision: u64,
    editor: Option<EditValue>,
    focus_editor: bool,
    delimiter: u8,
    encoding: Encoding,
    header: bool,
    mode: IoMode,
    settings: bool,
    discard: Option<DiscardAction>,
    allow_close: bool,
    closing: bool,
    document_header: bool,
    error: Option<String>,
    notice: String,
    page_poll: Instant,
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

fn read_page<S: RecordSource>(request: PageRequest<S>, cancelled: &AtomicBool) -> Result<Page> {
    request.source.validate()?;
    let mut reader = request.source.cursor();
    let mut rows = Vec::with_capacity(PAGE_ROWS);
    let filtered = request.hits.is_some();
    let mut eof = false;
    let first = request.start.saturating_add(u64::from(request.header));
    let (mut row, mut offset) = request
        .index
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .anchor(first);
    if request.hits.is_none() {
        while row < first {
            if cancelled.load(Ordering::Relaxed) {
                bail!("Загрузка отменена");
            }
            let Some(record) = reader.read_at(offset)? else {
                eof = true;
                break;
            };
            request
                .index
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .observe(row, offset, record.next_offset);
            offset = record.next_offset;
            row += 1;
        }
    }
    for i in 0..PAGE_ROWS {
        if cancelled.load(Ordering::Relaxed) {
            bail!("Загрузка отменена");
        }
        if eof {
            break;
        }
        if let Some(hits) = &request.hits {
            let Some(hit) = hits.get(i) else {
                break;
            };
            row = hit.row;
            offset = hit.offset;
        }
        let Some(record) = reader.read_at(offset)? else {
            eof = true;
            if !filtered {
                request
                    .index
                    .write()
                    .unwrap_or_else(|p| p.into_inner())
                    .finish();
            }
            break;
        };
        let fields = request.source.decode(record)?;
        let column_count = fields.len();
        let (cells, truncated): (Vec<_>, Vec<_>) = fields
            .iter()
            .skip(request.column)
            .take(COLUMNS)
            .map(|s| preview(s))
            .unzip();
        rows.push(PageRow {
            number: row,
            offset,
            cells,
            truncated,
            column_count,
        });
        if !filtered {
            request
                .index
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .observe(row, offset, record.next_offset);
        }
        offset = record.next_offset;
        row += 1;
        if offset == request.source.end_offset() {
            eof = true;
            if !filtered {
                request
                    .index
                    .write()
                    .unwrap_or_else(|p| p.into_inner())
                    .finish();
            }
        }
    }
    Ok(Page {
        start: request.start,
        column: request.column,
        filtered,
        rows,
        eof,
    })
}

fn open_source(
    path: PathBuf,
    options: CsvOptions,
    header: bool,
    cancelled: &AtomicBool,
) -> Result<ForegroundResult> {
    let source = Source::open(&path, options)?;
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
) -> Result<ForegroundResult> {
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
    Ok(ForegroundResult::ValidatedEdit(edit))
}

impl ExeditorApp {
    pub fn new(cc: &eframe::CreationContext<'_>, path: Option<PathBuf>) -> Self {
        let mut style = (*cc.egui_ctx.style()).clone();
        style.visuals = egui::Visuals::dark();
        style.visuals.panel_fill = Color32::from_rgb(19, 25, 34);
        style.visuals.window_fill = Color32::from_rgb(26, 34, 44);
        style.visuals.extreme_bg_color = Color32::from_rgb(14, 19, 27);
        style.visuals.selection.bg_fill = Color32::from_rgb(31, 93, 84);
        style.visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT);
        style.visuals.widgets.active.bg_fill = Color32::from_rgb(33, 98, 87);
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(44, 62, 73);
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 7.0);
        cc.egui_ctx.set_style(style);
        Self {
            source: None,
            sql: None,
            index: Arc::new(RwLock::new(SparseIndex::new(65_536))),
            headings: Vec::new(),
            delta: DeltaBuffer::new(DELTA_BYTES, HISTORY_BYTES),
            foreground: None,
            pending_page: None,
            background: None,
            pending_job: None,
            page: None,
            page_start: 0,
            column_start: 0,
            jump: "1".into(),
            filter: false,
            search_text: String::new(),
            search_column: String::new(),
            case_sensitive: false,
            search_state: None,
            applied_query: None,
            search_revision: 0,
            editor: None,
            focus_editor: false,
            delimiter: b',',
            encoding: Encoding::Utf8,
            header: true,
            mode: IoMode::Balanced,
            settings: false,
            discard: None,
            allow_close: false,
            closing: false,
            document_header: true,
            error: None,
            notice: "Готов к работе".into(),
            page_poll: Instant::now(),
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
        thread::spawn(move || {
            let result = task(worker_cancel);
            let _ = sender.send(result);
            context.request_repaint();
        });
        self.foreground = Some(Foreground {
            receiver,
            cancel,
            opening: None,
        });
    }

    fn options(&self) -> CsvOptions {
        CsvOptions {
            delimiter: self.delimiter,
            encoding: self.encoding,
            ..Default::default()
        }
    }

    fn active_table(&self) -> Option<Arc<Table>> {
        Some(Arc::new(match &self.sql {
            Some(session) => Table::Sql(session.table().clone()),
            None => Table::Csv(self.source.clone()?),
        }))
    }

    fn total_changes(&self) -> usize {
        self.delta.len() + self.sql.as_ref().map_or(0, |sql| sql.parked_changes)
    }

    /// Discard table-local work before changing row identity. In-flight search
    /// results are isolated in their old state until the worker exits.
    fn reset_view(&mut self) {
        if let Some(job) = &self.background {
            job.control.cancel();
        }
        self.pending_job = None;
        self.pending_page = None;
        self.editor = None;
        self.filter = false;
        self.applied_query = None;
        self.search_state = None;
        self.search_column.clear();
        self.page_start = 0;
        self.column_start = 0;
        self.jump = "1".into();
        self.page = None;
        self.error = None;
    }

    fn switch_table(&mut self, id: usize, ctx: &egui::Context) {
        let Some(sql) = self.sql.as_mut() else {
            return;
        };
        if id == sql.active || self.foreground.is_some() || self.editor.is_some() {
            return;
        }
        if let Err(error) = sql.switch(id, &mut self.delta) {
            self.error = Some(error.to_string());
            return;
        }
        let table = sql.table().clone();
        self.reset_view();
        self.index = Arc::new(RwLock::new(table.navigation()));
        self.headings = table::headings(&table);
        self.notice = format!("{} · {} строк", table.name(), number(table.row_count()));
        self.request_page(ctx);
    }

    fn request_open(&mut self, path: Option<PathBuf>, ctx: &egui::Context) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        if self.total_changes() > 0 {
            self.discard = Some(path.map(DiscardAction::Path).unwrap_or(DiscardAction::Open));
            return;
        }
        self.open_now(path, ctx);
    }

    fn open_now(&mut self, path: Option<PathBuf>, ctx: &egui::Context) {
        let options = self.options();
        let header = self.header;
        self.notice = "Открытие файла…".into();
        let progress = Arc::new(OpenProgress::default());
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
                    table::open_sql(path, options.encoding, &cancel, &worker_progress)
                }
                Some(path) => open_source(path, options, header, &cancel),
                None => Ok(ForegroundResult::Noop),
            }
        });
        if let Some(foreground) = &mut self.foreground {
            foreground.opening = Some(progress);
        }
    }

    fn page_request(&self) -> Option<PageRequest<Table>> {
        let source = self.active_table()?;
        let hits = if self.filter {
            let state = self
                .search_state
                .as_ref()?
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            Some(
                state
                    .hits
                    .iter()
                    .skip(self.page_start as usize)
                    .take(PAGE_ROWS)
                    .copied()
                    .collect(),
            )
        } else {
            None
        };
        Some(PageRequest {
            source,
            index: self.index.clone(),
            start: self.page_start,
            column: self.column_start,
            header: self.document_header,
            hits,
        })
    }

    fn request_page(&mut self, ctx: &egui::Context) {
        let Some(request) = self.page_request() else {
            return;
        };
        if self.foreground.is_some() {
            self.pending_page = Some(request);
        } else {
            self.spawn_foreground(ctx, move |cancel| {
                read_page(request, &cancel).map(ForegroundResult::Page)
            });
        }
    }

    fn queue_job(&mut self, task: JobTask) {
        if let Some(job) = &self.background {
            job.control.cancel();
        }
        self.pending_job = Some(task);
    }

    fn start_pending_job(&mut self, ctx: &egui::Context) {
        if self.background.is_some() {
            return;
        }
        let Some(task) = self.pending_job.take() else {
            return;
        };
        let control = Arc::new(JobControl::new(self.mode));
        let progress = Arc::new(Mutex::new(JobProgress::default()));
        let (label, search) = match &task {
            JobTask::Index { .. } => ("Индексирование", None),
            JobTask::Search { state, .. } => ("Поиск", Some(state.clone())),
            JobTask::Export { .. } => ("Экспорт", None),
        };
        let worker_control = control.clone();
        let worker_progress = progress.clone();
        let worker_search = search.clone();
        let context = ctx.clone();
        let handle = thread::spawn(move || {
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
                        MAX_HITS,
                        worker_control.clone(),
                        state,
                    ),
                    Table::Sql(table) => jobs::run_table_search(
                        table.clone(),
                        delta,
                        query,
                        MAX_HITS,
                        worker_control.clone(),
                        state,
                    ),
                },
                JobTask::Export {
                    source,
                    delta,
                    query,
                    header,
                    destination,
                } => match source.as_ref() {
                    Table::Csv(file) => jobs::run_export(
                        file.clone(),
                        delta,
                        query,
                        header,
                        destination,
                        worker_control.clone(),
                        worker_progress.clone(),
                    ),
                    Table::Sql(table) => jobs::run_sql_export(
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
            user_paused: false,
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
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
            let cancelled = self
                .foreground
                .take()
                .is_some_and(|task| task.cancel.load(Ordering::Relaxed));
            if let Some(job) = &self.background {
                job.control.set_paused(job.user_paused);
            }
            match result {
                _ if cancelled => self.notice = "Операция отменена".into(),
                Ok(ForegroundResult::Opened(opened)) => {
                    self.reset_view();
                    self.document_header = opened.header;
                    self.source = Some(opened.source.clone());
                    self.sql = opened.sql;
                    self.index = opened.index.clone();
                    self.headings = opened.headings;
                    self.page = Some(opened.page);
                    self.delta = DeltaBuffer::new(DELTA_BYTES, HISTORY_BYTES);
                    let needs_index = opened
                        .index
                        .read()
                        .unwrap_or_else(|p| p.into_inner())
                        .needs_index_job();
                    if let Some(sql) = &self.sql {
                        self.notice = format!(
                            "Открыто таблиц SQL — {}. Правки сохраняются при переключении.",
                            sql.dump.tables().len()
                        );
                    } else if needs_index {
                        self.notice =
                            "Файл открыт. Изменения хранятся в памяти до экспорта.".into();
                        self.queue_job(JobTask::Index {
                            source: opened.source,
                            index: opened.index,
                        });
                    } else {
                        self.notice =
                            "Карта строк загружена. Доступна навигация по всему файлу.".into();
                    }
                }
                Ok(ForegroundResult::Page(page)) => {
                    self.page = Some(page);
                }
                Ok(ForegroundResult::Edit(mut edit)) => {
                    if let Some(value) = self.delta.get(edit.row, edit.column) {
                        edit.value = value.to_owned();
                    }
                    self.editor = Some(edit);
                    self.focus_editor = true;
                }
                Ok(ForegroundResult::ValidatedEdit(edit)) => {
                    match self
                        .delta
                        .set(edit.row, edit.column, &edit.original, edit.value)
                    {
                        Ok(()) => {
                            self.editor = None;
                            self.notice =
                                "Правка сохранена в памяти. Ctrl/Cmd+Z — отменить.".into();
                        }
                        Err(error) => {
                            self.error = Some(format!("{error:#}"));
                        }
                    }
                }
                Ok(ForegroundResult::Destination(Some(destination), filtered)) => {
                    if let Some(source) = self.active_table() {
                        let query = if filtered {
                            self.applied_query.clone()
                        } else {
                            None
                        };
                        self.queue_job(JobTask::Export {
                            source,
                            delta: self.delta.snapshot(),
                            query,
                            header: self.document_header,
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
                    self.error = Some(format!("{error:#}"));
                }
            }
            if let Some(request) = self.pending_page.take() {
                self.spawn_foreground(ctx, move |cancel| {
                    read_page(request, &cancel).map(ForegroundResult::Page)
                });
            }
        }
        if self
            .background
            .as_ref()
            .is_some_and(|job| job.handle.is_finished())
        {
            let job = self.background.take().unwrap();
            let progress = job.progress();
            if let Some(error) = &progress.error {
                if !job.control.is_cancelled() {
                    self.error = Some(error.clone());
                }
            } else if !job.control.is_cancelled() {
                self.notice = match job.label {
                    "Экспорт" => {
                        "Экспорт завершён. Новый файл сохранён; правки остаются доступны для Undo."
                            .into()
                    }
                    "Поиск" => {
                        format!("Поиск завершён: {} совпадений", number(progress.matches))
                    }
                    _ => match self
                        .index
                        .read()
                        .unwrap_or_else(|p| p.into_inner())
                        .navigation()
                    {
                        NavigationStatus::DigestHit => {
                            "Карта строк проверена по содержимому файла.".into()
                        }
                        NavigationStatus::Unavailable => {
                            "Не удалось записать карту строк. Навигация доступна в памяти.".into()
                        }
                        _ => "Индекс готов. Доступна навигация по всему файлу.".into(),
                    },
                };
            }
            if job.handle.join().is_err() {
                self.error = Some("Ошибка фонового потока".into());
            }
        }
        self.start_pending_job(ctx);
        if self.filter && self.foreground.is_none() && self.error.is_none() && !self.closing {
            let (wanted, done) = self
                .search_state
                .as_ref()
                .map(|s| {
                    let state = s.lock().unwrap_or_else(|p| p.into_inner());
                    (
                        state
                            .hits
                            .len()
                            .saturating_sub(self.page_start as usize)
                            .min(PAGE_ROWS),
                        state.progress.done,
                    )
                })
                .unwrap_or((0, true));
            let loaded = self
                .page
                .as_ref()
                .filter(|p| {
                    p.filtered && p.start == self.page_start && p.column == self.column_start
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

    fn begin_search(&mut self, ctx: &egui::Context) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        let Some(source) = self.active_table() else {
            return;
        };
        let column = if self.search_column.trim().is_empty() {
            None
        } else {
            match self.search_column.trim().parse::<usize>() {
                Ok(column) if column > 0 && column <= 4096 => Some(column - 1),
                _ => {
                    self.error = Some(
                        "Номер столбца должен быть от 1 до 4096; пустое поле означает все столбцы."
                            .into(),
                    );
                    return;
                }
            }
        };
        let query = SearchQuery {
            text: self.search_text.clone(),
            column,
            case_sensitive: self.case_sensitive,
        };
        let state = Arc::new(Mutex::new(SearchState::default()));
        self.search_state = Some(state.clone());
        self.applied_query = Some(query.clone());
        self.search_revision = self.delta.revision();
        self.filter = true;
        self.page_start = 0;
        self.queue_job(JobTask::Search {
            source,
            index: self.index.clone(),
            delta: self.delta.snapshot(),
            query,
            state,
        });
        self.request_page(ctx);
    }

    fn begin_edit(&mut self, row: u64, offset: u64, column: usize, ctx: &egui::Context) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        let Some(source) = self.active_table() else {
            return;
        };
        self.spawn_foreground(ctx, move |_| {
            source.validate()?;
            let mut reader = source.cursor();
            let record = reader
                .read_at(offset)?
                .ok_or_else(|| anyhow::anyhow!("Строка больше не существует"))?;
            let fields = source.decode(record)?;
            let original = fields
                .get(column)
                .ok_or_else(|| anyhow::anyhow!("Ячейка отсутствует в этой строке"))?
                .clone();
            if original.len() > MAX_EDIT_BYTES {
                bail!(
                    "Ячейка больше 1 МиБ. Просмотр доступен, редактирование ограничено для защиты памяти."
                );
            }
            Ok(ForegroundResult::Edit(EditValue {
                row,
                offset,
                column,
                value: original.clone(),
                original,
            }))
        });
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
        if self.filter {
            self.search_state
                .as_ref()
                .map(|s| s.lock().unwrap_or_else(|p| p.into_inner()).hits.len() as u64)
                .unwrap_or(0)
        } else {
            self.index
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .rows()
                .saturating_sub(u64::from(self.document_header))
        }
    }

    fn table_picker(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(sql) = self.sql.as_mut() else {
            return;
        };
        let enabled = self.foreground.is_none()
            && self.editor.is_none()
            && self.discard.is_none()
            && !self.closing
            && self
                .background
                .as_ref()
                .is_none_or(|job| job.label != "Экспорт")
            && !matches!(self.pending_job, Some(JobTask::Export { .. }));
        let active = sql.active;
        let mut selected = active;
        let count = sql.dump.tables().len();
        let modified = !self.delta.is_empty();
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("SQL").strong().color(ACCENT));
            ui.label(format!("Таблица {} из {count}", active + 1));
            ui.add_enabled_ui(enabled, |ui| {
                ui.horizontal(|ui| {
                    let title = sql.table().name();
                    let short = if title.chars().count() > 40 {
                        format!("{}…", title.chars().take(39).collect::<String>())
                    } else {
                        title.to_owned()
                    };
                    egui::ComboBox::from_id_salt("sql_table")
                        .width(310.0)
                        .selected_text(if modified {
                            format!("● {short}")
                        } else {
                            short
                        })
                        .show_ui(ui, |ui| {
                            let filter = sql.find_table.trim().to_lowercase();
                            let mut any = false;
                            for (i, table) in sql.dump.tables().iter().enumerate() {
                                if !filter.is_empty()
                                    && !table.name().to_lowercase().contains(&filter)
                                {
                                    continue;
                                }
                                any = true;
                                let dirty = if i == active { modified } else { sql.dirty(i) };
                                let marker = if dirty { "● " } else { "" };
                                let label = format!(
                                    "{marker}{}  ·  {} строк",
                                    table.name(),
                                    number(table.row_count())
                                );
                                ui.selectable_value(&mut selected, i, label);
                            }
                            if !any {
                                ui.weak("Нет подходящих таблиц");
                            }
                        })
                        .response
                        .on_hover_text(title);
                    if count > 6 {
                        ui.add(
                            egui::TextEdit::singleline(&mut sql.find_table)
                                .hint_text("Фильтр имён таблиц")
                                .desired_width(165.0),
                        );
                    }
                });
            });
            ui.weak(format!("{} столбцов", sql.table().columns().len()));
        });
        if selected != active {
            self.switch_table(selected, ctx);
        }
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(23, 31, 41))
                    .inner_margin(16.0),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("EXEDITOR").size(22.0).strong().color(ACCENT));
                    ui.label(
                        RichText::new("/  LARGE DATA WORKSPACE")
                            .size(11.0)
                            .color(MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Настройки").clicked() {
                            self.settings = true;
                        }
                        if ui
                            .add_enabled(
                                self.foreground.is_none(),
                                egui::Button::new("Открыть CSV / SQL"),
                            )
                            .clicked()
                        {
                            self.request_open(None, ctx);
                        }
                    });
                });
                if let Some(source) = self.source.clone() {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(
                                source
                                    .path
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy(),
                            )
                            .strong()
                            .size(17.0),
                        )
                        .on_hover_text(source.path.display().to_string());
                        ui.label(RichText::new(bytes(source.len)).color(MUTED));
                        let changes = self.total_changes();
                        if changes > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "● {} правок в памяти",
                                    number(changes as u64)
                                ))
                                .color(ACCENT),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.menu_button("Экспорт", |ui| {
                                if ui
                                    .add_enabled(
                                        self.foreground.is_none(),
                                        egui::Button::new(if self.sql.is_some() {
                                            "Активная таблица в CSV…"
                                        } else {
                                            "Весь файл с правками…"
                                        }),
                                    )
                                    .clicked()
                                {
                                    self.begin_export(false, ctx);
                                    ui.close_menu();
                                }
                                if ui
                                    .add_enabled(
                                        self.foreground.is_none() && self.applied_query.is_some(),
                                        egui::Button::new("Все строки по фильтру…"),
                                    )
                                    .clicked()
                                {
                                    self.begin_export(true, ctx);
                                    ui.close_menu();
                                }
                                ui.separator();
                                ui.label(
                                    RichText::new("Только в новый файл. Оригинал сохраняется.")
                                        .small()
                                        .color(MUTED),
                                );
                                ui.label(
                                    RichText::new(
                                        "Фильтр проверяется по всем строкам с текущими правками.",
                                    )
                                    .small()
                                    .color(MUTED),
                                );
                            });
                            if ui
                                .add_enabled(
                                    self.editor.is_none()
                                        && self.foreground.is_none()
                                        && self.delta.can_redo(),
                                    egui::Button::new("Повторить"),
                                )
                                .on_hover_text("Ctrl/Cmd+Shift+Z или Ctrl/Cmd+Y")
                                .clicked()
                            {
                                self.delta.redo();
                            }
                            if ui
                                .add_enabled(
                                    self.editor.is_none()
                                        && self.foreground.is_none()
                                        && self.delta.can_undo(),
                                    egui::Button::new("Отменить"),
                                )
                                .on_hover_text("Ctrl/Cmd+Z")
                                .clicked()
                            {
                                self.delta.undo();
                            }
                        });
                    });
                    self.table_picker(ui, ctx);
                }
            });
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar").exact_width(275.0).resizable(false).frame(egui::Frame::new().fill(Color32::from_rgb(23, 31, 41)).inner_margin(18.0)).show(ctx, |ui| {
            ui.label(RichText::new("НАЙТИ И ОТФИЛЬТРОВАТЬ").small().strong().color(MUTED));
            ui.add_space(8.0);
            let search = ui.add(egui::TextEdit::singleline(&mut self.search_text).id(egui::Id::new("search_field")).hint_text("Текст в ячейках…").desired_width(f32::INFINITY));
            let enter = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                ui.label("Столбец");
                ui.add(egui::TextEdit::singleline(&mut self.search_column).hint_text("Все").desired_width(65.0));
                ui.label(RichText::new("номер от 1").small().color(MUTED));
            });
            ui.checkbox(&mut self.case_sensitive, "Учитывать регистр");
            if ui.add_sized([ui.available_width(), 34.0], egui::Button::new(RichText::new("Найти строки").color(ACCENT))).clicked() || enter { self.begin_search(ctx); }
            let hint = if self.sql.is_some() {
                "Поиск по активной таблице. Пустой запрос выбирает все строки данных."
            } else {
                "Точный фрагмент текста. Пустой запрос — все строки. Поиск включает заголовок."
            };
            ui.label(RichText::new(hint).small().color(MUTED));
            if self.search_state.is_some() {
                ui.add_space(7.0);
                if ui.checkbox(&mut self.filter, "Показать только совпадения").changed() { self.page_start = 0; self.request_page(ctx); }
                let (count, retained, truncated, done) = {
                    let state = self.search_state.as_ref().unwrap().lock().unwrap_or_else(|p| p.into_inner());
                    (state.progress.matches, state.hits.len(), state.progress.truncated, state.progress.done)
                };
                ui.label(RichText::new(number(count)).size(27.0).strong().color(ACCENT));
                ui.label(RichText::new(if done { "найдено совпадений" } else { "совпадений · поиск продолжается" }).small().color(MUTED));
                if truncated {
                    ui.colored_label(Color32::from_rgb(244, 197, 114), format!("В таблице первые {}. Экспорт фильтра включает все совпадения.", number(retained as u64)));
                }
                if self.search_revision != self.delta.revision() {
                    ui.colored_label(Color32::from_rgb(244, 197, 114), "Правки изменились после поиска. Обновите поиск, чтобы пересчитать выборку.");
                }
            }
            ui.add_space(20.0); ui.separator(); ui.add_space(10.0);
            ui.label(RichText::new("ДИСК И ПАМЯТЬ").small().strong().color(MUTED));
            ui.add_space(6.0);
            let old_mode = self.mode;
            egui::ComboBox::from_id_salt("io_mode").width(235.0).selected_text(match self.mode { IoMode::Quiet => "Бережно · 8 МиБ/с", IoMode::Balanced => "Баланс · 40 МиБ/с", IoMode::Fast => "Максимальная скорость" }).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.mode, IoMode::Quiet, "Бережно · 8 МиБ/с");
                ui.selectable_value(&mut self.mode, IoMode::Balanced, "Баланс · 40 МиБ/с");
                ui.selectable_value(&mut self.mode, IoMode::Fast, "Максимальная скорость");
            });
            if self.mode != old_mode { if let Some(job) = &self.background { job.control.set_mode(self.mode); } }
            ui.label(RichText::new("Лимит фонового чтения. Для HDD начните с «Бережно». Процент загрузки диска зависит от ОС и других программ.").small().color(MUTED));
            ui.add_space(10.0);
            let (indexed, index_bytes, complete, needs_job) = {
                let index = self.index.read().unwrap_or_else(|p| p.into_inner());
                (index.rows(), index.memory_bytes(), index.complete(), index.needs_index_job())
            };
            let (index_bytes, edits, history) = self.sql.as_ref().map_or(
                (index_bytes, self.delta.memory_bytes(), self.delta.history_bytes()),
                |sql| (
                    sql.index_bytes,
                    self.delta.memory_bytes() + sql.parked_bytes,
                    self.delta.history_bytes() + sql.parked_history,
                ),
            );
            egui::Grid::new("memory").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                ui.label("Индекс"); ui.label(bytes(index_bytes as u64)); ui.end_row();
                ui.label("Правки");
                ui.label(format!("{} / 32 МиБ", bytes(edits as u64)));
                ui.end_row();
                ui.label("История");
                ui.label(format!("{} / 16 МиБ", bytes(history as u64)));
                ui.end_row();
            });
            ui.add_space(6.0);
            ui.label(RichText::new("Это бюджеты структур, не общий RSS. Файловым кешем управляет ОС.").small().color(MUTED));
            ui.add_space(10.0);
            let scope = if self.sql.is_some() {
                "в таблице"
            } else if complete {
                "в файле"
            } else {
                "проиндексировано"
            };
            ui.label(format!("{} строк {scope}", number(indexed)));
            if self.background.is_none() && needs_job && ui.button("Продолжить индексирование").clicked() {
                if let Some(source) = &self.source { self.queue_job(JobTask::Index { source: source.clone(), index: self.index.clone() }); }
            }
            ui.add_space(15.0); ui.separator(); ui.add_space(8.0);
            ui.label(RichText::new("Двойной щелчок — изменить ячейку\nCtrl/Cmd+Z — отменить\nCtrl/Cmd+S — экспортировать").small().color(MUTED));
        });
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(23, 31, 41))
                    .inner_margin(12.0),
            )
            .show(ctx, |ui| {
                if let Some(task) = &self.foreground {
                    if let Some(opening) = &task.opening {
                        let total = opening.length.load(Ordering::Relaxed);
                        if total > 0 {
                            let scanned = opening.scanned.load(Ordering::Relaxed);
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new("Чтение SQL-дампа").strong().color(ACCENT));
                                ui.add(
                                    egui::ProgressBar::new(scanned as f32 / total as f32)
                                        .desired_width(220.0)
                                        .show_percentage(),
                                );
                                ui.label(format!("{} из {}", bytes(scanned), bytes(total)));
                                if ui.button("Отменить").clicked() {
                                    task.cancel.store(true, Ordering::Relaxed);
                                }
                            });
                            return;
                        }
                    }
                }
                if let Some(job) = &mut self.background {
                    let progress = job.progress();
                    let fraction = self.source.as_ref().map_or(0.0, |source| {
                        if let Some(sql) = &self.sql {
                            let rows = sql.table().row_count().max(1);
                            return (progress.rows as f64 / rows as f64).min(1.0) as f32;
                        }
                        if source.len == 0 {
                            1.0
                        } else {
                            (progress.bytes as f64 / source.len as f64).min(1.0) as f32
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(job.label).strong().color(ACCENT));
                        ui.add(
                            egui::ProgressBar::new(fraction)
                                .desired_width(230.0)
                                .show_percentage(),
                        );
                        ui.label(format!(
                            "{} · {} строк",
                            bytes(progress.bytes),
                            number(progress.rows)
                        ));
                        let paused = job.user_paused;
                        if ui
                            .button(if paused {
                                "Продолжить"
                            } else {
                                "Пауза"
                            })
                            .clicked()
                        {
                            job.user_paused = !paused;
                            job.control
                                .set_paused(job.user_paused || self.foreground.is_some());
                        }
                        if ui.button("Остановить").clicked() {
                            job.control.cancel();
                            if let Some(JobTask::Search { state, .. }) = self.pending_job.take() {
                                let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
                                state.progress.done = true;
                                state.progress.error = Some("Операция отменена".into());
                            }
                        }
                        if self.foreground.is_some() {
                            ui.spinner();
                            ui.label("Загрузка страницы…");
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        if self.foreground.is_some() {
                            ui.spinner();
                        }
                        ui.label(RichText::new(&self.notice).small().color(MUTED));
                    });
                }
            });
    }

    fn table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let available = self.available_rows();
        let complete = self
            .index
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .complete();
        let mut navigate = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if self.filter {
                    "РЕЗУЛЬТАТЫ ПОИСКА"
                } else {
                    "ТАБЛИЦА"
                })
                .small()
                .strong()
                .color(MUTED),
            );
            ui.label(
                RichText::new(format!(
                    "{}{} строк",
                    number(available),
                    if !complete && !self.filter { "+" } else { "" }
                ))
                .small()
                .color(MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(self.column_start > 0, egui::Button::new("< Столбцы"))
                    .clicked()
                {
                    self.column_start = self.column_start.saturating_sub(COLUMNS);
                    navigate = true;
                }
                let cols = self
                    .page
                    .as_ref()
                    .map(|p| p.rows.iter().map(|r| r.column_count).max().unwrap_or(0))
                    .unwrap_or(0)
                    .max(self.headings.len());
                if ui
                    .add_enabled(
                        self.column_start + COLUMNS < cols,
                        egui::Button::new("Столбцы >"),
                    )
                    .clicked()
                {
                    self.column_start += COLUMNS;
                    navigate = true;
                }
                ui.label(
                    RichText::new(format!(
                        "{}–{}",
                        self.column_start + 1,
                        (self.column_start + COLUMNS).min(cols).max(1)
                    ))
                    .small()
                    .color(MUTED),
                );
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add_enabled(self.page_start > 0, egui::Button::new("|<")).on_hover_text("В начало").clicked() { self.page_start = 0; navigate = true; }
            if ui.add_enabled(self.page_start > 0, egui::Button::new("< Назад")).clicked() { self.page_start = self.page_start.saturating_sub(PAGE_ROWS as u64); navigate = true; }
            let has_next = self.page_start + (PAGE_ROWS as u64) < available || (!self.filter && self.page.as_ref().is_some_and(|p| !p.eof && p.rows.len() == PAGE_ROWS));
            if ui.add_enabled(has_next, egui::Button::new("Далее >")).clicked() { self.page_start = self.page_start.saturating_add(PAGE_ROWS as u64); navigate = true; }
            ui.add_space(8.0); ui.label(if self.filter { "Позиция в выборке" } else { "Строка данных" });
            let response = ui.add(egui::TextEdit::singleline(&mut self.jump).desired_width(105.0));
            if ui.button("Перейти").clicked() || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                match self.jump.trim().parse::<u64>() {
                    Ok(row) if row > 0 && row <= available => { self.page_start = row - 1; navigate = true; }
                    _ => { self.error = Some(format!("Введите номер от 1 до {}. Дальние строки станут доступны по мере индексирования.", number(available))); }
                }
            }
            if self.foreground.is_some() { ui.spinner(); }
        });
        ui.add_space(10.0);
        if navigate {
            self.request_page(ctx);
        }
        let Some(page) = &self.page else {
            ui.centered_and_justified(|ui| {
                ui.spinner();
            });
            return;
        };
        if page.filtered != self.filter
            || page.start != self.page_start
            || page.column != self.column_start
        {
            ui.centered_and_justified(|ui| {
                ui.spinner();
                ui.label("Загружаем видимые строки…");
            });
            return;
        }
        if page.rows.is_empty() && (self.sql.is_none() || self.filter) {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(if self.filter {
                        "Совпадений пока нет"
                    } else {
                        "В файле нет строк данных"
                    })
                    .size(20.0)
                    .color(MUTED),
                );
            });
            return;
        }
        let count = page.rows.len();
        let start = page.start;
        let colstart = page.column;
        let mut edit = None;
        let row_height = 30.0;
        let column_width = 170.0;
        let visible_columns = page
            .rows
            .iter()
            .map(|r| r.column_count)
            .max()
            .unwrap_or(0)
            .max(self.headings.len())
            .saturating_sub(colstart)
            .min(COLUMNS);
        let view_id = self.sql.as_ref().map(|session| session.active);
        egui::ScrollArea::horizontal().id_salt(("table_horizontal", view_id)).auto_shrink([false, false]).show(ui, |ui| {
            ui.set_min_width(78.0 + visible_columns as f32 * (column_width + 3.0));
            ui.horizontal(|ui| {
                ui.add_sized([72.0, 29.0], egui::Label::new(RichText::new("СТРОКА").small().color(MUTED)));
                for c in 0..visible_columns {
                    let col = colstart + c;
                    let edited_heading = self.document_header.then(|| self.delta.get(0, col)).flatten().map(preview);
                    let heading = edited_heading.as_ref().map(|v| v.0.as_str()).or_else(|| self.headings.get(col).map(String::as_str)).unwrap_or("");
                    let label = if heading.is_empty() { format!("Столбец {}", col + 1) } else { format!("{} · {}", col + 1, heading) };
                    ui.add_sized([column_width, 29.0], egui::Label::new(RichText::new(label).strong().color(ACCENT)).truncate());
                }
            });
            ui.separator();
            if count == 0 {
                ui.weak("В таблице нет строк данных");
            }
            egui::ScrollArea::vertical().id_salt(("table_vertical", view_id, start, self.filter)).auto_shrink([false, false]).show_rows(ui, row_height, count, |ui, visible| {
                for position in visible {
                    let row = &page.rows[position];
                    let fill = if position % 2 == 0 { Color32::from_rgb(23, 31, 41) } else { Color32::from_rgb(19, 25, 34) };
                    egui::Frame::new().fill(fill).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            ui.add_sized([72.0, row_height], egui::Label::new(RichText::new(number(row.number + 1)).monospace().color(MUTED)));
                            for c in 0..visible_columns {
                                let col = colstart + c;
                                let exists = col < row.column_count;
                                let changed = self.delta.get(row.number, col);
                                let changed_preview = changed.map(preview);
                                let value = changed_preview.as_ref().map(|p| p.0.as_str()).or_else(|| row.cells.get(c).map(String::as_str)).unwrap_or("");
                                let truncated = changed_preview.as_ref().map(|p| p.1).unwrap_or_else(|| row.truncated.get(c).copied().unwrap_or(false));
                                let label = if truncated { format!("{value}…") } else { value.to_owned() };
                                let text = RichText::new(label).color(if changed.is_some() { ACCENT } else { Color32::from_rgb(218, 226, 234) });
                                let response = ui.add_sized([column_width, row_height], egui::Label::new(text).truncate().sense(egui::Sense::click()));
                                if truncated { response.clone().on_hover_text("Предпросмотр сокращён. Двойной щелчок открывает полное значение (до 1 МиБ)."); }
                                if response.double_clicked() && exists { edit = Some((row.number, row.offset, col)); }
                            }
                        });
                    });
                }
            });
        });
        if let Some((row, offset, column)) = edit {
            self.begin_edit(row, offset, column, ctx);
        }
    }

    fn welcome(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space((ui.available_height() * 0.16).max(20.0));
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("Большие CSV и SQL-дампы").size(40.0).strong());
            ui.add_space(12.0);
            ui.label(
                RichText::new("Миллионы строк. Только нужные данные в памяти.")
                    .size(18.0)
                    .color(MUTED),
            );
            ui.add_space(30.0);
            if ui
                .add_sized(
                    [240.0, 48.0],
                    egui::Button::new(RichText::new("Открыть CSV / SQL").size(18.0).color(ACCENT)),
                )
                .clicked()
            {
                self.request_open(None, ctx);
            }
            ui.add_space(10.0);
            ui.label(
                RichText::new("или перетащите файл в окно · Ctrl/Cmd+O")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(32.0);
            ui.horizontal(|ui| {
                let side = (ui.available_width() - 650.0).max(0.0) / 2.0;
                ui.add_space(side);
                for (title, detail) in [
                    (
                        "01 / ПРОСМОТР",
                        "Оконное отображение памяти\nи виртуализация таблицы",
                    ),
                    (
                        "02 / ПОИСК",
                        "Фоновое сканирование\nс паузой и лимитом скорости",
                    ),
                    (
                        "03 / ПРАВКИ",
                        "Изменения в RAM, Undo/Redo\nи экспорт в новый файл",
                    ),
                ] {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(26, 34, 44))
                        .inner_margin(16.0)
                        .show(ui, |ui| {
                            ui.set_width(178.0);
                            ui.label(RichText::new(title).small().strong().color(ACCENT));
                            ui.add_space(8.0);
                            ui.label(RichText::new(detail).small().color(MUTED));
                        });
                }
            });
            ui.add_space(28.0);
            ui.label(
                RichText::new("Выберите кодировку файла. Разделитель и заголовок относятся к CSV.")
                    .small()
                    .color(MUTED),
            );
            if ui.button("Параметры открытия").clicked() {
                self.settings = true;
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if self.settings {
            let mut open = true;
            egui::Window::new("Открытие CSV и SQL").open(&mut open).resizable(false).collapsible(false).default_width(450.0).show(ctx, |ui| {
                ui.label("Для SQL выберите кодировку. Имена столбцов читаются из дампа.");
                ui.add_space(10.0);
                egui::Grid::new("csv_settings").num_columns(2).spacing([24.0, 12.0]).show(ui, |ui| {
                    ui.label("Разделитель CSV");
                    egui::ComboBox::from_id_salt("delimiter").selected_text(match self.delimiter { b';' => "Точка с запятой ;", b'\t' => "Табуляция", b'|' => "Вертикальная черта |", _ => "Запятая ," }).show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.delimiter, b',', "Запятая ,");
                        ui.selectable_value(&mut self.delimiter, b';', "Точка с запятой ;");
                        ui.selectable_value(&mut self.delimiter, b'\t', "Табуляция (TSV)");
                        ui.selectable_value(&mut self.delimiter, b'|', "Вертикальная черта |");
                    }); ui.end_row();
                    ui.label("Кодировка");
                    egui::ComboBox::from_id_salt("encoding").selected_text(match self.encoding { Encoding::Utf8 => "UTF-8", Encoding::Windows1251 => "Windows-1251" }).show_ui(ui, |ui| {
                        if ui.selectable_label(matches!(self.encoding, Encoding::Utf8), "UTF-8").clicked() { self.encoding = Encoding::Utf8; }
                        if ui.selectable_label(matches!(self.encoding, Encoding::Windows1251), "Windows-1251").clicked() { self.encoding = Encoding::Windows1251; }
                    }); ui.end_row();
                    ui.label("Заголовок CSV"); ui.checkbox(&mut self.header, "Первая строка — названия столбцов"); ui.end_row();
                });
                ui.add_space(12.0);
                ui.label(RichText::new("Кавычки, экранированные кавычки и переносы строк внутри ячеек поддерживаются. Лимит записи: 8 МиБ; столбцов: 4096.").color(MUTED));
                ui.add_space(10.0);
                ui.label(RichText::new("Не изменяйте и не обрезайте открытый файл другой программой. Редактор сохраняет изменения через экспорт в новый файл.").color(MUTED));
            });
            self.settings = open;
        }
        let mut validate = None;
        if let Some(edit) = &mut self.editor {
            let mut open = true;
            let mut save = false;
            let mut cancel = false;
            egui::Window::new(format!(
                "Строка {} · столбец {}",
                number(edit.row + 1),
                edit.column + 1
            ))
            .open(&mut open)
            .collapsible(false)
            .default_width(620.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Полное значение ячейки")
                        .strong()
                        .color(ACCENT),
                );
                ui.label(
                    RichText::new("Переносы строк допустимы. Ctrl/Cmd+Enter — применить.")
                        .small()
                        .color(MUTED),
                );
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        let response = ui.add_enabled(
                            self.foreground.is_none(),
                            egui::TextEdit::multiline(&mut edit.value)
                                .desired_width(f32::INFINITY)
                                .desired_rows(10)
                                .char_limit(MAX_EDIT_BYTES)
                                .font(egui::TextStyle::Monospace),
                        );
                        if self.focus_editor {
                            response.request_focus();
                            self.focus_editor = false;
                        }
                    });
                ui.label(
                    RichText::new(format!("{} / 1 МиБ", bytes(edit.value.len() as u64)))
                        .small()
                        .color(MUTED),
                );
                ui.horizontal(|ui| {
                    save = ui
                        .add_enabled(
                            self.foreground.is_none() && edit.value.len() <= MAX_EDIT_BYTES,
                            egui::Button::new(RichText::new("Применить").color(ACCENT)),
                        )
                        .clicked();
                    cancel = ui
                        .add_enabled(self.foreground.is_none(), egui::Button::new("Отмена"))
                        .clicked();
                });
                if self.foreground.is_some() {
                    ui.spinner();
                    ui.label("Проверяем размер и кодировку всей строки…");
                }
                if self.foreground.is_none()
                    && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter))
                {
                    save = true;
                }
                if self.foreground.is_none() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    cancel = true;
                }
            });
            if save {
                if edit.value.len() > MAX_EDIT_BYTES {
                    self.error = Some("Лимит значения ячейки — 1 МиБ".into());
                } else {
                    validate = Some(edit.clone());
                }
            } else if self.foreground.is_none() && (cancel || !open) {
                self.editor = None;
            }
        }
        if let Some((edit, source)) =
            validate.and_then(|edit| self.active_table().map(|source| (edit, source)))
        {
            let delta = self.delta.snapshot_row(edit.row);
            self.spawn_foreground(ctx, move |_| validate_edit(source, delta, edit));
        }
        if self.discard.is_some() {
            let mut discard = false;
            let mut cancel = false;
            egui::Window::new("Есть изменения в памяти")
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!(
                        "{} изменённых ячеек. Оригинальный файл не изменён.",
                        self.total_changes()
                    ));
                    ui.label(if self.sql.is_some() {
                        "Экспортируйте каждую изменённую таблицу в отдельный CSV."
                    } else {
                        "Экспортируйте файл, если хотите сохранить эти правки."
                    });
                    if self.editor.is_some() {
                        ui.label("Есть открытый редактор ячейки. Его текст ещё не применён.");
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        cancel = ui.button("Вернуться к таблице").clicked();
                        discard = ui.button("Продолжить без сохранения").clicked();
                    });
                });
            if cancel {
                self.discard = None;
            }
            if discard {
                match self.discard.take().unwrap() {
                    DiscardAction::Open => self.open_now(None, ctx),
                    DiscardAction::Path(path) => self.open_now(Some(path), ctx),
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

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.foreground.is_some()
            || self.editor.is_some()
            || self.discard.is_some()
            || self.closing
        {
            return;
        }
        let (open, search, save, undo, redo, previous, next) = ctx.input(|i| {
            let command = i.modifiers.command;
            (
                command && i.key_pressed(egui::Key::O),
                command && i.key_pressed(egui::Key::F),
                command && i.key_pressed(egui::Key::S),
                command && !i.modifiers.shift && i.key_pressed(egui::Key::Z),
                command
                    && (i.key_pressed(egui::Key::Y)
                        || (i.modifiers.shift && i.key_pressed(egui::Key::Z))),
                i.key_pressed(egui::Key::PageUp),
                i.key_pressed(egui::Key::PageDown),
            )
        });
        if open {
            self.request_open(None, ctx);
        }
        if search {
            ctx.memory_mut(|m| m.request_focus(egui::Id::new("search_field")));
        }
        if save && self.source.is_some() {
            self.begin_export(false, ctx);
        }
        if !ctx.wants_keyboard_input() {
            if undo {
                self.delta.undo();
            }
            if redo {
                self.delta.redo();
            }
            if previous && self.page_start > 0 {
                self.page_start = self.page_start.saturating_sub(PAGE_ROWS as u64);
                self.request_page(ctx);
            }
            if next && self.page_start + (PAGE_ROWS as u64) < self.available_rows() {
                self.page_start += PAGE_ROWS as u64;
                self.request_page(ctx);
            }
        }
    }
}

impl eframe::App for ExeditorApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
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
                if self.background.is_some() || self.foreground.is_some() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
            }
        }
        if self.closing {
            self.pending_job = None;
            self.pending_page = None;
            if let Some(job) = &self.background {
                job.control.cancel();
            }
            if let Some(job) = &self.foreground {
                job.cancel.store(true, Ordering::Relaxed);
            }
            if self.background.is_none() && self.foreground.is_none() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            self.notice = "Завершение фоновых операций…".into();
        }
        self.shortcuts(ctx);
        self.top_bar(ctx);
        self.status_bar(ctx);
        if self.source.is_some() {
            self.sidebar(ctx);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(19, 25, 34))
                    .inner_margin(18.0),
            )
            .show(ctx, |ui| {
                if self.source.is_some() {
                    self.table(ui, ctx);
                } else {
                    self.welcome(ui, ctx);
                }
            });
        self.dialogs(ctx);
        if self.background.is_some() || self.foreground.is_some() || self.closing {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl Drop for ExeditorApp {
    fn drop(&mut self) {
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
            assert!(Instant::now() < limit, "SQL document worker did not finish");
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
        app.request_open(Some(path.clone()), &ctx);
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
}
