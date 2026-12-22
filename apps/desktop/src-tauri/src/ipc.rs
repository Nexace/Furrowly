//! Local IPC client for the Furrowly core (length-prefixed JSON-RPC 2.0 over Unix socket or
//! Windows named pipe). Mirrors the wire contract in `crates/furrowly-api`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;

const API_VERSION: u32 = 1;
const CLIENT_NAME: &str = "furrowly-desktop/1.2.1";
const MAX_REQUEST_FRAME: usize = 64 * 1024;
const MAX_RESPONSE_FRAME: usize = 8 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const AUTOSTART_WAIT: Duration = Duration::from_secs(12);
const AUTOSTART_RETRY: Duration = Duration::from_millis(200);
const MAX_RPC_MESSAGE: usize = 512;

#[derive(Debug, Clone, Serialize)]
pub struct CoreStatus {
    pub connected: bool,
    pub managed: bool,
    pub server: Option<String>,
    pub capabilities: Vec<String>,
    pub error: Option<String>,
}

trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}
type BoxStream = Box<dyn AsyncStream>;

pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FURROWLY_DATA_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    directories::ProjectDirs::from("dev", "furrowly", "furrowly").map_or_else(
        || PathBuf::from(".furrowly"),
        |dirs| dirs.data_dir().to_path_buf(),
    )
}

/// Locate the bundled `furrowly` core executable next to this desktop binary,
/// falling back to `furrowly` on `PATH` for development.
pub fn find_core_executable() -> PathBuf {
    let name = if cfg!(windows) {
        "furrowly.exe"
    } else {
        "furrowly"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(name)
}

#[cfg(any(windows, test))]
pub fn dir_hash(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let trimmed = trimmed.trim_end_matches(['\\', '/']);
    let mut h: u64 = 0xcbf29ce484222325;
    for b in trimmed.bytes() {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(unix)]
fn socket_path(data_dir: &Path) -> Result<PathBuf, String> {
    let env_path = |key: &str| {
        std::env::var_os(key)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    if let Some(path) = env_path("FURROWLY_SOCKET") {
        if !path.is_absolute() {
            return Err("FURROWLY_SOCKET must be an absolute path".into());
        }
        return Ok(path);
    }
    if cfg!(target_os = "linux")
        && let Some(run) = env_path("XDG_RUNTIME_DIR")
        && run.is_absolute()
    {
        return Ok(run.join("furrowly").join("core.sock"));
    }
    Ok(data_dir.join("core.sock"))
}

#[cfg(unix)]
async fn connect_raw(data_dir: &Path) -> Result<BoxStream, ConnectErr> {
    use tokio::net::UnixStream;
    let path = socket_path(data_dir).map_err(ConnectErr::Fatal)?;
    let stream = UnixStream::connect(&path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                ConnectErr::NotRunning
            }
            _ => ConnectErr::Io(e.to_string()),
        })?;
    let peer = stream
        .peer_cred()
        .map_err(|e| ConnectErr::Io(e.to_string()))?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let my_uid = unsafe { libc::geteuid() };
    if peer.uid() != my_uid {
        return Err(ConnectErr::Fatal(
            "the core endpoint is owned by another user".into(),
        ));
    }
    Ok(Box::new(stream))
}

#[cfg(windows)]
mod win_pipe {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::ptr::null_mut;

    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{BoxStream, ConnectErr, dir_hash};

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0) };
        }
    }

    fn sid_string(sid: PSID) -> io::Result<String> {
        unsafe {
            let mut wide: *mut u16 = null_mut();
            if ConvertSidToStringSidW(sid, &mut wide) == 0 {
                return Err(io::Error::last_os_error());
            }
            let _free = Local(wide.cast());
            let len = (0..).take_while(|&i| *wide.add(i) != 0).count();
            Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
                wide, len,
            )))
        }
    }

    fn process_sid(process: HANDLE) -> io::Result<String> {
        unsafe {
            let mut token: HANDLE = null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = Handle(token);
            let mut len = 0u32;
            GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
            let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
            if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let user = &*buf.as_ptr().cast::<TOKEN_USER>();
            sid_string(user.User.Sid)
        }
    }

    fn current_sid() -> io::Result<String> {
        process_sid(unsafe { GetCurrentProcess() })
    }

    pub async fn connect_raw(data_dir: &Path) -> Result<BoxStream, ConnectErr> {
        let dir = std::fs::canonicalize(data_dir)
            .or_else(|_| std::path::absolute(data_dir))
            .unwrap_or_else(|_| data_dir.to_path_buf());
        let my_sid = current_sid().map_err(|e| ConnectErr::Io(e.to_string()))?;
        let name = format!(r"\\.\pipe\furrowly-core-{my_sid}-{}", dir_hash(&dir));
        let client = ClientOptions::new()
            .open(&name)
            .map_err(|e| match e.raw_os_error() {
                Some(c) if c == ERROR_FILE_NOT_FOUND as i32 => ConnectErr::NotRunning,
                Some(c) if c == ERROR_PIPE_BUSY as i32 => {
                    ConnectErr::Io("core pipe is busy".into())
                }
                Some(c) if c == ERROR_ACCESS_DENIED as i32 => {
                    ConnectErr::Fatal("the core endpoint is owned by another user".into())
                }
                _ => ConnectErr::Io(e.to_string()),
            })?;
        let mut pid = 0u32;
        let handle = client.as_raw_handle() as HANDLE;
        if unsafe { GetNamedPipeServerProcessId(handle, &mut pid) } == 0 {
            return Err(ConnectErr::Io("could not inspect pipe server".into()));
        }
        let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if proc.is_null() {
            return Err(ConnectErr::Fatal(
                "the core endpoint is owned by another user".into(),
            ));
        }
        let proc = Handle(proc);
        let server_sid = process_sid(proc.0).map_err(|e| ConnectErr::Io(e.to_string()))?;
        if server_sid != my_sid {
            return Err(ConnectErr::Fatal(
                "the core endpoint is owned by another user".into(),
            ));
        }
        Ok(Box::new(client))
    }
}

