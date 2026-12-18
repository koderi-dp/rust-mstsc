//! What the window shows about the session: nothing while connected, a card while paused or
//! reconnecting.

use std::time::{Duration, Instant};

use rmstsc_resilience::StopReason;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The first connection; the window still shows the dialog or an empty picture.
    Connecting,
    Connected,
    /// The link dropped at `down_since`; attempt `attempt` starts at `next_try`.
    Reconnecting { attempt: u32, down_since: Instant, next_try: Instant },
    /// The connection went silent at `since` and is kept (the own transport's pause): nothing is
    /// retried, the picture stays.
    Paused { since: Instant },
}

impl Status {
    /// The card's title and detail line, or `None` when no card is shown.
    pub fn text(&self, now: Instant) -> Option<(String, String)> {
        if let Status::Paused { since } = *self {
            let silent = now.saturating_duration_since(since).as_secs();
            return Some((
                "Network lost: waiting".to_owned(),
                format!("No answer for {}:{:02} · the session is kept", silent / 60, silent % 60),
            ));
        }
        let Status::Reconnecting { attempt, down_since, next_try } = *self else { return None };
        let down = now.saturating_duration_since(down_since).as_secs();
        let next = if next_try > now {
            format!("next try in {} s", next_try.duration_since(now).as_secs_f32().ceil() as u64)
        } else {
            "trying now".to_owned()
        };
        Some((
            "Reconnecting…".to_owned(),
            format!("Connection lost {}:{:02} ago · attempt {attempt} · {next}", down / 60, down % 60),
        ))
    }

    /// Keyboard and mouse go to the session only while connected; otherwise they would be lost or
    /// queued against a connection that is not there.
    pub fn accepts_input(&self) -> bool {
        matches!(self, Status::Connected)
    }

    /// Whether a card shown now offers "Try now" (the reconnect card, and the card of a display
    /// being recovered): not while paused, which has nothing to try; the connection is still there.
    pub fn offers_try_now(&self) -> bool {
        !matches!(self, Status::Paused { .. })
    }

    /// Whether a card counts its time (and the window redraws for it twice a second).
    pub fn ticks(&self) -> bool {
        matches!(self, Status::Reconnecting { .. } | Status::Paused { .. })
    }
}

/// How often the reconnect card's countdown redraws.
pub const CARD_TICK: Duration = Duration::from_millis(500);

/// How often the open connection-info panel refreshes its numbers.
pub const INFO_TICK: Duration = Duration::from_secs(1);

