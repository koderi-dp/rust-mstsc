//! The egui overlay: connection dialog, reconnect card (with the picture dimmed behind it),
//! scrollbars for native mode, and the full-screen pin bar. Drawing only; what the user clicked
//! comes back as `UiAction`s for `app.rs` to carry out.

use egui::{Align2, Color32, Context, CornerRadius, Id, RichText, Sense, Vec2};
use rmstsc_render::ScaleMode;

use crate::dialog::{ConnectionForm, DisplayChoice};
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
    TryNow,
    Disconnect,
    ToggleSmartSizing,
    Minimise,
    LeaveFullscreen,
    TogglePin,
    /// A scrollbar was dragged: the native-mode view's new position (0 to 1) on that axis.
    SetPan { horizontal: bool, pan: f32 },
}

/// The full-screen pin bar's contents.
pub struct PinBar<'a> {
    pub host: &'a str,
    pub pinned: bool,
    pub smart_sizing: bool,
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
        .map(|form| dialog(ctx, form, overlay.can_remember, overlay.monitor, overlay.certificate, &mut actions));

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
        egui::Area::new(Id::unique("pin-bar")).anchor(Align2::CENTER_TOP, Vec2::ZERO).show(ctx, |ui| {
            egui::Frame::window(ui.style()).inner_margin(egui::Margin::symmetric(10, 4)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let pin = if bar.pinned { "Unpin" } else { "Pin" };
                    if ui.small_button(pin).on_hover_text("Keep this bar visible").clicked() {
                        actions.push(UiAction::TogglePin);
                    }
                    ui.label(bar.host);
                    let smart = if bar.smart_sizing { "1:1" } else { "Fit" };
                    if ui.small_button(smart).on_hover_text("Switch smart sizing (Ctrl+Alt+S)").clicked() {
                        actions.push(UiAction::ToggleSmartSizing);
                    }
                    if ui.small_button("Minimise").clicked() {
                        actions.push(UiAction::Minimise);
                    }
                    if ui.small_button("Window").on_hover_text("Leave full screen (Ctrl+Alt+Enter)").clicked() {
                        actions.push(UiAction::LeaveFullscreen);
                    }
                    if ui.small_button("Disconnect").clicked() {
                        actions.push(UiAction::Disconnect);
                    }
                });
            });
        });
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
    let surface = ctx.global_style().visuals.window_fill;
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
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
