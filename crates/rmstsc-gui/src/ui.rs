//! The egui overlay: connection dialog, reconnect or pause card (with the picture dimmed behind it),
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
    /// A tab of the connection-info panel was clicked.
    ShowInfoTab(InfoTab),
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

/// The connection-info panel's tabs. It opens on the overview; `App` remembers the tab chosen
/// for the rest of the session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InfoTab {
    #[default]
    Overview,
    Network,
    Display,
    Session,
}

impl InfoTab {
    pub const ALL: [InfoTab; 4] = [InfoTab::Overview, InfoTab::Network, InfoTab::Display, InfoTab::Session];

    pub fn name(self) -> &'static str {
        match self {
            InfoTab::Overview => "Overview",
            InfoTab::Network => "Network",
            InfoTab::Display => "Display",
            InfoTab::Session => "Session",
        }
    }

    /// The section of `InfoPanel::sections` whose rows the tab lists; the overview lists none.
    fn section(self) -> Option<&'static str> {
        match self {
            InfoTab::Overview => None,
            InfoTab::Network => Some("NETWORK"),
            InfoTab::Display => Some("DISPLAY"),
            InfoTab::Session => Some("SESSION"),
        }
    }
}

/// The connection-info panel: the tab shown, every row it has (titled sections of label and
/// value rows, also what `--log-info-panel` writes), a few short values for the tiles and the
/// overview, and the graphs whose series had a value. Which tab shows what is decided where it is
/// drawn: a row that no tile or graph shows in full is listed on its section's tab, so no value
/// is ever left out.
#[derive(Clone, Debug)]
pub struct InfoPanel {
    pub tab: InfoTab,
    pub sections: Vec<(&'static str, Vec<(&'static str, String)>)>,
    pub glance: Glance,
    pub graphs: InfoGraphs,
}

impl InfoPanel {
    /// The value of the row `label`, in whichever section it is.
    fn row(&self, label: &str) -> Option<&str> {
        self.sections.iter().flat_map(|(_, rows)| rows).find(|(l, _)| *l == label).map(|(_, v)| v.as_str())
    }
}

/// Short forms of values the rows give in full, for the tiles and the overview's graphs, written
/// with the rows' own formatting functions.
#[derive(Clone, Debug, Default)]
pub struct Glance {
    /// The UDP transport's smoothed round trip, while a tunnel is up: "2.4 ms".
    pub round_trip_udp: Option<String>,
    /// The TCP connection's round trip as its row leads with it (the lowest where the OS has one).
    pub round_trip_tcp: Option<String>,
    /// The QUIC connection's smoothed round trip, while the session runs inside QUIC.
    pub round_trip_quic: Option<String>,
    /// What is received over TCP and UDP together: "12.4 Mbit/s".
    pub receiving: String,
    /// UDP's share of it, once UDP carries part of the session.
    pub receiving_udp: Option<String>,
}

/// The panel's graphs, each `None` until its series had a value.
#[derive(Clone, Debug, Default)]
pub struct InfoGraphs {
    pub round_trip: Option<Graph>,
    pub traffic: Option<Graph>,
    pub retransmits: Option<Graph>,
    pub frame_rate: Option<Graph>,
    pub decode_time: Option<Graph>,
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
    /// Whether the card offers "Try now" (not while paused).
    pub card_try_now: bool,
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
                    if overlay.card_try_now && ui.button("Try now").clicked() {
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

/// Width of the connection-info panel's content and of its label column. Values longer than
/// their column (an adapter's name, the reason for a fallback) wrap onto further lines, never
/// widening the panel.
const INFO_WIDTH: f32 = 536.0;
const INFO_LABEL_WIDTH: f32 = 140.0;
/// The panel's frame: its margins (left, right, top, bottom) and the stroke around them.
const INFO_MARGINS: f32 = 16.0 + 8.0 + 2.0;
/// The room the title and the tabs take above the scrolling content, with the frame's top and
/// bottom margins and some air below the panel.
const INFO_HEAD: f32 = 110.0;
/// Space between two tiles, and between the overview's two columns of graphs.
const TILE_GAP: f32 = 8.0;
const COLUMN_GAP: f32 = 18.0;

/// Draws the connection-info panel below `top`; returns its size. As wide as `INFO_WIDTH` where
/// the window allows it, narrower in a narrow window (its values then take more lines). Taller
/// than the room below the toolbar (a small window, large text), the tab's content scrolls.
fn info_panel(ctx: &Context, info: &InfoPanel, icons: bool, top: f32, actions: &mut Vec<UiAction>) -> Vec2 {
    let window = ctx.content_rect();
    // Never wider than the window, less a few points of air on each side.
    let width = INFO_WIDTH.min(window.width() - INFO_MARGINS - 8.0).max(200.0);
    let content_height = (window.bottom() - top - INFO_HEAD).max(120.0);
    let shown = egui::Area::new(Id::unique("connection-info")).anchor(Align2::CENTER_TOP, egui::vec2(0.0, top)).show(ctx, |ui| {
        egui::Frame::window(ui.style()).inner_margin(egui::Margin { left: 16, right: 8, top: 8, bottom: 16 }).show(ui, |ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Connection info").size(16.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if bar_button(ui, icons, icons::CLOSE, "Close", "Close") {
                        actions.push(UiAction::ToggleInfo);
                    }
                });
            });
            tab_strip(ui, info.tab, width, actions);
            ui.add_space(8.0);
            // Without a minimum height the area gives the content only part of the room it has.
            let content = egui::ScrollArea::vertical().min_scrolled_height(content_height).max_height(content_height).auto_shrink([false, true]);
            content.show(ui, |ui| {
                // The room beside a scroll bar, never more than the panel.
                let w = ui.available_width().min(width);
                match info.tab {
                    InfoTab::Overview => overview(ui, info, w),
                    InfoTab::Network => network(ui, info, w),
                    InfoTab::Display => display(ui, info, w),
                    InfoTab::Session => left_over_rows(ui, info, InfoTab::Session, &[], w),
                }
            });
        });
    });
    shown.response.rect.size()
}

