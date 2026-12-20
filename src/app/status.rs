//! Read only published counters. Never open a file from the status bar.
use super::{bytes, number, sort, theme, ExeditorApp, IoMode, JobTask, MUTED};
use eframe::egui::{self, RichText};
use exeditor::{
    budget::{BASE_BYTES, PEAK_BYTES},
    jobs::SearchOrigin,
    storage::Encoding,
};
use std::sync::atomic::Ordering;

const MIB: usize = 1024 * 1024;

impl ExeditorApp {
    pub(super) fn status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::new()
                    .fill(theme::BAR)
                    .stroke((1.0, theme::RULE))
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    self.progress_line(ui);
                    if let Some(file) = &self.document.source {
                        let (rows, complete) = {
                            let index = self
                                .document
                                .index
                                .read()
                                .unwrap_or_else(|e| e.into_inner());
                            (index.rows(), index.complete())
                        };
                        let total = rows.saturating_sub(u64::from(self.document.header));
                        let suffix = if complete { "" } else { "+" };
                        let enc_text = match file.options.encoding {
                            Encoding::Utf8 => "UTF-8",
                            Encoding::Windows1251 => "Windows-1251",
                        };
                        let literal = self.document.sql.is_none()
                            && file.options.dialect == exeditor::storage::CsvDialect::Literal;
                        let used = file.policy().budget.used();
                        let limit = if used > BASE_BYTES {
                            PEAK_BYTES
                        } else {
                            BASE_BYTES
                        };
                        let pos_label = if let Some(col) = self.grid.selected_col {
                            format!("столбец {}", col + 1)
                        } else if let Some(target) = self.cell.target {
                            format!(
                                "строка {}, столбец {}",
                                number(target.row + 1),
                                target.column + 1
                            )
                        } else {
                            format!(
                                "строка {}/{}",
                                number((self.grid.top + 1).min(self.available_rows())),
                                number(self.available_rows())
                            )
                        };
                        let count_label = if let Some(search) = &self.search_state {
                            let (matches, pending, partial, origin) = {
                                let state = search.lock().unwrap_or_else(|e| e.into_inner());
                                let header =
                                    self.document.header && state.bitmap.get(0) == Some(true);
                                (
                                    state.bitmap.count().saturating_sub(u64::from(header)),
                                    !state.progress.done,
                                    state.progress.error.is_some(),
                                    state.origin,
                                )
                            };
                            let origin = match origin {
                                SearchOrigin::Source => "исходник",
                                SearchOrigin::Columns => "колонки",
                                SearchOrigin::Rows => "записи HDD",
                                SearchOrigin::Mask => "маска HDD",
                                SearchOrigin::HotMask => "маска SSD",
                            };
                            let mode = if self.filter { "Фильтр" } else { "Найдено" };
                            let pending = if partial {
                                " (часть)"
                            } else if pending {
                                "+"
                            } else {
                                ""
                            };
                            (
                                format!(
                                    "{mode} {}{pending} / {}{suffix}",
                                    number(matches),
                                    number(total)
                                ),
                                Some(format!("Строки данных без заголовка · {origin}")),
                            )
                        } else {
                            (format!("строк: {}{suffix}", number(total)), None)
                        };

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Движок {} / {} МиБ",
                                    used.div_ceil(MIB),
                                    limit / MIB
                                ))
                                .small(),
                            )
                            .on_hover_text(
                                "Резерв движка. Обычный пул 768 МиБ, временный 640 МиБ. Общий предел 1408 МиБ.",
                            );
                            theme::vsep(ui, 15.0);
                            let (mode_label, mode_color, mode_tip) = match self.mode {
                                IoMode::Quiet => (
                                    "Бережно 8 МиБ/с",
                                    theme::WARN_TEXT,
                                    "Активен лимит фонового чтения 8 МиБ/с. Нажмите, чтобы открыть «Настройки».",
                                ),
                                IoMode::Balanced => (
                                    "Баланс 40 МиБ/с",
                                    theme::WARN_TEXT,
                                    "Фоновый кеш и индексация ограничены 40 МиБ/с (поиск и фильтр работают без задержки). Нажмите, чтобы открыть «Настройки».",
                                ),
                                IoMode::Fast => (
                                    "Макс. скорость",
                                    MUTED,
                                    "Чтение диска без ограничения скорости. Нажмите, чтобы открыть «Настройки».",
                                ),
                            };
                            if ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(mode_label).small().color(mode_color),
                                    )
                                    .sense(egui::Sense::click()),
                                )
                                .on_hover_text(mode_tip)
                                .clicked()
                            {
                                self.settings = true;
                            }
                            if let Some(count) = self.cell.chars {
                                theme::vsep(ui, 15.0);
                                ui.label(
                                    RichText::new(format!("Знаков: {}", number(count as u64)))
                                        .small(),
                                );
                            }
                            theme::vsep(ui, 15.0);
                            if literal {
                                ui.label(RichText::new("Без кавычек").small())
                                    .on_hover_text("Кавычки трактуются как обычные символы");
                                theme::vsep(ui, 15.0);
                            }
                            ui.label(RichText::new(enc_text).small());
                            theme::vsep(ui, 15.0);
                            ui.label(RichText::new(pos_label).small())
                                .on_hover_text("Исходные координаты");
                            theme::vsep(ui, 15.0);
                            let resp = ui.label(RichText::new(count_label.0).small());
                            if let Some(tip) = count_label.1 {
                                resp.on_hover_text(tip);
                            }
                            theme::vsep(ui, 15.0);
                            ui.label(RichText::new(bytes(file.len)).small());
                        });
                    }
                });
            });
    }

    fn progress_line(&mut self, ui: &mut egui::Ui) {
        if let Some(task) = &self.foreground {
            if let Some(opening) = &task.opening {
                let total = opening.length.load(Ordering::Relaxed);
                let read = opening.scanned.load(Ordering::Relaxed);
                ui.label("Открытие");
                if total != 0 {
                    ui.add(
                        egui::ProgressBar::new(read as f32 / total as f32)
                            .desired_width(192.0)
                            .show_percentage(),
                    );
                }
                if ui.button("Отменить").clicked() {
                    task.cancel.store(true, Ordering::Relaxed);
                }
                return;
            }
            ui.spinner();
        }
        if let Some(job) = &mut self.background {
            let progress = job.progress();
            let fraction = if job.label == sort::LABEL {
                let total = self
                    .document
                    .index
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .rows();
                let steps = total
                    .saturating_mul(2)
                    .saturating_sub(u64::from(self.document.header));
                (progress.rows + progress.matches) as f32 / steps.max(1) as f32
            } else if let Some(sql) = &self.document.sql {
                progress.rows as f32 / sql.table().row_count().max(1) as f32
            } else {
                let size = self.document.source.as_ref().map_or(1, |s| s.len.max(1));
                progress.bytes as f32 / size as f32
            };
            ui.strong(job.label);
            ui.add(
                egui::ProgressBar::new(fraction.min(1.0))
                    .desired_width(148.0)
                    .show_percentage(),
            );
            ui.label(format!("{} строк", number(progress.rows)));
            if ui
                .button(if job.user_paused {
                    "Продолжить"
                } else {
                    "Пауза"
                })
                .clicked()
            {
                job.user_paused = !job.user_paused;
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
        } else {
            if let Some((label, fraction)) = self.cache.progress() {
                if ui.small_button(format!("Кеш · {label}")).clicked() {
                    self.panels.storage = true;
                }
                ui.add(
                    egui::ProgressBar::new(fraction.min(1.0))
                        .desired_width(96.0)
                        .show_percentage(),
                );
            }
            ui.add(egui::Label::new(RichText::new(&self.notice).small().color(MUTED)).truncate());
        }
    }

    pub(super) fn storage_panel(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("ДИСК И ПАМЯТЬ").small().strong().color(MUTED));
        ui.add_space(6.0);
        let old_mode = self.mode;
        egui::ComboBox::from_id_salt("io_mode")
            .width(235.0)
            .selected_text(match self.mode {
                IoMode::Quiet => "Бережно · 8 МиБ/с",
                IoMode::Balanced => "Баланс · 40 МиБ/с",
                IoMode::Fast => "Максимальная скорость",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.mode, IoMode::Quiet, "Бережно · 8 МиБ/с");
                ui.selectable_value(&mut self.mode, IoMode::Balanced, "Баланс · 40 МиБ/с");
                ui.selectable_value(&mut self.mode, IoMode::Fast, "Максимальная скорость");
            });
        if self.mode != old_mode {
            self.set_io_mode(self.mode);
        }
        ui.label(RichText::new("Лимит фонового чтения. Для HDD начните с «Бережно». Процент загрузки диска зависит от ОС и других программ.").small().color(MUTED));
        ui.add_space(10.0);
        let (indexed, index_bytes, complete, needs_job) = {
            let index = self
                .document
                .index
                .read()
                .unwrap_or_else(|p| p.into_inner());
            (
                index.rows(),
                index.memory_bytes(),
                index.complete(),
                index.needs_index_job(),
            )
        };
        let (index_bytes, edits, history) = self.document.sql.as_ref().map_or(
            (
                index_bytes,
                self.delta.memory_bytes(),
                self.delta.history_bytes(),
            ),
            |sql| {
                (
                    sql.index_bytes,
                    self.delta.memory_bytes() + sql.parked_bytes,
                    self.delta.history_bytes() + sql.parked_history,
                )
            },
        );
        egui::Grid::new("memory")
            .num_columns(2)
            .spacing([12.0, 7.0])
            .show(ui, |ui| {
                ui.label("Индекс");
                ui.label(bytes(index_bytes as u64));
                ui.end_row();
                if let Some(search) = &self.search_state {
                    let allocated = search
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .bitmap
                        .memory_bytes();
                    ui.label("Совпадения");
                    ui.label(format!("{} / 64 МиБ", bytes(allocated as u64)));
                    ui.end_row();
                }
                ui.label("Правки");
                ui.label(format!("{} / 32 МиБ", bytes(edits as u64)));
                ui.end_row();
                ui.label("История");
                ui.label(format!("{} / 16 МиБ", bytes(history as u64)));
                ui.end_row();
            });
        ui.add_space(6.0);
        ui.label(
            RichText::new("Это бюджеты структур, не общий RSS. Файловым кешем управляет ОС.")
                .small()
                .color(MUTED),
        );
        ui.add_space(10.0);
        self.cache.status(ui);
        let scope = if self.document.sql.is_some() {
            "в таблице"
        } else if complete {
            "в файле"
        } else {
            "проиндексировано"
        };
        ui.label(format!("{} строк {scope}", number(indexed)));
        if self.background.is_none()
            && self.pending_job.is_none()
            && needs_job
            && ui.button("Продолжить индексирование").clicked()
        {
            if let Some(source) = &self.document.source {
                self.queue_job(JobTask::Index {
                    source: source.clone(),
                    index: self.document.index.clone(),
                });
            }
        }
        ui.add_space(15.0);
        ui.separator();
        ui.add_space(8.0);
        ui.label(RichText::new("Двойной щелчок — изменить ячейку\nCtrl/Cmd+Z — отменить\nCtrl/Cmd+S — экспортировать").small().color(MUTED));
    }
}
