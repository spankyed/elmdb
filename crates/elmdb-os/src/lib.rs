//! Platform-specific OS syscalls isolated in a tiny leaf crate so all higher `elmdb`
//! crates remain `#![forbid(unsafe_code)]`.

use std::io;
use std::path::Path;
use std::sync::OnceLock;

use elmdb_storage::BootId;
#[cfg(any(target_os = "macos", windows))]
use sha2::{Digest, Sha256};

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn path_to_cstring(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))
}

/// Atomically exchanges two existing directory entries `a` and `b` in a single kernel syscall.
///
/// - macOS: `renamex_np(a, b, RENAME_SWAP)`
/// - Linux: `renameat2(AT_FDCWD, a, AT_FDCWD, b, RENAME_EXCHANGE)`
/// - Other OSes (including Windows, where `ReplaceFileW` does not support directories):
///   returns `io::ErrorKind::Unsupported`.
pub fn swap_dirs_atomic(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let ca = path_to_cstring(a)?;
        let cb = path_to_cstring(b)?;
        // SAFETY: `ca` and `cb` are valid NUL-terminated C strings alive for the syscall duration.
        let rc = unsafe { libc::renamex_np(ca.as_ptr(), cb.as_ptr(), libc::RENAME_SWAP) };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    #[cfg(target_os = "linux")]
    {
        const RENAME_EXCHANGE: libc::c_long = 2;
        let ca = path_to_cstring(a)?;
        let cb = path_to_cstring(b)?;
        // SAFETY: `ca` and `cb` are valid NUL-terminated C strings; `SYS_renameat2` takes 5 arguments.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD as libc::c_long,
                ca.as_ptr(),
                libc::AT_FDCWD as libc::c_long,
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

/// Returns the kernel-stable 128-bit OS boot session identifier on Linux, macOS, and Windows.
///
/// - Linux: `/proc/sys/kernel/random/boot_id`
/// - macOS: `sysctlbyname("kern.bootsessionuuid")` (fallback `KERN_BOOTTIME`)
/// - Windows: `NtQuerySystemInformation(SystemTimeOfDayInformation).BootTime` hashed with domain separator
pub fn platform_boot_id() -> BootId {
    static CACHED: OnceLock<BootId> = OnceLock::new();
    *CACHED.get_or_init(|| {
        #[cfg(target_os = "linux")]
        if let Ok(text) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            && let Some(id) = parse_uuid_boot_id(&text)
        {
            return id;
        }

        #[cfg(target_os = "macos")]
        if let Some(id) = macos_boot_id() {
            return id;
        }

        #[cfg(windows)]
        if let Some(id) = windows_boot_id() {
            return id;
        }

        elmdb_storage::Vfs::boot_id(&elmdb_storage::OsVfs::new())
    })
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
    if out == [0u8; 16] {
        return None;
    }
    Some(BootId(out))
}

#[cfg(target_os = "macos")]
fn parse_sysctl_uuid_buf(rc: libc::c_int, buf: &[u8], len: usize) -> Option<BootId> {
    if rc != 0 || len == 0 {
        return None;
    }
    let slice = &buf[..len.min(buf.len())];
    let text = std::str::from_utf8(slice).ok()?;
    parse_uuid_boot_id(text.trim_end_matches('\0'))
}

#[cfg(target_os = "macos")]
fn hash_macos_boottime(
    rc: libc::c_int,
    tv_len: usize,
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
) -> Option<BootId> {
    if rc != 0 || tv_len != std::mem::size_of::<libc::timeval>() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"elmdb-macos-boottime-v2");
    h.update(tv_sec.to_le_bytes());
    h.update(tv_usec.to_le_bytes());
    let digest = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    Some(BootId(out))
}

#[cfg(target_os = "macos")]
fn macos_boottime_fallback() -> Option<BootId> {
    let mut tv = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut tv_len = std::mem::size_of::<libc::timeval>();
    // SAFETY: `kern.boottime` populates a `libc::timeval` of size `tv_len`.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut tv).cast::<libc::c_void>(),
            &mut tv_len,
            std::ptr::null_mut(),
            0,
        )
    };
    hash_macos_boottime(rc, tv_len, tv.tv_sec, tv.tv_usec)
}

#[cfg(target_os = "macos")]
fn macos_boot_id() -> Option<BootId> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `kern.bootsessionuuid` is a valid NUL-terminated sysctl name and `buf` is writable for `len` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    parse_sysctl_uuid_buf(rc, &buf, len).or_else(macos_boottime_fallback)
}

#[cfg(windows)]
fn is_valid_timeofday_query(status: i32, ret_len: u32, expected: usize) -> bool {
    status >= 0 && (ret_len as usize) >= expected
}

