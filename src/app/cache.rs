//! Desktop disk policy and one preemptible, low-priority table builder.
//! No filesystem calls or waits for unfinished threads on the UI thread.

use super::{bytes, ExeditorApp, ForegroundResult, JobControl, MUTED};
use anyhow::Result;
use eframe::egui::{self, RichText};
use exeditor::{
    cache::{self, Accelerator, BuildOutcome, BuildProgress, DiskPolicy, IoScheduler},
    filter::CompiledFilter,
    storage::CsvOptions,
};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{atomic::Ordering, Arc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

const MIB: u64 = 1024 * 1024;

/// Snapshot the chosen folders at open time, just like encoding and dialect.
pub(super) struct OpenSettings {
    pub csv: CsvOptions,
    pub policy: DiskPolicy,
}

impl From<CsvOptions> for OpenSettings {
    fn from(csv: CsvOptions) -> Self {
        Self {
            csv,
            policy: DiskPolicy::default(),
        }
    }
}

struct Running {
    handle: JoinHandle<Result<BuildOutcome>>,
    control: Arc<JobControl>,
    progress: Arc<BuildProgress>,
    rows: u64,
    hot: bool,
    target: Option<Accelerator>,
    started: Instant,
}

fn label(target: Option<Accelerator>) -> String {
    match target {
        None => "Колонки и поиск".into(),
        Some(Accelerator::Rows) => "Записи".into(),
        Some(Accelerator::Record) => "Триграммы записей".into(),
        Some(Accelerator::Column(i)) => format!("Триграммы · столбец {}", i + 1),
    }
}

#[derive(Default)]
pub(super) struct CachePanel {
    pub scheduler: IoScheduler,
    policy: DiskPolicy,
    hdd: String,
    ssd: String,
    running: Option<Running>,
    requested: bool,
    label: String,
    retry: bool,
    failed: Option<Accelerator>,
    queue: VecDeque<Accelerator>,
    seen: HashSet<Accelerator>,
    ready: HashSet<Accelerator>,
    summary_ready: bool,
}

impl CachePanel {
    pub fn options(&self, csv: CsvOptions) -> OpenSettings {
        let path = |value: &str| (!value.trim().is_empty()).then(|| PathBuf::from(value.trim()));
        OpenSettings {
            csv,
            policy: DiskPolicy {
                hdd: path(&self.hdd),
                ssd: path(&self.ssd),
                ..self.policy.clone()
            },
        }
    }

    pub fn active(&self) -> bool {
        self.running.is_some()
    }

    pub fn set_mode(&self, mode: exeditor::jobs::IoMode) {
        if let Some(task) = &self.running {
            task.control.set_mode(mode);
        }
    }

    pub fn has_summary(&self) -> bool {
        self.summary_ready
    }

    pub fn has_rows(&self) -> bool {
        self.ready.contains(&Accelerator::Rows)
    }

    pub fn trigram_count(&self) -> usize {
        self.ready
            .iter()
            .filter(|t| **t != Accelerator::Rows)
            .count()
    }

    fn enqueue(&mut self, target: Accelerator) {
        if !self.ready.contains(&target)
            && !self.queue.contains(&target)
            && !self
                .running
                .as_ref()
                .is_some_and(|task| !task.control.is_cancelled() && task.target == Some(target))
        {
            self.queue.push_back(target);
        }
    }

    pub fn request_rows(&mut self) {
        self.enqueue(Accelerator::Rows);
    }

    /// The first record query requests rows. The second useful literal in
    /// the same scope makes its inverted list worth building.
    pub fn observe(&mut self, query: &CompiledFilter) {
        for target in cache::targets(query) {
            if target == Accelerator::Rows || !self.seen.insert(target) {
                self.enqueue(target);
            }
        }
    }

    pub fn cancel(&mut self) {
        self.requested = false;
        self.queue.clear();
        self.ready.clear();
        self.seen.clear();
        self.failed = None;
        self.summary_ready = false;
        if let Some(task) = &self.running {
            task.control.cancel();
        }
    }

    pub fn switch(&mut self) {
        self.cancel();
        self.label.clear();
        self.retry = false;
        self.requested = true;
    }

    pub fn set_folder(&mut self, hot: bool, path: PathBuf) {
        let field = if hot { &mut self.ssd } else { &mut self.hdd };
        *field = path.to_string_lossy().into_owned();
    }

    pub fn set_profile_settings(
        &mut self,
        hdd: String,
        ssd: String,
        file_quota_mib: u64,
        total_quota_mib: u64,
    ) {
        self.hdd = hdd;
        self.ssd = ssd;
        self.policy.file_quota = file_quota_mib.min(1_048_576) * MIB;
        self.policy.total_quota = total_quota_mib.min(1_048_576) * MIB;
    }

    pub fn profile_settings(&self) -> (String, String, u64, u64) {
        (
            self.hdd.clone(),
            self.ssd.clone(),
            self.policy.file_quota / MIB,
            self.policy.total_quota / MIB,
        )
    }

    /// Return the requested folder tier. Native folder selection runs in the
    /// usual foreground worker so the UI stays responsive.
    pub fn settings(&mut self, ui: &mut egui::Ui) -> Option<bool> {
        ui.separator();
        ui.strong("Кеш при следующем открытии");
        let mut pick = None;
        egui::Grid::new("disk_policy")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                for (hot, name, field, hint) in [
                    (false, "HDD", &mut self.hdd, "Рядом с файлом"),
                    (true, "SSD", &mut self.ssd, "Отключён"),
                ] {
                    ui.label(name);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(field)
                                .hint_text(hint)
                                .desired_width(220.0),
                        );
                        if ui.button("Выбрать…").clicked() {
                            pick = Some(hot);
                        }
                        if ui
                            .add_enabled(!field.is_empty(), egui::Button::new("Сброс"))
                            .on_hover_text(if hot {
                                "Отключить SSD-ускорение"
                            } else {
                                "Хранить кеш рядом с исходным файлом"
                            })
                            .clicked()
                        {
                            field.clear();
                        }
                    });
                    ui.end_row();
                }
                for (label, quota) in [
                    ("SSD на файл", &mut self.policy.file_quota),
                    ("SSD всего", &mut self.policy.total_quota),
                ] {
                    let mut value = *quota / MIB;
                    ui.label(label);
                    if ui
                        .add(
                            egui::DragValue::new(&mut value)
                                .range(0..=1_048_576)
                                .suffix(" МиБ"),
                        )
                        .changed()
                    {
                        *quota = value * MIB;
                    }
                    ui.end_row();
                }
            });
        ui.weak(
            "SSD хранит карты, сводки, маски и порядок строк. Пустой путь или нулевая квота отключают SSD.",
        );
        pick
    }

    pub fn progress(&self) -> Option<(String, f32)> {
        let task = self.running.as_ref()?;
        let rows = task.progress.rows.load(Ordering::Relaxed);
        Some((label(task.target), rows as f32 / task.rows.max(1) as f32))
    }

    pub fn status(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        ui.label(RichText::new("КЕШ И ПОИСК").small().strong().color(MUTED));
        if let Some(task) = &self.running {
            let rows = task.progress.rows.load(Ordering::Relaxed);
            let written = task.progress.written.load(Ordering::Relaxed);
            let name = label(task.target);
            let label = if task.control.is_cancelled() {
                "Остановка"
            } else if self.scheduler.busy() {
                "Ожидание диска"
            } else {
                name.as_str()
            };
            ui.add(
                egui::ProgressBar::new(rows as f32 / task.rows.max(1) as f32)
                    .text(format!("{label} · {}", bytes(written))),
            );
            if ui.small_button("Остановить кеширование").clicked() {
                task.control.cancel();
                self.queue.clear();
            }
        } else if self.requested || !self.queue.is_empty() {
            ui.weak("Ожидание индекса и свободного диска");
        } else {
            ui.label(&self.label);
            if self.retry && ui.small_button("Повторить").clicked() {
                self.retry = false;
                if let Some(target) = self.failed.take() {
                    self.enqueue(target);
                } else {
                    self.requested = true;
                }
            }
        }
        let rows = self.ready.contains(&Accelerator::Rows);
        let count = self.ready.len() - usize::from(rows);
        if self.summary_ready || rows || count != 0 {
            ui.weak(format!(
                "{} · {} · триграммных индексов {}",
                if self.summary_ready {
                    "Поиск готов"
                } else {
                    "Без сводок"
                },
                if rows {
                    "записи готовы"
                } else {
                    "исходник"
                },
                count,
            ));
        }
        ui.weak(format!(
            "Резерв движка · {}",
            bytes(self.policy.budget.used() as u64)
        ));
    }
}

