//! Draft filter controls. Editing a draft does not change the running search
//! or the export predicate until the user applies a valid expression.

use super::{ACCENT, MUTED};
use anyhow::{ensure, Context, Result};
use eframe::egui::{self, RichText};
use exeditor::csv::MAX_FIELDS;
use exeditor::filter::{Condition, Operator, MAX_CONDITIONS, MAX_VALUE_BYTES};

const OPERATORS: [(Operator, &str); 12] = [
    (Operator::Contains, "Содержит"),
    (Operator::Regex, "Regex"),
    (Operator::RecordContains, "Запись содержит"),
    (Operator::RecordRegex, "Запись Regex"),
    (Operator::Equals, "Равно"),
    (Operator::NotEquals, "Не равно"),
    (Operator::StartsWith, "Начинается с"),
    (Operator::EndsWith, "Оканчивается на"),
    (Operator::Less, "<"),
    (Operator::LessOrEqual, "≤"),
    (Operator::Greater, ">"),
    (Operator::GreaterOrEqual, "≥"),
];

#[derive(Default)]
struct Clause {
    alternative: bool,
    operator: Operator,
    columns: String,
    value: String,
    case_sensitive: bool,
}

impl Clause {
    fn condition(&self) -> Result<Condition> {
        ensure!(
            self.value.len() <= MAX_VALUE_BYTES,
            "Допустимо до {MAX_VALUE_BYTES} байт"
        );
        let mut columns = Vec::new();
        if !self.operator.is_record() && !self.columns.trim().is_empty() {
            for part in self.columns.split(',') {
                let col = part
                    .trim()
                    .parse::<usize>()
                    .context("Укажите номера через запятую")?;
                ensure!(
                    (1..=MAX_FIELDS).contains(&col),
                    "Нужен номер от 1 до {MAX_FIELDS}"
                );
                ensure!(columns.len() < MAX_FIELDS, "Слишком много номеров столбцов");
                columns.push(col - 1);
            }
            columns.sort_unstable();
            columns.dedup();
        }
        Ok(Condition {
            columns,
            operator: self.operator,
            value: self.value.clone(),
            case_sensitive: self.case_sensitive,
        })
    }

    fn operator(&mut self, ui: &mut egui::Ui) -> bool {
        let before = self.operator;
        let selected = OPERATORS.iter().find(|(op, _)| *op == before).unwrap().1;
        egui::ComboBox::from_id_salt("operator")
            .selected_text(selected)
            .width(135.0)
            .show_ui(ui, |ui| {
                for (op, label) in OPERATORS {
                    ui.selectable_value(&mut self.operator, op, label);
                }
            });
        self.operator != before
    }

    fn column_field(&mut self, ui: &mut egui::Ui, width: f32) -> bool {
        if self.operator.is_record() {
            ui.label("Вся запись").on_hover_text(
                "Учитываются кавычки, разделители и переносы внутри полей. Для SQL используется CSV таблицы.",
            );
            return false;
        }
        ui.add(
            egui::TextEdit::singleline(&mut self.columns)
                .hint_text("Все или 1, 3, 5")
                .char_limit(MAX_FIELDS * 6)
                .desired_width(width),
        )
        .on_hover_text("Номера от 1 через запятую. Достаточно совпадения в одном столбце.")
        .changed()
    }
}

pub(super) struct FilterEditor {
    clauses: Vec<Clause>,
    expanded: bool,
    pub(super) dirty: bool,
}

impl Default for FilterEditor {
    fn default() -> Self {
        Self {
            clauses: vec![Clause::default()],
            expanded: false,
            dirty: false,
        }
    }
}

impl FilterEditor {
    /// AND binds more tightly than OR. Each OR begins a new group.
    pub(super) fn groups(&self) -> Result<Vec<Vec<Condition>>> {
        let mut groups = vec![Vec::new()];
        for (i, clause) in self.clauses.iter().enumerate() {
            if i != 0 && clause.alternative {
                groups.push(Vec::new());
            }
            let term = clause
                .condition()
                .with_context(|| format!("Условие {}", i + 1))?;
            groups.last_mut().unwrap().push(term);
        }
        Ok(groups)
    }

