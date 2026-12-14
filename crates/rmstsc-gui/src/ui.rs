//! The egui overlay: connection dialog, reconnect card (with the picture dimmed behind it),
//! scrollbars for native mode, and the full-screen pin bar. Drawing only; what the user clicked
//! comes back as `UiAction`s for `app.rs` to carry out.

use egui::{Align2, Color32, Context, CornerRadius, FontFamily, Id, RichText, Sense, Stroke, Vec2};
use rmstsc_render::ScaleMode;

use crate::certificate::{CertificatePrompt, PromptKind};
use crate::dialog::{ConnectionForm, DisplayChoice};
use crate::graph::{self, Graph};
use crate::icons;
use crate::scrollbar::{pan_after_drag, thumb};
use crate::style;

/// Width of the dialog's label column.
const LABEL_WIDTH: f32 = 96.0;
/// Width of the dialog's input column.
const FIELD_WIDTH: f32 = 290.0;

fn field_label(ui: &mut egui::Ui, text: &str) {
    let colour = style::secondary(ui.ctx());
    ui.allocate_ui_with_layout(egui::vec2(LABEL_WIDTH, 30.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_width(LABEL_WIDTH);
        ui.label(RichText::new(text).color(colour));
    });
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UiAction {
    Connect,
    Cancel,
    /// The certificate prompt's "Connect": trust the certificate (the checkbox says for how long).
    CertificateConnect,
    /// The certificate prompt's "Cancel", also Escape and Enter.
    CertificateCancel,
    TryNow,
    Disconnect,
    ToggleSmartSizing,
    Minimise,
    LeaveFullscreen,
    TogglePin,
    /// The connection icon was clicked: open or close the connection-info panel.
    ToggleInfo,
    /// A scrollbar was dragged: the native-mode view's new position (0 to 1) on that axis.
    SetPan { horizontal: bool, pan: f32 },
}

/// The full-screen toolbar's contents (mstsc's connection bar).
pub struct PinBar<'a> {
    pub host: &'a str,
    pub pinned: bool,
    pub smart_sizing: bool,
    /// Draw icons from the system icon font; text labels without it.
    pub icons: bool,
    pub link: Link,
    /// The connection-info panel, when open.
    pub info: Option<InfoPanel>,
}

/// The connection's state, for the toolbar's connection icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Connected,
    Reconnecting,
}

/// The connection-info panel: titled sections of label and value rows, and small time graphs, each
/// drawn under the row whose label it carries (a graph for a row not shown is not drawn).
#[derive(Clone, Debug)]
pub struct InfoPanel {
    pub sections: Vec<(&'static str, Vec<(&'static str, String)>)>,
    pub graphs: Vec<(&'static str, Graph)>,
}

/// Native-mode scrollbars, in physical pixels.
#[derive(Clone, Debug)]
pub struct Scrollbars {
    pub window: (f32, f32),
    pub desktop: (f32, f32),
    pub pan: (f32, f32),
}

/// What to draw this frame.
pub struct Overlay<'a> {
    pub form: Option<&'a mut ConnectionForm>,
    /// The question about an untrusted server certificate; shown instead of the dialog.
    pub certificate_prompt: Option<&'a mut CertificatePrompt>,
    /// "Remember password" is offered only where a credential store exists.
    pub can_remember: bool,
    /// The monitor's resolution, for the dialog's "Full screen" choice.
    pub monitor: (u16, u16),
    /// How the server's certificate will be checked, in a few words.
    pub certificate: &'a str,
    pub card: Option<(String, String)>,
    pub pin_bar: Option<PinBar<'a>>,
    pub scrollbars: Option<Scrollbars>,
}

const FIXED_SIZES: [(u16, u16); 4] = [(1920, 1200), (1920, 1080), (1280, 800), (1024, 768)];

fn display_label(choice: DisplayChoice, monitor: (u16, u16)) -> String {
    match choice {
        DisplayChoice::FullScreen => format!("Full screen ({} × {})", monitor.0, monitor.1),
        DisplayChoice::Fixed(w, h) => format!("{w} × {h}"),
    }
}

fn scale_label(scale: ScaleMode) -> &'static str {
    match scale {
        ScaleMode::Native => "Native, 1:1 with scrollbars",
        ScaleMode::Fit | ScaleMode::Stretch => "Smart sizing (fit)",
    }
}

/// What the user did this frame, and the dialog's size in points (the window is sized to it).
pub struct UiOutput {
    pub actions: Vec<UiAction>,
    pub dialog_size: Option<Vec2>,
}

