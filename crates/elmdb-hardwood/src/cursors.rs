//! Native `hardwood` projection cursor store + structured cursor envelopes (`api-decisions.md` §14).
//!
//! - Pins `hardwood`'s native `\0cursors[name]` via `Tx::advance(name, after, pin_seq)` (and reads
//!   via `Snap::cursor(name)`) so `hardwood`'s background checkpointer retains journal segments
//!   from `min(cursors())` onward up to `feed_cap`.
//! - Stores structured metadata (`version`, `position { sequence, key? }`, `pass?`) under
//!   `TREE_META` key `cursor_env/<name>`.
//! - Supports symbolic `'thisCommit'` (resolved from `next_commit_seq(tx)`) and `'readsFrom'`
//!   (resolved from `tx.reads_from()`) targets on both `position` and `pass`.
//! - While `pass` is active (multi-chunk full rebuild), pins `\0cursors[name]` at `pass` rather
//!   than the walking `position`.
//! - Isolates `reset_cursor_tx` behind a soft-reset tombstone on `82f2845` until stage-5 native
//!   cursor delete lands (`docs/v3/seam.md` §4.1 Ask 4).

use std::ops::Bound;

use hardwood::{Seq, Snap, Tx};

use crate::error::HardwoodError;
use crate::feed::{ChangedPosition, prune_feed_below_tx};
use crate::layout::{META_CURSOR_ENV_PREFIX, TREE_META, seq_from_be_bytes, seq_to_be_bytes};

const ENVELOPE_FORMAT_V1: u8 = 1;
const ENV_FLAG_HAS_POS_KEY: u8 = 0x01;
const ENV_FLAG_HAS_PASS: u8 = 0x02;
const ENV_FLAG_HAS_NATIVE_PIN: u8 = 0x04;
const ENV_FLAG_ACTIVE: u8 = 0x08;
const MAX_CURSOR_NAME_BYTES: usize = 256;

/// Persisted value of a named projection cursor (`api-decisions.md` §14 `CursorValue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCursorValue {
    pub position: ChangedPosition,
    pub pass: Option<Seq>,
    pub version: u32,
    /// Exact sequence pinned in `hardwood`'s native `\0cursors[name]` (`pass.unwrap_or(position.sequence)`).
    pub native_pin: Seq,
}

/// Target for `position` on `advance_cursor_tx` (supports symbolic `'thisCommit'` and `'readsFrom'`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorPositionTarget {
    Concrete(ChangedPosition),
    ThisCommit,
    ReadsFrom,
}

/// Target for optional `pass` on `advance_cursor_tx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorPassTarget {
    None,
    Concrete(Seq),
    ThisCommit,
    ReadsFrom,
}

/// Input to `advance_cursor_tx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorAdvanceSpec {
    pub position: CursorPositionTarget,
    pub pass: CursorPassTarget,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CursorEnvelope {
    active: bool,
    version: u32,
    position: ChangedPosition,
    pass: Option<Seq>,
    native_pin: Option<Seq>,
}

fn validate_cursor_name(name: &str) -> Result<(), HardwoodError> {
    if name.is_empty() || name.len() > MAX_CURSOR_NAME_BYTES || name.contains('\0') {
        return Err(HardwoodError::InvalidArgument(format!(
            "invalid cursor name '{name}': must be 1..={MAX_CURSOR_NAME_BYTES} bytes without NUL"
        )));
    }
    Ok(())
}

fn cursor_env_key(name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(META_CURSOR_ENV_PREFIX.len() + name.len());
    key.extend_from_slice(META_CURSOR_ENV_PREFIX);
    key.extend_from_slice(name.as_bytes());
    key
}

fn cursor_env_upper_bound() -> Vec<u8> {
    // Prefix is `b"cursor_env/"` (ends with `/` = 0x2f); exclusive upper bound is `b"cursor_env0"` (0x30).
    let mut end = META_CURSOR_ENV_PREFIX.to_vec();
    *end.last_mut().expect("non-empty prefix") += 1;
    end
}

