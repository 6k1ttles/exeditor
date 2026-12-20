//! Unified dark desktop theme with EmEditor-style mint-green selection and
//! vector icon painters that avoid missing-glyph boxes in built-in fonts.
use eframe::egui::{self, pos2, vec2, Color32, CornerRadius, FontId, Pos2, Rect, Stroke, Vec2};

pub(super) const ACCENT: Color32 = Color32::from_rgb(48, 128, 214);
pub(super) const ACTIVE_BG: Color32 = Color32::from_rgb(36, 74, 115);
pub(super) const ACTIVE_BORDER: Color32 = Color32::from_rgb(86, 162, 240);
pub(super) const TEXT: Color32 = Color32::from_rgb(232, 234, 237);
pub(super) const MUTED: Color32 = Color32::from_rgb(164, 170, 179);
pub(super) const PAPER: Color32 = Color32::from_rgb(43, 45, 48);
pub(super) const SURFACE: Color32 = Color32::from_rgb(54, 57, 62);
pub(super) const INPUT_BG: Color32 = Color32::from_rgb(28, 29, 32);
pub(super) const BAR: Color32 = Color32::from_rgb(34, 36, 39);
pub(super) const RULE: Color32 = Color32::from_rgb(66, 69, 75);
pub(super) const BORDER: Color32 = Color32::from_rgb(92, 96, 104);
pub(super) const GRID: Color32 = Color32::from_rgb(38, 37, 32);
pub(super) const GRID_ROW_LINE: Color32 = Color32::from_rgb(56, 54, 47);
pub(super) const HEAD: Color32 = Color32::from_rgb(30, 30, 28);
pub(super) const HEADER_SELECTED: Color32 = Color32::from_rgb(186, 232, 196);
pub(super) const LINE: Color32 = Color32::from_rgb(104, 104, 96);
pub(super) const ACTIVE: Color32 = Color32::from_rgb(214, 244, 218);
pub(super) const SELECTED: Color32 = Color32::from_rgb(204, 255, 204);
pub(super) const CELL_FOCUS: Color32 = Color32::from_rgb(25, 143, 85);
pub(super) const MATCH_BG: Color32 = Color32::from_rgb(86, 70, 30);
pub(super) const INK: Color32 = Color32::from_rgb(9, 37, 26);
pub(super) const CHECK_GREEN: Color32 = Color32::from_rgb(72, 204, 124);
pub(super) const ERROR_TEXT: Color32 = Color32::from_rgb(255, 128, 116);
pub(super) const WARN_TEXT: Color32 = Color32::from_rgb(245, 188, 92);
pub(super) const EDITED_TEXT: Color32 = Color32::from_rgb(115, 234, 213);
pub(super) const LINK_TEXT: Color32 = Color32::from_rgb(114, 184, 255);

pub(super) fn install(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = PAPER;
    style.visuals.window_fill = PAPER;
    style.visuals.extreme_bg_color = INPUT_BG;
    style.visuals.faint_bg_color = BAR;
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.window_corner_radius = CornerRadius::same(3);
    style.visuals.menu_corner_radius = CornerRadius::same(2);
    style.visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    style.visuals.popup_shadow = egui::Shadow {
        offset: [2, 3],
        blur: 8,
        spread: 0,
        color: Color32::from_black_alpha(120),
    };
    style.visuals.selection.bg_fill = ACTIVE_BG;
    style.visuals.selection.stroke = Stroke::new(1.0_f32, ACTIVE_BORDER);

    let flat = CornerRadius::same(2);
    style.visuals.widgets.noninteractive.corner_radius = flat;
    style.visuals.widgets.noninteractive.bg_fill = PAPER;
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, RULE);
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);

    style.visuals.widgets.inactive.corner_radius = flat;
    style.visuals.widgets.inactive.weak_bg_fill = SURFACE;
    style.visuals.widgets.inactive.bg_fill = SURFACE;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);

    style.visuals.widgets.hovered.corner_radius = flat;
    style.visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(68, 74, 84);
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(68, 74, 84);
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACTIVE_BORDER);
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);

    style.visuals.widgets.active.corner_radius = flat;
    style.visuals.widgets.active.weak_bg_fill = ACTIVE_BG;
    style.visuals.widgets.active.bg_fill = ACTIVE_BG;
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACTIVE_BORDER);
    style.visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);

    style.visuals.widgets.open.corner_radius = flat;
    style.visuals.widgets.open.weak_bg_fill = ACTIVE_BG;
    style.visuals.widgets.open.bg_fill = ACTIVE_BG;
    style.visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACTIVE_BORDER);
    style.visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);

    style.spacing.item_spacing = vec2(6.0, 4.0);
    style.spacing.interact_size.y = 23.0;
    style.spacing.button_padding = vec2(8.0, 3.0);
    style.spacing.menu_margin = egui::Margin::same(5);
    style.spacing.combo_height = 260.0;
    for text in [egui::TextStyle::Button, egui::TextStyle::Body] {
        style.text_styles.insert(text, FontId::proportional(13.0));
    }
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(11.5));
    ctx.set_style(style);
}

