//! Length-prefixed framing: a 4-byte big-endian length, then that many bytes of UTF-8 JSON.

use std::fmt;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest request frame the core accepts.
pub const MAX_REQUEST_FRAME: usize = 64 * 1024;
/// Largest response frame the core sends.
pub const MAX_RESPONSE_FRAME: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub enum FrameError {
    /// The length header exceeds the limit (or does not fit in a `u32` when writing).
    TooLarge(usize),
    /// The stream ended inside a frame.
    Truncated,
    Io(std::io::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::TooLarge(n) => write!(f, "frame of {n} bytes is too large"),
            FrameError::Truncated => f.write_str("stream ended inside a frame"),
            FrameError::Io(e) => write!(f, "frame I/O error: {e}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<std::io::Error> for FrameError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            FrameError::Truncated
        } else {
            FrameError::Io(e)
        }
    }
}

/// Read one frame. Returns `None` on clean EOF at a frame boundary.
/// The length is checked against `max` before any buffer is allocated.
pub async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>, FrameError> {
    read_frame_within(r, max, None).await
}

/// Like [`read_frame`], but once the first byte has arrived the rest of the frame must
/// arrive within `rest`, or the read fails with `TimedOut`. Waiting for a frame to start
/// is never timed.
pub(crate) async fn read_frame_within<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
    rest: Option<Duration>,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0u8; 4];
    if r.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    let body = async {
        r.read_exact(&mut header[1..]).await?;
        let len = u32::from_be_bytes(header) as usize;
        if len > max {
            return Err(FrameError::TooLarge(len));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).await?;
        Ok(Some(buf))
    };
    match rest {
        Some(limit) => tokio::time::timeout(limit, body)
            .await
            .unwrap_or_else(|_| Err(timed_out())),
        None => body.await,
    }
}

pub(crate) fn timed_out() -> FrameError {
    FrameError::Io(std::io::ErrorKind::TimedOut.into())
}

/// Write one frame and flush it.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    payload: &[u8],
) -> Result<(), FrameError> {
    let len = u32::try_from(payload.len()).map_err(|_| FrameError::TooLarge(payload.len()))?;
    w.write_all(&len.to_be_bytes()).await?;
    w.write_all(payload).await?;
    w.flush().await?;
    Ok(())
}
