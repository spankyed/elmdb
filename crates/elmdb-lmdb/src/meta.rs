//! Pure-Rust pre-map header validator, torn-safe active meta-page reader, and automatic
//! rollback meta-page rewriter for LMDB `data.mdb`.
//!
//! Reading `data.mdb` via regular file I/O before `mmap` defends against `SIGBUS` on
//! truncated/torn files and provides the cryptographic `roots_sha256` and exact 136-byte
//! `SealedMeta` consumed by `elmdb_storage::DurabilityGate`.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use elmdb_storage::{SEALED_META_BYTES, SealedMeta, StorageError};
use sha2::{Digest, Sha256};

const _: () = assert!(std::mem::size_of::<usize>() == 8, "elmdb-lmdb meta-page offsets require a 64-bit platform");

const MDB_MAGIC: u32 = 0xBEEF_C0DE;
const MDB_DATA_VERSION: u32 = 1;
const P_META: u16 = 0x08;

// 64-bit LMDB 0.9.x/1.0 `MDB_page` + `MDB_meta` offsets (verified by unit tests against live LMDB).
const PAGE_HDR_SIZE: usize = 16;
const META_STRUCT_SIZE: usize = SEALED_META_BYTES; // 136
const MIN_META_BYTES: usize = PAGE_HDR_SIZE + META_STRUCT_SIZE; // 152
const CANDIDATE_PAGE_SIZES: [u64; 5] = [4096, 8192, 16384, 32768, 65536];

/// Decoded LMDB meta page header fields plus the exact raw 136-byte `MDB_meta` struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetaPageInfo {
    pub slot: u8,
    pub page_size: u32,
    pub map_size: u64,
    pub free_root: u64,
    pub main_root: u64,
    pub last_pg: u64,
    pub txnid: u64,
    pub roots_sha256: [u8; 32],
    pub raw_meta: [u8; SEALED_META_BYTES],
}

impl MetaPageInfo {
    pub fn sealed_meta(&self) -> SealedMeta {
        SealedMeta { page_size: self.page_size, raw_meta: self.raw_meta }
    }
}

fn read_u16_ne(buf: &[u8], off: usize) -> u16 {
    u16::from_ne_bytes(buf[off..off + 2].try_into().expect("2 bytes"))
}

fn read_u32_ne(buf: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(buf[off..off + 4].try_into().expect("4 bytes"))
}

fn read_u64_ne(buf: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(buf[off..off + 8].try_into().expect("8 bytes"))
}

fn parse_meta_struct(slot: u8, m: &[u8; SEALED_META_BYTES]) -> Option<MetaPageInfo> {
    let magic = read_u32_ne(m, 0);
    let version = read_u32_ne(m, 4);
    if magic != MDB_MAGIC || version != MDB_DATA_VERSION {
        return None;
    }

    let map_size = read_u64_ne(m, 16);
    // `mm_dbs[0]` (FREE_DBI) starts at offset 24 (48 bytes); `md_pad` holds `mm_psize`.
    let page_size = read_u32_ne(m, 24);
    if !page_size.is_power_of_two() || !(4096..=65536).contains(&page_size) {
        return None;
    }
    let free_root = read_u64_ne(m, 24 + 40);
    // `mm_dbs[1]` (MAIN_DBI) starts at offset 72 (48 bytes).
    let main_root = read_u64_ne(m, 72 + 40);
    let last_pg = read_u64_ne(m, 120);
    let txnid = read_u64_ne(m, 128);

    // Hash the exact `mm_dbs[0..2]`, `mm_last_pg`, and `mm_txnid` descriptors (excluding `mm_mapsize`
    // at bytes `16..24` so safely preserving post-seal `mm_mapsize` growth during rollback leaves
    // `roots_sha256` bit-for-bit invariant).
    let mut hasher = Sha256::new();
    hasher.update(&m[24..136]);
    let roots_sha256: [u8; 32] = hasher.finalize().into();

    Some(MetaPageInfo { slot, page_size, map_size, free_root, main_root, last_pg, txnid, roots_sha256, raw_meta: *m })
}

/// Forensic backup of the two pre-restore LMDB meta pages written once by rollback recovery.
pub const SYNC_RESTORED_NAME: &str = "synced.restored";

fn parse_meta_page(slot: u8, buf: &[u8; MIN_META_BYTES]) -> Option<MetaPageInfo> {
    let pgno = read_u64_ne(buf, 0);
    let flags = read_u16_ne(buf, 10);
    if pgno != u64::from(slot) || (flags & P_META) == 0 {
        return None;
    }
    let raw_meta: [u8; SEALED_META_BYTES] = buf[PAGE_HDR_SIZE..MIN_META_BYTES].try_into().ok()?;
    parse_meta_struct(slot, &raw_meta)
}

