//! The built `rmstsc-gui` executable: output and exit codes through redirected streams, and (on
//! Windows) that it is a GUI-subsystem program, so a double click opens no console window.
#![allow(clippy::unwrap_used)]

use std::process::{Command, Output, Stdio};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rmstsc-gui"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

#[test]
fn help_reaches_piped_stdout_with_exit_code_0() {
    let output = run(&["--help"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Usage: rmstsc-gui"), "stdout: {stdout}");
    assert!(stdout.contains("--fullscreen"), "stdout: {stdout}");
}

#[test]
fn an_invalid_flag_reaches_piped_stderr_with_exit_code_2() {
    let output = run(&["--no-such-flag"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("error:") && stderr.contains("--no-such-flag"), "stderr: {stderr}");
    assert!(output.stdout.is_empty(), "stdout: {:?}", String::from_utf8_lossy(&output.stdout));
}

/// The PE optional header's Subsystem field: 2 is IMAGE_SUBSYSTEM_WINDOWS_GUI, 3 the console.
#[cfg(windows)]
#[test]
fn the_exe_is_a_windows_gui_program() {
    let image = std::fs::read(env!("CARGO_BIN_EXE_rmstsc-gui")).unwrap();
    let u16_at = |at: usize| u16::from_le_bytes([image[at], image[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
    assert_eq!(&image[..2], b"MZ");
    let pe = u32_at(0x3c) as usize;
    assert_eq!(&image[pe..pe + 4], b"PE\0\0");
    // The 20-byte COFF file header follows the signature, then the optional header, whose Subsystem
    // field is at offset 68 in both PE32 (magic 0x10b) and PE32+ (0x20b).
    let optional = pe + 4 + 20;
    assert!(matches!(u16_at(optional), 0x10b | 0x20b), "optional header magic {:#x}", u16_at(optional));
    assert_eq!(u16_at(optional + 68), 2, "subsystem");
}