pub fn draw(ctx: &Context, overlay: Overlay<'_>) -> UiOutput {
    let mut actions = Vec::new();
    let pixels_per_point = ctx.pixels_per_point();

    let dialog_size = overlay
        .form
        .map(|form| dialog(ctx, form, overlay.can_remember, overlay.monitor, overlay.certificate, &mut actions))
        .or_else(|| overlay.certificate_prompt.map(|prompt| certificate_prompt(ctx, prompt, &mut actions)));

    if let Some((title, detail)) = overlay.card {
        // The frozen picture behind the card is dimmed by the desktop renderer (app.rs).
        egui::Area::new(Id::unique("reconnect-card")).anchor(Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            egui::Frame::window(ui.style()).inner_margin(16.0).show(ui, |ui| {
                ui.set_min_width(320.0);
                ui.label(RichText::new(title).heading());
                ui.label(RichText::new(detail).color(style::secondary(ui.ctx())));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Try now").clicked() {
                        actions.push(UiAction::TryNow);
                    }
                    if ui.button("Disconnect").clicked() {
                        actions.push(UiAction::Disconnect);
                    }
                });
            });
        });
    }

    if let Some(bar) = overlay.pin_bar {
        toolbar(ctx, &bar, &mut actions);
    }

    if let Some(bars) = overlay.scrollbars {
        scrollbars(ctx, &bars, pixels_per_point, &mut actions);
    }
    UiOutput { actions, dialog_size }
}

fn dialog(
    ctx: &Context,
    form: &mut ConnectionForm,
    can_remember: bool,
    monitor: (u16, u16),
    certificate: &str,
    actions: &mut Vec<UiAction>,
) -> Vec2 {
    // Like mstsc's connection dialog, the dialog is the whole window: drawn from the top-left
    // corner without a card border, and the window is sized to it (app.rs).
    let surface = style::surface(ctx);
    let shown = egui::Area::new(Id::unique("connect-dialog")).fixed_pos(egui::Pos2::ZERO).show(ctx, |ui| {
        egui::Frame::new().fill(surface).inner_margin(egui::Margin::symmetric(22, 20)).show(ui, |ui| {
            ui.label(RichText::new("Connect to a remote computer").heading());
            ui.add_space(12.0);
            egui::Grid::new("connect-fields").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                field_label(ui, "Computer");
                let computer = ui.add(
                    egui::TextEdit::singleline(&mut form.computer)
                        .hint_text("host or host:port")
                        .desired_width(FIELD_WIDTH)
                        .margin(egui::vec2(8.0, 6.0)),
                );
                if form.computer.is_empty() && !ui.ctx().memory(|m| m.has_focus(computer.id)) {
                    computer.request_focus();
                }
                ui.end_row();
                field_label(ui, "User name");
                ui.add(
                    egui::TextEdit::singleline(&mut form.user)
                        .hint_text(r"user or DOMAIN\user")
                        .desired_width(FIELD_WIDTH)
                        .margin(egui::vec2(8.0, 6.0)),
                );
                ui.end_row();
                field_label(ui, "Password");
                let password = ui.add(
                    egui::TextEdit::singleline(&mut form.password)
                        .password(true)
                        .desired_width(FIELD_WIDTH)
                        .margin(egui::vec2(8.0, 6.0)),
                );
                if password.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    actions.push(UiAction::Connect);
                }
                ui.end_row();
                if can_remember {
                    ui.add_sized([LABEL_WIDTH, 24.0], egui::Label::new(""));
                    ui.checkbox(&mut form.remember, "Remember password");
                    ui.end_row();
                }
            });
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(4.0);
            egui::Grid::new("connect-display").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                field_label(ui, "Display");
                egui::ComboBox::from_id_salt("display")
                    .selected_text(display_label(form.display, monitor))
                    .width(FIELD_WIDTH)
                    .show_ui(ui, |ui| {
                        let full = DisplayChoice::FullScreen;
                        ui.selectable_value(&mut form.display, full, display_label(full, monitor));
                        for (w, h) in FIXED_SIZES {
                            let fixed = DisplayChoice::Fixed(w, h);
                            ui.selectable_value(&mut form.display, fixed, display_label(fixed, monitor));
                        }
                    });
                ui.end_row();
                field_label(ui, "Scaling");
                egui::ComboBox::from_id_salt("scaling").selected_text(scale_label(form.scale)).width(FIELD_WIDTH).show_ui(
                    ui,
                    |ui| {
                        ui.selectable_value(&mut form.scale, ScaleMode::Native, scale_label(ScaleMode::Native));
                        ui.selectable_value(&mut form.scale, ScaleMode::Fit, scale_label(ScaleMode::Fit));
                    },
                );
                ui.end_row();
                field_label(ui, "Certificate");
                ui.label(RichText::new(certificate).color(style::secondary(ui.ctx())));
                ui.end_row();
            });
            if let Some(error) = &form.error {
                ui.add_space(6.0);
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.add_space(14.0);
            button_row(ui, |ui| {
                if ui.add(style::primary_button(ui.ctx(), "Connect")).clicked() {
                    actions.push(UiAction::Connect);
                }
                if ui.button("Cancel").clicked() {
                    actions.push(UiAction::Cancel);
                }
            });
        });
    });
    shown.response.rect.size()
}

