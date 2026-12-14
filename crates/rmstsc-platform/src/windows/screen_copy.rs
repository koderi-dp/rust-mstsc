//! GDI copies of the primary display, for `crate::capture::ScreenCopy`: the screen agent's
//! fallback on the secure desktop when Desktop Duplication is refused there (plan 6 task 7).
//!
//! Each copy is `BitBlt` from the screen's device context (of the calling thread's desktop) into a
//! bitmap of our own, then `GetDIBits` as 32-bit top-down BGRA. Slow (a whole-screen copy through
//! the CPU), which is acceptable for a password prompt.

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, GetDIBits, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::capture::{CaptureError, OutputInfo, Refusal};

fn failed(what: &'static str) -> CaptureError {
    let error = windows::core::Error::from_thread();
    CaptureError::Os { what, code: error.code().0, message: error.message() }
}

/// The primary display as GDI sees it from the calling thread: at the desktop's origin, the size
/// `GetSystemMetrics` gives (in real pixels: the process is made DPI aware first).
pub(crate) fn primary_output() -> Result<OutputInfo, CaptureError> {
    crate::windows::capture::check_interactive()?;
    // SAFETY: a process-wide setting with a predefined context value; no pointers. Fails
    // harmlessly when the awareness was already set.
    let _ = unsafe {
        windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    };
    // SAFETY: no pointers.
    let metric = |index| unsafe { GetSystemMetrics(index) };
    let size = |v: i32| u32::try_from(v).unwrap_or(0);
    let (width, height) = (size(metric(SM_CXSCREEN)), size(metric(SM_CYSCREEN)));
    if width == 0 || height == 0 {
        return Err(CaptureError::NoDisplay);
    }
    Ok(OutputInfo {
        name: "GDI primary display".into(),
        width,
        height,
        left: 0,
        top: 0,
        desktop: (metric(SM_XVIRTUALSCREEN), metric(SM_YVIRTUALSCREEN), size(metric(SM_CXVIRTUALSCREEN)), size(metric(SM_CYVIRTUALSCREEN))),
    })
}

/// The screen's device context, released on drop.
struct ScreenDc(HDC);

impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: the context came from GetDC(NULL) on this thread and is released once, here.
        unsafe { ReleaseDC(None, self.0) };
    }
}

/// A memory device context, deleted on drop.
struct MemoryDc(HDC);

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: the context came from CreateCompatibleDC, is owned by this value alone, and no
        // bitmap of ours is selected into it any more (`Selected` puts the old one back first).
        let _ = unsafe { DeleteDC(self.0) };
    }
}

/// A bitmap, deleted on drop.
struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: the bitmap came from CreateCompatibleBitmap, is owned by this value alone and is
        // no longer selected into a context (dropped after `Selected`).
        let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
    }
}

/// A bitmap selected into a memory context; the context's previous object is put back on drop.
struct Selected<'a> {
    dc: &'a MemoryDc,
    previous: HGDIOBJ,
}

impl Drop for Selected<'_> {
    fn drop(&mut self) {
        // SAFETY: `previous` is what SelectObject returned for this context.
        unsafe { SelectObject(self.dc.0, self.previous) };
    }
}

pub(crate) struct Copier {
    output: OutputInfo,
}

impl Copier {
    pub(crate) fn open() -> Result<Self, CaptureError> {
        Ok(Self { output: primary_output()? })
    }

    pub(crate) fn output(&self) -> &OutputInfo {
        &self.output
    }

    /// The whole primary display, BGRA, `width * 4` bytes per row, top row first. Refused (as
    /// Desktop Duplication would be) while another desktop than the calling thread's takes the
    /// input: a copy of a desktop that is not in front would show nothing useful.
    pub(crate) fn grab(&mut self) -> Result<Vec<u8>, CaptureError> {
        if crate::windows::capture::secure_desktop_in_front() == Some(true) {
            return Err(CaptureError::Refused(Refusal { display_off: None, secure_desktop: Some(true) }));
        }
        let (width, height) = (self.output.width, self.output.height);
        let (w, h) = (i32::try_from(width).unwrap_or(i32::MAX), i32::try_from(height).unwrap_or(i32::MAX));
        // SAFETY: no pointers; a null window means the whole screen of this thread's desktop. The
        // context is released by `ScreenDc`.
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return Err(failed("GetDC"));
        }
        let screen = ScreenDc(screen);
        // SAFETY: a valid screen context; the new context is deleted by `MemoryDc`.
        let memory = unsafe { CreateCompatibleDC(Some(screen.0)) };
        if memory.is_invalid() {
            return Err(failed("CreateCompatibleDC"));
        }
        let memory = MemoryDc(memory);
        // SAFETY: a valid screen context and a positive size; the bitmap is deleted by `Bitmap`.
        let bitmap = unsafe { CreateCompatibleBitmap(screen.0, w, h) };
        if bitmap.is_invalid() {
            return Err(failed("CreateCompatibleBitmap"));
        }
        let bitmap = Bitmap(bitmap);
        let mut pixels = vec![0u8; usize::try_from(u64::from(width) * u64::from(height) * 4).unwrap_or(0)];
        {
            // SAFETY: a valid memory context and a bitmap compatible with it.
            let previous = unsafe { SelectObject(memory.0, HGDIOBJ(bitmap.0.0)) };
            if previous.is_invalid() {
                return Err(failed("SelectObject"));
            }
            let _selected = Selected { dc: &memory, previous };
            // SAFETY: both contexts are valid; the area lies inside the bitmap selected into the
            // destination.
            unsafe { BitBlt(memory.0, 0, 0, w, h, Some(screen.0), 0, 0, SRCCOPY | CAPTUREBLT) }.map_err(|e| CaptureError::Os {
                what: "BitBlt",
                code: e.code().0,
                message: e.message(),
            })?;
        }
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
                biWidth: w,
                // Negative: top row first.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };
        // SAFETY: the bitmap is no longer selected into a context (GetDIBits requires that);
        // `pixels` holds `height` rows of `width * 4` bytes, which is what a 32-bit top-down DIB
        // of this size needs (32-bit rows are always DWORD-aligned); `info` is a valid header.
        let lines = unsafe { GetDIBits(memory.0, bitmap.0, 0, height, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS) };
        if u32::try_from(lines).ok() != Some(height) {
            return Err(failed("GetDIBits"));
        }
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reaches every unsafe block above: a copy of this session's screen, where it has one.
    #[test]
    fn a_gdi_copy_of_the_screen_has_the_displays_size() {
        let mut copier = match Copier::open() {
            Ok(copier) => copier,
            Err(error) if error.is_unavailable_here() => {
                eprintln!("SKIPPED: no interactive desktop here: {error}");
                return;
            }
            Err(error) => panic!("opening the GDI copy: {error}"),
        };
        let output = copier.output().clone();
        assert!(output.width >= 64 && output.height >= 48, "{output:?}");
        match copier.grab() {
            Ok(pixels) => assert_eq!(pixels.len(), output.width as usize * output.height as usize * 4),
            Err(CaptureError::Refused(refusal)) if refusal.secure_desktop == Some(true) => {
                eprintln!("SKIPPED: another desktop takes the input: {refusal}");
            }
            Err(error) => panic!("a GDI copy of the screen: {error}"),
        }
    }
}
