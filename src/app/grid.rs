//! Two-axis viewport. Horizontal geometry never changes source column IDs.
//! Scrollbars map local pointer coordinates to absolute ranks using f64.
//! The painter receives at most one page and only visible column previews.
use super::{
    cell_bar::Target, columns::DEFAULT_WIDTH, number, preview, theme, ExeditorApp, PAGE_ROWS,
};
use anyhow::Context;
use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, CursorIcon, FontId, Rect, Sense};
use exeditor::records::{RecordCursor, RecordSource};

const GUTTER: f32 = 72.0;
const HEADER: f32 = 24.0;
const BAR: f32 = 14.0;
const HANDLE: f32 = 4.0;

/// Never allocate a scroll surface the height of the whole data set.
fn scrollbar(
    ui: &mut egui::Ui,
    rect: Rect,
    vertical: bool,
    value: f64,
    maximum: f64,
    page: f64,
) -> Option<f64> {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, theme::BAR);
    if maximum <= 0.0 {
        return None;
    }
    let id = ui.id().with(("scroll_track", vertical));
    let response = ui.interact(rect, id, Sense::click_and_drag());
    let track = if vertical {
        rect.height()
    } else {
        rect.width()
    };
    let length = (track * (page / (maximum + page)) as f32)
        .max(22.0)
        .min(track);
    let travel = track - length;
    if travel <= 0.0 {
        return None;
    }
    let start = travel * (value / maximum).clamp(0.0, 1.0) as f32;
    let thumb = if vertical {
        Rect::from_min_size(rect.min + vec2(0.0, start), vec2(BAR, length))
    } else {
        Rect::from_min_size(rect.min + vec2(start, 0.0), vec2(length, BAR))
    };
    let active = response.hovered() || response.dragged();
    painter.rect_filled(
        thumb.shrink(2.0),
        2.0,
        if active {
            Color32::from_gray(128)
        } else {
            Color32::from_gray(86)
        },
    );
    if response.is_pointer_button_down_on() || response.clicked() || response.dragged() {
        let p = response.interact_pointer_pos()?;
        let distance = |p: egui::Pos2| {
            if vertical {
                p.y - rect.top()
            } else {
                p.x - rect.left()
            }
        };
        let offset = ui.data_mut(|d| d.get_temp::<f32>(id));
        let pressed = ui.input(|i| i.pointer.any_pressed());
        let offset = match offset {
            Some(value) if !pressed && !response.clicked() => value,
            _ => {
                let from = ui.input(|i| i.pointer.press_origin()).unwrap_or(p);
                let bias = if thumb.contains(from) {
                    distance(from) - start
                } else {
                    length * 0.5
                };
                ui.data_mut(|d| d.insert_temp(id, bias));
                bias
            }
        };
        return Some(
            (f64::from(distance(p) - offset) / f64::from(travel)).clamp(0.0, 1.0) * maximum,
        );
    }
    None
}

impl ExeditorApp {
    /// Keep a full page in memory while the viewport moves inside it. When
    /// scrolling up, read preceding records too, not one new page per row.
    pub(super) fn navigate(&mut self, rank: u64, ctx: &egui::Context) {
        let next_page = self
            .grid
            .page_for_rank(rank, self.available_rows(), self.page_start);
        self.jump = (self.grid.top + 1).to_string();
        if let Some(start) = next_page {
            self.page_start = start;
            self.request_page(ctx);
        }
        ctx.request_repaint();
    }

