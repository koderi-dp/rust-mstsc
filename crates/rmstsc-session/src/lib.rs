mod certificate;
mod clipboard;
mod engine;
mod framebuffer;
pub mod frame_stats;
pub mod graphics;
mod graphics_adapter;
mod input;
mod link;
pub mod media;
mod network;
mod pointer;
mod quic;
mod quant_stats;
mod supervisor;
pub mod udp;

pub use certificate::{CertificateProblem, ServerCertificate, format_utc};
pub use clipboard::ClipboardFactory;
pub use engine::{Engine, EngineEvent};
pub use framebuffer::{FrameSnapshot, Rect, SharedFramebuffer};
pub use graphics::{GraphicsSink, GraphicsSinkFactory};
pub use link::SharedLink;
pub use media::SharedMedia;
pub use network::{NetworkChanges, watch_route};
pub use rmstsc_platform::LinkStats;
pub use input::{InputHandle, InputSource, SessionInput, input_channel};
pub use pointer::{PointerEvent, PointerShape};
pub use quic::{ChosenTransport, OwnTransportClose, OwnTransportCounts, OwnTransportState, PauseTiming, QuicOffer, QuicStats};
pub use supervisor::{DisplayReset, RetryNow, SessionEvent, Supervisor};
pub use udp::{SharedUdp, UdpRoundTrip, UdpState, UdpTraffic};
mod ironrdp_engine;
mod pinning;

pub use pinning::{format_sha256, parse_sha256_hex};
pub use ironrdp_engine::{H264Decode, IronRdpEngine, Secret, SoundHandlerFactory, Target, UdpOffer};
/// A connection over a stream the embedder opens (see [`IronRdpEngine::new_with_stream_connector`]).
pub use ironrdp_client::config::{StreamConnector, SuppliedStream};

/// For tests in other crates (feature `test-support`): the adapter the session puts between
/// IronRDP's graphics pipeline and a [`GraphicsSink`], as an IronRDP handler.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    /// The handler a connection with `sink` gets, without frame notifications.
    pub fn graphics_handler(sink: Box<dyn crate::GraphicsSink>) -> Box<dyn ironrdp_client::config::GraphicsPipelineHandler> {
        Box::new(crate::graphics_adapter::SinkAdapter::new(sink, None))
    }
}
