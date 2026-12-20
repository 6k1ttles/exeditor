//! Screen 1: startup import configuration and live bounded preview.
//! Displays all controls expanded in 3 tabs on the left and a live Table/Raw
//! preview on the right without creating a `Source`, `rows.nav` or disk cache.

use super::preview::{
    self, DiagnosticKind, ParseRequest, PreviewData, SampleBuffer, MAX_DIAGNOSTICS,
};
use super::profile::{ColumnPrefs, RecentFile, UserProfile, MAX_PREVIEW_LIMIT};
use super::{bytes, number, theme, MUTED};
use anyhow::Result;
use eframe::egui::{self, Color32, CursorIcon, FontId, RichText};
use exeditor::storage::{CsvDialect, Encoding};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(120);
const PANEL_WIDTH: f32 = 312.0;
const PREVIEW_ROW_HEIGHT: f32 = 21.0;
const PREVIEW_COL_WIDTH: f32 = 148.0;
const PREVIEW_GUTTER: f32 = 58.0;
const RAW_ROW_HEIGHT: f32 = 18.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportTab {
    Params,
    Columns,
    Advanced,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Table,
    Raw,
}

/// Configuration committed when the user clicks «Открыть».
pub(super) struct ImportConfig {
    pub path: PathBuf,
    pub delimiter: u8,
    pub encoding: Encoding,
    pub dialect: CsvDialect,
    pub header: bool,
    pub extra_columns: bool,
    pub preview_limit: usize,
    pub hidden_cols: HashSet<usize>,
    pub saved_cols: HashMap<usize, ColumnPrefs>,
    pub saved_sql_table: Option<String>,
}

pub(super) enum ImportAction {
    None,
    Cancel,
    Open(ImportConfig),
}

pub(super) struct ImportSession {
    pub path: PathBuf,
    is_sql: bool,
    known_from_profile: bool,
    sample: Option<SampleBuffer>,
    load_rx: Option<mpsc::Receiver<Result<SampleBuffer>>>,
    load_cancel: Option<Arc<AtomicBool>>,
    load_error: Option<String>,
    parse_rx: Option<mpsc::Receiver<Result<PreviewData>>>,
    parse_cancel: Option<Arc<AtomicBool>>,
    parse_error: Option<String>,
    pending_reparse_at: Option<Instant>,
    generation: u64,
    data: Option<PreviewData>,
    tab: ImportTab,
    preview_mode: PreviewMode,
    delimiter: u8,
    custom_delim: String,
    custom_delim_error: Option<String>,
    encoding: Encoding,
    dialect: CsvDialect,
    no_headers: bool,
    extra_columns: bool,
    show_errors: bool,
    row_limit: usize,
    hidden_cols: HashSet<usize>,
    saved_cols: HashMap<usize, ColumnPrefs>,
    col_widths: HashMap<usize, f32>,
    preview_resize: Option<(usize, f32)>,
    saved_sql_table: Option<String>,
}

impl Drop for ImportSession {
    fn drop(&mut self) {
        self.cancel_workers();
    }
}

fn is_valid_delimiter(byte: u8) -> bool {
    byte != 0 && byte < 128 && !matches!(byte, b'"' | b'\r' | b'\n')
}

fn is_preset_delimiter(byte: u8) -> bool {
    matches!(byte, b',' | b'\t' | b';' | b'|')
}

