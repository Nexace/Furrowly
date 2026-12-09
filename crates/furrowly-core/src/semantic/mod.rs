//! Semantic (vector) search: int8 passage vectors and a brute-force scan.

pub mod codec;
pub mod embed;
pub mod similar;

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

/// `<data_dir>/vectors.lock`: held while a process embeds the backlog, so `furrowly vectors
/// build`, `vectors clear` and the core's background ticks never run at the same time.
pub const VECTORS_LOCK: &str = "vectors.lock";

/// Takes the vectors lock without waiting. `Ok(None)` when another holder has it; dropping the
/// file releases it (an OS advisory lock, so a crashed holder frees it too).
pub fn try_vectors_lock(data_dir: &Path) -> io::Result<Option<File>> {
    std::fs::create_dir_all(data_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join(VECTORS_LOCK))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_lock_is_exclusive_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let held = try_vectors_lock(dir.path()).unwrap().unwrap();
        assert!(try_vectors_lock(dir.path()).unwrap().is_none());
        drop(held);
        assert!(try_vectors_lock(dir.path()).unwrap().is_some());
    }
}
