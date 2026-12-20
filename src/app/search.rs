//! Search lifecycle for the active table. The draft, applied predicate and
//! worker-owned result generation have deliberately separate lifetimes.

use super::{page, ExeditorApp, ForegroundResult, JobTask, PAGE_ROWS};
use anyhow::Context;
use eframe::egui::{self, RichText};
use exeditor::{
    filter::{CompiledFilter, Condition, Operator, MAX_VALUE_BYTES},
    jobs::{SearchQuery, SearchState},
    records::{RecordCursor, RecordSource},
};
use std::sync::{atomic::Ordering, Arc, Mutex};

/// Navigation direction for «Найти» matches while keeping all rows visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JumpDir {
    First,
    Next,
    Prev,
}

/// Independent quick draft. The header selection is sampled only on submit.
#[derive(Default)]
pub(super) struct QuickSearch {
    pub text: String,
    regex: bool,
    case: bool,
    record: bool,
    pub focus: bool,
    find_only: bool,
    follow: bool,
}

impl QuickSearch {
    pub(super) fn flags(&mut self, ui: &mut egui::Ui) {
        let rx = ui
            .add(egui::Button::new("Regex").selected(self.regex))
            .on_hover_text("Регулярное выражение");
        if rx.clicked() {
            self.regex = !self.regex;
        }
        let aa = ui
            .add(egui::Button::new("Aa").selected(self.case))
            .on_hover_text("Учитывать регистр");
        if aa.clicked() {
            self.case = !self.case;
        }
    }

    pub(super) fn flags_rtl(&mut self, ui: &mut egui::Ui) {
        let aa = ui
            .add(egui::Button::new("Aa").selected(self.case))
            .on_hover_text("Учитывать регистр");
        if aa.clicked() {
            self.case = !self.case;
        }
        let rx = ui
            .add(egui::Button::new("Regex").selected(self.regex))
            .on_hover_text("Регулярное выражение");
        if rx.clicked() {
            self.regex = !self.regex;
        }
    }
}

impl ExeditorApp {
    /// A quick substring and a compiled expression are mutually exclusive.
    /// Both exports and membership changes use the last successfully applied
    /// predicate even while the user is editing a different draft.
    pub(super) fn active_filter(&self) -> Option<CompiledFilter> {
        self.applied_expression
            .clone()
            .or_else(|| self.applied_query.clone().map(CompiledFilter::from))
    }

    pub(super) fn can_query(&self) -> bool {
        self.document.source.is_some()
            && self.foreground.as_ref().is_none_or(|task| task.page)
            && self.editor.is_none()
            && self.discard.is_none()
            && !self.closing
            && self
                .background
                .as_ref()
                .is_none_or(|job| job.label != "Экспорт")
            && !matches!(self.pending_job, Some(JobTask::Export { .. }))
    }

    pub(super) fn submit_query(
        &mut self,
        groups: Vec<Vec<Condition>>,
        filter: bool,
        ctx: &egui::Context,
    ) {
        if !self.can_query() {
            return;
        }
        self.quick.find_only = !filter;
        self.pending_filter = Some(groups);
        if let Some(task) = &self.foreground {
            task.cancel.store(true, Ordering::Relaxed);
            self.pending_page = true;
        } else {
            self.prepare_search(ctx);
        }
    }

    pub(super) fn quick_query(&mut self, filter: bool, ctx: &egui::Context) {
        if self.quick.text.is_empty() || self.quick.text.len() > MAX_VALUE_BYTES {
            self.error = Some(format!("Введите запрос от 1 до {MAX_VALUE_BYTES} байт"));
            return;
        }
        let column = self.grid.selected_col;
        let operator = match (self.quick.record && column.is_none(), self.quick.regex) {
            (false, false) => Operator::Contains,
            (false, true) => Operator::Regex,
            (true, false) => Operator::RecordContains,
            (true, true) => Operator::RecordRegex,
        };
        let term = Condition {
            operator,
            columns: column.into_iter().collect(),
            value: self.quick.text.clone(),
            case_sensitive: self.quick.case,
        };
        self.submit_query(vec![vec![term]], filter, ctx);
    }

