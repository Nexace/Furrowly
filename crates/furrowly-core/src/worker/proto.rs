//! Length-prefixed frames between the parent and a worker child.
//!
//! A message is `u32 LE header length | header | u32 LE payload length | payload`.
//! Lengths above [`MAX_FRAME`] are refused before any buffer is allocated, and a
//! frame's buffer grows only as bytes actually arrive.

use std::io::{self, Read, Write};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest header or payload accepted in one frame.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

fn too_large(len: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("frame of {len} bytes exceeds {MAX_FRAME}"),
    )
}

/// Length prefix for `part`, refusing parts that the reader would reject.
fn prefix(part: &[u8]) -> io::Result<[u8; 4]> {
    if part.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame of {} bytes exceeds {MAX_FRAME}", part.len()),
        ));
    }
    // MAX_FRAME < u32::MAX, so this cannot truncate.
    Ok((part.len() as u32).to_le_bytes())
}

fn check_len(bytes: [u8; 4]) -> io::Result<usize> {
    let len = u32::from_le_bytes(bytes) as usize;
    if len > MAX_FRAME {
        return Err(too_large(len));
    }
    Ok(len)
}

fn check_complete(buf: &[u8], len: usize) -> io::Result<()> {
    if buf.len() == len {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated frame",
        ))
    }
}

/// Write one message (header and payload frames).
pub fn write_msg(w: &mut impl Write, header: &[u8], payload: &[u8]) -> io::Result<()> {
    let (h, p) = (prefix(header)?, prefix(payload)?);
    w.write_all(&h)?;
    w.write_all(header)?;
    w.write_all(&p)?;
    w.write_all(payload)
}

/// Read one message. `None` on clean EOF before a message starts.
pub fn read_msg(r: &mut impl Read) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut first = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut first[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated frame",
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let header = read_part(r, check_len(first)?)?;
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let payload = read_part(r, check_len(len)?)?;
    Ok(Some((header, payload)))
}

fn read_part(r: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    r.take(len as u64).read_to_end(&mut buf)?;
    check_complete(&buf, len)?;
    Ok(buf)
}

/// Async [`write_msg`].
pub async fn write_msg_async(
    w: &mut (impl AsyncWrite + Unpin),
    header: &[u8],
    payload: &[u8],
) -> io::Result<()> {
    let (h, p) = (prefix(header)?, prefix(payload)?);
    w.write_all(&h).await?;
    w.write_all(header).await?;
    w.write_all(&p).await?;
    w.write_all(payload).await?;
    w.flush().await
}

/// Async [`read_msg`].
pub async fn read_msg_async(
    r: &mut (impl AsyncRead + Unpin),
) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut first = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut first[got..]).await? {
            0 if got == 0 => return Ok(None),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated frame",
                ));
            }
            n => got += n,
        }
    }
    let header = read_part_async(r, check_len(first)?).await?;
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let payload = read_part_async(r, check_len(len)?).await?;
    Ok(Some((header, payload)))
}

async fn read_part_async(r: &mut (impl AsyncRead + Unpin), len: usize) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    r.take(len as u64).read_to_end(&mut buf).await?;
    check_complete(&buf, len)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oversized_prefix() -> Vec<u8> {
        ((MAX_FRAME + 1) as u32).to_le_bytes().to_vec()
    }

    #[tokio::test]
    async fn frame_roundtrip_and_oversize_refused() {
        // Sync roundtrip, two messages then clean EOF.
        let mut buf = Vec::new();
        write_msg(&mut buf, b"{\"kind\":\"html\"}", b"<p>hi</p>").unwrap();
        write_msg(&mut buf, b"", b"").unwrap();
        let mut r = buf.as_slice();
        assert_eq!(
            read_msg(&mut r).unwrap(),
            Some((b"{\"kind\":\"html\"}".to_vec(), b"<p>hi</p>".to_vec()))
        );
        assert_eq!(read_msg(&mut r).unwrap(), Some((Vec::new(), Vec::new())));
        assert_eq!(read_msg(&mut r).unwrap(), None);

        // Async reads what sync wrote, and vice versa.
        let mut r = buf.as_slice();
        assert_eq!(
            read_msg_async(&mut r).await.unwrap().unwrap().1,
            b"<p>hi</p>"
        );
        let mut abuf = Vec::new();
        write_msg_async(&mut abuf, b"h", b"p").await.unwrap();
        assert_eq!(
            read_msg(&mut abuf.as_slice()).unwrap(),
            Some((b"h".to_vec(), b"p".to_vec()))
        );

        // Oversized lengths are InvalidData, header or payload, sync or async.
        let mut payload_too_big = 1u32.to_le_bytes().to_vec();
        payload_too_big.push(b'x');
        payload_too_big.extend(oversized_prefix());
        for bytes in [oversized_prefix(), payload_too_big] {
            let e = read_msg(&mut bytes.as_slice()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            let e = read_msg_async(&mut bytes.as_slice()).await.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        }

        // Truncated frames are errors, not clean EOF.
        let mut cut = buf.clone();
        cut.truncate(6);
        assert_eq!(
            read_msg(&mut cut.as_slice()).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            read_msg_async(&mut cut.as_slice())
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(read_msg(&mut [1u8, 0].as_slice()).is_err());

        // Writers refuse what readers would refuse, before writing anything.
        let big = vec![0u8; MAX_FRAME + 1];
        let mut out = Vec::new();
        assert_eq!(
            write_msg(&mut out, b"", &big).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(write_msg_async(&mut out, &big, b"").await.is_err());
        assert!(out.is_empty());
    }
}
