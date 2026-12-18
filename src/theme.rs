//! Look and feel: neutral greys plus the system accent, or monochrome without one. The only fixed
//! colours are red for deletions and errors, orange for what needs a decision and green for success.

use crate::system_accent;
use eframe::egui::{self, Color32, CornerRadius, Stroke, Theme};

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub card: Color32,
    pub card_stroke: Color32,
    pub text: Color32,
    pub weak: Color32,
    pub accent: Color32,
    pub track: Color32,
}

pub const DARK: Palette = Palette {
    bg: Color32::from_gray(0x17),
    card: Color32::from_gray(0x20),
    card_stroke: Color32::from_gray(0x30),
    text: Color32::from_gray(0xe8),
    weak: Color32::from_gray(0xa0),
    accent: Color32::from_gray(0xe6),
    track: Color32::from_gray(0x2e),
};

pub const LIGHT: Palette = Palette {
    bg: Color32::from_gray(0xf4),
    card: Color32::WHITE,
    card_stroke: Color32::from_gray(0xe2),
    text: Color32::from_gray(0x22),
    weak: Color32::from_gray(0x68),
    accent: Color32::from_gray(0x1f),
    track: Color32::from_gray(0xeb),
};

fn with_accent(base: Palette, dark: bool) -> Palette {
    match system_accent::get() {
        Some(c) => Palette { accent: system_accent::readable(c, dark), ..base },
        None => base,
    }
}

pub fn palette(ui: &egui::Ui) -> Palette {
    if ui.visuals().dark_mode { with_accent(DARK, true) } else { with_accent(LIGHT, false) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

/// Readable as text on the theme's background.
pub fn tone(ui: &egui::Ui, t: Tone) -> Color32 {
    match (t, ui.visuals().dark_mode) {
        (Tone::Good, true) => Color32::from_rgb(0x5c, 0xc4, 0x6a),
        (Tone::Good, false) => Color32::from_rgb(0x1e, 0x7d, 0x32),
        (Tone::Warn, true) => Color32::from_rgb(0xf0, 0x9a, 0x3c),
        (Tone::Warn, false) => Color32::from_rgb(0xb0, 0x58, 0x00),
        (Tone::Bad, true) => Color32::from_rgb(0xec, 0x64, 0x5e),
        (Tone::Bad, false) => Color32::from_rgb(0xc0, 0x26, 0x24),
    }
}

/// Restyles the widgets if the system accent has changed since the last frame.
pub fn refresh(ctx: &egui::Context, last: &mut Option<Color32>) {
    let now = system_accent::get();
    if now != *last {
        *last = now;
        apply(ctx);
    }
}

/// The default text font has no arrows, so missing characters come from the monospace one.
pub fn fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mono = fonts.families.get(&egui::FontFamily::Monospace).cloned().unwrap_or_default();
    let text = fonts.families.entry(egui::FontFamily::Proportional).or_default();
    for f in mono {
        if !text.contains(&f) {
            text.push(f);
        }
    }
    ctx.set_fonts(fonts);
}

pub fn apply(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        for (ts, font) in style.text_styles.iter_mut() {
            font.size = match ts {
                egui::TextStyle::Heading => 20.0,
                egui::TextStyle::Small => 11.5,
                egui::TextStyle::Monospace => 13.0,
                _ => 14.0,
            };
        }
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 26.0;
    });
    for (theme, p) in [(Theme::Dark, with_accent(DARK, true)), (Theme::Light, with_accent(LIGHT, false))] {
        let dark = theme == Theme::Dark;
        ctx.style_mut_of(theme, |style| {
            let v = &mut style.visuals;
            v.panel_fill = p.bg;
            v.window_fill = p.card;
            v.extreme_bg_color = if dark { Color32::from_gray(0x12) } else { Color32::WHITE };
            v.faint_bg_color = if dark { Color32::from_gray(0x1d) } else { Color32::from_gray(0xf8) };
            v.override_text_color = Some(p.text);
            v.weak_text_color = Some(p.weak);
            v.hyperlink_color = p.accent;
            v.selection.bg_fill = p.accent.gamma_multiply(if dark { 0.40 } else { 0.22 });
            v.selection.stroke = Stroke::new(1.0, p.text);
            v.window_stroke = Stroke::new(1.0, p.card_stroke);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.card_stroke);
            let r = CornerRadius::same(6);
            for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
                w.corner_radius = r;
            }
            v.widgets.inactive.weak_bg_fill = p.track;
            v.widgets.inactive.bg_fill = p.track;
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.card_stroke);
            v.widgets.hovered.weak_bg_fill = p.accent.gamma_multiply(0.25);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent.gamma_multiply(0.7));
            v.widgets.active.weak_bg_fill = p.accent.gamma_multiply(0.4);
            v.window_corner_radius = CornerRadius::same(10);
            v.menu_corner_radius = CornerRadius::same(8);
        });
    }
}

/// A rounded card with the theme's surface colour.
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    let p = palette(ui);
    egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.card_stroke)).corner_radius(10.0).inner_margin(egui::Margin::same(14)).show(ui, add)
}

/// Black or white, whichever reads better on `bg`.
pub fn text_on(bg: Color32) -> Color32 {
    let l = 0.2126 * f32::from(bg.r()) + 0.7152 * f32::from(bg.g()) + 0.0722 * f32::from(bg.b());
    if l > 150.0 { Color32::from_black_alpha(220) } else { Color32::WHITE }
}