/// A row of buttons along the right edge, only as tall as a button. `Ui::with_layout` would take all
/// the height left in the window, and the window is sized to what was drawn, so a window that
/// was tall once (the session's size) would stay tall.
fn button_row(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let size = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), add);
}

/// Width of the certificate prompt's text.
const PROMPT_WIDTH: f32 = LABEL_WIDTH + 12.0 + FIELD_WIDTH + 40.0;

/// The question about an untrusted certificate. Drawn like the dialog (the whole window, which is
/// sized to it). "Cancel" is the default: it is the accented button, and Escape and Enter choose it
/// (Enter only while no button has the keyboard focus, so a focused "Connect" still works).
fn certificate_prompt(ctx: &Context, prompt: &mut CertificatePrompt, actions: &mut Vec<UiAction>) -> Vec2 {
    let surface = style::surface(ctx);
    let palette = style::current(ctx);
    let secondary = style::secondary(ctx);
    let shown = egui::Area::new(Id::unique("certificate-prompt")).fixed_pos(egui::Pos2::ZERO).show(ctx, |ui| {
        egui::Frame::new().fill(surface).inner_margin(egui::Margin::symmetric(22, 20)).show(ui, |ui| {
            ui.set_max_width(PROMPT_WIDTH);
            let title = RichText::new(prompt.title()).heading();
            let title = if matches!(prompt.kind, PromptKind::Changed { .. }) { title.color(palette.danger) } else { title };
            ui.add(egui::Label::new(title).wrap());
            ui.add_space(8.0);
            ui.add(egui::Label::new(prompt.intro()).wrap());
            ui.add_space(6.0);
            for reason in prompt.reasons() {
                ui.add(egui::Label::new(format!("•  {reason}")).wrap());
            }
            ui.add_space(8.0);
            egui::Grid::new("certificate-rows").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                for (label, value) in prompt.rows() {
                    ui.allocate_ui_with_layout(egui::vec2(LABEL_WIDTH + 20.0, 18.0), egui::Layout::left_to_right(egui::Align::Min), |ui| {
                        ui.set_min_width(LABEL_WIDTH + 20.0);
                        ui.label(RichText::new(label).color(secondary));
                    });
                    let text = if label.contains("SHA-256") { RichText::new(value).monospace() } else { RichText::new(value) };
                    ui.add(egui::Label::new(text).wrap());
                    ui.end_row();
                }
            });
            ui.add_space(8.0);
            ui.checkbox(&mut prompt.remember, "Don't ask again for this computer");
            ui.add_space(14.0);
            let mut chosen = None;
            button_row(ui, |ui| {
                if ui.add(style::primary_button(ui.ctx(), "Cancel")).clicked() {
                    chosen = Some(UiAction::CertificateCancel);
                }
                if ui.button("Connect").clicked() {
                    chosen = Some(UiAction::CertificateConnect);
                }
            });
            let (escape, enter) = ui.input(|i| (i.key_pressed(egui::Key::Escape), i.key_pressed(egui::Key::Enter)));
            let nothing_focused = ui.ctx().memory(|m| m.focused().is_none());
            if chosen.is_none() && (escape || enter && nothing_focused) {
                chosen = Some(UiAction::CertificateCancel);
            }
            actions.extend(chosen);
        });
    });
    shown.response.rect.size()
}

/// Thin scrollbars along the right and bottom edges, drawn only where the desktop does not fit.
fn scrollbars(ctx: &Context, bars: &Scrollbars, pixels_per_point: f32, actions: &mut Vec<UiAction>) {
    const THICKNESS: f32 = 8.0;
    let screen = ctx.content_rect();
    let px = |v: f32| v / pixels_per_point;
    let axes = [
        // (horizontal, track rect, window size, desktop size, pan)
        (
            false,
            egui::Rect::from_min_max(egui::pos2(screen.max.x - THICKNESS - 2.0, screen.min.y + 2.0), egui::pos2(screen.max.x - 2.0, screen.max.y - THICKNESS - 4.0)),
            bars.window.1,
            bars.desktop.1,
            bars.pan.1,
        ),
        (
            true,
            egui::Rect::from_min_max(egui::pos2(screen.min.x + 2.0, screen.max.y - THICKNESS - 2.0), egui::pos2(screen.max.x - THICKNESS - 4.0, screen.max.y - 2.0)),
            bars.window.0,
            bars.desktop.0,
            bars.pan.0,
        ),
    ];
    for (horizontal, track, window, desktop, pan) in axes {
        let length = if horizontal { track.width() } else { track.height() };
        let Some((start, size)) = thumb(length, px(window), px(desktop), pan) else { continue };
        let id = Id::unique(("scrollbar", horizontal));
        egui::Area::new(id).fixed_pos(track.min).order(egui::Order::Foreground).show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(track.size(), Sense::drag());
            let painter = ui.painter();
            let rounding = CornerRadius::same(4);
            painter.rect_filled(rect, rounding, Color32::from_black_alpha(60));
            let thumb_rect = if horizontal {
                egui::Rect::from_min_size(egui::pos2(rect.min.x + start, rect.min.y), egui::vec2(size, rect.height()))
            } else {
                egui::Rect::from_min_size(egui::pos2(rect.min.x, rect.min.y + start), egui::vec2(rect.width(), size))
            };
            let shade = if response.dragged() || response.hovered() { 220 } else { 170 };
            painter.rect_filled(thumb_rect, rounding, Color32::from_white_alpha(shade));
            if response.dragged() {
                let delta = response.drag_delta();
                let moved = if horizontal { delta.x } else { delta.y };
                let pan = pan_after_drag(length, px(window), px(desktop), pan, moved);
                actions.push(UiAction::SetPan { horizontal, pan });
            }
        });
    }
}

