//! Bounded, in-memory readers for untrusted archives (zstd, gzip, tar).
//!
//! Every decoder sits behind a [`CapReader`], so a decompression bomb stops at the
//! caller's output cap. Nothing is ever written to disk.

use std::error::Error as StdError;
use std::io::{self, BufRead, Read};

use tar::EntryType;

/// Largest zstd window accepted (128 MiB): a frame asking for more is rejected before
/// the decoder allocates it.
pub const ZSTD_WINDOW_LOG_MAX: u32 = 27;

#[derive(Debug, Clone, thiserror::Error)]
pub enum ArchiveError {
    #[error("archive exceeds the size limit of {limit} bytes")]
    TooLarge { limit: u64 },
    #[error("archive has too many entries")]
    TooManyEntries,
    #[error("corrupt archive: {0}")]
    Corrupt(String),
}

/// Passes through at most `limit` bytes; one more is an `io::Error` wrapping
/// [`ArchiveError::TooLarge`] (see [`archive_error`]).
pub struct CapReader<R> {
    inner: R,
    limit: u64,
    count: u64,
}

impl<R> CapReader<R> {
    pub fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            count: 0,
        }
    }

    fn too_large(&self) -> io::Error {
        io::Error::other(ArchiveError::TooLarge { limit: self.limit })
    }

    fn remaining(&self) -> u64 {
        self.limit - self.count
    }
}

impl<R: Read> Read for CapReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Ask for one byte past the cap so an over-long stream is detected, not truncated.
        let want = buf.len().min(
            usize::try_from(self.remaining())
                .unwrap_or(usize::MAX)
                .saturating_add(1),
        );
        let n = self.inner.read(&mut buf[..want])?;
        if n as u64 > self.remaining() {
            return Err(self.too_large());
        }
        self.count += n as u64;
        Ok(n)
    }
}

impl<R: BufRead> BufRead for CapReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let (remaining, limit) = (self.remaining(), self.limit);
        let buf = self.inner.fill_buf()?;
        if buf.is_empty() {
            return Ok(buf);
        }
        if remaining == 0 {
            return Err(io::Error::other(ArchiveError::TooLarge { limit }));
        }
        let n = buf
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        Ok(&buf[..n])
    }

    fn consume(&mut self, amt: usize) {
        let amt = amt.min(usize::try_from(self.remaining()).unwrap_or(usize::MAX));
        self.count += amt as u64;
        self.inner.consume(amt);
    }
}

/// A zstd stream decoder capped at `max_out` decoded bytes and a
/// [`ZSTD_WINDOW_LOG_MAX`] window.
pub fn zstd_decoder<'a, R: BufRead + 'a>(
    r: R,
    max_out: u64,
) -> Result<CapReader<zstd::Decoder<'a, R>>, ArchiveError> {
    let corrupt = |e: io::Error| ArchiveError::Corrupt(e.to_string());
    let mut dec = zstd::Decoder::with_buffer(r).map_err(corrupt)?;
    dec.window_log_max(ZSTD_WINDOW_LOG_MAX).map_err(corrupt)?;
    Ok(CapReader::new(dec, max_out))
}

/// A gzip (single member) decoder capped at `max_out` decoded bytes.
pub fn gzip_decoder<R: Read>(r: R, max_out: u64) -> CapReader<flate2::read::GzDecoder<R>> {
    CapReader::new(flate2::read::GzDecoder::new(r), max_out)
}

