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

fn parse_meta_page(slot: u8, buf: &[u8]) -> Option<MetaPageInfo> {
    if buf.len() < MIN_META_BYTES {
        return None;
    }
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
    let (m0, m1, len) = read_both_meta_pages(data_mdb)?;
    if len < MIN_META_BYTES as u64 {
        return Err(StorageError::Corrupted(format!("data.mdb too small for meta page ({len} bytes)")));
    }
    pick_active(m0, m1)
}

/// Reads the active LMDB meta page using two-read byte-for-byte agreement so an in-flight
/// cross-process peer meta-page write can never be sealed torn into `synced.v2`.
pub fn read_active_meta_page_stable(data_mdb: &Path) -> Result<MetaPageInfo, StorageError> {
    for _ in 0..64 {
        let first = read_active_meta_page(data_mdb)?;
        let second = read_active_meta_page(data_mdb)?;
        if first.slot == second.slot && first.raw_meta == second.raw_meta {
            return Ok(first);
        }
        std::thread::yield_now();
    }
    Err(StorageError::Io(std::io::Error::other(
        "active LMDB meta page did not stabilize across concurrent peer writes",
    )))
}

/// Rewrites BOTH LMDB meta pages (`0` and `1`) in `data.mdb` back to `sealed`, preserving any
/// `mm_mapsize` growth that occurred between the seal and the crash, and `fsync`s `data.mdb`.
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
    let aligned_len = len.saturating_add(psize - 1) / psize * psize;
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

    // Overwrite the higher-txnid slot first so even a crash mid-rollback leaves a meta page that
    // still triggers rollback on the next boot, then overwrite the remaining slot and fsync.
    let first_slot_is_one = match (m0, m1) {
        (Some(a), Some(b)) => b.txnid > a.txnid,
        (None, Some(_)) => true,
        _ => false,
    };

    let mut file = OpenOptions::new().read(true).write(true).open(data_mdb)?;
    if first_slot_is_one {
        file.seek(SeekFrom::Start(psize))?;
        file.write_all(&page1)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&page0)?;
    } else {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&page0)?;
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
