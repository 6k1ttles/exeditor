//! Search lifecycle for the active table. The draft, applied predicate and
//! worker-owned result generation have deliberately separate lifetimes.

use super::{number, page, ExeditorApp, ForegroundResult, JobTask, ACCENT, MUTED, PAGE_ROWS};
use anyhow::Context;
use eframe::egui::{self, RichText};
use exeditor::{
    filter::{CompiledFilter, Operator},
    jobs::{SearchOrigin, SearchQuery, SearchState},
    records::{RecordCursor, RecordSource},
};
use std::sync::{atomic::Ordering, Arc, Mutex};

impl ExeditorApp {
    /// A quick substring and a compiled expression are mutually exclusive.
    /// Both exports and membership changes use the last successfully applied
    /// predicate even while the user is editing a different draft.
    pub(super) fn active_filter(&self) -> Option<CompiledFilter> {
        self.applied_expression
            .clone()
            .or_else(|| self.applied_query.clone().map(CompiledFilter::from))
    }

    pub(super) fn search_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(
            RichText::new("НАЙТИ И ОТФИЛЬТРОВАТЬ")
                .small()
                .strong()
                .color(MUTED),
        );
        ui.add_space(8.0);
        let enabled = self.foreground.as_ref().is_none_or(|task| task.page)
            && self.editor.is_none()
            && self.discard.is_none()
            && !self.closing
            && self
                .background
                .as_ref()
                .is_none_or(|job| job.label != "Экспорт")
            && !matches!(self.pending_job, Some(JobTask::Export { .. }));
        let apply = ui
            .add_enabled_ui(enabled, |ui| self.search.show(ui, ctx))
            .inner;
        if enabled && apply {
            match self.search.groups() {
                Ok(groups) => {
                    self.pending_filter = Some(groups);
                    if let Some(task) = &self.foreground {
                        task.cancel.store(true, Ordering::Relaxed);
                        self.pending_page = true;
                    } else {
                        self.prepare_search(ctx);
                    }
                }
                Err(error) => self.error = Some(format!("{error:#}")),
            }
        }
        let hint = if self.document_header && self.sort.view().is_some() {
            "Поиск включает заголовок CSV. В отсортированной сетке он закреплён отдельно."
        } else if self.document_header {
            "Пустой список столбцов — все ячейки. Поиск включает заголовок CSV."
        } else {
            "Пустой список столбцов — все ячейки активной таблицы."
        };
        ui.label(RichText::new(hint).small().color(MUTED));
        let Some(state) = &self.search_state else {
            return;
        };
        let (count, done, partial, origin) = {
            let state = state.lock().unwrap_or_else(|p| p.into_inner());
            (
                state.bitmap.count(),
                state.progress.done,
                state.progress.error.is_some(),
                state.origin,
            )
        };
        if self.search_revision != self.delta.revision() {
            ui.label("Проверяем изменённую строку…");
            return;
        }
        ui.add_space(6.0);
        if ui.checkbox(&mut self.filter, "Только совпадения").changed() {
            self.page_start = 0;
            self.jump = "1".into();
            self.request_page(ctx);
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(number(count))
                    .size(23.0)
                    .strong()
                    .color(ACCENT),
            );
            if ui
                .add_enabled(enabled, egui::Button::new("Сбросить"))
                .clicked()
            {
                self.clear_search(ctx);
            }
        });
        let status = if partial {
            "Поиск прерван. Показана проверенная часть."
        } else if done {
            "совпадений во всей таблице"
        } else {
            "совпадений · поиск продолжается"
        };
        let path = match origin {
            SearchOrigin::Source => "исходник",
            SearchOrigin::Columns => "колонки",
            SearchOrigin::Rows => "записи HDD",
            SearchOrigin::Mask => "маска HDD",
            SearchOrigin::HotMask => "маска SSD",
        };
        ui.label(
            RichText::new(format!("{status} · {path}"))
                .small()
                .color(MUTED),
        );
        if self.search.dirty {
            ui.weak("Сетка и экспорт используют предыдущий фильтр. Нажмите «Найти строки» для обновления.");
        }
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
        self.filter = true;
        self.page_start = 0;
        self.jump = "1".into();
        self.page = None;
        self.queue_job(JobTask::Search {
            source,
            index: self.index.clone(),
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
        self.filter = false;
        self.page_start = 0;
        self.jump = "1".into();
        self.request_page(ctx);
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
        let (Some(filter), Some(source), Some((row, _))) = (
            self.active_filter(),
            self.active_table(),
            self.delta.last_change(),
        ) else {
            return;
        };
        let delta = self.delta.snapshot_row(row);
        let index = self.index.clone();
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
