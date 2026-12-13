//! DXGI Desktop Duplication of the primary display, for `crate::capture`.
//!
//! The rules this follows (Microsoft's documentation of `IDXGIOutputDuplication`): a frame must be
//! released (`ReleaseFrame`) before the next one is acquired; `DXGI_ERROR_WAIT_TIMEOUT` means
//! nothing changed; after `DXGI_ERROR_ACCESS_LOST` the duplication must be dropped and created
//! again; a process may duplicate a display only once at a time; the device must be made on the
//! adapter the display is connected to. Each frame's picture is copied on the GPU into a texture
//! of our own, so the frame can be released at once and areas can be read back later.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, HANDLE, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_MORE_DATA, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter, IDXGIAdapter1,
    IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW,
    OpenInputDesktop, UOI_FLAGS, UOI_NAME, USEROBJECTFLAGS,
};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::Interface as _;

use crate::capture::{
    CaptureError, CaptureEvent, Frame, FrameInfo, MoveRect, OutputInfo, PointerPosition, PointerShape, PointerShapeKind, Rect, Refusal,
};
use crate::power::DisplayState;

/// How long to wait between attempts while the duplication cannot be made.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// `WSF_VISIBLE`: the window station has visible display surfaces (winuser.h).
const WSF_VISIBLE: u32 = 1;

fn os(what: &'static str, error: &windows::core::Error) -> CaptureError {
    CaptureError::Os { what, code: error.code().0, message: error.message() }
}

/// The errors the documentation names for duplication, as `CaptureError`s. `E_ACCESSDENIED` is
/// the same code for a display that is asleep and for a secure desktop in front, so both are
/// looked at separately.
fn classify(what: &'static str, error: &windows::core::Error) -> CaptureError {
    let code = error.code();
    if code == E_ACCESSDENIED {
        CaptureError::Refused(Refusal {
            display_off: crate::windows::power::display_state().map(|s| s == DisplayState::Off),
            secure_desktop: secure_desktop_in_front(),
        })
    } else if code == DXGI_ERROR_ACCESS_LOST {
        CaptureError::Lost
    } else if code == DXGI_ERROR_UNSUPPORTED {
        CaptureError::ModeNotCapturable
    } else if code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE {
        CaptureError::Busy
    } else if code == DXGI_ERROR_SESSION_DISCONNECTED {
        CaptureError::SessionInactive
    } else {
        os(what, error)
    }
}

/// Sizes and positions in real pixels: Desktop Duplication works in them, and absolute mouse
/// input is mapped with them. Fails harmlessly when the awareness was already set.
fn make_dpi_aware() {
    // SAFETY: a process-wide setting with a predefined context value; no pointers.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Fails with `NotInteractive` in session 0 (services, and programs started from SSH) and on a
/// window station without a visible display.
pub(crate) fn check_interactive() -> Result<(), CaptureError> {
    let mut session = 0u32;
    // SAFETY: `session` is a valid place for the session id.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.map_err(|e| os("ProcessIdToSessionId", &e))?;
    if session == 0 {
        return Err(CaptureError::NotInteractive);
    }
    // SAFETY: no arguments; the handle is not owned by the caller and must not be closed.
    let station = unsafe { GetProcessWindowStation() }.map_err(|e| os("GetProcessWindowStation", &e))?;
    let mut flags = USEROBJECTFLAGS::default();
    let size = u32::try_from(size_of::<USEROBJECTFLAGS>()).unwrap_or(12);
    // SAFETY: `flags` is writable for `size` bytes and outlives the call; the handle is valid.
    unsafe {
        GetUserObjectInformationW(HANDLE(station.0), UOI_FLAGS, Some(std::ptr::from_mut(&mut flags).cast()), size, None)
    }
    .map_err(|e| os("GetUserObjectInformationW", &e))?;
    if flags.dwFlags & WSF_VISIBLE == 0 {
        return Err(CaptureError::NotInteractive);
    }
    Ok(())
}

/// The name of a desktop (`Default`, `Winlogon`, `Screen-saver`).
pub(crate) fn desktop_name(desktop: HANDLE) -> Option<String> {
    let mut name = [0u16; 128];
    let size = u32::try_from(size_of_val(&name)).unwrap_or(0);
    // SAFETY: `name` is writable for `size` bytes and outlives the call; the handle is valid.
    unsafe { GetUserObjectInformationW(desktop, UOI_NAME, Some(name.as_mut_ptr().cast()), size, None) }.ok()?;
    let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..len]))
}

