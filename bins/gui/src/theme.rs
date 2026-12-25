//! Dark-slate commercial visual theme and native Windows CJK font loading.

use std::fs;
use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Stroke};
use eframe::egui::{FontId, Margin, RichText, TextStyle, Visuals};

/// Main window canvas background.
pub const BG_CANVAS: Color32 = Color32::from_rgb(0x0E, 0x13, 0x1A);
/// Left navigation sidebar background.
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(0x13, 0x1A, 0x24);
/// Elevated card background.
pub const BG_CARD: Color32 = Color32::from_rgb(0x18, 0x21, 0x2E);
/// Input field background.
pub const BG_INPUT: Color32 = Color32::from_rgb(0x10, 0x17, 0x20);
/// Subtle card/divider border.
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x26, 0x33, 0x45);
/// Primary brand blue accent.
pub const ACCENT_BLUE: Color32 = Color32::from_rgb(0x2F, 0x81, 0xF7);
/// Active/healthy green accent.
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(0x2E, 0xA0, 0x43);
/// Warning/pending amber accent.
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(0xD2, 0x99, 0x22);
/// Error/stop red accent.
pub const ACCENT_RED: Color32 = Color32::from_rgb(0xF8, 0x51, 0x49);
/// Primary foreground text color.
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xE6, 0xED, 0xF3);
/// Secondary muted foreground text color.
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8B, 0x94, 0x9E);

const WINDOWS_CJK_FONTS: &[&str] = &[
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\msyh.ttf",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\simsun.ttc",
];

/// Configures CJK system font fallback, dark-slate colors, rounded corners, and typography.
pub fn configure_fonts_and_style(ctx: &egui::Context) {
    install_cjk_font(ctx);
    let mut visuals = Visuals::dark();
    visuals.window_fill = BG_CANVAS;
    visuals.panel_fill = BG_CANVAS;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.faint_bg_color = BG_CARD;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(0x1F, 0x2A, 0x3A);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x28, 0x36, 0x4A);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_BLUE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.selection.bg_fill = ACCENT_BLUE.linear_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_BLUE);

    let mut style = egui::Style {
        visuals,
        ..egui::Style::default()
    };
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.indent = 16.0;
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(19.0, FontFamily::Proportional),
    );
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(14.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(12.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.5, FontFamily::Monospace),
    );
    ctx.set_style_of(egui::Theme::Dark, style);
    ctx.set_theme(egui::Theme::Dark);
}

/// Returns the standard elevated card frame used across views.
pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(18))
}

/// Renders a compact rounded status badge.
pub fn status_pill(ui: &mut egui::Ui, color: Color32, text: &str) {
    let frame = egui::Frame::new()
        .fill(color.linear_multiply(0.18))
        .stroke(Stroke::new(1.0, color.linear_multiply(0.65)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 3));
    frame.show(ui, |ui| {
        ui.label(RichText::new(text).color(color).size(12.0).strong());
    });
}

/// Creates a styled solid accent button.
pub fn accent_button(label: &str, fill: Color32, min_height: f32) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label.to_owned())
            .color(Color32::WHITE)
            .strong(),
    )
    .fill(fill)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(7))
    .min_size(egui::vec2(0.0, min_height))
}

/// Renders a small section label in muted text.
pub fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).color(TEXT_MUTED).size(12.5));
}

fn install_cjk_font(ctx: &egui::Context) {
    let Some(bytes) = WINDOWS_CJK_FONTS.iter().find_map(|p| fs::read(p).ok()) else {
        return;
    };
    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert("win_cjk".to_owned(), Arc::new(FontData::from_owned(bytes)));
    if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
        prop.insert(0, "win_cjk".to_owned());
    }
    if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
        mono.push("win_cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}