#[cfg(windows)]
async fn connect_raw(data_dir: &Path) -> Result<BoxStream, ConnectErr> {
    win_pipe::connect_raw(data_dir).await
}

enum ConnectErr {
    NotRunning,
    Fatal(String),
    Io(String),
}

async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut header = [0u8; 4];
    match r.read(&mut header[..1]).await {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(format!("frame read error: {e}")),
    }
    r.read_exact(&mut header[1..])
        .await
        .map_err(|e| format!("truncated frame header: {e}"))?;
    let len = u32::from_be_bytes(header) as usize;
    if len > max {
        return Err(format!("frame of {len} bytes exceeds limit"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .await
        .map_err(|e| format!("truncated frame body: {e}"))?;
    Ok(Some(buf))
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) -> Result<(), String> {
    let len = u32::try_from(payload.len()).map_err(|_| "frame too large".to_string())?;
    if payload.len() > MAX_REQUEST_FRAME {
        return Err("request frame too large".into());
    }
    w.write_all(&len.to_be_bytes())
        .await
        .map_err(|e| format!("frame write error: {e}"))?;
    w.write_all(payload)
        .await
        .map_err(|e| format!("frame write error: {e}"))?;
    w.flush()
        .await
        .map_err(|e| format!("frame flush error: {e}"))?;
    Ok(())
}

fn clean_message(msg: &str) -> String {
    let mut out: String = msg
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if let Some((end, _)) = out.char_indices().nth(MAX_RPC_MESSAGE) {
        out.truncate(end);
    }
    out
}

#[derive(Default)]
struct Shared {
    state: StdMutex<SharedState>,
}

#[derive(Default)]
struct SharedState {
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    closed: Option<String>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self, reason: String) {
        let waiting = {
            let mut s = self.lock();
            if s.closed.is_none() {
                s.closed = Some(reason.clone());
            }
            std::mem::take(&mut s.pending)
        };
        for tx in waiting.into_values() {
            let _ = tx.send(Err(reason.clone()));
        }
    }

    fn is_closed(&self) -> bool {
        self.lock().closed.is_some()
    }
}

async fn read_loop(mut rd: ReadHalf<BoxStream>, shared: Arc<Shared>) {
    let err = loop {
        match read_frame(&mut rd, MAX_RESPONSE_FRAME).await {
            Ok(Some(bytes)) => {
                let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
                    break "malformed JSON-RPC response".to_string();
                };
                let Some(id) = v.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let outcome = if let Some(err) = v.get("error") {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("core error");
                    Err(format!("{} (code {code})", clean_message(msg)))
                } else {
                    Ok(v.get("result").cloned().unwrap_or(Value::Null))
                };
                if let Some(tx) = shared.lock().pending.remove(&id) {
                    let _ = tx.send(outcome);
                }
            }
            Ok(None) => break "core connection closed".to_string(),
            Err(e) => break e,
        }
    };
    shared.close(err);
}

