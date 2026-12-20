//! Cell selection is cheap. Only an explicit edit creates a mutable draft.
//! Validate the entire prospective record before publishing one history entry.
use super::{preview, validate_edit, EditValue, ExeditorApp, ForegroundResult, MAX_EDIT_BYTES};
use anyhow::{ensure, Context};
use eframe::egui::{self, RichText, TextBuffer};
use exeditor::records::{RecordCursor, RecordSource};
use std::sync::atomic::Ordering;

const INLINE: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    pub row: u64,
    pub offset: u64,
    pub column: usize,
}

pub(super) struct LoadedCell {
    target: Target,
    original: Option<String>,
    chars: usize,
}

#[derive(Default)]
pub(super) struct CellEditorState {
    pub target: Option<Target>,
    pub chars: Option<usize>,
    sample: String,
    original: Option<String>,
    pending: bool,
    edit_on_load: bool,
    edit_inline: bool,
    copy_on_load: bool,
    pub(super) inline: bool,
    pub(super) expanded: bool,
    pub(super) pending_select: Option<(Target, String, bool, bool)>,
    focus: bool,
    apply: bool,
    cancel: bool,
}

/// egui indexes text by Unicode scalar, but the limit is in UTF-8 bytes.
/// Reject an oversized insertion as one unit, restoring a replaced selection.
struct Limited<'a> {
    text: &'a mut String,
    limit: usize,
    rejected: bool,
    changed: bool,
    before_delete: Option<(String, bool)>,
}

impl TextBuffer for Limited<'_> {
    fn is_mutable(&self) -> bool {
        true
    }

    fn as_str(&self) -> &str {
        self.text
    }

    fn insert_text(&mut self, text: &str, at: usize) -> usize {
        if self.rejected || text.len() > self.limit.saturating_sub(self.text.len()) {
            self.rejected = true;
            return 0;
        }
        let inserted = self.text.insert_text(text, at);
        self.changed |= inserted != 0;
        inserted
    }

    fn delete_char_range(&mut self, range: std::ops::Range<usize>) {
        if !self.rejected && !range.is_empty() {
            self.before_delete
                .get_or_insert_with(|| (self.text.clone(), self.changed));
            self.changed = true;
            self.text.delete_char_range(range);
        }
    }
}

impl ExeditorApp {
    fn surrender_edit_focus(ctx: &egui::Context) {
        ctx.memory_mut(|m| {
            m.surrender_focus(egui::Id::new("cell_draft"));
            m.surrender_focus(egui::Id::new("cell_inline_draft"));
        });
    }

    pub(super) fn select_cell(
        &mut self,
        target: Target,
        sample: &str,
        truncated: bool,
        edit: bool,
        ctx: &egui::Context,
    ) {
        if self.closing
            || self.discard.is_some()
            || self
                .foreground
                .as_ref()
                .is_some_and(|job| job.opening.is_some())
        {
            return;
        }
        if let Some(active) = &self.editor {
            if active.row == target.row && active.column == target.column {
                return;
            }
            let saved = self
                .delta
                .get(active.row, active.column)
                .unwrap_or(&active.original);
            if active.value != *saved {
                self.cell.pending_select = Some((target, sample.to_owned(), truncated, edit));
                self.cell.apply = true;
                ctx.request_repaint();
                return;
            }
            self.editor = None;
            self.cell.inline = false;
            self.cell.expanded = false;
            self.cell.pending_select = None;
            self.cell.apply = false;
            self.cell.cancel = false;
            Self::surrender_edit_focus(ctx);
        }
        self.grid.selected_col = None;
        // Previews replace newlines with arrows. Ambiguous values must be
        // fetched from the original locator before editing or copying.
        let pending = truncated || sample.contains('↵');
        if self.cell.target == Some(target) {
            if edit {
                if !pending && self.cell.original.is_some() {
                    self.edit_cell_mode(false, true, ctx);
                } else {
                    self.cell.edit_on_load = true;
                    self.cell.edit_inline = true;
                    if !self.cell.pending && self.foreground.is_none() && self.cell.chars.is_none()
                    {
                        self.cell.pending = true;
                    }
                    ctx.request_repaint();
                }
            }
            return;
        }
        self.cell = CellEditorState {
            target: Some(target),
            sample: if truncated {
                format!("{sample}…")
            } else {
                sample.to_owned()
            },
            original: (!pending).then(|| sample.to_owned()),
            pending,
            edit_on_load: edit,
            edit_inline: edit,
            ..Default::default()
        };
        self.refresh_cell();
        if edit && !pending {
            self.edit_cell_mode(false, true, ctx);
        }
        ctx.request_repaint();
    }