fn read_meta_at(file: &mut File, len: u64, offset: u64, slot: u8) -> Option<MetaPageInfo> {
    if len < offset.saturating_add(MIN_META_BYTES as u64) {
        return None;
    }
    let mut buf = [0u8; MIN_META_BYTES];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut buf).ok()?;
    parse_meta_page(slot, &buf)
}

/// Reads both LMDB meta pages (`0` and `1`) plus current `data.mdb` file length without failing
/// when one meta page is torn or its roots lie past EOF (used by pre-open rollback inspection).
pub fn read_both_meta_pages(
    data_mdb: &Path,
) -> Result<(Option<MetaPageInfo>, Option<MetaPageInfo>, u64), StorageError> {
    let mut file = File::open(data_mdb)?;
    let len = file.metadata()?.len();
    if len < MIN_META_BYTES as u64 {
        return Ok((None, None, len));
    }
    let m0 = read_meta_at(&mut file, len, 0, 0);
    let m1 = match m0 {
        Some(a) => read_meta_at(&mut file, len, u64::from(a.page_size), 1),
        None => CANDIDATE_PAGE_SIZES.into_iter().find_map(|candidate| {
            let parsed = read_meta_at(&mut file, len, candidate, 1)?;
            (u64::from(parsed.page_size) == candidate).then_some(parsed)
        }),
    };
    Ok((m0, m1, len))
}

fn pick_active(m0: Option<MetaPageInfo>, m1: Option<MetaPageInfo>) -> Result<MetaPageInfo, StorageError> {
    match (m0, m1) {
        (Some(a), Some(b)) => Ok(if b.txnid > a.txnid { b } else { a }),
        (Some(a), None) => Ok(a),
        (None, Some(b)) => Ok(b),
        (None, None) => Err(StorageError::Corrupted("neither LMDB meta page 0 nor page 1 is valid".into())),
    }
}

/// Reads page 0 and page 1 from `data.mdb` using standard seek/read I/O (never mmap)
/// and returns the valid meta page with the higher `txnid`.
pub fn read_active_meta_page(data_mdb: &Path) -> Result<MetaPageInfo, StorageError> {
    let (m0, m1, _) = read_both_meta_pages(data_mdb)?;
    pick_active(m0, m1)
}

#[inline]
fn metas_match_stable(first: &MetaPageInfo, second: &MetaPageInfo) -> bool {
    first.slot == second.slot && first.raw_meta == second.raw_meta
}

/// Reads the active LMDB meta page using two-read byte-for-byte agreement so an in-flight
/// cross-process peer meta-page write can never be sealed torn into `synced.v2`.
pub fn read_active_meta_page_stable(data_mdb: &Path) -> Result<MetaPageInfo, StorageError> {
    for _ in 0..64 {
        let first = read_active_meta_page(data_mdb)?;
        let second = read_active_meta_page(data_mdb)?;
        if metas_match_stable(&first, &second) {
            return Ok(first);
        }
        std::thread::yield_now();
    }
    Err(StorageError::Io(std::io::Error::other(
        "active LMDB meta page did not stabilize across concurrent peer writes",
    )))
}

#[inline]
fn align_up_to_page(len: u64, psize: u64) -> u64 {
    len.div_ceil(psize).saturating_mul(psize)
}

#[inline]
fn meta_rewrite_first_slot_is_one(m0_txnid: Option<u64>, m1_txnid: Option<u64>) -> bool {
    match (m0_txnid, m1_txnid) {
        (Some(a), Some(b)) => b > a,
        // When only one meta slot is valid, repair the already-torn sibling slot FIRST so the
        // sole surviving valid meta page stays intact on disk until the repaired slot is fsynced.
        (Some(_), None) => true,
        _ => false,
    }
}

/// Saves the pre-restore meta headers (slot 0 + slot 1) once into `synced.restored` beside
/// `data.mdb` for post-mortem forensics if no `synced.restored` file exists yet.
fn save_restored_meta_snapshot_once(data_mdb: &Path, file: &mut File, psize: u64) {
    let Some(dir) = data_mdb.parent() else {
        return;
    };
    let restored_path = dir.join(SYNC_RESTORED_NAME);
    if restored_path.exists() {
        return;
    }
    let mut raw = [0u8; MIN_META_BYTES * 2];
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut raw[..MIN_META_BYTES]).is_err() {
        return;
    }
    if file.seek(SeekFrom::Start(psize)).is_err() || file.read_exact(&mut raw[MIN_META_BYTES..]).is_err() {
        return;
    }
    if let Ok(mut out) = OpenOptions::new().write(true).create_new(true).open(&restored_path) {
        let _ = out.write_all(&raw);
        let _ = out.sync_all();
    }
}

