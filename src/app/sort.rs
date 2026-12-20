//! Sort jobs use the same foreground preemption and cancellation as search.
//! Only the UI thread swaps complete views. Every result carries its exact
//! filter generation and edit revision, including live changes during a job.

use super::{ExeditorApp, JobTask, SharedIndex, Table, MUTED, PAGE_ROWS};
use anyhow::{ensure, Context, Result};
use eframe::egui::{self, RichText};
use exeditor::{
    csv::MAX_FIELDS,
    delta::DeltaSnapshot,
    jobs::{JobControl, JobProgress, SearchState},
    sort::{Comparison, Direction, Empty, Order, SortKey, SortOrigin, SortSpec, View, MAX_KEYS},
};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub(super) const LABEL: &str = "Сортировка";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    filter: Option<u64>,
    revision: u64,
}

struct Applied {
    stamp: Stamp,
    view: Arc<View>,
    reset: bool,
}

pub(super) struct SortTask {
    table: Arc<Table>,
    index: SharedIndex,
    spec: SortSpec,
    pages: bool,
    previous: Option<Arc<View>>,
    row: Option<u64>,
    stamp: Stamp,
    delta: DeltaSnapshot,
    filter: Option<Arc<Mutex<SearchState>>>,
    send: mpsc::Sender<Applied>,
}

impl SortTask {
    pub fn run(self, control: &JobControl, progress: &Mutex<JobProgress>) -> Result<()> {
        let reset = self.previous.is_none();
        let view = if let (Some(previous), Some(row)) = (&self.previous, self.row) {
            let matched = self.filter.as_ref().map(|state| {
                state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .bitmap
                    .get(row)
                    .unwrap_or(false)
            });
            previous.revise(&self.table, &self.index, row, &self.delta, matched, control)?
        } else {
            let order = match self.previous {
                Some(previous) => previous.order().clone(),
                None => Order::prepare(
                    &self.table,
                    &self.index,
                    self.spec,
                    self.pages,
                    control,
                    progress,
                )?,
            };
            View::project(
                order,
                &self.table,
                &self.index,
                &self.delta,
                self.filter.as_deref(),
                control,
            )?
        };
        control.checkpoint(0)?;
        self.send
            .send(Applied {
                stamp: self.stamp,
                view,
                reset,
            })
            .map_err(|_| anyhow::anyhow!("Таблица уже закрыта"))
    }
}

#[derive(Default)]
pub(super) struct SortPanel {
    keys: Vec<SortKey>,
    pages: bool,
    active: Option<Applied>,
    pub epoch: u64,
    receiver: Option<mpsc::Receiver<Applied>>,
}

impl SortPanel {
    pub fn view(&self) -> Option<&Arc<View>> {
        self.active.as_ref().map(|a| &a.view)
    }

    pub fn clear(&mut self) {
        self.active = None;
        self.receiver = None;
    }
}

impl ExeditorApp {
    fn sort_stamp(&self) -> Stamp {
        Stamp {
            filter: self.filter.then_some(self.sort.epoch),
            revision: self.delta.revision(),
        }
    }

    pub(super) fn sort_stale(&self) -> bool {
        self.sort
            .active
            .as_ref()
            .is_some_and(|a| a.stamp != self.sort_stamp())
    }