impl ExeditorApp {
    /// Start only after navigation has been validated. A table switch cancels
    /// the previous writer and discards its eventual completion message.
    pub(super) fn poll_cache(&mut self, ctx: &egui::Context) {
        if let Some(task) = &self.cache.running {
            task.control.set_mode(self.mode);
            if !task.handle.is_finished() {
                return;
            }
            let task = self.cache.running.take().unwrap();
            let elapsed = task.started.elapsed();
            let dur_s = super::stats::fmt_duration_sec(elapsed);
            let written = task.progress.written.load(Ordering::Relaxed);
            let done_rows = task.progress.rows.load(Ordering::Relaxed);
            let result = task.handle.join();
            if !self.cache.requested {
                self.cache.retry = true;
                self.cache.failed = task.target;
                self.cache.label = match result {
                    _ if task.control.is_cancelled() => {
                        self.stats.record(
                            super::stats::OpKind::Cache,
                            elapsed,
                            (done_rows > 0).then_some(done_rows),
                            format!("{} · отменено", label(task.target)),
                        );
                        "Остановлен".into()
                    }
                    Ok(Ok(outcome)) => {
                        self.cache.retry = false;
                        self.cache.failed = None;
                        if let Some(target) = task.target {
                            self.cache.ready.insert(target);
                        } else {
                            self.cache.summary_ready = outcome.summary_ready;
                        }
                        self.stats.record_cache_build(
                            task.target,
                            outcome.reused,
                            outcome.summary_ready,
                            written,
                        );
                        let state = if outcome.reused {
                            "Загружен"
                        } else {
                            "Создан"
                        };
                        let tier = if outcome.mirrored {
                            "HDD + SSD"
                        } else if task.hot {
                            "HDD · SSD недоступен или заполнен"
                        } else {
                            "HDD"
                        };
                        let title = label(task.target);
                        let msg = format!("{title} · {state} · {tier} · {dur_s}");
                        self.stats.record(
                            super::stats::OpKind::Cache,
                            elapsed,
                            (done_rows > 0).then_some(done_rows),
                            format!("{title} · {state} · {tier}"),
                        );
                        if self.background.is_none() {
                            self.notice = format!("Кеш «{title}» — {state} ({tier}) за {dur_s}");
                        }
                        msg
                    }
                    Ok(Err(error)) => {
                        self.stats.record(
                            super::stats::OpKind::Cache,
                            elapsed,
                            None,
                            format!("{} · ошибка", label(task.target)),
                        );
                        format!("Кеш недоступен · {error}")
                    }
                    Err(_) => {
                        self.stats.record(
                            super::stats::OpKind::Cache,
                            elapsed,
                            None,
                            format!("{} · сбой потока", label(task.target)),
                        );
                        "Ошибка потока кеша".into()
                    }
                };
            }
        }
        if (!self.cache.requested && self.cache.queue.is_empty())
            || self.closing
            || self.background.is_some()
            || self.pending_job.is_some()
            || self.foreground.is_some()
        {
            return;
        }
        let rows = {
            let index = self
                .document
                .index
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if !index.complete() || index.needs_index_job() {
                return;
            }
            index.rows()
        };
        let Some(table) = self.active_table() else {
            return;
        };
        let hot = self
            .document
            .source
            .as_ref()
            .is_some_and(|file| file.policy().ssd.is_some());
        let control = Arc::new(JobControl::new(self.mode));
        let progress = Arc::<BuildProgress>::default();
        let worker_control = control.clone();
        let worker_progress = progress.clone();
        let scheduler = self.cache.scheduler.clone();
        let context = ctx.clone();
        let target = if self.cache.requested {
            self.cache.requested = false;
            None
        } else {
            self.cache.queue.pop_front()
        };
        let handle = thread::spawn(move || {
            let result = match target {
                Some(object) => cache::prepare(
                    table,
                    rows,
                    object,
                    &scheduler,
                    &worker_control,
                    &worker_progress,
                ),
                None => cache::build(table, rows, &scheduler, &worker_control, &worker_progress),
            };
            context.request_repaint();
            result
        });
        self.cache.running = Some(Running {
            handle,
            control,
            progress,
            rows,
            hot: hot && target.is_none(),
            target,
            started: Instant::now(),
        });
    }

