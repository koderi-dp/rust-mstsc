//! Named pipes on Windows, for `crate::pipe`.
//!
//! - Every handle is opened for overlapped I/O. With synchronous handles Windows serialises all
//!   I/O on one file object, so a read blocked on one thread would hold up a write on another;
//!   overlapped handles let a reader and a writer run at once. Each call still blocks: it starts
//!   the operation and waits for it (`GetOverlappedResult` with wait), so the `OVERLAPPED` on the
//!   stack outlives the operation.
//! - The access list is a DACL built here: the creating account gets `FILE_ALL_ACCESS` (it must
//!   have `FILE_CREATE_PIPE_INSTANCE` to create the next instance), each listed account
//!   `CLIENT_ACCESS`, which is read and write without `FILE_APPEND_DATA`, the bit that means
//!   `FILE_CREATE_PIPE_INSTANCE` on a pipe. Clients open with exactly `CLIENT_ACCESS`.
//! - `PIPE_REJECT_REMOTE_CLIENTS` refuses clients on other machines; `FILE_FLAG_FIRST_PIPE_INSTANCE`
//!   on the first instance refuses a name that exists already.
//! - Clients open with `SECURITY_IDENTIFICATION`: the server may learn who the client is, but not
//!   act as it.

use std::io;
use std::os::windows::io::{AsRawHandle as _, OwnedHandle};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAce, DACL_SECURITY_INFORMATION, GetAce, GetLengthSid, InitializeAcl,
    InitializeSecurityDescriptor, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SetSecurityDescriptorDacl,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeClientSessionId, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::PCWSTR;

use crate::pipe::{AccessEntry, Instances, PipeAccess};
use crate::session::Sid;
use crate::windows::session::{io_error, is_win32, owned, wide};

/// Everything on a file object (`FILE_ALL_ACCESS`).
const FULL_ACCESS: u32 = 0x001F_01FF;
/// `FILE_GENERIC_READ` and `FILE_GENERIC_WRITE` without `FILE_APPEND_DATA` (0x4), which on a pipe
/// is `FILE_CREATE_PIPE_INSTANCE`.
const CLIENT_ACCESS: u32 = 0x0012_0089 | (0x0012_0116 & !0x4);
/// Bytes the OS buffers in each direction.
const BUFFER: u32 = 64 * 1024;
/// `ACCESS_ALLOWED_ACE_TYPE`.
const ACCESS_ALLOWED: u8 = 0;

fn pipe_path(name: &str) -> io::Result<Vec<u16>> {
    if name.is_empty() || name.len() > 200 || name.contains('\\') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a pipe name is 1 to 200 characters without a backslash"));
    }
    wide(format!(r"\\.\pipe\{name}").as_ref())
}

/// A manual-reset event for one overlapped operation at a time.
fn new_event() -> io::Result<OwnedHandle> {
    // SAFETY: no security attributes and no name; the handle returned is owned below.
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| io_error(&e))?;
    // SAFETY: CreateEventW succeeded, so the handle is new and only we own it.
    Ok(unsafe { owned(event) })
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// A security descriptor whose DACL is the pipe's access list. The descriptor points into `acl`,
/// so both are kept together for every instance created with it.
struct Descriptor {
    descriptor: Box<SECURITY_DESCRIPTOR>,
    // Read through `descriptor`'s pointer; `u32` storage keeps the ACL aligned.
    _acl: Vec<u32>,
}

// SAFETY: the descriptor's only pointer is to `_acl`, a heap buffer owned by the same value and
// never written after construction; nothing in it is tied to a thread.
unsafe impl Send for Descriptor {}

