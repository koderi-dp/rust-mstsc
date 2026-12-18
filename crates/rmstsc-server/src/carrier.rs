//! How an encoded frame reaches the client (plan 7, "A frame carrier"): behind one interface, so
//! the capture thread asks the carrier whether the client has room and hands it each frame,
//! whichever way the frame goes.
//!
//! - [`EgfxCarrier`]: RDP's graphics channel (MS-RDPEGFX), through IronRDP's pipeline: the frame
//!   is a StartFrame, a WireToSurface1 and an EndFrame on the channel, and the client's frame
//!   acknowledgements fill and empty the pipeline's window.
//!
//! Set-up commands (the reset of the output, a surface's creation and mapping) always travel in
//! RDP's graphics channel; only the frames themselves go through a carrier.

use std::time::Duration;

use ironrdp_egfx::pdu::Avc420Region;
use ironrdp_server::{EgfxServerMessage, GfxServerHandle, ServerEvent};

use crate::gfx::{EventSlot, SendError};

/// One encoded frame, as the capture thread hands it to a carrier.
pub(crate) struct Frame<'a> {
    pub surface: u16,
    /// The access unit.
    pub data: &'a [u8],
    /// Where the client copies the decoded picture (exclusive right and bottom edges).
    pub regions: &'a [Avc420Region],
    /// Since the stream started.
    pub timestamp: Duration,
}

/// Where frames go.
pub(crate) trait FrameCarrier: Send {
    /// Whether the client has room for another frame: none may be encoded while it has not.
    fn ready(&mut self) -> bool;

    /// Hands `frame` to the client.
    fn send(&mut self, frame: Frame<'_>) -> Result<(), SendError>;

    /// The round trip the client's frame acknowledgements show, on average and at least, in
    /// milliseconds, when it has any.
    fn ack_rtt_ms(&self) -> Option<(f32, f32)>;
}

/// Frames in RDP's graphics channel: today's path through IronRDP.
pub(crate) struct EgfxCarrier {
    pipeline: GfxServerHandle,
    events: EventSlot,
}

impl EgfxCarrier {
    pub fn new(pipeline: GfxServerHandle, events: EventSlot) -> Self {
        Self { pipeline, events }
    }
}

impl FrameCarrier for EgfxCarrier {
    fn ready(&mut self) -> bool {
        !self.pipeline.lock().is_ok_and(|p| p.should_backpressure())
    }

    fn send(&mut self, frame: Frame<'_>) -> Result<(), SendError> {
        let mut pipeline = self.pipeline.lock().map_err(|_| SendError::Pipeline("lock poisoned".into()))?;
        let millis = u32::try_from(frame.timestamp.as_millis() % u128::from(u32::MAX)).unwrap_or(0);
        pipeline
            .try_send_avc420_frame(frame.surface, frame.data, frame.regions, millis)
            .map_err(|e| SendError::Pipeline(e.to_string()))?;
        flush(&mut pipeline, &self.events)
    }

    fn ack_rtt_ms(&self) -> Option<(f32, f32)> {
        let qoe = self.pipeline.lock().ok().and_then(|p| p.qoe_snapshot())?;
        (qoe.total_rtt_samples > 0).then_some((qoe.avg_rtt_ms, qoe.min_rtt_ms))
    }
}

/// Hands what the pipeline queued to the connection.
pub(crate) fn flush(pipeline: &mut ironrdp_egfx::server::GraphicsPipelineServer, events: &EventSlot) -> Result<(), SendError> {
    let messages = pipeline.drain_output();
    if messages.is_empty() {
        return Ok(());
    }
    let channel = pipeline.channel_id().ok_or_else(|| SendError::Pipeline("channel not open".into()))?;
    let messages = ironrdp_dvc::encode_dvc_messages(channel, messages, ironrdp_svc::ChannelFlags::empty())
        .map_err(|e| SendError::Pipeline(format!("encode: {e}")))?;
    let events = events.lock().map_err(|_| SendError::Pipeline("lock poisoned".into()))?;
    let sender = events.as_ref().ok_or_else(|| SendError::Pipeline("no connection to send to".into()))?;
    sender
        .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages }))
        .map_err(|_| SendError::Pipeline("the connection ended".into()))
}
