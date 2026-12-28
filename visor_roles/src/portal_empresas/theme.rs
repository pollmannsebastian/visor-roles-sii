//! Dark Slate Técnico / HUD Profesional de Escritorio (`egui 0.31`).

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, StrokeKind, Vec2};

// 1. Paleta base (Dark Slate)
pub const BG_DEEP: Color32 = Color32::from_rgb(12, 16, 24);         // #0C1018
pub const BG_TOPBAR: Color32 = Color32::from_rgb(15, 23, 36);       // #0F1724
pub const BORDER_TOPBAR: Color32 = Color32::from_rgb(39, 51, 70);   // #273346
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(18, 24, 34);      // #121822
pub const BG_CARD: Color32 = Color32::from_rgb(20, 27, 38);         // #141B26
pub const BG_CARD_ALT: Color32 = Color32::from_rgb(25, 34, 48);     // striped row alt
pub const BORDER_CARD: Color32 = Color32::from_rgb(51, 65, 85);     // #334155
pub const BG_GRID_DOT: Color32 = Color32::from_rgb(27, 36, 54);     // #1B2436

// Overlays translúcidos (#0F172A @ 82%)
pub const BG_HUD: Color32 = Color32::from_rgba_premultiplied(12, 19, 34, 209);

// Contenedores sutiles de éxito / caché lista
pub const BG_SUCCESS: Color32 = Color32::from_rgb(14, 26, 28);      // #0E1A1C
#[allow(dead_code)]
pub const BORDER_SUCCESS: Color32 = Color32::from_rgb(35, 86, 75);  // #23564B

// Textos
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);   // #F1F5F9
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(203, 213, 225); // #CBD5E1
pub const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);     // #94A3B8

// 2. Acentos semánticos
pub const ACCENT_CTA: Color32 = Color32::from_rgb(37, 99, 235);         // #2563EB
pub const ACCENT_FOCUS: Color32 = Color32::from_rgb(56, 189, 248);      // #38BDF8
pub const ACCENT_CYAN: Color32 = Color32::from_rgb(34, 211, 238);       // #22D3EE
pub const TOGGLE_ACTIVE: Color32 = Color32::from_rgb(14, 116, 144);     // #0E7490
pub const TOGGLE_ACTIVE_ALT: Color32 = Color32::from_rgb(8, 145, 178);  // #0891B2
pub const ACCENT_SUCCESS: Color32 = Color32::from_rgb(52, 211, 153);    // #34D399
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(250, 204, 21);      // #FACC15
#[allow(dead_code)]
pub const ACCENT_AMBER_ALT: Color32 = Color32::from_rgb(251, 191, 36);  // #FBBF24
pub const TOGGLE_AMBER: Color32 = Color32::from_rgb(180, 83, 9);        // #B45309
pub const ACCENT_DANGER: Color32 = Color32::from_rgb(185, 28, 28);      // #B91C1C
pub const TEXT_ERROR: Color32 = Color32::from_rgb(248, 113, 113);       // #F87171
pub const ACCENT_TEAL: Color32 = Color32::from_rgb(45, 212, 191);       // #2DD4BF
pub const ACCENT_TEAL_DARK: Color32 = Color32::from_rgb(15, 118, 110);  // #0F766E

// 3. Geometría
pub const RADIUS_CONTROL: u8 = 5;
pub const RADIUS_SUB: u8 = 7;
pub const RADIUS_WINDOW: u8 = 8;
pub const RADIUS_CARD: u8 = 10;

pub const CARD_MARGIN: i8 = 14;
pub const WINDOW_MARGIN: i8 = 12;