    pub(super) fn table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (outer, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        if outer.width() <= GUTTER + BAR || outer.height() <= HEADER + BAR {
            return;
        }
        let row_h = self.profile.row_density.height();
        let body = Rect::from_min_max(outer.min + vec2(GUTTER, HEADER), outer.max - vec2(BAR, BAR));
        let height = ((body.height() / row_h).ceil() as usize).clamp(1, PAGE_ROWS);
        self.grid.height = height;
        let available = self.available_rows();
        let width = self
            .page
            .as_ref()
            .and_then(|p| p.rows.iter().map(|r| r.column_count).max())
            .unwrap_or(0)
            .max(self.headings.len());
        self.grid.observe(width);
        let mut top = self.grid.top.min(available.saturating_sub(1));
        let ymax = available.saturating_sub(height as u64);
        let xmax = (self.grid.content_width() - body.width()).max(0.0);
        let v = Rect::from_min_max(
            pos2(body.right(), body.top()),
            pos2(outer.right(), body.bottom()),
        );
        let h = Rect::from_min_max(
            pos2(body.left(), body.bottom()),
            pos2(body.right(), outer.bottom()),
        );
        if let Some(y) = scrollbar(ui, v, true, top as f64, ymax as f64, height as f64) {
            top = y.round() as u64;
        }
        if let Some(x) = scrollbar(
            ui,
            h,
            false,
            self.grid.x as f64,
            xmax as f64,
            body.width() as f64,
        ) {
            self.grid.x = x as f32;
        }
        if ui.rect_contains_pointer(outer) && self.grid.resize.is_none() {
            let delta = ui.input(|i| i.smooth_scroll_delta);
            if delta.x != 0.0 {
                self.grid.x = (self.grid.x - delta.x).clamp(0.0, xmax);
            }
            if delta.y != 0.0 {
                self.grid.wheel -= delta.y / row_h;
                let rows = self.grid.wheel.trunc() as i64;
                self.grid.wheel -= rows as f32;
                if rows != 0 {
                    top = top.saturating_add_signed(rows).min(ymax);
                }
            }
        }
        let projection_changed = self.grid.ensure_projection(body.width());
        let previous = self.page_start;
        if top != self.grid.top
            || top < self.page_start
            || top.saturating_add(height as u64).min(available)
                > self.page_start.saturating_add(PAGE_ROWS as u64)
        {
            self.navigate(top, ctx);
        }
        if projection_changed && previous == self.page_start {
            self.request_page(ctx);
        }
        let painter = ui.painter();
        painter.rect_filled(
            Rect::from_min_max(outer.min, pos2(body.left(), body.bottom())),
            0.0,
            theme::HEAD,
        );
        painter.rect_filled(
            Rect::from_min_max(outer.min, pos2(body.right(), body.top())),
            0.0,
            theme::HEAD,
        );
        painter.text(
            pos2(outer.left() + GUTTER * 0.5, outer.top() + HEADER * 0.5),
            Align2::CENTER_CENTER,
            "Строка",
            FontId::proportional(12.0),
            theme::RULE,
        );
        self.headers(ui, body, ctx);
        if self.grid.visible.is_empty() && !self.grid.columns.is_empty() {
            if ui
                .put(
                    Rect::from_center_size(body.center(), vec2(215.0, 30.0)),
                    egui::Button::new("Показать столбцы…"),
                )
                .clicked()
            {
                self.grid.show_columns = true;
            }
            return;
        }
        self.paint_body(ui, body, ctx);
    }

