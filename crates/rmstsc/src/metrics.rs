use std::time::Duration;

use rmstsc_session::SessionEvent;

#[derive(Default, serde::Serialize, Debug, PartialEq)]
pub struct Metrics {
    pub connects: u32,
    pub reconnect_attempts: u32,
    pub frames: u64,
    pub first_connect_ms: Option<u64>,
    /// Time from `Reconnecting` to the next `Connected` (or to `Stopped` if none came). Only outages of an established session count.
    pub outages_ms: Vec<u64>,
    pub stop_reason: Option<String>,
    #[serde(skip)]
    outage_started: Option<Duration>,
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl Metrics {
    pub fn record(&mut self, event: &SessionEvent, elapsed_since_start: Duration) {
        match event {
            SessionEvent::Connecting { .. } | SessionEvent::InputReset | SessionEvent::Pointer(_) => {}
            SessionEvent::Connected => {
                self.connects += 1;
                if self.first_connect_ms.is_none() {
                    self.first_connect_ms = Some(millis(elapsed_since_start));
                }
                if let Some(start) = self.outage_started.take() {
                    self.outages_ms.push(millis(elapsed_since_start.saturating_sub(start)));
                }
            }
            SessionEvent::Reconnecting { .. } => {
                self.reconnect_attempts += 1;
                // An outage spans all retries until the next Connected. Failed initial connects
                // are not an outage: there was no session to lose.
                if self.first_connect_ms.is_some() {
                    self.outage_started.get_or_insert(elapsed_since_start);
                }
            }
            SessionEvent::FrameReady => self.frames += 1,
            SessionEvent::Stopped(reason) => {
                self.stop_reason = Some(format!("{reason:?}"));
                // An outage still open at the end counts up to the stop.
                if let Some(start) = self.outage_started.take() {
                    self.outages_ms.push(millis(elapsed_since_start.saturating_sub(start)));
                }
            }
        }
    }
}
