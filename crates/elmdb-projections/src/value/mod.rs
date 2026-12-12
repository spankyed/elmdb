//! Value and Unique secondary index projection (1 sub-DB per index, 1-byte table tags).
//!
//! Layout inside the index's pooled `SubDbSlot` (format v6 — 1 B-tree entry per entity):
//! - `0x01 || encoded_compound_fields... || EntityKey(8B BE)` ->
//!   - Inline-capped (`<= 900 B`) covering value (`[flags, ext_len, ext_id, field_count, fields...]`)
//!     when `!include.is_empty()` (`store_ext_id` is always `true`)
//!   - `ext_id` UTF-8 bytes when `include.is_empty() && store_ext_id == true`
//!   - `()` (empty) when `include.is_empty() && store_ext_id == false`
//!     (100% history-independent canonical representation: `derived == rebuild(primary)` byte-for-byte,
//!     enabling O(log N) `count_in`, `rank`/`select` offset jumps, 0-row-read `ids()`, and covering `rows()`!)
//! - `0x02 || EntityKey(8B BE)` -> `()` (`Without`: missing/null indexed field)
//! - `0x03 || EntityKey(8B BE)` -> `()` (`Unordered`: unorderable type like Object/Array/Bytes)
//! - `0x04 || EntityKey(8B BE)` -> `()` (`Long`: string field > `MAX_INDEXED_STRING` = 448 B)
//! - `0x06 || sha256(canonical_tuple)(32B) || EntityKey(8B BE)` -> `()` (`UniqueHash`: O(1) uniqueness
//!   enforcement on `Unordered` and `Long` values, backed by exact primary-row equality verification)

use std::ops::Bound;

use elmdb_engine::{EntityKey, FieldId, PackedRow, SystemDbs, read_packed_row};
use elmdb_storage::{KvCursor, KvRead, SubDbHandle};
use elmdb_wire::{
    CanonicalValue, ElmdbError, ErrorCode, NUMERIC_INDEX_KEY_LEN, Result, decode_numeric_index_key,
    decode_numeric_index_key_as_int, encode_numeric_index_key,
};
use sha2::{Digest, Sha256};

use crate::state::KvMut;

mod codec;
mod covering;
mod maintain;
mod query;

#[cfg(test)]
#[path = "tests.rs"]
mod phase2_unit_tests;

pub use self::codec::*;
pub use self::covering::*;
pub use self::maintain::*;
pub use self::query::*;

/// Maximum indexed string byte length in a value index.
pub const MAX_INDEXED_STRING: usize = 448;
/// Maximum encoded payload length (excluding the 1-byte `TAG_MAIN` prefix and 8-byte `EntityKey`
/// suffix) stored in `TAG_MAIN`.
pub const MAX_VALUE_INDEX_PAYLOAD_BYTES: usize = 502;
/// Maximum full `TAG_MAIN` prefix length (`1 B TAG_MAIN + MAX_VALUE_INDEX_PAYLOAD_BYTES`, leaving
/// 8 B headroom for `EntityKey(8B BE)` inside the 511-byte key ceiling).
const MAX_VALUE_INDEX_KEY_BYTES: usize = 1 + MAX_VALUE_INDEX_PAYLOAD_BYTES;

pub const TAG_MAIN: u8 = 0x01;
pub const TAG_WITHOUT: u8 = 0x02;
pub const TAG_UNORDERED: u8 = 0x03;
pub const TAG_LONG: u8 = 0x04;
pub const TAG_UNIQUE_HASH: u8 = 0x06;

/// Single-sourced sub-DB half-open byte ranges for watch invalidation & spillover checks.
pub const RANGE_MAIN: (&[u8], &[u8]) = (&[TAG_MAIN], &[TAG_WITHOUT]);
pub const RANGE_WITHOUT: (&[u8], &[u8]) = (&[TAG_WITHOUT], &[TAG_UNORDERED]);
pub const RANGE_WITHOUT_AND_UNORDERED: (&[u8], &[u8]) = (&[TAG_WITHOUT], &[TAG_LONG]);
pub const RANGE_LONG: (&[u8], &[u8]) = (&[TAG_LONG], &[TAG_LONG + 1]);
pub const RANGE_AUX_ALL: (&[u8], &[u8]) = (&[TAG_WITHOUT], &[TAG_LONG + 1]);
pub const RANGE_ALL_DATA: (&[u8], &[u8]) = (&[TAG_MAIN], &[TAG_LONG + 1]);

// Ordered field-part type tags (self-delimiting and lexicographically total-ordered).
const PART_BOOL: u8 = 0x01;
const PART_NUMERIC: u8 = 0x02; // Unified Int(i64) U finite Float(f64) (10 bytes!)
const PART_TIMESTAMP: u8 = 0x03; // i64 ms (ordered) + u32 ns (BE) = 12 bytes
const PART_ENTITY_REF: u8 = 0x04; // u64 BE = 8 bytes
const PART_STRING: u8 = 0x05; // zero-escaped bytes (`0x00 -> 0x00 0xFF`) + `0x00 0x00`
const PART_DANGLING_REF: u8 = 0x06; // zero-escaped bytes + `0x00 0x00`
