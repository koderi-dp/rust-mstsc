use rmstsc_platform::{CaptureState, is_system_combo, should_capture};
use winit::keyboard::KeyCode;

#[test]
fn system_keys_are_captured_when_focused_and_fullscreen() {
    assert!(should_capture(CaptureState { focused: true, fullscreen: true }));
}

#[test]
fn system_keys_stay_local_in_a_normal_window() {
    assert!(!should_capture(CaptureState { focused: true, fullscreen: false }));
}

#[test]
fn system_keys_stay_local_when_unfocused() {
    assert!(!should_capture(CaptureState { focused: false, fullscreen: true }));
    assert!(!should_capture(CaptureState { focused: false, fullscreen: false }));
}

#[test]
fn the_keys_the_os_would_act_on_are_system_combos() {
    // Windows key alone (Start) and with anything else (Win+R, Win+E, ...): the remote side gets
    // the Windows key, the other key then arrives as an ordinary key.
    assert!(is_system_combo(KeyCode::SuperLeft, false, false));
    assert!(is_system_combo(KeyCode::SuperRight, false, false));
    // Window switching and the window menu.
    assert!(is_system_combo(KeyCode::Tab, true, false));
    assert!(is_system_combo(KeyCode::Escape, true, false));
    assert!(is_system_combo(KeyCode::Space, true, false));
    // Alt+F4 closes the remote window, not this one, as in mstsc full screen.
    assert!(is_system_combo(KeyCode::F4, true, false));
    // Ctrl+Esc opens Start.
    assert!(is_system_combo(KeyCode::Escape, false, true));
}

#[test]
fn ordinary_keys_and_combos_are_not_system_combos() {
    assert!(!is_system_combo(KeyCode::Tab, false, false));
    assert!(!is_system_combo(KeyCode::Escape, false, false));
    assert!(!is_system_combo(KeyCode::KeyA, true, false));
    assert!(!is_system_combo(KeyCode::AltLeft, false, false));
    assert!(!is_system_combo(KeyCode::KeyC, false, true));
}

#[test]
fn ctrl_alt_del_is_never_captured() {
    // Windows reserves Ctrl+Alt+Del (the secure attention sequence): no hook can see it, so it is
    // not attempted. Ctrl+Alt+End sends it to the remote side instead, as in mstsc.
    assert!(!is_system_combo(KeyCode::Delete, true, true));
}

#[test]
fn fallback_capture_is_unavailable_and_never_calls_the_sink() {
    let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = called.clone();
    let capture = rmstsc_platform::fallback_system_key_capture(Box::new(move |_, _| {
        seen.store(true, std::sync::atomic::Ordering::SeqCst);
    }));
    assert!(!capture.is_available());
    capture.set_state(CaptureState { focused: true, fullscreen: true });
    assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
}

#[cfg(windows)]
#[test]
fn windows_capture_hooks_the_keyboard_and_forwards_system_keys() {
    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_LWIN,
    };

    let _one_at_a_time = HOOK_TESTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let capture = rmstsc_platform::system_key_capture(Box::new(move |code, pressed| {
        let _ = tx.lock().map(|tx| tx.send((code, pressed)));
    }))
    .expect("the hook installs");
    assert!(capture.is_available());
    assert!(
        rmstsc_platform::system_key_capture(Box::new(|_, _| {})).is_err(),
        "a second capture must be refused while one is active"
    );

    // Focused and full screen: the Windows key goes to the sink and not to the local Start menu.
    capture.set_state(CaptureState { focused: true, fullscreen: true });
    // Starting capture reinstalls the hook on its own thread; let that finish.
    std::thread::sleep(Duration::from_millis(200));
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_LWIN, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    // SAFETY: `inputs` is a valid array of keyboard INPUTs and the size is that of one INPUT.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        // No interactive desktop (a service or a CI runner without one): injection is refused.
        eprintln!("SendInput refused; skipping the forwarding check");
    } else {
        let wait = Duration::from_secs(2);
        assert_eq!(rx.recv_timeout(wait), Ok((KeyCode::SuperLeft, true)));
        assert_eq!(rx.recv_timeout(wait), Ok((KeyCode::SuperLeft, false)));
    }
    capture.set_state(CaptureState { focused: false, fullscreen: true });
    drop(capture);
    // The hook is gone: a new capture can be installed.
    let again = rmstsc_platform::system_key_capture(Box::new(|_, _| {})).expect("installs again after drop");
    drop(again);
}

/// A hook installed after ours is asked first; mstsc stays first by installing its hook again
/// whenever its window gets focus, and so must we.
#[cfg(windows)]
#[test]
fn windows_capture_comes_first_again_when_capture_restarts() {
    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_LWIN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
        SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
    };

    let _one_at_a_time = HOOK_TESTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    /// The competitor: takes every Windows-key event and passes nothing on, like a launcher that
    /// owns the Windows key.
    unsafe extern "system" fn competitor(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: for HC_ACTION `lparam` points to a KBDLLHOOKSTRUCT valid during this call.
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if info.vkCode == u32::from(VK_LWIN.0) {
                return LRESULT(1);
            }
        }
        // SAFETY: passes every other event on unchanged.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let capture = rmstsc_platform::system_key_capture(Box::new(move |code, pressed| {
        let _ = tx.lock().map(|tx| tx.send((code, pressed)));
    }))
    .expect("the hook installs");
    let capturing = CaptureState { focused: true, fullscreen: true };
    capture.set_state(capturing);

    // The competitor is installed after our hook, so Windows asks it first.
    let (id_tx, id_rx) = mpsc::channel();
    let competitor_thread = std::thread::spawn(move || {
        // SAFETY: `competitor` matches HOOKPROC and lives for the whole test binary.
        let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(competitor), None, 0) }.expect("competitor hook");
        let mut msg = MSG::default();
        // SAFETY: creates this thread's queue so the WM_QUIT below is not lost.
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
        // SAFETY: no preconditions.
        let _ = id_tx.send(unsafe { GetCurrentThreadId() });
        // SAFETY: `msg` is a valid MSG to write to.
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {}
        // SAFETY: installed on this thread above, removed once.
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    });
    let competitor_id = id_rx.recv().expect("competitor ready");

    // Capture stops (focus lost) and starts again (focus back): our hook must be asked first again.
    capture.set_state(CaptureState { focused: false, fullscreen: true });
    capture.set_state(capturing);
    std::thread::sleep(Duration::from_millis(200));

    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_LWIN, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    // SAFETY: `inputs` is a valid array of keyboard INPUTs and the size is that of one INPUT.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    let received = if sent == 0 {
        eprintln!("SendInput refused; skipping the ordering check");
        None
    } else {
        let wait = Duration::from_secs(2);
        Some((rx.recv_timeout(wait), rx.recv_timeout(wait)))
    };

    // SAFETY: posts WM_QUIT to the competitor thread's queue, created before its id was sent.
    let _ = unsafe { PostThreadMessageW(competitor_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
    let _ = competitor_thread.join();
    drop(capture);

    if let Some((down, up)) = received {
        assert_eq!(down, Ok((KeyCode::SuperLeft, true)), "the competitor took the key first");
        assert_eq!(up, Ok((KeyCode::SuperLeft, false)));
    }
}

/// Only one capture can exist per process, so the hook tests take turns.
#[cfg(windows)]
static HOOK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