impl Descriptor {
    fn new(entries: &[(Sid, u32)]) -> io::Result<Self> {
        // ACL header, then per ACE its header and mask followed by the SID (the ACE's `SidStart`
        // is the SID's first 4 bytes).
        let ace_fixed = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
        let size = size_of::<ACL>() + entries.iter().map(|(sid, _)| ace_fixed + sid.as_bytes().len()).sum::<usize>();
        let size = size.div_ceil(4) * 4;
        let mut acl = vec![0u32; size / 4];
        let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
        let acl_len = u32::try_from(size).map_err(io::Error::other)?;
        // SAFETY: `acl` is writable for `acl_len` bytes and aligned for ACL.
        unsafe { InitializeAcl(acl_ptr, acl_len, ACL_REVISION) }.map_err(|e| io_error(&e))?;
        for (sid, mask) in entries {
            let mut sid = sid.as_bytes().to_vec();
            // SAFETY: the ACL was initialised above with room for every ACE; `sid` is a well-formed
            // SID (a `Sid` is checked when made) that is only read and outlives the call.
            unsafe { AddAccessAllowedAce(acl_ptr, ACL_REVISION, *mask, PSID(sid.as_mut_ptr().cast())) }
                .map_err(|e| io_error(&e))?;
        }
        let mut descriptor = Box::new(SECURITY_DESCRIPTOR::default());
        let sd = PSECURITY_DESCRIPTOR(std::ptr::from_mut(descriptor.as_mut()).cast());
        // SAFETY: `sd` points at a SECURITY_DESCRIPTOR owned by `descriptor`.
        unsafe { InitializeSecurityDescriptor(sd, SECURITY_DESCRIPTOR_REVISION) }.map_err(|e| io_error(&e))?;
        // SAFETY: `sd` is initialised; the ACL is valid and lives in `acl`, a heap buffer that moves
        // into the returned value together with the descriptor, so the pointer stays valid.
        unsafe { SetSecurityDescriptorDacl(sd, true, Some(acl_ptr), false) }.map_err(|e| io_error(&e))?;
        Ok(Self { descriptor, _acl: acl })
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: std::ptr::from_ref(self.descriptor.as_ref()).cast_mut().cast(),
            bInheritHandle: false.into(),
        }
    }
}

pub struct Listener {
    path: Vec<u16>,
    instances: Instances,
    descriptor: Descriptor,
    /// The instance that waits for the next client.
    waiting: Option<OwnedHandle>,
}

impl Listener {
    pub fn create(name: &str, clients: &[Sid], instances: Instances) -> io::Result<Self> {
        let path = pipe_path(name)?;
        let me = Sid::current_user()?;
        let mut entries = vec![(me.clone(), FULL_ACCESS)];
        for sid in clients {
            if *sid != me && !entries.iter().any(|(s, _)| s == sid) {
                entries.push((sid.clone(), CLIENT_ACCESS));
            }
        }
        let descriptor = Descriptor::new(&entries)?;
        let mut listener = Self { path, instances, descriptor, waiting: None };
        listener.waiting = Some(listener.new_instance(true)?);
        Ok(listener)
    }

    fn new_instance(&self, first: bool) -> io::Result<OwnedHandle> {
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let max_instances = match self.instances {
            Instances::Single => 1,
            Instances::Many => PIPE_UNLIMITED_INSTANCES,
        };
        let attributes = self.descriptor.attributes();
        // SAFETY: the path is NUL-terminated UTF-16; `attributes` and the descriptor it points to
        // outlive the call; the handle returned is owned below when valid.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(self.path.as_ptr()),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                max_instances,
                BUFFER,
                BUFFER,
                0,
                Some(&attributes),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            let error = windows::core::Error::from_thread();
            if first && is_win32(&error, ERROR_ACCESS_DENIED) {
                // What FILE_FLAG_FIRST_PIPE_INSTANCE reports for a name that exists.
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the pipe name is in use"));
            }
            if first && is_win32(&error, ERROR_PIPE_BUSY) {
                // What a name with all its instances taken reports (a single-instance pipe).
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the pipe name is in use"));
            }
            return Err(io_error(&error));
        }
        // SAFETY: CreateNamedPipeW returned a valid handle that only we own.
        Ok(unsafe { owned(handle) })
    }

    pub fn accept(&mut self, timeout: Option<Duration>) -> io::Result<ServerEnd> {
        let instance = match self.waiting.take() {
            Some(instance) => instance,
            None => self.new_instance(false)?,
        };
        match connect(&instance, timeout) {
            Ok(()) => {}
            Err(e) => {
                // Not connected: the instance waits for the next attempt.
                self.waiting = Some(instance);
                return Err(e);
            }
        }
        if self.instances == Instances::Many {
            self.waiting = Some(self.new_instance(false)?);
        }
        Ok(ServerEnd(Stream::new(instance)?))
    }

    pub fn access_list(&self) -> io::Result<Vec<AccessEntry>> {
        let instance = self
            .waiting
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no instance of the pipe waits for a client"))?;
        access_list(raw(instance))
    }

    pub fn owner(&self) -> io::Result<Sid> {
        let instance = self
            .waiting
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no instance of the pipe waits for a client"))?;
        owner(raw(instance))
    }
}