/// Rewrites BOTH LMDB meta pages (`0` and `1`) in `data.mdb` back to `sealed`, preserving any
/// `mm_mapsize` growth that occurred between the seal and the crash, saving the pre-restore meta
/// headers once to `synced.restored`, and `fsync`ing `data.mdb`.
///
/// Caller MUST hold exclusive file access (`synced.v2.lock` + `elmdb.open.lock`) with no open
/// `MDB_env` mapping `data.mdb`.
pub fn rewrite_meta_pages_to_seal(data_mdb: &Path, sealed: &SealedMeta) -> Result<(), StorageError> {
    let parsed_sealed = parse_meta_struct(0, &sealed.raw_meta)
        .ok_or_else(|| StorageError::Corrupted("sealed meta in synced.v2 is malformed".into()))?;
    if parsed_sealed.page_size != sealed.page_size {
        return Err(StorageError::Corrupted(format!(
            "sealed meta page_size {} mismatches MDB_meta mm_psize {}",
            sealed.page_size, parsed_sealed.page_size
        )));
    }
    let psize = u64::from(parsed_sealed.page_size);

    let (m0, m1, len) = read_both_meta_pages(data_mdb)?;
    if len < psize.saturating_mul(2) {
        return Err(StorageError::Corrupted(format!("data.mdb too small for rollback ({len} bytes < 2 * {psize})")));
    }
    let max_pgno = len / psize;
    for (label, root) in [("main_root", parsed_sealed.main_root), ("free_root", parsed_sealed.free_root)] {
        if root != u64::MAX && root >= max_pgno {
            return Err(StorageError::Corrupted(format!(
                "sealed LMDB {label} page {root} lies past data.mdb EOF ({max_pgno} pages)"
            )));
        }
    }

    // Preserve any `mm_mapsize` growth that occurred between the seal and the crash so LMDB never
    // shrinks `mm_mapsize` below the file length or a peer's grown map size.
    let disk_max_map = [m0, m1].into_iter().flatten().map(|m| m.map_size).max().unwrap_or(0);
    let aligned_len = align_up_to_page(len, psize);
    let safe_map_size = parsed_sealed.map_size.max(disk_max_map).max(aligned_len);

    let mut patched_meta = sealed.raw_meta;
    patched_meta[16..24].copy_from_slice(&safe_map_size.to_ne_bytes());

    let build_meta_page = |slot: u64| -> [u8; MIN_META_BYTES] {
        let mut page = [0u8; MIN_META_BYTES];
        page[0..8].copy_from_slice(&slot.to_ne_bytes());
        page[10..12].copy_from_slice(&P_META.to_ne_bytes());
        page[PAGE_HDR_SIZE..MIN_META_BYTES].copy_from_slice(&patched_meta);
        page
    };

    let page0 = build_meta_page(0);
    let page1 = build_meta_page(1);

    // Overwrite the already-torn slot (or higher-txnid slot when both are valid) FIRST and fsync
    // before touching the remaining slot, so at least one valid meta page is always durable on disk
    // even if power fails mid-rollback.
    let first_slot_is_one = meta_rewrite_first_slot_is_one(m0.map(|m| m.txnid), m1.map(|m| m.txnid));

    let mut file = OpenOptions::new().read(true).write(true).open(data_mdb)?;
    save_restored_meta_snapshot_once(data_mdb, &mut file, psize);
    if first_slot_is_one {
        file.seek(SeekFrom::Start(psize))?;
        file.write_all(&page1)?;
        file.sync_all()?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&page0)?;
    } else {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&page0)?;
        file.sync_all()?;
        file.seek(SeekFrom::Start(psize))?;
        file.write_all(&page1)?;
    }
    file.sync_all()?;
    Ok(())
}

