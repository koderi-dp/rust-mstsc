//! Ctrl+Alt+Del through the client (plan 6 task 7). Windows never takes the secure attention
//! sequence from injected keys, and remote desktop clients send Ctrl+Alt+End for it (the local
//! machine keeps Ctrl+Alt+Del). So the service watches the client's keys ([`AttentionKeys`]):
//! when they amount to Ctrl+Alt+Del or Ctrl+Alt+End, the Del or End key is not injected and the
//! service asks Windows for the sequence ([`SecureAttention`]), through an [`AttentionSequence`]
//! (`rmstsc_platform::session::sas` in the service, a fake in tests).
//!
//! Only a service may ask (not the agent in the session), and only while the machine's policy
//! "software secure attention sequence" allows services. Whether it does is the machine owner's
//! choice (`rmstsc-server install --allow-ctrl-alt-del` sets it); when it does not, the service
//! logs once how to enable it and does nothing else.
//!
//! Plan 5's standalone server does none of this: its keys go to the machine as before.

use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rmstsc_platform::inject::Input;
use tracing::{info, warn};

/// Asks the OS for the secure attention sequence.
pub trait AttentionSequence: Send + Sync + 'static {
    /// The policy's value (`None`: absent).
    fn policy(&self) -> io::Result<Option<u32>>;
    /// Simulates the sequence.
    fn send(&self) -> io::Result<()>;
}

/// The platform's: `SendSAS` and the `SoftwareSASGeneration` policy (Windows; it reaches the
/// session attached to the console only).
pub struct PlatformAttention;

impl AttentionSequence for PlatformAttention {
    fn policy(&self) -> io::Result<Option<u32>> {
        rmstsc_platform::session::sas::read_policy()
    }

    fn send(&self) -> io::Result<()> {
        rmstsc_platform::session::sas::send_sas()
    }
}

/// What asking for the sequence came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    Sent,
    /// The policy does not allow services (logged once).
    NotAllowed,
    /// Reading the policy or the call failed (logged).
    Failed,
}

/// Asks for the sequence, after checking the policy each time (it can change while the service
/// runs).
pub struct SecureAttention {
    inner: Arc<dyn AttentionSequence>,
    told: AtomicBool,
}

impl SecureAttention {
    pub fn new(inner: Arc<dyn AttentionSequence>) -> Self {
        Self { inner, told: AtomicBool::new(false) }
    }

    pub fn ask(&self) -> Asked {
        match self.inner.policy() {
            Ok(value) if rmstsc_platform::session::sas::allows_services(value) => match self.inner.send() {
                Ok(()) => {
                    info!("the client asked for Ctrl+Alt+Del: the secure attention sequence was sent");
                    Asked::Sent
                }
                Err(error) => {
                    warn!(%error, "the secure attention sequence could not be sent");
                    Asked::Failed
                }
            },
            Ok(_) => {
                if !self.told.swap(true, Ordering::SeqCst) {
                    warn!(
                        "Ctrl+Alt+Del through the client is not enabled on this machine: the policy \"software secure attention sequence\" \
                         (HKLM\\{}, {}) does not allow services. To enable it, reinstall with `rmstsc-server install --allow-ctrl-alt-del` \
                         (uninstall restores the previous value), or set Computer Configuration > Administrative Templates > Windows \
                         Components > Windows Logon Options > Disable or enable software Secure Attention Sequence to Services.",
                        rmstsc_platform::session::sas::POLICY_KEY,
                        rmstsc_platform::session::sas::POLICY_VALUE,
                    );
                }
                Asked::NotAllowed
            }
            Err(error) => {
                warn!(%error, "cannot read the secure attention sequence policy; Ctrl+Alt+Del is not sent");
                Asked::Failed
            }
        }
    }
}

/// What to do with one of the client's input events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    /// Inject it.
    Pass,
    /// Do not inject it (a repeat or the release of the key that made the sequence).
    Swallow,
    /// Do not inject it, and ask for the secure attention sequence.
    Sequence,
}

/// Left and right Ctrl and Alt (the right ones extended), Shift, and the Windows keys, by scancode.
const CTRL: u8 = 0x1D;
const ALT: u8 = 0x38;
const LEFT_SHIFT: u8 = 0x2A;
const RIGHT_SHIFT: u8 = 0x36;
const LEFT_WIN: u8 = 0x5B;
const RIGHT_WIN: u8 = 0x5C;
const DELETE: u8 = 0x53;
const END: u8 = 0x4F;

/// Watches the client's keys for Ctrl+Alt+Del and Ctrl+Alt+End.
///
/// The sequence is: Del (either one: the extended key, or the keypad's) or End (the extended key
/// only: the keypad's is also 1) pressed while at least one Ctrl and one Alt are held and no
/// Shift and no Windows key is. That key's press, its repeats and its release are not injected;
/// one press asks once. Ctrl and Alt themselves always pass, so the machine sees them held and
/// released exactly as the client holds and releases them (the client sends their releases), and
/// nothing stays held. Unicode events never make the sequence. A synchronize event (sent by
/// clients when they connect and when their window gets the focus back) forgets the modifiers
/// seen, so one held when a previous client vanished does not count.
#[derive(Debug, Default)]
pub struct AttentionKeys {
    /// Modifier keys held, as (scancode, extended).
    held: BTreeSet<(u8, bool)>,
    /// The key that made the sequence, while it is held.
    swallowing: Option<(u8, bool)>,
}