/// The tabs under the panel's title: the selected one in the text colour and underlined in the
/// accent colour, the others dimmed. A click comes back as `UiAction::ShowInfoTab`.
fn tab_strip(ui: &mut egui::Ui, selected: InfoTab, width: f32, actions: &mut Vec<UiAction>) {
    let p = style::current(ui.ctx());
    let mut underline = None;
    let strip = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for tab in InfoTab::ALL {
            let on = tab == selected;
            let colour = if on { p.text } else { p.text_secondary };
            let galley = ui.painter().layout_no_wrap(tab.name().to_owned(), egui::FontId::proportional(14.0), colour);
            let (rect, response) = ui.allocate_exact_size(galley.size() + egui::vec2(24.0, 16.0), Sense::click());
            if response.hovered() && !on {
                ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 2.0)), CornerRadius::same(4), ui.visuals().widgets.hovered.weak_bg_fill);
            }
            ui.painter().galley(rect.center() - galley.size() / 2.0 - egui::vec2(0.0, 1.0), galley, colour);
            if on {
                underline = Some(egui::Rect::from_min_max(egui::pos2(rect.left() + 4.0, rect.bottom() - 2.0), egui::pos2(rect.right() - 4.0, rect.bottom())));
            }
            if response.clicked() {
                actions.push(UiAction::ShowInfoTab(tab));
            }
        }
    });
    let bottom = strip.response.rect.bottom();
    let left = strip.response.rect.left();
    ui.painter().line_segment([egui::pos2(left, bottom - 0.5), egui::pos2(left + width, bottom - 0.5)], Stroke::new(1.0, p.card_border));
    if let Some(underline) = underline {
        ui.painter().rect_filled(underline, CornerRadius::same(1), p.accent);
    }
}

/// Label and value rows; values wrap in what is left of `width` beside the labels.
fn rows<'a>(ui: &mut egui::Ui, id: &str, rows: impl IntoIterator<Item = (&'a str, &'a str)>, width: f32) {
    let secondary = style::secondary(ui.ctx());
    let label_width = INFO_LABEL_WIDTH.min(width * 0.35);
    let value_width = (width - label_width - 12.0).max(40.0);
    let grid = egui::Grid::new(("info", id)).num_columns(2).spacing([12.0, 4.0]);
    grid.min_col_width(label_width).max_col_width(value_width).show(ui, |ui| {
        for (label, value) in rows {
            ui.label(RichText::new(label).color(secondary));
            ui.add(egui::Label::new(value).wrap());
            ui.end_row();
        }
    });
}

/// The rows of `tab`'s section that nothing above them (a tile, a graph's title) showed in full.
fn left_over_rows(ui: &mut egui::Ui, info: &InfoPanel, tab: InfoTab, covered: &[&str], width: f32) {
    let Some(title) = tab.section() else { return };
    let Some((_, section)) = info.sections.iter().find(|(t, _)| *t == title) else { return };
    let left: Vec<(&str, &str)> = section.iter().filter(|(label, _)| !covered.contains(label)).map(|(l, v)| (*l, v.as_str())).collect();
    if !left.is_empty() {
        ui.add_space(4.0);
        rows(ui, title, left, width);
    }
}