    fn headers(&mut self, ui: &mut egui::Ui, body: Rect, ctx: &egui::Context) {
        let area = Rect::from_min_max(body.left_top() - vec2(0.0, HEADER), body.right_top());
        if let Some((id, base)) = self.grid.resize {
            let pointer = ui.input(|i| {
                (
                    i.pointer.primary_down(),
                    i.pointer.press_origin(),
                    i.pointer.interact_pos(),
                )
            });
            if let (true, Some(origin), Some(now)) = pointer {
                self.grid.resize_column(id, base + now.x - origin.x);
                ctx.set_cursor_icon(CursorIcon::ResizeHorizontal);
            } else {
                self.grid.resize = None;
                self.mark_profile_dirty();
            }
        }
        for pos in self.grid.range(body.width()) {
            let Some(&id) = self.grid.visible.get(pos) else {
                break;
            };
            let x = body.left() + self.grid.edges[pos] - self.grid.x;
            let w = self.grid.columns[id].width;
            let rect = Rect::from_min_size(pos2(x, area.top()), vec2(w, HEADER));
            if !area.intersects(rect) {
                continue;
            }
            let key = ui.id().with((self.grid.session, "header", id));
            let handle = Rect::from_center_size(rect.right_center(), vec2(2.0 * HANDLE, HEADER));
            if area.intersects(handle) {
                let grip = ui
                    .interact(area.intersect(handle), key.with("width"), Sense::drag())
                    .on_hover_cursor(CursorIcon::ResizeHorizontal);
                if grip.drag_started() {
                    self.grid.resize = Some((id, w));
                }
            }
            let hit = rect.shrink2(vec2(HANDLE, 0.0)).intersect(area);
            if !hit.is_positive() {
                continue;
            }
            let response = ui.interact(hit, key, Sense::click());
            if response.clicked() {
                self.grid.selected_col = (self.grid.selected_col != Some(id)).then_some(id);
                ctx.request_repaint();
            }
            let selected = self.grid.selected_col == Some(id);
            let fill = if selected {
                theme::HEADER_SELECTED
            } else if response.hovered() || self.cell.target.is_some_and(|t| t.column == id) {
                Color32::from_gray(72)
            } else {
                theme::HEAD
            };
            let painter = ui.painter().with_clip_rect(area.intersect(rect));
            painter.rect_filled(rect, 0.0, fill);
            let name = self.column_name(id);
            let sort_mark = self.sort.view().and_then(|v| {
                let keys = &v.order().spec().keys;
                keys.iter()
                    .position(|k| k.column == id)
                    .map(|p| (keys.len() > 1, p, keys[p].direction))
            });
            let mut label = if self.headings.get(id).is_some_and(|h| !h.is_empty()) {
                let reserve = if sort_mark.is_some() { 44.0 } else { 28.0 };
                let limit = ((w - reserve).max(16.0) / 7.5) as usize;
                format!("{} · {}", id + 1, theme::short(&name, limit))
            } else {
                (id + 1).to_string()
            };
            if let Some((multi, idx, _)) = sort_mark {
                if multi {
                    label.push_str(&format!(" #{}", idx + 1));
                }
            }
            let header_fg = if selected { theme::INK } else { theme::TEXT };
            let text_pos = if sort_mark.is_some() {
                pos2(rect.center().x - 6.0, rect.center().y)
            } else {
                rect.center()
            };
            painter.text(
                text_pos,
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(13.0),
                header_fg,
            );
            if let Some((_, _, dir)) = sort_mark {
                theme::draw_triangle_v(
                    &painter,
                    pos2(rect.right() - 12.0, rect.center().y),
                    4.2,
                    dir == exeditor::sort::Direction::Asc,
                    header_fg,
                );
            }
            painter.vline(rect.right() - 0.5, rect.y_range(), (1.0, theme::LINE));
            response.context_menu(|ui| self.column_menu(ui, id, ctx));
            response.on_hover_text(name);
        }
        ui.painter()
            .hline(area.x_range(), area.bottom(), (1.0, theme::RULE));
    }