/// The system's pointer as `GetCursorInfo` and `GetSystemMetrics(SM_MOUSEPRESENT)` give it.
/// Microsoft's documentation: `CURSORINFO.flags` is 0 for a hidden cursor, `CURSOR_SHOWING`, or
/// (Windows 8 and later) `CURSOR_SUPPRESSED` when "the system is not drawing the cursor because
/// the user is providing input through touch or pen instead of the mouse"; and `ShowCursor`'s
/// display count starts at -1, hidden, where no mouse is installed. `None` when the call fails
/// (for example while another desktop takes the input).
pub(crate) fn cursor_state() -> Option<crate::capture::CursorState> {
    use windows::Win32::UI::WindowsAndMessaging::{CURSORINFO, GetCursorInfo, GetSystemMetrics, SM_MOUSEPRESENT};
    let mut info = CURSORINFO { cbSize: u32::try_from(size_of::<CURSORINFO>()).ok()?, ..CURSORINFO::default() };
    // SAFETY: `info` is a valid CURSORINFO whose `cbSize` is set, as the call requires; it only
    // writes into it.
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    // SAFETY: no pointers.
    let mouse_present = unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0;
    Some(cursor_state_from(info.flags.0, !info.hCursor.0.is_null(), mouse_present))
}

/// [`cursor_state`] from the values the system gave. Pure.
pub(crate) fn cursor_state_from(flags: u32, has_shape: bool, mouse_present: bool) -> crate::capture::CursorState {
    use crate::capture::{CursorState, CursorVisibility};
    use windows::Win32::UI::WindowsAndMessaging::{CURSOR_SHOWING, CURSOR_SUPPRESSED};
    let visibility = if flags & CURSOR_SUPPRESSED.0 != 0 {
        CursorVisibility::Suppressed
    } else if flags & CURSOR_SHOWING.0 != 0 {
        CursorVisibility::Showing
    } else {
        CursorVisibility::Hidden
    };
    CursorState { visibility, has_shape, mouse_present }
}

/// Whether a desktop other than this thread's takes the input: the secure desktop (`Winlogon`:
/// the lock screen, a UAC prompt, Ctrl+Alt+Del) or a screen saver's. A process of the user may not
/// open the secure desktop at all, so a refusal counts as yes. `None` when it cannot be told.
pub(crate) fn secure_desktop_in_front() -> Option<bool> {
    // SAFETY: no pointers; the handle returned is closed below.
    let input = match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(input) => input,
        Err(error) if error.code() == E_ACCESSDENIED => return Some(true),
        Err(_) => return None,
    };
    let input_name = desktop_name(HANDLE(input.0));
    // SAFETY: opened above and closed once, here.
    let _ = unsafe { CloseDesktop(input) };
    // SAFETY: no pointers; the thread's desktop handle is not owned by the caller and must not be
    // closed.
    let ours = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok().and_then(|d| desktop_name(HANDLE(d.0)));
    Some(!input_name?.eq_ignore_ascii_case(&ours?))
}

/// The primary display and the adapter it is connected to.
struct Found {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
    info: OutputInfo,
}

