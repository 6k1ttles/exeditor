//! Shared commands for the main menu, toolbar, header menu and keyboard.
use super::{ExeditorApp, JobTask};
use eframe::egui::{self, Key};
use exeditor::{
    sort::{Comparison, Direction},
    storage::{CsvDialect, Encoding},
};

#[derive(Default)]
pub(super) struct Panels {
    pub conditions: bool,
    pub sort: bool,
    pub storage: bool,
    pub stats: bool,
    pub help: bool,
}

fn item(ui: &mut egui::Ui, enabled: bool, label: &str) -> bool {
    if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
        ui.close_menu();
        true
    } else {
        false
    }
}

impl ExeditorApp {
    pub(super) fn sort_buttons(&mut self, ui: &mut egui::Ui, column: Option<usize>, menu: bool) {
        let can_sort = self.can_sort();
        let loaded = self.document.source.is_some();
        let active_key = column.and_then(|col| {
            let view = self.sort.view()?;
            let keys = &view.order().spec().keys;
            (keys.len() == 1 && keys[0].column == col)
                .then_some((keys[0].comparison, keys[0].direction))
        });
        let ctx = ui.ctx().clone();
        let items = [
            (
                "A",
                "Z",
                false,
                "от А до Я  (A-Z)",
                "От А до Я (текст по возрастанию). Повторный клик сбрасывает.",
                Comparison::Text,
                Direction::Asc,
            ),
            (
                "Z",
                "A",
                false,
                "от Я до А  (Z-A)",
                "От Я до А (текст по убыванию). Повторный клик сбрасывает.",
                Comparison::Text,
                Direction::Desc,
            ),
            (
                "0",
                "9",
                false,
                "от меньшего к большему  (0-9)",
                "От меньшего к большему (числа по возрастанию). Повторный клик сбрасывает.",
                Comparison::Number,
                Direction::Asc,
            ),
            (
                "9",
                "0",
                false,
                "от большего к меньшему  (9-0)",
                "От большего к меньшему (числа по убыванию). Повторный клик сбрасывает.",
                Comparison::Number,
                Direction::Desc,
            ),
            (
                "Дл.",
                "",
                true,
                "от короткого к длинному  (Дл. возр.)",
                "От короткого к длинному (по длине текста в символах). Повторный клик сбрасывает.",
                Comparison::Length,
                Direction::Asc,
            ),
            (
                "Дл.",
                "",
                true,
                "от длинного к короткому  (Дл. убыв.)",
                "От длинного к короткому (по длине текста в символах). Повторный клик сбрасывает.",
                Comparison::Length,
                Direction::Desc,
            ),
        ];
        for (left, right, is_len, full_label, tip, comparison, direction) in items {
            let is_active = active_key == Some((comparison, direction));
            let clicked = if !menu {
                let w = if is_len { 44.0 } else { 42.0 };
                let (resp, rect, fg) =
                    super::theme::icon_button_rect(ui, egui::vec2(w, 23.0), loaded, is_active);
                let p = ui.painter();
                let font = egui::FontId::proportional(11.5);
                if is_len {
                    let up = direction == Direction::Asc;
                    p.text(
                        egui::pos2(rect.left() + 6.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        left,
                        font,
                        fg,
                    );
                    super::theme::draw_arrow_v(
                        p,
                        egui::pos2(rect.right() - 10.0, rect.center().y),
                        5.0,
                        up,
                        fg,
                    );
                } else {
                    p.text(
                        egui::pos2(rect.left() + 6.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        left,
                        font.clone(),
                        fg,
                    );
                    super::theme::draw_arrow_right(p, rect.center(), 4.5, fg);
                    p.text(
                        egui::pos2(rect.right() - 6.0, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        right,
                        font,
                        fg,
                    );
                }
                resp.on_hover_text(tip).clicked()
            } else {
                ui.add_enabled(loaded, egui::Button::new(full_label).selected(is_active))
                    .on_hover_text(tip)
                    .clicked()
            };
            if clicked {
                if is_active {
                    if self.sort_idle() {
                        self.reset_order(&ctx);
                    } else {
                        self.notice = "Подождите завершения фоновой операции".into();
                    }
                } else if let Some(col) = column {
                    if can_sort {
                        self.quick_sort(col, comparison, direction, &ctx);
                    } else {
                        self.notice = "Подождите завершения индексации или фоновой операции".into();
                    }
                } else {
                    self.notice = "Сначала выберите колонку или ячейку".into();
                }
                if menu {
                    ui.close_menu();
                }
            }
        }
        if menu {
            ui.separator();
        }
        let reset_enabled = self.sort_idle() && self.sort.view().is_some();
        let reset_clicked = if menu {
            ui.add_enabled(reset_enabled, egui::Button::new("Сбросить сортировку"))
                .on_hover_text("Вернуть исходный порядок строк")
                .clicked()
        } else {
            let (resp, rect, fg) =
                super::theme::icon_button_rect(ui, egui::vec2(24.0, 23.0), reset_enabled, false);
            super::theme::draw_cross(ui.painter(), rect.center(), 4.2, fg);
            resp.on_hover_text("Сбросить сортировку (вернуть исходный порядок)")
                .clicked()
        };
        if reset_clicked {
            self.reset_order(&ctx);
            if menu {
                ui.close_menu();
            }
        }
    }

    pub(super) fn can_export(&self) -> bool {
        self.document.source.is_some()
            && self.foreground.is_none()
            && self.editor.is_none()
            && !self.sort_stale()
            && !self.closing
            && self.discard.is_none()
            && !matches!(self.pending_job, Some(JobTask::Export { .. }))
            && self
                .background
                .as_ref()
                .is_none_or(|job| job.label != "Экспорт")
    }

    pub(super) fn menus(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let loaded = self.document.source.is_some();
        let is_csv = loaded && self.document.sql.is_none();
        let ready = self.foreground.is_none() && self.editor.is_none() && !self.closing;
        let recents: Vec<_> = self
            .profile
            .recents
            .iter()
            .take(12)
            .map(|r| r.path.clone())
            .collect();
        egui::menu::bar(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.spacing_mut().button_padding.x = 5.0;
                ui.menu_button("Файл", |ui| {
                if item(ui, ready, "Открыть…    Ctrl+O") {
                    self.request_open(None, ctx);
                }
                if item(ui, ready, "Открыть с последними параметрами…") {
                    self.request_open_last(None, ctx);
                }
                if !recents.is_empty() {
                    ui.menu_button("Недавние файлы", |ui| {
                        for path in &recents {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        ready,
                                        egui::Button::new(super::theme::short(&name, 34)),
                                    )
                                    .on_hover_text(path.display().to_string())
                                    .clicked()
                                {
                                    self.request_open(Some(path.clone()), ctx);
                                    ui.close_menu();
                                }
                                if ui
                                    .add_enabled(ready, egui::Button::new("Сразу"))
                                    .on_hover_text("Открыть с последними параметрами (без окна превью)")
                                    .clicked()
                                {
                                    self.request_open_last(Some(path.clone()), ctx);
                                    ui.close_menu();
                                }
                            });
                        }
                    });
                }
                if item(
                    ui,
                    ready && loaded && self.import.is_none(),
                    "Настройки импорта и превью…",
                ) {
                    if let Some(source) = &self.document.source {
                        let path = source.path.clone();
                        self.request_open(Some(path), ctx);
                    }
                }
                ui.separator();
                if item(ui, self.can_export(), "Экспорт представления…    Ctrl+S")
                {
                    self.begin_export(self.filter, ctx);
                }
                if item(ui, self.can_export(), "Экспорт всех строк в CSV…") {
                    self.begin_export(false, ctx);
                }
                if item(
                    ui,
                    self.can_export() && self.search_state.is_some(),
                    "Экспорт совпадений…",
                ) {
                    self.begin_export(true, ctx);
                }
                ui.separator();
                if item(ui, true, "Выход") {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Правка", |ui| {
                if item(ui, ready && self.delta.can_undo(), "Отменить    Ctrl+Z") {
                    self.change_history(false, ctx);
                }
                if item(ui, ready && self.delta.can_redo(), "Повторить    Ctrl+Y") {
                    self.change_history(true, ctx);
                }
                if item(ui, self.cell_value().is_some(), "Копировать ячейку") {
                    if let Some(text) = self.cell_value() {
                        ctx.copy_text(text.to_owned());
                    }
                }
            });
            ui.menu_button("Поиск", |ui| {
                let can = self.can_query();
                if item(ui, can, "Перейти к поиску    Ctrl+F") {
                    self.quick.focus = true;
                }
                if item(
                    ui,
                    can && self.search_state.is_some()
                        && !self.filter
                        && self.sort.view().is_none(),
                    "Предыдущее совпадение    Shift+F3",
                ) {
                    self.jump_match(super::search::JumpDir::Prev, ctx);
                }
                if item(
                    ui,
                    can && self.search_state.is_some()
                        && !self.filter
                        && self.sort.view().is_none(),
                    "Следующее совпадение    F3",
                ) {
                    self.jump_match(super::search::JumpDir::Next, ctx);
                }
                ui.separator();
                if item(
                    ui,
                    can && self.search_state.is_some(),
                    if self.filter {
                        "Показать все строки (снять фильтр)"
                    } else {
                        "Фильтр: только совпадения"
                    },
                ) {
                    self.show_matches(!self.filter, ctx);
                }
                if item(ui, loaded, "Составной фильтр (И / ИЛИ)…") {
                    self.panels.conditions = true;
                }
                if item(
                    ui,
                    can && self.search_state.is_some(),
                    "Сбросить поиск и фильтр",
                ) {
                    self.clear_search(ctx);
                }
            });
            ui.menu_button("CSV", |ui| {
                if is_csv {
                    if let Some(file) = &self.document.source {
                        let cur_d = file.options.delimiter;
                        let cur_e = file.options.encoding;
                        let cur_q = file.options.dialect;
                        let cur_h = self.document.header;
                        ui.menu_button("Разделитель", |ui| {
                            for (byte, label) in [
                                (b',', "Запятая  ,"),
                                (b'\t', "Табуляция  \\t"),
                                (b';', "Точка с запятой  ;"),
                                (b'|', "Вертикальная черта  |"),
                            ] {
                                if ui.selectable_label(cur_d == byte, label).clicked() {
                                    self.request_reopen_settings(byte, cur_e, cur_q, cur_h, ctx);
                                    ui.close_menu();
                                }
                            }
                        });
                        ui.menu_button("Кодировка", |ui| {
                            for (enc, label) in [
                                (Encoding::Utf8, "UTF-8"),
                                (Encoding::Windows1251, "Windows-1251"),
                            ] {
                                if ui.selectable_label(cur_e == enc, label).clicked() {
                                    self.request_reopen_settings(cur_d, enc, cur_q, cur_h, ctx);
                                    ui.close_menu();
                                }
                            }
                        });
                        let mut ignore_quotes = cur_q == CsvDialect::Literal;
                        if ui
                            .add_enabled(ready, egui::Checkbox::new(&mut ignore_quotes, "Игнорировать кавычки"))
                            .on_hover_text("Для файлов с непарными кавычками \" (например, 24\" или \"ООО\")")
                            .changed()
                        {
                            let next_q = if ignore_quotes {
                                CsvDialect::Literal
                            } else {
                                CsvDialect::Standard
                            };
                            self.request_reopen_settings(cur_d, cur_e, next_q, cur_h, ctx);
                            ui.close_menu();
                        }
                        let mut no_headers = !cur_h;
                        if ui
                            .add_enabled(ready, egui::Checkbox::new(&mut no_headers, "Без заголовков"))
                            .changed()
                        {
                            self.request_reopen_settings(cur_d, cur_e, cur_q, !no_headers, ctx);
                            ui.close_menu();
                        }
                        let mut extra = self.extra_columns;
                        if ui
                            .checkbox(&mut extra, "Показывать дополнительные столбцы")
                            .changed()
                        {
                            self.set_extra_columns(extra);
                            ui.close_menu();
                        }
                        ui.separator();
                    }
                }
                if item(ui, ready, "Параметры импорта и кеша…") {
                    self.settings = true;
                }
                if item(ui, loaded, "Показать и скрыть столбцы…") {
                    self.grid.show_columns = true;
                }
            });
            ui.menu_button("Сортировка", |ui| {
                self.sort_buttons(ui, self.sort_target_col(), true);
                ui.separator();
                if item(ui, loaded, "По нескольким столбцам…") {
                    self.panels.sort = true;
                }
            });
            ui.menu_button("Вид", |ui| {
                if item(ui, loaded, "Столбцы…") {
                    self.grid.show_columns = true;
                }
                if item(ui, loaded, "Показать все столбцы") {
                    for col in &mut self.grid.columns {
                        col.hidden = false;
                    }
                    self.extra_columns = true;
                    self.sync_extra_columns();
                    self.mark_profile_dirty();
                }
                if is_csv {
                    let mut extra = self.extra_columns;
                    if ui
                        .checkbox(&mut extra, "Показывать дополнительные столбцы")
                        .changed()
                    {
                        self.set_extra_columns(extra);
                        ui.close_menu();
                    }
                }
                ui.separator();
                if item(ui, loaded, "Нагрузка, индекс и кеш…") {
                    self.panels.storage = true;
                }
                if item(ui, ready, "Папки и квоты кеша…") {
                    self.settings = true;
                }
            });
            if ui
                .selectable_label(self.panels.stats, "Статистика")
                .on_hover_text("Открыть окно статистики файла, кеша и журнала операций")
                .clicked()
            {
                self.panels.stats = !self.panels.stats;
            }
            if ui
                .selectable_label(self.settings, "Настройки")
                .on_hover_text("Режим диска, кеш HDD/SSD, параметры открытия по умолчанию и интерфейс")
                .clicked()
            {
                self.settings = !self.settings;
            }
            ui.menu_button("Справка", |ui| {
                if item(ui, true, "Работа с таблицей    F1") {
                    self.panels.help = true;
                }
            });
            });
        });
    }

    pub(super) fn panel_windows(&mut self, ctx: &egui::Context) {
        if self.panels.conditions {
            let mut open = true;
            let mut apply = false;
            egui::Window::new("Составной фильтр · AND / OR")
                .open(&mut open)
                .default_width(735.0)
                .show(ctx, |ui| {
                    apply = ui
                        .add_enabled_ui(self.can_query(), |ui| self.search.details(ui))
                        .inner;
                    if self.search.dirty {
                        ui.weak("Изменения вступят в силу после применения.");
                    }
                });
            if apply {
                match self.search.groups() {
                    Ok(groups) => {
                        self.submit_query(groups, true, ctx);
                        open = false;
                    }
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
            self.panels.conditions = open;
        }
        if self.panels.sort {
            let mut open = true;
            egui::Window::new("Сортировка по нескольким столбцам")
                .open(&mut open)
                .vscroll(true)
                .default_width(390.0)
                .show(ctx, |ui| self.sort_panel(ui, ctx));
            self.panels.sort = open;
        }
        if self.panels.storage {
            let mut open = true;
            egui::Window::new("Нагрузка, индекс и кеш")
                .open(&mut open)
                .vscroll(true)
                .default_width(390.0)
                .show(ctx, |ui| {
                    self.storage_panel(ui);
                    if ui.button("Папки и квоты…").clicked() {
                        self.settings = true;
                    }
                });
            self.panels.storage = open;
        }
        if self.panels.help {
            egui::Window::new("Exeditor · Работа с таблицей").open(&mut self.panels.help)
                .default_width(470.0).show(ctx, |ui| {
                    ui.label("Ctrl+O открывает окно импорта с живым предпросмотром (кодировка, разделитель, «Игнорировать кавычки», видимые столбцы).");
                    ui.label("«Открыть с последними параметрами» пропускает превью и сразу открывает файл с сохранёнными настройками.");
                    ui.label("Клик по заголовку выделяет столбец. Кнопки A-Z, Z-A, 0-9, 9-0 и Дл. (возр./убыв.) сразу сортируют по выделенному столбцу (повторный клик сбрасывает).");
                    ui.label("Ctrl+F — переход к поиску. «Найти» переходит к совпадениям, оставляя все строки видимыми (F3 / Shift+F3). «Фильтр» скрывает неподходящие строки.");
                    ui.label("Двойной клик открывает редактор ячейки. Ctrl+Enter применяет правку, Esc отменяет. В режиме «Без кавычек» нельзя вставлять разделитель или перевод строки.");
                    ui.label("Ctrl+S экспортирует представление в новый CSV. Скрытые столбцы по-прежнему участвуют в поиске, сортировке и экспорте.");
                });
        }
        self.stats_window(ctx);
        self.columns_dialog(ctx);
    }

    pub(super) fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.closing || self.discard.is_some() || self.editor.is_some() || self.import.is_some()
        {
            return;
        }
        let key = |k| ctx.input(|i| i.key_pressed(k));
        if key(Key::Escape) {
            self.grid.selected_col = None;
        }
        if key(Key::F1) {
            self.panels.help = true;
        }
        if ctx.input(|i| i.modifiers.command) {
            if key(Key::F) && self.document.source.is_some() {
                self.quick.focus = true;
            }
            if key(Key::O) {
                self.request_open(None, ctx);
            }
            if key(Key::S) && self.can_export() {
                self.begin_export(self.filter, ctx);
            }
            if !ctx.wants_keyboard_input() {
                let copy = ctx.input(|i| {
                    i.events.iter().any(|e| matches!(e, egui::Event::Copy)) || i.key_pressed(Key::C)
                });
                if copy && self.document.source.is_some() {
                    self.copy_selected_cell(ctx);
                }
                let shift = ctx.input(|i| i.modifiers.shift);
                if key(Key::Z) || key(Key::Y) {
                    self.change_history(shift || key(Key::Y), ctx);
                }
            }
        } else if !ctx.wants_keyboard_input() && self.document.source.is_some() {
            if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy))) {
                self.copy_selected_cell(ctx);
            }
            if key(Key::F2) && self.cell.target.is_some() {
                self.request_edit_selected(ctx);
            }
            if key(Key::F3) && self.can_query() {
                let dir = if ctx.input(|i| i.modifiers.shift) {
                    super::search::JumpDir::Prev
                } else {
                    super::search::JumpDir::Next
                };
                self.jump_match(dir, ctx);
            }
            let step = self.grid.height.saturating_sub(1).max(1) as u64;
            if key(Key::PageUp) {
                self.navigate(self.grid.top.saturating_sub(step), ctx);
            }
            if key(Key::PageDown) {
                let end = self
                    .available_rows()
                    .saturating_sub(self.grid.height as u64);
                self.navigate(self.grid.top.saturating_add(step).min(end), ctx);
            }
        }
    }
}
