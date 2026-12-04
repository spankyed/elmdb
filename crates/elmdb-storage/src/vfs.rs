use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::OnceLock;

use crate::error::StorageError;

/// Opaque 128-bit identifier for the current OS boot session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BootId(pub [u8; 16]);

/// RAII guard holding an exclusive OS advisory file lock (or a no-op guard in simulation).
#[derive(Debug)]
pub struct VfsLockGuard(Option<File>);

impl VfsLockGuard {
    pub fn noop() -> Self {
        Self(None)
    }

    pub fn from_locked_file(file: File) -> Self {
        Self(Some(file))
    }
}

impl Drop for VfsLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            let _ = file.unlock();
        }
    }
}

/// Filesystem seam for sidecar durability records, atomic staging, and crash simulation.
pub trait Vfs: Send + Sync {
    fn read_file(&self, path: &Path) -> Result<Vec<u8>, StorageError>;
    fn read_at(&self, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>, StorageError>;
    fn write_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError>;
    fn write_all(&self, path: &Path, data: &[u8]) -> Result<(), StorageError>;
    fn sync_file(&self, path: &Path) -> Result<(), StorageError>;
    fn sync_dir(&self, dir: &Path) -> Result<(), StorageError>;
    fn file_len(&self, path: &Path) -> Result<u64, StorageError>;
    fn exists(&self, path: &Path) -> bool;
    fn remove_file(&self, path: &Path) -> Result<(), StorageError>;
    fn rename(&self, from: &Path, to: &Path) -> Result<(), StorageError>;
    fn boot_id(&self) -> BootId;
    /// Acquires an exclusive advisory OS file lock on `path` (creating it if needed) to serialize
    /// cross-process durability sidecar updates. Simulation backends return `VfsLockGuard::noop()`.
    fn lock_file(&self, _path: &Path) -> Result<VfsLockGuard, StorageError> {
        Ok(VfsLockGuard::noop())
    }
    /// Acquires a shared advisory OS file lock on `path` ONLY if `path` already exists; never creates
    /// the file. Used by read-only opens so inspecting a directory never mutates filesystem state.
    fn lock_file_shared_if_exists(&self, _path: &Path) -> Result<Option<VfsLockGuard>, StorageError> {
        Ok(None)
    }
}

/// Production filesystem implementation backed by `std::fs`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsVfs {
    boot_id_override: Option<BootId>,
}

impl OsVfs {
    pub fn new() -> Self {
        Self { boot_id_override: None }
    }

    /// Constructs an `OsVfs` with a platform-supplied OS `BootId` (e.g. from `elmdb_lmdb::platform_boot_id()`).
    pub fn with_boot_id(boot_id: BootId) -> Self {
        Self { boot_id_override: Some(boot_id) }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn parse_uuid_boot_id(text: &str) -> Option<BootId> {
        let hex: String = text.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() != 32 {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        Some(BootId(out))
    }

    fn detect_boot_id() -> BootId {
        static CACHED: OnceLock<BootId> = OnceLock::new();
        *CACHED.get_or_init(|| {
            // Linux exposes a kernel-generated UUID per boot at /proc/sys/kernel/random/boot_id.
            #[cfg(target_os = "linux")]
            if let Ok(text) = fs::read_to_string("/proc/sys/kernel/random/boot_id")
                && let Some(id) = Self::parse_uuid_boot_id(&text)
            {
                return id;
            }
            // macOS exposes a kernel-generated UUID per boot via `kern.bootsessionuuid`.
            #[cfg(target_os = "macos")]
            if let Ok(output) =
                std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.bootsessionuuid"]).output()
                && output.status.success()
                && let Ok(text) = std::str::from_utf8(&output.stdout)
                && let Some(id) = Self::parse_uuid_boot_id(text)
            {
                return id;
            }
            let mut out = [0u8; 16];
            if getrandom::fill(&mut out).is_err() {
                let pid = std::process::id().to_le_bytes();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .to_le_bytes();
                out[0..4].copy_from_slice(&pid);
                out[4..16].copy_from_slice(&now[0..12]);
            }
            BootId(out)
        })
    }
}

impl Vfs for OsVfs {
    fn read_file(&self, path: &Path) -> Result<Vec<u8>, StorageError> {
        Ok(fs::read(path)?)
    }

    fn read_at(&self, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>, StorageError> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; len];
        let mut read = 0;
        while read < len {
            let n = file.read(&mut buf[read..])?;
            if n == 0 {
                buf.truncate(read);
                break;
            }
            read += n;
        }
        Ok(buf)
    }

    fn write_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        let mut file = OpenOptions::new().create(true).truncate(false).write(true).read(true).open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(data)?;
        Ok(())
    }

