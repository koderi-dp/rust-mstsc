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
    /// Connections that ended after the server took them on (whatever their end, logged on or
    /// not).
    pub connections_ended: AtomicU64,
    /// Sessions that started from the reconnect cookie the server had issued.
    pub sessions_resumed_with_cookie: AtomicU64,
    /// Connections ended because a write to the client made no progress for the stall limit.
    pub connections_ended_write_stalled: AtomicU64,
    /// Connections the OS ended with a timeout: its bound on unacknowledged data (on Linux also on
    /// a receive window that stayed closed, so a client that stopped reading usually ends here
    /// before the stall limit's own watch) or keepalive without an answer.
    pub connections_timed_out_by_the_os: AtomicU64,
    /// Sessions ended because the client acknowledged no graphics frame for the stall limit while
    /// its window was full.
    pub sessions_ended_frames_unacknowledged: AtomicU64,
    /// Sessions the service ended because the account that logged on no longer owns the session
    /// it serves.
    pub sessions_ended_by_service: AtomicU64,
    /// QUIC: Retries sent to addresses that had not proved themselves yet (one per Initial
    /// datagram: a client whose first flight is two datagrams gets two).
    pub quic_retries: AtomicU64,
    /// QUIC: refusals because enough connections were waiting for their logon (in all or from the
    /// address); one per Initial datagram, as for Retries.
    pub quic_refused: AtomicU64,
    /// QUIC: handshakes that completed.
    pub quic_handshakes: AtomicU64,
    /// QUIC: handshakes dropped because they did not complete in time.
    pub quic_handshakes_timed_out: AtomicU64,
    /// QUIC: connections closed because they opened no session stream in time.
    pub quic_no_session_stream: AtomicU64,
    /// QUIC: connections closed because they opened more than the session stream before their
    /// logon.
    pub quic_unexpected_streams: AtomicU64,
    /// QUIC: connections closed because their logon did not finish in time.
    pub quic_logons_timed_out: AtomicU64,
    /// QUIC: logged-on clients that went silent (stalled; their keys let go, encoding stopped).
    pub quic_stalls: AtomicU64,
    /// QUIC: stalled clients heard again (their picture restarts with a whole frame).
    pub quic_stalls_ended: AtomicU64,
    /// QUIC: logged-on connections that went on from a new client address.
    pub quic_paths_changed: AtomicU64,
    /// QUIC: of those, closed because the address policy refuses the new address.
    pub quic_paths_refused: AtomicU64,
    /// QUIC: hellos sent to logged-on clients.
    pub quic_hellos_sent: AtomicU64,
    /// QUIC: hellos received from clients.
    pub quic_hellos_received: AtomicU64,
    /// QUIC: clients whose hello did not come within 5 s of ours (RDP carries everything).
    pub quic_hellos_missing: AtomicU64,
    /// QUIC: input streams opened by clients.
    pub quic_input_streams: AtomicU64,
    /// QUIC: connections closed for a malformed, oversized or unexpected message or stream beside
    /// RDP.
    pub quic_protocol_errors: AtomicU64,
    /// Keyboard and mouse events that came on the input stream (they are also counted in
    /// `keyboard_events` and `mouse_events`).
    pub stream_input_events: AtomicU64,
    /// QUIC: feedback streams opened by clients (they show frames sent on streams of their own).
    pub quic_feedback_streams: AtomicU64,
    /// H.264 frames sent in RDP's graphics channel, and their access units' bytes.
    pub h264_rdp_frames: AtomicU64,
    pub h264_rdp_bytes: AtomicU64,
    /// H.264 frames sent on streams of their own (the own transport), and their access units'
    /// bytes.
    pub h264_stream_frames: AtomicU64,
    pub h264_stream_bytes: AtomicU64,
    /// Frames on streams the client reported shown, and dropped.
    pub stream_frames_shown: AtomicU64,
    pub stream_frames_dropped: AtomicU64,
    /// Key frames the client asked for on its feedback stream (a decoder error).
    pub stream_key_frames_asked: AtomicU64,
    /// Times the frames on streams went stale: the oldest unreported frame and the client's last
    /// packet were both older than the larger of 250 ms and four round trips (or the client
    /// stalled). Encoding stops until the client is heard again.
    pub stream_stale: AtomicU64,
    /// Frame streams the server gave up (reset) because they went stale.
    pub stream_frames_reset: AtomicU64,
    /// Frame streams: the waits for the congestion window, when the frames not yet reported filled
    /// the whole window (one per wait).
    pub stream_held_back: AtomicU64,
    /// Key frames flagged "restart" sent after the frames went stale.
    pub h264_restart_frames: AtomicU64,
    /// Restart frames sent at the sharp step (a restart goes at motion quality).
    pub h264_restart_frames_sharp: AtomicU64,
    /// Batches of bitmaps (and pointer updates) the screen capture handed to the RDP server.
    pub screen_batches: AtomicU64,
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
    /// Graphics surfaces made (at the start, after a resize, after the client reset its pipeline).
    pub h264_surfaces_created: AtomicU64,
    /// Times a client advertised its graphics capabilities: once when its pipeline opens, again
    /// whenever it resets the pipeline.
    pub gfx_capabilities_advertised: AtomicU64,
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
    /// Round-trip probes asked of a connection's auto-detect (see `probe`).
    pub autodetect_probes: AtomicU64,
    /// Frames for which rate control had a round trip from auto-detect.
    pub rate_rtt_looks: AtomicU64,
    /// That round trip at the last such frame, in milliseconds.
    pub rate_rtt_ms: AtomicU64,
    /// Frames for which rate control had a bandwidth from auto-detect.
    pub rate_bandwidth_looks: AtomicU64,
    /// That bandwidth at the last such frame, in kilobits per second.
    pub rate_bandwidth_kbps: AtomicU64,
    /// Sessions whose clipboard channel started sharing this machine's clipboard.
    pub clipboard_shares_started: AtomicU64,
    /// Of those, shares stopped (their session ended or was taken over).
    pub clipboard_shares_stopped: AtomicU64,
    /// Clipboard messages handed to a session (format lists, data, file streams; never logged).
    pub clipboard_messages_to_client: AtomicU64,
    /// Sound streams started (a client agreed on a format).
    pub sound_streams_started: AtomicU64,
    /// Waves handed to a session.
    pub sound_waves: AtomicU64,
    /// Bytes of PCM in those waves.
    pub sound_bytes: AtomicU64,
    /// Waves dropped because the connection had not written the earlier ones yet.
    pub sound_waves_dropped: AtomicU64,
    /// Microseconds from the capture of each wave's first frame to its handing over, in all.
    pub sound_delay_micros: AtomicU64,
    /// The longest of those.
    pub sound_longest_delay_micros: AtomicU64,
}

impl ServerStats {
    pub(crate) fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }
}