/// Draw a full-width crisp 1px horizontal divider.
pub(super) fn divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0_f32, RULE));
}

/// Draw a vertical separator between logical toolbar or status groups.
pub(super) fn vsep(ui: &mut egui::Ui, height: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(10.0, height), egui::Sense::hover());
    ui.painter().vline(
        rect.center().x,
        rect.y_range().shrink(3.0),
        Stroke::new(1.0_f32, BORDER),
    );
}

/// Crisp vector right arrow (`->`).
pub(super) fn draw_arrow_right(p: &egui::Painter, c: Pos2, half: f32, color: Color32) {
    let s = Stroke::new(1.4_f32, color);
    p.line_segment([pos2(c.x - half, c.y), pos2(c.x + half, c.y)], s);
    p.line_segment(
        [
            pos2(c.x + half * 0.2, c.y - half * 0.7),
            pos2(c.x + half, c.y),
        ],
        s,
    );
    p.line_segment(
        [
            pos2(c.x + half * 0.2, c.y + half * 0.7),
            pos2(c.x + half, c.y),
        ],
        s,
    );
}

/// Crisp vector vertical arrow (up or down).
pub(super) fn draw_arrow_v(p: &egui::Painter, c: Pos2, half: f32, up: bool, color: Color32) {
    let s = Stroke::new(1.4_f32, color);
    let tip_y = if up { c.y - half } else { c.y + half };
    let tail_y = if up { c.y + half } else { c.y - half };
    let wing_y = if up {
        c.y - half * 0.2
    } else {
        c.y + half * 0.2
    };
    p.line_segment([pos2(c.x, tail_y), pos2(c.x, tip_y)], s);
    p.line_segment([pos2(c.x - half * 0.65, wing_y), pos2(c.x, tip_y)], s);
    p.line_segment([pos2(c.x + half * 0.65, wing_y), pos2(c.x, tip_y)], s);
}

/// Crisp up/down triangle arrow used in Find buttons and sorted column headers.
pub(super) fn draw_triangle_v(p: &egui::Painter, c: Pos2, half: f32, up: bool, color: Color32) {
    let pts = if up {
        vec![
            pos2(c.x, c.y - half * 0.75),
            pos2(c.x - half, c.y + half * 0.65),
            pos2(c.x + half, c.y + half * 0.65),
        ]
    } else {
        vec![
            pos2(c.x - half, c.y - half * 0.65),
            pos2(c.x + half, c.y - half * 0.65),
            pos2(c.x, c.y + half * 0.75),
        ]
    };
    p.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Crisp checkmark icon.
pub(super) fn draw_check(p: &egui::Painter, c: Pos2, size: f32, color: Color32) {
    let s = Stroke::new(1.8_f32, color);
    p.line_segment(
        [
            pos2(c.x - size * 0.45, c.y + size * 0.05),
            pos2(c.x - size * 0.1, c.y + size * 0.4),
        ],
        s,
    );
    p.line_segment(
        [
            pos2(c.x - size * 0.1, c.y + size * 0.4),
            pos2(c.x + size * 0.48, c.y - size * 0.38),
        ],
        s,
    );
}

/// Crisp cross icon for Reset Sort.
pub(super) fn draw_cross(p: &egui::Painter, c: Pos2, half: f32, color: Color32) {
    let s = Stroke::new(1.5_f32, color);
    p.line_segment(
        [pos2(c.x - half, c.y - half), pos2(c.x + half, c.y + half)],
        s,
    );
    p.line_segment(
        [pos2(c.x + half, c.y - half), pos2(c.x - half, c.y + half)],
        s,
    );
}

/// Shared background frame for custom vector toolbar icon buttons.
pub(super) fn icon_button_rect(
    ui: &mut egui::Ui,
    size: Vec2,
    enabled: bool,
    active: bool,
) -> (egui::Response, Rect, Color32) {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let hovered = enabled && resp.hovered();
    let (fill, stroke, fg) = if !enabled {
        (Color32::TRANSPARENT, Stroke::NONE, Color32::from_gray(102))
    } else if active {
        (
            ACTIVE_BG,
            Stroke::new(1.0_f32, ACTIVE_BORDER),
            Color32::WHITE,
        )
    } else if hovered {
        (
            Color32::from_rgb(68, 74, 84),
            Stroke::new(1.0_f32, ACTIVE_BORDER),
            Color32::WHITE,
        )
    } else {
        (SURFACE, Stroke::new(1.0_f32, BORDER), TEXT)
    };
    if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
        ui.painter().rect(
            rect,
            CornerRadius::same(2),
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
    (resp, rect, fg)
}

/// Avoid one long identifier pushing the toolbar off screen.
pub(super) fn short(value: &str, limit: usize) -> String {
    let mut it = value.chars();
    let mut label: String = it.by_ref().take(limit).collect();
    if it.next().is_some() {
        label.push('…');
    }
    label
}