    fn enqueue_sort(&mut self, fresh: bool) -> Result<()> {
        let table = self.active_table().context("Нет таблицы")?;
        let stamp = self.sort_stamp();
        let filter = if self.filter {
            let state = self.search_state.clone().context("Нет фильтра")?;
            {
                let state = state.lock().unwrap_or_else(|e| e.into_inner());
                ensure!(
                    state.progress.done
                        && state.progress.error.is_none()
                        && self.search_revision == stamp.revision,
                    "Для сортировки завершите поиск или снимите фильтр"
                );
            }
            Some(state)
        } else {
            None
        };
        let previous = if fresh {
            None
        } else {
            self.sort.active.as_ref()
        };
        let row = previous.and_then(|old| {
            if old.stamp.filter == stamp.filter
                && stamp.revision == old.stamp.revision.wrapping_add(1)
            {
                self.delta.last_change().map(|(row, _)| row)
            } else {
                None
            }
        });
        let delta = match row {
            Some(row) => self.delta.snapshot_row(row),
            None => self.delta.snapshot(),
        };
        let (send, receive) = mpsc::channel();
        let task = SortTask {
            table,
            index: self.document.index.clone(),
            spec: SortSpec {
                keys: self.sort.keys.clone(),
                header: self.document.header,
            },
            pages: self.sort.pages,
            previous: previous.map(|a| a.view.clone()),
            row,
            stamp,
            delta,
            filter,
            send,
        };
        self.sort.receiver = Some(receive);
        self.queue_job(JobTask::Sort(Box::new(task)));
        Ok(())
    }

    /// Coalesce changes while search, export or the edit validator is running.
    pub(super) fn sync_sort(&mut self, ctx: &egui::Context) {
        if !self.sort_stale() || self.closing {
            return;
        }
        self.page = None;
        if self.foreground.is_some() || self.background.is_some() || self.pending_job.is_some() {
            return;
        }
        if let Err(error) = self.enqueue_sort(false) {
            self.sort.clear();
            self.error = Some(format!("Восстановлен исходный порядок. {error}"));
            self.request_page(ctx);
        }
    }

    pub(super) fn finish_sort(&mut self, ok: bool, elapsed: Duration, ctx: &egui::Context) {
        let Some(receiver) = self.sort.receiver.take() else {
            return;
        };
        if !ok {
            if self.sort_stale() && self.pending_job.is_none() {
                self.sort.clear();
                self.page = None;
                self.request_page(ctx);
            }
            return;
        }
        let Ok(applied) = receiver.try_recv() else {
            return;
        };
        let count = applied.view.len();
        let order = applied.view.order();
        let note = self
            .stats
            .record_sort_origin(order.origin(), order.on_ssd(), order.has_pages());
        let dur_s = super::stats::fmt_duration_sec(elapsed);
        self.stats.record(
            super::stats::OpKind::Sort,
            elapsed,
            Some(count),
            note.clone(),
        );
        self.notice = format!("Сортировка завершена ({note}) за {dur_s}");
        if applied.reset {
            self.page_start = 0;
        } else if self.page_start >= count {
            let step = PAGE_ROWS as u64;
            self.page_start = count.saturating_sub(1) / step * step;
        }
        self.jump = (self.page_start + 1).to_string();
        self.grid.top = self.page_start;
        self.sort.active = Some(applied);
        self.page = None;
        self.request_page(ctx);
    }

    pub(super) fn sort_idle(&self) -> bool {
        self.background.is_none()
            && self.pending_job.is_none()
            && self.foreground.is_none()
            && self.editor.is_none()
            && self.discard.is_none()
            && !self.closing
    }

    pub(super) fn can_sort(&self) -> bool {
        self.sort_idle()
            && self.document.source.is_some()
            && !self
                .document
                .index
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .needs_index_job()
    }

    /// Active column for 1-click toolbar sorting: highlighted column, else active cell's column.
    pub(super) fn sort_target_col(&self) -> Option<usize> {
        self.grid
            .selected_col
            .or_else(|| self.cell.target.map(|t| t.column))
    }

