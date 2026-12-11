//! Noticing that a graphics device was lost: a driver reset or update, `DXGI_ERROR_DEVICE_REMOVED`,
//! a GPU reset, a Vulkan device lost, or `wgpu::Device::destroy`.
//!
//! wgpu reports a lost device once, through the device's lost callback, possibly from inside any
//! wgpu call on any thread. After that the device does nothing: draws, uploads and submissions are
//! ignored, and what can fail (a buffer mapping) fails. Its errors that no error scope catches would
//! panic with wgpu's default handler; a watched device logs them instead.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// Errors outside an error scope logged as warnings per device, before the rest go to debug.
const LOGGED_ERRORS: usize = 3;

#[derive(Default)]
struct State {
    /// The reason wgpu gave, once the device is lost.
    lost: OnceLock<String>,
    uncaptured: AtomicUsize,
}

/// Whether a device was lost, and why. Clones share it; it can be checked from any thread.
#[derive(Clone, Default)]
pub struct DeviceLoss(Arc<State>);

impl std::fmt::Debug for DeviceLoss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceLoss").field("lost", &self.reason()).finish()
    }
}

impl DeviceLoss {
    /// Watches `device`: it takes the device's lost callback (one per device), which records the
    /// reason and then calls `on_lost` with it, once, on whatever thread wgpu notices the loss;
    /// `on_lost` must return quickly and must not call into wgpu. It also takes the device's
    /// handler for errors outside error scopes, which logs them rather than panicking.
    pub fn watch(device: &wgpu::Device, on_lost: impl Fn(&str) + Send + Sync + 'static) -> Self {
        let loss = Self::default();
        let state = loss.0.clone();
        device.set_device_lost_callback(move |reason, message| {
            let text = if message.is_empty() { format!("{reason:?}") } else { format!("{reason:?}: {message}") };
            if state.lost.set(text).is_ok()
                && let Some(text) = state.lost.get()
            {
                on_lost(text);
            }
        });
        let state = loss.0.clone();
        device.on_uncaptured_error(Arc::new(move |error| {
            if state.lost.get().is_some() {
                // Expected on a dead device.
                tracing::debug!(%error, "GPU error on a lost device");
                return;
            }
            let count = state.uncaptured.fetch_add(1, Ordering::Relaxed);
            if count < LOGGED_ERRORS {
                tracing::warn!(%error, "GPU error outside an error scope");
            } else {
                tracing::debug!(%error, "GPU error outside an error scope");
            }
        }));
        loss
    }

    /// Records the device as lost for `reason` before wgpu says so (it does only once the device's
    /// submitted work has drained), for example when the device no longer accepts work. wgpu's
    /// report then changes nothing and `on_lost` is not called. Returns whether this call recorded
    /// the loss.
    pub fn mark_lost(&self, reason: &str) -> bool {
        self.0.lost.set(reason.to_owned()).is_ok()
    }

    /// The device was lost.
    pub fn is_lost(&self) -> bool {
        self.0.lost.get().is_some()
    }

    /// Why the device was lost, as wgpu said (`Unknown: <driver message>`, `Destroyed`).
    pub fn reason(&self) -> Option<&str> {
        self.0.lost.get().map(String::as_str)
    }
}
