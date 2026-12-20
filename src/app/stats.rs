//! Lightweight in-memory telemetry: timestamps, exact session counters, and a
//! bounded log of recent operations. Never scans disks or changes algorithms.

use super::{bytes, number, theme, ExeditorApp};
use eframe::egui::{self, RichText};
use exeditor::{
    budget::{BASE_BYTES, PEAK_BYTES},
    cache::Accelerator,
    index::NavigationStatus,
    jobs::SearchOrigin,
    sort::SortOrigin,
};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

const MAX_LOG: usize = 50;
const MIB: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpKind {
    Open,
    Index,
    Search,
    Filter,
    Sort,
    Cache,
    Export,
}

impl OpKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Открытие",
            Self::Index => "Индексация",
            Self::Search => "Поиск",
            Self::Filter => "Фильтр",
            Self::Sort => "Сортировка",
            Self::Cache => "Кеш",
            Self::Export => "Экспорт",
        }
    }
}

pub(super) struct OpRecord {
    pub kind: OpKind,
    pub elapsed: Duration,
    pub rows: Option<u64>,
    pub note: String,
}

#[derive(Default)]
pub(super) struct SessionStats {
    pub open_started: Option<Instant>,
    pub open_elapsed: Option<Duration>,
    pub open_source: String,
    pub index_elapsed: Option<Duration>,
    pub index_source: String,
    pub peak_budget: usize,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub nav_hits: u64,
    pub nav_misses: u64,
    pub cache_reused: u64,
    pub cache_built: u64,
    pub cache_written_bytes: u64,
    pub mask_hits: u64,
    pub columns_hits: u64,
    pub rows_hits: u64,
    pub order_hits: u64,
    pub source_scans: u64,
    pub used_rows_nav: bool,
    pub used_columns_pack: bool,
    pub used_rows_pack: bool,
    pub used_search_idx: bool,
    pub used_mask: bool,
    pub used_order: bool,
    pub used_pages: bool,
    pub log: VecDeque<OpRecord>,
}

impl SessionStats {
    pub fn reset_file(&mut self) {
        self.open_elapsed = None;
        self.open_source.clear();
        self.index_elapsed = None;
        self.index_source.clear();
        self.peak_budget = 0;
        self.cache_hits = 0;
        self.cache_misses = 0;
        self.nav_hits = 0;
        self.nav_misses = 0;
        self.cache_reused = 0;
        self.cache_built = 0;
        self.cache_written_bytes = 0;
        self.mask_hits = 0;
        self.columns_hits = 0;
        self.rows_hits = 0;
        self.order_hits = 0;
        self.source_scans = 0;
        self.used_rows_nav = false;
        self.used_columns_pack = false;
        self.used_rows_pack = false;
        self.used_search_idx = false;
        self.used_mask = false;
        self.used_order = false;
        self.used_pages = false;
    }

    pub fn observe_budget(&mut self, used: usize) {
        if used > self.peak_budget {
            self.peak_budget = used;
        }
    }

    pub fn record(&mut self, kind: OpKind, elapsed: Duration, rows: Option<u64>, note: String) {
        if self.log.len() >= MAX_LOG {
            self.log.pop_back();
        }
        self.log.push_front(OpRecord {
            kind,
            elapsed,
            rows,
            note,
        });
    }