/// Pre-map sanity check on an existing `data.mdb`: verifies at least one valid meta page
/// exists and that `main_root` / `free_root` (if non-empty) lie strictly inside the file length
/// so opening the mmap will not trigger `SIGBUS`.
pub fn verify_data_file_headers(data_mdb: &Path) -> Result<Option<MetaPageInfo>, StorageError> {
    if !data_mdb.exists() {
        return Ok(None);
    }
    let initial_len = std::fs::metadata(data_mdb)?.len();
    if initial_len == 0 {
        return Ok(None);
    }
    let meta = read_active_meta_page(data_mdb)?;
    let len = std::fs::metadata(data_mdb)?.len();
    let max_pgno = len / u64::from(meta.page_size);
    for (label, root) in [("main_root", meta.main_root), ("free_root", meta.free_root)] {
        if root != u64::MAX && root >= max_pgno {
            return Err(StorageError::Corrupted(format!(
                "LMDB {label} page {root} lies past data.mdb EOF ({max_pgno} pages)"
            )));
        }
    }
    Ok(Some(meta))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use elmdb_storage::{SEALED_META_BYTES, SealedMeta, StorageError};

    use super::{
        MDB_MAGIC, MIN_META_BYTES, P_META, PAGE_HDR_SIZE, SYNC_RESTORED_NAME, align_up_to_page,
        meta_rewrite_first_slot_is_one, metas_match_stable, parse_meta_page, read_active_meta_page,
        read_active_meta_page_stable, read_both_meta_pages, rewrite_meta_pages_to_seal,
    };

    fn synthetic_meta_struct(
        psize: u32,
        map_size: u64,
        free_root: u64,
        main_root: u64,
        txnid: u64,
    ) -> [u8; SEALED_META_BYTES] {
        let mut m = [0u8; SEALED_META_BYTES];
        m[0..4].copy_from_slice(&MDB_MAGIC.to_ne_bytes());
        m[4..8].copy_from_slice(&1u32.to_ne_bytes());
        m[16..24].copy_from_slice(&map_size.to_ne_bytes());
        m[24..28].copy_from_slice(&psize.to_ne_bytes());
        m[64..72].copy_from_slice(&free_root.to_ne_bytes());
        m[112..120].copy_from_slice(&main_root.to_ne_bytes());
        m[120..128].copy_from_slice(&2u64.to_ne_bytes());
        m[128..136].copy_from_slice(&txnid.to_ne_bytes());
        m
    }

    fn synthetic_page(slot: u64, flags: u16, raw_meta: &[u8; SEALED_META_BYTES]) -> [u8; MIN_META_BYTES] {
        let mut page = [0u8; MIN_META_BYTES];
        page[0..8].copy_from_slice(&slot.to_ne_bytes());
        page[10..12].copy_from_slice(&flags.to_ne_bytes());
        page[PAGE_HDR_SIZE..MIN_META_BYTES].copy_from_slice(raw_meta);
        page
    }

    #[test]
    fn meta_parsers_helpers_and_rewrite_order_and_synced_restored_forensics() {
        let raw_a = synthetic_meta_struct(4096, 8192, u64::MAX, u64::MAX, 5);
        let raw_b = synthetic_meta_struct(4096, 8192, u64::MAX, u64::MAX, 6);

        // `parse_meta_page`: rejects wrong slot, rejects non-P_META flags (including non-zero flags like 0x0001).
        let valid0 = synthetic_page(0, P_META, &raw_a);
        let info0 = parse_meta_page(0, &valid0).expect("valid slot 0");
        assert!(parse_meta_page(1, &valid0).is_none(), "mismatched slot must reject");
        let wrong_flag = synthetic_page(0, 0x0001, &raw_a);
        assert!(parse_meta_page(0, &wrong_flag).is_none(), "non-P_META flags must reject");
        let zero_flag = synthetic_page(0, 0, &raw_a);
        assert!(parse_meta_page(0, &zero_flag).is_none());

        // `metas_match_stable` checks BOTH slot and raw_meta.
        let mut info0_diff_slot = info0;
        info0_diff_slot.slot = 1;
        let info0_diff_raw = parse_meta_page(0, &synthetic_page(0, P_META, &raw_b)).unwrap();
        assert!(metas_match_stable(&info0, &info0));
        assert!(!metas_match_stable(&info0, &info0_diff_slot));
        assert!(!metas_match_stable(&info0, &info0_diff_raw));

        // `align_up_to_page` exact multiples and non-multiples.
        assert_eq!(align_up_to_page(8192, 4096), 8192);
        assert_eq!(align_up_to_page(8193, 4096), 12288);
        assert_eq!(align_up_to_page(1, 4096), 4096);

        // `meta_rewrite_first_slot_is_one` covers all 6 ordering cases (repair torn slot first!).
        assert!(meta_rewrite_first_slot_is_one(Some(5), Some(6)));
        assert!(!meta_rewrite_first_slot_is_one(Some(6), Some(5)));
        assert!(!meta_rewrite_first_slot_is_one(Some(5), Some(5)));
        assert!(!meta_rewrite_first_slot_is_one(None, Some(5)));
        assert!(meta_rewrite_first_slot_is_one(Some(5), None));
        assert!(!meta_rewrite_first_slot_is_one(None, None));

        let tmp = tempfile::tempdir().unwrap();
        let data_mdb = tmp.path().join("data.mdb");

        // Exact `MIN_META_BYTES` file reads slot 0 validly (kills `<` -> `<=` and `==` in read_both_meta_pages).
        fs::write(&data_mdb, valid0).unwrap();
        let (m0, m1, len) = read_both_meta_pages(&data_mdb).unwrap();
        assert_eq!(len, MIN_META_BYTES as u64);
        assert_eq!(m0.unwrap().txnid, 5);
        assert!(m1.is_none());
        assert_eq!(read_active_meta_page(&data_mdb).unwrap().txnid, 5);
        assert_eq!(read_active_meta_page_stable(&data_mdb).unwrap().txnid, 5);

        // File shorter than `MIN_META_BYTES` returns `(None, None, len)`.
        fs::write(&data_mdb, &valid0[..MIN_META_BYTES - 1]).unwrap();
        let (m0, m1, len) = read_both_meta_pages(&data_mdb).unwrap();
        assert!(m0.is_none() && m1.is_none() && len == (MIN_META_BYTES - 1) as u64);
        assert!(matches!(read_active_meta_page(&data_mdb), Err(StorageError::Corrupted(_))));

        // Exact 2-page file (`len == 2 * psize`) succeeds on rollback with empty roots (`u64::MAX`),
        // preserves `synced.restored` write-once, and rejects `len == 2 * psize - 1` or past-EOF root!
        let mut two_pages = vec![0u8; 8192];
        two_pages[0..MIN_META_BYTES].copy_from_slice(&synthetic_page(0, P_META, &raw_a));
        two_pages[4096..4096 + MIN_META_BYTES].copy_from_slice(&synthetic_page(1, P_META, &raw_b));
        fs::write(&data_mdb, &two_pages[..8191]).unwrap();
        let sealed_ok = SealedMeta { page_size: 4096, raw_meta: raw_a };
        assert!(matches!(rewrite_meta_pages_to_seal(&data_mdb, &sealed_ok), Err(StorageError::Corrupted(_))));

        // Past-EOF root (root = 2 in a 2-page file) rejected!
        fs::write(&data_mdb, &two_pages).unwrap();
        let sealed_bad_root =
            SealedMeta { page_size: 4096, raw_meta: synthetic_meta_struct(4096, 8192, u64::MAX, 2, 5) };
        assert!(matches!(rewrite_meta_pages_to_seal(&data_mdb, &sealed_bad_root), Err(StorageError::Corrupted(_))));

        // Valid 2-page file with non-empty root=1 (in-bounds) & `free_root=u64::MAX` succeeds and writes `synced.restored`.
        let sealed_valid = SealedMeta { page_size: 4096, raw_meta: synthetic_meta_struct(4096, 8192, u64::MAX, 1, 5) };
        rewrite_meta_pages_to_seal(&data_mdb, &sealed_valid).unwrap();
        let restored_path = tmp.path().join(SYNC_RESTORED_NAME);
        let saved_first = fs::read(&restored_path).expect("synced.restored written on first rollback");
        assert_eq!(saved_first.len(), MIN_META_BYTES * 2);
        assert_eq!(&saved_first[..MIN_META_BYTES], &two_pages[0..MIN_META_BYTES]);
        assert_eq!(&saved_first[MIN_META_BYTES..], &two_pages[4096..4096 + MIN_META_BYTES]);

        // Second rollback MUST NOT overwrite existing `synced.restored`, and non-aligned length rounds `mm_mapsize` up.
        let mut padded = vec![0u8; 8193];
        padded[..8192].copy_from_slice(&fs::read(&data_mdb).unwrap());
        fs::write(&data_mdb, &padded).unwrap();
        rewrite_meta_pages_to_seal(&data_mdb, &sealed_valid).unwrap();
        assert_eq!(fs::read(&restored_path).unwrap(), saved_first, "synced.restored must be written once");
        let (post0, post1, _) = read_both_meta_pages(&data_mdb).unwrap();
        assert_eq!(post0.unwrap().map_size, 12288, "aligned_len must round 8193 up to 12288");
        assert_eq!(post1.unwrap().map_size, 12288);
    }
}
