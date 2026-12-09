pub use rmstsc_input::Viewport;

/// How the remote desktop is fitted into the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScaleMode {
    /// As large as fits, keeping the aspect ratio; bars fill the rest.
    #[default]
    Fit,
    /// Fill the whole window, ignoring the aspect ratio.
    Stretch,
    /// One desktop pixel per window pixel, centred. Falls back to `Fit` when the desktop is larger
    /// than the window, because a viewport may not extend past the render target.
    Native,
}

/// Where to draw a `desktop`-sized picture inside a `window`-sized target, in window pixels.
/// Either size being empty gives an empty viewport (nothing is drawn).
pub fn viewport(window: (u32, u32), desktop: (u16, u16), mode: ScaleMode) -> Viewport {
    let (ww, wh) = (window.0 as f32, window.1 as f32);
    let (dw, dh) = (f32::from(desktop.0), f32::from(desktop.1));
    if ww <= 0.0 || wh <= 0.0 || dw <= 0.0 || dh <= 0.0 {
        return Viewport { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };
    }
    let centred = |width: f32, height: f32| Viewport {
        x: ((ww - width) / 2.0).floor(),
        y: ((wh - height) / 2.0).floor(),
        width,
        height,
    };
    match mode {
        ScaleMode::Stretch => Viewport { x: 0.0, y: 0.0, width: ww, height: wh },
        ScaleMode::Native if dw <= ww && dh <= wh => centred(dw, dh),
        ScaleMode::Native | ScaleMode::Fit => {
            let scale = (ww / dw).min(wh / dh);
            centred((dw * scale).round(), (dh * scale).round())
        }
    }
}
