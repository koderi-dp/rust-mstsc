//! What the window does when its graphics device is lost: which display to build next, on which
//! adapters, and when to give up. Pure: time is an argument.
//!
//! # Rebuilding
//!
//! Every loss rebuilds the window's device. Each build tries the adapters in
//! [`adapter_order`]: the backend in use before (or wgpu's own choice at start-up), the platform's
//! other backends, then the software adapter (WARP on Windows, llvmpipe or lavapipe on Linux).
//! Only when none of them works does the client exit, with an error.
//!
//! # Stepping down
//!
//! A device lost [`REPEAT_LIMIT`] times within [`REPEAT_WINDOW`] is not rebuilt the same way
//! again. The display steps down one rung per such run of losses, with one warning per step:
//!
//! 1. H.264 pictures no longer stay on the GPU (GPU decode with GPU composition, the default on
//!    Windows): decoded on the CPU and uploaded as planes, for the rest of the run.
//! 2. The software adapter only. With GPU composition this is composition on the CPU, through
//!    wgpu's software rasterizer: the client cannot switch a running session to IronRDP's own CPU
//!    compositor (its graphics handler is fixed when the session starts), and logging in again
//!    would be a new authentication.
//! 3. Give up: the client exits with an error.
//!
//! Rungs that do not apply (no GPU pictures to drop) are skipped.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Losses within [`REPEAT_WINDOW`] that make the display step down.
pub const REPEAT_LIMIT: usize = 3;
pub const REPEAT_WINDOW: Duration = Duration::from_secs(60);

/// How the window draws, and how the session's pictures reach it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    /// H.264 pictures stay on the GPU (DirectX 12 import of the decoder's textures).
    pub gpu_pictures: bool,
    /// The desktop is composed on the GPU (unless `--no-gpu-compose`, or the compositor cannot be
    /// created). Fixed for the run.
    pub gpu_compose: bool,
    /// Only the software adapter.
    pub software: bool,
}

/// One step down the ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepDown {
    /// Pictures decoded on the CPU and uploaded, no longer kept on the GPU.
    GpuPicturesOff,
    /// The software adapter only.
    SoftwareAdapter,
}

impl StepDown {
    /// The warning logged for the step.
    pub fn describe(self) -> &'static str {
        match self {
            StepDown::GpuPicturesOff => {
                "the graphics device was lost repeatedly; H.264 pictures are now decoded on the CPU instead of staying on the GPU"
            }
            StepDown::SoftwareAdapter => {
                "the graphics device was lost repeatedly; the window now draws (and composes) on the software adapter, on the CPU"
            }
        }
    }
}

/// What to do about one loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LossAction {
    /// Build a new device for `mode`, after taking `step` (if any).
    Rebuild {
        mode: Mode,
        step: Option<StepDown>,
        /// The session's picture state was on the lost device (GPU composition): only a new
        /// connection makes the server send it again.
        reconnect: bool,
    },
    /// Every rung was tried: exit with an error.
    GiveUp,
}

/// The ladder: the current mode and the recent losses.
#[derive(Debug)]
pub struct DisplayLadder {
    mode: Mode,
    losses: VecDeque<Instant>,
}

impl DisplayLadder {
    /// Starts at the mode the command line asked for.
    pub fn new(requested: Mode) -> Self {
        Self { mode: requested, losses: VecDeque::new() }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The device was lost at `now`.
    pub fn on_loss(&mut self, now: Instant) -> LossAction {
        self.losses.push_back(now);
        while self.losses.front().is_some_and(|&at| now.saturating_duration_since(at) >= REPEAT_WINDOW) {
            self.losses.pop_front();
        }
        let mut step = None;
        if self.losses.len() >= REPEAT_LIMIT {
            self.losses.clear();
            step = Some(if self.mode.gpu_pictures {
                self.mode.gpu_pictures = false;
                StepDown::GpuPicturesOff
            } else if !self.mode.software {
                self.mode.software = true;
                StepDown::SoftwareAdapter
            } else {
                return LossAction::GiveUp;
            });
        }
        LossAction::Rebuild { mode: self.mode, step, reconnect: self.mode.gpu_compose }
    }

    /// A build did not give GPU pictures although the mode asked for them (no DirectX 12 adapter
    /// with NV12, or the import cannot be set up): the mode follows what was built.
    pub fn without_gpu_pictures(&mut self) {
        self.mode.gpu_pictures = false;
    }

    /// The compositor cannot be created (checked at start-up): the framebuffer composes, so the
    /// pictures cannot stay on the GPU and a lost device needs no new connection.
    pub fn without_gpu_compose(&mut self) {
        self.mode.gpu_compose = false;
        self.mode.gpu_pictures = false;
    }

    /// The only build that worked was on the software adapter.
    pub fn on_software(&mut self) {
        self.mode.software = true;
    }
}

/// Where to look for an adapter, in [`adapter_order`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterChoice {
    /// wgpu's own choice over every backend (what the window used before task 6).
    Default,
    Backend(wgpu::Backend),
    /// The software adapter (`force_fallback_adapter`), on any backend.
    Software,
}

