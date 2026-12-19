//! Desktop disk policy and one preemptible, low-priority table builder.
//! No filesystem calls or waits for unfinished threads on the UI thread.

use super::{bytes, ExeditorApp, ForegroundResult, JobControl, MUTED};
use anyhow::Result;
use eframe::egui::{self, RichText};
use exeditor::{
    cache::{self, BuildOutcome, BuildProgress, DiskPolicy, IoScheduler},
    storage::CsvOptions,
};
use std::path::PathBuf;
use std::sync::{atomic::Ordering, Arc};
use std::thread::{self, JoinHandle};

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

    pub fn cancel(&mut self) {
        self.requested = false;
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

    /// Return the requested folder tier. Native folder selection runs in the
    /// usual foreground worker so the UI stays responsive.
    pub fn settings(&mut self, ui: &mut egui::Ui) -> Option<bool> {
        ui.separator();
        ui.strong("Кеш при следующем открытии");
        let mut pick = None;
        egui::Grid::new("disk_policy")
            .num_columns(3)
            .show(ui, |ui| {
                for (hot, name, field, hint) in [
                    (false, "HDD", &mut self.hdd, "Рядом с файлом"),
                    (true, "SSD", &mut self.ssd, "Отключён"),
                ] {
                    ui.label(name);
                    ui.add(
                        egui::TextEdit::singleline(field)
                            .hint_text(hint)
                            .desired_width(255.0),
                    );
                    if ui.button("Выбрать…").clicked() {
                        pick = Some(hot);
                    }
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
            "SSD хранит карты и маски. Очистите путь или задайте нулевую квоту для отключения.",
        );
        pick
    }

    pub fn status(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        ui.label(
            RichText::new("ПОКОЛОНОЧНЫЙ КЕШ")
                .small()
                .strong()
                .color(MUTED),
        );
        if let Some(task) = &self.running {
            let rows = task.progress.rows.load(Ordering::Relaxed);
            let written = task.progress.written.load(Ordering::Relaxed);
            let label = if task.control.is_cancelled() {
                "Остановка"
            } else if self.scheduler.busy() {
                "Ожидание диска"
            } else {
                "Подготовка"
            };
            ui.add(
                egui::ProgressBar::new(rows as f32 / task.rows.max(1) as f32)
                    .text(format!("{label} · {}", bytes(written))),
            );
            if ui.small_button("Остановить кеширование").clicked() {
                task.control.cancel();
            }
        } else if self.requested {
            ui.weak("Ожидание индекса и свободного диска");
        } else {
            ui.label(&self.label);
            if self.retry && ui.small_button("Повторить").clicked() {
                self.switch();
            }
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
            let result = task.handle.join();
            if !self.cache.requested {
                self.cache.retry = true;
                self.cache.label = match result {
                    _ if task.control.is_cancelled() => "Остановлен".into(),
                    Ok(Ok(outcome)) => {
                        self.cache.retry = false;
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
                        format!("{state} · {tier}")
                    }
                    Ok(Err(error)) => format!("Кеш недоступен · {error}"),
                    Err(_) => "Ошибка потока кеша".into(),
                };
            }
        }
        if !self.cache.requested
            || self.closing
            || self.background.is_some()
            || self.pending_job.is_some()
            || self.foreground.is_some()
        {
            return;
        }
        let rows = {
            let index = self.index.read().unwrap_or_else(|e| e.into_inner());
            if !index.complete() || index.needs_index_job() {
                return;
            }
            index.rows()
        };
        let Some(table) = self.active_table() else {
            return;
        };
        let hot = self
            .source
            .as_ref()
            .is_some_and(|file| file.policy().ssd.is_some());
        let control = Arc::new(JobControl::new(self.mode));
        let progress = Arc::<BuildProgress>::default();
        let worker_control = control.clone();
        let worker_progress = progress.clone();
        let scheduler = self.cache.scheduler.clone();
        let context = ctx.clone();
        self.cache.requested = false;
        let handle = thread::spawn(move || {
            let result = cache::build(table, rows, &scheduler, &worker_control, &worker_progress);
            context.request_repaint();
            result
        });
        self.cache.running = Some(Running {
            handle,
            control,
            progress,
            rows,
            hot,
        });
    }

    pub(super) fn pick_cache_folder(&mut self, ctx: &egui::Context, hot: bool) {
        self.spawn_foreground(ctx, move |_| {
            let path = rfd::FileDialog::new().pick_folder();
            Ok(ForegroundResult::CacheFolder(hot, path))
        });
    }
}