/// The owner of a pipe handle.
fn owner(handle: HANDLE) -> io::Result<Sid> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is open with READ_CONTROL (part of a pipe server's access); `owner` and
    // `descriptor` are valid places for the results. The descriptor is freed with LocalFree below;
    // `owner` points into it.
    let status = unsafe {
        GetSecurityInfo(handle, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, Some(&mut owner), None, None, None, Some(&mut descriptor))
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(i32::try_from(status.0).unwrap_or(0)));
    }
    let sid = if owner.0.is_null() {
        Err(io::Error::other("the pipe has no owner"))
    } else {
        // SAFETY: a non-null owner from GetSecurityInfo is a valid SID while its descriptor lives.
        let len = usize::try_from(unsafe { GetLengthSid(owner) }).unwrap_or(0);
        // SAFETY: the SID's `len` bytes lie inside the descriptor, which lives until LocalFree below
        // and is not written to meanwhile; they are copied out at once.
        let bytes = unsafe { std::slice::from_raw_parts(owner.0.cast::<u8>(), len) }.to_vec();
        Sid::from_bytes(bytes)
    };
    // SAFETY: the descriptor was allocated by GetSecurityInfo for us and is freed once, here;
    // nothing points into it any more (the SID was copied).
    let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    sid
}

/// Waits for a client on `instance`, at most `timeout`.
fn connect(instance: &OwnedHandle, timeout: Option<Duration>) -> io::Result<()> {
    let event = new_event()?;
    let mut overlapped = OVERLAPPED { hEvent: raw(&event), ..Default::default() };
    // SAFETY: the instance and the event are open; `overlapped` stays in place until the operation
    // has completed or been cancelled and waited for below.
    match unsafe { ConnectNamedPipe(raw(instance), Some(&mut overlapped)) } {
        Ok(()) => return Ok(()),
        // A client connected between creating the instance and this call.
        Err(e) if is_win32(&e, ERROR_PIPE_CONNECTED) => return Ok(()),
        Err(e) if is_win32(&e, ERROR_IO_PENDING) => {}
        Err(e) => return Err(io_error(&e)),
    }
    let ms = timeout.map_or(INFINITE, |t| u32::try_from(t.as_millis()).unwrap_or(INFINITE - 1).min(INFINITE - 1));
    // SAFETY: the event is open; no pointers.
    if unsafe { WaitForSingleObject(raw(&event), ms) } != WAIT_OBJECT_0 {
        // Timed out (or the wait failed): the operation is cancelled before `overlapped` goes.
        // SAFETY: cancels only this operation; `overlapped` is still in place.
        let _ = unsafe { CancelIoEx(raw(instance), Some(&overlapped)) };
    }
    let mut bytes = 0u32;
    // SAFETY: waits until the operation has completed or its cancellation took effect, so
    // `overlapped` is not used by the OS after this returns.
    match unsafe { GetOverlappedResult(raw(instance), &overlapped, &mut bytes, true) } {
        Ok(()) => Ok(()),
        Err(e) if is_win32(&e, ERROR_OPERATION_ABORTED) => {
            Err(io::Error::new(io::ErrorKind::TimedOut, "no client connected to the pipe in time"))
        }
        Err(e) => Err(io_error(&e)),
    }
}

/// The DACL of a pipe handle, as access entries.
fn access_list(handle: HANDLE) -> io::Result<Vec<AccessEntry>> {
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is open with READ_CONTROL (part of a pipe server's access); `dacl` and
    // `descriptor` are valid places for the results. The descriptor is freed with LocalFree below;
    // `dacl` points into it.
    let status = unsafe {
        GetSecurityInfo(handle, SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, Some(&mut descriptor))
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(i32::try_from(status.0).unwrap_or(0)));
    }
    let entries = read_dacl(dacl);
    // SAFETY: the descriptor was allocated by GetSecurityInfo for us and is freed once, here;
    // nothing points into it any more (`read_dacl` copied what it needed).
    let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    entries
}