fn find_primary() -> Result<Found, CaptureError> {
    // SAFETY: creates a factory; no preconditions.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(|e| os("CreateDXGIFactory1", &e))?;
    let mut attached = Vec::new();
    for a in 0.. {
        // SAFETY: valid factory; enumeration ends with DXGI_ERROR_NOT_FOUND.
        let adapter = match unsafe { factory.EnumAdapters1(a) } {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(os("EnumAdapters1", &e)),
        };
        for o in 0.. {
            // SAFETY: valid adapter; enumeration ends with DXGI_ERROR_NOT_FOUND.
            let output = match unsafe { adapter.EnumOutputs(o) } {
                Ok(output) => output,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(os("EnumOutputs", &e)),
            };
            // SAFETY: valid output.
            let desc = unsafe { output.GetDesc() }.map_err(|e| os("IDXGIOutput::GetDesc", &e))?;
            if desc.AttachedToDesktop.as_bool() {
                attached.push((adapter.clone(), output, desc));
            }
        }
    }
    let desktop = attached.iter().map(|(_, _, d)| d.DesktopCoordinates).reduce(|a, b| RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    });
    let Some(desktop) = desktop else { return Err(CaptureError::NoDisplay) };
    // The primary display is the one at the desktop's origin.
    let index = attached
        .iter()
        .position(|(_, _, d)| d.DesktopCoordinates.left == 0 && d.DesktopCoordinates.top == 0)
        .unwrap_or(0);
    let (adapter, output, desc) = attached.swap_remove(index);
    if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
        return Err(CaptureError::Rotated);
    }
    let r = desc.DesktopCoordinates;
    let span = |a: i32, b: i32| u32::try_from(b.saturating_sub(a)).unwrap_or(0);
    let name_len = desc.DeviceName.iter().position(|c| *c == 0).unwrap_or(desc.DeviceName.len());
    let info = OutputInfo {
        name: String::from_utf16_lossy(&desc.DeviceName[..name_len]),
        width: span(r.left, r.right),
        height: span(r.top, r.bottom),
        left: r.left,
        top: r.top,
        desktop: (desktop.left, desktop.top, span(desktop.left, desktop.right), span(desktop.top, desktop.bottom)),
    };
    let output: IDXGIOutput1 = output.cast().map_err(|e| os("IDXGIOutput1", &e))?;
    Ok(Found { adapter, output, info })
}

pub(crate) fn primary_output() -> Result<OutputInfo, CaptureError> {
    check_interactive()?;
    make_dpi_aware();
    Ok(find_primary()?.info)
}

/// A working duplication with its device.
struct Live {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    /// Our copy of the latest desktop picture, made on the first frame.
    latest: Option<ID3D11Texture2D>,
    /// Where areas are copied to be read by the CPU, made on first use.
    staging: Option<ID3D11Texture2D>,
    has_image: bool,
}