    pub(super) fn pick_cache_folder(&mut self, ctx: &egui::Context, hot: bool) {
        self.spawn_foreground(ctx, move |_| {
            let path = rfd::FileDialog::new().pick_folder();
            Ok(ForegroundResult::CacheFolder(hot, path))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exeditor::filter::{Condition, Operator};
    use exeditor::jobs::IoMode;
    use std::fs;
    use std::time::{Duration, Instant};

    fn finish(app: &mut ExeditorApp, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            app.poll(ctx);
            app.poll_cache(ctx);
            if app.foreground.is_none()
                && app.background.is_none()
                && app.pending_job.is_none()
                && !app.cache.active()
                && !app.cache.requested
                && app.cache.queue.is_empty()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "application cache worker did not finish"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn second_use_builds_hdd_trigrams_and_short_queries_do_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("query.csv");
        fs::write(&path, b"prefix,value\nshort,else\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
        app.mode = IoMode::Fast;
        app.request_open(Some(path), &ctx);
        finish(&mut app, &ctx);
        let query = |op, cols, value: &str| {
            CompiledFilter::compile(vec![vec![Condition {
                columns: cols,
                operator: op,
                value: value.into(),
                case_sensitive: true,
            }]])
            .unwrap()
        };
        app.applied_expression = Some(query(Operator::Contains, vec![0], "pr"));
        app.start_search(&ctx);
        finish(&mut app, &ctx);
        assert!(app.cache.seen.is_empty());
        app.applied_expression = Some(query(Operator::Contains, vec![0], "prefix"));
        app.start_search(&ctx);
        finish(&mut app, &ctx);
        assert!(app.cache.seen.contains(&Accelerator::Column(0)));
        assert!(!app.cache.ready.contains(&Accelerator::Column(0)));
        app.start_search(&ctx);
        finish(&mut app, &ctx);
        assert!(app.cache.ready.contains(&Accelerator::Column(0)));

        app.applied_expression = Some(query(Operator::RecordContains, vec![], "prefix,value"));
        app.start_search(&ctx);
        finish(&mut app, &ctx);
        assert!(app.cache.ready.contains(&Accelerator::Rows));
        assert!(!app.cache.ready.contains(&Accelerator::Record));
        app.start_search(&ctx);
        finish(&mut app, &ctx);
        assert!(app.cache.ready.contains(&Accelerator::Record));
        assert!(app.error.is_none(), "{:?}", app.error);
        app.cache.switch();
        assert!(app.cache.seen.is_empty() && app.cache.ready.is_empty());
    }
}