    pub(super) fn quick_sort(
        &mut self,
        column: usize,
        comparison: Comparison,
        direction: Direction,
        ctx: &egui::Context,
    ) {
        if self.can_sort() {
            self.sort.keys = vec![SortKey {
                column,
                comparison,
                direction,
                ..SortKey::default()
            }];
            match self.enqueue_sort(true) {
                Ok(()) => self.start_pending_job(ctx),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    pub(super) fn reset_order(&mut self, ctx: &egui::Context) {
        if self.sort.view().is_some() && self.sort_idle() {
            self.sort.clear();
            self.page = None;
            self.page_start = 0;
            self.grid.top = 0;
            self.jump = "1".into();
            self.request_page(ctx);
        }
    }

    pub(super) fn sort_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(
            RichText::new("Выберите порядок столбцов для сортировки. При равенстве значений сохраняется исходный порядок строк.")
                .small()
                .color(MUTED),
        );
        ui.add_space(6.0);
        if self.sort.keys.is_empty() {
            let col = self.sort_target_col().unwrap_or(0);
            self.sort.keys.push(SortKey {
                column: col,
                ..SortKey::default()
            });
        }
        let multiple = self.sort.keys.len() > 1;
        let mut remove = None;
        for (i, key) in self.sort.keys.iter_mut().enumerate() {
            ui.push_id(("sort-rule", i), |ui| {
                egui::Frame::new()
                    .fill(super::theme::SURFACE)
                    .stroke((1.0, super::theme::BORDER))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.strong(if i == 0 {
                                "Сначала по столбцу"
                            } else {
                                "Затем по столбцу"
                            });
                            let mut number = key.column + 1;
                            ui.add(egui::DragValue::new(&mut number).range(1..=MAX_FIELDS));
                            key.column = number - 1;
                            if multiple
                                && ui
                                    .small_button("×")
                                    .on_hover_text("Убрать правило")
                                    .clicked()
                            {
                                remove = Some(i);
                            }
                        });
                        if let Some(name) = self.headings.get(key.column).filter(|s| !s.is_empty())
                        {
                            ui.label(RichText::new(name).small().color(MUTED));
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.selectable_value(
                                &mut key.direction,
                                Direction::Asc,
                                "По возрастанию",
                            );
                            ui.selectable_value(&mut key.direction, Direction::Desc, "По убыванию");
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Сравнивать как:");
                            ui.selectable_value(&mut key.comparison, Comparison::Text, "Текст");
                            ui.selectable_value(&mut key.comparison, Comparison::Number, "Число");
                            ui.selectable_value(&mut key.comparison, Comparison::Length, "Длина");
                        });
                        ui.add_enabled(
                            key.comparison != Comparison::Length,
                            egui::Checkbox::new(&mut key.ignore_case, "Без учёта регистра"),
                        );
                        ui.horizontal(|ui| {
                            ui.label("Пустые значения:");
                            ui.selectable_value(&mut key.empty, Empty::First, "В начале");
                            ui.selectable_value(&mut key.empty, Empty::Last, "В конце");
                        });
                    });
                ui.add_space(3.0);
            });
        }
        if let Some(i) = remove {
            self.sort.keys.remove(i);
        }
        if self.sort.keys.len() < MAX_KEYS && ui.button("+ Добавить столбец").clicked()
        {
            let column = (0..MAX_FIELDS)
                .find(|&col| self.sort.keys.iter().all(|k| k.column != col))
                .unwrap_or(0);
            self.sort.keys.push(SortKey {
                column,
                ..SortKey::default()
            });
        }
        ui.add_space(4.0);
        ui.checkbox(&mut self.sort.pages, "Ускорить прокрутку (копия на HDD)")
            .on_hover_text(
                "Дополнительная копия записей в порядке сортировки для быстрой прокрутки и экспорта",
            );
        let ready = !self
            .document
            .index
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .needs_index_job();
        let idle = self.sort_idle();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(ready && idle, egui::Button::new("Сортировать"))
                .clicked()
            {
                match self.enqueue_sort(true) {
                    Ok(()) => self.start_pending_job(ctx),
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            if self.sort.view().is_some()
                && ui
                    .add_enabled(idle, egui::Button::new("Сбросить сортировку"))
                    .clicked()
            {
                self.reset_order(ctx);
            }
        });
        if !ready {
            ui.weak("Подождите, пока завершится индексация файла");
        }
        if let Some(view) = self.sort.view() {
            let order = view.order();
            let origin = match order.origin() {
                SortOrigin::Dictionary => "Словарь",
                SortOrigin::External => "Внешнее слияние",
                SortOrigin::Saved => "Сохранённый порядок",
            };
            let storage = if order.on_ssd() { "SSD" } else { "HDD" };
            let pages = if order.has_pages() {
                " · страницы HDD"
            } else {
                ""
            };
            ui.weak(format!("{origin} · {storage}{pages}"));
            let cols = order
                .spec()
                .keys
                .iter()
                .map(|key| {
                    let dir = if key.direction == Direction::Asc {
                        "возр."
                    } else {
                        "убыв."
                    };
                    let mode = match key.comparison {
                        Comparison::Text => "",
                        Comparison::Number => " числ.,",
                        Comparison::Length => " дл.,",
                    };
                    format!("{} ({mode} {dir})", key.column + 1).replace("( ", "(")
                })
                .collect::<Vec<_>>()
                .join(", ");
            ui.label(format!("Активный порядок: столбцы {cols}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exeditor::filter::{CompiledFilter, Condition, Operator};
    use exeditor::jobs::IoMode;
    use std::fs;
    use std::time::{Duration, Instant};

    fn idle(app: &mut ExeditorApp, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll(ctx);
            if app.foreground.is_none() && app.background.is_none() && app.pending_job.is_none() {
                assert!(app.error.is_none(), "{:?}", app.error);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "sorting or page worker did not finish"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn filtered_sorted_grid_revises_membership_and_clamps_the_last_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grid.csv");
        let data = (0..130)
            .map(|row| {
                format!(
                    "{},{}\n",
                    129 - row,
                    if row == 129 { "hidden" } else { "keep" }
                )
            })
            .collect::<String>();
        fs::write(&path, data).unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.mode = IoMode::Fast;
        app.header = false;
        app.open_now(Some(path), &ctx);
        idle(&mut app, &ctx);
        app.applied_expression = Some(
            CompiledFilter::compile(vec![vec![Condition {
                columns: vec![1],
                operator: Operator::Equals,
                value: "keep".into(),
                case_sensitive: true,
            }]])
            .unwrap(),
        );
        app.start_search(&ctx);
        idle(&mut app, &ctx);
        app.sort.keys = vec![SortKey {
            comparison: Comparison::Number,
            ..Default::default()
        }];
        app.sort.pages = true;
        app.enqueue_sort(true).unwrap();
        idle(&mut app, &ctx);
        let base = app.sort.view().unwrap().order().clone();
        assert_eq!(app.available_rows(), 129);
        assert_eq!(app.page.as_ref().unwrap().rows[0].number, 128);
        app.page_start = 128;
        app.request_page(&ctx);
        idle(&mut app, &ctx);
        assert_eq!(app.page.as_ref().unwrap().rows[0].number, 0);

        app.delta.set(0, 1, "keep", "hidden".into()).unwrap();
        app.revise_match(0, false, &ctx);
        idle(&mut app, &ctx);
        assert_eq!(app.page_start, 0);
        assert_eq!(app.available_rows(), 128);
        assert!(app
            .page
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .map(|r| r.number)
            .eq((1..=128).rev()));
        app.delta.set(129, 1, "hidden", "keep".into()).unwrap();
        app.revise_match(129, true, &ctx);
        idle(&mut app, &ctx);
        assert_eq!(app.page.as_ref().unwrap().rows[0].number, 129);
        app.change_history(false, &ctx);
        idle(&mut app, &ctx);
        assert_eq!(app.page.as_ref().unwrap().rows[0].number, 128);
        app.change_history(true, &ctx);
        idle(&mut app, &ctx);
        assert_eq!(app.available_rows(), 129);
        assert_eq!(app.page.as_ref().unwrap().rows[0].number, 129);
        assert!(Arc::ptr_eq(app.sort.view().unwrap().order(), &base));

        app.filter = false;
        app.request_page(&ctx);
        idle(&mut app, &ctx);
        assert_eq!(app.available_rows(), 130);
        app.filter = true;
        app.request_page(&ctx);
        idle(&mut app, &ctx);
        assert_eq!(app.available_rows(), 129);
        assert!(Arc::ptr_eq(app.sort.view().unwrap().order(), &base));
    }
}