    pub(super) fn search_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let enabled = self.can_query();
        let has_matches = self.search_state.is_some() && !self.filter && self.sort.view().is_none();
        let tip = "«Найти» переходит к совпадениям, оставляя все строки видимыми.\n«Фильтр» скрывает неподходящие строки.";
        if ui.available_width() < 760.0 {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.horizontal(|ui| {
                    ui.add_sized([52.0, 22.0], egui::Label::new("Поиск"))
                        .on_hover_text(tip);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (next_resp, next_rect, next_fg) = super::theme::icon_button_rect(
                            ui,
                            egui::vec2(26.0, 23.0),
                            enabled && has_matches,
                            false,
                        );
                        super::theme::draw_triangle_v(
                            ui.painter(),
                            next_rect.center(),
                            4.5,
                            false,
                            next_fg,
                        );
                        if next_resp
                            .on_hover_text("Следующее совпадение (F3)")
                            .clicked()
                        {
                            self.jump_match(JumpDir::Next, ctx);
                        }
                        let (prev_resp, prev_rect, prev_fg) = super::theme::icon_button_rect(
                            ui,
                            egui::vec2(26.0, 23.0),
                            enabled && has_matches,
                            false,
                        );
                        super::theme::draw_triangle_v(
                            ui.painter(),
                            prev_rect.center(),
                            4.5,
                            true,
                            prev_fg,
                        );
                        if prev_resp
                            .on_hover_text("Предыдущее совпадение (Shift+F3)")
                            .clicked()
                        {
                            self.jump_match(JumpDir::Prev, ctx);
                        }
                        let find_clicked = ui
                            .add_enabled(enabled, egui::Button::new("Найти"))
                            .on_hover_text("Перейти к совпадению, сохраняя все строки видимыми")
                            .clicked();
                        let input_w = ui.available_width().max(60.0);
                        let input = ui
                            .allocate_ui_with_layout(
                                egui::vec2(input_w, 24.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.quick.text)
                                            .id(egui::Id::new("search_field"))
                                            .hint_text("Найти текст…   Ctrl+F")
                                            .char_limit(MAX_VALUE_BYTES)
                                            .desired_width(input_w),
                                    )
                                },
                            )
                            .inner;
                        if std::mem::take(&mut self.quick.focus) {
                            input.request_focus();
                        }
                        let enter =
                            input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if find_clicked || (enabled && enter) {
                            self.quick_query(false, ctx);
                        }
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 2.0);
                    self.search_scope_and_actions(ui, enabled, ctx);
                });
            });
            return;
        }
        ui.add_sized([52.0, 22.0], egui::Label::new("Поиск"))
            .on_hover_text(tip);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("Составной фильтр…")
                .on_hover_text("Несколько условий по столбцам через И / ИЛИ")
                .clicked()
            {
                self.panels.conditions = true;
            }
            if ui
                .add_enabled(enabled, egui::Button::new("Сброс"))
                .on_hover_text("Сбросить поиск и фильтр (показать все строки)")
                .clicked()
            {
                self.quick = QuickSearch::default();
                self.grid.selected_col = None;
                self.clear_search(ctx);
            }
            let filter_btn = if self.filter {
                egui::Button::new(RichText::new("Фильтр").strong().color(egui::Color32::WHITE))
                    .fill(super::theme::ACCENT)
                    .stroke((1.0, super::theme::ACTIVE_BORDER))
            } else {
                egui::Button::new(RichText::new("Фильтр").color(super::theme::TEXT))
                    .fill(super::theme::SURFACE)
                    .stroke((1.0, super::theme::BORDER))
            };
            if ui
                .add_enabled(enabled, filter_btn)
                .on_hover_text("Скрыть неподходящие строки и показать только совпадения")
                .clicked()
            {
                self.quick_query(true, ctx);
            }
            super::theme::vsep(ui, 22.0);
            let selected = self.grid.selected_col.is_some();
            let mut record_mode = self.quick.record && !selected;
            if ui
                .add_enabled(
                    !selected,
                    egui::Button::new("Вся запись").selected(record_mode),
                )
                .on_hover_text(
                    "Искать по всей сырой строке вместе с разделителями и кавычками (работает, когда не выбран столбец)",
                )
                .clicked()
            {
                record_mode = !record_mode;
                self.quick.record = record_mode;
            }
            self.quick.flags_rtl(ui);
            super::theme::vsep(ui, 22.0);
            if let Some(col) = self.grid.selected_col {
                let name = self.column_name(col);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!(
                                "Столбец: {}  ×",
                                super::theme::short(&name, 12)
                            ))
                            .color(super::theme::LINK_TEXT),
                        )
                        .fill(super::theme::ACTIVE_BG)
                        .stroke((1.0, super::theme::ACTIVE_BORDER)),
                    )
                    .on_hover_text(format!(
                        "{name}\nПоиск и фильтр только в этом столбце. Нажмите или Esc — весь файл."
                    ))
                    .clicked()
                {
                    self.grid.selected_col = None;
                }
            } else {
                ui.label(
                    RichText::new(if self.document.sql.is_some() {
                        "Вся таблица"
                    } else {
                        "Весь файл"
                    })
                    .small()
                    .color(super::theme::MUTED),
                )
                .on_hover_text("Выделите заголовок столбца, чтобы искать только в нём");
            }
            super::theme::vsep(ui, 22.0);
            let (next_resp, next_rect, next_fg) = super::theme::icon_button_rect(
                ui,
                egui::vec2(26.0, 23.0),
                enabled && has_matches,
                false,
            );
            super::theme::draw_triangle_v(ui.painter(), next_rect.center(), 4.5, false, next_fg);
            if next_resp
                .on_hover_text("Следующее совпадение (F3)")
                .clicked()
            {
                self.jump_match(JumpDir::Next, ctx);
            }
            let (prev_resp, prev_rect, prev_fg) = super::theme::icon_button_rect(
                ui,
                egui::vec2(26.0, 23.0),
                enabled && has_matches,
                false,
            );
            super::theme::draw_triangle_v(ui.painter(), prev_rect.center(), 4.5, true, prev_fg);
            if prev_resp
                .on_hover_text("Предыдущее совпадение (Shift+F3)")
                .clicked()
            {
                self.jump_match(JumpDir::Prev, ctx);
            }
            let find_clicked = ui
                .add_enabled(enabled, egui::Button::new("Найти"))
                .on_hover_text("Перейти к совпадению, сохраняя все строки видимыми")
                .clicked();
            let input_w = ui.available_width().max(80.0);
            let input = ui
                .allocate_ui_with_layout(
                    egui::vec2(input_w, 24.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.quick.text)
                                .id(egui::Id::new("search_field"))
                                .hint_text("Найти текст…   Ctrl+F")
                                .char_limit(MAX_VALUE_BYTES)
                                .desired_width(input_w),
                        )
                    },
                )
                .inner;
            if std::mem::take(&mut self.quick.focus) {
                input.request_focus();
            }
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if find_clicked || (enabled && enter) {
                self.quick_query(false, ctx);
            }
        });
    }

    fn search_scope_and_actions(&mut self, ui: &mut egui::Ui, enabled: bool, ctx: &egui::Context) {
        if let Some(col) = self.grid.selected_col {
            let name = self.column_name(col);
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(format!("Столбец: {}  ×", super::theme::short(&name, 12)))
                            .color(super::theme::LINK_TEXT),
                    )
                    .fill(super::theme::ACTIVE_BG)
                    .stroke((1.0, super::theme::ACTIVE_BORDER)),
                )
                .on_hover_text(format!(
                    "{name}\nПоиск и фильтр только в этом столбце. Нажмите или Esc — весь файл."
                ))
                .clicked()
            {
                self.grid.selected_col = None;
            }
        } else {
            ui.label(
                RichText::new(if self.document.sql.is_some() {
                    "Вся таблица"
                } else {
                    "Весь файл"
                })
                .small()
                .color(super::theme::MUTED),
            )
            .on_hover_text("Выделите заголовок столбца, чтобы искать только в нём");
        }
        self.quick.flags(ui);
        let selected = self.grid.selected_col.is_some();
        let mut record_mode = self.quick.record && !selected;
        if ui
            .add_enabled(
                !selected,
                egui::Button::new("Вся запись").selected(record_mode),
            )
            .on_hover_text(
                "Искать по всей сырой строке вместе с разделителями и кавычками (работает, когда не выбран столбец)",
            )
            .clicked()
        {
            record_mode = !record_mode;
            self.quick.record = record_mode;
        }
        let filter_btn = if self.filter {
            egui::Button::new(RichText::new("Фильтр").strong().color(egui::Color32::WHITE))
                .fill(super::theme::ACCENT)
                .stroke((1.0, super::theme::ACTIVE_BORDER))
        } else {
            egui::Button::new(RichText::new("Фильтр").color(super::theme::TEXT))
                .fill(super::theme::SURFACE)
                .stroke((1.0, super::theme::BORDER))
        };
        if ui
            .add_enabled(enabled, filter_btn)
            .on_hover_text("Скрыть неподходящие строки и показать только совпадения")
            .clicked()
        {
            self.quick_query(true, ctx);
        }
        if ui
            .add_enabled(enabled, egui::Button::new("Сброс"))
            .on_hover_text("Сбросить поиск и фильтр (показать все строки)")
            .clicked()
        {
            self.quick = QuickSearch::default();
            self.grid.selected_col = None;
            self.clear_search(ctx);
        }
        if ui
            .button("Составной фильтр…")
            .on_hover_text("Несколько условий по столбцам через И / ИЛИ")
            .clicked()
        {
            self.panels.conditions = true;
        }
    }

    /// Find highlights the original bitmap even in a sorted view. In source
    /// order, rank/select also gives a direct jump without scanning the grid.
    pub(super) fn follow_match(&mut self, ctx: &egui::Context) {
        if self.quick.follow && self.foreground.is_none() {
            self.jump_match(JumpDir::First, ctx);
        }
    }

    pub(super) fn jump_match(&mut self, dir: JumpDir, ctx: &egui::Context) {
        let Some(search) = &self.search_state else {
            return;
        };
        if self.filter || self.sort.view().is_some() {
            self.quick.follow = false;
            return;
        }
        let skip = u64::from(self.document.header);
        let (target, done) = {
            let state = search.lock().unwrap_or_else(|p| p.into_inner());
            let first = state.bitmap.rank(skip);
            let total = state.bitmap.count();
            let chosen = match dir {
                JumpDir::First => state.bitmap.select(first),
                JumpDir::Next => {
                    let rank = state.bitmap.rank(self.grid.top + skip + 1);
                    state
                        .bitmap
                        .select(rank)
                        .or_else(|| state.bitmap.select(first))
                }
                JumpDir::Prev => {
                    let rank_before = state.bitmap.rank(self.grid.top + skip);
                    if rank_before > first {
                        state.bitmap.select(rank_before - 1)
                    } else if total > first {
                        state.bitmap.select(total - 1)
                    } else {
                        None
                    }
                }
            };
            (chosen, state.progress.done)
        };
        if let Some(row) = target {
            self.quick.follow = false;
            self.navigate(row.saturating_sub(skip), ctx);
        } else if done {
            self.quick.follow = false;
        }
    }

    pub(super) fn show_matches(&mut self, filter: bool, ctx: &egui::Context) {
        self.quick.follow = false;
        self.filter = filter;
        self.grid.top = 0;
        self.page_start = 0;
        self.jump = "1".into();
        self.page = None;
        self.request_page(ctx);
    }

    /// Wait for a cancelled page reader before using the foreground worker.
    /// Failed compilation leaves the previous result and export plan intact.
    pub(super) fn prepare_search(&mut self, ctx: &egui::Context) {
        let Some(mut groups) = self.pending_filter.take() else {
            return;
        };
        if groups.len() == 1
            && groups[0].len() == 1
            && groups[0][0].operator == Operator::Contains
            && groups[0][0].columns.len() <= 1
            && (!groups[0][0].value.is_empty() || groups[0][0].columns.is_empty())
        {
            let term = groups[0].pop().unwrap();
            self.applied_query = Some(SearchQuery {
                text: term.value,
                column: term.columns.first().copied(),
                case_sensitive: term.case_sensitive,
            });
            self.applied_expression = None;
            self.start_search(ctx);
        } else {
            self.spawn_foreground(ctx, move |_| {
                CompiledFilter::compile(groups).map(ForegroundResult::Compiled)
            });
        }
    }

    /// Publish into a fresh state so late results from a cancelled query or a
    /// different SQL table cannot change this view.
    pub(super) fn start_search(&mut self, ctx: &egui::Context) {
        let (Some(source), Some(query)) = (self.active_table(), self.active_filter()) else {
            return;
        };
        self.sort.epoch = self.sort.epoch.wrapping_add(1);
        self.cache.observe(&query);
        let state = Arc::new(Mutex::new(SearchState::default()));
        self.search_state = Some(state.clone());
        self.search.dirty = false;
        self.search_revision = self.delta.revision();
        self.filter = !std::mem::take(&mut self.quick.find_only);
        self.quick.follow = !self.filter && self.sort.view().is_none();
        self.grid.top = 0;
        self.page_start = 0;
        self.jump = "1".into();
        self.page = None;
        self.queue_job(JobTask::Search {
            source,
            index: self.document.index.clone(),
            delta: self.delta.snapshot(),
            query,
            state,
        });
        self.request_page(ctx);
        ctx.request_repaint();
    }

    pub(super) fn clear_search(&mut self, ctx: &egui::Context) {
        if let Some(job) = self.background.as_ref().filter(|job| job.search.is_some()) {
            job.control.cancel();
        }
        if matches!(self.pending_job, Some(JobTask::Search { .. })) {
            self.pending_job = None;
        }
        self.pending_filter = None;
        self.search_state = None;
        self.applied_query = None;
        self.applied_expression = None;
        self.show_matches(false, ctx);
    }

    /// The edit validator can evaluate its prospective decoded row directly.
    /// Undo and redo may concern an off-screen row, so read it independently
    /// using the new revision, even if the last delta entry just disappeared.
    pub(super) fn change_history(&mut self, redo: bool, ctx: &egui::Context) {
        if self.foreground.is_some() || self.closing {
            return;
        }
        let changed = if redo {
            self.delta.redo()
        } else {
            self.delta.undo()
        };
        if !changed {
            return;
        }
        if self
            .cell
            .target
            .is_some_and(|t| self.delta.last_change() == Some((t.row, t.column)))
        {
            self.refresh_cell();
        }
        let (Some(filter), Some(source), Some((row, _))) = (
            self.active_filter(),
            self.active_table(),
            self.delta.last_change(),
        ) else {
            return;
        };
        let delta = self.delta.snapshot_row(row);
        let index = self.document.index.clone();
        if self.filter {
            self.page = None;
        }
        self.spawn_foreground(ctx, move |cancel| {
            source.validate()?;
            let mut reader = source.cursor();
            let offset = page::locate(&mut reader, &index, (0, 0), row, &cancel)?;
            let record = reader
                .read_at(offset)?
                .context("Строка больше не существует")?;
            let fields = source.fields_with_edits(row, record, &delta)?;
            let matched =
                filter.matches_record(source.as_ref(), record, &fields, !delta.is_empty())?;
            Ok(ForegroundResult::Rechecked(row, matched))
        });
    }

    /// Atomically patch the scanned prefix or register a future override.
    /// A saturated override queue falls back to one fresh snapshot scan.
    pub(super) fn revise_match(&mut self, row: u64, matched: bool, ctx: &egui::Context) {
        if self.search_revision == self.delta.revision() {
            return;
        }
        let Some(search) = &self.search_state else {
            return;
        };
        let result = {
            let mut state = search.lock().unwrap_or_else(|p| p.into_inner());
            state.revise(row, matched).map(|()| state.bitmap.count())
        };
        let count = match result {
            Ok(count) => count,
            Err(_) => {
                let filtered = self.filter;
                self.start_search(ctx);
                if !filtered {
                    self.filter = false;
                    self.request_page(ctx);
                }
                return;
            }
        };
        self.search_revision = self.delta.revision();
        self.notice = "Выборка обновлена с учётом правок.".into();
        if self.filter {
            if self.page_start >= count {
                let step = PAGE_ROWS as u64;
                self.page_start = count.saturating_sub(1) / step * step;
                self.jump = (self.page_start + 1).to_string();
            }
            self.page = None;
            self.request_page(ctx);
        }
    }
}