    fn paint_body(&mut self, ui: &mut egui::Ui, body: Rect, ctx: &egui::Context) {
        let page = self
            .page
            .as_ref()
            .filter(|p| p.start == self.page_start && p.filtered == self.filter);
        let Some(page) = page else {
            ui.painter().text(
                body.center(),
                Align2::CENTER_CENTER,
                "Загрузка…",
                FontId::proportional(15.0),
                theme::RULE,
            );
            return;
        };
        if page.rows.is_empty() {
            let message = if self.filter {
                "Нет совпадений"
            } else if page.eof {
                "Нет строк данных"
            } else {
                "Загрузка…"
            };
            ui.painter().text(
                body.center(),
                Align2::CENTER_CENTER,
                message,
                FontId::proportional(15.0),
                theme::RULE,
            );
            return;
        }
        let start = self
            .grid
            .top
            .saturating_sub(page.start)
            .min(PAGE_ROWS as u64) as usize;
        let rows = page.rows.iter().skip(start).take(self.grid.height);
        let mut matches = [false; PAGE_ROWS];
        if let Some(search) = self.search_state.as_ref().filter(|_| !self.filter) {
            let data = search.lock().unwrap_or_else(|e| e.into_inner());
            for (hit, row) in matches.iter_mut().zip(rows.clone()) {
                *hit = data.bitmap.get(row.number) == Some(true);
            }
        }
        let response = ui.interact(
            body,
            ui.id().with(("cells", self.grid.session)),
            Sense::click(),
        );
        let click = response
            .interact_pointer_pos()
            .filter(|_| response.clicked());
        let range = self.grid.range(body.width());
        let mut selection = None;
        let mut inline_rect = None;
        let row_h = self.profile.row_density.height();
        let painter = ui.painter().with_clip_rect(body);
        let font = FontId::monospace(self.profile.row_density.font_size());
        for (i, row) in rows.enumerate() {
            let y = body.top() + i as f32 * row_h;
            let rect = Rect::from_min_size(pos2(body.left(), y), vec2(body.width(), row_h));
            let active = self.cell.target.is_some_and(|t| t.row == row.number);
            if matches[i] {
                painter.rect_filled(rect, 0.0, theme::MATCH_BG);
            } else if active {
                painter.rect_filled(rect, 0.0, theme::ACTIVE);
            }
            painter.hline(rect.x_range(), rect.bottom(), (0.5, theme::GRID_ROW_LINE));
            ui.painter()
                .with_clip_rect(Rect::from_min_max(
                    body.min - vec2(GUTTER, 0.0),
                    body.left_bottom(),
                ))
                .text(
                    pos2(body.left() - 6.0, rect.center().y),
                    Align2::RIGHT_CENTER,
                    number(row.number + 1),
                    FontId::monospace(11.5),
                    if matches[i] {
                        Color32::GOLD
                    } else if active {
                        theme::SELECTED
                    } else {
                        theme::RULE
                    },
                );
            for pos in range.clone() {
                let id = self.grid.visible[pos];
                let col = &self.grid.columns[id];
                let x = body.left() + self.grid.edges[pos] - self.grid.x;
                let r = Rect::from_min_size(pos2(x, y), vec2(col.width, row_h));
                if !body.intersects(r) {
                    continue;
                }
                let target = Target {
                    row: row.number,
                    offset: row.offset,
                    column: id,
                };
                let is_inline = self.cell.inline
                    && !self.cell.expanded
                    && self
                        .editor
                        .as_ref()
                        .is_some_and(|e| e.row == row.number && e.column == id);
                let current = self.cell.target == Some(target);
                let col_selected = self.grid.selected_col == Some(id);
                let highlighted = current || col_selected;
                if is_inline {
                    painter.rect_filled(r, 0.0, theme::INPUT_BG);
                    painter.rect_stroke(r, 0.0, (1.5, theme::CELL_FOCUS), egui::StrokeKind::Inside);
                    inline_rect = Some(r.shrink2(vec2(1.0, 1.0)));
                    continue;
                }
                if highlighted {
                    painter.rect_filled(r, 0.0, theme::SELECTED);
                }
                if current {
                    painter.rect_stroke(r, 0.0, (1.5, theme::CELL_FOCUS), egui::StrokeKind::Inside);
                }
                if id >= row.column_count {
                    continue;
                }
                let Ok(slot) = page.columns.binary_search(&id) else {
                    continue;
                };
                let Some(sample) = row.cells.get(slot) else {
                    continue;
                };
                if click.is_some_and(|p| r.contains(p)) {
                    selection = Some((target, sample.clone(), row.truncated[slot]));
                }
                let edited = self.delta.get(row.number, id).map(preview);
                let (value, clipped) = edited
                    .as_ref()
                    .map(|(s, cut)| (s.as_str(), *cut))
                    .unwrap_or((sample.as_str(), row.truncated[slot]));
                let on_light = highlighted || (active && !matches[i]);
                let color = if on_light {
                    theme::INK
                } else if edited.is_some() {
                    theme::EDITED_TEXT
                } else {
                    theme::TEXT
                };
                let inner = r.shrink2(vec2(6.0, 0.0));
                let x = match col.align {
                    Align::Min => inner.left(),
                    Align::Center => inner.center().x,
                    Align::Max => inner.right(),
                };
                let draw = painter.with_clip_rect(inner);
                draw.text(
                    pos2(x, inner.center().y),
                    Align2([col.align, Align::Center]),
                    value,
                    font.clone(),
                    color,
                );
                if clipped {
                    draw.text(
                        inner.right_center(),
                        Align2::RIGHT_CENTER,
                        "…",
                        font.clone(),
                        color,
                    );
                }
            }
        }
        for pos in range {
            let x = body.left() + self.grid.edges[pos + 1] - self.grid.x;
            painter.vline(x, body.y_range(), (1.0, theme::LINE));
        }
        if let Some(rect) = inline_rect {
            let clip = body.intersect(ui.clip_rect());
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            child.set_clip_rect(clip);
            self.inline_cell_input(&mut child, rect, font, ctx);
        }
        if let Some((target, sample, clipped)) = selection {
            // Only treat a double-click as edit when it lands on the already selected cell;
            // rapid single-clicks across two different cells share the same body widget ID.
            let edit = response.double_clicked() && self.cell.target == Some(target);
            self.select_cell(target, &sample, clipped, edit, ctx);
        }
    }