    fn write_all(&self, path: &Path, data: &[u8]) -> Result<(), StorageError> {
        let mut file = OpenOptions::new().create(true).truncate(true).write(true).open(path)?;
        file.write_all(data)?;
        Ok(())
    }

    fn sync_file(&self, path: &Path) -> Result<(), StorageError> {
        let file = OpenOptions::new().write(true).read(true).open(path)?;
        file.sync_all()?;
        Ok(())
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), StorageError> {
        #[cfg(unix)]
        {
            let handle = File::open(dir)?;
            handle.sync_all()?;
        }
        #[cfg(windows)]
        {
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

    fn file_len(&self, path: &Path) -> Result<u64, StorageError> {
        Ok(fs::metadata(path)?.len())
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn remove_file(&self, path: &Path) -> Result<(), StorageError> {
        Ok(fs::remove_file(path)?)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), StorageError> {
        Ok(fs::rename(from, to)?)
    }

    fn boot_id(&self) -> BootId {
        self.boot_id_override.unwrap_or_else(Self::detect_boot_id)
    }

    fn lock_file(&self, path: &Path) -> Result<VfsLockGuard, StorageError> {
        let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        file.lock()?;
        Ok(VfsLockGuard::from_locked_file(file))
    }

    fn lock_file_shared_if_exists(&self, path: &Path) -> Result<Option<VfsLockGuard>, StorageError> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        file.lock_shared()?;
        Ok(Some(VfsLockGuard::from_locked_file(file)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(miri))]
    #[test]
    fn os_vfs_lock_file_shared_if_exists_never_creates_and_blocks_exclusive_lock() {
        let base = std::env::temp_dir().join(format!("elmdb_vfs_lock_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let vfs = OsVfs::new();

        // Missing file -> Ok(None) and file is NOT created.
        let missing = base.join("synced.v2.lock");
        assert!(vfs.lock_file_shared_if_exists(&missing).unwrap().is_none());
        assert!(!missing.exists());

        // Existing file -> Ok(Some(guard)) holding a real OS shared lock (blocks exclusive try_lock).
        fs::write(&missing, b"").unwrap();
        let guard = vfs.lock_file_shared_if_exists(&missing).unwrap().expect("shared lock guard");
        let probe = OpenOptions::new().read(true).write(true).open(&missing).unwrap();
        assert!(probe.try_lock().is_err(), "shared lock must block concurrent exclusive lock");
        drop(guard);
        probe.try_lock().expect("exclusive lock must succeed after shared guard drops");
        probe.unlock().unwrap();

        // Non-NotFound error (traversing a regular file as a directory -> ENOTDIR on Unix) propagates as Err(Io).
        #[cfg(unix)]
        {
            let bad_path = missing.join("child");
            assert!(matches!(vfs.lock_file_shared_if_exists(&bad_path), Err(StorageError::Io(_))));
        }

        // `sync_dir` succeeds on existing directory and fails on a missing directory (kills `sync_dir -> Ok(())`).
        vfs.sync_dir(&base).unwrap();
        assert!(vfs.sync_dir(&base.join("does-not-exist")).is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
