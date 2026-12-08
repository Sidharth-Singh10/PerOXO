//! File and filesystem measurements used by the policy and the benchmark.
//!
//! Policy decisions use the fallible `try_*` helpers. A stat failure is *not*
//! zero bytes: it is an unknown state and must fail closed on the admission
//! path. The infallible wrappers remain for diagnostics and benchmark output.

use std::ffi::CString;
use std::path::{Path, PathBuf};

pub fn main_db_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

pub fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut path = db_path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// Size of a file, treating a missing sidecar as zero.
pub fn try_file_size(path: &Path) -> std::io::Result<u64> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// Size of a required file. A missing main database is a hard error, never
/// zero bytes.
pub fn try_required_file_size(path: &Path) -> std::io::Result<u64> {
    std::fs::metadata(path).map(|metadata| metadata.len())
}

/// Infallible diagnostic size; do not use for policy decisions.
pub fn file_size(path: &Path) -> u64 {
    try_file_size(path).unwrap_or(0)
}

pub fn total_storage_bytes(db_path: &Path) -> u64 {
    file_size(db_path)
        .saturating_add(file_size(&sidecar_path(db_path, "-wal")))
        .saturating_add(file_size(&sidecar_path(db_path, "-shm")))
}

pub fn try_total_storage_bytes(db_path: &Path) -> std::io::Result<u64> {
    Ok(try_file_size(db_path)?
        .saturating_add(try_file_size(&sidecar_path(db_path, "-wal"))?)
        .saturating_add(try_file_size(&sidecar_path(db_path, "-shm"))?))
}

/// Free bytes available to an unprivileged process on the filesystem holding
/// `path`'s parent directory.
///
/// A failure is returned, never converted to zero.
pub fn free_disk_bytes(path: &Path) -> std::io::Result<u64> {
    let directory = path.parent().unwrap_or(Path::new("."));
    let user_path = CString::new(directory.as_os_str().to_string_lossy().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: statvfs writes a fully initialised struct when it returns 0 and
    // the path is a valid NUL-terminated C string owned by this function.
    unsafe {
        let mut stats: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(user_path.as_ptr(), &mut stats) == 0 {
            Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

pub fn ensure_parent(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}