pub(crate) fn read_dacl(dacl: *const ACL) -> io::Result<Vec<AccessEntry>> {
    if dacl.is_null() {
        return Err(io::Error::other("the pipe has no access list (open to everyone)"));
    }
    // SAFETY: a non-null DACL from GetSecurityInfo is a valid ACL while its descriptor lives.
    let count = unsafe { (*dacl).AceCount };
    let mut entries = Vec::with_capacity(usize::from(count));
    for index in 0..u32::from(count) {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `index` is below the ACL's count; `ace` is a valid place for the pointer.
        unsafe { GetAce(dacl, index, &mut ace) }.map_err(|e| io_error(&e))?;
        // SAFETY: every ACE starts with an ACE_HEADER; GetAce returned a pointer into the ACL.
        let header = unsafe { ace.cast::<ACE_HEADER>().read_unaligned() };
        let ace_size = usize::from(header.AceSize);
        let sid_offset = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>();
        if header.AceType != ACCESS_ALLOWED || ace_size < sid_offset + 8 {
            return Err(io::Error::other("the pipe's access list holds an entry this module does not write"));
        }
        // SAFETY: an access-allowed ACE is at least as large as ACCESS_ALLOWED_ACE minus the SID's
        // remainder (checked against its size above).
        let mask = unsafe { ace.cast::<ACCESS_ALLOWED_ACE>().read_unaligned() }.Mask;
        // SAFETY: the SID lies inside the ACE, from `sid_offset` up to the ACE's size (checked).
        let sid = unsafe { std::slice::from_raw_parts(ace.cast::<u8>().add(sid_offset), ace_size - sid_offset) };
        let sid_len = (8 + 4 * usize::from(sid[1])).min(sid.len());
        let access = match mask {
            FULL_ACCESS => PipeAccess::Full,
            CLIENT_ACCESS => PipeAccess::ReadWrite,
            other => PipeAccess::Other(other),
        };
        entries.push(AccessEntry { sid: Sid::from_bytes(sid[..sid_len].to_vec())?, access });
    }
    Ok(entries)
}

/// One end of a connection: the pipe handle, shared with clones, and this end's own event.
struct Stream {
    pipe: Arc<OwnedHandle>,
    event: OwnedHandle,
}

impl Stream {
    fn new(pipe: OwnedHandle) -> io::Result<Self> {
        Ok(Self { pipe: Arc::new(pipe), event: new_event()? })
    }

    fn try_clone(&self) -> io::Result<Self> {
        Ok(Self { pipe: Arc::clone(&self.pipe), event: new_event()? })
    }

    fn handle(&self) -> HANDLE {
        raw(&self.pipe)
    }

    /// Waits for the operation `started` began, with this end's event.
    fn finish(&self, started: windows::core::Result<()>, overlapped: &OVERLAPPED) -> io::Result<usize> {
        if let Err(e) = started
            && !is_win32(&e, ERROR_IO_PENDING)
        {
            return Err(io_error(&e));
        }
        let mut bytes = 0u32;
        // SAFETY: waits until the operation has completed, so `overlapped` and the buffer are no
        // longer used by the OS after this returns.
        unsafe { GetOverlappedResult(self.handle(), overlapped, &mut bytes, true) }.map_err(|e| io_error(&e))?;
        Ok(usize::try_from(bytes).unwrap_or(0))
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(BUFFER as usize);
        let mut overlapped = OVERLAPPED { hEvent: raw(&self.event), ..Default::default() };
        // SAFETY: the pipe and event are open; `buf` and `overlapped` stay in place until `finish`
        // has waited for the operation to complete.
        let started = unsafe { ReadFile(self.handle(), Some(&mut buf[..len]), None, Some(&mut overlapped)) };
        match self.finish(started, &overlapped) {
            // The other end closed: the end of the stream.
            Err(e) if e.raw_os_error() == Some(code(ERROR_BROKEN_PIPE)) || e.raw_os_error() == Some(code(ERROR_PIPE_NOT_CONNECTED)) => {
                Ok(0)
            }
            other => other,
        }
    }

    pub fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(BUFFER as usize);
        let mut overlapped = OVERLAPPED { hEvent: raw(&self.event), ..Default::default() };
        // SAFETY: as in `read`; the buffer is only read.
        let started = unsafe { WriteFile(self.handle(), Some(&buf[..len]), None, Some(&mut overlapped)) };
        self.finish(started, &overlapped)
    }
}