    pub fn record_search_origin(&mut self, origin: SearchOrigin) -> &'static str {
        match origin {
            SearchOrigin::Source => {
                self.source_scans += 1;
                self.cache_misses += 1;
                "холодный проход"
            }
            SearchOrigin::Columns => {
                self.used_columns_pack = true;
                self.columns_hits += 1;
                self.cache_hits += 1;
                "из columns.pack"
            }
            SearchOrigin::Rows => {
                self.used_rows_pack = true;
                self.rows_hits += 1;
                self.cache_hits += 1;
                "из rows.pack"
            }
            SearchOrigin::Mask => {
                self.used_mask = true;
                self.mask_hits += 1;
                self.cache_hits += 1;
                "из .mask (HDD)"
            }
            SearchOrigin::HotMask => {
                self.used_mask = true;
                self.mask_hits += 1;
                self.cache_hits += 1;
                "из .mask (SSD)"
            }
        }
    }

    pub fn record_sort_origin(
        &mut self,
        origin: SortOrigin,
        on_ssd: bool,
        has_pages: bool,
    ) -> String {
        self.used_order = true;
        if has_pages {
            self.used_pages = true;
        }
        let base = match origin {
            SortOrigin::Dictionary => {
                self.cache_misses += 1;
                "словарная сортировка"
            }
            SortOrigin::External => {
                self.cache_misses += 1;
                "внешняя сортировка"
            }
            SortOrigin::Saved => {
                self.order_hits += 1;
                self.cache_hits += 1;
                "из .order"
            }
        };
        let mut note = String::from(base);
        if on_ssd {
            note.push_str(", SSD");
        }
        if has_pages {
            note.push_str(", .pages");
        }
        note
    }

    pub fn record_cache_build(
        &mut self,
        target: Option<Accelerator>,
        reused: bool,
        summary_ready: bool,
        written: u64,
    ) {
        self.cache_written_bytes = self.cache_written_bytes.saturating_add(written);
        if reused {
            self.cache_reused += 1;
            self.cache_hits += 1;
        } else {
            self.cache_built += 1;
            self.cache_misses += 1;
        }
        match target {
            None => {
                self.used_columns_pack = true;
                if summary_ready {
                    self.used_search_idx = true;
                }
            }
            Some(Accelerator::Rows) => {
                self.used_rows_pack = true;
            }
            Some(Accelerator::Record | Accelerator::Column(_)) => {
                self.used_search_idx = true;
            }
        }
    }
}

/// Status-bar duration: seconds like "0.34 с", or milliseconds under 10 ms.
pub(super) fn fmt_duration_sec(d: Duration) -> String {
    if d.as_secs_f64() < 0.01 {
        format!("{:.1} мс", d.as_secs_f64() * 1000.0)
    } else {
        format!("{:.2} с", d.as_secs_f64())
    }
}

/// Log-table duration: milliseconds below 1 s, seconds from 1 s upward.
pub(super) fn fmt_duration(d: Duration) -> String {
    if d.as_secs_f64() < 1.0 {
        format!("{:.1} мс", d.as_secs_f64() * 1000.0)
    } else {
        format!("{:.2} с", d.as_secs_f64())
    }
}

fn nav_label(status: NavigationStatus, is_sql: bool) -> &'static str {
    match status {
        NavigationStatus::NativeHit => "из rows.nav (токен)",
        NavigationStatus::DigestHit => "из rows.nav (хеш)",
        NavigationStatus::Saved => "rows.nav создан",
        NavigationStatus::Unavailable => "только память (диск недоступен)",
        NavigationStatus::Pending => "с нуля (требуется индексация)",
        NavigationStatus::MemoryOnly if is_sql => "SQL-дамп (в памяти)",
        NavigationStatus::MemoryOnly => "только память",
    }
}

fn flag(used: bool) -> &'static str {
    if used {
        "использован"
    } else {
        "не использован"
    }
}