/// A graph's title in bold, its value to the right of it, then the graph; a full-width graph has
/// a time axis under it. A value of several parts (UDP's and TCP's round trip) that does not fit
/// beside the title on one line puts each part on a line of its own, right-aligned, rather than
/// breaking one in the middle; a part longer than a line still wraps.
fn titled_graph(ui: &mut egui::Ui, title: &str, parts: &[String], graph: &Graph, width: f32, plot: f32, axis: bool) {
    let font = egui::FontId::proportional(13.0);
    let one_line = parts.join(" · ");
    let title_width = ui.painter().layout_no_wrap(title.to_owned(), font.clone(), Color32::WHITE).size().x;
    let value_width = ui.painter().layout_no_wrap(one_line.clone(), font, Color32::WHITE).size().x;
    // The title, the space after it and the gaps around that space.
    let beside = title_width + 12.0 + 2.0 * ui.spacing().item_spacing.x;
    let value = if beside + value_width <= width { one_line } else { parts.join("\n") };
    ui.allocate_ui_with_layout(egui::vec2(width, 0.0), egui::Layout::left_to_right(egui::Align::Min), |ui| {
        ui.set_width(width);
        ui.label(RichText::new(title).size(13.0).strong());
        ui.add_space(12.0);
        let rest = ui.available_width();
        ui.allocate_ui_with_layout(egui::vec2(rest, 0.0), egui::Layout::top_down(egui::Align::Max), |ui| {
            ui.add(egui::Label::new(RichText::new(value).size(13.0)).wrap());
        });
    });
    ui.add_space(2.0);
    graph::draw(ui, graph, width, plot);
    if axis {
        graph::time_axis(ui, width);
    }
}

/// A tile: a small label, a large value and a line of detail under it. `value_rows` and
/// `detail_rows` are the rows each shows in full, so they need not be listed again; a text too
/// long for the tile is cut with "…" (whole on hover) and its rows are listed below.
struct Tile<'a> {
    label: &'static str,
    value: String,
    value_rows: &'a [&'static str],
    detail: String,
    detail_rows: &'a [&'static str],
}

/// A row of tiles across `width`, all as tall as the tallest.
fn tiles(ui: &mut egui::Ui, tiles: &[Tile<'_>], width: f32, covered: &mut Vec<&'static str>) {
    let p = style::current(ui.ctx());
    let n = tiles.len().max(1) as f32;
    let tile_width = (width - TILE_GAP * (n - 1.0)) / n;
    let pad = egui::vec2(10.0, 8.0);
    let text_width = (tile_width - 2.0 * pad.x).max(10.0);
    let painter = ui.painter().clone();
    let line = |text: &str, size: f32, colour: Color32| {
        let mut job = egui::text::LayoutJob::single_section(text.to_owned(), egui::TextFormat::simple(egui::FontId::proportional(size), colour));
        job.wrap = egui::text::TextWrapping::truncate_at_width(text_width);
        painter.layout_job(job)
    };
    let laid: Vec<_> = tiles.iter().map(|t| [line(t.label, 11.0, p.text_secondary), line(&t.value, 18.0, p.text), line(&t.detail, 11.0, p.text_secondary)]).collect();
    let height = laid.iter().map(|g| g.iter().map(|g| g.size().y).sum::<f32>()).fold(0.0, f32::max) + 2.0 * pad.y + 2.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    for (i, (tile, galleys)) in tiles.iter().zip(laid).enumerate() {
        let left = rect.left() + i as f32 * (tile_width + TILE_GAP);
        let frame = egui::Rect::from_min_size(egui::pos2(left, rect.top()), egui::vec2(tile_width, height));
        painter.rect_stroke(frame, CornerRadius::same(8), Stroke::new(1.0, p.card_border), egui::StrokeKind::Inside);
        let mut y = frame.top() + pad.y;
        let mut cut = Vec::new();
        for (galley, (text, shows)) in galleys.into_iter().zip([(tile.label, &[][..]), (tile.value.as_str(), tile.value_rows), (tile.detail.as_str(), tile.detail_rows)]) {
            let h = galley.size().y;
            if galley.elided {
                cut.push(text);
            } else {
                covered.extend_from_slice(shows);
            }
            painter.galley(egui::pos2(frame.left() + pad.x, y), galley, p.text);
            y += h + 1.0;
        }
        if !cut.is_empty() {
            ui.interact(frame, Id::unique(("info-tile", tile.label)), Sense::hover()).on_hover_text(cut.join("\n"));
        }
    }
}

/// The overview: one status line, then round trip, traffic, frame rate and decode time two by
/// two, each with its current value; a graph whose series never had a value is left out.
fn overview(ui: &mut egui::Ui, info: &InfoPanel, width: f32) {
    let row = |label| info.row(label).unwrap_or("—");
    let (state, up_for) = (row("State"), row("Connected for"));
    let state = if state == "Connected" { format!("Connected for {up_for}") } else { format!("{state} · connected for {up_for}") };
    let status = format!("{state} · {} · reconnects: {}", row("Transport"), row("Reconnects"));
    // The whole width, not a value column, so it usually fits on one line.
    ui.add(egui::Label::new(status).wrap());
    ui.add_space(8.0);
    let g = &info.graphs;
    let round_trip = info.glance.round_trip_quic.as_deref().or(info.glance.round_trip_udp.as_deref()).or(info.glance.round_trip_tcp.as_deref()).unwrap_or("—").to_owned();
    let graphs: Vec<(&str, [String; 1], &Graph)> = [
        ("Round trip", [round_trip], g.round_trip.as_ref()),
        ("Traffic", [format!("{} in", info.glance.receiving)], g.traffic.as_ref()),
        ("Frame rate", [row("Frame rate").to_owned()], g.frame_rate.as_ref()),
        ("Decode time", [row("Decode time").to_owned()], g.decode_time.as_ref()),
    ]
    .into_iter()
    .filter_map(|(title, value, graph)| graph.map(|graph| (title, value, graph)))
    .collect();
    if graphs.is_empty() {
        return;
    }
    let column = (width - COLUMN_GAP) / 2.0;
    for pair in graphs.chunks(2) {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = COLUMN_GAP;
            for (title, value, graph) in pair {
                ui.allocate_ui_with_layout(egui::vec2(column, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(column);
                    titled_graph(ui, title, value, graph, column, graph::SMALL_PLOT, false);
                });
            }
        });
        ui.add_space(6.0);
    }
    // One axis note for all four: they cover the same seconds.
    let p = style::current(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, graph::AXIS), Sense::hover());
    let small = egui::FontId::proportional(10.0);
    ui.painter().text(rect.left_top(), Align2::LEFT_TOP, "Each graph: the last 2 minutes", small.clone(), p.text_secondary);
    ui.painter().text(rect.right_top(), Align2::RIGHT_TOP, "now", small, p.text_secondary);
}

