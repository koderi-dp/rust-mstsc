//! Counters of what the server did, for the log and for tests. They hold no content: no key codes,
//! no text, no user names.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default)]
pub struct ServerStats {
    /// Connections closed because their address is not allowed.
    pub connections_refused_by_address: AtomicU64,
    /// Connections held back because their address had too many failed logons.
    pub logons_delayed: AtomicU64,
    /// Connections closed because their address had too many failed logons and enough waiting.
    pub connections_dropped_while_throttled: AtomicU64,
    /// CredSSP exchanges that ended without a logon (wrong password, refused account, aborted).
    pub logons_failed: AtomicU64,
    /// Sessions that started.
    pub sessions_started: AtomicU64,
    /// Sessions that started from the reconnect cookie the server had issued.
    pub sessions_resumed_with_cookie: AtomicU64,
    /// Keyboard events received (any kind).
    pub keyboard_events: AtomicU64,
    /// Mouse events received (any kind).
    pub mouse_events: AtomicU64,
    /// H.264 frames handed to a client's graphics pipeline (both quality steps).
    pub h264_frames: AtomicU64,
    /// Of those, frames of the sharp pass.
    pub h264_sharp_frames: AtomicU64,
    /// Of those, key frames.
    pub h264_key_frames: AtomicU64,
    /// Bytes of H.264 handed over.
    pub h264_bytes: AtomicU64,
    /// Frame acknowledgements received from clients.
    pub h264_frames_acknowledged: AtomicU64,
    /// Times the capture waited because the client's acknowledgement window was full.
    pub h264_window_full: AtomicU64,
    /// H.264 frames the GPU encoded.
    pub h264_hardware_frames: AtomicU64,
    /// Of the H.264 frames, those encoded from the capture's picture on the GPU (no copy to
    /// memory).
    pub h264_gpu_input_frames: AtomicU64,
    /// Microseconds spent encoding H.264, in all.
    pub h264_encode_micros: AtomicU64,
    /// How much rate control raised the motion quantiser, at the last frame.
    pub h264_motion_qp_offset: AtomicU64,
}

impl ServerStats {
    pub(crate) fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }
}