impl ImportSession {
    /// Create a new Screen 1 session, pre-filled from the saved file entry or global defaults.
    pub fn start(
        path: PathBuf,
        saved: Option<&RecentFile>,
        defaults: &UserProfile,
        ctx: &egui::Context,
    ) -> Self {
        let is_sql = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sql"));
        let default_delim = if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
            && defaults.default_delimiter == b','
        {
            b'\t'
        } else {
            defaults.default_delimiter
        };
        let (
            delimiter,
            encoding,
            dialect,
            no_headers,
            extra_columns,
            row_limit,
            saved_cols,
            saved_sql_table,
            known_from_profile,
        ) = match saved {
            Some(entry) => (
                entry.delimiter,
                entry.encoding,
                entry.dialect,
                !entry.header,
                entry.extra_columns,
                entry.preview_limit.clamp(1, MAX_PREVIEW_LIMIT),
                entry.columns.clone(),
                entry.sql_table.clone(),
                true,
            ),
            None => (
                default_delim,
                defaults.default_encoding,
                defaults.default_dialect,
                !defaults.default_header,
                true,
                defaults.default_preview_limit.clamp(1, MAX_PREVIEW_LIMIT),
                HashMap::new(),
                None,
                false,
            ),
        };
        let hidden_cols = saved_cols
            .iter()
            .filter_map(|(&idx, prefs)| prefs.hidden.then_some(idx))
            .collect();
        let col_widths = saved_cols
            .iter()
            .map(|(&idx, prefs)| (idx, prefs.width.clamp(58.0, 2400.0)))
            .collect();
        let custom_delim = if is_preset_delimiter(delimiter) {
            String::new()
        } else {
            char::from(delimiter).to_string()
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let worker_path = path.clone();
        let worker_ctx = ctx.clone();
        thread::spawn(move || {
            let result = SampleBuffer::load(worker_path, &worker_cancel);
            let _ = tx.send(result);
            worker_ctx.request_repaint();
        });

        Self {
            path,
            is_sql,
            known_from_profile,
            sample: None,
            load_rx: Some(rx),
            load_cancel: Some(cancel),
            load_error: None,
            parse_rx: None,
            parse_cancel: None,
            parse_error: None,
            pending_reparse_at: None,
            generation: 0,
            data: None,
            tab: ImportTab::Params,
            preview_mode: if is_sql {
                PreviewMode::Raw
            } else {
                PreviewMode::Table
            },
            delimiter,
            custom_delim,
            custom_delim_error: None,
            encoding,
            dialect,
            no_headers,
            extra_columns,
            show_errors: true,
            row_limit,
            hidden_cols,
            saved_cols,
            col_widths,
            preview_resize: None,
            saved_sql_table,
        }
    }

    pub fn cancel_workers(&mut self) {
        if let Some(flag) = self.load_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(flag) = self.parse_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.load_rx = None;
        self.parse_rx = None;
        self.pending_reparse_at = None;
    }

    fn schedule_reparse(&mut self, ctx: &egui::Context) {
        if let Some(flag) = self.parse_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.parse_rx = None;
        if self.sample.is_some() && self.custom_delim_error.is_none() {
            self.pending_reparse_at = Some(Instant::now() + DEBOUNCE);
            ctx.request_repaint_after(DEBOUNCE);
        }
    }

    fn spawn_parse(&mut self, ctx: &egui::Context) {
        let Some(sample) = self.sample.clone() else {
            return;
        };
        if self.custom_delim_error.is_some() {
            return;
        }
        if let Some(flag) = self.parse_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.generation = self.generation.wrapping_add(1);
        let req = ParseRequest {
            generation: self.generation,
            delimiter: self.delimiter,
            encoding: self.encoding,
            dialect: self.dialect,
            no_headers: self.no_headers,
            row_limit: self.row_limit,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let worker_ctx = ctx.clone();
        thread::spawn(move || {
            let result = preview::parse_sample(&sample, req, &worker_cancel);
            let _ = tx.send(result);
            worker_ctx.request_repaint();
        });
        self.parse_cancel = Some(cancel);
        self.parse_rx = Some(rx);
        self.parse_error = None;
    }

    /// Poll background sample loader, debounce timer and preview parser.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.load_rx {
            match rx.try_recv() {
                Ok(Ok(sample)) => {
                    self.load_rx = None;
                    self.load_cancel = None;
                    self.is_sql = sample.is_sql;
                    self.sample = Some(sample);
                    self.spawn_parse(ctx);
                }
                Ok(Err(err)) => {
                    self.load_rx = None;
                    self.load_cancel = None;
                    self.load_error = Some(format!("{err:#}"));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.load_rx = None;
                    self.load_cancel = None;
                    self.load_error =
                        Some("Поток чтения предпросмотра завершился неожиданно".into());
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
        }
        if let Some(when) = self.pending_reparse_at {
            let now = Instant::now();
            if now >= when {
                self.pending_reparse_at = None;
                self.spawn_parse(ctx);
            } else {
                ctx.request_repaint_after(when - now);
            }
        }
        if let Some(rx) = &self.parse_rx {
            match rx.try_recv() {
                Ok(Ok(parsed)) => {
                    self.parse_rx = None;
                    self.parse_cancel = None;
                    if parsed.generation == self.generation {
                        self.data = Some(parsed);
                    }
                }
                Ok(Err(err)) => {
                    self.parse_rx = None;
                    self.parse_cancel = None;
                    let msg = format!("{err:#}");
                    if msg != "Отменено" {
                        self.parse_error = Some(msg);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.parse_rx = None;
                    self.parse_cancel = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.load_rx.is_some() || self.parse_rx.is_some() || self.pending_reparse_at.is_some()
    }

    fn visible_column_indices(&self, data: &PreviewData) -> Vec<usize> {
        let cap = if !self.no_headers && !self.extra_columns && data.header_cols > 0 {
            data.header_cols
        } else {
            data.max_cols
        };
        (0..cap)
            .filter(|col| !self.hidden_cols.contains(col))
            .collect()
    }

    fn col_title(&self, data: &PreviewData, col: usize) -> String {
        if !self.no_headers {
            if let Some(name) = data.headings.get(col).filter(|s| !s.is_empty()) {
                return name.clone();
            }
        }
        format!("Столбец {}", col + 1)
    }

    fn col_width(&self, col: usize) -> f32 {
        self.col_widths
            .get(&col)
            .copied()
            .unwrap_or(PREVIEW_COL_WIDTH)
            .clamp(58.0, 2400.0)
    }

    fn commit_config(&self) -> ImportConfig {
        let mut saved_cols = self.saved_cols.clone();
        for (&col, &width) in &self.col_widths {
            saved_cols
                .entry(col)
                .and_modify(|p| p.width = width.clamp(58.0, 2400.0))
                .or_insert(ColumnPrefs {
                    width: width.clamp(58.0, 2400.0),
                    align: egui::Align::Min,
                    hidden: self.hidden_cols.contains(&col),
                });
        }
        ImportConfig {
            path: self.path.clone(),
            delimiter: self.delimiter,
            encoding: self.encoding,
            dialect: if self.is_sql {
                CsvDialect::Standard
            } else {
                self.dialect
            },
            header: !self.no_headers,
            extra_columns: self.extra_columns,
            preview_limit: self.row_limit,
            hidden_cols: self.hidden_cols.clone(),
            saved_cols,
            saved_sql_table: self.saved_sql_table.clone(),
        }
    }

    /// Render Screen 1 inside the main central panel. Returns `Open` or `Cancel`.
    pub fn show(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> ImportAction {
        let mut action = ImportAction::None;
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !ctx.wants_keyboard_input() {
            return ImportAction::Cancel;
        }

        // Fixed left settings pane; SidePanel::show_inside guarantees a top-down vertical
        // layout and keeps Cancel / Open pinned cleanly at the bottom.
        egui::SidePanel::left("import_left_panel")
            .resizable(false)
            .exact_width(PANEL_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(theme::PAPER)
                    .stroke((1.0, theme::RULE))
                    .inner_margin(egui::Margin::symmetric(14, 12)),
            )
            .show_inside(ui, |ui| {
                action = self.show_left_panel(ui, ctx);
            });

        // Right live preview fills all remaining width and height cleanly.
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::INPUT_BG))
            .show_inside(ui, |ui| {
                let body_h = ui.available_height().max(180.0);
                ui.vertical(|ui| {
                    self.show_right_preview(ui, ctx, body_h);
                });
            });

        action
    }

    fn show_left_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> ImportAction {
        let mut action = ImportAction::None;
        let can_open = self.load_error.is_none() && self.custom_delim_error.is_none();

        // Pin Cancel / Open and status note to the bottom so they never clip at small heights.
        egui::TopBottomPanel::bottom("import_left_footer")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::PAPER)
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 0,
                        top: 10,
                        bottom: 2,
                    }),
            )
            .show_inside(ui, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let group_w = 194.0;
                        ui.add_space(((ui.available_width() - group_w) * 0.5).max(0.0));
                        if ui
                            .add_sized(
                                [86.0, 28.0],
                                egui::Button::new(RichText::new("Отмена").color(theme::TEXT))
                                    .fill(theme::SURFACE)
                                    .stroke((1.0, theme::BORDER)),
                            )
                            .clicked()
                        {
                            action = ImportAction::Cancel;
                        }
                        ui.add_space(6.0);
                        let (open_resp, open_rect, _) = theme::icon_button_rect(
                            ui,
                            egui::vec2(102.0, 28.0),
                            can_open,
                            can_open,
                        );
                        let check_color = if can_open {
                            theme::CHECK_GREEN
                        } else {
                            theme::MUTED
                        };
                        let text_color = if can_open {
                            Color32::WHITE
                        } else {
                            theme::MUTED
                        };
                        theme::draw_check(
                            ui.painter(),
                            egui::pos2(open_rect.left() + 18.0, open_rect.center().y),
                            8.0,
                            check_color,
                        );
                        ui.painter().text(
                            egui::pos2(open_rect.center().x + 8.0, open_rect.center().y),
                            egui::Align2::CENTER_CENTER,
                            "Открыть",
                            FontId::proportional(13.0),
                            text_color,
                        );
                        if open_resp
                            .on_hover_text(
                                "Открыть файл с выбранными параметрами (освобождает буфер превью)",
                            )
                            .clicked()
                        {
                            action = ImportAction::Open(self.commit_config());
                        }
                    });
                    ui.add_space(5.0);
                    let note = if self.load_rx.is_some() {
                        "Чтение фрагмента (до 4 МиБ)…"
                    } else if self.parse_rx.is_some() || self.pending_reparse_at.is_some() {
                        "Обновление предпросмотра…"
                    } else {
                        "Превью не создаёт индекс и кеш"
                    };
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Label::new(RichText::new(note).small().color(MUTED)).wrap());
                    });
                });
            });

        // Upper region: title + tabs + scrollable tab body occupying exact remaining height.
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::PAPER))
            .show_inside(ui, |ui| {
                ui.vertical(|ui| {
                    let filename = self.path.file_name().unwrap_or_default().to_string_lossy();
                    let inner_w = ui.available_width();

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(if self.is_sql {
                                "SQL-дамп"
                            } else {
                                "Разделённый текстовый файл"
                            })
                            .strong()
                            .size(13.5)
                            .color(theme::TEXT),
                        );
                        if self.known_from_profile {
                            egui::Frame::new()
                                .fill(theme::ACTIVE_BG)
                                .stroke((1.0, theme::ACTIVE_BORDER))
                                .corner_radius(egui::CornerRadius::same(2))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("Профиль").small().color(theme::LINK_TEXT),
                                    )
                                    .on_hover_text("Подставлены сохранённые настройки этого файла");
                                });
                        }
                    });
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(if self.is_sql {
                                "Выберите кодировку и проверьте найденные таблицы перед открытием."
                            } else {
                                "Импорт табличных данных из текстового файла (например, CSV или TSV)."
                            })
                            .small()
                            .color(MUTED),
                        )
                        .wrap(),
                    );
                    let size_str = self
                        .sample
                        .as_ref()
                        .map(|s| format!(" · {}", bytes(s.file_len)))
                        .unwrap_or_default();
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{}{size_str}", theme::short(&filename, 34)))
                                .small()
                                .color(theme::LINK_TEXT),
                        )
                        .truncate(),
                    )
                    .on_hover_text(self.path.display().to_string());
                    ui.add_space(10.0);

                    // Connected dark 3-tab strip merging into the bordered panel below.
                    let mut active_tab_rect = egui::Rect::NOTHING;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        for (tab, title) in [
                            (ImportTab::Params, "Параметры"),
                            (ImportTab::Columns, "Столбцы"),
                            (ImportTab::Advanced, "Дополнительно"),
                        ] {
                            let selected = self.tab == tab;
                            let fill = if selected {
                                theme::SURFACE
                            } else {
                                theme::BAR
                            };
                            let frame = egui::Frame::new()
                                .fill(fill)
                                .stroke((1.0, if selected { theme::BORDER } else { theme::RULE }))
                                .corner_radius(egui::CornerRadius::ZERO)
                                .inner_margin(egui::Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    let resp = ui.add(
                                        egui::Label::new(
                                            RichText::new(title).small().strong().color(
                                                if selected {
                                                    theme::TEXT
                                                } else {
                                                    MUTED
                                                },
                                            ),
                                        )
                                        .sense(egui::Sense::click()),
                                    );
                                    if resp.clicked() {
                                        self.tab = tab;
                                    }
                                });
                            if selected {
                                active_tab_rect = frame.response.rect;
                            }
                        }
                    });

                    let avail_h = ui.available_height().max(80.0);
                    let box_resp = egui::Frame::new()
                        .fill(theme::SURFACE)
                        .stroke((1.0, theme::BORDER))
                        .corner_radius(egui::CornerRadius::ZERO)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                let body_w = (inner_w - 20.0).max(120.0);
                                let body_h = (avail_h - 20.0).max(60.0);
                                ui.set_width(body_w);
                                ui.set_min_height(body_h);
                                ui.set_max_height(body_h);
                                ui.spacing_mut().item_spacing.y = 6.0;
                                egui::ScrollArea::vertical()
                                    .id_salt("import_left_scroll")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            ui.set_max_width((body_w - 10.0).max(100.0));
                                            match self.tab {
                                                ImportTab::Params => self.tab_params(ui, ctx),
                                                ImportTab::Columns => self.tab_columns(ui),
                                                ImportTab::Advanced => self.tab_advanced(ui, ctx),
                                            }
                                        });
                                    });
                            });
                        });
                    // Erase seam under the active tab so it merges cleanly into the card.
                    if active_tab_rect.is_positive() {
                        let y = box_resp.response.rect.top();
                        ui.painter().hline(
                            (active_tab_rect.left() + 1.0)..=(active_tab_rect.right() - 1.0),
                            y,
                            (2.0, theme::SURFACE),
                        );
                    }
                });
            });

        action
    }

    fn tab_params(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut changed = false;

        ui.label(RichText::new("Кодировка").strong());
        ui.horizontal_wrapped(|ui| {
            changed |= ui
                .radio_value(&mut self.encoding, Encoding::Utf8, "UTF-8")
                .changed();
            changed |= ui
                .radio_value(&mut self.encoding, Encoding::Windows1251, "Windows-1251")
                .changed();
        });
        ui.add_space(6.0);

        if self.is_sql {
            ui.label(RichText::new("Режим предпросмотра").strong());
            ui.add(
                egui::Label::new(
                    RichText::new("Исходный текст (SQL-дамп)")
                        .small()
                        .color(MUTED),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            theme::divider(ui);
            ui.add_space(4.0);
            ui.label(RichText::new("Найденные таблицы (предварительно)").strong());
            let read_size = self.sample.as_ref().map_or(0, |s| s.bytes.len() as u64);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Предварительный список из первых {} файла. Полный каталог строится после нажатия «Открыть».",
                        bytes(read_size)
                    ))
                    .small()
                    .color(MUTED),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            if let Some(data) = &self.data {
                if data.sql_tables.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new("В прочитанном фрагменте таблицы пока не найдены.")
                                .small()
                                .color(MUTED),
                        )
                        .wrap(),
                    );
                } else {
                    egui::Frame::new()
                        .fill(theme::INPUT_BG)
                        .stroke((1.0, theme::BORDER))
                        .corner_radius(egui::CornerRadius::ZERO)
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                for name in &data.sql_tables {
                                    ui.add(egui::Label::new(format!("- {name}")).wrap());
                                }
                            });
                        });
                }
            } else {
                ui.weak("Ожидание анализа…");
            }
            if changed {
                self.schedule_reparse(ctx);
            }
            return;
        }

        // CSV delimiter selector
        ui.label(RichText::new("Разделитель столбцов").strong());
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            for (byte, title) in [
                (b',', "Запятая  ,"),
                (b'\t', "Табуляция  \\t"),
                (b';', "Точка с запятой  ;"),
                (b'|', "Вертикальная черта  |"),
            ] {
                if ui
                    .radio(
                        self.delimiter == byte && self.custom_delim.is_empty(),
                        title,
                    )
                    .clicked()
                {
                    self.delimiter = byte;
                    self.custom_delim.clear();
                    self.custom_delim_error = None;
                    changed = true;
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Свой символ (ASCII):");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.custom_delim)
                    .desired_width(40.0)
                    .char_limit(1)
                    .hint_text(":"),
            );
            if resp.changed() {
                let raw = self.custom_delim.trim_end_matches(['\r', '\n']);
                if raw.is_empty() {
                    self.custom_delim_error = None;
                    if !is_preset_delimiter(self.delimiter) {
                        self.delimiter = b',';
                    }
                    changed = true;
                } else {
                    let bytes = raw.as_bytes();
                    if bytes.len() == 1 && is_valid_delimiter(bytes[0]) {
                        self.delimiter = bytes[0];
                        self.custom_delim_error = None;
                        changed = true;
                    } else {
                        self.custom_delim_error =
                            Some("Нужен 1 ASCII-символ (кроме \", NUL и перевода строки)".into());
                    }
                }
            }
        });
        if let Some(err) = &self.custom_delim_error {
            ui.add(egui::Label::new(RichText::new(err).small().color(theme::ERROR_TEXT)).wrap());
        }

        ui.add_space(6.0);
        let mut ignore_quotes = self.dialect == CsvDialect::Literal;
        if ui
            .checkbox(&mut ignore_quotes, "Игнорировать кавычки")
            .on_hover_text(
                "Для файлов с непарными кавычками \" (например, 24\" или \"ООО\").\nКавычки трактуются как обычные символы; многострочные поля не открываются.",
            )
            .changed()
        {
            self.dialect = if ignore_quotes {
                CsvDialect::Literal
            } else {
                CsvDialect::Standard
            };
            changed = true;
        }
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Включите для CSV с одиночными кавычками внутри полей (24\", \"ООО).",
                )
                .small()
                .color(MUTED),
            )
            .wrap(),
        );

        ui.add_space(6.0);
        ui.label(RichText::new("Режим предпросмотра").strong());
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.preview_mode, PreviewMode::Table, "Таблица");
            ui.selectable_value(&mut self.preview_mode, PreviewMode::Raw, "Исходный текст");
        });

        if changed {
            self.schedule_reparse(ctx);
        }
    }

    fn tab_columns(&mut self, ui: &mut egui::Ui) {
        if self.is_sql {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Для SQL-дампа список столбцов определяется объявлениями таблиц после нажатия «Открыть».",
                    )
                    .small()
                    .color(MUTED),
                )
                .wrap(),
            );
            return;
        }
        let Some(data) = &self.data else {
            ui.weak("Ожидание предпросмотра…");
            return;
        };
        let total = if !self.no_headers && !self.extra_columns && data.header_cols > 0 {
            data.header_cols
        } else {
            data.max_cols
        };
        if total == 0 {
            ui.weak("Столбцы не обнаружены.");
            return;
        }
        let visible_count = (0..total)
            .filter(|col| !self.hidden_cols.contains(col))
            .count();
        let titles: Vec<String> = (0..total).map(|c| self.col_title(data, c)).collect();

        // Compact Select All / None link bar directly above bordered list box.
        egui::Frame::new()
            .fill(theme::BAR)
            .stroke((1.0, theme::RULE))
            .corner_radius(egui::CornerRadius::ZERO)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Выбрать:").small());
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("Все").small().color(theme::LINK_TEXT),
                                )
                                .sense(egui::Sense::click()),
                            )
                            .clicked()
                        {
                            self.hidden_cols.clear();
                        }
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("Снять").small().color(theme::LINK_TEXT),
                                )
                                .sense(egui::Sense::click()),
                            )
                            .clicked()
                        {
                            self.hidden_cols = (0..total).collect();
                        }
                    });
                    let list_h = (ui.available_height() - 46.0).clamp(110.0, 380.0);
                    egui::Frame::new()
                        .fill(theme::INPUT_BG)
                        .stroke((1.0, theme::BORDER))
                        .corner_radius(egui::CornerRadius::ZERO)
                        .inner_margin(egui::Margin::same(4))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("import_cols_list")
                                    .max_height(list_h)
                                    .auto_shrink([false, false])
                                    .show_rows(ui, 19.0, total, |ui, range| {
                                        for col in range {
                                            let mut visible = !self.hidden_cols.contains(&col);
                                            let label = theme::short(&titles[col], 26);
                                            if ui
                                                .checkbox(&mut visible, label)
                                                .on_hover_text(format!(
                                                    "{} · {}",
                                                    col + 1,
                                                    titles[col]
                                                ))
                                                .changed()
                                            {
                                                if visible {
                                                    self.hidden_cols.remove(&col);
                                                } else {
                                                    self.hidden_cols.insert(col);
                                                }
                                            }
                                        }
                                    });
                            });
                        });
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(if visible_count == 0 {
                            "Столбцы не выбраны".to_owned()
                        } else {
                            format!("Показано {visible_count} из {total} столбцов")
                        })
                        .small()
                        .color(MUTED),
                    );
                });
            });
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new("Скрытые столбцы участвуют в поиске, сортировке и экспорте.")
                    .small()
                    .color(MUTED),
            )
            .wrap(),
        );
    }

    fn tab_advanced(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut changed = false;
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.horizontal_wrapped(|ui| {
            ui.label("Строк в предпросмотре:");
            changed |= ui
                .add(
                    egui::DragValue::new(&mut self.row_limit)
                        .range(1..=MAX_PREVIEW_LIMIT)
                        .speed(5),
                )
                .changed();
        });
        ui.add(
            egui::Label::new(
                RichText::new("До 1000 строк и не более 4 МиБ исходных байт.")
                    .small()
                    .color(MUTED),
            )
            .wrap(),
        );

        if !self.is_sql {
            changed |= ui
                .checkbox(&mut self.no_headers, "Без заголовков")
                .on_hover_text(
                    "Первая строка считается обычными данными. Физический индекс смещений переиспользуется.",
                )
                .changed();
            ui.checkbox(&mut self.extra_columns, "Показывать дополнительные столбцы")
                .on_hover_text(
                    "Правило отображения: показывать столбцы сверх заголовка, если в строках больше полей. Без полного скана файла.",
                );
        }

        ui.checkbox(&mut self.show_errors, "Показывать ошибки разбора")
            .on_hover_text(
                "До 100 сообщений только по прочитанному фрагменту (с номером строки и смещением).",
            );
        if changed {
            self.schedule_reparse(ctx);
        }
    }

    fn show_right_preview(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, body_h: f32) {
        if let Some(err) = &self.load_error {
            ui.colored_label(theme::ERROR_TEXT, format!("Ошибка чтения файла: {err}"));
            return;
        }
        let Some(sample) = self.sample.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Чтение первых байт файла…");
            });
            return;
        };

        // Preview summary & quick fix bar
        let mut quick_literal = false;
        let mut quick_cp1251 = false;
        egui::Frame::new()
            .fill(theme::BAR)
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if self.is_busy() {
                        ui.spinner();
                    }
                    if let Some(data) = &self.data {
                        if self.is_sql {
                            ui.label(
                                RichText::new(format!(
                                    "Фрагмент: {} · строк: {}{}",
                                    bytes(sample.bytes.len() as u64),
                                    number(data.raw_lines.len() as u64),
                                    if data.truncated_by_bytes {
                                        " (начало файла)"
                                    } else {
                                        ""
                                    }
                                ))
                                .small(),
                            );
                        } else {
                            let trunc = if data.truncated_by_bytes {
                                " · лимит 4 МиБ"
                            } else if data.truncated_by_rows {
                                " · лимит строк"
                            } else {
                                ""
                            };
                            ui.label(
                                RichText::new(format!(
                                    "Строк: {} · столбцов: {} · прочитано: {}{trunc}",
                                    number(data.rows.len() as u64),
                                    data.max_cols,
                                    bytes(sample.bytes.len() as u64),
                                ))
                                .small(),
                            );
                        }
                        if data.quote_errors > 0 {
                            theme::vsep(ui, 16.0);
                            ui.colored_label(
                                theme::ERROR_TEXT,
                                RichText::new(format!("Ошибок кавычек: {}", data.quote_errors))
                                    .small(),
                            );
                            if !self.is_sql && self.dialect == CsvDialect::Standard {
                                quick_literal = ui
                                    .button(
                                        RichText::new("Игнорировать кавычки")
                                            .small()
                                            .color(theme::LINK_TEXT),
                                    )
                                    .clicked();
                            }
                        }
                        if data.encoding_errors > 0 {
                            theme::vsep(ui, 16.0);
                            ui.colored_label(
                                theme::WARN_TEXT,
                                RichText::new(format!(
                                    "Ошибок кодировки: {}",
                                    data.encoding_errors
                                ))
                                .small(),
                            );
                            if self.encoding == Encoding::Utf8 {
                                quick_cp1251 = ui
                                    .button(
                                        RichText::new("Windows-1251")
                                            .small()
                                            .color(theme::LINK_TEXT),
                                    )
                                    .clicked();
                            }
                        }
                    } else if let Some(err) = &self.parse_error {
                        ui.colored_label(theme::ERROR_TEXT, err);
                    } else {
                        ui.weak("Разбор фрагмента…");
                    }
                });
            });
        theme::divider(ui);
        if quick_literal {
            self.dialect = CsvDialect::Literal;
            self.schedule_reparse(ctx);
        }
        if quick_cp1251 {
            self.encoding = Encoding::Windows1251;
            self.schedule_reparse(ctx);
        }

        let show_diag = self.show_errors
            && self
                .data
                .as_ref()
                .is_some_and(|d| !d.diagnostics.is_empty());
        let diag_h = if show_diag { 116.0 } else { 0.0 };
        let view_h = (body_h - 34.0 - diag_h).max(110.0);

        if let Some(data) = self.data.take() {
            if self.is_sql || self.preview_mode == PreviewMode::Raw {
                self.show_raw_preview(ui, &sample, &data, view_h);
            } else {
                self.show_table_preview(ui, &data, view_h, ctx);
            }
            if show_diag {
                theme::divider(ui);
                self.show_diagnostics(ui, &data, diag_h - 4.0);
            }
            self.data = Some(data);
        }
    }

    fn show_table_preview(
        &mut self,
        ui: &mut egui::Ui,
        data: &PreviewData,
        height: f32,
        ctx: &egui::Context,
    ) {
        let cols = self.visible_column_indices(data);
        // Active column resize drag handling matching Screen 2.
        if let Some((col, base)) = self.preview_resize {
            let pointer = ui.input(|i| {
                (
                    i.pointer.primary_down(),
                    i.pointer.press_origin(),
                    i.pointer.interact_pos(),
                )
            });
            if let (true, Some(origin), Some(now)) = pointer {
                let next = (base + now.x - origin.x).clamp(58.0, 2400.0);
                self.col_widths.insert(col, next);
                ctx.set_cursor_icon(CursorIcon::ResizeHorizontal);
            } else {
                self.preview_resize = None;
            }
        }
        let widths: Vec<f32> = cols.iter().map(|&c| self.col_width(c)).collect();
        let mut edges = Vec::with_capacity(widths.len() + 1);
        edges.push(0.0_f32);
        let mut sum = 0.0_f32;
        for &w in &widths {
            sum += w;
            edges.push(sum);
        }
        let row_w = PREVIEW_GUTTER + sum;

        egui::Frame::new().fill(theme::GRID).show(ui, |ui| {
            ui.set_min_height(height);
            ui.set_max_height(height);
            if cols.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Нет видимых столбцов (отметьте их на вкладке «Столбцы»)")
                            .color(MUTED),
                    );
                });
                return;
            }
            egui::ScrollArea::horizontal()
                .id_salt("import_table_hscroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Header row stays pinned vertically while scrolling horizontally in sync.
                    let (head_rect, _) = ui.allocate_exact_size(
                        egui::vec2(row_w, PREVIEW_ROW_HEIGHT + 3.0),
                        egui::Sense::hover(),
                    );
                    let painter = ui.painter().with_clip_rect(head_rect);
                    painter.rect_filled(head_rect, 0.0, theme::HEAD);
                    painter.text(
                        egui::pos2(
                            head_rect.left() + PREVIEW_GUTTER * 0.5,
                            head_rect.center().y,
                        ),
                        egui::Align2::CENTER_CENTER,
                        "Строка",
                        FontId::proportional(12.0),
                        MUTED,
                    );
                    painter.vline(
                        head_rect.left() + PREVIEW_GUTTER - 0.5,
                        head_rect.y_range(),
                        (1.0, theme::LINE),
                    );
                    for (pos, &col) in cols.iter().enumerate() {
                        let x = head_rect.left() + PREVIEW_GUTTER + edges[pos];
                        let w = widths[pos];
                        let cell = egui::Rect::from_min_size(
                            egui::pos2(x, head_rect.top()),
                            egui::vec2(w, head_rect.height()),
                        );
                        let title = self.col_title(data, col);
                        let limit = ((w - 20.0).max(16.0) / 7.2) as usize;
                        painter
                            .with_clip_rect(cell.shrink2(egui::vec2(5.0, 0.0)))
                            .text(
                                cell.center(),
                                egui::Align2::CENTER_CENTER,
                                format!("{} · {}", col + 1, theme::short(&title, limit)),
                                FontId::proportional(12.5),
                                theme::TEXT,
                            );
                        painter.vline(cell.right() - 0.5, cell.y_range(), (1.0, theme::LINE));
                        let handle = egui::Rect::from_center_size(
                            cell.right_center(),
                            egui::vec2(8.0, head_rect.height()),
                        );
                        let grip = ui
                            .interact(
                                handle,
                                ui.id().with(("import_col_resize", col)),
                                egui::Sense::drag(),
                            )
                            .on_hover_cursor(CursorIcon::ResizeHorizontal);
                        if grip.drag_started() {
                            self.preview_resize = Some((col, w));
                        }
                    }
                    painter.hline(
                        head_rect.x_range(),
                        head_rect.bottom(),
                        (1.0, theme::BORDER),
                    );

                    // Virtualized data rows
                    let font = FontId::monospace(13.0);
                    let num_font = FontId::monospace(11.5);
                    let rows_h = (height - PREVIEW_ROW_HEIGHT - 19.0).max(60.0);
                    egui::ScrollArea::vertical()
                        .id_salt("import_table_rows")
                        .auto_shrink([false, false])
                        .max_height(rows_h)
                        .show_rows(ui, PREVIEW_ROW_HEIGHT, data.rows.len(), |ui, range| {
                            for idx in range {
                                let row = &data.rows[idx];
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(row_w, PREVIEW_ROW_HEIGHT),
                                    egui::Sense::hover(),
                                );
                                let p = ui.painter().with_clip_rect(rect);
                                if idx % 2 == 1 {
                                    p.rect_filled(rect, 0.0, Color32::from_rgb(44, 43, 37));
                                }
                                p.hline(rect.x_range(), rect.bottom(), (0.5, theme::GRID_ROW_LINE));
                                p.text(
                                    egui::pos2(rect.left() + PREVIEW_GUTTER - 6.0, rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    row.number.to_string(),
                                    num_font.clone(),
                                    MUTED,
                                );
                                p.vline(
                                    rect.left() + PREVIEW_GUTTER - 0.5,
                                    rect.y_range(),
                                    (1.0, theme::LINE),
                                );
                                for (pos, &col) in cols.iter().enumerate() {
                                    let x = rect.left() + PREVIEW_GUTTER + edges[pos];
                                    let cell = egui::Rect::from_min_size(
                                        egui::pos2(x, rect.top()),
                                        egui::vec2(widths[pos], PREVIEW_ROW_HEIGHT),
                                    );
                                    if col < row.col_count {
                                        if let Some(text) = row.cells.get(col) {
                                            let inner = cell.shrink2(egui::vec2(5.0, 0.0));
                                            let cp = p.with_clip_rect(inner);
                                            cp.text(
                                                egui::pos2(inner.left(), inner.center().y),
                                                egui::Align2::LEFT_CENTER,
                                                text,
                                                font.clone(),
                                                theme::TEXT,
                                            );
                                            if row.truncated.get(col).copied().unwrap_or(false) {
                                                cp.text(
                                                    inner.right_center(),
                                                    egui::Align2::RIGHT_CENTER,
                                                    "…",
                                                    font.clone(),
                                                    MUTED,
                                                );
                                            }
                                        }
                                    }
                                    p.vline(cell.right() - 0.5, cell.y_range(), (1.0, theme::LINE));
                                }
                            }
                        });
                });
        });
    }

    fn show_raw_preview(
        &self,
        ui: &mut egui::Ui,
        sample: &SampleBuffer,
        data: &PreviewData,
        height: f32,
    ) {
        egui::Frame::new().fill(theme::INPUT_BG).show(ui, |ui| {
            ui.set_min_height(height);
            ui.set_max_height(height);
            let bytes = sample.bytes.as_ref();
            let font = FontId::monospace(12.5);
            let num_font = FontId::monospace(11.0);
            egui::Frame::new()
                .fill(theme::BAR)
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new("Отрисовка: 0x00=NUL  TAB=»  CR=CR  LF=LF  битый байт=?  (исходный файл и \\u0000 не изменяются)")
                                .small()
                                .color(MUTED),
                        )
                        .truncate(),
                    )
                    .on_hover_text("Управляющие символы подменяются только при отрисовке; файл и буквальный \\u0000 не изменяются.");
                });
            theme::divider(ui);
            let inner_h = (height - 24.0).max(60.0);
            egui::ScrollArea::both()
                .id_salt("import_raw_scroll")
                .auto_shrink([false, false])
                .max_height(inner_h)
                .show_rows(ui, RAW_ROW_HEIGHT, data.raw_lines.len(), |ui, range| {
                    for idx in range {
                        let (start, end) = data.raw_lines[idx];
                        let slice = &bytes[start as usize..end as usize];
                        let (text, bad) = preview::format_raw_line(slice, self.encoding);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.add_sized(
                                [48.0, RAW_ROW_HEIGHT],
                                egui::Label::new(
                                    RichText::new((idx + 1).to_string())
                                        .font(num_font.clone())
                                        .color(MUTED),
                                ),
                            );
                            let color = if bad {
                                theme::WARN_TEXT
                            } else {
                                theme::TEXT
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(text).font(font.clone()).color(color),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend),
                            );
                        });
                    }
                    if data.raw_truncated_lines {
                        ui.label(
                            RichText::new("… показаны не все строки фрагмента (лимит вывода)")
                                .small()
                                .color(MUTED),
                        );
                    }
                });
        });
    }

    fn show_diagnostics(&self, ui: &mut egui::Ui, data: &PreviewData, height: f32) {
        egui::Frame::new()
            .fill(theme::PAPER)
            .inner_margin(egui::Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.set_max_height(height);
                let real = data.total_errors;
                let suffix = if real > MAX_DIAGNOSTICS {
                    format!(" (показаны первые {MAX_DIAGNOSTICS})")
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!(
                        "Диагностика фрагмента — реальных ошибок: {real}{suffix}"
                    ))
                    .small()
                    .strong()
                    .color(if real > 0 { theme::ERROR_TEXT } else { MUTED }),
                );
                egui::ScrollArea::vertical()
                    .id_salt("import_diag_scroll")
                    .max_height((height - 22.0).max(40.0))
                    .show_rows(ui, 18.0, data.diagnostics.len(), |ui, range| {
                        for idx in range {
                            let d = &data.diagnostics[idx];
                            let (tag, color) = match d.kind {
                                DiagnosticKind::PreviewLimit => ("[i]", MUTED),
                                DiagnosticKind::Error => ("[!]", theme::ERROR_TEXT),
                            };
                            let full = format!(
                                "{tag} Строка {} (смещение {}): {}",
                                d.line, d.offset, d.message
                            );
                            ui.add(
                                egui::Label::new(RichText::new(&full).small().color(color))
                                    .truncate(),
                            )
                            .on_hover_text(full);
                        }
                    });
            });
    }
}