impl Live {
    fn open() -> Result<(Self, OutputInfo), CaptureError> {
        check_interactive()?;
        make_dpi_aware();
        let Found { adapter, output, mut info } = find_primary()?;
        let adapter: IDXGIAdapter = adapter.cast().map_err(|e| os("IDXGIAdapter", &e))?;
        let mut device = None;
        let mut context = None;
        // With video support where the driver has it: the GPU encoder converts and encodes the
        // captured picture on this same device (`crate::encode`).
        let mut created = Err(windows::core::Error::empty());
        for flags in [D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_CREATE_DEVICE_BGRA_SUPPORT] {
            // SAFETY: valid adapter (so the driver type must be UNKNOWN); the out pointers are
            // valid locals.
            created = unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            if created.is_ok() {
                break;
            }
        }
        created.map_err(|e| os("D3D11CreateDevice", &e))?;
        let (Some(device), Some(context)) = (device, context) else {
            return Err(CaptureError::Os { what: "D3D11CreateDevice", code: 0, message: "no device returned".into() });
        };
        // SAFETY: valid output; the device was made on the adapter the output is connected to.
        let duplication = unsafe { output.DuplicateOutput(&device) }.map_err(|e| classify("DuplicateOutput", &e))?;
        // SAFETY: valid duplication.
        let desc = unsafe { duplication.GetDesc() };
        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
            return Err(CaptureError::Rotated);
        }
        // The duplication's mode is what frames have; it equals the desktop rectangle when the
        // process is DPI aware.
        if desc.ModeDesc.Width != 0 && desc.ModeDesc.Height != 0 {
            info.width = desc.ModeDesc.Width;
            info.height = desc.ModeDesc.Height;
        }
        Ok((Self { device, context, duplication, latest: None, staging: None, has_image: false }, info))
    }

    fn texture(&self, like: &D3D11_TEXTURE2D_DESC, staging: bool) -> Result<ID3D11Texture2D, CaptureError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: like.Width,
            Height: like.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: like.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
            // Render target too: the video processor reads it (`crate::encode`).
            BindFlags: if staging { 0 } else { u32::try_from(D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0).unwrap_or(0) },
            CPUAccessFlags: if staging { u32::try_from(D3D11_CPU_ACCESS_READ.0).unwrap_or(0) } else { 0 },
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` is a complete description and outlives the call; the out pointer is valid.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.map_err(|e| os("CreateTexture2D", &e))?;
        texture.ok_or(CaptureError::Os { what: "CreateTexture2D", code: 0, message: "no texture returned".into() })
    }

    /// Reads what the acquired frame changed and copies its picture into `latest`. The frame
    /// must be held.
    fn read_frame(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, texture: &ID3D11Texture2D, output: &OutputInfo) -> Result<FrameInfo, CaptureError> {
        let mut frame = FrameInfo { desktop_updated: info.LastPresentTime != 0, ..FrameInfo::default() };
        let (width, height) = (output.width, output.height);
        if frame.desktop_updated {
            if info.TotalMetadataBufferSize > 0 {
                let moves: Vec<DXGI_OUTDUPL_MOVE_RECT> = read_metadata(info.TotalMetadataBufferSize, |size, buffer, required| {
                    // SAFETY: `buffer` is writable for `size` bytes; the frame is held.
                    unsafe { self.duplication.GetFrameMoveRects(size, buffer, required) }
                })
                .map_err(|e| classify("GetFrameMoveRects", &e))?;
                frame.moves = moves
                    .iter()
                    .filter_map(|m| {
                        let destination = Rect::from_edges(
                            m.DestinationRect.left,
                            m.DestinationRect.top,
                            m.DestinationRect.right,
                            m.DestinationRect.bottom,
                            width,
                            height,
                        );
                        let source_x = u32::try_from(m.SourcePoint.x).ok()?;
                        let source_y = u32::try_from(m.SourcePoint.y).ok()?;
                        (!destination.is_empty()).then_some(MoveRect { source_x, source_y, destination })
                    })
                    .collect();
                let dirty: Vec<RECT> = read_metadata(info.TotalMetadataBufferSize, |size, buffer, required| {
                    // SAFETY: `buffer` is writable for `size` bytes; the frame is held.
                    unsafe { self.duplication.GetFrameDirtyRects(size, buffer, required) }
                })
                .map_err(|e| classify("GetFrameDirtyRects", &e))?;
                frame.dirty = dirty
                    .iter()
                    .map(|r| Rect::from_edges(r.left, r.top, r.right, r.bottom, width, height))
                    .filter(|r| !r.is_empty())
                    .collect();
            }
            let latest = match &self.latest {
                Some(latest) => latest.clone(),
                None => {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    // SAFETY: valid texture; `desc` is a valid place for its description.
                    unsafe { texture.GetDesc(&mut desc) };
                    let latest = self.texture(&desc, false)?;
                    self.latest = Some(latest.clone());
                    latest
                }
            };
            // SAFETY: both textures are alive, on this device, of the same size and format.
            unsafe { self.context.CopyResource(&latest, texture) };
            self.has_image = true;
        }
        if info.LastMouseUpdateTime != 0 {
            let p = info.PointerPosition;
            frame.pointer_position = Some(PointerPosition { x: p.Position.x, y: p.Position.y, visible: p.Visible.as_bool() });
        }
        if info.PointerShapeBufferSize > 0 {
            frame.pointer_shape = self.pointer_shape(info.PointerShapeBufferSize)?;
        }
        Ok(frame)
    }

    fn pointer_shape(&self, size: u32) -> Result<Option<PointerShape>, CaptureError> {
        let mut data = vec![0u8; usize::try_from(size).unwrap_or(0)];
        let mut required = 0u32;
        let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: `data` is writable for `size` bytes; `required` and `shape` are valid places;
        // the frame is held.
        unsafe { self.duplication.GetFramePointerShape(size, data.as_mut_ptr().cast(), &mut required, &mut shape) }
            .map_err(|e| classify("GetFramePointerShape", &e))?;
        data.truncate(usize::try_from(required).unwrap_or(0));
        let kind = match shape.Type {
            t if t == u32::try_from(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0).unwrap_or(1) => PointerShapeKind::Monochrome,
            t if t == u32::try_from(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0).unwrap_or(2) => PointerShapeKind::Color,
            t if t == u32::try_from(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0).unwrap_or(4) => PointerShapeKind::MaskedColor,
            _ => return Ok(None),
        };
        // A monochrome shape's height counts both masks.
        let height = if kind == PointerShapeKind::Monochrome { shape.Height / 2 } else { shape.Height };
        Ok(Some(PointerShape {
            kind,
            width: shape.Width,
            height,
            pitch: shape.Pitch,
            hot_x: u32::try_from(shape.HotSpot.x).unwrap_or(0),
            hot_y: u32::try_from(shape.HotSpot.y).unwrap_or(0),
            data,
        }))
    }

    fn copy_to_memory(&mut self, rects: &[Rect], width: u32, height: u32) -> Result<Vec<Vec<u8>>, CaptureError> {
        let latest = match (&self.latest, self.has_image) {
            (Some(latest), true) => latest.clone(),
            _ => return Err(CaptureError::Os { what: "copy_to_memory", code: 0, message: "no picture captured yet".into() }),
        };
        let staging = match &self.staging {
            Some(staging) => staging.clone(),
            None => {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: valid texture; `desc` is a valid place for its description.
                unsafe { latest.GetDesc(&mut desc) };
                let staging = self.texture(&desc, true)?;
                self.staging = Some(staging.clone());
                staging
            }
        };
        let rects: Vec<Rect> = rects.iter().map(|r| r.clip(width, height)).collect();
        for r in rects.iter().filter(|r| !r.is_empty()) {
            let area = D3D11_BOX { left: r.x, top: r.y, front: 0, right: r.right(), bottom: r.bottom(), back: 1 };
            // SAFETY: both textures are alive, on this device, of the same size and format; the
            // box lies inside the source and the destination point keeps it inside the target.
            unsafe { self.context.CopySubresourceRegion(&staging, 0, r.x, r.y, 0, &latest, 0, Some(&area)) };
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a staging texture with CPU read access, on this device; `mapped` is a valid place.
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.map_err(|e| classify("Map", &e))?;
        let row_pitch = usize::try_from(mapped.RowPitch).unwrap_or(0);
        let base = mapped.pData.cast::<u8>().cast_const();
        let mut out = Vec::with_capacity(rects.len());
        for r in &rects {
            let (x, w) = (usize::try_from(r.x).unwrap_or(0), usize::try_from(r.width).unwrap_or(0) * 4);
            let mut data = Vec::with_capacity(w * usize::try_from(r.height).unwrap_or(0));
            for y in r.y..r.bottom() {
                let offset = usize::try_from(y).unwrap_or(0) * row_pitch + x * 4;
                // SAFETY: the mapped texture holds `height` rows of `row_pitch` bytes each and
                // stays mapped until `Unmap` below; the rectangle was clipped to the texture, so
                // these `w` bytes of row `y` lie inside it.
                let row = unsafe { std::slice::from_raw_parts(base.add(offset), w) };
                data.extend_from_slice(row);
            }
            out.push(data);
        }
        // SAFETY: the texture was mapped above; no slice into it outlives this point.
        unsafe { self.context.Unmap(&staging, 0) };
        Ok(out)
    }
}

/// Reads one kind of frame metadata into a buffer of `T`, growing it once if the OS asks for more.
fn read_metadata<T: Default + Clone>(
    hint: u32,
    mut read: impl FnMut(u32, *mut T, &mut u32) -> windows::core::Result<()>,
) -> windows::core::Result<Vec<T>> {
    let item = size_of::<T>();
    let mut buffer = vec![T::default(); usize::try_from(hint).unwrap_or(0).div_ceil(item).max(1)];
    for _ in 0..2 {
        let size = u32::try_from(buffer.len() * item).unwrap_or(u32::MAX);
        let mut required = 0u32;
        match read(size, buffer.as_mut_ptr(), &mut required) {
            Ok(()) => {
                buffer.truncate(usize::try_from(required).unwrap_or(0) / item);
                return Ok(buffer);
            }
            Err(e) if e.code() == DXGI_ERROR_MORE_DATA => {
                buffer.resize(usize::try_from(required).unwrap_or(0).div_ceil(item), T::default());
            }
            Err(e) => return Err(e),
        }
    }
    Err(windows::core::Error::from(DXGI_ERROR_MORE_DATA))
}

/// A frame the OS has handed over; released on drop.
pub struct HeldFrame<'a> {
    duplication: &'a IDXGIOutputDuplication,
    texture: Option<ID3D11Texture2D>,
}

impl HeldFrame<'_> {
    pub fn texture(&self) -> &ID3D11Texture2D {
        match &self.texture {
            Some(texture) => texture,
            None => unreachable!("the texture is taken only on drop"),
        }
    }
}

impl Drop for HeldFrame<'_> {
    fn drop(&mut self) {
        // The picture is given up before the frame, as Microsoft's sample does.
        drop(self.texture.take());
        // SAFETY: a frame was acquired from this duplication and not yet released. A failure
        // (the duplication was lost) shows again at the next acquire.
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

pub struct Duplication {
    output: OutputInfo,
    live: Option<Live>,
    retry_at: Instant,
}

impl Duplication {
    pub fn open() -> Result<Self, CaptureError> {
        let (live, output) = Live::open()?;
        Ok(Self { output, live: Some(live), retry_at: Instant::now() })
    }

    pub fn output(&self) -> &OutputInfo {
        &self.output
    }

    pub fn has_image(&self) -> bool {
        self.live.as_ref().is_some_and(|l| l.has_image)
    }

    /// The device the pictures are on, while the duplication works.
    pub fn device(&self) -> Option<&ID3D11Device> {
        self.live.as_ref().map(|l| &l.device)
    }

    /// Our copy of the latest desktop picture, once there is one.
    pub fn latest(&self) -> Option<&ID3D11Texture2D> {
        self.live.as_ref().filter(|l| l.has_image).and_then(|l| l.latest.as_ref())
    }

    /// Drops the duplication after `error`; the first new attempt is made at the next call.
    fn lose<'a>(&mut self, error: CaptureError) -> CaptureEvent<'a> {
        self.live = None;
        self.retry_at = Instant::now();
        CaptureEvent::Unavailable(error)
    }

    pub fn next_frame(&mut self, timeout: Duration) -> Result<CaptureEvent<'_>, CaptureError> {
        if self.live.is_none() {
            let now = Instant::now();
            if now < self.retry_at {
                std::thread::sleep(timeout.min(self.retry_at - now));
                return Ok(CaptureEvent::NoChange);
            }
            return Ok(match Live::open() {
                Ok((live, output)) => {
                    let size_changed = (output.width, output.height) != (self.output.width, self.output.height);
                    self.output = output.clone();
                    self.live = Some(live);
                    CaptureEvent::Restarted { output, size_changed }
                }
                Err(error) => {
                    self.retry_at = now + RETRY_INTERVAL;
                    CaptureEvent::Unavailable(error)
                }
            });
        }
        let output = self.output.clone();
        let Some(live) = self.live.as_mut() else { return Ok(CaptureEvent::NoChange) };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: valid duplication with no frame held (a `Frame` borrows `self` mutably until it
        // is dropped, which releases it); `info` and `resource` are valid places.
        match unsafe { live.duplication.AcquireNextFrame(millis, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(CaptureEvent::NoChange),
            Err(e) => {
                let error = classify("AcquireNextFrame", &e);
                return Ok(self.lose(error));
            }
        }
        let texture = resource.and_then(|r| r.cast::<ID3D11Texture2D>().ok());
        let read = match &texture {
            Some(texture) => live.read_frame(&info, texture, &output),
            None => Err(CaptureError::Os { what: "AcquireNextFrame", code: 0, message: "no desktop texture".into() }),
        };
        let frame = match read {
            Ok(frame) => frame,
            Err(error) => {
                drop(texture);
                // SAFETY: the frame acquired above is still held.
                let _ = unsafe { live.duplication.ReleaseFrame() };
                return Ok(self.lose(error));
            }
        };
        let Some(live) = self.live.as_ref() else { return Ok(CaptureEvent::NoChange) };
        Ok(CaptureEvent::Frame(Frame::new(frame, HeldFrame { duplication: &live.duplication, texture })))
    }

    pub fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        let (width, height) = (self.output.width, self.output.height);
        let Some(live) = self.live.as_mut() else { return Err(CaptureError::Lost) };
        if !live.has_image {
            // Not a fault: no frame has brought a picture yet. The duplication stays.
            return Err(CaptureError::Os { what: "copy_to_memory", code: 0, message: "no picture captured yet".into() });
        }
        match live.copy_to_memory(rects, width, height) {
            Ok(out) => Ok(out),
            Err(error) => {
                if matches!(error, CaptureError::Lost | CaptureError::Os { .. }) {
                    // A removed device or lost duplication: start again at the next frame.
                    self.live = None;
                    self.retry_at = Instant::now();
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Mutex, MutexGuard};

    use super::*;
    use crate::capture;

    /// A process may duplicate a display only once at a time, and tests run in parallel threads.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    pub(crate) fn serial() -> MutexGuard<'static, ()> {
        ONE_AT_A_TIME.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Opens the real duplication, or says why this machine cannot (the test is then skipped).
    pub(crate) fn open_or_skip() -> Option<capture::ScreenCapture> {
        match capture::ScreenCapture::open() {
            Ok(duplication) => Some(duplication),
            // No display, session 0 (SSH, a service), a disconnected session or a mode that cannot
            // be duplicated; or the lock screen showing while the tests run.
            Err(error) if error.is_unavailable_here() || matches!(error, CaptureError::Refused(_)) => {
                eprintln!("SKIPPED: screen capture is not available here: {error}");
                None
            }
            Err(error) => panic!("duplicating the primary display failed: {error}"),
        }
    }

    #[test]
    fn this_process_runs_interactively_or_the_check_says_why_not() {
        match check_interactive() {
            Ok(()) | Err(CaptureError::NotInteractive) => {}
            Err(other) => panic!("the check itself failed: {other}"),
        }
    }

    #[test]
    fn the_cursor_flags_tell_suppressed_from_hidden_from_showing() {
        use crate::capture::{CursorState, CursorVisibility};
        assert_eq!(cursor_state_from(0, true, true), CursorState { visibility: CursorVisibility::Hidden, has_shape: true, mouse_present: true });
        assert_eq!(cursor_state_from(1, true, false).visibility, CursorVisibility::Showing);
        // FFmpeg's gdigrab saw flags 2 with no cursor handle on headless Windows Server machines.
        assert_eq!(
            cursor_state_from(2, false, false),
            CursorState { visibility: CursorVisibility::Suppressed, has_shape: false, mouse_present: false }
        );
        assert_eq!(cursor_state_from(3, true, true).visibility, CursorVisibility::Suppressed, "suppressed wins");
    }

    /// The one real call, read only: the state of this machine's pointer is told whenever this
    /// process runs on the desktop that takes the input.
    #[test]
    fn the_cursor_state_can_be_told_in_an_interactive_session() {
        let state = cursor_state();
        println!("this machine's pointer: {state:?}");
        if check_interactive().is_ok() && secure_desktop_in_front() == Some(false) {
            assert!(state.is_some(), "GetCursorInfo failed on the input desktop");
        }
    }

    #[test]
    fn whether_a_secure_desktop_is_in_front_can_be_told_in_an_interactive_session() {
        let secure = secure_desktop_in_front();
        println!("a secure desktop in front: {secure:?}");
        if check_interactive().is_ok() {
            assert!(secure.is_some(), "the input desktop could not be looked at");
        }
    }

    #[test]
    fn duplicates_the_primary_display_and_copies_areas_to_memory() {
        let _serial = serial();
        let Some(mut duplication) = open_or_skip() else { return };
        // Asking for pixels before any frame brought a picture is an error, not a loss.
        if !duplication.has_image() {
            assert!(duplication.copy_to_memory(&[capture::Rect::new(0, 0, 4, 4)]).is_err());
        }
        let output = duplication.output().clone();
        assert!(output.width >= 64 && output.height >= 48, "a plausible display: {output:?}");
        let (dl, dt, dw, dh) = output.desktop;
        assert!(dl <= output.left && dt <= output.top, "the display lies on the desktop: {output:?}");
        assert!(i64::from(output.left) + i64::from(output.width) <= i64::from(dl) + i64::from(dw));
        assert!(i64::from(output.top) + i64::from(output.height) <= i64::from(dt) + i64::from(dh));
        assert_eq!(primary_output().map(|o| (o.width, o.height, o.left, o.top)), Ok((output.width, output.height, output.left, output.top)));

        // The first frame after duplicating carries the whole picture.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut frames = 0;
        while !duplication.has_image() {
            assert!(Instant::now() < deadline, "no picture within 10 s ({frames} frames)");
            let started = Instant::now();
            match duplication.next_frame(Duration::from_millis(200)).expect("next frame") {
                capture::CaptureEvent::Frame(frame) => {
                    frames += 1;
                    let info = frame.info();
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    // SAFETY: valid texture of a held frame.
                    unsafe { frame.gpu().d3d11_texture().GetDesc(&mut desc) };
                    assert_eq!((desc.Width, desc.Height), (output.width, output.height), "the frame has the display's size");
                    println!(
                        "frame {frames}: acquired in {:?}, desktop updated {}, {} dirty, {} moved, pointer position {:?}, shape {:?}",
                        started.elapsed(),
                        info.desktop_updated,
                        info.dirty.len(),
                        info.moves.len(),
                        info.pointer_position,
                        info.pointer_shape.as_ref().map(|s| (s.kind, s.width, s.height))
                    );
                    for r in &info.dirty {
                        assert!(r.right() <= output.width && r.bottom() <= output.height, "dirty rect inside: {r:?}");
                    }
                }
                capture::CaptureEvent::NoChange => {}
                capture::CaptureEvent::Unavailable(error) => println!("unavailable for now: {error}"),
                capture::CaptureEvent::Restarted { output, size_changed } => {
                    println!("restarted on {output:?}, size changed: {size_changed}");
                }
            }
        }

        let started = Instant::now();
        let areas = duplication
            .copy_to_memory(&[
                capture::Rect::new(0, 0, 64, 48),
                capture::Rect::new(output.width - 10, output.height - 10, 100, 100),
                capture::Rect::new(output.width + 5, 0, 10, 10),
            ])
            .expect("copy areas");
        println!("three small areas copied in {:?}", started.elapsed());
        assert_eq!(areas.len(), 3);
        assert_eq!(areas[0].len(), 64 * 48 * 4);
        assert_eq!(areas[1].len(), 10 * 10 * 4, "clipped to the display");
        assert!(areas[2].is_empty(), "outside the display");

        let started = Instant::now();
        let whole = duplication.copy_to_memory(&[capture::Rect::new(0, 0, output.width, output.height)]).expect("copy all");
        println!("the whole {}x{} picture copied in {:?}", output.width, output.height, started.elapsed());
        let pixels = usize::try_from(output.width * output.height).unwrap_or(0);
        assert_eq!(whole[0].len(), pixels * 4);
        // Something is on the screen: not every pixel has the same colour.
        let first = &whole[0][..3];
        assert!(whole[0].as_chunks::<4>().0.iter().any(|p| &p[..3] != first), "the picture is a single colour");
    }

    #[test]
    fn a_second_duplication_of_the_same_display_is_refused_while_the_first_lives() {
        let _serial = serial();
        let Some(first) = open_or_skip() else { return };
        // A process may duplicate a display only once; the server stops the old capture first.
        let second = capture::ScreenCapture::open();
        assert!(second.is_err(), "Windows allowed a second duplication of the same display");
        drop(second);
        drop(first);
        let Some(_third) = open_or_skip() else { return };
    }
}