    pub(super) fn load_selected_cell(&mut self, ctx: &egui::Context) {
        if !self.cell.pending || self.foreground.is_some() || self.closing {
            return;
        }
        let (Some(target), Some(source)) = (self.cell.target, self.active_table()) else {
            return;
        };
        self.cell.pending = false;
        self.cache.request_rows();
        self.spawn_foreground(ctx, move |cancel| {
            source.validate()?;
            let mut reader = exeditor::cache::cursor(&source, true, || {
                ensure!(!cancel.load(Ordering::Relaxed), "Загрузка отменена");
                Ok(())
            })?;
            let record = reader
                .read_at(target.offset)?
                .context("Запись недоступна")?;
            let mut fields = source.decode(record)?;
            let value = fields.get_mut(target.column).context("Поле отсутствует")?;
            let chars = value.chars().count();
            let original = (value.len() <= MAX_EDIT_BYTES).then(|| std::mem::take(value));
            Ok(ForegroundResult::Cell(LoadedCell {
                target,
                original,
                chars,
            }))
        });
    }

    pub(super) fn receive_cell(&mut self, loaded: LoadedCell, ctx: &egui::Context) {
        if self.cell.target == Some(loaded.target) {
            self.cell.chars = Some(loaded.chars);
            self.cell.original = loaded.original;
            if self
                .delta
                .get(loaded.target.row, loaded.target.column)
                .is_some()
            {
                self.refresh_cell();
            }
            if std::mem::take(&mut self.cell.copy_on_load) {
                if let Some(value) = self.cell_value() {
                    ctx.copy_text(value.to_owned());
                    self.notice = "Скопировано".into();
                } else {
                    self.notice = "Ячейка превышает лимит 1 МиБ для копирования".into();
                }
            }
        }
    }

    pub(super) fn copy_selected_cell(&mut self, ctx: &egui::Context) {
        if self.cell.target.is_none() {
            return;
        }
        if let Some(value) = self.cell_value() {
            ctx.copy_text(value.to_owned());
            self.notice = "Скопировано".into();
        } else if self.cell.chars.is_some() && self.cell.original.is_none() {
            self.notice = "Ячейка превышает лимит 1 МиБ для копирования".into();
        } else {
            self.cell.copy_on_load = true;
            if !self.cell.pending && self.foreground.is_none() {
                self.cell.pending = true;
            }
            self.notice = "Загрузка ячейки для копирования…".into();
            ctx.request_repaint();
        }
    }

    pub(super) fn request_edit_selected(&mut self, ctx: &egui::Context) {
        if self.cell.target.is_none() || self.editor.is_some() {
            return;
        }
        if self.cell.original.is_some() {
            self.edit_cell_mode(false, true, ctx);
        } else if self.cell.chars.is_some() {
            self.notice = "Ячейка превышает лимит 1 МиБ для редактирования".into();
        } else {
            self.cell.edit_on_load = true;
            self.cell.edit_inline = true;
            if !self.cell.pending && self.foreground.is_none() {
                self.cell.pending = true;
            }
            ctx.request_repaint();
        }
    }

    pub(super) fn finish_edit_saved(&mut self, ctx: &egui::Context) {
        self.editor = None;
        self.cell.inline = false;
        self.cell.expanded = false;
        self.cell.apply = false;
        self.cell.cancel = false;
        Self::surrender_edit_focus(ctx);
        self.refresh_cell();
        if let Some((target, sample, truncated, edit)) = self.cell.pending_select.take() {
            self.select_cell(target, &sample, truncated, edit, ctx);
        }
    }