    /// The compact editor and the detailed window share the first condition.
    pub(super) fn show(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> bool {
        let first = &mut self.clauses[0];
        let input = ui.add(
            egui::TextEdit::singleline(&mut first.value)
                .id(egui::Id::new("search_field"))
                .hint_text("Текст или шаблон…")
                .char_limit(MAX_VALUE_BYTES)
                .desired_width(f32::INFINITY),
        );
        self.dirty |= input.changed();
        let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.horizontal(|ui| {
            ui.label("Столбцы");
            self.dirty |= first.column_field(ui, 148.0);
        });
        ui.horizontal(|ui| {
            self.dirty |= first.operator(ui);
            self.dirty |= ui.checkbox(&mut first.case_sensitive, "Регистр").changed();
        });
        let count = self.clauses.len();
        if ui.button(format!("Условия И / ИЛИ ({count})…")).clicked() {
            self.expanded = true;
        }
        let mut apply = ui
            .add_sized(
                [ui.available_width(), 33.0],
                egui::Button::new(RichText::new("Найти строки").color(ACCENT)),
            )
            .clicked()
            || enter;
        if self.expanded {
            let enabled = ui.is_enabled();
            let mut open = true;
            egui::Window::new("Составной фильтр")
                .open(&mut open)
                .collapsible(false)
                .default_width(670.0)
                .show(ctx, |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        apply |= self.details(ui);
                    });
                });
            self.expanded = open && !apply;
        }
        apply
    }

    fn details(&mut self, ui: &mut egui::Ui) -> bool {
        ui.label("И связывает условия в группе. ИЛИ начинает новую группу.");
        ui.label(RichText::new("Столбцы — номера через запятую или пусто для всех. «Не равно» исключает любое равное значение.").small().color(MUTED));
        let mut remove = None;
        egui::ScrollArea::vertical()
            .max_height(380.0)
            .show(ui, |ui| {
                for (i, clause) in self.clauses.iter_mut().enumerate() {
                    ui.push_id(i, |ui| {
                        ui.horizontal(|ui| {
                            if i == 0 {
                                ui.add_sized([72.0, 20.0], egui::Label::new("Где"));
                            } else {
                                egui::ComboBox::from_id_salt("join")
                                    .width(72.0)
                                    .selected_text(if clause.alternative { "ИЛИ" } else { "И" })
                                    .show_ui(ui, |ui| {
                                        self.dirty |= ui
                                            .selectable_value(&mut clause.alternative, false, "И")
                                            .changed();
                                        self.dirty |= ui
                                            .selectable_value(&mut clause.alternative, true, "ИЛИ")
                                            .changed();
                                    });
                            }
                            self.dirty |= clause.column_field(ui, 108.0);
                            self.dirty |= clause.operator(ui);
                            self.dirty |= ui
                                .add(
                                    egui::TextEdit::singleline(&mut clause.value)
                                        .char_limit(MAX_VALUE_BYTES)
                                        .hint_text("Значение")
                                        .desired_width(176.0),
                                )
                                .changed();
                            self.dirty |=
                                ui.checkbox(&mut clause.case_sensitive, "Регистр").changed();
                            if ui
                                .small_button("×")
                                .on_hover_text("Удалить условие")
                                .clicked()
                            {
                                remove = Some(i);
                            }
                        });
                    });
                }
            });
        if let Some(i) = remove {
            self.clauses.remove(i);
            if self.clauses.is_empty() {
                self.clauses.push(Clause::default());
            }
            self.dirty = true;
        }
        ui.separator();
        ui.label("Сравнения <, ≤, >, ≥ с числом пропускают нечисловые ячейки. Равенство проверяет текст.");
        ui.label(
            RichText::new(
                "Regex применяется к одной ячейке. Для поиска через перевод строки добавьте (?s).",
            )
            .small()
            .color(MUTED),
        );
        ui.horizontal(|ui| {
            ui.add_enabled_ui(self.clauses.len() < MAX_CONDITIONS, |ui| {
                for (alternative, label) in [(false, "+ И"), (true, "+ ИЛИ")] {
                    if ui.button(label).clicked() {
                        self.clauses.push(Clause {
                            alternative,
                            ..Default::default()
                        });
                        self.dirty = true;
                    }
                }
            });
            if ui.button("Очистить условия").clicked() {
                self.clauses = vec![Clause::default()];
                self.dirty = true;
            }
            ui.button(RichText::new("Применить").color(ACCENT))
                .clicked()
        })
        .inner
    }
}
