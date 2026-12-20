//! Unified «Настройки» window synchronized with `UserProfile` and `CachePanel`.
//! Disk usage scans and safe cache cleanup run off the UI thread and touch
//! strictly `.exeditor` / `.exeditor-hot-v1` directories (never CSV/SQL files).

use super::columns::DEFAULT_WIDTH;
use super::profile::{RowDensity, MAX_PREVIEW_LIMIT};
use super::{bytes, theme, ExeditorApp};
use eframe::egui::{self, Align, RichText};
use exeditor::{
    budget::{BASE_BYTES, PEAK_BYTES},
    jobs::IoMode,
    storage::{CsvDialect, Encoding},
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

const HDD_LEAF: &str = ".exeditor";
const SSD_LEAF: &str = ".exeditor-hot-v1";
const MIB: usize = 1024 * 1024;

struct CacheUsage {
    hdd_path: Option<PathBuf>,
    hdd_bytes: u64,
    ssd_path: Option<PathBuf>,
    ssd_bytes: u64,
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct SettingsState {
    confirm_clear: bool,
    auto_scanned: bool,
    usage: Option<CacheUsage>,
    size_rx: Option<mpsc::Receiver<CacheUsage>>,
    clear_rx: Option<mpsc::Receiver<Result<u64, String>>>,
    note: Option<String>,
}

fn dir_size(path: &Path, depth: usize) -> Result<u64, String> {
    if depth >= 12 {
        return Err("Слишком глубокий каталог кеша".into());
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if !meta.file_type().is_dir() {
        return Ok(0);
    }
    let mut total = 0u64;
    let entries = fs::read_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", path.display()))?;
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        if kind.is_dir() {
            total = total.saturating_add(dir_size(&entry.path(), depth + 1)?);
        } else if kind.is_file() {
            let len = entry
                .metadata()
                .map_err(|e| format!("{}: {e}", entry.path().display()))?
                .len();
            total = total.saturating_add(len);
        }
    }
    Ok(total)
}

fn safe_clear_dir(path: &Path, expected_leaf: &str) -> Result<u64, String> {
    if path.file_name().and_then(|n| n.to_str()) != Some(expected_leaf) {
        return Err(format!(
            "Отказ: каталог «{}» не является «{expected_leaf}»",
            path.display()
        ));
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if !meta.file_type().is_dir() {
        return Err(format!(
            "Отказ: «{}» не является обычным каталогом",
            path.display()
        ));
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if canonical.file_name().and_then(|n| n.to_str()) != Some(expected_leaf) {
        return Err(format!(
            "Отказ: канонический путь «{}» не оканчивается на «{expected_leaf}»",
            canonical.display()
        ));
    }
    let size = dir_size(&canonical, 0)?;
    fs::remove_dir_all(&canonical).map_err(|e| format!("Не удалось очистить кеш: {e}"))?;
    Ok(size)
}

impl ExeditorApp {
    fn cache_roots(&self) -> (Option<PathBuf>, Option<PathBuf>) {
        let (hdd, ssd, _, _) = self.cache.profile_settings();
        let hdd_root = if !hdd.trim().is_empty() {
            Some(PathBuf::from(hdd.trim()).join(HDD_LEAF))
        } else {
            self.document
                .source
                .as_ref()
                .map(|s| s.path.with_file_name(HDD_LEAF))
        };
        let ssd_root = (!ssd.trim().is_empty()).then(|| PathBuf::from(ssd.trim()).join(SSD_LEAF));
        (hdd_root, ssd_root)
    }

    pub(super) fn set_io_mode(&mut self, mode: IoMode) {
        if self.mode == mode && self.profile.io_mode == mode {
            return;
        }
        self.mode = mode;
        self.profile.io_mode = mode;
        if let Some(job) = &self.background {
            job.control.set_mode(mode);
        }
        self.cache.set_mode(mode);
        self.save_active_profile();
    }

    pub(super) fn poll_settings(&mut self) {
        if let Some(rx) = &self.settings_ui.size_rx {
            match rx.try_recv() {
                Ok(usage) => {
                    self.settings_ui.usage = Some(usage);
                    self.settings_ui.size_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.settings_ui.size_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.settings_ui.clear_rx {
            match rx.try_recv() {
                Ok(Ok(freed)) => {
                    self.settings_ui.clear_rx = None;
                    self.settings_ui.note = Some(format!(
                        "Кеш очищен ({}). Исходные CSV/SQL не затронуты.",
                        bytes(freed)
                    ));
                    self.notice = format!("Кеш очищен ({})", bytes(freed));
                    self.start_cache_size_scan();
                }
                Ok(Err(error)) => {
                    self.settings_ui.clear_rx = None;
                    self.settings_ui.note = Some(error);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.settings_ui.clear_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn start_cache_size_scan(&mut self) {
        if self.settings_ui.size_rx.is_some() {
            return;
        }
        let (hdd_path, ssd_path) = self.cache_roots();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut error = None;
            let hdd_bytes = match &hdd_path {
                Some(p) => match dir_size(p, 0) {
                    Ok(n) => n,
                    Err(e) => {
                        error = Some(e);
                        0
                    }
                },
                None => 0,
            };
            let ssd_bytes = match &ssd_path {
                Some(p) => match dir_size(p, 0) {
                    Ok(n) => n,
                    Err(e) => {
                        if error.is_none() {
                            error = Some(e);
                        }
                        0
                    }
                },
                None => 0,
            };
            let _ = tx.send(CacheUsage {
                hdd_path,
                hdd_bytes,
                ssd_path,
                ssd_bytes,
                error,
            });
        });
        self.settings_ui.size_rx = Some(rx);
    }

    fn start_cache_clear(&mut self) {
        if self.settings_ui.clear_rx.is_some() {
            return;
        }
        let (hdd_path, ssd_path) = self.cache_roots();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut freed = 0u64;
            let result = (|| -> Result<u64, String> {
                if let Some(p) = &hdd_path {
                    freed = freed.saturating_add(safe_clear_dir(p, HDD_LEAF)?);
                }
                if let Some(p) = &ssd_path {
                    freed = freed.saturating_add(safe_clear_dir(p, SSD_LEAF)?);
                }
                Ok(freed)
            })();
            let _ = tx.send(result);
        });
        self.settings_ui.clear_rx = Some(rx);
        self.settings_ui.note = Some("Очистка кеша…".into());
    }

    pub(super) fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings {
            self.settings_ui.auto_scanned = false;
            self.settings_ui.confirm_clear = false;
            return;
        }
        if !self.settings_ui.auto_scanned {
            self.settings_ui.auto_scanned = true;
            self.start_cache_size_scan();
        }
        let mut open = true;
        let mut pick = None;
        let mut next_mode = self.mode;
        let mut refresh_size = false;
        let mut run_clear = false;
        let mut reset_cols = false;
        let mut clear_recents = false;
        let mut profile_changed = false;

        let can_clear = self.foreground.is_none()
            && self.background.is_none()
            && !self.cache.active()
            && self.editor.is_none()
            && self.settings_ui.clear_rx.is_none();
        let has_file = self.document.source.is_some();
        let (hdd_root, ssd_root) = self.cache_roots();
        let used_budget = self
            .document
            .source
            .as_ref()
            .map(|s| s.policy().budget.used());

        egui::Window::new("Настройки")
            .open(&mut open)
            .resizable(true)
            .collapsible(true)
            .default_width(540.0)
            .default_height(560.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // 1. Performance & IoMode
                    ui.label(
                        RichText::new("ПРОИЗВОДИТЕЛЬНОСТЬ И РЕЖИМ ДИСКА")
                            .small()
                            .strong()
                            .color(theme::MUTED),
                    );
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.radio_value(
                            &mut next_mode,
                            IoMode::Quiet,
                            "Бережно (8 МиБ/с) — минимальная нагрузка на HDD",
                        );
                        ui.radio_value(
                            &mut next_mode,
                            IoMode::Balanced,
                            "Баланс (40 МиБ/с для фонового кеша; поиск без задержки)",
                        );
                        ui.radio_value(
                            &mut next_mode,
                            IoMode::Fast,
                            "Максимальная скорость (без ограничения) — для SSD и памяти",
                        );
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Режим диска сразу применяется к текущим и новым задачам поиска, индексации и кеширования.",
                        )
                        .small()
                        .color(theme::MUTED),
                    );
                    ui.add_space(4.0);
                    egui::Grid::new("settings_perf_info")
                        .num_columns(2)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("Рабочие потоки").color(theme::MUTED));
                            ui.label("до 8 (авто в сканере CSV и поиске columns.pack)")
                                .on_hover_text(
                                    "Задано константой движка MAX_LANES = 8; runtime-переключение пока не поддерживается.",
                                );
                            ui.end_row();
                            ui.label(RichText::new("Бюджет движка").color(theme::MUTED));
                            let used_str = used_budget
                                .map(|u| format!(" · занято {} МиБ", u.div_ceil(MIB)))
                                .unwrap_or_default();
                            ui.label(format!(
                                "база {} МиБ, пик {} МиБ (1.375 ГиБ){used_str}",
                                BASE_BYTES / MIB,
                                PEAK_BYTES / MIB
                            ))
                            .on_hover_text(
                                "Константы допуска движка BASE_BYTES / PEAK_BYTES (не полная RAM процесса).",
                            );
                            ui.end_row();
                        });

                    ui.add_space(10.0);
                    theme::divider(ui);
                    ui.add_space(6.0);

                    // 2. Cache HDD/SSD and quotas (same CachePanel state as Welcome screen)
                    ui.label(
                        RichText::new("КЕШ HDD / SSD И КВОТЫ")
                            .small()
                            .strong()
                            .color(theme::MUTED),
                    );
                    let before_cache = self.cache.profile_settings();
                    ui.add_enabled_ui(self.foreground.is_none(), |ui| {
                        pick = self.cache.settings(ui);
                    });
                    if self.cache.profile_settings() != before_cache {
                        self.mark_profile_dirty();
                        profile_changed = true;
                        refresh_size = true;
                    }
                    ui.add_space(4.0);
                    if let Some(usage) = &self.settings_ui.usage {
                        let hdd_text = match &usage.hdd_path {
                            Some(p) => format!("HDD: {} ({})", bytes(usage.hdd_bytes), p.display()),
                            None => "HDD: укажите папку или откройте файл".into(),
                        };
                        let ssd_text = match &usage.ssd_path {
                            Some(p) => format!("SSD: {} ({})", bytes(usage.ssd_bytes), p.display()),
                            None => "SSD: отключён".into(),
                        };
                        ui.label(RichText::new(hdd_text).small().color(theme::TEXT));
                        ui.label(RichText::new(ssd_text).small().color(theme::TEXT));
                        if let Some(err) = &usage.error {
                            ui.label(RichText::new(err).small().color(theme::WARN_TEXT));
                        }
                    } else if self.settings_ui.size_rx.is_some() {
                        ui.label(
                            RichText::new("Подсчёт размера кеша…")
                                .small()
                                .color(theme::MUTED),
                        );
                    }
                    if let Some(note) = &self.settings_ui.note {
                        ui.label(RichText::new(note).small().color(theme::WARN_TEXT));
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                self.settings_ui.size_rx.is_none(),
                                egui::Button::new("Обновить размер"),
                            )
                            .clicked()
                        {
                            refresh_size = true;
                        }
                        let has_target = hdd_root.is_some() || ssd_root.is_some();
                        if !self.settings_ui.confirm_clear {
                            if ui
                                .add_enabled(
                                    can_clear && has_target,
                                    egui::Button::new("Очистить кеш…"),
                                )
                                .on_hover_text(
                                    "Удаляет только служебные папки .exeditor / .exeditor-hot-v1. Исходные CSV/SQL не затрагиваются.",
                                )
                                .clicked()
                            {
                                self.settings_ui.confirm_clear = true;
                            }
                        } else {
                            if ui
                                .add_enabled(can_clear, egui::Button::new("Удалить кеш"))
                                .clicked()
                            {
                                self.settings_ui.confirm_clear = false;
                                run_clear = true;
                            }
                            if ui.button("Отмена").clicked() {
                                self.settings_ui.confirm_clear = false;
                            }
                        }
                    });
                    if self.settings_ui.confirm_clear {
                        ui.label(
                            RichText::new(
                                "Будут удалены только папки .exeditor / .exeditor-hot-v1. Исходные CSV/SQL не трогаются.",
                            )
                            .small()
                            .color(theme::WARN_TEXT),
                        );
                    }

                    ui.add_space(10.0);
                    theme::divider(ui);
                    ui.add_space(6.0);

                    // 3. Default file opening settings
                    ui.label(
                        RichText::new("ОТКРЫТИЕ ФАЙЛОВ ПО УМОЛЧАНИЮ")
                            .small()
                            .strong()
                            .color(theme::MUTED),
                    );
                    ui.add_space(4.0);
                    egui::Grid::new("settings_open_defaults")
                        .num_columns(2)
                        .spacing([20.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Кодировка");
                            let enc_before = self.profile.default_encoding;
                            egui::ComboBox::from_id_salt("set_default_enc")
                                .width(150.0)
                                .selected_text(match self.profile.default_encoding {
                                    Encoding::Utf8 => "UTF-8",
                                    Encoding::Windows1251 => "Windows-1251",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.profile.default_encoding,
                                        Encoding::Utf8,
                                        "UTF-8",
                                    );
                                    ui.selectable_value(
                                        &mut self.profile.default_encoding,
                                        Encoding::Windows1251,
                                        "Windows-1251",
                                    );
                                });
                            if self.profile.default_encoding != enc_before {
                                if !has_file {
                                    self.encoding = self.profile.default_encoding;
                                }
                                profile_changed = true;
                            }
                            ui.end_row();

                            ui.label("Разделитель CSV");
                            let del_before = self.profile.default_delimiter;
                            egui::ComboBox::from_id_salt("set_default_delim")
                                .width(150.0)
                                .selected_text(match self.profile.default_delimiter {
                                    b';' => "Точка с запятой ;",
                                    b'\t' => "Табуляция \\t",
                                    b'|' => "Вертикальная черта |",
                                    _ => "Запятая ,",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.profile.default_delimiter,
                                        b',',
                                        "Запятая ,",
                                    );
                                    ui.selectable_value(
                                        &mut self.profile.default_delimiter,
                                        b';',
                                        "Точка с запятой ;",
                                    );
                                    ui.selectable_value(
                                        &mut self.profile.default_delimiter,
                                        b'\t',
                                        "Табуляция \\t",
                                    );
                                    ui.selectable_value(
                                        &mut self.profile.default_delimiter,
                                        b'|',
                                        "Вертикальная черта |",
                                    );
                                });
                            if self.profile.default_delimiter != del_before {
                                if !has_file {
                                    self.delimiter = self.profile.default_delimiter;
                                }
                                profile_changed = true;
                            }
                            ui.end_row();

                            ui.label("Лимит предпросмотра");
                            let mut limit = self.profile.default_preview_limit;
                            if ui
                                .add(
                                    egui::DragValue::new(&mut limit)
                                        .range(1..=MAX_PREVIEW_LIMIT)
                                        .suffix(" строк"),
                                )
                                .changed()
                            {
                                self.profile.default_preview_limit = limit;
                                if !has_file {
                                    self.preview_limit = limit;
                                }
                                profile_changed = true;
                            }
                            ui.end_row();
                        });

                    let mut ignore_quotes = self.profile.default_dialect == CsvDialect::Literal;
                    if ui
                        .checkbox(&mut ignore_quotes, "Игнорировать кавычки (для грязных CSV)")
                        .on_hover_text("Для файлов с непарными кавычками \" (например, 24\" или \"ООО\")")
                        .changed()
                    {
                        self.profile.default_dialect = if ignore_quotes {
                            CsvDialect::Literal
                        } else {
                            CsvDialect::Standard
                        };
                        if !has_file {
                            self.dialect = self.profile.default_dialect;
                        }
                        profile_changed = true;
                    }
                    let mut no_headers = !self.profile.default_header;
                    if ui
                        .checkbox(&mut no_headers, "Без заголовков (первая строка — данные)")
                        .changed()
                    {
                        self.profile.default_header = !no_headers;
                        if !has_file {
                            self.header = self.profile.default_header;
                        }
                        profile_changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut self.profile.skip_import_for_known,
                            "Для известных файлов сразу открывать таблицу (пропускать экран импорта)",
                        )
                        .on_hover_text(
                            "Выключено: открывается экран импорта с подставленными параметрами.\nВключено: файлы из недавнего списка открываются сразу с последними настройками.",
                        )
                        .changed()
                    {
                        profile_changed = true;
                    }
                    ui.add_space(4.0);
                    let recents_len = self.profile.recents.len();
                    if ui
                        .add_enabled(
                            recents_len > 0,
                            egui::Button::new(format!(
                                "Очистить список недавних файлов ({recents_len})"
                            )),
                        )
                        .clicked()
                    {
                        clear_recents = true;
                    }

                    ui.add_space(10.0);
                    theme::divider(ui);
                    ui.add_space(6.0);

                    // 4. Interface settings
                    ui.label(
                        RichText::new("ИНТЕРФЕЙС")
                            .small()
                            .strong()
                            .color(theme::MUTED),
                    );
                    ui.add_space(4.0);
                    if ui
                        .checkbox(&mut self.profile.show_cell_bar, "Показывать строку «Ячейка»")
                        .changed()
                    {
                        profile_changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("Плотность строк таблицы:");
                        for mode in [RowDensity::Compact, RowDensity::Normal, RowDensity::Large] {
                            if ui
                                .selectable_value(&mut self.profile.row_density, mode, mode.label())
                                .changed()
                            {
                                profile_changed = true;
                            }
                        }
                    });
                    ui.add_space(4.0);
                    if ui
                        .add_enabled(
                            has_file,
                            egui::Button::new("Сбросить ширину и скрытие столбцов текущего файла"),
                        )
                        .clicked()
                    {
                        reset_cols = true;
                    }
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "Не изменяйте и не обрезайте открытый файл другой программой. Редактор сохраняет изменения через экспорт в новый файл.",
                        )
                        .small()
                        .color(theme::MUTED),
                    );
                });
            });

        if next_mode != self.mode {
            self.set_io_mode(next_mode);
        }
        if let Some(hot) = pick {
            self.pick_cache_folder(ctx, hot);
        }
        if refresh_size {
            self.start_cache_size_scan();
        }
        if run_clear {
            self.start_cache_clear();
        }
        if clear_recents {
            self.profile.recents.clear();
            self.save_active_profile();
            self.notice = "Список недавних файлов очищен".into();
        }
        if reset_cols {
            for col in &mut self.grid.columns {
                col.width = DEFAULT_WIDTH;
                col.hidden = false;
                col.align = Align::Min;
            }
            self.extra_columns = true;
            self.sync_extra_columns();
            self.save_active_profile();
            self.notice = "Ширина, выравнивание и видимость столбцов сброшены".into();
        }
        if profile_changed {
            self.mark_profile_dirty();
        }
        self.settings = open;
        if !open && self.profile_dirty {
            self.save_active_profile();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_clear_dir_refuses_non_cache_names_and_preserves_source_csv() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("important.csv");
        fs::write(&csv_path, b"a,b\n1,2\n").unwrap();
        let cache_dir = dir.path().join(HDD_LEAF);
        fs::create_dir_all(cache_dir.join("key")).unwrap();
        fs::write(cache_dir.join("key").join("rows.nav"), vec![0u8; 64]).unwrap();

        assert!(safe_clear_dir(dir.path(), HDD_LEAF).is_err());
        assert!(csv_path.exists());
        assert_eq!(safe_clear_dir(&cache_dir, HDD_LEAF).unwrap(), 64);
        assert!(!cache_dir.exists());
        assert!(csv_path.exists());
    }
}
