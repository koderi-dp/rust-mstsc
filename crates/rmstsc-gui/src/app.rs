//! The winit application: one window showing the remote desktop. No OS-specific code here; that
//! lives behind `rmstsc-platform`.

use std::sync::Arc;

use rmstsc_input::{Events, InputTranslator, LockKeys};
use rmstsc_render::{Layout, ScaleMode, Viewport, layout};
use rmstsc_resilience::StopReason;
use rmstsc_session::{PointerEvent, SessionEvent, SessionInput, Target};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

use crate::gpu::Gpu;
use crate::resize::{clamp_size, scale_percent};
use crate::session::{self, SessionHandle, UserEvent};

/// What the window shows in its title while not simply connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Connecting,
    Connected,
    Reconnecting { attempt: u32 },
}

pub struct App {
    /// Consumed when the window is created: the session starts with the window's size.
    target: Option<Target>,
    host: String,
    initial_size: PhysicalSize<u32>,
    start_fullscreen: bool,
    scale: ScaleMode,
    /// The session's resolution, fixed for the whole session like mstsc's.
    session_size: (u16, u16),
    /// The pointer in window pixels; in native mode it pans a window smaller than the desktop.
    pointer: PhysicalPosition<f64>,
    /// The source rectangle last drawn, to redraw only when panning changes it.
    last_source: Option<Viewport>,
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    session: Option<SessionHandle>,
    translator: InputTranslator,
    modifiers: ModifiersState,
    /// The release of a key whose press was used locally (the fullscreen shortcut) is not sent.
    swallow_release: Option<KeyCode>,
    status: Status,
    /// Why the session stopped; decides the exit code.
    pub stopped: Option<StopReason>,
    /// A failure before the session could start (window, graphics, engine).
    pub failed: Option<anyhow::Error>,
}

impl App {
    pub fn new(target: Target, scale: ScaleMode, start_fullscreen: bool, proxy: EventLoopProxy<UserEvent>) -> Self {
        let host = target.host.clone();
        let initial_size = PhysicalSize::new(u32::from(target.width), u32::from(target.height));
        Self {
            target: Some(target),
            host,
            initial_size,
            start_fullscreen,
            scale,
            session_size: (target_width(&initial_size), target_height(&initial_size)),
            pointer: PhysicalPosition::new(0.0, 0.0),
            last_source: None,
            proxy,
            window: None,
            gpu: None,
            session: None,
            translator: InputTranslator::new(),
            modifiers: ModifiersState::empty(),
            swallow_release: None,
            status: Status::Connecting,
            stopped: None,
            failed: None,
        }
    }

    fn send(&self, events: Events) {
        if events.is_empty() {
            return;
        }
        if let Some(session) = &self.session {
            session.input.send(SessionInput::FastPath(events));
        }
    }

    fn update_title(&self) {
        let Some(window) = &self.window else { return };
        let title = match self.status {
            Status::Connected => format!("{} - rmstsc", self.host),
            Status::Connecting => format!("{} - connecting - rmstsc", self.host),
            Status::Reconnecting { attempt } => format!("{} - reconnecting (attempt {attempt}) - rmstsc", self.host),
        };
        window.set_title(&title);
    }