impl ExeditorApp {
    fn stats_report(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Exeditor — отчёт статистики");
        if let Some(file) = &self.document.source {
            let (rows, complete, nav, idx_bytes) = {
                let index = self
                    .document
                    .index
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                (
                    index.rows(),
                    index.complete(),
                    index.navigation(),
                    index.memory_bytes(),
                )
            };
            let total_data = rows.saturating_sub(u64::from(self.document.header));
            let name = file.path.file_name().unwrap_or_default().to_string_lossy();
            let used = file.policy().budget.used();
            let peak = self.stats.peak_budget.max(used);
            let limit = if used > BASE_BYTES || peak > BASE_BYTES {
                PEAK_BYTES
            } else {
                BASE_BYTES
            };
            let _ = writeln!(out, "Файл: {name}");
            let _ = writeln!(out, "Размер файла: {}", bytes(file.len));
            let _ = writeln!(
                out,
                "Строк: {}{} (данных: {})",
                number(rows),
                if complete { "" } else { "+" },
                number(total_data)
            );
            let _ = writeln!(out, "Столбцов: {}", self.grid.columns.len());
            if let Some(d) = self.stats.open_elapsed {
                let _ = writeln!(
                    out,
                    "Открытие: {} ({})",
                    fmt_duration(d),
                    self.stats.open_source
                );
            }
            if let Some(d) = self.stats.index_elapsed {
                let _ = writeln!(
                    out,
                    "Полная индексация: {} ({})",
                    fmt_duration(d),
                    self.stats.index_source
                );
            }
            let _ = writeln!(
                out,
                "Бюджет движка (не полная RAM процесса): {} / {} МиБ (пик: {})",
                used.div_ceil(MIB),
                limit / MIB,
                bytes(peak as u64)
            );
            let _ = writeln!(
                out,
                "rows.nav: {} ({})",
                nav_label(nav, self.document.sql.is_some()),
                bytes(idx_bytes as u64)
            );
        } else {
            let _ = writeln!(out, "Файл: не открыт");
        }
        let trigrams = self.cache.trigram_count();
        let _ = writeln!(
            out,
            "\nКеш и ускорители:\n  rows.nav: {}\n  columns.pack: {}\n  rows.pack: {}\n  search.idx / триграммы: {} (триграммных индексов: {})\n  .mask: {} (попаданий: {})\n  .order: {} (попаданий: {}), .pages: {}\n  Попадания / промахи: {} / {} (rows.nav: {}/{}, кеш-файлы: {}/{}, холодные проходы: {})\n  Записано кеша за сеанс: {}",
            flag(self.stats.used_rows_nav),
            flag(self.stats.used_columns_pack),
            flag(self.stats.used_rows_pack || self.cache.has_rows()),
            flag(self.stats.used_search_idx || self.cache.has_summary() || trigrams > 0),
            trigrams,
            flag(self.stats.used_mask),
            self.stats.mask_hits,
            flag(self.stats.used_order),
            self.stats.order_hits,
            flag(self.stats.used_pages),
            self.stats.cache_hits,
            self.stats.cache_misses,
            self.stats.nav_hits,
            self.stats.nav_misses,
            self.stats.cache_reused,
            self.stats.cache_built,
            self.stats.source_scans,
            bytes(self.stats.cache_written_bytes),
        );
        let _ = writeln!(out, "\nЖурнал операций ({}):", self.stats.log.len());
        for entry in &self.stats.log {
            let rows_s = entry
                .rows
                .map_or_else(|| "-".into(), number);
            let _ = writeln!(
                out,
                "  {} | {} | {} | {}",
                entry.kind.label(),
                fmt_duration(entry.elapsed),
                rows_s,
                entry.note
            );
        }
        out
    }