#[cfg(windows)]
fn windows_boot_id() -> Option<BootId> {
    #[repr(C)]
    #[allow(dead_code)]
    struct SystemTimeOfDayInformation {
        boot_time: i64,
        current_time: i64,
        time_zone_bias: i64,
        time_zone_id: u32,
        reserved: u32,
        boot_time_bias: u64,
        sleep_time_bias: u64,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut std::ffi::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<SystemTimeOfDayInformation>::zeroed();
    let mut ret_len: u32 = 0;
    const SYSTEM_TIMEOFDAY_INFORMATION_CLASS: u32 = 3;
    // SAFETY: `info` is a valid 48-byte buffer matching `SYSTEM_TIMEOFDAY_INFORMATION`.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_TIMEOFDAY_INFORMATION_CLASS,
            info.as_mut_ptr().cast::<std::ffi::c_void>(),
            std::mem::size_of::<SystemTimeOfDayInformation>() as u32,
            &mut ret_len,
        )
    };
    if is_valid_timeofday_query(status, ret_len, std::mem::size_of::<SystemTimeOfDayInformation>()) {
        // SAFETY: `info` was zero-initialized and `NtQuerySystemInformation` succeeded with
        // `NT_SUCCESS(status)` and `ret_len >= size_of::<SystemTimeOfDayInformation>()`.
        let info = unsafe { info.assume_init() };
        let mut h = Sha256::new();
        h.update(b"elmdb-win-boottime-v2");
        // Subtracting `boot_time_bias` keeps the boot anchor invariant across sleep/resume & clock adjustments.
        let stable_boot = info.boot_time.wrapping_sub(info.boot_time_bias as i64);
        h.update(stable_boot.to_le_bytes());
        let digest = h.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&digest[..16]);
        return Some(BootId(out));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn swap_dirs_atomic_exchanges_and_validates_paths() {
        use std::ffi::OsStr;
        use std::fs;
        use std::os::unix::ffi::OsStrExt;
        use std::path::PathBuf;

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

        // Non-UTF8 Unix paths must pass through OsStrExt without error.
        let raw_path = PathBuf::from(OsStr::from_bytes(b"/tmp/elmdb-\xff-dir"));
        assert!(path_to_cstring(&raw_path).is_ok());

        // Interior NUL bytes in either argument are rejected with InvalidInput.
        let nul_path = PathBuf::from(OsStr::from_bytes(b"bad\0path"));
        assert_eq!(swap_dirs_atomic(&nul_path, &b).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(swap_dirs_atomic(&a, &nul_path).unwrap_err().kind(), io::ErrorKind::InvalidInput);

        // Missing directory surfaces OS NotFound error.
        let missing = dir.path().join("does-not-exist");
        assert_eq!(swap_dirs_atomic(&a, &missing).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn swap_dirs_atomic_returns_unsupported_on_other_platforms() {
        let dir = tempfile::tempdir().unwrap();
        let err = swap_dirs_atomic(&dir.path().join("a"), &dir.path().join("b")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    #[test]
    fn platform_boot_id_is_non_zero_and_stable() {
        let b1 = platform_boot_id();
        let b2 = platform_boot_id();
        assert_eq!(b1, b2);
        assert_ne!(b1, BootId([0; 16]));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn parse_uuid_boot_id_parses_valid_and_rejects_invalid() {
        let parsed = parse_uuid_boot_id("00112233-4455-6677-8899-aabbccddeeff\n").unwrap();
        assert_eq!(
            parsed,
            BootId([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])
        );
        assert!(parse_uuid_boot_id("not-a-uuid").is_none());
        assert!(parse_uuid_boot_id("00112233445566778899aabbccddeeff0").is_none());
        assert!(parse_uuid_boot_id("00000000-0000-0000-0000-000000000000").is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_boot_id_and_helpers_cover_primary_and_fallback_paths() {
        let primary = macos_boot_id().expect("macOS kern.bootsessionuuid must resolve");
        assert_eq!(primary, macos_boot_id().unwrap());
        assert_eq!(primary, platform_boot_id());
        assert_ne!(primary, BootId([0; 16]));

        let fallback = macos_boottime_fallback().expect("macOS kern.boottime must resolve");
        assert_eq!(fallback, macos_boottime_fallback().unwrap());
        assert_ne!(fallback, BootId([0; 16]));
        // Distinguishes kern.bootsessionuuid primary path from kern.boottime fallback.
        assert_ne!(primary, fallback);

        let uuid_bytes = b"00112233-4455-6677-8899-aabbccddeeff\0";
        let expected = parse_uuid_boot_id("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        assert_eq!(parse_sysctl_uuid_buf(0, uuid_bytes, uuid_bytes.len()), Some(expected));
        assert_eq!(parse_sysctl_uuid_buf(0, uuid_bytes, uuid_bytes.len() + 10), Some(expected));
        assert_eq!(parse_sysctl_uuid_buf(-1, uuid_bytes, uuid_bytes.len()), None);
        assert_eq!(parse_sysctl_uuid_buf(0, uuid_bytes, 0), None);
        assert_eq!(parse_sysctl_uuid_buf(0, &[0xff, 0xfe], 2), None);

        let tv_size = std::mem::size_of::<libc::timeval>();
        let h1 = hash_macos_boottime(0, tv_size, 1_700_000_000, 123).unwrap();
        let h2 = hash_macos_boottime(0, tv_size, 1_700_000_001, 123).unwrap();
        let h3 = hash_macos_boottime(0, tv_size, 1_700_000_000, 124).unwrap();
        assert_ne!(h1, h2);
        assert_ne!(h1, h3);
        assert_eq!(hash_macos_boottime(-1, tv_size, 1_700_000_000, 123), None);
        assert_eq!(hash_macos_boottime(0, tv_size - 1, 1_700_000_000, 123), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_boot_id_and_timeofday_query_boundaries() {
        assert!(is_valid_timeofday_query(0, 48, 48));
        assert!(is_valid_timeofday_query(1, 56, 48));
        assert!(!is_valid_timeofday_query(-1, 48, 48));
        assert!(!is_valid_timeofday_query(-1, 0, 48));
        assert!(!is_valid_timeofday_query(0, 47, 48));

        let first = windows_boot_id().expect("Windows NtQuerySystemInformation must resolve");
        let second = windows_boot_id().expect("Windows NtQuerySystemInformation must be stable");
        assert_ne!(first, BootId([0; 16]));
        assert_eq!(first, second);
        assert_eq!(first, platform_boot_id());
    }
}
