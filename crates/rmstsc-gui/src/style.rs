//! The look of the egui overlay: Microsoft's Fluent 2 (the Windows 11 / WinUI look), so the
//! dialog reads like a Windows dialog. Colours, corner radii, control height and type sizes are
//! Fluent 2's, as collected in fluent-egui 0.1.1 (`src/winui/theme.rs`, MIT OR Apache-2.0,
//! https://github.com/laststudio/fluent-egui); the crate itself is not a dependency. The font is
//! the system UI font (Segoe UI on Windows) and the accent is the user's Windows accent colour,
//! both through `rmstsc-platform`. Follows the system's light or dark mode.

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Shadow, Stroke, TextStyle, Visuals};

/// The few colours the overlay uses, per mode.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// Window and dialog background.
    pub surface: Color32,
    /// Cards on top of the surface (reconnect card, pin bar).
    pub card: Color32,
    pub field: Color32,
    pub field_hover: Color32,
    pub field_pressed: Color32,
    pub border: Color32,
    pub card_border: Color32,
    pub text: Color32,
    pub text_secondary: Color32,
    /// The filled primary button and focus: the accent shade Fluent uses in this mode.
    pub accent: Color32,
    pub on_accent: Color32,
    pub danger: Color32,
}

fn rgb([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// Fluent 2's palette for the mode; `accent` is the user's accent colours, if known.
pub fn palette(dark: bool, accent: Option<rmstsc_platform::AccentColours>) -> Palette {
    if dark {
        Palette {
            surface: Color32::from_rgb(32, 32, 32),
            card: Color32::from_rgb(43, 43, 43),
            field: Color32::from_rgb(58, 58, 58),
            field_hover: Color32::from_rgb(66, 66, 66),
            field_pressed: Color32::from_rgb(50, 50, 50),
            border: Color32::from_white_alpha(25),
            card_border: Color32::from_white_alpha(18),
            text: Color32::WHITE,
            text_secondary: Color32::from_rgb(200, 200, 200),
            accent: accent.map_or(Color32::from_rgb(96, 205, 255), |a| rgb(a.light)),
            on_accent: Color32::BLACK,
            danger: Color32::from_rgb(255, 153, 164),
        }
    } else {
        Palette {
            surface: Color32::from_rgb(243, 243, 243),
            card: Color32::WHITE,
            field: Color32::from_rgb(255, 255, 255),
            field_hover: Color32::from_rgb(249, 249, 249),
            field_pressed: Color32::from_rgb(245, 245, 245),
            border: Color32::from_black_alpha(38),
            card_border: Color32::from_black_alpha(16),
            text: Color32::from_rgb(27, 27, 27),
            text_secondary: Color32::from_rgb(92, 92, 92),
            accent: accent.map_or(Color32::from_rgb(0, 95, 184), |a| rgb(a.dark)),
            on_accent: Color32::WHITE,
            danger: Color32::from_rgb(196, 43, 28),
        }
    }
}

/// The palette installed in `ctx` (set by `install`).
pub fn current(ctx: &egui::Context) -> Palette {
    ctx.data(|d| d.get_temp(egui::Id::NULL)).unwrap_or_else(|| palette(ctx.global_style().visuals.dark_mode, None))
}

/// Installs the fonts and the Fluent visuals. `font` is the system UI font (egui keeps its own
/// without it), `icons` the system icon font (toolbar icons, under `icons::ICON_FAMILY`), `accent`
/// the user's accent colours (Fluent's default blue without it).
pub fn install(
    ctx: &egui::Context,
    font: Option<rmstsc_platform::UiFont>,
    icons: Option<rmstsc_platform::UiFont>,
    accent: Option<rmstsc_platform::AccentColours>,
    dark: bool,
) {
    let mut fonts = FontDefinitions::default();
    if let Some(font) = font {
        fonts.font_data.insert(font.name.clone(), FontData::from_owned(font.bytes).into());
        // First choice for text; egui's own fonts stay behind it for symbols Segoe UI lacks.
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().insert(0, font.name.clone());
        }
    }
    if let Some(icons) = icons {
        fonts.font_data.insert(icons.name.clone(), FontData::from_owned(icons.bytes).into());
        fonts.families.insert(FontFamily::Name(crate::icons::ICON_FAMILY.into()), vec![icons.name]);
    }
    ctx.set_fonts(fonts);
    let p = palette(dark, accent);
    ctx.data_mut(|d| d.insert_temp(egui::Id::NULL, p));
    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
    visuals.window_fill = p.card;
    visuals.panel_fill = p.surface;
    visuals.window_stroke = Stroke::new(1.0, p.card_border);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.window_shadow = Shadow::NONE;
    visuals.popup_shadow = Shadow::NONE;
    visuals.extreme_bg_color = p.field;
    visuals.error_fg_color = p.danger;
    visuals.hyperlink_color = p.accent;
    visuals.selection.bg_fill = p.accent.gamma_multiply(0.3);
    visuals.selection.stroke = Stroke::new(1.0, p.accent);
    visuals.override_text_color = Some(p.text);
    let radius = CornerRadius::same(4);
    for (state, fill, stroke) in [
        (&mut visuals.widgets.inactive, p.field, p.border),
        (&mut visuals.widgets.hovered, p.field_hover, p.border),
        (&mut visuals.widgets.active, p.field_pressed, p.accent),
        (&mut visuals.widgets.open, p.field_hover, p.border),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, stroke);
        state.corner_radius = radius;
        state.fg_stroke = Stroke::new(1.0, p.text);
        state.expansion = 0.0;
    }
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.card_border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    let theme = if dark { egui::Theme::Dark } else { egui::Theme::Light };
    ctx.set_theme(theme);
    ctx.set_visuals_of(theme, visuals);
    ctx.all_styles_mut(|style| {
        // Dialog and card text is not selectable, as in a native dialog.
        style.interaction.selectable_labels = false;
        style.spacing.item_spacing = egui::vec2(10.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size = egui::vec2(40.0, 32.0);
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Heading, FontId::proportional(20.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
    });
}

/// The one filled button of a view (Connect), in the accent colour.
pub fn primary_button(ctx: &egui::Context, text: &str) -> egui::Button<'static> {
    let p = current(ctx);
    egui::Button::new(egui::RichText::new(text.to_owned()).color(p.on_accent)).fill(p.accent).stroke(Stroke::NONE)
}

/// Secondary text colour (field labels, detail lines).
pub fn secondary(ctx: &egui::Context) -> Color32 {
    current(ctx).text_secondary
}

/// The dialog's background (the whole window while the dialog is shown).
pub fn surface(ctx: &egui::Context) -> Color32 {
    current(ctx).surface
}
