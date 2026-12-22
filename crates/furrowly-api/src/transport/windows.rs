//! Windows named pipe transport.
//!
//! The pipe's DACL grants access only to the current user's SID, remote clients are
//! rejected, and the first instance is created with `first_pipe_instance` so a squatter
//! (or a second core) makes us fail with `AlreadyRunning` instead of sharing the name.
//! Clients check that the serving process runs as their own user before sending anything.

use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::{Activity, ConnectError, ListenError, spawn_session};
use crate::session::Handler;

pub type Endpoint = String;
pub type Stream = NamedPipeClient;

/// `\\.\pipe\furrowly-core-<current user SID>-<data_dir hash>`.
pub fn pipe_name(data_dir: &std::path::Path) -> Result<String, ListenError> {
    let dir = std::fs::canonicalize(data_dir)
        .or_else(|_| std::path::absolute(data_dir))
        .unwrap_or_else(|_| data_dir.to_path_buf());
    Ok(format!(
        r"\\.\pipe\furrowly-core-{}-{}",
        current_sid()?,
        super::dir_hash(&dir)
    ))
}

pub(crate) fn owner_matches(server_sid: &str, my_sid: &str) -> bool {
    server_sid == my_sid
}

/// Closes a kernel handle on drop.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by us and is closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Frees a `LocalAlloc` buffer returned by a Win32 call on drop.
struct Local(*mut c_void);

// SAFETY: a Local exclusively owns its buffer, which is never written after the Win32 call
// that filled it (the listener's security descriptor is only read by CreateNamedPipe), so
// moving it to or sharing it with another thread is sound. Needed because `listen_on` holds
// the descriptor across awaits and is spawned.
unsafe impl Send for Local {}
unsafe impl Sync for Local {}

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a Win32 call documented to need LocalFree.
        unsafe { LocalFree(self.0) };
    }
}

/// Take ownership of a NUL-terminated wide string that must be freed with LocalFree.
///
/// SAFETY: `wide` must be a valid, NUL-terminated, LocalAlloc'ed UTF-16 string.
unsafe fn take_wide(wide: *mut u16) -> String {
    let _free = Local(wide.cast());
    // SAFETY: per the caller, the string is valid up to its NUL.
    unsafe {
        let len = (0..).take_while(|&i| *wide.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(wide, len))
    }
}

fn current_sid() -> io::Result<String> {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
    process_sid(unsafe { GetCurrentProcess() })
}

/// The string SID of the user that owns `process`.
fn process_sid(process: HANDLE) -> io::Result<String> {
    // SAFETY: every out-pointer points at live local storage of the documented type;
    // the token buffer is sized by the first GetTokenInformation call and u64-aligned.
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        let mut len = 0u32;
        // The first call only reports the size needed.
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        sid_string(user.User.Sid)
    }
}

/// `S-1-5-...` form of a binary SID.
///
/// SAFETY: `sid` must point at a valid SID.
unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    let mut wide: *mut u16 = null_mut();
    // SAFETY: per the caller sid is valid; wide receives a LocalAlloc'ed string.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut wide) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(take_wide(wide))
    }
}

/// A security descriptor whose DACL allows only `sid` (protected, so nothing is inherited).
fn only_user(sid: &str) -> io::Result<Local> {
    let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: sddl is NUL-terminated; sd receives a LocalAlloc'ed descriptor we own.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(sd))
}

fn create(name: &str, sd: &Local, first: bool) -> io::Result<NamedPipeServer> {
    let mut attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: attrs is a valid SECURITY_ATTRIBUTES whose descriptor outlives this call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut attrs).cast())
    }
}