fn encode_envelope(env: &CursorEnvelope) -> Result<Vec<u8>, HardwoodError> {
    let mut flags = 0u8;
    if env.position.key.is_some() {
        flags |= ENV_FLAG_HAS_POS_KEY;
    }
    if env.pass.is_some() {
        flags |= ENV_FLAG_HAS_PASS;
    }
    if env.native_pin.is_some() {
        flags |= ENV_FLAG_HAS_NATIVE_PIN;
    }
    if env.active {
        flags |= ENV_FLAG_ACTIVE;
    }

    let mut buf = Vec::with_capacity(32);
    buf.push(ENVELOPE_FORMAT_V1);
    buf.push(flags);
    buf.extend_from_slice(&env.version.to_le_bytes());
    buf.extend_from_slice(&seq_to_be_bytes(env.position.sequence));
    if let Some(ref k) = env.position.key {
        let len = u32::try_from(k.len())
            .map_err(|_| HardwoodError::InvalidArgument("cursor continuation key exceeds u32::MAX".to_owned()))?;
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(k.as_bytes());
    }
    if let Some(pass) = env.pass {
        buf.extend_from_slice(&seq_to_be_bytes(pass));
    }
    if let Some(pin) = env.native_pin {
        buf.extend_from_slice(&seq_to_be_bytes(pin));
    }
    Ok(buf)
}

fn decode_envelope(raw: &[u8]) -> Result<CursorEnvelope, HardwoodError> {
    if raw.len() < 14 {
        return Err(HardwoodError::Corrupted(format!("cursor envelope too short ({} bytes)", raw.len())));
    }
    if raw[0] != ENVELOPE_FORMAT_V1 {
        return Err(HardwoodError::Corrupted(format!("unsupported cursor envelope version {}", raw[0])));
    }
    let flags = raw[1];
    let version = u32::from_le_bytes([raw[2], raw[3], raw[4], raw[5]]);
    let pos_seq = seq_from_be_bytes(raw[6..14].try_into().expect("8 bytes"));
    let mut off = 14usize;

    let pos_key = if (flags & ENV_FLAG_HAS_POS_KEY) != 0 {
        if raw.len().saturating_sub(off) < 4 {
            return Err(HardwoodError::Corrupted("truncated cursor envelope key length".to_owned()));
        }
        let len = u32::from_le_bytes(raw[off..off + 4].try_into().expect("4 bytes")) as usize;
        off += 4;
        if raw.len().saturating_sub(off) < len {
            return Err(HardwoodError::Corrupted("truncated cursor envelope key bytes".to_owned()));
        }
        let k = std::str::from_utf8(&raw[off..off + len])
            .map_err(|e| HardwoodError::Corrupted(format!("invalid UTF-8 in cursor envelope key: {e}")))?
            .to_owned();
        off += len;
        Some(k)
    } else {
        None
    };

    let pass = if (flags & ENV_FLAG_HAS_PASS) != 0 {
        if raw.len().saturating_sub(off) < 8 {
            return Err(HardwoodError::Corrupted("truncated cursor envelope pass seq".to_owned()));
        }
        let s = seq_from_be_bytes(raw[off..off + 8].try_into().expect("8 bytes"));
        off += 8;
        Some(s)
    } else {
        None
    };

    let native_pin = if (flags & ENV_FLAG_HAS_NATIVE_PIN) != 0 {
        if raw.len().saturating_sub(off) < 8 {
            return Err(HardwoodError::Corrupted("truncated cursor envelope native_pin seq".to_owned()));
        }
        let s = seq_from_be_bytes(raw[off..off + 8].try_into().expect("8 bytes"));
        off += 8;
        Some(s)
    } else {
        None
    };

    if off != raw.len() {
        return Err(HardwoodError::Corrupted(format!("trailing bytes in cursor envelope ({} vs {})", raw.len(), off)));
    }

    Ok(CursorEnvelope {
        active: (flags & ENV_FLAG_ACTIVE) != 0,
        version,
        position: ChangedPosition { sequence: pos_seq, key: pos_key },
        pass,
        native_pin,
    })
}