/// Height of the toolbar's buttons, in points.
const BAR_BUTTON: Vec2 = Vec2::new(36.0, 28.0);

/// A toolbar button: a glyph of the icon font, or `label` without one. Flat until hovered, as in
/// Windows' title bars.
fn bar_button(ui: &mut egui::Ui, icons: bool, glyph: char, label: &str, tooltip: &str) -> bool {
    let button = if icons {
        egui::Button::new(RichText::new(glyph.to_string()).family(FontFamily::Name(icons::ICON_FAMILY.into())).size(14.0))
            .min_size(BAR_BUTTON)
    } else {
        egui::Button::new(label).min_size(egui::vec2(0.0, BAR_BUTTON.y))
    };
    ui.add(button.frame_when_inactive(false).stroke(Stroke::NONE)).on_hover_text(tooltip).clicked()
}

/// The connection icon: four rising bars, like mstsc's. Until round-trip time is measured (plan 4)
/// it shows the link's state, not a quality level: calm while connected, red while reconnecting.
fn connection_icon(ui: &mut egui::Ui, link: Link, open: bool) -> bool {
    let p = style::current(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(BAR_BUTTON, Sense::click());
    let visuals = ui.style().interact_selectable(&response, open);
    if response.hovered() || open {
        ui.painter().rect_filled(rect, CornerRadius::same(4), visuals.weak_bg_fill);
    }
    let colour = match link {
        Link::Connected => p.text,
        Link::Reconnecting => p.danger,
    };
    let (bar_width, gap, tallest) = (3.0, 2.0, 14.0);
    let left = rect.center().x - (4.0 * bar_width + 3.0 * gap) / 2.0;
    let bottom = rect.center().y + tallest / 2.0;
    for i in 0..4 {
        let height = tallest * (i as f32 + 1.0) / 4.0;
        let x = left + i as f32 * (bar_width + gap);
        let bar = egui::Rect::from_min_max(egui::pos2(x, bottom - height), egui::pos2(x + bar_width, bottom));
        ui.painter().rect_filled(bar, CornerRadius::same(1), colour);
    }
    let tooltip = match link {
        Link::Connected => "Connected. Click for connection info",
        Link::Reconnecting => "Reconnecting. Click for connection info",
    };
    response.on_hover_text(tooltip).clicked()
}

fn toolbar(ctx: &Context, bar: &PinBar<'_>, actions: &mut Vec<UiAction>) {
    let p = style::current(ctx);
    let shown = egui::Area::new(Id::unique("pin-bar")).anchor(Align2::CENTER_TOP, Vec2::ZERO).show(ctx, |ui| {
        // Attached to the top edge, like mstsc's connection bar: only the lower corners are round.
        let corners = CornerRadius { nw: 0, ne: 0, sw: 8, se: 8 };
        egui::Frame::new()
            .fill(p.card)
            .stroke(Stroke::new(1.0, p.card_border))
            .corner_radius(corners)
            .inner_margin(egui::Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.horizontal(|ui| {
                    let (pin_glyph, pin_label, pin_tip) = if bar.pinned {
                        (icons::UNPIN, "Unpin", "Unpin the bar: it hides until the pointer reaches the top edge")
                    } else {
                        (icons::PIN, "Pin", "Pin the bar: keep it visible")
                    };
                    if bar_button(ui, bar.icons, pin_glyph, pin_label, pin_tip) {
                        actions.push(UiAction::TogglePin);
                    }
                    if connection_icon(ui, bar.link, bar.info.is_some()) {
                        actions.push(UiAction::ToggleInfo);
                    }
                    ui.add_sized([240.0, BAR_BUTTON.y], egui::Label::new(RichText::new(bar.host).strong()).truncate());
                    let fit_tip = if bar.smart_sizing {
                        "Smart sizing is on: back to 1:1 with scrollbars (Ctrl+Alt+S)"
                    } else {
                        "Smart sizing: fit the desktop to the screen (Ctrl+Alt+S)"
                    };
                    let fit_label = if bar.smart_sizing { "1:1" } else { "Fit" };
                    if bar_button(ui, bar.icons, icons::FIT, fit_label, fit_tip) {
                        actions.push(UiAction::ToggleSmartSizing);
                    }
                    if bar_button(ui, bar.icons, icons::MINIMISE, "Minimise", "Minimise") {
                        actions.push(UiAction::Minimise);
                    }
                    if bar_button(ui, bar.icons, icons::BACK_TO_WINDOW, "Window", "Leave full screen (Ctrl+Alt+Enter)") {
                        actions.push(UiAction::LeaveFullscreen);
                    }
                    if bar_button(ui, bar.icons, icons::CLOSE, "Disconnect", "Disconnect") {
                        actions.push(UiAction::Disconnect);
                    }
                });
            });
    });
    if let Some(info) = &bar.info {
        let below = shown.response.rect.bottom() + 6.0;
        info_panel(ctx, info, bar.icons, below, actions);
    }
}