fn code(error: windows::Win32::Foundation::WIN32_ERROR) -> i32 {
    i32::try_from(error.0).unwrap_or(0)
}

pub struct ServerEnd(Stream);

impl ServerEnd {
    pub fn client_process_id(&self) -> io::Result<u32> {
        let mut id = 0u32;
        // SAFETY: the pipe is open; `id` is a valid place for the answer.
        unsafe { GetNamedPipeClientProcessId(self.0.handle(), &mut id) }.map_err(|e| io_error(&e))?;
        Ok(id)
    }

    pub fn client_session_id(&self) -> io::Result<u32> {
        let mut id = 0u32;
        // SAFETY: the pipe is open; `id` is a valid place for the answer.
        unsafe { GetNamedPipeClientSessionId(self.0.handle(), &mut id) }.map_err(|e| io_error(&e))?;
        Ok(id)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }

    pub fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
}

pub struct ClientEnd(Stream);

impl ClientEnd {
    pub fn connect(name: &str, timeout: Duration) -> io::Result<Self> {
        let path = pipe_path(name)?;
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: the path is NUL-terminated UTF-16 and outlives the call; the handle returned
            // is owned below.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    CLIENT_ACCESS,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION | FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            };
            let error = match opened {
                // SAFETY: CreateFileW returned a new handle that only we own.
                Ok(handle) => return Ok(Self(Stream::new(unsafe { owned(handle) })?)),
                Err(e) => e,
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if is_win32(&error, ERROR_PIPE_BUSY) && !left.is_zero() {
                let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1);
                // SAFETY: the path is NUL-terminated UTF-16 and outlives the call.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(path.as_ptr()), ms) };
            } else if is_win32(&error, ERROR_FILE_NOT_FOUND) && !left.is_zero() {
                // Not created yet, or between two instances.
                std::thread::sleep(left.min(Duration::from_millis(10)));
            } else if is_win32(&error, ERROR_PIPE_BUSY) || is_win32(&error, ERROR_FILE_NOT_FOUND) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no instance of the pipe came free in time"));
            } else {
                return Err(io_error(&error));
            }
        }
    }

    pub fn server_process_id(&self) -> io::Result<u32> {
        let mut id = 0u32;
        // SAFETY: the pipe is open; `id` is a valid place for the answer.
        unsafe { GetNamedPipeServerProcessId(self.0.handle(), &mut id) }.map_err(|e| io_error(&e))?;
        Ok(id)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }

    pub fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::pipe::{PipeClientEnd, PipeListener};

    /// A name no other test or run uses.
    pub(crate) fn unique_name(what: &str) -> String {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        format!("rmstsc-test-{what}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
    }

    const WAIT: Duration = Duration::from_secs(10);

    /// Runs `operation` on this thread under a restricted copy of this process's token, whose
    /// only restricting SID is `RESTRICTED`: an access check then needs a grant for that SID as
    /// well, so a pipe that lists only this account refuses it. The same account, no second one
    /// needed (the approach of the provider's tests in the IronRDP fork).
    fn as_restricted<T>(operation: impl FnOnce() -> T) -> T {
        use windows::Win32::Security::{
            CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, ImpersonateSelf, IsTokenRestricted, RevertToSelf, SID_AND_ATTRIBUTES,
            SecurityImpersonation, TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken, SetThreadToken};

        // `RESTRICTED`, S-1-5-12.
        let mut restricted_sid = [1u8, 1, 0, 0, 0, 0, 0, 5, 12, 0, 0, 0];
        // SAFETY: impersonates this process's own token on this thread only; undone below.
        unsafe { ImpersonateSelf(SecurityImpersonation) }.expect("ImpersonateSelf");
        let mut token = HANDLE::default();
        // SAFETY: the thread impersonates (above), so it has a token; `token` is a valid place for
        // the handle, owned right after.
        unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_IMPERSONATE, true, &mut token) }
            .expect("OpenThreadToken");
        // SAFETY: OpenThreadToken succeeded: a new handle only we own.
        let token = unsafe { owned(token) };
        let mut restricted = HANDLE::default();
        let restrict = [SID_AND_ATTRIBUTES { Sid: PSID(restricted_sid.as_mut_ptr().cast()), Attributes: 0 }];
        // SAFETY: `token` is open with TOKEN_DUPLICATE; the SID array and its SID outlive the call;
        // `restricted` is a valid place for the new handle, owned right after.
        unsafe { CreateRestrictedToken(raw(&token), DISABLE_MAX_PRIVILEGE, None, None, Some(&restrict), &mut restricted) }
            .expect("CreateRestrictedToken");
        // SAFETY: CreateRestrictedToken succeeded: a new handle only we own.
        let restricted = unsafe { owned(restricted) };
        // SAFETY: sets this thread's impersonation token to an open impersonation token.
        unsafe { SetThreadToken(None, Some(raw(&restricted))) }.expect("SetThreadToken");
        let mut check = HANDLE::default();
        // SAFETY: as for OpenThreadToken above.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut check) };
        let result = operation();
        // SAFETY: ends the impersonation started above, on this thread.
        unsafe { RevertToSelf() }.expect("RevertToSelf");
        opened.expect("the restricted token is the thread's");
        // SAFETY: OpenThreadToken succeeded: a new handle only we own.
        let check = unsafe { owned(check) };
        // SAFETY: `check` is open with TOKEN_QUERY.
        assert!(unsafe { IsTokenRestricted(raw(&check)) }.is_ok(), "the thread ran under a restricted token");
        result
    }

    #[test]
    fn a_pipe_admits_its_listed_account_and_refuses_another() {
        let name = unique_name("access");
        let me = Sid::current_user().expect("this account");
        let mut listener = PipeListener::create(&name, &[me.clone(), Sid::local_system()], Instances::Single).expect("pipe");
        let expected = if me == Sid::local_system() {
            vec![AccessEntry { sid: me.clone(), access: PipeAccess::Full }]
        } else {
            vec![
                AccessEntry { sid: me.clone(), access: PipeAccess::Full },
                AccessEntry { sid: Sid::local_system(), access: PipeAccess::ReadWrite },
            ]
        };
        assert_eq!(listener.access_list().expect("read back"), expected);

        // Another identity: the same account under a token restricted to `RESTRICTED`.
        let refused = std::thread::spawn({
            let name = name.clone();
            move || as_restricted(|| PipeClientEnd::connect(&name, WAIT).err().map(|e| e.kind()))
        })
        .join()
        .expect("the restricted client ran");
        assert_eq!(refused, Some(io::ErrorKind::PermissionDenied));

        // The listed account is admitted, and the bytes flow both ways.
        let client = std::thread::spawn(move || {
            let mut client = PipeClientEnd::connect(&name, WAIT).expect("the listed account connects");
            client.write_all(b"ping").expect("write");
            let mut answer = [0u8; 4];
            client.read_exact(&mut answer).expect("read");
            answer
        });
        let mut server = listener.accept_timeout(WAIT).expect("a client");
        let mut request = [0u8; 4];
        server.read_exact(&mut request).expect("read");
        assert_eq!(&request, b"ping");
        server.write_all(b"pong").expect("write");
        assert_eq!(&client.join().expect("the client ran"), b"pong");
    }

    /// The user agent's pipe (plan 6 task 8): the service (SYSTEM, its creator) lists SYSTEM and
    /// the user logged on in the session. Made here by this test's account, with another user's
    /// SID standing for the session's user: the access list as the OS holds it names exactly the
    /// creator, SYSTEM and that user, and an identity that is none of them is refused.
    #[test]
    fn a_user_agents_pipe_admits_system_and_that_user_only() {
        let name = unique_name("user-agent");
        let me = Sid::current_user().expect("this account");
        // S-1-5-21-1-2-3-1001: an account of another (made-up) domain.
        let user = Sid::from_bytes(vec![1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0xE9, 3, 0, 0]).expect("a SID");
        let listener = PipeListener::create(&name, &[Sid::local_system(), user.clone()], Instances::Single).expect("pipe");
        let mut expected = vec![AccessEntry { sid: me.clone(), access: PipeAccess::Full }];
        if me != Sid::local_system() {
            expected.push(AccessEntry { sid: Sid::local_system(), access: PipeAccess::ReadWrite });
        }
        expected.push(AccessEntry { sid: user, access: PipeAccess::ReadWrite });
        assert_eq!(listener.access_list().expect("read back"), expected);

        let refused = std::thread::spawn(move || as_restricted(|| PipeClientEnd::connect(&name, WAIT).err().map(|e| e.kind())))
            .join()
            .expect("the restricted client ran");
        assert_eq!(refused, Some(io::ErrorKind::PermissionDenied));
    }

    /// The administrators group, S-1-5-32-544.
    fn administrators() -> Sid {
        Sid::from_bytes(vec![1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 0x02, 0, 0]).expect("a SID")
    }

    /// The control pipe of plan 6 task 11, as the service makes it: many instances, open to SYSTEM
    /// and NetworkService (TermService's account) besides its creator. The access list as the OS
    /// holds it names exactly those; an identity that is none of them is refused; the owner is
    /// the creator's default owner (the user, or the administrators group in an elevated
    /// process), which the provider's check of the pipe reads.
    #[test]
    fn the_control_pipe_admits_system_and_network_service_and_names_its_owner() {
        let name = unique_name("control");
        let me = Sid::current_user().expect("this account");
        let listener = PipeListener::create(&name, &[Sid::local_system(), Sid::network_service()], Instances::Many).expect("pipe");
        let mut expected = vec![AccessEntry { sid: me.clone(), access: PipeAccess::Full }];
        if me != Sid::local_system() {
            expected.push(AccessEntry { sid: Sid::local_system(), access: PipeAccess::ReadWrite });
        }
        expected.push(AccessEntry { sid: Sid::network_service(), access: PipeAccess::ReadWrite });
        assert_eq!(listener.access_list().expect("read back"), expected);
        let owner = listener.owner().expect("the owner");
        assert!(owner == me || owner == administrators(), "owned by {owner}, this account is {me}");

        let refused = std::thread::spawn(move || as_restricted(|| PipeClientEnd::connect(&name, WAIT).err().map(|e| e.kind())))
            .join()
            .expect("the restricted client ran");
        assert_eq!(refused, Some(io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn a_pipe_that_lists_only_another_account_keeps_its_creator_but_no_one_else() {
        let name = unique_name("system-only");
        let listener = PipeListener::create(&name, &[Sid::local_system()], Instances::Many).expect("pipe");
        let entries = listener.access_list().expect("read back");
        assert!(entries.iter().all(|e| e.access == PipeAccess::Full || e.sid == Sid::local_system()), "{entries:?}");
    }

    #[test]
    fn the_pipes_ends_name_each_others_process() {
        let name = unique_name("ends");
        let mut listener = PipeListener::create(&name, &[], Instances::Single).expect("pipe");
        let client = std::thread::spawn({
            let name = name.clone();
            move || {
                let mut client = PipeClientEnd::connect(&name, WAIT).expect("connect");
                let server = client.server_process_id().expect("server's process");
                // Wait for the server to close, so the server end is asked while connected.
                let mut rest = Vec::new();
                client.read_to_end(&mut rest).expect("read to the end");
                server
            }
        });
        let server = listener.accept_timeout(WAIT).expect("a client");
        assert_eq!(server.client_process_id().expect("client's process"), std::process::id());
        assert_eq!(server.client_session_id().expect("client's session"), crate::session::current_session_id().expect("ours"));
        drop(server);
        assert_eq!(client.join().expect("the client ran"), std::process::id());
    }

    #[test]
    fn a_second_server_for_a_single_instance_name_is_refused() {
        let name = unique_name("single");
        let mut listener = PipeListener::create(&name, &[], Instances::Single).expect("first server");
        let second = PipeListener::create(&name, &[], Instances::Single).err().map(|e| e.kind());
        assert_eq!(second, Some(io::ErrorKind::AlreadyExists));
        let many = PipeListener::create(&name, &[], Instances::Many).err().map(|e| e.kind());
        assert_eq!(many, Some(io::ErrorKind::AlreadyExists), "a pipe made first by someone else is never joined");

        // While its one client is connected, a second client finds no instance.
        let first = std::thread::spawn({
            let name = name.clone();
            move || PipeClientEnd::connect(&name, WAIT).expect("first client")
        });
        let _server = listener.accept_timeout(WAIT).expect("a client");
        let _first = first.join().expect("the first client ran");
        let busy = PipeClientEnd::connect(&name, Duration::from_millis(100)).err().map(|e| e.kind());
        assert_eq!(busy, Some(io::ErrorKind::TimedOut));
        assert_eq!(listener.access_list().err().map(|e| e.kind()), Some(io::ErrorKind::NotConnected));
    }

    #[test]
    fn a_pipe_with_many_instances_serves_clients_at_once() {
        let name = unique_name("many");
        let mut listener = PipeListener::create(&name, &[], Instances::Many).expect("pipe");
        let clients: Vec<_> = (0..3u8)
            .map(|i| {
                let name = name.clone();
                std::thread::spawn(move || {
                    let mut client = PipeClientEnd::connect(&name, WAIT).expect("connect");
                    client.write_all(&[i]).expect("write");
                    client
                })
            })
            .collect();
        let mut seen: Vec<u8> = (0..3)
            .map(|_| {
                let mut server = listener.accept_timeout(WAIT).expect("a client");
                let mut byte = [0u8];
                server.read_exact(&mut byte).expect("read");
                byte[0]
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, [0, 1, 2]);
        for client in clients {
            drop(client.join().expect("a client ran"));
        }
    }

    #[test]
    fn accepting_gives_up_after_its_timeout_and_can_be_tried_again() {
        let name = unique_name("timeout");
        let mut listener = PipeListener::create(&name, &[], Instances::Single).expect("pipe");
        let started = Instant::now();
        let error = listener.accept_timeout(Duration::from_millis(50)).err().map(|e| e.kind());
        assert_eq!(error, Some(io::ErrorKind::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));
        let client = std::thread::spawn(move || PipeClientEnd::connect(&name, WAIT).map(drop));
        listener.accept_timeout(WAIT).expect("the same instance takes a client after the timeout");
        client.join().expect("the client ran").expect("connected");
    }

    #[test]
    fn a_read_and_a_write_run_at_once_on_two_threads() {
        let name = unique_name("duplex");
        let mut listener = PipeListener::create(&name, &[], Instances::Single).expect("pipe");
        let client = std::thread::spawn({
            let name = name.clone();
            move || PipeClientEnd::connect(&name, WAIT).expect("connect")
        });
        let server = listener.accept_timeout(WAIT).expect("a client");
        let mut client = client.join().expect("the client ran");
        // The server's reader blocks with nothing to read, while its writer must still get through.
        let mut reader = server.try_clone().expect("clone");
        let read = std::thread::spawn(move || {
            let mut byte = [0u8];
            reader.read_exact(&mut byte).map(|()| byte[0])
        });
        let mut writer = server;
        writer.write_all(b"x").expect("a write while a read waits");
        let mut got = [0u8];
        client.read_exact(&mut got).expect("the client reads the write");
        assert_eq!(&got, b"x");
        client.write_all(b"y").expect("the client answers");
        assert_eq!(read.join().expect("the reader ran").expect("read"), b'y');
        // Closing one end ends the other's stream.
        drop(client);
        let mut rest = Vec::new();
        assert_eq!(writer.read_to_end(&mut rest).expect("end of stream"), 0);
        assert_eq!(writer.write(b"z").err().map(|e| e.kind()), Some(io::ErrorKind::BrokenPipe));
    }

    /// What IronRDP's provider checks before it sends a command (`verify_pipe_server` in the
    /// fork): the control pipe the service makes as SYSTEM is owned by SYSTEM or the
    /// administrators group.
    #[test]
    #[ignore = "needs SYSTEM: run by `just system-test` on nuck10"]
    fn a_control_pipe_made_as_system_is_owned_by_system_or_administrators() {
        assert_eq!(Sid::current_user().expect("this account"), Sid::local_system(), "run as SYSTEM");
        let name = unique_name("control-system");
        let listener = PipeListener::create(&name, &[Sid::local_system(), Sid::network_service()], Instances::Many).expect("pipe");
        let owner = listener.owner().expect("the owner");
        println!("the control pipe's owner: {owner}");
        assert!(owner == Sid::local_system() || owner == administrators(), "owned by {owner}");
    }

    #[test]
    fn a_name_with_a_backslash_is_refused() {
        let error = PipeListener::create(r"a\b", &[], Instances::Single).err().map(|e| e.kind());
        assert_eq!(error, Some(io::ErrorKind::InvalidInput));
        let error = PipeClientEnd::connect("", WAIT).err().map(|e| e.kind());
        assert_eq!(error, Some(io::ErrorKind::InvalidInput));
    }
}