    fn start(&mut self, event_loop: &ActiveEventLoop) -> anyhow::Result<()> {
        // `--fullscreen` starts fullscreen on the current monitor, so the session gets the monitor's
        // resolution, like mstsc with its display slider at "Full Screen".
        let attributes = Window::default_attributes()
            .with_title(format!("{} - connecting - rmstsc", self.host))
            .with_inner_size(self.initial_size)
            .with_fullscreen(self.start_fullscreen.then_some(Fullscreen::Borderless(None)));
        let window = Arc::new(event_loop.create_window(attributes)?);
        let gpu = Gpu::new(window.clone())?;
        let Some(mut target) = self.target.take() else { return Ok(()) };
        // The remote desktop starts at the window's real inner size (the OS may have adjusted it).
        let size = window.inner_size();
        let (width, height) = clamp_size(size.width, size.height);
        target.width = width;
        target.height = height;
        // The monitor's scale (175% on a 2880x1800 laptop panel), so the server draws at that size
        // instead of tiny 100% text at full resolution.
        target.scale_factor = Some(scale_percent(window.scale_factor()));
        tracing::info!(width, height, scale_factor = target.scale_factor, "session size");
        self.session_size = (width, height);
        self.session = Some(session::start(target, self.proxy.clone())?);
        self.window = Some(window);
        self.gpu = Some(gpu);
        self.apply_size_cap();
        Ok(())
    }

    /// In native mode a window may not grow past the session's resolution, as in mstsc: there is
    /// nothing more to show. Smart sizing (Fit, Stretch) and fullscreen have no cap.
    fn apply_size_cap(&self) {
        let Some(window) = &self.window else { return };
        let cap = (self.scale == ScaleMode::Native && window.fullscreen().is_none())
            .then(|| PhysicalSize::new(u32::from(self.session_size.0), u32::from(self.session_size.1)));
        window.set_max_inner_size(cap);
    }

    /// The current layout: where which part of the desktop is drawn. `None` before the first frame.
    fn current_layout(&self) -> Option<Layout> {
        let gpu = self.gpu.as_ref()?;
        let desktop = gpu.desktop_size()?;
        let (w, h) = gpu.surface_size();
        let pan = (self.pointer.x as f32 / w.max(1) as f32, self.pointer.y as f32 / h.max(1) as f32);
        Some(layout((w, h), desktop, self.scale, pan))
    }