/// [`super::listen`] on an explicit pipe name.
pub async fn listen_on<H: Handler>(
    name: &str,
    handler: Arc<H>,
    activity: Arc<Activity>,
    shutdown: CancellationToken,
) -> Result<(), ListenError> {
    let sd = only_user(&current_sid()?)?;
    let mut server = create(name, &sd, true).map_err(|e| {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            ListenError::AlreadyRunning
        } else {
            ListenError::Io(e)
        }
    })?;
    let mut conns = JoinSet::new();
    loop {
        let connected = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            r = server.connect() => r,
        };
        // Put the next instance up before handing this one off, so the name never vanishes.
        // A failure here (for example a transient resource shortage) is retried with
        // backoff rather than ending the listener.
        let mut wait = Duration::from_millis(50);
        let next = loop {
            match create(name, &sd, false) {
                Ok(next) => break next,
                Err(_) => {
                    tokio::select! {
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(wait) => {}
                    }
                    wait = (wait * 2).min(Duration::from_secs(2));
                }
            }
        };
        let pipe = std::mem::replace(&mut server, next);
        if connected.is_ok() {
            spawn_session(&mut conns, pipe, &handler, &activity);
        }
    }
}

/// [`super::connect`] to an explicit pipe name. Fails with `WrongOwner` if the serving
/// process runs as another user; nothing is sent before that check.
pub async fn connect_to(name: &str) -> Result<Stream, ConnectError> {
    let mut busy = 0;
    let client = loop {
        match ClientOptions::new().open(name) {
            Ok(c) => break c,
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                return Err(ConnectError::NotRunning);
            }
            // Every instance is taken for a moment; the server puts up a new one after each connect.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && busy < 40 => {
                busy += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(ConnectError::Io(e)),
        }
    };
    // Being denied a look at the server process or its token means it is not ours.
    let theirs = server_sid(&client).map_err(|e| {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            ConnectError::WrongOwner
        } else {
            ConnectError::Io(e)
        }
    })?;
    let mine = current_sid().map_err(ConnectError::Io)?;
    if !owner_matches(&theirs, &mine) {
        return Err(ConnectError::WrongOwner);
    }
    Ok(client)
}

fn server_sid(client: &NamedPipeClient) -> io::Result<String> {
    let mut pid = 0u32;
    // SAFETY: the pipe handle is live for the borrow; pid is a valid out-pointer.
    if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: plain call; a null result is checked below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = Handle(process);
    process_sid(process.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, GetAce,
    };

    #[test]
    fn client_rejects_other_owner() {
        assert!(!owner_matches("S-1-5-21-1", "S-1-5-21-2"));
        assert!(owner_matches("S-1-5-21-1", "S-1-5-21-1"));
    }

    #[tokio::test]
    async fn pipe_dacl_grants_only_current_user() {
        // ACCESS_ALLOWED_ACE_TYPE, kept local to avoid a windows-sys feature for one constant.
        const ALLOW: u8 = 0;
        let name = format!(r"\\.\pipe\furrowly-unit-dacl-{}", std::process::id());
        let sid = current_sid().unwrap();
        let sd = only_user(&sid).unwrap();
        let _server = create(&name, &sd, true).unwrap();
        // A client handle has READ_CONTROL, which GetSecurityInfo needs.
        let client = ClientOptions::new().open(&name).unwrap();

        let mut dacl: *mut ACL = null_mut();
        let mut psd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: valid handle and out-pointers; psd is LocalAlloc'ed and freed by Local,
        // and dacl points into it.
        let rc = unsafe {
            GetSecurityInfo(
                client.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut psd,
            )
        };
        assert_eq!(rc, 0, "GetSecurityInfo failed");
        let _psd = Local(psd);
        assert!(!dacl.is_null(), "a DACL is present");
        // SAFETY: dacl points into the live descriptor; GetAce returns a pointer into it,
        // and an allow ACE is an ACCESS_ALLOWED_ACE whose SID starts at SidStart.
        unsafe {
            assert_eq!((*dacl).AceCount, 1, "exactly one ACE");
            let mut ace: *mut c_void = null_mut();
            assert_ne!(GetAce(dacl, 0, &mut ace), 0);
            let ace = &*ace.cast::<ACCESS_ALLOWED_ACE>();
            assert_eq!(ace.Header.AceType, ALLOW, "an allow ACE");
            let ace_sid = sid_string((&raw const ace.SidStart).cast_mut().cast()).unwrap();
            assert_eq!(ace_sid, sid, "for this user");
        }
    }
}
