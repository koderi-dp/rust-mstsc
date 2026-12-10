//! The winit application: one window showing the remote desktop. No OS-specific code here; that
//! lives behind `rmstsc-platform`.

use std::sync::Arc;

use rmstsc_input::{Events, InputTranslator, LockKeys};
use rmstsc_render::ScaleMode;
use rmstsc_resilience::StopReason;
use rmstsc_session::{SessionEvent, SessionInput, Target};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId};

use crate::gpu::Gpu;
use crate::resize::clamp_size;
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
    scale: ScaleMode,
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
    pub fn new(target: Target, scale: ScaleMode, proxy: EventLoopProxy<UserEvent>) -> Self {
        let host = target.host.clone();
        let initial_size = PhysicalSize::new(u32::from(target.width), u32::from(target.height));
        Self {
            target: Some(target),
            host,
            initial_size,
            scale,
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
        let attributes = Window::default_attributes()
            .with_title(format!("{} - connecting - rmstsc", self.host))
            .with_inner_size(self.initial_size);
        let window = Arc::new(event_loop.create_window(attributes)?);
        let gpu = Gpu::new(window.clone())?;
        let Some(mut target) = self.target.take() else { return Ok(()) };
        // The remote desktop starts at the window's real inner size (the OS may have adjusted it).
        let size = window.inner_size();
        let (width, height) = clamp_size(size.width, size.height);
        target.width = width;
        target.height = height;
        self.session = Some(session::start(target, self.proxy.clone())?);
        self.window = Some(window);
        self.gpu = Some(gpu);
        Ok(())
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
                if let Some(shown) = gpu.render(&session.framebuffer, self.scale) {
                    self.translator.set_desktop_size(shown.desktop.0, shown.desktop.1);
                    self.translator.set_viewport(shown.viewport);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput { event, .. } => self.keyboard(&event),
            WindowEvent::CursorMoved { position, .. } => {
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