/// The network: tiles for the state, the round trip and what is received, full-width graphs of
/// the round trip, the traffic and UDP's retransmits with every value on their title lines, then
/// any network row not shown yet.
fn network(ui: &mut egui::Ui, info: &InfoPanel, width: f32) {
    let row = |label| info.row(label);
    let glance = &info.glance;
    let mut covered = Vec::new();
    // QUIC's round trip inside QUIC; else UDP's while a tunnel is up, TCP's otherwise.
    let (round_trip, round_trip_detail) = match (&glance.round_trip_quic, &glance.round_trip_udp, &glance.round_trip_tcp) {
        (Some(quic), _, _) => (quic.clone(), "QUIC".to_owned()),
        (None, Some(udp), tcp) => (udp.clone(), format!("UDP; TCP {}", tcp.as_deref().unwrap_or("—"))),
        (None, None, tcp) => (tcp.clone().unwrap_or_else(|| "—".to_owned()), "TCP".to_owned()),
    };
    let receiving_detail = match (&glance.round_trip_quic, &glance.receiving_udp) {
        (Some(_), _) => "all inside QUIC".to_owned(),
        (None, Some(udp)) => format!("UDP {udp}"),
        (None, None) => "all over TCP".to_owned(),
    };
    let network_tiles = [
        Tile { label: "State", value: row("State").unwrap_or("—").to_owned(), value_rows: &["State"], detail: row("Transport").unwrap_or("—").to_owned(), detail_rows: &["Transport"] },
        Tile { label: "Round trip", value: round_trip, value_rows: &[], detail: round_trip_detail, detail_rows: &[] },
        Tile { label: "Receiving", value: glance.receiving.clone(), value_rows: &[], detail: receiving_detail, detail_rows: &[] },
    ];
    tiles(ui, &network_tiles, width, &mut covered);
    let g = &info.graphs;
    if let Some(graph) = &g.round_trip {
        let parts: Vec<String> = [("QUIC", "Round trip, QUIC"), ("UDP", "Round trip, UDP"), ("TCP", "Round trip, TCP")]
            .into_iter()
            .filter_map(|(name, label)| row(label).map(|v| format!("{name} {v}")))
            .collect();
        ui.add_space(10.0);
        titled_graph(ui, "Round trip", &parts, graph, width, graph::PLOT, true);
        covered.extend(["Round trip, QUIC", "Round trip, UDP", "Round trip, TCP"]);
    }
    if let Some(graph) = &g.traffic {
        let parts = [format!("in {}", row("Receiving").unwrap_or("—")), format!("out {}", row("Sending").unwrap_or("—"))];
        ui.add_space(10.0);
        titled_graph(ui, "Traffic", &parts, graph, width, graph::PLOT, true);
        covered.extend(["Receiving", "Sending"]);
    }
    if let Some(graph) = &g.retransmits {
        ui.add_space(10.0);
        titled_graph(ui, "Retransmits, UDP", &[row("Retransmits, UDP").unwrap_or("").to_owned()], graph, width, graph::PLOT, true);
        covered.push("Retransmits, UDP");
    }
    ui.add_space(6.0);
    left_over_rows(ui, info, InfoTab::Network, &covered, width);
}