/// The backends this platform's window can draw with, in order of preference.
pub fn platform_backends() -> &'static [wgpu::Backend] {
    if cfg!(windows) {
        &[wgpu::Backend::Dx12, wgpu::Backend::Vulkan, wgpu::Backend::Gl]
    } else if cfg!(target_os = "macos") {
        &[wgpu::Backend::Metal]
    } else {
        &[wgpu::Backend::Vulkan, wgpu::Backend::Gl]
    }
}

/// The adapters to try for `mode`, in order: GPU pictures need DirectX 12, so it comes first for
/// them; otherwise the backend in use before (`previous`), or wgpu's own choice when there was none;
/// then the other backends of `platform`; the software adapter last. With `mode.software`, only it.
pub fn adapter_order(platform: &[wgpu::Backend], previous: Option<wgpu::Backend>, mode: Mode) -> Vec<AdapterChoice> {
    if mode.software {
        return vec![AdapterChoice::Software];
    }
    let first = if mode.gpu_pictures && platform.contains(&wgpu::Backend::Dx12) {
        AdapterChoice::Backend(wgpu::Backend::Dx12)
    } else {
        previous.map_or(AdapterChoice::Default, AdapterChoice::Backend)
    };
    let mut order = vec![first];
    order.extend(platform.iter().map(|&b| AdapterChoice::Backend(b)).filter(|&choice| choice != first));
    order.push(AdapterChoice::Software);
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::Backend::{Dx12, Gl, Metal, Vulkan};

    const ALL: Mode = Mode { gpu_pictures: true, gpu_compose: true, software: false };
    const COMPOSE: Mode = Mode { gpu_pictures: false, gpu_compose: true, software: false };
    const PLAIN: Mode = Mode { gpu_pictures: false, gpu_compose: false, software: false };

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_single_loss_rebuilds_the_same_display() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(ALL);
        assert_eq!(ladder.on_loss(t), LossAction::Rebuild { mode: ALL, step: None, reconnect: true });
        let mut plain = DisplayLadder::new(PLAIN);
        assert_eq!(plain.on_loss(t), LossAction::Rebuild { mode: PLAIN, step: None, reconnect: false }, "the framebuffer survives");
    }

    #[test]
    fn losses_spread_over_more_than_a_minute_never_step_down() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(ALL);
        for n in 0..20 {
            assert_eq!(ladder.on_loss(t + s(31 * n)), LossAction::Rebuild { mode: ALL, step: None, reconnect: true }, "loss {n}");
        }
    }

    #[test]
    fn three_losses_within_a_minute_step_down_one_rung_each_and_then_give_up() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(ALL);
        let mut at = t;
        let mut three = |ladder: &mut DisplayLadder| {
            let mut last = None;
            for _ in 0..3 {
                at += s(10);
                last = Some(ladder.on_loss(at));
            }
            last.unwrap_or(LossAction::GiveUp)
        };
        assert_eq!(three(&mut ladder), LossAction::Rebuild { mode: COMPOSE, step: Some(StepDown::GpuPicturesOff), reconnect: true });
        let software = Mode { software: true, ..COMPOSE };
        assert_eq!(three(&mut ladder), LossAction::Rebuild { mode: software, step: Some(StepDown::SoftwareAdapter), reconnect: true });
        assert_eq!(ladder.mode(), software);
        assert_eq!(three(&mut ladder), LossAction::GiveUp);
    }

    #[test]
    fn the_count_starts_again_after_each_step() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(ALL);
        for n in 0..3 {
            ladder.on_loss(t + s(n));
        }
        assert_eq!(ladder.mode(), COMPOSE);
        // Two more losses right after the step are not yet a run of three.
        assert_eq!(ladder.on_loss(t + s(4)), LossAction::Rebuild { mode: COMPOSE, step: None, reconnect: true });
        assert_eq!(ladder.on_loss(t + s(5)), LossAction::Rebuild { mode: COMPOSE, step: None, reconnect: true });
    }

    #[test]
    fn a_loss_exactly_a_minute_old_no_longer_counts() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(PLAIN);
        ladder.on_loss(t);
        ladder.on_loss(t + s(30));
        assert_eq!(ladder.on_loss(t + s(60)), LossAction::Rebuild { mode: PLAIN, step: None, reconnect: false });
        assert_eq!(
            ladder.on_loss(t + s(61)),
            LossAction::Rebuild { mode: Mode { software: true, ..PLAIN }, step: Some(StepDown::SoftwareAdapter), reconnect: false }
        );
    }

    #[test]
    fn without_gpu_pictures_the_first_step_is_the_software_adapter() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(ALL);
        ladder.without_gpu_pictures();
        for n in 0..2 {
            ladder.on_loss(t + s(n));
        }
        assert_eq!(
            ladder.on_loss(t + s(2)),
            LossAction::Rebuild { mode: Mode { software: true, ..COMPOSE }, step: Some(StepDown::SoftwareAdapter), reconnect: true }
        );
    }

    #[test]
    fn without_gpu_composition_a_loss_keeps_the_framebuffer_and_needs_no_reconnect() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(ALL);
        ladder.without_gpu_compose();
        assert_eq!(ladder.mode(), PLAIN);
        assert_eq!(ladder.on_loss(t), LossAction::Rebuild { mode: PLAIN, step: None, reconnect: false });
    }

    #[test]
    fn a_display_already_on_the_software_adapter_gives_up_after_repeated_losses() {
        let t = Instant::now();
        let mut ladder = DisplayLadder::new(PLAIN);
        ladder.on_software();
        ladder.on_loss(t);
        ladder.on_loss(t + s(1));
        assert_eq!(ladder.on_loss(t + s(2)), LossAction::GiveUp);
    }

    #[test]
    fn the_backend_in_use_is_tried_first_then_the_others_then_software() {
        let windows = [Dx12, Vulkan, Gl];
        use AdapterChoice::{Backend, Default, Software};
        assert_eq!(adapter_order(&windows, None, PLAIN), [Default, Backend(Dx12), Backend(Vulkan), Backend(Gl), Software]);
        assert_eq!(adapter_order(&windows, Some(Vulkan), PLAIN), [Backend(Vulkan), Backend(Dx12), Backend(Gl), Software]);
        assert_eq!(adapter_order(&windows, Some(Gl), COMPOSE), [Backend(Gl), Backend(Dx12), Backend(Vulkan), Software]);
        assert_eq!(adapter_order(&[Metal], Some(Metal), PLAIN), [Backend(Metal), Software]);
    }

    #[test]
    fn gpu_pictures_try_directx_12_first() {
        use AdapterChoice::{Backend, Software};
        let windows = [Dx12, Vulkan, Gl];
        assert_eq!(adapter_order(&windows, None, ALL), [Backend(Dx12), Backend(Vulkan), Backend(Gl), Software]);
        assert_eq!(adapter_order(&windows, Some(Vulkan), ALL), [Backend(Dx12), Backend(Vulkan), Backend(Gl), Software]);
        // Without DirectX 12 (Linux), the pictures are not kept on the GPU anyway.
        assert_eq!(adapter_order(&[Vulkan, Gl], Some(Vulkan), ALL), [Backend(Vulkan), Backend(Gl), Software]);
    }

    #[test]
    fn the_software_rung_tries_only_the_software_adapter() {
        let mode = Mode { software: true, ..ALL };
        assert_eq!(adapter_order(&[Dx12, Vulkan], Some(Dx12), mode), [AdapterChoice::Software]);
    }

    #[test]
    fn every_platform_lists_at_least_one_backend() {
        assert!(!platform_backends().is_empty());
    }
}