/// The [`ArchiveError`] inside `e`, found through nested io errors and source chains
/// (tar wraps reader errors).
pub fn archive_error(e: &io::Error) -> Option<ArchiveError> {
    let mut cur: Option<&(dyn StdError + 'static)> = e.get_ref().map(|i| i as _);
    while let Some(err) = cur {
        if let Some(a) = err.downcast_ref::<ArchiveError>() {
            return Some(a.clone());
        }
        cur = match err.downcast_ref::<io::Error>() {
            Some(io) => io.get_ref().map(|i| i as _),
            None => err.source(),
        };
    }
    None
}

fn to_archive_error(e: io::Error) -> ArchiveError {
    archive_error(&e).unwrap_or_else(|| ArchiveError::Corrupt(e.to_string()))
}

#[derive(Debug, Clone, Copy)]
pub struct TarLimits {
    /// Every entry header the reader yields counts, selected or not.
    pub max_entries: usize,
    /// A selected file larger than this is skipped, not an error.
    pub max_file_bytes: u64,
    /// Reading stops once this many files are selected.
    pub max_selected: usize,
    /// Selected bytes past this are [`ArchiveError::TooLarge`].
    pub max_total_bytes: u64,
}

/// Relative, with no `..` or empty component.
fn safe_name(name: &str) -> bool {
    !name.starts_with('/') && name.split('/').all(|c| !c.is_empty() && c != "..")
}

/// Regular files whose names pass `select`, read into memory as `(name, bytes)`.
/// Links, directories and unsafe names are skipped. `r` must be a capped stream (e.g. from
/// `gzip_decoder`): tar buffers PAX/GNU long-name payloads, and those headers do not count
/// toward `max_entries`.
pub fn read_selected_tar_entries<R: Read>(
    r: R,
    select: &dyn Fn(&str) -> bool,
    limits: &TarLimits,
) -> Result<Vec<(String, Vec<u8>)>, ArchiveError> {
    let mut archive = tar::Archive::new(r);
    let mut out = Vec::new();
    let mut total = 0u64;
    for (i, entry) in archive.entries().map_err(to_archive_error)?.enumerate() {
        if i >= limits.max_entries {
            return Err(ArchiveError::TooManyEntries);
        }
        let entry = entry.map_err(to_archive_error)?;
        if !matches!(
            entry.header().entry_type(),
            EntryType::Regular | EntryType::Continuous
        ) || entry.size() > limits.max_file_bytes
        {
            continue;
        }
        let Ok(name) = String::from_utf8(entry.path_bytes().into_owned()) else {
            continue;
        };
        if !safe_name(&name) || !select(&name) {
            continue;
        }
        if out.len() >= limits.max_selected {
            break;
        }
        let mut data = Vec::new();
        entry
            .take(limits.max_file_bytes + 1)
            .read_to_end(&mut data)
            .map_err(to_archive_error)?;
        if data.len() as u64 > limits.max_file_bytes {
            continue;
        }
        total += data.len() as u64;
        if total > limits.max_total_bytes {
            return Err(ArchiveError::TooLarge {
                limit: limits.max_total_bytes,
            });
        }
        out.push((name, data));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::time::{Duration, Instant};

    use tar::{Builder, EntryType, Header};

    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn limits() -> TarLimits {
        TarLimits {
            max_entries: 20,
            max_file_bytes: 2 * MIB,
            max_selected: 200,
            max_total_bytes: 64 * MIB,
        }
    }

    fn md(name: &str) -> bool {
        name.ends_with(".md")
    }

    fn file_header(size: u64) -> Header {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_size(size);
        h.set_mode(0o644);
        h
    }

    fn add_file(b: &mut Builder<Vec<u8>>, name: &str, data: &[u8]) {
        let mut h = file_header(data.len() as u64);
        b.append_data(&mut h, name, data).expect("append");
    }

    /// An entry whose name bytes go into the header verbatim (`set_path` refuses `..`).
    fn add_raw_name(b: &mut Builder<Vec<u8>>, name: &[u8], data: &[u8]) {
        let mut h = file_header(data.len() as u64);
        h.as_old_mut().name[..name.len()].copy_from_slice(name);
        h.set_cksum();
        b.append(&h, data).expect("append");
    }

    fn tar_of(build: impl FnOnce(&mut Builder<Vec<u8>>)) -> Vec<u8> {
        let mut b = Builder::new(Vec::new());
        build(&mut b);
        b.into_inner().expect("tar")
    }

    fn names(entries: &[(String, Vec<u8>)]) -> Vec<&str> {
        entries.iter().map(|(n, _)| n.as_str()).collect()
    }

    #[test]
    fn cap_reader_errors_past_limit() {
        let mut out = Vec::new();
        let err = CapReader::new(&[7u8; 11][..], 10)
            .read_to_end(&mut out)
            .unwrap_err();
        assert!(
            matches!(
                archive_error(&err),
                Some(ArchiveError::TooLarge { limit: 10 })
            ),
            "{err:?}"
        );

        let mut out = Vec::new();
        CapReader::new(&[7u8; 10][..], 10)
            .read_to_end(&mut out)
            .expect("exactly at limit");
        assert_eq!(out.len(), 10);

        // BufRead path enforces the same cap.
        let mut r = CapReader::new(&[7u8; 11][..], 10);
        let mut line = Vec::new();
        let err = io::BufRead::read_until(&mut r, b'\n', &mut line).unwrap_err();
        assert!(matches!(
            archive_error(&err),
            Some(ArchiveError::TooLarge { limit: 10 })
        ));
    }

    #[test]
    fn zstd_bomb_is_capped() {
        let bomb = zstd::encode_all(io::repeat(0).take(200 * MIB), 3).expect("encode");
        let start = Instant::now();
        let mut out = Vec::new();
        let err = zstd_decoder(&bomb[..], MIB)
            .expect("decoder")
            .read_to_end(&mut out)
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(
            matches!(archive_error(&err), Some(ArchiveError::TooLarge { limit }) if limit == MIB),
            "{err:?}"
        );
        assert!(out.len() as u64 <= MIB);
    }

    #[test]
    fn zstd_large_window_rejected() {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).expect("encoder");
        enc.window_log(30).expect("window_log");
        enc.long_distance_matching(true).expect("ldm");
        enc.write_all(&[42u8; 64 * 1024]).expect("write");
        let frame = enc.finish().expect("finish");
        // Frame header: magic(4), descriptor; no single-segment flag means a window byte
        // follows, whose top 5 bits are windowLog - 10. Proves the input demands 1 GiB.
        assert_eq!(frame[4] & 0x20, 0, "frame must not be single-segment");
        assert_eq!(10 + u32::from(frame[5] >> 3), 30);

        let mut out = Vec::new();
        let res = zstd_decoder(&frame[..], 64 * MIB).and_then(|mut d| {
            d.read_to_end(&mut out)
                .map_err(|e| ArchiveError::Corrupt(e.to_string()))
        });
        assert!(res.is_err(), "decoded {} bytes", out.len());
    }

    #[test]
    fn gzip_decoder_is_capped() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&[0u8; 4096]).expect("write");
        let data = gz.finish().expect("finish");
        let mut out = Vec::new();
        let err = gzip_decoder(&data[..], 1000)
            .read_to_end(&mut out)
            .unwrap_err();
        assert!(matches!(
            archive_error(&err),
            Some(ArchiveError::TooLarge { limit: 1000 })
        ));
    }

    #[test]
    fn tar_returns_only_selected_regular_files() {
        let data = tar_of(|b| {
            add_file(b, "package/README.md", b"# hi");
            add_file(b, "package/index.js", b"js");
            add_file(b, "package/docs/guide.md", b"guide");
            let mut dir = Header::new_gnu();
            dir.set_entry_type(EntryType::Directory);
            dir.set_size(0);
            b.append_data(&mut dir, "package/dir.md/", &[][..])
                .expect("dir");
        });
        let got = read_selected_tar_entries(&data[..], &md, &limits()).expect("read");
        assert_eq!(names(&got), ["package/README.md", "package/docs/guide.md"]);
        assert_eq!(got[0].1, b"# hi");
        assert_eq!(got[1].1, b"guide");
    }

    #[test]
    fn tar_skips_symlinks_hardlinks_and_parent_paths() {
        let data = tar_of(|b| {
            let mut sym = Header::new_gnu();
            sym.set_entry_type(EntryType::Symlink);
            sym.set_size(0);
            b.append_link(&mut sym, "README.md", "/etc/passwd")
                .expect("symlink");
            let mut hard = Header::new_gnu();
            hard.set_entry_type(EntryType::Link);
            hard.set_size(0);
            b.append_link(&mut hard, "HARD.md", "/etc/passwd")
                .expect("hardlink");
            add_raw_name(b, b"../x.md", b"up");
            add_raw_name(b, b"a/../../y.md", b"up");
            add_raw_name(b, b"/x.md", b"abs");
            add_raw_name(b, b"a//z.md", b"empty component");
        });
        let got = read_selected_tar_entries(&data[..], &md, &limits()).expect("read");
        assert!(got.is_empty(), "{:?}", names(&got));
    }

    #[test]
    fn tar_oversize_selected_file_is_skipped() {
        let big = vec![b'x'; 3 * MIB as usize];
        let data = tar_of(|b| {
            add_file(b, "package/README.md", &big);
            add_file(b, "package/small.md", b"ok");
        });
        let got = read_selected_tar_entries(&data[..], &md, &limits()).expect("read");
        assert_eq!(names(&got), ["package/small.md"]);
    }

    #[test]
    fn tar_entry_count_and_total_limits() {
        let data = tar_of(|b| {
            for i in 0..21 {
                add_file(b, &format!("f{i}.txt"), b"x");
            }
        });
        let err = read_selected_tar_entries(&data[..], &md, &limits()).unwrap_err();
        assert!(matches!(err, ArchiveError::TooManyEntries), "{err:?}");

        let data = tar_of(|b| {
            add_file(b, "a.md", &[b'a'; 600]);
            add_file(b, "b.md", &[b'b'; 600]);
        });
        let tight = TarLimits {
            max_total_bytes: 1000,
            ..limits()
        };
        let err = read_selected_tar_entries(&data[..], &md, &tight).unwrap_err();
        assert!(
            matches!(err, ArchiveError::TooLarge { limit: 1000 }),
            "{err:?}"
        );
    }

    #[test]
    fn tar_stops_at_max_selected() {
        let data = tar_of(|b| {
            for i in 0..5 {
                add_file(b, &format!("{i}.md"), b"x");
            }
        });
        let few = TarLimits {
            max_selected: 2,
            ..limits()
        };
        let got = read_selected_tar_entries(&data[..], &md, &few).expect("read");
        assert_eq!(names(&got), ["0.md", "1.md"]);
    }

    #[test]
    fn tar_cap_error_surfaces_as_too_large() {
        let data = tar_of(|b| add_file(b, "a.md", &[b'a'; 4096]));
        let err =
            read_selected_tar_entries(CapReader::new(&data[..], 1024), &md, &limits()).unwrap_err();
        assert!(
            matches!(err, ArchiveError::TooLarge { limit: 1024 }),
            "{err:?}"
        );
    }

    #[test]
    fn garbage_tar_is_corrupt_not_panic() {
        let junk = vec![0xAB; 1024];
        let err = read_selected_tar_entries(&junk[..], &md, &limits()).unwrap_err();
        assert!(matches!(err, ArchiveError::Corrupt(_)), "{err:?}");
    }
}