/// Width of the connection-info panel's content, its label column and its value column (the
/// grid's 12-point gap between them). Values longer than their column (an adapter's name, the
/// reason for a fallback) wrap onto further lines, never widening the panel.
const INFO_WIDTH: f32 = 340.0;
const INFO_LABEL_WIDTH: f32 = 128.0;
const INFO_VALUE_WIDTH: f32 = INFO_WIDTH - INFO_LABEL_WIDTH - 12.0;

/// Draws the connection-info panel below `top`; returns its size. Taller than the room below the
/// toolbar (a small window, large text), its rows scroll.
fn info_panel(ctx: &Context, info: &InfoPanel, icons: bool, top: f32, actions: &mut Vec<UiAction>) -> Vec2 {
    let secondary = style::secondary(ctx);
    // The frame's top and bottom margins, the title row and some air below the panel.
    let rows_height = (ctx.content_rect().bottom() - top - 72.0).max(120.0);
    let shown = egui::Area::new(Id::unique("connection-info")).anchor(Align2::CENTER_TOP, egui::vec2(0.0, top)).show(ctx, |ui| {
        egui::Frame::window(ui.style()).inner_margin(egui::Margin { left: 16, right: 8, top: 8, bottom: 16 }).show(ui, |ui| {
            ui.set_width(INFO_WIDTH);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Connection info").size(16.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if bar_button(ui, icons, icons::CLOSE, "Close", "Close") {
                        actions.push(UiAction::ToggleInfo);
                    }
                });
            });
            // Without a minimum height the area gives the rows only part of the room they have.
            let rows_area = egui::ScrollArea::vertical().min_scrolled_height(rows_height).max_height(rows_height).auto_shrink([false, true]);
            rows_area.show(ui, |ui| {
                for (title, rows) in &info.sections {
                    ui.add_space(6.0);
                    ui.label(RichText::new(*title).size(12.0).color(secondary).strong());
                    let grid = egui::Grid::new(("info", *title)).num_columns(2).spacing([12.0, 4.0]);
                    grid.min_col_width(INFO_LABEL_WIDTH).max_col_width(INFO_VALUE_WIDTH).show(ui, |ui| {
                        for (label, value) in rows {
                            ui.label(RichText::new(*label).color(secondary));
                            ui.add(egui::Label::new(value.as_str()).wrap());
                            ui.end_row();
                            if let Some((_, row_graph)) = info.graphs.iter().find(|(row, _)| row == label) {
                                // The graph spans the value column, under its row's value.
                                ui.label("");
                                // As wide as the values: the room left beside the labels (less a
                                // scroll bar's), never more than the value column.
                                let width = ui.available_width().min(INFO_VALUE_WIDTH);
                                graph::draw(ui, row_graph, width);
                                ui.end_row();
                            }
                        }
                    });
                }
            });
        });
    });
    shown.response.rect.size()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmstsc_session::ServerCertificate;
    use std::time::SystemTime;

    /// Draws `draw` twice in a tall window (egui sizes an area on its second pass) and returns the
    /// size it reports for the window.
    fn drawn_size(draw: impl FnMut(&Context) -> Vec2) -> Vec2 {
        drawn_size_in(egui::vec2(1280.0, 1000.0), draw)
    }

    /// Like `drawn_size`, in a window of `window` points.
    fn drawn_size_in(window: Vec2, mut draw: impl FnMut(&Context) -> Vec2) -> Vec2 {
        let ctx = Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, window)),
            ..Default::default()
        };
        let mut size = Vec2::ZERO;
        for _ in 0..3 {
            let mut output = ctx.run_ui(input(), |root| size = draw(root.ctx()));
            output.textures_delta.clear();
        }
        size
    }

    #[test]
    fn the_certificate_prompt_is_as_tall_as_its_content_even_in_a_tall_window() {
        let mut certificate = ServerCertificate::describe(b"certificate", "invalid peer certificate: UnknownIssuer", SystemTime::UNIX_EPOCH);
        certificate.subject = "CN=host.lan".into();
        certificate.issuer = "CN=host.lan".into();
        let mut prompt = CertificatePrompt::new("host.lan", 3389, certificate, crate::certificate::CertificateMode::System);
        let size = drawn_size(|ctx| certificate_prompt(ctx, &mut prompt, &mut Vec::new()));
        assert!(size.y > 150.0 && size.y < 520.0, "prompt height {}", size.y);
    }

    /// Every row the panel has, with the longest values it can show: a long adapter name and the
    /// longest fallback reasons.
    fn full_panel() -> InfoPanel {
        let long_reason = "CPU (the GPU decoder's pictures failed during the session: the shared texture could not be opened on this device)";
        InfoPanel {
            sections: vec![
                (
                    "NETWORK",
                    vec![
                        ("State", "Reconnecting (attempt 12)".to_owned()),
                        ("Transport", crate::media_rows::transport_row(rmstsc_session::UdpState::Failed("unsupported-protocol"))),
                        ("Round trip, UDP", "1250 ms (lowest 1250 ms, 18446744073709551615 samples)".to_owned()),
                        ("Round trip, TCP", "1250 ms lowest (smoothed 1250 ms)".to_owned()),
                        ("Receiving", "1000.0 Mbit/s (34.5 GB in total; UDP 999.9 Mbit/s)".to_owned()),
                        ("Sending", "850 kbit/s (34.5 MB in total; UDP 849 kbit/s)".to_owned()),
                        ("Retransmits, UDP", "1000 /s (18446744073709551615 in total)".to_owned()),
                    ],
                ),
                (
                    "DISPLAY",
                    vec![
                        ("Frame rate", "60 /s".to_owned()),
                        ("Regions updated", "240 /s".to_owned()),
                        ("Resolution", "7680 × 4320 (the server's size)".to_owned()),
                        ("Scaling", "Native, 1:1 with scrollbars".to_owned()),
                        ("Codec", "H.264 (AVC420, AVC444v2) + RemoteFX Progressive + ClearCodec + Alpha".to_owned()),
                        ("Decode", long_reason.to_owned()),
                        ("Composition", "CPU (the GPU compositor cannot be created: Validation Error: shader module failed to compile)".to_owned()),
                        ("Graphics adapter", "NVIDIA GeForce RTX 4090 Laptop GPU with an unusually long vendor-supplied name (driver 566.36), DirectX 12".to_owned()),
                        ("Decode time", "12 ms per picture".to_owned()),
                        ("Frame size", "1.2 MB per picture".to_owned()),
                    ],
                ),
                (
                    "SESSION",
                    vec![
                        ("Connected for", "2 h 03 min".to_owned()),
                        ("Reconnects", "2 (last outage 5.8 s)".to_owned()),
                        ("Clipboard", "Shared".to_owned()),
                        ("Audio", "Played here".to_owned()),
                        ("Certificate", "Trusted by the system".to_owned()),
                    ],
                ),
            ],
            graphs: full_graphs(),
        }
    }

    /// A graph for every row that has one, each trace filled with a busy, gappy series.
    fn full_graphs() -> Vec<(&'static str, Graph)> {
        use crate::graph::{Mark, SAMPLES, Tone, Trace, Unit};
        let series = |scale: f32| {
            let mut s = [None; SAMPLES];
            for (i, v) in s.iter_mut().enumerate() {
                // Down for ten seconds in the middle.
                if !(60..70).contains(&i) {
                    *v = Some(scale * (1.0 + (i as f32 / 7.0).sin().abs()));
                }
            }
            s
        };
        let mut down = [false; SAMPLES];
        down[60..70].iter_mut().for_each(|d| *d = true);
        let trace = |legend, tone, mark, scale| Some(Trace { legend, tone, mark, samples: series(scale) });
        let graph = |unit, traces| Graph { unit, traces, down };
        vec![
            ("Round trip, TCP", graph(Unit::Millis, [trace("UDP", Tone::Accent, Mark::Line, 3.0), trace("TCP", Tone::Secondary, Mark::Line, 20.0), None])),
            (
                "Sending",
                graph(
                    Unit::BitsPerSecond,
                    [trace("in", Tone::Accent, Mark::Line, 5e8), trace("out", Tone::Secondary, Mark::Line, 4e5), trace("UDP in", Tone::Accent, Mark::Area, 4.9e8)],
                ),
            ),
            ("Retransmits, UDP", graph(Unit::PerSecond, [trace("", Tone::Accent, Mark::Bars, 4.0), None, None])),
            ("Frame rate", graph(Unit::PerSecond, [trace("", Tone::Accent, Mark::Line, 30.0), None, None])),
            ("Decode time", graph(Unit::Millis, [trace("", Tone::Accent, Mark::Line, 2.0), None, None])),
        ]
    }

    #[test]
    fn graphs_add_height_to_the_info_panel_but_never_width() {
        let with = full_panel();
        let without = InfoPanel { graphs: Vec::new(), ..full_panel() };
        // Tall enough that neither panel scrolls.
        let window = egui::vec2(1280.0, 2400.0);
        let with_size = drawn_size_in(window, |ctx| info_panel(ctx, &with, false, 40.0, &mut Vec::new()));
        let without_size = drawn_size_in(window, |ctx| info_panel(ctx, &without, false, 40.0, &mut Vec::new()));
        assert_eq!(with_size.x, without_size.x, "graphs must fit the value column");
        // Five graphs, each its own row of the grid.
        let added = with_size.y - without_size.y;
        assert!((5.0 * crate::graph::HEIGHT..=5.0 * (crate::graph::HEIGHT + 12.0)).contains(&added), "graphs added {added}");
    }

    #[test]
    fn a_graph_for_a_row_the_panel_does_not_show_is_not_drawn() {
        let mut panel = InfoPanel { graphs: Vec::new(), ..full_panel() };
        let window = egui::vec2(1280.0, 2400.0);
        let plain = drawn_size_in(window, |ctx| info_panel(ctx, &panel, false, 40.0, &mut Vec::new()));
        panel.graphs = full_graphs().into_iter().map(|(_, graph)| ("No such row", graph)).collect();
        let stray = drawn_size_in(window, |ctx| info_panel(ctx, &panel, false, 40.0, &mut Vec::new()));
        assert_eq!(plain, stray);
    }

    #[test]
    fn long_values_wrap_inside_the_info_panel_instead_of_widening_it() {
        let panel = full_panel();
        let size = drawn_size(|ctx| info_panel(ctx, &panel, false, 40.0, &mut Vec::new()));
        // The content width plus the frame's margins (16 + 8) and its stroke.
        assert!(size.x >= INFO_WIDTH && size.x <= INFO_WIDTH + 30.0, "panel width {}", size.x);
        // Many rows take two or three lines; the panel still ends above the window's bottom.
        assert!(size.y > 400.0 && size.y <= 1000.0 - 40.0, "panel height {}", size.y);
    }

    #[test]
    fn in_a_short_window_the_info_panel_scrolls_instead_of_running_off_the_screen() {
        let panel = full_panel();
        let size = drawn_size_in(egui::vec2(1280.0, 480.0), |ctx| info_panel(ctx, &panel, false, 40.0, &mut Vec::new()));
        assert!(size.y <= 480.0 - 40.0, "panel height {}", size.y);
        assert!(size.x <= INFO_WIDTH + 30.0, "panel width {}", size.x);
    }

    /// Two minutes of a plausible session over UDP, fed through the real history: a 3 ms LAN, the
    /// graphics over UDP, a few retransmits, a nine-second outage, 60 frames a second.
    fn sample_panel() -> InfoPanel {
        use crate::history::{History, Moment, Reading};
        use rmstsc_session::UdpTraffic;
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut history = History::default();
        let (mut tcp_in, mut tcp_out, mut udp_in, mut udp_out, mut retransmits, mut decode, mut pictures) = (0u64, 0u64, 0u64, 0u64, 0u64, Duration::ZERO, 0u64);
        for s in 0..130u64 {
            let now = start + Duration::from_secs(s);
            if (70..79).contains(&s) {
                history.record(now, Moment::Down);
                // The new connection and tunnel count from zero.
                (tcp_in, tcp_out, udp_in, udp_out, retransmits) = (0, 0, 0, 0, 0);
                continue;
            }
            let wave = ((s as f32) / 9.0).sin().abs();
            let busy = if (30..50).contains(&s) { 6.0 } else { 1.0 };
            tcp_in += 20_000;
            tcp_out += 4_000 + (wave * 3_000.0) as u64;
            udp_in += (busy * (300_000.0 + wave * 900_000.0)) as u64;
            udp_out += 15_000;
            retransmits += [0, 0, 0, 2, 0, 0, 0, 0, 1, 0, 0, 5][(s % 12) as usize];
            pictures += 60;
            decode += Duration::from_micros(60 * (900 + (wave * 900.0) as u64));
            let reading = Reading {
                tcp: Some((Duration::from_micros(3_000 + (wave * 1_500.0) as u64), tcp_in, tcp_out)),
                udp_round_trip: Some(Duration::from_micros(2_200 + (wave * 600.0) as u64)),
                udp: Some(UdpTraffic { bytes_received: udp_in, bytes_sent: udp_out, retransmits }),
                frame_rate: Some(if (30..50).contains(&s) { 60.0 } else { 20.0 + wave * 40.0 }),
                decode: Some((decode, pictures)),
            };
            history.record(now, Moment::Connected(reading));
        }
        let h = &history;
        let graphs = [
            ("Round trip, TCP", h.round_trip_graph()),
            ("Sending", h.traffic_graph()),
            ("Retransmits, UDP", h.retransmit_graph()),
            ("Frame rate", h.frame_rate_graph()),
            ("Decode time", h.decode_time_graph()),
        ]
        .into_iter()
        .filter_map(|(row, graph)| graph.map(|g| (row, g)))
        .collect();
        let row = |label, value: &str| (label, value.to_owned());
        InfoPanel {
            sections: vec![
                (
                    "NETWORK",
                    vec![
                        row("State", "Connected"),
                        row("Transport", &crate::media_rows::transport_row(rmstsc_session::UdpState::InUse)),
                        row("Round trip, UDP", "2.4 ms (lowest 1.9 ms, 2113 samples)"),
                        row("Round trip, TCP", "3.1 ms lowest (smoothed 4.2 ms)"),
                        row("Receiving", &crate::stats::format_traffic(Some(1_550_000.0), 412_000_000, Some(Some(1_530_000.0)))),
                        row("Sending", &crate::stats::format_traffic(Some(21_000.0), 2_900_000, Some(Some(15_000.0)))),
                        row("Retransmits, UDP", &crate::history::format_retransmits(Some(5.0), 214)),
                    ],
                ),
                (
                    "DISPLAY",
                    vec![
                        row("Frame rate", "60 /s"),
                        row("Regions updated", "118 /s"),
                        row("Resolution", "2560 × 1600 (the server's size)"),
                        row("Scaling", "Smart sizing (fit)"),
                        row("Codec", "H.264 (AVC420)"),
                        row("Decode", "GPU"),
                        row("Composition", "GPU"),
                        row("Graphics adapter", "Qualcomm(R) Adreno(TM) X2-90 GPU, DirectX 12"),
                        row("Decode time", "1.4 ms"),
                        row("Frame size", "21 kB"),
                    ],
                ),
                (
                    "SESSION",
                    vec![row("Connected for", "51 s"), row("Reconnects", "1 (last outage 9.0 s)"), row("Clipboard", "Shared"), row("Audio", "Played here"), row("Certificate", "Trusted by the system")],
                ),
            ],
            graphs,
        }
    }

    /// Draws the panel with `sample_panel`'s data, in the light and the dark palette, with the
    /// system UI font, and writes each as a PNG to `RMSTSC_PANEL_PICTURES` (a directory; the
    /// system's temporary directory without it). For looking at, not for checking: the panel is
    /// shown only in a full-screen session. `cargo test -p rmstsc-gui -- --ignored picture_of`.
    #[test]
    #[ignore = "writes pictures of the info panel; needs a graphics adapter"]
    fn picture_of_the_info_panel() {
        let dir = std::env::var_os("RMSTSC_PANEL_PICTURES").map_or_else(|| std::env::temp_dir().join("rmstsc-info-panel"), std::path::PathBuf::from);
        let panel = sample_panel();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).expect("a graphics adapter");
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).expect("a device");
        let ppp = 1.5;
        let window = egui::vec2(420.0, 1180.0);
        let size = [(window.x * ppp) as u32, (window.y * ppp) as u32];
        for dark in [false, true] {
            let ctx = Context::default();
            crate::style::install(&ctx, rmstsc_platform::ui_font(), None, None, dark);
            ctx.set_pixels_per_point(ppp);
            // A second between passes, so the panel's fade-in has finished.
            let input = |pass: u32| egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, window)),
                time: Some(f64::from(pass)),
                ..Default::default()
            };
            let mut textures = egui::TexturesDelta::default();
            let mut output = None;
            for pass in 0..4 {
                let mut out = ctx.run_ui(input(pass), |root| {
                    info_panel(root.ctx(), &panel, false, 8.0, &mut Vec::new());
                });
                textures.append(std::mem::take(&mut out.textures_delta));
                output = Some(out);
            }
            let output = output.expect("drawn");
            let jobs = ctx.tessellate(output.shapes, output.pixels_per_point);
            let format = wgpu::TextureFormat::Rgba8UnormSrgb;
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("info panel picture"),
                size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut renderer = egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());
            for (id, deltas) in &textures.set {
                for delta in deltas {
                    renderer.update_texture(&device, &queue, *id, delta);
                }
            }
            textures.clear();
            let screen = egui_wgpu::ScreenDescriptor { size_in_pixels: size, pixels_per_point: output.pixels_per_point };
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let commands = renderer.update_buffers(&device, &queue, &mut encoder, &jobs, &screen);
            {
                // A dim desktop behind the panel, as in a session.
                let behind = if dark { wgpu::Color { r: 0.02, g: 0.03, b: 0.05, a: 1.0 } } else { wgpu::Color { r: 0.25, g: 0.35, b: 0.45, a: 1.0 } };
                let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("info panel picture"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(behind), store: wgpu::StoreOp::Store },
                    })],
                    ..Default::default()
                });
                let mut pass = pass.forget_lifetime();
                renderer.render(&mut pass, &jobs, &screen);
            }
            queue.submit(commands.into_iter().chain([encoder.finish()]));
            let image = crate::dump::read_rgb(&device, &queue, &texture).expect("read back");
            let path = dir.join(if dark { "info-panel-dark.png" } else { "info-panel-light.png" });
            crate::dump::write_png(&path, &image).expect("write the picture");
            eprintln!("wrote {}", path.display());
        }
    }
}
