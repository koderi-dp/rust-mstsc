pub use rmstsc_input::Viewport;

/// How the remote desktop is fitted into the window. The session's resolution never changes with
/// the window (servers without Display Control would reconnect), so these only decide the picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScaleMode {
    /// One desktop pixel per window pixel, like mstsc without smart sizing (its default). A larger
    /// window centres the desktop; a smaller one shows part of it, panned by the pointer.
    #[default]
    Native,
    /// mstsc's smart sizing: as large as fits, keeping the aspect ratio; bars fill the rest.
    Fit,
    /// Fill the whole window, ignoring the aspect ratio.
    Stretch,
}

/// Which part of the desktop (`source`, desktop pixels) is drawn where in the window (`viewport`,
/// window pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub viewport: Viewport,
    pub source: Viewport,
}

/// Lays out a `desktop`-sized picture in a `window`-sized target. `pan` is the pointer's position as
/// a fraction of the window (0 to 1 on each axis); in native mode with a window smaller than the
/// desktop it picks the part shown, so moving the pointer across the window pans across the whole
/// desktop. Either size being empty gives an empty layout (nothing is drawn).
pub fn layout(window: (u32, u32), desktop: (u16, u16), mode: ScaleMode, pan: (f32, f32)) -> Layout {
    let (ww, wh) = (window.0 as f32, window.1 as f32);
    let (dw, dh) = (f32::from(desktop.0), f32::from(desktop.1));
    let empty = Viewport { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };
    if ww <= 0.0 || wh <= 0.0 || dw <= 0.0 || dh <= 0.0 {
        return Layout { viewport: empty, source: empty };
    }
    let whole = Viewport { x: 0.0, y: 0.0, width: dw, height: dh };
    match mode {
        ScaleMode::Stretch => Layout { viewport: Viewport { x: 0.0, y: 0.0, width: ww, height: wh }, source: whole },
        ScaleMode::Fit => {
            let scale = (ww / dw).min(wh / dh);
            let (w, h) = ((dw * scale).round(), (dh * scale).round());
            let viewport = Viewport { x: ((ww - w) / 2.0).floor(), y: ((wh - h) / 2.0).floor(), width: w, height: h };
            Layout { viewport, source: whole }
        }
        ScaleMode::Native => {
            // Per axis: centre if the desktop fits, otherwise show a window-sized part chosen by `pan`.
            let axis = |window: f32, desktop: f32, pan: f32| -> (f32, f32, f32, f32) {
                if desktop <= window {
                    (((window - desktop) / 2.0).floor(), desktop, 0.0, desktop)
                } else {
                    let offset = ((desktop - window) * pan.clamp(0.0, 1.0)).round();
                    (0.0, window, offset, window)
                }
            };
            let (vx, vw, sx, sw) = axis(ww, dw, pan.0);
            let (vy, vh, sy, sh) = axis(wh, dh, pan.1);
            Layout {
                viewport: Viewport { x: vx, y: vy, width: vw, height: vh },
                source: Viewport { x: sx, y: sy, width: sw, height: sh },
            }
        }
    }
}