    pub(super) fn stats_window(&mut self, ctx: &egui::Context) {
        if !self.panels.stats {
            return;
        }
        let mut open = true;
        let mut copy = false;
        let mut clear = false;
        egui::Window::new("Статистика")
            .open(&mut open)
            .default_width(540.0)
            .default_height(460.0)
            .resizable(true)
            .collapsible(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.label(
                        RichText::new("СВОДКА ТЕКУЩЕГО ФАЙЛА")
                            .small()
                            .strong()
                            .color(theme::MUTED),
                    );
                    ui.add_space(4.0);
                    if let Some(file) = &self.document.source {
                        let (rows, complete, nav, idx_bytes, needs_job) = {
                            let index = self
                                .document
                                .index
                                .read()
                                .unwrap_or_else(|e| e.into_inner());
                            (
                                index.rows(),
                                index.complete(),
                                index.navigation(),
                                index.memory_bytes(),
                                index.needs_index_job(),
                            )
                        };
                        let name = file.path.file_name().unwrap_or_default().to_string_lossy();
                        let used = file.policy().budget.used();
                        let peak = self.stats.peak_budget.max(used);
                        let limit = if used > BASE_BYTES || peak > BASE_BYTES {
                            PEAK_BYTES
                        } else {
                            BASE_BYTES
                        };
                        let visible_cols = self.grid.visible.len();
                        let total_cols = self.grid.columns.len();
                        let total_data = rows.saturating_sub(u64::from(self.document.header));
                        let (hdd, ssd, _, _) = self.cache.profile_settings();
                        egui::Grid::new("stats_summary")
                            .num_columns(2)
                            .spacing([14.0, 4.0])
                            .show(ui, |ui| {
                                ui.label(RichText::new("Файл").color(theme::MUTED));
                                ui.label(theme::short(&name, 46))
                                    .on_hover_text(file.path.display().to_string());
                                ui.end_row();
                                ui.label(RichText::new("Размер файла").color(theme::MUTED));
                                ui.label(bytes(file.len));
                                ui.end_row();
                                ui.label(RichText::new("Строки / столбцы").color(theme::MUTED));
                                let suffix = if complete { "" } else { "+" };
                                let col_text = if visible_cols < total_cols {
                                    format!("{visible_cols} / {total_cols}")
                                } else {
                                    total_cols.to_string()
                                };
                                ui.label(format!(
                                    "{}{suffix} (данных: {}) · столбцов: {col_text}",
                                    number(rows),
                                    number(total_data),
                                ));
                                ui.end_row();
                                ui.label(RichText::new("Время открытия").color(theme::MUTED));
                                let open_text = match self.stats.open_elapsed {
                                    Some(d) => {
                                        format!("{} · {}", fmt_duration(d), self.stats.open_source)
                                    }
                                    None => "—".into(),
                                };
                                ui.label(open_text);
                                ui.end_row();
                                ui.label(RichText::new("Полная индексация").color(theme::MUTED));
                                let idx_text = if let Some(d) = self.stats.index_elapsed {
                                    format!("{} · {}", fmt_duration(d), self.stats.index_source)
                                } else if needs_job {
                                    "в процессе или ожидает".into()
                                } else {
                                    nav_label(nav, self.document.sql.is_some()).into()
                                };
                                ui.label(idx_text);
                                ui.end_row();
                                ui.label(RichText::new("Бюджет движка").color(theme::MUTED));
                                ui.label(format!(
                                    "{} / {} МиБ (пик: {})",
                                    used.div_ceil(MIB),
                                    limit / MIB,
                                    bytes(peak as u64)
                                ))
                                .on_hover_text(
                                    "Это зарезервированный бюджет структур движка, а не полная RAM процесса.",
                                );
                                ui.end_row();
                                ui.label(RichText::new("Память структур").color(theme::MUTED));
                                let idx_mem = self
                                    .document
                                    .sql
                                    .as_ref()
                                    .map_or(idx_bytes, |sql| sql.index_bytes);
                                let edits = self.delta.memory_bytes()
                                    + self
                                        .document
                                        .sql
                                        .as_ref()
                                        .map_or(0, |sql| sql.parked_bytes);
                                let history = self.delta.history_bytes()
                                    + self
                                        .document
                                        .sql
                                        .as_ref()
                                        .map_or(0, |sql| sql.parked_history);
                                ui.label(format!(
                                    "индекс {} · правки {} · история {}",
                                    bytes(idx_mem as u64),
                                    bytes(edits as u64),
                                    bytes(history as u64)
                                ));
                                ui.end_row();
                                ui.label(RichText::new("Папки кеша").color(theme::MUTED));
                                ui.label(format!(
                                    "HDD: {} · SSD: {}",
                                    if hdd.is_empty() {
                                        "рядом с файлом"
                                    } else {
                                        &hdd
                                    },
                                    if ssd.is_empty() { "выкл." } else { &ssd }
                                ));
                                ui.end_row();
                            });
                    } else {
                        ui.label(RichText::new("Файл не открыт").color(theme::MUTED));
                    }

                    ui.add_space(10.0);
                    theme::divider(ui);
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("КЕШ И УСКОРИТЕЛИ (ПО ДАННЫМ СЕАНСА, БЕЗ ЧТЕНИЯ ДИСКА)")
                            .small()
                            .strong()
                            .color(theme::MUTED),
                    );
                    ui.add_space(4.0);
                    let trigrams = self.cache.trigram_count();
                    let rows_ready = self.cache.has_rows() || self.stats.used_rows_pack;
                    let idx_ready =
                        self.stats.used_search_idx || self.cache.has_summary() || trigrams > 0;
                    let active_sort = self.sort.view().map(|v| {
                        let o = v.order();
                        let tier = if o.on_ssd() { "SSD" } else { "HDD" };
                        let pages = if o.has_pages() { ", .pages" } else { "" };
                        let kind = match o.origin() {
                            SortOrigin::Dictionary => "словарь",
                            SortOrigin::External => "внешнее слияние",
                            SortOrigin::Saved => "из .order",
                        };
                        format!("{kind} ({tier}{pages})")
                    });
                    egui::Grid::new("stats_cache")
                        .num_columns(2)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("rows.nav").color(theme::MUTED));
                            ui.label(format!(
                                "{} (попаданий: {}, промахов: {})",
                                flag(self.stats.used_rows_nav),
                                self.stats.nav_hits,
                                self.stats.nav_misses
                            ));
                            ui.end_row();
                            ui.label(RichText::new("columns.pack").color(theme::MUTED));
                            ui.label(format!(
                                "{} (обращений при поиске: {})",
                                flag(self.stats.used_columns_pack),
                                self.stats.columns_hits
                            ));
                            ui.end_row();
                            ui.label(RichText::new("rows.pack").color(theme::MUTED));
                            ui.label(format!(
                                "{} (обращений при поиске: {})",
                                flag(rows_ready),
                                self.stats.rows_hits
                            ));
                            ui.end_row();
                            ui.label(RichText::new("search.idx / триграммы").color(theme::MUTED));
                            ui.label(format!(
                                "{} (сводки: {}, триграммных индексов: {trigrams})",
                                flag(idx_ready),
                                if self.cache.has_summary() {
                                    "готовы"
                                } else {
                                    "нет"
                                }
                            ));
                            ui.end_row();
                            ui.label(RichText::new(".mask").color(theme::MUTED));
                            ui.label(format!(
                                "{} (попаданий: {})",
                                flag(self.stats.used_mask),
                                self.stats.mask_hits
                            ));
                            ui.end_row();
                            ui.label(RichText::new(".order / .pages").color(theme::MUTED));
                            let sort_tail = active_sort
                                .map(|s| format!(" · активно: {s}"))
                                .unwrap_or_default();
                            ui.label(format!(
                                "{} (попаданий .order: {}, .pages: {}){sort_tail}",
                                flag(self.stats.used_order),
                                self.stats.order_hits,
                                flag(self.stats.used_pages)
                            ));
                            ui.end_row();
                            ui.label(RichText::new("Попадания / промахи").color(theme::MUTED));
                            ui.label(format!(
                                "{} / {} (кеш-файлы: {}/{}, холодные проходы: {})",
                                self.stats.cache_hits,
                                self.stats.cache_misses,
                                self.stats.cache_reused,
                                self.stats.cache_built,
                                self.stats.source_scans
                            ));
                            ui.end_row();
                            ui.label(RichText::new("Записано кеша").color(theme::MUTED));
                            ui.label(bytes(self.stats.cache_written_bytes));
                            ui.end_row();
                        });

                    ui.add_space(10.0);
                    theme::divider(ui);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "ЖУРНАЛ ОПЕРАЦИЙ ({}/{MAX_LOG})",
                                self.stats.log.len()
                            ))
                            .small()
                            .strong()
                            .color(theme::MUTED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    !self.stats.log.is_empty(),
                                    egui::Button::new("Очистить журнал").small(),
                                )
                                .clicked()
                            {
                                clear = true;
                            }
                            if ui
                                .add(egui::Button::new("Скопировать отчёт").small())
                                .clicked()
                            {
                                copy = true;
                            }
                        });
                    });
                    ui.add_space(4.0);
                    if self.stats.log.is_empty() {
                        ui.label(
                            RichText::new("Операций пока не записано.")
                                .small()
                                .color(theme::MUTED),
                        );
                    } else {
                        egui::Grid::new("stats_log")
                            .num_columns(4)
                            .striped(true)
                            .spacing([12.0, 4.0])
                            .show(ui, |ui| {
                                ui.strong("Операция");
                                ui.strong("Время");
                                ui.strong("Строки / совп.");
                                ui.strong("Режим");
                                ui.end_row();
                                for entry in &self.stats.log {
                                    ui.label(entry.kind.label());
                                    ui.label(
                                        RichText::new(fmt_duration(entry.elapsed)).monospace(),
                                    );
                                    let count =
                                        entry.rows.map_or_else(|| "—".into(), number);
                                    ui.label(RichText::new(count).monospace());
                                    ui.label(
                                        RichText::new(&entry.note)
                                            .small()
                                            .color(theme::MUTED),
                                    );
                                    ui.end_row();
                                }
                            });
                    }
                });
            });
        if copy {
            ctx.copy_text(self.stats_report());
            self.notice = "Отчёт статистики скопирован".into();
        }
        if clear {
            self.stats.log.clear();
        }
        self.panels.stats = open;
    }
}
