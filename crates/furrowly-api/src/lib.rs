mod codec;
pub mod proto;
mod session;
mod transport;

pub use codec::{FrameError, MAX_REQUEST_FRAME, MAX_RESPONSE_FRAME, read_frame, write_frame};
pub use session::{Handler, MAX_INFLIGHT, REQUEST_TIMEOUT, SessionError, serve_connection};
#[cfg(windows)]
pub use transport::pipe_name;
#[cfg(unix)]
pub use transport::socket_path;
pub use transport::{
    Activity, ConnectError, Endpoint, ListenError, MAX_CONNECTIONS, Stream, connect, connect_to,
    listen, listen_on,
};
