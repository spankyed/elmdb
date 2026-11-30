//! Platform-specific OS filesystem syscalls isolated inside `elmdb-lmdb` so higher crates
//! remain `#![forbid(unsafe_code)]`.

use std::io;
use std::path::Path;

/// Atomically exchanges two existing directory entries `a` and `b` in a single kernel syscall.
///
/// - macOS: `renamex_np(a, b, RENAME_SWAP)`
/// - Linux: `renameat2(AT_FDCWD, a, AT_FDCWD, b, RENAME_EXCHANGE)`
/// - Other OSes (including Windows, where `ReplaceFileW` does not support directories):
///   returns `io::ErrorKind::Unsupported`.
pub fn swap_dirs_atomic(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let ca = CString::new(a.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;
        let cb = CString::new(b.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;
        // SAFETY: `ca` and `cb` are valid NUL-terminated C strings alive for the syscall duration.
        let rc = unsafe { libc::renamex_np(ca.as_ptr(), cb.as_ptr(), libc::RENAME_SWAP) };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const RENAME_EXCHANGE: libc::c_uint = 2;
        let ca = CString::new(a.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;
        let cb = CString::new(b.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;
        // SAFETY: `ca` and `cb` are valid NUL-terminated C strings; `SYS_renameat2` takes 5 arguments.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                ca.as_ptr(),
                libc::AT_FDCWD,
                cb.as_ptr(),
                RENAME_EXCHANGE,
            )
        };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (a, b);
        Err(io::Error::new(io::ErrorKind::Unsupported, "atomic directory swap is not supported on this platform"))
    }
}

#[cfg(test)]
mod tests {
    use super::swap_dirs_atomic;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn swap_dirs_atomic_exchanges_two_populated_directories() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("tag.txt"), b"from-a").unwrap();
        fs::write(b.join("tag.txt"), b"from-b").unwrap();

        swap_dirs_atomic(&a, &b).unwrap();

        assert_eq!(fs::read(a.join("tag.txt")).unwrap(), b"from-b");
        assert_eq!(fs::read(b.join("tag.txt")).unwrap(), b"from-a");
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn swap_dirs_atomic_returns_unsupported_on_other_platforms() {
        let dir = tempfile::tempdir().unwrap();
        let err = swap_dirs_atomic(&dir.path().join("a"), &dir.path().join("b")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }
}