/// Reads the active projection cursor `name` from a `Snap`, verifying consistency with `hardwood`'s
/// native `Snap::cursor(name)` (recording `\0cursors[name]` in tracked reads).
pub fn read_cursor_snap(snap: &mut Snap<'_>, name: &str) -> Result<Option<StoredCursorValue>, HardwoodError> {
    validate_cursor_name(name)?;
    let native = snap.cursor(name.as_bytes())?;
    let Some(raw_env) = snap.get(TREE_META, &cursor_env_key(name))? else {
        return Ok(None);
    };
    let env = decode_envelope(&raw_env)?;
    if !env.active {
        return Ok(None);
    }
    let pin = native.or(env.native_pin).unwrap_or(env.position.sequence);
    Ok(Some(StoredCursorValue { position: env.position, pass: env.pass, version: env.version, native_pin: pin }))
}

/// Reads the active projection cursor `name` inside an open `Tx` (using the `TREE_META` envelope
/// until stage-5 `Tx::cursor(name)` lands).
pub fn read_cursor_tx(tx: &mut Tx<'_>, name: &str) -> Result<Option<StoredCursorValue>, HardwoodError> {
    validate_cursor_name(name)?;
    let Some(raw_env) = tx.get(TREE_META, &cursor_env_key(name))? else {
        return Ok(None);
    };
    let env = decode_envelope(&raw_env)?;
    if !env.active {
        return Ok(None);
    }
    let pin = env.native_pin.unwrap_or(env.position.sequence);
    Ok(Some(StoredCursorValue { position: env.position, pass: env.pass, version: env.version, native_pin: pin }))
}

/// Advances (or creates) projection cursor `name` inside an open `Tx` with CAS against
/// `hardwood`'s native `\0cursors[name]` (`Tx::advance`), resolving symbolic `'thisCommit'` and
/// `'readsFrom'` targets and returning the concrete [`StoredCursorValue`] written.
///
/// - `expected_after` is the `native_pin` observed when `read_cursor_*` ran (`None` when the
///   cursor was absent).
/// - Fails with [`HardwoodError::CursorMoved`] if another writer concurrently moved `name`, or
///   [`HardwoodError::NotInHistory`] if the target sequence is not in `hardwood`'s history.
pub fn advance_cursor_tx(
    tx: &mut Tx<'_>,
    name: &str,
    expected_after: Option<Seq>,
    spec: &CursorAdvanceSpec,
) -> Result<StoredCursorValue, HardwoodError> {
    validate_cursor_name(name)?;
    let reads_from = tx.reads_from()?;
    let this_commit = crate::store::tx_commit_seq(tx)?;

    let position = match &spec.position {
        CursorPositionTarget::Concrete(p) => p.clone(),
        CursorPositionTarget::ThisCommit => ChangedPosition::at(this_commit),
        CursorPositionTarget::ReadsFrom => ChangedPosition::at(reads_from),
    };
    let pass = match spec.pass {
        CursorPassTarget::None => None,
        CursorPassTarget::Concrete(s) => Some(s),
        CursorPassTarget::ThisCommit => Some(this_commit),
        CursorPassTarget::ReadsFrom => Some(reads_from),
    };

    // Per `api-decisions.md` §14 item 5: while `pass` is active, pin hardwood's native cursor at
    // `pass` so journal segments from `pass` onward remain protected across full-pass chunks.
    let pin_seq = pass.unwrap_or(position.sequence);

    // Enforce envelope CAS alongside native `Tx::advance` CAS (bridges soft-reset tombstones on
    // `82f2845` so a concurrent `reset_cursor_tx` cannot be missed when `native_pin` matches).
    let env_key = cursor_env_key(name);
    let existing_env = match tx.get(TREE_META, &env_key)? {
        Some(raw) => Some(decode_envelope(&raw)?),
        None => None,
    };
    let native_after = match expected_after {
        Some(expected_pin) => match &existing_env {
            Some(env) if env.active && env.native_pin.unwrap_or(env.position.sequence) == expected_pin => {
                Some(expected_pin)
            }
            _ => return Err(HardwoodError::CursorMoved),
        },
        None => match &existing_env {
            Some(env) if env.active => return Err(HardwoodError::CursorMoved),
            Some(env) => env.native_pin,
            None => None,
        },
    };

    tx.advance(name.as_bytes(), native_after, pin_seq)?;

    let env = CursorEnvelope {
        active: true,
        version: spec.version,
        position: position.clone(),
        pass,
        native_pin: Some(pin_seq),
    };
    tx.put(TREE_META, &env_key, &encode_envelope(&env)?)?;

    Ok(StoredCursorValue { position, pass, version: spec.version, native_pin: pin_seq })
}