/// When the window must next redraw by itself: when egui's own timer is due (`repaint_delay`, for
/// example a blinking text cursor; `Duration::MAX` means never), and at least every `tick` (the
/// reconnect card's countdown, the info panel's numbers). `None` means wait for the next input or
/// session event: an idle window draws nothing.
pub fn next_wake(now: Instant, repaint_delay: Duration, tick: Option<Duration>) -> Option<Instant> {
    let egui = (repaint_delay != Duration::MAX).then(|| now + repaint_delay);
    let card = tick.map(|tick| now + tick);
    match (egui, card) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Whether the full-screen pin bar shows, given whether it showed and the pointer's height in
/// physical pixels: it appears when the pointer touches the top edge and stays while the pointer is
/// over it, so its buttons can be clicked.
pub fn pin_bar_visible(shown: bool, pointer_y: f64, pixels_per_point: f64) -> bool {
    const EDGE_PIXELS: f64 = 6.0;
    const BAR_POINTS: f64 = 40.0;
    if shown { pointer_y <= BAR_POINTS * pixels_per_point } else { pointer_y <= EDGE_PIXELS }
}

/// Whether a window that reports itself maximised goes to full screen instead, as in mstsc: only
/// while a session is on, and not when it is full screen already (Windows may still report it
/// maximised then).
pub fn maximise_to_fullscreen(session: bool, maximised: bool, fullscreen: bool) -> bool {
    session && maximised && !fullscreen
}

/// Why the session stopped, in plain words for the dialog. A server's deliberate ending says why,
/// as far as the server told (`ServerEndReason`'s sentence).
pub fn stop_message(reason: StopReason) -> String {
    let text = match reason {
        StopReason::UserClosed => "Disconnected.",
        StopReason::AuthFailed => "Wrong user name or password.",
        StopReason::NegotiationFailed => {
            "Couldn't connect securely. Check the computer name, or the certificate it presents."
        }
        StopReason::ConnectRejected => "The remote computer refused the connection.",
        StopReason::CertificateRejected => "The remote computer's certificate was not accepted.",
        StopReason::ServerClosed(why) => return why.to_string(),
        StopReason::AttemptsExhausted | StopReason::OutageTooLong => "Couldn't reconnect to the computer.",
    };
    text.to_owned()
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use rmstsc_resilience::{ServerEndReason, StopReason};

    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn banner_text_for_each_status() {
        let now = Instant::now();
        assert_eq!(Status::Connecting.text(now), None, "the first connection shows no card");
        assert_eq!(Status::Connected.text(now), None);
        let reconnecting = Status::Reconnecting { attempt: 4, down_since: now - s(42), next_try: now + s(6) };
        assert_eq!(
            reconnecting.text(now),
            Some(("Reconnecting…".to_owned(), "Connection lost 0:42 ago · attempt 4 · next try in 6 s".to_owned()))
        );
        // Once the wait is over the attempt is running.
        let trying = Status::Reconnecting { attempt: 4, down_since: now - s(125), next_try: now - s(1) };
        assert_eq!(trying.text(now).unwrap().1, "Connection lost 2:05 ago · attempt 4 · trying now");
    }

    #[test]
    fn a_pause_has_its_own_card_without_try_now_and_takes_no_input() {
        let now = Instant::now();
        let paused = Status::Paused { since: now - s(12) };
        assert_eq!(paused.text(now), Some(("Network lost: waiting".to_owned(), "No answer for 0:12 · the session is kept".to_owned())));
        assert!(!paused.accepts_input(), "input while paused is dropped");
        assert!(!paused.offers_try_now());
        assert!(paused.ticks());
        let reconnecting = Status::Reconnecting { attempt: 1, down_since: now, next_try: now };
        assert!(reconnecting.offers_try_now() && reconnecting.ticks());
        assert!(!Status::Connected.ticks());
    }

    #[test]
    fn stop_reasons_in_plain_words() {
        assert_eq!(stop_message(StopReason::AuthFailed), "Wrong user name or password.");
        assert_eq!(stop_message(StopReason::AttemptsExhausted), "Couldn't reconnect to the computer.");
        assert_eq!(stop_message(StopReason::OutageTooLong), "Couldn't reconnect to the computer.");
        assert_eq!(stop_message(StopReason::ServerClosed(ServerEndReason::Other(None))), "The remote computer ended the session.");
        assert!(stop_message(StopReason::NegotiationFailed).contains("certificate"));
        assert_eq!(stop_message(StopReason::CertificateRejected), "The remote computer's certificate was not accepted.");
    }

    #[test]
    fn a_servers_ending_says_why() {
        use ServerEndReason as R;
        let said = |why| stop_message(StopReason::ServerClosed(why));
        assert_eq!(said(R::LoggedOff), "You were logged off from the remote computer.");
        assert_eq!(said(R::Disconnected), "An administrator or Windows disconnected the session.");
        assert_eq!(said(R::Replaced), "Another connection took over the session.");
        assert_eq!(said(R::LogonRefused), "The remote computer refused the logon.");
        assert_eq!(said(R::TimedOut), "The session timed out on the remote computer.");
        assert_eq!(said(R::Other(Some(0x0000_0102))), "The remote computer ended the session (code 0x00000102).");
    }

    #[test]
    fn input_goes_to_the_session_only_when_connected() {
        let now = Instant::now();
        assert!(Status::Connected.accepts_input());
        assert!(!Status::Connecting.accepts_input());
        assert!(!Status::Reconnecting { attempt: 1, down_since: now, next_try: now }.accepts_input());
    }
}

#[cfg(test)]
mod pin_bar_tests {
    use super::*;

    #[test]
    fn pin_bar_appears_at_the_top_edge_and_stays_while_hovered() {
        let ppp = 1.75;
        // Hidden: appears only when the pointer reaches the top edge.
        assert!(!pin_bar_visible(false, 20.0, ppp));
        assert!(pin_bar_visible(false, 2.0, ppp));
        // Shown: stays while the pointer is over the bar (40 points tall at 175%: 70 pixels).
        assert!(pin_bar_visible(true, 60.0, ppp));
        assert!(!pin_bar_visible(true, 90.0, ppp));
    }
}

#[cfg(test)]
mod maximise_tests {
    use super::*;

    #[test]
    fn maximising_a_session_window_means_full_screen() {
        // As in mstsc: the maximise button, a double click on the title bar, Win+Up or snapping to
        // the top edge put a session window into full screen.
        assert!(maximise_to_fullscreen(true, true, false));
    }

    #[test]
    fn without_a_session_maximise_keeps_its_meaning() {
        // The connection dialog and the certificate prompt.
        assert!(!maximise_to_fullscreen(false, true, false));
    }

    #[test]
    fn a_full_screen_window_is_not_converted_again() {
        // The window may still report itself maximised while (or just after) it goes full screen;
        // that must not start another conversion.
        assert!(!maximise_to_fullscreen(true, true, true));
    }

    #[test]
    fn a_normal_window_stays_as_it_is() {
        // After leaving full screen the window returns to its normal size: no bounce back.
        assert!(!maximise_to_fullscreen(true, false, false));
        assert!(!maximise_to_fullscreen(true, false, true));
        assert!(!maximise_to_fullscreen(false, false, false));
    }
}

#[cfg(test)]
mod wake_tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn an_idle_window_sleeps_until_something_happens() {
        // egui's "no repaint needed" is Duration::MAX: no timed wake-up at all (no busy redraw).
        let now = Instant::now();
        assert_eq!(next_wake(now, Duration::MAX, None), None);
    }

    #[test]
    fn egui_timers_wake_the_window_when_due() {
        // A blinking text cursor asks for a repaint in about half a second.
        let now = Instant::now();
        assert_eq!(next_wake(now, Duration::from_millis(500), None), Some(now + Duration::from_millis(500)));
    }

    #[test]
    fn the_reconnect_card_ticks_at_least_twice_a_second() {
        let now = Instant::now();
        assert_eq!(next_wake(now, Duration::MAX, Some(CARD_TICK)), Some(now + CARD_TICK));
        assert_eq!(next_wake(now, Duration::from_millis(100), Some(CARD_TICK)), Some(now + Duration::from_millis(100)));
    }

    #[test]
    fn the_open_info_panel_refreshes_once_a_second() {
        let now = Instant::now();
        assert_eq!(next_wake(now, Duration::MAX, Some(INFO_TICK)), Some(now + Duration::from_secs(1)));
    }
}