    pub(super) fn fail_pending_switch(&mut self) {
        if self.cell.pending_select.take().is_some() {
            self.notice = "Ошибка сохранения — исправьте значение или нажмите Esc".into();
        }
    }

    pub(super) fn cell_value(&self) -> Option<&str> {
        let target = self.cell.target?;
        self.delta
            .get(target.row, target.column)
            .or(self.cell.original.as_deref())
    }

    /// Called on selection, validation and history changes, never by the painter.
    pub(super) fn refresh_cell(&mut self) {
        if let Some(value) = self.cell_value() {
            let count = value.chars().count();
            let (mut text, clipped) = preview(value);
            if clipped {
                text.push('…');
            }
            self.cell.chars = Some(count);
            self.cell.sample = text;
        }
    }

    fn edit_cell(&mut self, expand: bool, ctx: &egui::Context) {
        self.edit_cell_mode(expand, false, ctx);
    }

    fn edit_cell_mode(&mut self, expand: bool, allow_inline: bool, ctx: &egui::Context) {
        if self.closing
            || self.discard.is_some()
            || self
                .foreground
                .as_ref()
                .is_some_and(|job| job.opening.is_some())
        {
            return;
        }
        let (Some(target), Some(original), Some(value)) = (
            self.cell.target,
            self.cell.original.as_ref(),
            self.cell_value(),
        ) else {
            return;
        };
        let expanded = expand || value.len() >= INLINE || value.contains(['\n', '\r']);
        self.editor = Some(EditValue {
            row: target.row,
            offset: target.offset,
            column: target.column,
            original: original.clone(),
            value: value.to_owned(),
        });
        self.cell.expanded = expanded;
        self.cell.inline = allow_inline && !expanded;
        self.cell.focus = true;
        self.cell.edit_on_load = false;
        self.cell.edit_inline = false;
        self.cell.pending_select = None;
        // One reusable widget ID keeps old large drafts out of egui memory.
        egui::text_edit::TextEditState::default().store(ctx, egui::Id::new("cell_draft"));
        egui::text_edit::TextEditState::default().store(ctx, egui::Id::new("cell_inline_draft"));
        ctx.request_repaint();
    }