#[allow(dead_code)]
pub fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CARD;
    visuals.panel_fill = BG_DEEP;
    visuals.extreme_bg_color = BG_DEEP;
    visuals.faint_bg_color = BG_CARD_ALT;
    visuals.striped = true;
    visuals.window_corner_radius = CornerRadius::same(RADIUS_WINDOW);
    visuals.menu_corner_radius = CornerRadius::same(RADIUS_SUB);
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER_CARD);
    visuals.window_shadow = egui::Shadow::NONE;
    visuals.popup_shadow = egui::Shadow::NONE;

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_CARD);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    visuals.widgets.inactive.bg_fill = BG_CARD_ALT;
    visuals.widgets.inactive.weak_bg_fill = BG_CARD_ALT;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_CARD);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_FOCUS);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    visuals.widgets.active.bg_fill = TOGGLE_ACTIVE;
    visuals.widgets.active.weak_bg_fill = TOGGLE_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(56, 189, 248, 55);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_FOCUS);

    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.5);
    style.spacing.button_padding = Vec2::new(9.0, 5.0);
    style.spacing.window_margin = Margin::same(WINDOW_MARGIN);
    style.spacing.indent = 14.0;
    ctx.set_style(style);
}

pub fn topbar_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(BG_TOPBAR)
        .stroke(Stroke::new(0.0_f32, Color32::TRANSPARENT))
        .inner_margin(Margin::symmetric(12, 8))
}

pub fn sidebar_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(BG_SIDEBAR)
        .inner_margin(Margin::same(10))
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_CARD))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(CARD_MARGIN))
}

pub fn sub_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(BG_DEEP)
        .stroke(Stroke::new(1.0_f32, BORDER_TOPBAR))
        .corner_radius(CornerRadius::same(RADIUS_SUB))
        .inner_margin(Margin::symmetric(10, 7))
}

pub fn hud_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(BG_HUD)
        .stroke(Stroke::new(1.0_f32, BORDER_CARD))
        .corner_radius(CornerRadius::same(RADIUS_WINDOW))
        .inner_margin(Margin::symmetric(10, 7))
}

#[allow(dead_code)]
pub fn success_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(BG_SUCCESS)
        .stroke(Stroke::new(1.0_f32, BORDER_SUCCESS))
        .corner_radius(CornerRadius::same(RADIUS_SUB))
        .inner_margin(Margin::symmetric(10, 6))
}

pub fn section_title(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).size(12.5).strong().color(ACCENT_FOCUS));
}

pub fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 28);
    let border = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 115);
    egui::Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(RADIUS_CONTROL))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).strong().color(color));
        });
}

pub fn toggle_btn(ui: &mut egui::Ui, active: bool, label: &str, active_bg: Color32) -> egui::Response {
    let fill = if active { active_bg } else { BG_CARD_ALT };
    let border = if active { ACCENT_CYAN } else { BORDER_CARD };
    let fg = if active { Color32::WHITE } else { TEXT_SECONDARY };
    let btn = egui::Button::new(RichText::new(label).size(11.5).strong().color(fg))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(RADIUS_CONTROL));
    ui.add(btn)
}

pub fn cta_btn(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).size(11.5).strong().color(Color32::WHITE))
        .fill(ACCENT_CTA)
        .stroke(Stroke::new(1.0_f32, ACCENT_FOCUS))
        .corner_radius(CornerRadius::same(RADIUS_CONTROL));
    ui.add(btn)
}

pub fn danger_btn(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).size(11.5).strong().color(Color32::WHITE))
        .fill(ACCENT_DANGER)
        .stroke(Stroke::new(1.0_f32, TEXT_ERROR))
        .corner_radius(CornerRadius::same(RADIUS_CONTROL));
    ui.add(btn)
}

/// Draw a crisp 1px horizontal divider using inside stroke semantics.
pub fn draw_bottom_border(ui: &egui::Ui, rect: egui::Rect, color: Color32) {
    ui.painter().rect_stroke(
        egui::Rect::from_min_max(
            egui::pos2(rect.min.x, rect.max.y - 1.0),
            rect.max,
        ),
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, color),
        StrokeKind::Inside,
    );
}