struct Live {
    writer: Mutex<WriteHalf<BoxStream>>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    reader: AbortHandle,
    server: String,
    capabilities: Vec<String>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Live {
    async fn open(stream: BoxStream) -> Result<Live, String> {
        let (rd, wr) = tokio::io::split(stream);
        let shared = Arc::new(Shared::default());
        let reader = tokio::spawn(read_loop(rd, shared.clone())).abort_handle();
        let mut live = Live {
            writer: Mutex::new(wr),
            shared,
            next_id: AtomicU64::new(1),
            reader,
            server: String::new(),
            capabilities: Vec::new(),
        };
        let hello = live
            .request(
                "hello",
                json!({ "client": CLIENT_NAME, "versions": [API_VERSION] }),
            )
            .await?;
        let version = hello.get("version").and_then(Value::as_u64).unwrap_or(0);
        if version != u64::from(API_VERSION) {
            return Err(format!("incompatible core API version: {version}"));
        }
        live.server = hello
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("furrowly")
            .to_string();
        live.capabilities = hello
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        Ok(live)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| format!("failed to encode request: {e}"))?;
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.shared.lock();
            if let Some(reason) = &s.closed {
                return Err(reason.clone());
            }
            s.pending.insert(id, tx);
        }
        {
            let mut writer = self.writer.lock().await;
            if let Err(e) = write_frame(&mut *writer, &payload).await {
                self.shared.lock().pending.remove(&id);
                self.shared.close(e.clone());
                return Err(e);
            }
        }
        match tokio::time::timeout(DEFAULT_TIMEOUT, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("core connection closed".into()),
            Err(_) => {
                self.shared.lock().pending.remove(&id);
                Err("core request timed out".into())
            }
        }
    }
}

/// Manages a lazily opened connection to the Furrowly core and an optional
/// bundled `furrowly serve` child process spawned by this desktop app.
pub struct CoreClient {
    data_dir: PathBuf,
    exe: PathBuf,
    live: Mutex<Option<Arc<Live>>>,
    child: Mutex<Option<Child>>,
}

impl CoreClient {
    pub fn new(data_dir: PathBuf, exe: PathBuf) -> Self {
        Self {
            data_dir,
            exe,
            live: Mutex::new(None),
            child: Mutex::new(None),
        }
    }

    pub fn executable(&self) -> &Path {
        &self.exe
    }