    pub(super) fn inline_cell_input(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        font: egui::FontId,
        ctx: &egui::Context,
    ) {
        let Some(edit) = &mut self.editor else { return };
        let mut buffer = Limited {
            text: &mut edit.value,
            limit: INLINE - 1,
            rejected: false,
            changed: false,
            before_delete: None,
        };
        let widget = egui::TextEdit::singleline(&mut buffer)
            .id(egui::Id::new("cell_inline_draft"))
            .frame(false)
            .margin(egui::Margin::symmetric(5, 2))
            .font(font)
            .text_color(super::theme::TEXT)
            .desired_width(rect.width());
        let response = ui
            .scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                ui.add_enabled(self.foreground.is_none(), widget)
            })
            .inner;
        if std::mem::take(&mut self.cell.focus) {
            response.request_focus();
        }
        let mut changed = buffer.changed;
        if let Some((before, changed_before)) = buffer.before_delete {
            if buffer.rejected {
                *buffer.text = before;
                changed = changed_before;
            } else if !changed_before {
                changed = *buffer.text != before;
            }
        }
        if buffer.rejected {
            self.error = Some("Откройте расширенный редактор для значений от 64 КиБ.".into());
        }
        if changed {
            self.cell.chars = Some(buffer.text.chars().count());
            if buffer.text.contains(['\r', '\n']) {
                self.cell.inline = false;
                self.cell.expanded = true;
                self.cell.focus = true;
                egui::text_edit::TextEditState::default().store(ctx, egui::Id::new("cell_draft"));
            }
        }
        if response.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
            self.cell.apply = true;
        }
    }

    fn draft_input(&mut self, ui: &mut egui::Ui, width: f32, multiline: bool) {
        let Some(edit) = &mut self.editor else { return };
        let mut buffer = Limited {
            text: &mut edit.value,
            limit: if multiline {
                MAX_EDIT_BYTES
            } else {
                INLINE - 1
            },
            rejected: false,
            changed: false,
            before_delete: None,
        };
        let widget = if multiline {
            egui::TextEdit::multiline(&mut buffer).desired_rows(12)
        } else {
            egui::TextEdit::singleline(&mut buffer)
        };
        let response = ui.add_enabled(
            self.foreground.is_none(),
            widget
                .id(egui::Id::new("cell_draft"))
                .desired_width(width)
                .font(egui::TextStyle::Monospace),
        );
        if std::mem::take(&mut self.cell.focus) {
            response.request_focus();
        }
        let mut changed = buffer.changed;
        if let Some((before, changed_before)) = buffer.before_delete {
            if buffer.rejected {
                *buffer.text = before;
                changed = changed_before;
            } else if !changed_before {
                changed = *buffer.text != before;
            }
        }
        if buffer.rejected {
            self.error = Some(if multiline {
                "Лимит значения ячейки — 1 МиБ в UTF-8".into()
            } else {
                "Откройте расширенный редактор для значений от 64 КиБ.".into()
            });
        }
        if changed {
            self.cell.chars = Some(buffer.text.chars().count());
            if !multiline && buffer.text.contains(['\r', '\n']) {
                self.cell.inline = false;
                self.cell.expanded = true;
                self.cell.focus = true;
            }
        }
        if multiline && buffer.text.len() >= INLINE {
            if let Some(mut state) = egui::text_edit::TextEditState::load(ui.ctx(), response.id) {
                state.clear_undoer();
            }
        }
    }

    pub(super) fn cell_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.cell.edit_on_load && self.cell.original.is_some() && self.editor.is_none() {
            let allow_inline = self.cell.edit_inline;
            self.edit_cell_mode(false, allow_inline, ctx);
        }
        if self.editor.is_some() {
            self.cell.apply |=
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
        }
        let is_literal = self.document.sql.is_none()
            && self
                .document
                .source
                .as_ref()
                .is_some_and(|s| s.options.dialect == exeditor::storage::CsvDialect::Literal);
        let tip = if is_literal {
            "Полный текст выбранной ячейки. F2 / двойной клик — редактировать, Ctrl+Enter — применить.\nРежим «Без кавычек»: нельзя вставлять разделитель или перевод строки."
        } else {
            "Полный текст выбранной ячейки. F2 / двойной клик — редактировать, Ctrl+C — копировать, Ctrl+Enter — применить."
        };
        ui.add_sized([52.0, 22.0], egui::Label::new("Ячейка"))
            .on_hover_text(tip);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if self.editor.is_some() && !self.cell.expanded {
                let enabled = self.foreground.is_none();
                self.cell.cancel |= ui
                    .add_enabled(enabled, egui::Button::new("Отмена"))
                    .clicked();
                self.cell.apply |= ui
                    .add_enabled(enabled, egui::Button::new("Применить"))
                    .clicked();
                if ui
                    .button("Редактор")
                    .on_hover_text("Открыть многострочный редактор")
                    .clicked()
                {
                    self.cell.inline = false;
                    self.cell.expanded = true;
                    self.cell.focus = true;
                    egui::text_edit::TextEditState::default()
                        .store(ctx, egui::Id::new("cell_draft"));
                }
                let box_w = ui.available_width().max(60.0);
                if self.cell.inline {
                    let mirror = self
                        .editor
                        .as_ref()
                        .map(|e| e.value.clone())
                        .unwrap_or_default();
                    let clicked = ui
                        .allocate_ui_with_layout(
                            egui::vec2(box_w, 24.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                egui::Frame::new()
                                    .fill(super::theme::INPUT_BG)
                                    .stroke((1.0, super::theme::CELL_FOCUS))
                                    .corner_radius(egui::CornerRadius::same(2))
                                    .inner_margin(egui::Margin::symmetric(6, 2))
                                    .show(ui, |ui| {
                                        let inner_w = (box_w - 14.0).max(40.0);
                                        ui.add_sized(
                                            [inner_w, 18.0],
                                            egui::Label::new(
                                                RichText::new(mirror)
                                                    .monospace()
                                                    .size(12.5)
                                                    .color(super::theme::TEXT),
                                            )
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                        )
                                        .on_hover_text(
                                            "Нажмите, чтобы продолжить редактирование здесь",
                                        )
                                        .clicked()
                                    })
                                    .inner
                            },
                        )
                        .inner;
                    if clicked {
                        self.cell.inline = false;
                        self.cell.focus = true;
                        egui::text_edit::TextEditState::default()
                            .store(ctx, egui::Id::new("cell_draft"));
                    }
                } else {
                    ui.allocate_ui_with_layout(
                        egui::vec2(box_w, 24.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| self.draft_input(ui, box_w, false),
                    );
                }
            } else {
                let editable = self.cell.original.is_some() && self.editor.is_none();
                if self.cell.original.is_none() && self.cell.chars.is_some() {
                    ui.weak("> 1 МиБ");
                }
                if ui
                    .add_enabled(editable, egui::Button::new("Изменить…"))
                    .on_hover_text("Открыть редактор ячейки (или двойной клик / F2 в таблице)")
                    .clicked()
                {
                    self.edit_cell(true, ctx);
                }
                let box_w = ui.available_width().max(60.0);
                let text = if self.cell.target.is_none() {
                    ""
                } else {
                    &self.cell.sample
                };
                let clicked = ui
                    .allocate_ui_with_layout(
                        egui::vec2(box_w, 24.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            egui::Frame::new()
                                .fill(super::theme::INPUT_BG)
                                .stroke((1.0, super::theme::BORDER))
                                .corner_radius(egui::CornerRadius::same(2))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    let inner_w = (box_w - 14.0).max(40.0);
                                    ui.add_sized(
                                        [inner_w, 18.0],
                                        egui::Label::new(
                                            RichText::new(text)
                                                .monospace()
                                                .size(12.5)
                                                .color(super::theme::TEXT),
                                        )
                                        .truncate()
                                        .sense(egui::Sense::click()),
                                    )
                                    .on_hover_text(tip)
                                    .clicked()
                                })
                                .inner
                        },
                    )
                    .inner;
                if editable && clicked {
                    self.edit_cell(false, ctx);
                }
            }
        });
    }

    pub(super) fn editor_dialog(&mut self, ctx: &egui::Context) {
        if self.editor.is_none() {
            return;
        }
        let mut open = true;
        let idle = self.foreground.is_none() && self.discard.is_none();
        let mut save = ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter));
        let cancel_key = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if self.cell.expanded {
            egui::Window::new("Редактор ячейки")
                .open(&mut open)
                .default_width(680.0)
                .collapsible(false)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(380.0)
                        .show(ui, |ui| {
                            self.draft_input(ui, f32::INFINITY, true);
                        });
                    ui.horizontal(|ui| {
                        save |= ui
                            .add_enabled(idle, egui::Button::new("Применить"))
                            .clicked();
                        if ui.add_enabled(idle, egui::Button::new("Отмена")).clicked() {
                            self.cell.cancel = true;
                        }
                        if let Some(edit) = &self.editor {
                            ui.label(format!(
                                "{} / 1 МиБ   Ctrl+Enter",
                                super::bytes(edit.value.len() as u64)
                            ));
                        }
                    });
                });
        }
        if !idle {
            return;
        }
        save |= std::mem::take(&mut self.cell.apply);
        let cancel = std::mem::take(&mut self.cell.cancel) || cancel_key;
        if cancel || !open {
            self.editor = None;
            self.cell.inline = false;
            self.cell.expanded = false;
            self.cell.pending_select = None;
            Self::surrender_edit_focus(ctx);
            self.refresh_cell();
            return;
        }
        if !save {
            return;
        }
        let validate = self.editor.clone();
        if validate
            .as_ref()
            .is_some_and(|e| e.value.len() > MAX_EDIT_BYTES)
        {
            self.error = Some("Лимит значения ячейки — 1 МиБ".into());
            self.fail_pending_switch();
            return;
        }
        if let Some((edit, source)) =
            validate.and_then(|edit| self.active_table().map(|source| (edit, source)))
        {
            let delta = self.delta.snapshot_row(edit.row);
            let filter = self.active_filter();
            self.spawn_foreground(ctx, move |_| {
                // Removing the final edit restores the exact original spelling,
                // including optional CSV quotes that an encoder would omit.
                let restored = edit.value == edit.original
                    && delta.keys().all(|&key| key == (edit.row, edit.column));
                let (edit, fields) = validate_edit(source.clone(), delta, edit)?;
                let matched = match filter {
                    Some(plan) if restored && plan.needs_record() => {
                        let mut reader = source.cursor();
                        let record = reader
                            .read_at(edit.offset)?
                            .ok_or_else(|| anyhow::anyhow!("Строка больше не существует"))?;
                        Some(plan.matches_record(source.as_ref(), record, &fields, false)?)
                    }
                    Some(plan) => Some(plan.matches_edited(source.as_ref(), &fields)?),
                    None => None,
                };
                Ok(ForegroundResult::ValidatedEdit(edit, matched))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Event, RawInput};

    fn app(ctx: &Context) -> ExeditorApp {
        ExeditorApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None)
    }

    #[test]
    fn draft_buffer_enforces_utf8_byte_boundaries_and_retains_replaced_text() {
        for (limit, scalar, bytes) in [(INLINE - 1, "я", 2), (MAX_EDIT_BYTES, "😀", 4)] {
            let mut value = scalar.repeat(limit / bytes - 1);
            let mut buffer = Limited {
                text: &mut value,
                limit,
                rejected: false,
                changed: false,
                before_delete: None,
            };
            assert_eq!(buffer.insert_text(scalar, 0), 1);
            assert_eq!(buffer.text.len(), limit / bytes * bytes);
            assert_eq!(buffer.insert_text(scalar, 0), 0);
            assert!(buffer.rejected);
            assert!(buffer.text.len() <= limit);
        }
        let mut original = "я😀x".to_owned();
        let mut buffer = Limited {
            text: &mut original,
            limit: 7,
            rejected: false,
            changed: false,
            before_delete: None,
        };
        buffer.delete_char_range(0..1);
        assert_eq!(buffer.insert_text("😀", 0), 0);
        assert!(buffer.rejected);
        assert_eq!(buffer.before_delete, Some(("я😀x".into(), false)));
    }

    #[test]
    fn large_drafts_use_multiline_and_idle_frames_do_not_recount_chars() {
        let ctx = Context::default();
        let mut app = app(&ctx);
        let target = Target {
            row: 0,
            offset: 0,
            column: 0,
        };
        for length in [INLINE - 2, INLINE, MAX_EDIT_BYTES] {
            let value = "я".repeat(length / 2);
            app.cell.target = Some(target);
            app.cell.original = Some(value.clone());
            app.refresh_cell();
            assert_eq!(app.cell.chars, Some(length / 2));
            assert!(app.cell.sample.chars().count() <= super::super::PREVIEW_CHARS + 1);
            app.edit_cell(false, &ctx);
            assert_eq!(app.cell.expanded, length >= INLINE);
            assert_eq!(app.editor.as_ref().unwrap().value, value);
        }
        app.cell.original = Some("я".into());
        app.edit_cell(false, &ctx);
        let frame = |app: &mut ExeditorApp, events| {
            let input = RawInput {
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                CentralPanel::default().show(ctx, |ui| app.draft_input(ui, 240.0, false));
            });
        };
        app.cell.chars = Some(999);
        frame(&mut app, Vec::new());
        assert_eq!(app.cell.chars, Some(999));
        frame(&mut app, vec![Event::Paste("я".repeat(INLINE / 2))]);
        assert!(app.error.take().is_some());
        assert_eq!(app.cell.chars, Some(999));
        assert_eq!(app.editor.as_ref().unwrap().value, "я");
        frame(&mut app, vec![Event::Text("😀".into())]);
        assert_eq!(app.cell.chars, Some(2));
        assert!(app.delta.is_empty());
    }
}