impl AttentionKeys {
    fn holds(&self, scancode: u8) -> bool {
        self.held.iter().any(|(s, _)| *s == scancode)
    }

    pub fn filter(&mut self, input: &Input) -> KeyAction {
        let (scancode, extended, down) = match *input {
            Input::Key { scancode, extended, down } => (scancode, extended, down),
            Input::SyncLocks(_) => {
                self.held.clear();
                return KeyAction::Pass;
            }
            _ => return KeyAction::Pass,
        };
        let key = (scancode, extended);
        if self.swallowing == Some(key) {
            if !down {
                self.swallowing = None;
            }
            return KeyAction::Swallow;
        }
        if matches!(scancode, CTRL | ALT | LEFT_SHIFT | RIGHT_SHIFT | LEFT_WIN | RIGHT_WIN) {
            if down {
                self.held.insert(key);
            } else {
                self.held.remove(&key);
            }
            return KeyAction::Pass;
        }
        let trigger = scancode == DELETE || (scancode == END && extended);
        let modifiers = self.holds(CTRL) && self.holds(ALT) && !self.holds(LEFT_SHIFT) && !self.holds(RIGHT_SHIFT) && !self.holds(LEFT_WIN) && !self.holds(RIGHT_WIN);
        if down && trigger && modifiers {
            self.swallowing = Some(key);
            return KeyAction::Sequence;
        }
        KeyAction::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(scancode: u8, extended: bool, down: bool) -> Input {
        Input::Key { scancode, extended, down }
    }

    struct Fake {
        policy: io::Result<Option<u32>>,
        sent: std::sync::atomic::AtomicUsize,
    }

    impl AttentionSequence for Fake {
        fn policy(&self) -> io::Result<Option<u32>> {
            match &self.policy {
                Ok(value) => Ok(*value),
                Err(error) => Err(io::Error::new(error.kind(), "refused")),
            }
        }
        fn send(&self) -> io::Result<()> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn the_sequence_is_sent_only_while_the_policy_allows_services() {
        for (policy, expected) in [
            (Ok(Some(1)), Asked::Sent),
            (Ok(Some(3)), Asked::Sent),
            (Ok(None), Asked::NotAllowed),
            (Ok(Some(0)), Asked::NotAllowed),
            (Ok(Some(2)), Asked::NotAllowed),
            (Err(io::Error::from(io::ErrorKind::PermissionDenied)), Asked::Failed),
        ] {
            let fake = Arc::new(Fake { policy, sent: Default::default() });
            let attention = SecureAttention::new(fake.clone());
            assert_eq!(attention.ask(), expected);
            assert_eq!(attention.ask(), expected, "the same the second time");
            let sent = if expected == Asked::Sent { 2 } else { 0 };
            assert_eq!(fake.sent.load(Ordering::SeqCst), sent);
            // Told once, not per press.
            assert_eq!(attention.told.load(Ordering::SeqCst), expected == Asked::NotAllowed);
        }
    }

    #[test]
    fn the_sequence_needs_ctrl_and_alt_and_no_other_modifier() {
        let mut keys = AttentionKeys::default();
        // Alone, or with only Ctrl: Del and End pass.
        assert_eq!(keys.filter(&key(DELETE, true, true)), KeyAction::Pass);
        assert_eq!(keys.filter(&key(DELETE, true, false)), KeyAction::Pass);
        keys.filter(&key(CTRL, false, true));
        assert_eq!(keys.filter(&key(END, true, true)), KeyAction::Pass);
        assert_eq!(keys.filter(&key(END, true, false)), KeyAction::Pass);
        // Right Alt (extended) counts as Alt; the keypad's End (1) does not count as End.
        keys.filter(&key(ALT, true, true));
        assert_eq!(keys.filter(&key(END, false, true)), KeyAction::Pass);
        assert_eq!(keys.filter(&key(END, false, false)), KeyAction::Pass);
        // The keypad's Del does count.
        assert_eq!(keys.filter(&key(DELETE, false, true)), KeyAction::Sequence);
        assert_eq!(keys.filter(&key(DELETE, false, false)), KeyAction::Swallow);
        // A Windows key held as well: not the sequence.
        keys.filter(&key(LEFT_WIN, true, true));
        assert_eq!(keys.filter(&key(END, true, true)), KeyAction::Pass);
        keys.filter(&key(LEFT_WIN, true, false));
        assert_eq!(keys.filter(&key(END, true, false)), KeyAction::Pass);
        // A synchronize forgets Ctrl and Alt.
        keys.filter(&Input::SyncLocks(rmstsc_platform::LockKeyState::default()));
        assert_eq!(keys.filter(&key(DELETE, true, true)), KeyAction::Pass);
    }
}