    /// Points mouse mapping at `layout`, the same one drawn, so the pixel under the local pointer is
    /// the remote pixel it acts on.
    fn use_layout(&mut self, layout: Layout) {
        if let Some((w, h)) = self.gpu.as_ref().and_then(Gpu::desktop_size) {
            self.translator.set_desktop_size(w, h);
        }
        self.translator.set_view(layout.viewport, layout.source);
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Ctrl+Alt+S switches smart sizing on (Fit) and off (Native), like mstsc's system-menu entry.
    fn toggle_smart_sizing(&mut self) {
        self.scale = if self.scale == ScaleMode::Native { ScaleMode::Fit } else { ScaleMode::Native };
        tracing::info!(scale = ?self.scale, "scale mode");
        self.apply_size_cap();
        self.request_redraw();
    }

    /// Ctrl+Alt+Enter or Ctrl+Alt+Pause (mstsc's Ctrl+Alt+Break) toggles fullscreen.
    fn is_fullscreen_shortcut(&self, code: KeyCode) -> bool {
        self.modifiers.control_key() && self.modifiers.alt_key() && matches!(code, KeyCode::Enter | KeyCode::Pause)
    }

    fn keyboard(&mut self, event: &KeyEvent) {
        let PhysicalKey::Code(code) = event.physical_key else { return };
        let pressed = event.state == ElementState::Pressed;
        if pressed && !event.repeat && self.is_fullscreen_shortcut(code) {
            if let Some(window) = &self.window {
                let fullscreen = window.fullscreen().is_none().then_some(Fullscreen::Borderless(None));
                window.set_fullscreen(fullscreen);
            }
            self.apply_size_cap();
            self.swallow_release = Some(code);
            return;
        }
        if pressed && !event.repeat && self.modifiers.control_key() && self.modifiers.alt_key() && code == KeyCode::KeyS {
            self.toggle_smart_sizing();
            self.swallow_release = Some(code);
            return;
        }
        if !pressed && self.swallow_release == Some(code) {
            self.swallow_release = None;
            return;
        }
        let events = self.translator.key(code, pressed);
        self.send(events);
    }

    /// Shows the server's pointer shapes instead of the local arrow, like mstsc. Server-side pointer
    /// moves are not applied to the local pointer.
    fn pointer_event(&self, event_loop: &ActiveEventLoop, pointer: PointerEvent) {
        let Some(window) = &self.window else { return };
        match pointer {
            PointerEvent::Default => {
                window.set_cursor(CursorIcon::Default);
                window.set_cursor_visible(true);
            }
            PointerEvent::Hidden => window.set_cursor_visible(false),
            PointerEvent::Position { .. } => {}
            PointerEvent::Shape(shape) => {
                match CustomCursor::from_rgba(shape.rgba.to_vec(), shape.width, shape.height, shape.hotspot_x, shape.hotspot_y) {
                    Ok(source) => {
                        window.set_cursor(event_loop.create_custom_cursor(source));
                        window.set_cursor_visible(true);
                    }
                    Err(e) => tracing::warn!(error = %e, width = shape.width, height = shape.height, "unusable pointer shape"),
                }
            }
        }
    }

    fn session_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::FrameReady => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            SessionEvent::InputReset => {
                let locks = rmstsc_platform::lock_keys();
                let events =
                    self.translator.reset(LockKeys { caps: locks.caps, num: locks.num, scroll: locks.scroll });
                self.send(events);
            }
            SessionEvent::Pointer(pointer) => self.pointer_event(event_loop, pointer),
            SessionEvent::Connecting { .. } => {}
            SessionEvent::Connected => {
                tracing::info!("connected");
                self.status = Status::Connected;
                self.update_title();
            }
            SessionEvent::Reconnecting { attempt, delay } => {
                tracing::info!(attempt, delay_ms = delay.as_millis(), "reconnecting");
                self.status = Status::Reconnecting { attempt };
                self.update_title();
            }
            SessionEvent::Stopped(reason) => {
                tracing::info!(?reason, "stopped");
                self.stopped = Some(reason);
                event_loop.exit();
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() || self.failed.is_some() {
            return;
        }
        if let Err(e) = self.start(event_loop) {
            self.failed = Some(e);
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Session(event) => self.session_event(event_loop, event),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => match &self.session {
                // The session ends with `Stopped`, which exits the loop.
                Some(session) => session.close(),
                None => event_loop.exit(),
            },
            // Scale only: the remote desktop keeps its size and the picture is fitted to the window.
            // A resize request would make IronRDP reconnect (and possibly land on the lock screen)
            // on servers without Display Control, and IronRDP does not tell us whether it is there.
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.resize(size.width, size.height);
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                let (Some(gpu), Some(session)) = (&mut self.gpu, &self.session) else { return };
                gpu.upload(&session.framebuffer);
                let empty = Viewport { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };
                let layout = self.current_layout().unwrap_or(Layout { viewport: empty, source: empty });
                self.use_layout(layout);
                self.last_source = Some(layout.source);
                if let Some(gpu) = &mut self.gpu {
                    gpu.draw(layout);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput { event, .. } => self.keyboard(&event),
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = position;
                // Panning can change the shown part; map with the new layout and redraw if it did.
                if let Some(layout) = self.current_layout() {
                    self.use_layout(layout);
                    if self.last_source != Some(layout.source) {
                        self.request_redraw();
                    }
                }
                let events = self.translator.mouse_move(position);
                self.send(events);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let events = self.translator.mouse_button(button, state == ElementState::Pressed);
                self.send(events);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let events = self.translator.wheel(delta);
                self.send(events);
            }
            WindowEvent::Focused(false) => {
                let events = self.translator.focus_lost();
                self.send(events);
            }
            _ => {}
        }
    }
}

fn target_width(size: &PhysicalSize<u32>) -> u16 {
    u16::try_from(size.width).unwrap_or(u16::MAX)
}

fn target_height(size: &PhysicalSize<u32>) -> u16 {
    u16::try_from(size.height).unwrap_or(u16::MAX)
}
