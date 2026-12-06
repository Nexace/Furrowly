use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use furrowly_api::proto::RpcError;
use furrowly_api::{
    Activity, ConnectError, Endpoint, Handler, ListenError, MAX_CONNECTIONS, MAX_RESPONSE_FRAME,
    Stream, connect_to, listen_on, read_frame, write_frame,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

struct Echo;

impl Handler for Echo {
    async fn handle(&self, _method: &str, params: Value) -> Result<Value, RpcError> {
        Ok(params)
    }

    fn capabilities(&self) -> Vec<String> {
        vec!["echo".into()]
    }
}

/// A private endpoint per test, so parallel tests (and a real core) never collide.
fn endpoint(dir: &TempDir) -> Endpoint {
    #[cfg(unix)]
    {
        dir.path().join("sub").join("core.sock")
    }
    #[cfg(windows)]
    {
        let leaf = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        format!(r"\\.\pipe\furrowly-test-{}-{leaf}", std::process::id())
    }
}

struct Server {
    activity: Arc<Activity>,
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), ListenError>>,
}

fn spawn_listener(ep: &Endpoint) -> Server {
    let activity = Arc::new(Activity::default());
    let shutdown = CancellationToken::new();
    let task = tokio::spawn({
        let (ep, activity, shutdown) = (ep.clone(), activity.clone(), shutdown.clone());
        async move { listen_on(&ep, Arc::new(Echo), activity, shutdown).await }
    });
    Server {
        activity,
        shutdown,
        task,
    }
}

async fn start(ep: &Endpoint) -> Server {
    let server = spawn_listener(ep);
    for _ in 0..200 {
        if let Ok(mut probe) = connect_to(ep).await {
            // Answered means accepted and counted; wait for the slot to free so tests start at 0.
            assert!(hello(&mut probe).await.is_some());
            drop(probe);
            let activity = server.activity.clone();
            wait_for(|| activity.open_connections.load(Ordering::SeqCst) == 0).await;
            return server;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("listener never came up");
}

async fn hello(s: &mut Stream) -> Option<Value> {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "hello",
        "params": {"client": "test/0", "versions": [1]}});
    // The write may fail if the server already closed the connection; the read then says so.
    let _ = write_frame(s, &serde_json::to_vec(&req).unwrap()).await;
    match read_frame(s, MAX_RESPONSE_FRAME).await {
        Ok(Some(b)) => Some(serde_json::from_slice(&b).unwrap()),
        _ => None,
    }
}

async fn wait_for(mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never held");
}

#[cfg(unix)]
#[tokio::test]
async fn socket_and_dir_permissions() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    // An existing, too-open directory is tightened.
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(ep.parent().unwrap())
        .unwrap();
    let server = start(&ep).await;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(ep.parent().unwrap()), 0o700);
    assert_eq!(mode(&ep), 0o600);
    server.shutdown.cancel();
    server.task.await.unwrap().unwrap();
    assert!(!ep.exists(), "socket removed on shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn stale_socket_is_replaced() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    std::fs::create_dir(ep.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&ep).unwrap());
    assert!(ep.exists());
    assert!(matches!(
        connect_to(&ep).await,
        Err(ConnectError::NotRunning)
    ));
    let _server = start(&ep).await;
    let mut c = connect_to(&ep).await.unwrap();
    assert_eq!(hello(&mut c).await.unwrap()["result"]["version"], 1);
}

async fn second_listener_refused() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let _server = start(&ep).await;
    let second = spawn_listener(&ep);
    assert!(matches!(
        second.task.await.unwrap(),
        Err(ListenError::AlreadyRunning)
    ));
    // The first listener survived the attempt.
    let mut c = connect_to(&ep).await.unwrap();
    assert!(hello(&mut c).await.is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn second_listener_gets_already_running() {
    second_listener_refused().await;
}

#[cfg(windows)]
#[tokio::test]
async fn second_server_gets_already_running() {
    second_listener_refused().await;
}

#[tokio::test]
async fn connect_when_not_running_is_not_running() {
    let dir = TempDir::new().unwrap();
    assert!(matches!(
        connect_to(&endpoint(&dir)).await,
        Err(ConnectError::NotRunning)
    ));
}

#[tokio::test]
async fn seventeenth_connection_closed() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let server = start(&ep).await;
    let mut open = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        let mut c = connect_to(&ep).await.unwrap();
        assert!(hello(&mut c).await.is_some());
        open.push(c);
    }
    assert_eq!(
        server.activity.open_connections.load(Ordering::SeqCst),
        MAX_CONNECTIONS
    );
    assert!(server.activity.last_request_ms.load(Ordering::SeqCst) > 0);

    let mut extra = connect_to(&ep).await.unwrap();
    assert!(hello(&mut extra).await.is_none(), "17th must get no answer");

    // Closing one frees its slot (the RAII guard decrements).
    drop(open.pop());
    let activity = server.activity.clone();
    wait_for(|| activity.open_connections.load(Ordering::SeqCst) < MAX_CONNECTIONS).await;
    let mut again = connect_to(&ep).await.unwrap();
    assert!(hello(&mut again).await.is_some());
}
