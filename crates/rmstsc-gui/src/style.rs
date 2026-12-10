//! The look of the egui overlay, after the design mockup: the system UI font (Segoe UI on
//! Windows), flat surfaces, hairline borders, 12 px card corners, 8 px control corners, and one
//! filled primary button. Follows the system's light or dark mode.

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Shadow, Stroke, TextStyle, Visuals};

/// The few colours the overlay uses, per mode.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub surface: Color32,
    pub field: Color32,
    pub field_hover: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub text_secondary: Color32,
    pub primary_fill: Color32,
    pub on_primary: Color32,
    pub accent: Color32,
    pub danger: Color32,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            surface: Color32::from_rgb(0x1f, 0x1f, 0x1f),
            field: Color32::from_rgb(0x2b, 0x2b, 0x2b),
            field_hover: Color32::from_rgb(0x33, 0x33, 0x33),
            border: Color32::from_white_alpha(22),
            border_strong: Color32::from_white_alpha(45),
            text: Color32::from_rgb(0xec, 0xec, 0xec),
            text_secondary: Color32::from_rgb(0xa3, 0xa3, 0xa3),
            primary_fill: Color32::from_rgb(0xef, 0xef, 0xef),
            on_primary: Color32::from_rgb(0x19, 0x19, 0x19),
            accent: Color32::from_rgb(0x4c, 0x9a, 0xf0),
            danger: Color32::from_rgb(0xf2, 0x7a, 0x7a),
        }
    } else {
        Palette {
            surface: Color32::WHITE,
            field: Color32::from_rgb(0xf3, 0xf3, 0xf3),
            field_hover: Color32::from_rgb(0xeb, 0xeb, 0xeb),
            border: Color32::from_black_alpha(20),
            border_strong: Color32::from_black_alpha(45),
            text: Color32::from_rgb(0x1a, 0x1a, 0x1a),
            text_secondary: Color32::from_rgb(0x66, 0x66, 0x66),
            primary_fill: Color32::from_rgb(0x19, 0x19, 0x19),
            on_primary: Color32::WHITE,
            accent: Color32::from_rgb(0x1f, 0x6f, 0xd6),
            danger: Color32::from_rgb(0xc2, 0x2d, 0x2d),
        }
    }
}

/// Installs the font and the visuals. `font` is the system UI font; without it egui keeps its own.
pub fn install(ctx: &egui::Context, font: Option<rmstsc_platform::UiFont>, dark: bool) {
    if let Some(font) = font {
        let mut fonts = FontDefinitions::default();
        fonts.font_data.insert(font.name.clone(), FontData::from_owned(font.bytes).into());
        // First choice for text; egui's own fonts stay behind it for symbols Segoe UI lacks.
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().insert(0, font.name.clone());
        }
        ctx.set_fonts(fonts);
    }
    let p = palette(dark);
    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
    visuals.window_fill = p.surface;
    visuals.panel_fill = p.surface;
    visuals.window_stroke = Stroke::new(1.0, p.border);
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.window_shadow = Shadow::NONE;
    visuals.popup_shadow = Shadow::NONE;
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.extreme_bg_color = p.field;
    visuals.error_fg_color = p.danger;
    visuals.selection.bg_fill = p.accent.gamma_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0, p.accent);
    visuals.override_text_color = Some(p.text);
    let radius = CornerRadius::same(8);
    for (state, fill, stroke) in [
        (&mut visuals.widgets.inactive, p.field, p.border),
        (&mut visuals.widgets.hovered, p.field_hover, p.border_strong),
        (&mut visuals.widgets.active, p.field_hover, p.border_strong),
        (&mut visuals.widgets.open, p.field_hover, p.border_strong),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, stroke);
        state.corner_radius = radius;
        state.fg_stroke = Stroke::new(1.0, p.text);
        state.expansion = 0.0;
    }
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    let theme = if dark { egui::Theme::Dark } else { egui::Theme::Light };
    ctx.set_theme(theme);
    ctx.set_visuals_of(theme, visuals);
    ctx.all_styles_mut(|style| {
        // Dialog and card text is not selectable, as in a native dialog.
        style.interaction.selectable_labels = false;
        style.spacing.item_spacing = egui::vec2(8.0, 10.0);
        style.spacing.button_padding = egui::vec2(14.0, 6.0);
        style.spacing.interact_size.y = 30.0;
        style.spacing.combo_width = 260.0;
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Heading, FontId::proportional(18.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
    });
}

/// The one filled button of a view (Connect).
pub fn primary_button(ctx: &egui::Context, text: &str) -> egui::Button<'static> {
    let p = palette(ctx.global_style().visuals.dark_mode);
    egui::Button::new(egui::RichText::new(text.to_owned()).color(p.on_primary)).fill(p.primary_fill).stroke(Stroke::NONE)
}

/// Secondary text colour (field labels, detail lines).
pub fn secondary(ctx: &egui::Context) -> Color32 {
    palette(ctx.global_style().visuals.dark_mode).text_secondary
}