    /// Headings in the grid may be shortened or contain visible newline
    /// markers. Copy the original field, with the same bound as the cell bar.
    fn copy_heading(&mut self, id: usize, ctx: &egui::Context) {
        if let Some(sql) = &self.document.sql {
            if let Some(name) = sql.table().columns().get(id) {
                ctx.copy_text(name.clone());
            }
        } else if !self.document.header || id >= self.headings.len() {
            ctx.copy_text(self.column_name(id));
        } else if let Some(value) = self.delta.get(0, id) {
            ctx.copy_text(value.to_owned());
        } else if let Some(source) = self.document.source.clone() {
            self.spawn_foreground(ctx, move |_| {
                source.validate()?;
                let mut reader = source.cursor();
                let record = reader.read_at(0)?.context("Нет заголовка")?;
                let mut fields = source.decode(record)?;
                let text = fields.get_mut(id).context("Нет названия столбца")?;
                anyhow::ensure!(
                    text.len() <= super::MAX_EDIT_BYTES,
                    "Имя столбца больше 1 МиБ"
                );
                Ok(super::ForegroundResult::CopyName(std::mem::take(text)))
            });
        }
    }

    fn column_menu(&mut self, ui: &mut egui::Ui, id: usize, ctx: &egui::Context) {
        ui.set_min_width(215.0);
        if ui
            .add_enabled(
                self.cell_value().is_some(),
                egui::Button::new("Копировать ячейку").frame(false),
            )
            .clicked()
        {
            self.copy_selected_cell(ctx);
            ui.close_menu();
        }
        if ui
            .add_enabled(
                self.foreground.is_none(),
                egui::Button::new("Копировать имя столбца").frame(false),
            )
            .clicked()
        {
            self.copy_heading(id, ctx);
            ui.close_menu();
        }
        ui.separator();
        if ui
            .add(egui::Button::new("Скрыть столбец").frame(false))
            .clicked()
        {
            self.grid.columns[id].hidden = true;
            self.grid.rebuild();
            self.mark_profile_dirty();
            ui.close_menu();
        }
        if ui
            .add(egui::Button::new("Раскрыть столбцы…").frame(false))
            .clicked()
        {
            self.grid.show_columns = true;
            ui.close_menu();
        }
        if ui
            .add(egui::Button::new("Сбросить ширину столбца").frame(false))
            .clicked()
        {
            self.grid.resize_column(id, DEFAULT_WIDTH);
            self.mark_profile_dirty();
            ui.close_menu();
        }
        ui.separator();
        for (align, label) in [
            (Align::Min, "Выровнять по левому краю"),
            (Align::Center, "Выровнять по центру"),
            (Align::Max, "Выровнять по правому краю"),
        ] {
            if ui
                .selectable_value(&mut self.grid.columns[id].align, align, label)
                .clicked()
            {
                self.mark_profile_dirty();
                ui.close_menu();
            }
        }
        ui.separator();
        ui.menu_button("Быстрый фильтр по столбцу…", |ui| {
            let input = ui.add(
                egui::TextEdit::singleline(&mut self.quick.text)
                    .hint_text("Текст или шаблон")
                    .char_limit(exeditor::filter::MAX_VALUE_BYTES),
            );
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| self.quick.flags(ui));
            let enabled = self.can_query() && !self.quick.text.is_empty();
            if ui
                .add_enabled(enabled, egui::Button::new("Применить фильтр"))
                .clicked()
                || enabled && enter
            {
                self.grid.selected_col = Some(id);
                self.quick_query(true, ctx);
                ui.close_menu();
            }
        });
        ui.separator();
        ui.menu_button("Сортировка", |ui| {
            ui.set_min_width(240.0);
            self.sort_buttons(ui, Some(id), true);
            if ui
                .add(egui::Button::new("По нескольким столбцам…").frame(false))
                .clicked()
            {
                self.panels.sort = true;
                ui.close_menu();
            }
        });
    }

    pub(super) fn columns_dialog(&mut self, ctx: &egui::Context) {
        if !self.grid.show_columns {
            return;
        }
        let mut open = true;
        let mut changed = false;
        let mut extra_changed = None;
        let is_csv_header = self.document.sql.is_none() && self.document.header;
        egui::Window::new("Видимые столбцы")
            .open(&mut open)
            .default_width(340.0)
            .show(ctx, |ui| {
                ui.label("Скрытые столбцы по-прежнему участвуют в поиске, сортировке и экспорте.");
                if is_csv_header {
                    let mut extra = self.extra_columns;
                    if ui
                        .checkbox(&mut extra, "Показывать дополнительные столбцы")
                        .on_hover_text(
                            "Показывать столбцы сверх заголовка, если в строках больше полей",
                        )
                        .changed()
                    {
                        extra_changed = Some(extra);
                    }
                }
                ui.horizontal(|ui| {
                    for (title, hidden) in [("Все", false), ("Снять", true)] {
                        if ui.button(title).clicked() {
                            for col in &mut self.grid.columns {
                                col.hidden = hidden;
                            }
                            changed = true;
                        }
                    }
                });
                egui::ScrollArea::vertical().max_height(380.0).show_rows(
                    ui,
                    21.0,
                    self.grid.columns.len(),
                    |ui, range| {
                        for id in range {
                            let mut visible = !self.grid.columns[id].hidden;
                            let extra_tag =
                                if self.grid.max_visible_cols.is_some_and(|cap| id >= cap) {
                                    " (доп.)"
                                } else {
                                    ""
                                };
                            let label = format!(
                                "{} · {}{extra_tag}",
                                id + 1,
                                theme::short(&self.column_name(id), 34)
                            );
                            if ui.checkbox(&mut visible, label).changed() {
                                self.grid.columns[id].hidden = !visible;
                                changed = true;
                            }
                        }
                    },
                );
            });
        if let Some(extra) = extra_changed {
            self.set_extra_columns(extra);
            ctx.request_repaint();
        }
        if changed {
            self.grid.rebuild();
            self.mark_profile_dirty();
            ctx.request_repaint();
        }
        self.grid.show_columns = open;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn logical_navigation_keeps_exact_ranks_above_pointer_precision() {
        let far = (1_u64 << 53) + 127;
        let available = (1_u64 << 54) + 301;
        let mut grid = super::super::columns::GridState {
            height: 24,
            ..Default::default()
        };
        let start = grid.page_for_rank(far, available, 0).unwrap();
        assert_eq!(grid.top, far);
        assert_eq!(start, far - 52);
        for rank in [far + 1, far + 2, far + 52] {
            assert_eq!(grid.page_for_rank(rank, available, start), None);
            assert_eq!(grid.top, rank);
        }
        assert_eq!(
            grid.page_for_rank(far + 53, available, start),
            Some(far + 1)
        );
        assert_eq!(
            grid.page_for_rank(far - 53, available, start),
            Some(far - 105)
        );
        assert_eq!(
            grid.page_for_rank(u64::MAX, u64::MAX, start),
            Some(u64::MAX - 53)
        );
        assert_eq!(grid.top, u64::MAX - 1);
        assert_eq!(grid.page_for_rank(u64::MAX, 0, start), Some(0));
        assert_eq!(grid.top, 0);
    }
}