/// Resets (removes) projection cursor `name` inside an open `Tx` without read-modify-advance.
///
/// On `82f2845` (before stage-5 native `\0cursors` delete lands), marks the envelope inactive and
/// advances `\0cursors[name]` to the current commit sequence so old journal segments are unpinned
/// immediately while preserving the tombstone pin for future CAS re-create.
pub fn reset_cursor_tx(tx: &mut Tx<'_>, name: &str) -> Result<bool, HardwoodError> {
    validate_cursor_name(name)?;
    let env_key = cursor_env_key(name);
    let Some(raw) = tx.get(TREE_META, &env_key)? else {
        return Ok(false);
    };
    let mut env = decode_envelope(&raw)?;
    if !env.active {
        return Ok(false);
    }
    let this_commit = crate::store::tx_commit_seq(tx)?;
    tx.advance(name.as_bytes(), env.native_pin, this_commit)?;
    env.active = false;
    env.native_pin = Some(this_commit);
    tx.put(TREE_META, &env_key, &encode_envelope(&env)?)?;
    Ok(true)
}

/// Returns the minimum `native_pin` across all active projection cursors in a `Snap`.
pub fn min_active_cursor_pin_snap(snap: &mut Snap<'_>) -> Result<Option<Seq>, HardwoodError> {
    let range = (Bound::Included(META_CURSOR_ENV_PREFIX.to_vec()), Bound::Excluded(cursor_env_upper_bound()));
    let mut min_pin: Option<Seq> = None;
    let mut lower = range.0;
    loop {
        let rows = snap.scan(TREE_META, &(lower, range.1.clone()), false, 64)?;
        let got = rows.len();
        if got == 0 {
            break;
        }
        let last_k = rows[got - 1].0.clone();
        for (_, raw_v) in rows {
            let env = decode_envelope(&raw_v)?;
            if env.active {
                let pin = env.native_pin.unwrap_or(env.position.sequence);
                min_pin = Some(match min_pin {
                    Some(cur) => cur.min(pin),
                    None => pin,
                });
            }
        }
        if got < 64 {
            break;
        }
        lower = Bound::Excluded(last_k);
    }
    Ok(min_pin)
}

/// Returns the minimum `native_pin` across all active projection cursors in an open `Tx`.
pub fn min_active_cursor_pin_tx(tx: &mut Tx<'_>) -> Result<Option<Seq>, HardwoodError> {
    let range = (Bound::Included(META_CURSOR_ENV_PREFIX.to_vec()), Bound::Excluded(cursor_env_upper_bound()));
    let mut min_pin: Option<Seq> = None;
    let mut lower = range.0;
    loop {
        let rows = tx.scan(TREE_META, &(lower, range.1.clone()), false, 64)?;
        let got = rows.len();
        if got == 0 {
            break;
        }
        let last_k = rows[got - 1].0.clone();
        for (_, raw_v) in rows {
            let env = decode_envelope(&raw_v)?;
            if env.active {
                let pin = env.native_pin.unwrap_or(env.position.sequence);
                min_pin = Some(match min_pin {
                    Some(cur) => cur.min(pin),
                    None => pin,
                });
            }
        }
        if got < 64 {
            break;
        }
        lower = Bound::Excluded(last_k);
    }
    Ok(min_pin)
}

/// Part-1 active-cursor feed pruner (`api-decisions.md` §14 item 4): called once at unit commit
/// finalization whenever any cursor was advanced or reset, pruning `TREE_FEED` entries strictly
/// below `min(active cursors)` and raising `meta["feed_deleted_through"]`.
pub fn prune_feed_to_active_cursors_tx(tx: &mut Tx<'_>) -> Result<Option<Seq>, HardwoodError> {
    let Some(floor) = min_active_cursor_pin_tx(tx)? else {
        return Ok(None);
    };
    prune_feed_below_tx(tx, floor)
}