/// The display: tiles for the frame rate, the decode time and the frame size, full-width graphs
/// of the frame rate and the decode time, then the rest of the display's rows.
fn display(ui: &mut egui::Ui, info: &InfoPanel, width: f32) {
    let row = |label| info.row(label).unwrap_or("—");
    let mut covered = Vec::new();
    let display_tiles = [
        Tile { label: "Frame rate", value: row("Frame rate").to_owned(), value_rows: &["Frame rate"], detail: format!("Regions {}", row("Regions updated")), detail_rows: &["Regions updated"] },
        // The decode path and the codec are listed below in full; the tile repeats them short.
        Tile { label: "Decode time", value: row("Decode time").to_owned(), value_rows: &["Decode time"], detail: format!("{}, {}", row("Decode"), row("Codec")), detail_rows: &[] },
        Tile { label: "Frame size", value: row("Frame size").to_owned(), value_rows: &["Frame size"], detail: row("Resolution").to_owned(), detail_rows: &[] },
    ];
    tiles(ui, &display_tiles, width, &mut covered);
    let g = &info.graphs;
    for (title, graph) in [("Frame rate", &g.frame_rate), ("Decode time", &g.decode_time)] {
        if let Some(graph) = graph {
            ui.add_space(10.0);
            titled_graph(ui, title, &[row(title).to_owned()], graph, width, graph::PLOT, true);
            covered.push(title);
        }
    }
    ui.add_space(6.0);
    left_over_rows(ui, info, InfoTab::Display, &covered, width);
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
            tab: InfoTab::Overview,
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
            glance: Glance {
                round_trip_udp: Some("1250 ms".to_owned()),
                round_trip_tcp: Some("1250 ms".to_owned()),
                round_trip_quic: None,
                receiving: "1000.0 Mbit/s".to_owned(),
                receiving_udp: Some("999.9 Mbit/s".to_owned()),
            },
            graphs: full_graphs(),
        }
    }

    /// Every graph, each trace filled with a busy, gappy series.
    fn full_graphs() -> InfoGraphs {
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
        InfoGraphs {
            round_trip: Some(graph(Unit::Millis, [trace("UDP", Tone::Accent, Mark::Line, 3.0), trace("TCP", Tone::Secondary, Mark::Line, 20.0), None])),
            traffic: Some(graph(
                Unit::BitsPerSecond,
                [trace("in", Tone::Accent, Mark::Line, 5e8), trace("out", Tone::Secondary, Mark::Line, 4e5), trace("UDP in", Tone::Accent, Mark::Area, 4.9e8)],
            )),
            retransmits: Some(graph(Unit::PerSecond, [trace("", Tone::Accent, Mark::Bars, 4.0), None, None])),
            frame_rate: Some(graph(Unit::PerSecond, [trace("", Tone::Accent, Mark::Line, 30.0), None, None])),
            decode_time: Some(graph(Unit::Millis, [trace("", Tone::Accent, Mark::Line, 2.0), None, None])),
        }
    }

    /// What one drawing of the info panel showed: its size, the texts it painted in full (an
    /// elided text does not count) with where, and what was clicked.
    struct Shown {
        size: Vec2,
        texts: Vec<(String, egui::Rect)>,
        actions: Vec<UiAction>,
    }

    impl Shown {
        fn shows(&self, text: &str) -> bool {
            self.texts.iter().any(|(t, _)| t.contains(text))
        }

        fn rect_of(&self, text: &str) -> egui::Rect {
            self.texts.iter().find(|(t, _)| t == text).map(|(_, r)| *r).unwrap_or_else(|| panic!("no text {text:?}"))
        }

        /// Graphs drawn: each labels its highest value.
        fn graphs(&self) -> usize {
            self.texts.iter().filter(|(t, _)| t.starts_with("max ")).count()
        }
    }

    fn painted_texts(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Text(text) if !text.galley.elided => out.push((text.galley.text().to_owned(), text.galley.rect.translate(text.pos.to_vec2()))),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| painted_texts(s, out)),
            _ => {}
        }
    }

    /// Draws the panel below the toolbar's place in a window of `window` points; with `click`, then
    /// presses and releases the pointer there.
    fn show_panel(window: Vec2, panel: &InfoPanel, click: Option<egui::Pos2>) -> Shown {
        let ctx = Context::default();
        let input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, window)),
            events,
            ..Default::default()
        };
        let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        let mut passes = vec![Vec::new(), Vec::new(), Vec::new()];
        if let Some(pos) = click {
            passes.push(vec![egui::Event::PointerMoved(pos), button(pos, true)]);
            passes.push(vec![button(pos, false)]);
        }
        let (mut size, mut actions, mut texts) = (Vec2::ZERO, Vec::new(), Vec::new());
        for events in passes {
            let mut output = ctx.run_ui(input(events), |root| size = info_panel(root.ctx(), panel, false, 40.0, &mut actions));
            output.textures_delta.clear();
            texts.clear();
            output.shapes.iter().for_each(|clipped| painted_texts(&clipped.shape, &mut texts));
        }
        Shown { size, texts, actions }
    }

    /// Tall enough that no tab scrolls.
    const TALL: Vec2 = Vec2::new(1280.0, 2400.0);

    fn on(tab: InfoTab, panel: &InfoPanel) -> InfoPanel {
        InfoPanel { tab, ..panel.clone() }
    }

    fn section<'a>(panel: &'a InfoPanel, title: &str) -> &'a [(&'static str, String)] {
        &panel.sections.iter().find(|(t, _)| *t == title).expect("the section").1
    }

    /// The panels the tests look at: the longest values, a plausible session, and both without
    /// any graph (the first seconds of a session).
    fn panels() -> Vec<InfoPanel> {
        let bare = |panel: InfoPanel| InfoPanel { graphs: InfoGraphs::default(), ..panel };
        vec![full_panel(), sample_panel(), bare(full_panel()), bare(sample_panel())]
    }

    #[test]
    fn the_info_panel_opens_on_the_overview() {
        assert_eq!(InfoTab::default(), InfoTab::Overview);
        let shown = show_panel(TALL, &full_panel(), None);
        for tab in InfoTab::ALL {
            assert!(shown.shows(tab.name()), "the tab {tab:?}");
        }
        // The status line, and the four graphs two by two.
        for part in ["Reconnecting (attempt 12)", "2 h 03 min", "unsupported-protocol", "2 (last outage 5.8 s)"] {
            assert!(shown.shows(part), "{part}");
        }
        assert_eq!(shown.graphs(), 4);
        let (round_trip, frame_rate) = (shown.rect_of("Round trip"), shown.rect_of("Frame rate"));
        let (traffic, decode_time) = (shown.rect_of("Traffic"), shown.rect_of("Decode time"));
        assert!(traffic.left() > round_trip.right() && (traffic.top() - round_trip.top()).abs() < 1.0, "{round_trip:?} {traffic:?}");
        assert!(frame_rate.top() > round_trip.bottom() && (frame_rate.left() - round_trip.left()).abs() < 1.0, "{frame_rate:?}");
        assert!(decode_time.left() > frame_rate.right(), "{decode_time:?}");
        // Not the other tabs' rows.
        for other in ["Clipboard", "Graphics adapter", "Retransmits, UDP", "Composition"] {
            assert!(!shown.shows(other), "{other} on the overview");
        }
    }

    #[test]
    fn a_click_on_a_tab_is_reported_and_the_tab_it_names_is_shown_next() {
        let mut panel = full_panel();
        for tab in [InfoTab::Network, InfoTab::Session, InfoTab::Display, InfoTab::Overview] {
            let before = show_panel(TALL, &panel, None);
            let clicked = show_panel(TALL, &panel, Some(before.rect_of(tab.name()).center()));
            assert_eq!(clicked.actions, vec![UiAction::ShowInfoTab(tab)]);
            // As `App` does: the panel is drawn on the tab clicked from then on.
            panel.tab = tab;
            let after = show_panel(TALL, &panel, None);
            let marker = match tab {
                InfoTab::Overview => "Reconnecting (attempt 12) · ",
                InfoTab::Network => "Retransmits, UDP",
                InfoTab::Display => "Graphics adapter",
                InfoTab::Session => "Clipboard",
            };
            assert!(after.shows(marker), "{tab:?}");
        }
    }

    #[test]
    fn each_tab_shows_every_row_of_its_section() {
        for panel in panels() {
            for (tab, title) in [(InfoTab::Network, "NETWORK"), (InfoTab::Display, "DISPLAY"), (InfoTab::Session, "SESSION")] {
                let shown = show_panel(TALL, &on(tab, &panel), None);
                for (label, value) in section(&panel, title) {
                    assert!(shown.shows(value), "{tab:?}: {label} = {value}");
                }
                // And no row of another section.
                for (other, rows) in panel.sections.iter().filter(|(t, _)| *t != title) {
                    for (label, _) in rows {
                        assert!(!shown.texts.iter().any(|(t, _)| t == label), "{tab:?} shows {other}'s {label}");
                    }
                }
            }
            // The display's own rows, each under its label.
            let display = show_panel(TALL, &on(InfoTab::Display, &panel), None);
            for label in ["Resolution", "Scaling", "Codec", "Decode", "Composition", "Graphics adapter"] {
                assert!(display.texts.iter().any(|(t, _)| t == label), "{label}");
            }
            let session = show_panel(TALL, &on(InfoTab::Session, &panel), None);
            for (label, _) in section(&panel, "SESSION") {
                assert!(session.texts.iter().any(|(t, _)| t == label), "{label}");
            }
        }
    }

    #[test]
    fn every_row_of_the_panel_is_shown_on_some_tab() {
        for panel in panels() {
            let tabs: Vec<Shown> = InfoTab::ALL.into_iter().map(|tab| show_panel(TALL, &on(tab, &panel), None)).collect();
            for (label, value) in panel.sections.iter().flat_map(|(_, rows)| rows) {
                assert!(tabs.iter().any(|shown| shown.shows(value)), "{label} = {value}");
            }
        }
    }

    #[test]
    fn the_network_and_display_tabs_show_tiles_and_full_width_graphs() {
        let panel = sample_panel();
        let network = show_panel(TALL, &on(InfoTab::Network, &panel), None);
        assert_eq!(network.graphs(), 3);
        for text in ["State", "Round trip", "Receiving", "Traffic", "Retransmits, UDP", "2 min ago", "now"] {
            assert!(network.shows(text), "{text}");
        }
        // A tile per number, side by side.
        let (state, receiving) = (network.rect_of("State"), network.rect_of("Receiving"));
        assert!(receiving.left() > state.right() + 200.0 && (receiving.top() - state.top()).abs() < 1.0, "{state:?} {receiving:?}");
        let display = show_panel(TALL, &on(InfoTab::Display, &panel), None);
        assert_eq!(display.graphs(), 2);
        for text in ["Frame rate", "Decode time", "Frame size", "Regions 118 /s", "GPU, H.264 (AVC420)", "2560 × 1600"] {
            assert!(display.shows(text), "{text}");
        }
    }

    #[test]
    fn the_info_panel_is_never_wider_than_the_window() {
        for panel in panels() {
            for tab in InfoTab::ALL {
                let wide = show_panel(egui::vec2(1280.0, 1000.0), &on(tab, &panel), None);
                // The content width plus the frame's margins (16 + 8) and its stroke.
                assert!(wide.size.x >= INFO_WIDTH && wide.size.x <= INFO_WIDTH + 30.0, "{tab:?}: panel width {}", wide.size.x);
                assert!(wide.size.y <= 1000.0 - 40.0, "{tab:?}: panel height {}", wide.size.y);
                for window in [480.0, 400.0] {
                    let narrow = show_panel(egui::vec2(window, 1600.0), &on(tab, &panel), None);
                    assert!(narrow.size.x <= window, "{tab:?}: panel width {} in a {window} window", narrow.size.x);
                }
            }
            // Narrower, long values take more lines; none is cut.
            let narrow = show_panel(egui::vec2(400.0, 2400.0), &on(InfoTab::Display, &panel), None);
            for (label, value) in section(&panel, "DISPLAY") {
                assert!(narrow.shows(value), "{label} = {value}");
            }
        }
    }

    #[test]
    fn graphs_add_height_to_the_info_panel_but_never_width() {
        let without = InfoPanel { graphs: InfoGraphs::default(), ..full_panel() };
        let full = crate::graph::height(crate::graph::PLOT) + crate::graph::AXIS;
        for (tab, added_at_least) in [
            (InfoTab::Overview, 2.0 * crate::graph::height(crate::graph::SMALL_PLOT)),
            (InfoTab::Network, 3.0 * full),
            (InfoTab::Display, 2.0 * full),
            (InfoTab::Session, 0.0),
        ] {
            let with_size = show_panel(TALL, &on(tab, &full_panel()), None).size;
            let without_size = show_panel(TALL, &on(tab, &without), None).size;
            assert_eq!(with_size.x, without_size.x, "{tab:?}: graphs must fit the panel");
            let added = with_size.y - without_size.y;
            assert!(added >= added_at_least, "{tab:?}: graphs added {added}");
        }
    }

    #[test]
    fn a_graph_is_drawn_only_on_its_tabs_and_one_left_out_gives_its_rows_back() {
        let panel = full_panel();
        // The session's tab has no graph, however many there are.
        let session = show_panel(TALL, &on(InfoTab::Session, &panel), None);
        assert_eq!(session.graphs(), 0);
        assert_eq!(session.size, show_panel(TALL, &on(InfoTab::Session, &InfoPanel { graphs: InfoGraphs::default(), ..full_panel() }), None).size);
        // No round trip or traffic yet: those graphs are left out, their rows listed instead.
        let mut partial = full_panel();
        partial.graphs.round_trip = None;
        partial.graphs.traffic = None;
        let network = show_panel(TALL, &on(InfoTab::Network, &partial), None);
        assert_eq!(network.graphs(), 1);
        for label in ["Round trip, UDP", "Round trip, TCP", "Receiving", "Sending"] {
            assert!(network.texts.iter().any(|(t, _)| t == label), "{label}");
        }
        assert!(!network.texts.iter().any(|(t, _)| t == "Traffic"));
        assert_eq!(show_panel(TALL, &on(InfoTab::Overview, &partial), None).graphs(), 2);
    }

    #[test]
    fn in_a_short_window_the_info_panel_scrolls_instead_of_running_off_the_screen() {
        for tab in InfoTab::ALL {
            let shown = show_panel(egui::vec2(1280.0, 480.0), &on(tab, &full_panel()), None);
            assert!(shown.size.y <= 480.0 - 40.0, "{tab:?}: panel height {}", shown.size.y);
            assert!(shown.size.x <= INFO_WIDTH + 30.0, "{tab:?}: panel width {}", shown.size.x);
        }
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
                quic: None,
                udp_round_trip: Some(Duration::from_micros(2_200 + (wave * 600.0) as u64)),
                udp: Some(UdpTraffic { bytes_received: udp_in, bytes_sent: udp_out, retransmits }),
                frame_rate: Some(if (30..50).contains(&s) { 60.0 } else { 20.0 + wave * 40.0 }),
                decode: Some((decode, pictures)),
            };
            history.record(now, Moment::Connected(reading));
        }
        let h = &history;
        let graphs = InfoGraphs {
            round_trip: h.round_trip_graph(),
            traffic: h.traffic_graph(),
            retransmits: h.retransmit_graph(),
            frame_rate: h.frame_rate_graph(),
            decode_time: h.decode_time_graph(),
        };
        let row = |label, value: &str| (label, value.to_owned());
        InfoPanel {
            tab: InfoTab::Overview,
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
            glance: Glance {
                round_trip_udp: Some("2.4 ms".to_owned()),
                round_trip_tcp: Some("3.1 ms".to_owned()),
                round_trip_quic: None,
                receiving: crate::stats::format_bit_rate(Some(1_550_000.0)),
                receiving_udp: Some(crate::stats::format_bit_rate(Some(1_530_000.0))),
            },
            graphs,
        }
    }

    /// Draws each tab of the panel with `sample_panel`'s data, in the light and the dark palette,
    /// with the system UI font, and writes each as a PNG (`info-panel-dark-overview.png`) to
    /// `RMSTSC_PANEL_PICTURES` (a directory; the system's temporary directory without it). For looking at, not for checking: the panel is
    /// shown only in a full-screen session. `cargo test -p rmstsc-gui -- --ignored picture_of`.
    #[test]
    #[ignore = "writes pictures of the info panel; needs a graphics adapter"]
    fn picture_of_the_info_panel() {
        let dir = std::env::var_os("RMSTSC_PANEL_PICTURES").map_or_else(|| std::env::temp_dir().join("rmstsc-info-panel"), std::path::PathBuf::from);
        let sample = sample_panel();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).expect("a graphics adapter");
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).expect("a device");
        let ppp = 1.5;
        let window = egui::vec2(600.0, 900.0);
        let size = [(window.x * ppp) as u32, (window.y * ppp) as u32];
        for (dark, tab) in [false, true].into_iter().flat_map(|dark| InfoTab::ALL.map(|tab| (dark, tab))) {
            let panel = on(tab, &sample);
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
            let palette = if dark { "dark" } else { "light" };
            let path = dir.join(format!("info-panel-{palette}-{}.png", tab.name().to_lowercase()));
            crate::dump::write_png(&path, &image).expect("write the picture");
            eprintln!("wrote {}", path.display());
        }
    }
}
