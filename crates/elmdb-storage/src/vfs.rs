use std::path::Path;

use crate::error::StorageError;

/// Synchronizes directory metadata to stable storage after atomic file/directory publication.
pub fn sync_dir(dir: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        let handle = std::fs::File::open(dir)?;
        handle.sync_all()?;
    }
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        // `FILE_FLAG_BACKUP_SEMANTICS` (0x0200_0000) opens a directory handle on Windows so we
        // can invoke `FlushFileBuffers` (`File::sync_all`). NTFS rejects directory
        // `FlushFileBuffers` with `ERROR_ACCESS_DENIED` / `ERROR_INVALID_FUNCTION` /
        // `ERROR_NOT_SUPPORTED` on non-elevated handles or non-supporting filesystems; tolerate
        // those specific OS error codes while still propagating genuine I/O errors.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const ERROR_INVALID_FUNCTION: i32 = 1;
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_NOT_SUPPORTED: i32 = 50;
        match OpenOptions::new().read(true).write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir) {
            Ok(handle) => match handle.sync_all() {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED | ERROR_NOT_SUPPORTED)
                    ) => {}
                Err(e) => return Err(e.into()),
            },
            Err(e) if matches!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(miri))]
    #[test]
    fn sync_dir_succeeds_on_existing_directory_and_errors_on_missing() {
        let dir = tempfile::tempdir().unwrap();
        sync_dir(dir.path()).unwrap();
        let missing = dir.path().join("does-not-exist");
        assert!(sync_dir(&missing).is_err());
    }
}
