use rmstsc_platform::{LockKeyState, lock_keys};

#[test]
fn lock_keys_can_be_read() {
    // The real state depends on the machine, so only check that reading works and is stable.
    let first: LockKeyState = lock_keys();
    let second = lock_keys();
    assert_eq!(first, second);
}

#[cfg(not(windows))]
#[test]
fn fallback_reports_all_lock_keys_off() {
    assert_eq!(lock_keys(), LockKeyState { caps: false, num: false, scroll: false });
}
