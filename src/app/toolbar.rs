//! One document and a virtual tab strip for its SQL tables.
use super::{number, theme, ExeditorApp};
use eframe::egui::{self, Color32, RichText};
use exeditor::storage::{CsvDialect, Encoding};

impl ExeditorApp {
    pub(super) fn column_name(&self, id: usize) -> String {
        let edited = self
            .document
            .header
            .then(|| self.delta.get(0, id))
            .flatten();
        edited
            .or_else(|| self.headings.get(id).map(String::as_str))
            .filter(|s| !s.is_empty())
            .map(|s| super::preview(s).0)
            .unwrap_or_else(|| format!("Столбец {}", id + 1))
    }

    pub(super) fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("commands")
            .frame(
                egui::Frame::new()
                    .fill(theme::PAPER)
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 10,
                        top: 4,
                        bottom: 0,
                    }),
            )
            .show(ctx, |ui| {
                let max_w = (ctx.screen_rect().width() - 20.0).max(160.0);
                ui.set_max_width(max_w);
                ui.spacing_mut().item_spacing.y = 3.0;
                self.menus(ui, ctx);
                theme::divider(ui);
                if self.document.source.is_none() || self.import.is_some() {
                    return;
                }
                let ready = self.foreground.is_none() && self.editor.is_none() && !self.closing;
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                    if self.document.sql.is_some() {
                        self.table_picker(ui, ctx);
                        if let Some(file) = &self.document.source {
                            let cur_e = file.options.encoding;
                            let mut next_e = cur_e;
                            egui::ComboBox::from_id_salt("tb_sql_enc")
                                .width(112.0)
                                .selected_text(match cur_e {
                                    Encoding::Utf8 => "UTF-8",
                                    Encoding::Windows1251 => "Windows-1251",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut next_e, Encoding::Utf8, "UTF-8");
                                    ui.selectable_value(
                                        &mut next_e,
                                        Encoding::Windows1251,
                                        "Windows-1251",
                                    );
                                });
                            if next_e != cur_e && ready {
                                self.request_reopen_settings(
                                    b',',
                                    next_e,
                                    CsvDialect::Standard,
                                    false,
                                    ctx,
                                );
                            }
                        }
                    } else if let Some(file) = &self.document.source {
                        let cur_d = file.options.delimiter;
                        let cur_e = file.options.encoding;
                        let cur_q = file.options.dialect;
                        let cur_h = self.document.header;
                        let mut switch = None;
                        ui.label(RichText::new("CSV").strong().color(theme::TEXT));
                        for (byte, label) in [
                            (b',', "Запятая"),
                            (b'\t', "Табуляция"),
                            (b';', "Точка с запятой"),
                            (b'|', "Вертикальная черта"),
                        ] {
                            let active = cur_d == byte;
                            let mut btn = egui::Button::new(if active {
                                RichText::new(label).color(Color32::WHITE)
                            } else {
                                RichText::new(label).color(theme::TEXT)
                            });
                            if active {
                                btn = btn
                                    .fill(theme::ACTIVE_BG)
                                    .stroke((1.0, theme::ACTIVE_BORDER));
                            } else {
                                btn = btn.fill(theme::SURFACE).stroke((1.0, theme::RULE));
                            }
                            if ui
                                .add_enabled(ready, btn)
                                .on_hover_text("Переключить разделитель и переоткрыть файл")
                                .clicked()
                                && !active
                            {
                                switch = Some((byte, cur_e, cur_q, cur_h));
                            }
                        }
                        if !matches!(cur_d, b',' | b'\t' | b';' | b'|') {
                            ui.add(
                                egui::Button::new(
                                    RichText::new(char::from(cur_d).to_string())
                                        .color(Color32::WHITE),
                                )
                                .fill(theme::ACTIVE_BG)
                                .stroke((1.0, theme::ACTIVE_BORDER)),
                            )
                            .on_hover_text("Свой ASCII-разделитель");
                        }
                        theme::vsep(ui, 22.0);
                        let mut next_e = cur_e;
                        ui.allocate_ui_with_layout(
                            egui::vec2(110.0, 23.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add_enabled_ui(ready, |ui| {
                                    egui::ComboBox::from_id_salt("tb_csv_enc")
                                        .width(106.0)
                                        .selected_text(match cur_e {
                                            Encoding::Utf8 => "UTF-8",
                                            Encoding::Windows1251 => "Windows-1251",
                                        })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut next_e,
                                                Encoding::Utf8,
                                                "UTF-8",
                                            );
                                            ui.selectable_value(
                                                &mut next_e,
                                                Encoding::Windows1251,
                                                "Windows-1251",
                                            );
                                        });
                                });
                            },
                        );
                        if next_e != cur_e {
                            switch = Some((cur_d, next_e, cur_q, cur_h));
                        }
                        let mut ignore_quotes = cur_q == CsvDialect::Literal;
                        if ui
                            .add_enabled(
                                ready,
                                egui::Checkbox::new(&mut ignore_quotes, "Без кавычек"),
                            )
                            .on_hover_text(
                                "Игнорировать кавычки \" (для файлов с непарными кавычками, например 24\" или \"ООО\")",
                            )
                            .changed()
                        {
                            let next_q = if ignore_quotes {
                                CsvDialect::Literal
                            } else {
                                CsvDialect::Standard
                            };
                            switch = Some((cur_d, cur_e, next_q, cur_h));
                        }
                        if !cur_h {
                            ui.weak("Без заголовков");
                        }
                        if let Some((d, e, q, h)) = switch {
                            self.request_reopen_settings(d, e, q, h, ctx);
                        }
                    }
                    theme::vsep(ui, 22.0);
                    ui.label(RichText::new("Сортировка").strong().color(theme::TEXT));
                    self.sort_buttons(ui, self.sort_target_col(), false);
                    theme::vsep(ui, 22.0);
                    ui.label("Строка");
                    let jump = ui.add(
                        egui::TextEdit::singleline(&mut self.jump)
                            .desired_width(68.0)
                            .char_limit(20),
                    );
                    if ui.button("Перейти").clicked()
                        || jump.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        let available = self.available_rows();
                        match self.jump.trim().parse::<u64>() {
                            Ok(n) if n > 0 && n <= available => self.navigate(n - 1, ctx),
                            _ => {
                                self.error = Some(format!(
                                    "Доступно строк в представлении — {}",
                                    number(available)
                                ))
                            }
                        }
                    }
                });
                let show_cell = self.profile.show_cell_bar
                    || (self.editor.is_some() && !self.cell.inline && !self.cell.expanded);
                if show_cell {
                    ui.add_space(2.0);
                    theme::divider(ui);
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.set_max_width(max_w);
                        ui.spacing_mut().item_spacing.x = 6.0;
                        self.cell_bar(ui, ctx);
                    });
                }
                ui.add_space(2.0);
                theme::divider(ui);
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.set_max_width(max_w);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    self.search_bar(ui, ctx);
                });
                ui.add_space(2.0);
                theme::divider(ui);
                self.tabs(ui, ctx);
            });
    }

    fn table_picker(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let enabled = self.can_query();
        let Some(sql) = self.document.sql.as_mut() else {
            return;
        };
        let mut selected = sql.active;
        let modified = !self.delta.is_empty();
        ui.strong("SQL");
        ui.add_enabled_ui(enabled, |ui| {
            egui::ComboBox::from_id_salt("sql_table")
                .width(173.0)
                .selected_text(theme::short(sql.table().name(), 19))
                .show_ui(ui, |ui| {
                    if sql.dump.tables().len() > 6 {
                        ui.add(
                            egui::TextEdit::singleline(&mut sql.find_table)
                                .hint_text("Фильтр имён таблиц")
                                .desired_width(210.0),
                        );
                    }
                    let filter = sql.find_table.trim().to_lowercase();
                    for (id, table) in sql.dump.tables().iter().enumerate() {
                        if !filter.is_empty() && !table.name().to_lowercase().contains(&filter) {
                            continue;
                        }
                        let dirty = if id == sql.active {
                            modified
                        } else {
                            sql.dirty(id)
                        };
                        let mark = if dirty { "* " } else { "" };
                        let name = theme::short(table.name(), 48);
                        ui.selectable_value(
                            &mut selected,
                            id,
                            format!("{mark}{name} · {} строк", number(table.row_count())),
                        )
                        .on_hover_text(table.name());
                    }
                });
        });
        if selected != sql.active {
            self.switch_table(selected, ctx);
        }
    }

    fn tabs(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(file) = &self.document.source else {
            return;
        };
        let filename = file.path.file_name().unwrap_or_default().to_string_lossy();
        let changes = self.total_changes();
        let marker = if changes > 0 { " *" } else { "" };
        let enabled = self.can_query();
        let mut switch = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let response = egui::Frame::new()
                .fill(theme::SURFACE)
                .stroke((1.0, theme::BORDER))
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("{}{marker}", theme::short(&filename, 32)))
                            .small()
                            .strong()
                            .color(theme::TEXT),
                    )
                })
                .response;
            ui.painter().hline(
                response.rect.x_range(),
                response.rect.top() + 1.0,
                (2.0, theme::ACTIVE_BORDER),
            );
            response.on_hover_text(format!(
                "{}\nИзменений в памяти — {changes}",
                file.path.display()
            ));
            let Some(sql) = self.document.sql.as_ref() else {
                return;
            };
            let tables = sql.dump.tables();
            const TAB: f32 = 152.0;
            egui::ScrollArea::horizontal()
                .id_salt("sql_tabs")
                .max_height(26.0)
                .show_viewport(ui, |ui, viewport| {
                    let origin = ui.min_rect().min;
                    ui.set_min_size(egui::vec2(tables.len() as f32 * TAB, 23.0));
                    let start = (viewport.left() / TAB).floor() as usize;
                    let end = (viewport.right() / TAB).ceil() as usize;
                    for (id, table) in tables.iter().enumerate().take(end).skip(start) {
                        let active = id == sql.active;
                        let dirty = if active {
                            !self.delta.is_empty()
                        } else {
                            sql.dirty(id)
                        };
                        let marker = if dirty { "* " } else { "" };
                        let name = theme::short(table.name(), 15);
                        let rect = egui::Rect::from_min_size(
                            origin + egui::vec2(id as f32 * TAB, 0.0),
                            egui::vec2(TAB - 2.0, 21.0),
                        );
                        ui.push_id(id, |ui| {
                            let tab = egui::SelectableLabel::new(active, format!("{marker}{name}"));
                            if ui.put(rect, tab).on_hover_text(table.name()).clicked() && enabled {
                                switch = Some(id);
                            }
                        });
                    }
                });
        });
        if let Some(id) = switch {
            self.switch_table(id, ctx);
        }
    }

    pub(super) fn welcome(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(ui.available_height() * 0.16);
        let ready = self.foreground.is_none();
        let recents: Vec<_> = self
            .profile
            .recents
            .iter()
            .take(8)
            .map(|r| {
                let delim = match r.delimiter {
                    b',' => ",",
                    b'\t' => "\\t",
                    b';' => ";",
                    b'|' => "|",
                    b => {
                        return (
                            r.path.clone(),
                            format!(
                                "{} · {}",
                                char::from(b),
                                if r.encoding == Encoding::Windows1251 {
                                    "Windows-1251"
                                } else {
                                    "UTF-8"
                                }
                            ),
                        );
                    }
                };
                let enc = if r.encoding == Encoding::Windows1251 {
                    "Windows-1251"
                } else {
                    "UTF-8"
                };
                let mode = if r.dialect == CsvDialect::Literal {
                    " · без кавычек"
                } else {
                    ""
                };
                (r.path.clone(), format!("{delim} · {enc}{mode}"))
            })
            .collect();

        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("Exeditor")
                    .strong()
                    .size(32.0)
                    .color(theme::SELECTED),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("Быстрый редактор больших CSV и текстовых SQL-дампов")
                    .color(theme::TEXT)
                    .size(15.0),
            );
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() - 456.0).max(0.0) * 0.5);
                if ui
                    .add_enabled(
                        ready,
                        egui::Button::new(
                            RichText::new("Открыть файл…    Ctrl+O").color(theme::TEXT),
                        )
                        .fill(theme::ACTIVE_BG)
                        .stroke((1.0, theme::ACTIVE_BORDER))
                        .min_size(egui::vec2(180.0, 28.0)),
                    )
                    .clicked()
                {
                    self.request_open(None, ctx);
                }
                if ui
                    .add_enabled(
                        ready,
                        egui::Button::new(
                            RichText::new("Открыть с последними параметрами…").color(theme::TEXT),
                        )
                        .fill(theme::SURFACE)
                        .stroke((1.0, theme::BORDER))
                        .min_size(egui::vec2(260.0, 28.0)),
                    )
                    .on_hover_text(
                        "Пропустить окно предпросмотра и открыть с сохранёнными настройками",
                    )
                    .clicked()
                {
                    self.request_open_last(None, ctx);
                }
            });
            ui.add_space(8.0);
            if ui
                .add(
                    egui::Button::new(RichText::new("Папки и квоты кеша…").color(theme::TEXT))
                        .fill(theme::SURFACE)
                        .stroke((1.0, theme::BORDER))
                        .min_size(egui::vec2(180.0, 26.0)),
                )
                .clicked()
            {
                self.settings = true;
            }
            ui.add_space(12.0);
            ui.label(RichText::new("Можно перетащить файл прямо в окно").color(theme::MUTED));

            if !recents.is_empty() {
                ui.add_space(20.0);
                ui.label(
                    RichText::new("Недавние файлы")
                        .strong()
                        .color(theme::SELECTED),
                );
                ui.add_space(6.0);
                let box_w = ui.available_width().min(620.0);
                egui::Frame::new()
                    .fill(theme::PAPER)
                    .stroke((1.0, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(3))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(box_w);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            for (path, summary) in &recents {
                                let name =
                                    path.file_name().unwrap_or_default().to_string_lossy();
                                ui.horizontal(|ui| {
                                    if ui
                                        .add_enabled(
                                            ready,
                                            egui::Button::new(
                                                RichText::new(theme::short(&name, 38))
                                                    .color(theme::TEXT),
                                            )
                                            .fill(theme::SURFACE)
                                            .stroke((1.0, theme::BORDER)),
                                        )
                                        .on_hover_text(format!(
                                            "{}\nОткрыть с окном предпросмотра",
                                            path.display()
                                        ))
                                        .clicked()
                                    {
                                        self.request_open(Some(path.clone()), ctx);
                                    }
                                    ui.label(RichText::new(summary).small().color(theme::MUTED));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_enabled(
                                                    ready,
                                                    egui::Button::new(
                                                        RichText::new("Сразу").color(theme::TEXT),
                                                    )
                                                    .fill(theme::SURFACE)
                                                    .stroke((1.0, theme::BORDER))
                                                    .small(),
                                                )
                                                .on_hover_text(
                                                    "Открыть с последними параметрами (без окна превью)",
                                                )
                                                .clicked()
                                            {
                                                self.request_open_last(Some(path.clone()), ctx);
                                            }
                                        },
                                    );
                                });
                            }
                        });
                    });
            }
        });
    }
}