    pub async fn status(&self) -> CoreStatus {
        let managed = self.child.lock().await.is_some();
        match self.ensure_connected().await {
            Ok(live) => CoreStatus {
                connected: true,
                managed: self.child.lock().await.is_some(),
                server: Some(live.server.clone()),
                capabilities: live.capabilities.clone(),
                error: None,
            },
            Err(err) => CoreStatus {
                connected: false,
                managed,
                server: None,
                capabilities: Vec::new(),
                error: Some(err),
            },
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let live = self.ensure_connected().await?;
        match live.request(method, params.clone()).await {
            Ok(v) => Ok(v),
            Err(e) if live.shared.is_closed() => {
                // Connection dropped: retry once with a fresh connection.
                let mut guard = self.live.lock().await;
                *guard = None;
                drop(guard);
                let live2 = self.ensure_connected().await?;
                live2.request(method, params).await.map_err(|_| e)
            }
            Err(e) => Err(e),
        }
    }

    async fn ensure_connected(&self) -> Result<Arc<Live>, String> {
        let mut slot = self.live.lock().await;
        if let Some(live) = slot.as_ref().filter(|l| !l.shared.is_closed()) {
            return Ok(live.clone());
        }
        *slot = None;

        let stream = match connect_raw(&self.data_dir).await {
            Ok(s) => s,
            Err(ConnectErr::Fatal(e)) => return Err(e),
            Err(ConnectErr::Io(e)) => return Err(format!("cannot connect to core: {e}")),
            Err(ConnectErr::NotRunning) => {
                self.spawn_sidecar().await?;
                let deadline = Instant::now() + AUTOSTART_WAIT;
                loop {
                    tokio::time::sleep(AUTOSTART_RETRY).await;
                    match connect_raw(&self.data_dir).await {
                        Ok(s) => break s,
                        Err(ConnectErr::NotRunning) if Instant::now() < deadline => continue,
                        Err(ConnectErr::NotRunning) => {
                            return Err("furrowly core did not start in time".into());
                        }
                        Err(ConnectErr::Fatal(e)) => return Err(e),
                        Err(ConnectErr::Io(e)) => {
                            return Err(format!("cannot connect to core: {e}"));
                        }
                    }
                }
            }
        };

        let live = Arc::new(Live::open(stream).await?);
        *slot = Some(live.clone());
        Ok(live)
    }

    async fn spawn_sidecar(&self) -> Result<(), String> {
        let mut child_guard = self.child.lock().await;
        if let Some(existing) = child_guard.as_mut()
            && existing.try_wait().ok().flatten().is_none()
        {
            return Ok(());
        }
        let mut cmd = Command::new(&self.exe);
        cmd.arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let child = cmd
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", self.exe.display()))?;
        *child_guard = Some(child);
        Ok(())
    }

    /// Cleanly terminate the core sidecar if (and only if) this app spawned it.
    pub async fn shutdown(&self) {
        *self.live.lock().await = None;
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_hash_normalizes_prefix_case_and_trailing_slash() {
        let a = dir_hash(Path::new(r"\\?\C:\Users\Alice\AppData\Roaming\furrowly\"));
        let b = dir_hash(Path::new(r"c:\users\alice\appdata\roaming\furrowly"));
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert_ne!(a, dir_hash(Path::new(r"C:\other\data")));
    }

    #[tokio::test]
    async fn live_handshake_and_roundtrip() {
        let (client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let hello = read_frame(&mut server_stream, MAX_REQUEST_FRAME)
                .await
                .unwrap()
                .unwrap();
            let req: Value = serde_json::from_slice(&hello).unwrap();
            assert_eq!(req["method"], "hello");
            let reply = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "version": 1, "server": "test", "capabilities": ["tools"] }
            }))
            .unwrap();
            write_frame(&mut server_stream, &reply).await.unwrap();

            let call = read_frame(&mut server_stream, MAX_REQUEST_FRAME)
                .await
                .unwrap()
                .unwrap();
            let req: Value = serde_json::from_slice(&call).unwrap();
            assert_eq!(req["method"], "index.status");
            let reply = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "documents": 42, "passages": 100 }
            }))
            .unwrap();
            write_frame(&mut server_stream, &reply).await.unwrap();
        });

        let live = Live::open(Box::new(client_stream)).await.unwrap();
        assert_eq!(live.server, "test");
        assert_eq!(live.capabilities, vec!["tools"]);
        let status = live.request("index.status", json!({})).await.unwrap();
        assert_eq!(status["documents"], 42);
    }

    #[test]
    fn clean_message_strips_controls_and_truncates() {
        let raw = format!("ok\n\x1b[31m{}", "x".repeat(MAX_RPC_MESSAGE + 50));
        let cleaned = clean_message(&raw);
        assert!(!cleaned.contains('\n'));
        assert!(!cleaned.contains('\x1b'));
        assert!(cleaned.chars().count() <= MAX_RPC_MESSAGE);
    }
}
