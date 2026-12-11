//! Clean-room elmdb v2 Node.js N-API binding.
//!
//! - Every engine failure surfaces as a JS `Error` with `error.code` drawn from the single `elmdb::ErrorCode` taxonomy.
//! - Every export is panic-guarded (`panics.rs`): a Rust panic never unwinds into Node C++, instead throwing `PANICKED`
//!   and poisoning that handle until closed.
//! - Kernel-enforced single-binary-per-process claim (`process.rs`) and clean env/process exit teardown (`exit.rs`).
//! - Zero MsgPack: binary write batches speak `elmdb-wire` directly via `executeWireBatch`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::ThreadId;

use elmdb::protocol::{
    CanonicalHit, CanonicalQueryAnswer, CanonicalQueryAnswerBody, CanonicalQuerySpec, CanonicalRelationRow,
    CanonicalRow, QuerySpec, Schema,
};
use elmdb::{
    BackupInto, BuildPolicy, ChangedPosition, CursorAdvanceSpec, CursorPassTarget, CursorPositionTarget, Durability,
    EdgeDir, ExecBudgets, StoredCursorValue, TransactOptions as EngineTransactOptions, TypeMask, WaitDurableOutcome,
    WatchId, WatchMode, WatchPolicy, js_safe_to_seq, seq_to_js_safe,
};
use elmdb_wire::{CanonicalValue, ElmdbError, ErrorCode};
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;

#[cfg(feature = "diagnostics")]
pub mod diagnostics;
mod exit;
mod jobs;
mod panics;
mod process;

use jobs::Job;
use panics::{Health, Held, guarded};

/// An elmdb error code exposed as `error.code` in JavaScript.
pub struct Code(&'static str);

impl AsRef<str> for Code {
    fn as_ref(&self) -> &str {
        self.0
    }
}

fn to_js(error: elmdb::Error) -> napi::Error<Code> {
    napi::Error::new(Code(error.code.as_str()), error.message)
}

pub(crate) fn to_js_error_raw(env: &Env, error: elmdb::Error) -> napi::Error {
    let path = error.path.clone();
    let declared_by = error.declared_by.clone();
    let js_err = JsError::from(to_js(error)).into_unknown(*env);
    let raw_env = env.raw();
    let raw_val = js_err.raw();
    if let Some(p) = path
        && let Ok(v) = raw_utf8_str(raw_env, &p)
    {
        let _ = set_own_prop_utf8(raw_env, raw_val, "path", v);
    }
    if let Some(d) = declared_by
        && let Ok(v) = raw_utf8_str(raw_env, &d)
    {
        let _ = set_own_prop_utf8(raw_env, raw_val, "declaredBy", v);
    }
    napi::Error::from(js_err)
}

fn code_err_to_raw(env: &Env, err: napi::Error<Code>) -> napi::Error {
    napi::Error::from(JsError::from(err).into_unknown(*env))
}

fn bad_arg(msg: impl Into<String>) -> napi::Error<Code> {
    napi::Error::new(Code(ErrorCode::InvalidArgument.as_str()), msg.into())
}

fn strict_str(s: napi::JsString<'_>) -> Result<String, Code> {
    let utf16 = s.into_utf16().map_err(|e| bad_arg(format!("invalid string argument: {e}")))?;
    // `JsStringUtf16::as_slice()` includes the trailing NUL written by `napi_get_value_string_utf16`.
    let raw = utf16.as_slice();
    let units = raw.strip_suffix(&[0]).unwrap_or(raw);
    String::from_utf16(units).map_err(|_| bad_arg("string argument contains an unpaired UTF-16 surrogate"))
}

fn strict_opt_str(s: Option<napi::JsString<'_>>) -> Result<Option<String>, Code> {
    s.map(strict_str).transpose()
}

const MAX_SAFE_JS_INT: f64 = 9_007_199_254_740_991.0;
const MAX_SAFE_JS_I64: i64 = 9_007_199_254_740_991;
const MAX_SAFE_JS_U64: u64 = 9_007_199_254_740_991;
const MAX_JS_JSON_DEPTH: usize = 128;
const MAX_JS_JSON_NODES: usize = 1_000_000;
const HANDLE_SCOPE_CHUNK: usize = 1024;
const MAX_EMBEDDING_CHUNKS: usize = 4096;
const MAX_EMBEDDING_DIMS: usize = 16_384;
const MAX_BEFORE_COMMIT_TYPE_NAMES: usize = 4096;
const MAX_FILTER_BYTES: usize = 64 * 1024 * 1024;

/// RAII wrapper around `napi_open_handle_scope` / `napi_close_handle_scope` to keep V8 local
/// handles bounded when traversing or materializing large JS arrays/objects.
struct RawHandleScope {
    env: napi::sys::napi_env,
    scope: napi::sys::napi_handle_scope,
}

impl RawHandleScope {
    fn open(env: napi::sys::napi_env) -> std::result::Result<Self, napi::sys::napi_status> {
        let mut scope = std::ptr::null_mut();
        // SAFETY: `env` is the active JS thread's `napi_env`.
        let st = unsafe { napi::sys::napi_open_handle_scope(env, &mut scope) };
        if st != napi::sys::Status::napi_ok {
            clear_pending_exception(env);
            return Err(st);
        }
        Ok(Self { env, scope })
    }
}

impl Drop for RawHandleScope {
    fn drop(&mut self) {
        // SAFETY: `self.scope` was opened by `napi_open_handle_scope` on `self.env` and is
        // closed in strict LIFO order before returning to the enclosing scope.
        unsafe {
            let _ = napi::sys::napi_close_handle_scope(self.env, self.scope);
        }
    }
}

fn whole(name: &str, value: Option<f64>, least: f64) -> Result<Option<u64>, Code> {
    whole_bounded(name, value, least, MAX_SAFE_JS_INT)
}

fn whole_bounded(name: &str, value: Option<f64>, least: f64, most: f64) -> Result<Option<u64>, Code> {
    let most = most.min(MAX_SAFE_JS_INT);
    match value {
        None => Ok(None),
        Some(n) if n.is_finite() && n.fract() == 0.0 && n >= least && n <= most => Ok(Some(n as u64)),
        Some(n) => Err(bad_arg(format!("{name} must be a whole number in [{least}, {most}], got {n}"))),
    }
}

fn parse_build_policy(s: Option<&str>) -> Result<BuildPolicy, Code> {
    match s {
        None | Some("deferred") => Ok(BuildPolicy::DeferredWatermark),
        Some("eager") => Ok(BuildPolicy::EagerInSchemaChange),
        Some(other) => Err(bad_arg(format!("unknown buildPolicy '{other}' (expected deferred|eager)"))),
    }
}

fn parse_edge_dir(s: Option<&str>) -> Result<EdgeDir, Code> {
    match s {
        None | Some("out") => Ok(EdgeDir::Out),
        Some("in") => Ok(EdgeDir::In),
        Some("both") => Ok(EdgeDir::Both),
        Some(other) => Err(bad_arg(format!("unknown edge dir '{other}' (expected out|in|both)"))),
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Converts a raw N-API string handle to Rust `String` via UTF-16, rejecting unpaired surrogates.
fn strict_raw_str(raw_env: napi::sys::napi_env, raw_val: napi::sys::napi_value) -> Result<String, Code> {
    let mut len = 0usize;
    // SAFETY: `raw_env` and `raw_val` are valid string handles on the active JS thread.
    let st = unsafe { napi::sys::napi_get_value_string_utf16(raw_env, raw_val, std::ptr::null_mut(), 0, &mut len) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid string argument"));
    }
    let mut buf = vec![0u16; len + 1];
    let mut written = 0usize;
    // SAFETY: `buf` has capacity `len + 1` for UTF-16 units plus trailing NUL.
    let st =
        unsafe { napi::sys::napi_get_value_string_utf16(raw_env, raw_val, buf.as_mut_ptr(), buf.len(), &mut written) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid string argument"));
    }
    String::from_utf16(&buf[..written]).map_err(|_| bad_arg("string argument contains an unpaired UTF-16 surrogate"))
}

thread_local! {
    /// Per-env cached `napi_ref` to `globalThis.Object.prototype` so `is_plain_js_object` avoids
    /// `napi_get_global` + 2 named property lookups on every object. Cleaned up automatically by
    /// `napi_add_env_cleanup_hook` when each N-API env exits.
    static ENV_OBJECT_PROTO_REFS: std::cell::RefCell<std::collections::HashMap<usize, napi::sys::napi_ref>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

unsafe extern "C" fn cleanup_object_proto_ref(arg: *mut std::ffi::c_void) {
    let raw_env = arg as napi::sys::napi_env;
    let key = raw_env as usize;
    let removed = ENV_OBJECT_PROTO_REFS
        .try_with(|cell| cell.try_borrow_mut().ok().and_then(|mut m| m.remove(&key)))
        .ok()
        .flatten();
    if let Some(proto_ref) = removed {
        // SAFETY: `raw_env` is still alive during env cleanup hook execution and `proto_ref` was created on `raw_env`.
        let _ = unsafe { napi::sys::napi_delete_reference(raw_env, proto_ref) };
    }
}

fn cached_object_prototype(raw_env: napi::sys::napi_env) -> Option<napi::sys::napi_value> {
    let key = raw_env as usize;
    let cached_ref = ENV_OBJECT_PROTO_REFS.with(|cell| cell.borrow().get(&key).copied());
    if let Some(proto_ref) = cached_ref {
        let mut obj_proto = std::ptr::null_mut();
        // SAFETY: `proto_ref` is a valid strong ref created on `raw_env` and unregistered on env teardown.
        let st = unsafe { napi::sys::napi_get_reference_value(raw_env, proto_ref, &mut obj_proto) };
        if st == napi::sys::Status::napi_ok && !obj_proto.is_null() {
            return Some(obj_proto);
        }
        clear_pending_exception(raw_env);
        return None;
    }
    let mut global = std::ptr::null_mut();
    let mut obj_ctor = std::ptr::null_mut();
    let mut obj_proto = std::ptr::null_mut();
    if unsafe { napi::sys::napi_get_global(raw_env, &mut global) } == napi::sys::Status::napi_ok
        && unsafe { napi::sys::napi_get_named_property(raw_env, global, c"Object".as_ptr(), &mut obj_ctor) }
            == napi::sys::Status::napi_ok
        && unsafe { napi::sys::napi_get_named_property(raw_env, obj_ctor, c"prototype".as_ptr(), &mut obj_proto) }
            == napi::sys::Status::napi_ok
    {
        let mut proto_ref = std::ptr::null_mut();
        if unsafe { napi::sys::napi_create_reference(raw_env, obj_proto, 1, &mut proto_ref) }
            == napi::sys::Status::napi_ok
        {
            let hook_st = unsafe {
                napi::sys::napi_add_env_cleanup_hook(raw_env, Some(cleanup_object_proto_ref), raw_env.cast())
            };
            if hook_st == napi::sys::Status::napi_ok {
                ENV_OBJECT_PROTO_REFS.with(|cell| {
                    cell.borrow_mut().insert(key, proto_ref);
                });
            } else {
                let _ = unsafe { napi::sys::napi_delete_reference(raw_env, proto_ref) };
            }
        }
        return Some(obj_proto);
    }
    clear_pending_exception(raw_env);
    None
}

/// Returns `true` iff `raw_val` (already known to be a non-array `napi_object`) is a plain JS object
/// (`{}` or `Object.create(null)`, including cross-realm plain objects), rejecting built-in and exotic
/// objects (`Date`, `TypedArray`, `DataView`, `ArrayBuffer`, `Promise`, `RegExp`, `Map`, `Set`, class
/// instances, prototype-spoofed objects) without invoking any JS getters or user methods.
fn is_plain_js_object(raw_env: napi::sys::napi_env, raw_val: napi::sys::napi_value) -> Result<bool, Code> {
    macro_rules! reject_brand {
        ($check:path) => {{
            let mut flag = false;
            // SAFETY: `raw_env` and `raw_val` are valid on the current JS thread.
            let st = unsafe { $check(raw_env, raw_val, &mut flag) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to inspect JS object brand"));
            }
            if flag {
                return Ok(false);
            }
        }};
    }
    reject_brand!(napi::sys::napi_is_date);
    reject_brand!(napi::sys::napi_is_typedarray);
    reject_brand!(napi::sys::napi_is_dataview);
    reject_brand!(napi::sys::napi_is_arraybuffer);
    reject_brand!(napi::sys::napi_is_promise);

    let mut proto = std::ptr::null_mut();
    // SAFETY: `raw_val` is a JS object.
    let st = unsafe { napi::sys::napi_get_prototype(raw_env, raw_val, &mut proto) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("failed to inspect JS object prototype"));
    }
    let mut proto_type = napi::sys::ValueType::napi_undefined;
    let st = unsafe { napi::sys::napi_typeof(raw_env, proto, &mut proto_type) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("failed to inspect JS object prototype type"));
    }
    if proto_type == napi::sys::ValueType::napi_null {
        return Ok(true);
    }

    // Fast path: `proto === globalThis.Object.prototype` (cached per-env via `napi_ref`).
    if let Some(obj_proto) = cached_object_prototype(raw_env) {
        let mut eq = false;
        let st4 = unsafe { napi::sys::napi_strict_equals(raw_env, proto, obj_proto, &mut eq) };
        if st4 == napi::sys::Status::napi_ok && eq {
            return Ok(true);
        }
        clear_pending_exception(raw_env);
    }

    // Cross-realm plain object: its prototype is another realm's `Object.prototype` whose own
    // `[[Prototype]]` is `null` and which has own `hasOwnProperty`.
    let mut grand_proto = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_get_prototype(raw_env, proto, &mut grand_proto) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Ok(false);
    }
    let mut gp_type = napi::sys::ValueType::napi_undefined;
    let st = unsafe { napi::sys::napi_typeof(raw_env, grand_proto, &mut gp_type) };
    if st != napi::sys::Status::napi_ok || gp_type != napi::sys::ValueType::napi_null {
        clear_pending_exception(raw_env);
        return Ok(false);
    }
    let mut has_key_str = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_create_string_utf8(raw_env, c"hasOwnProperty".as_ptr(), 14, &mut has_key_str) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Ok(false);
    }
    let mut has_own = false;
    let st = unsafe { napi::sys::napi_has_own_property(raw_env, proto, has_key_str, &mut has_own) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Ok(false);
    }
    Ok(has_own)
}

/// Single audited N-API array extractor: enforces `napi_is_array`, hard `max_len` BEFORE allocation,
/// `.min(1024)` pre-allocation cap (defeating `new Array(0xffffffff)` OOM / SIGABRT), `RawHandleScope`
/// chunking, and `clear_pending_exception` on any hostile getter / Proxy trap.
fn extract_bounded_array<T>(
    raw_env: napi::sys::napi_env,
    raw_arr: napi::sys::napi_value,
    max_len: usize,
    label: &str,
    mut parse_elem: impl FnMut(napi::sys::napi_env, napi::sys::napi_value) -> Result<T, Code>,
) -> Result<Vec<T>, Code> {
    let mut is_arr = false;
    // SAFETY: `raw_env` and `raw_arr` are valid handles on the current JS thread.
    let st = unsafe { napi::sys::napi_is_array(raw_env, raw_arr, &mut is_arr) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg(format!("failed to inspect {label} array")));
    }
    if !is_arr {
        return Err(bad_arg(format!("{label} must be an Array")));
    }
    let mut len = 0u32;
    // SAFETY: `raw_arr` is a JS array.
    let st = unsafe { napi::sys::napi_get_array_length(raw_env, raw_arr, &mut len) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg(format!("failed to read {label} length")));
    }
    if (len as usize) > max_len {
        return Err(bad_arg(format!("{label} length {len} exceeds maximum {max_len}")));
    }
    let mut out = Vec::with_capacity((len as usize).min(1024));
    let mut idx = 0u32;
    while idx < len {
        let _scope = RawHandleScope::open(raw_env).map_err(|_| bad_arg("failed to open N-API handle scope"))?;
        let end = len.min(idx.saturating_add(HANDLE_SCOPE_CHUNK as u32));
        while idx < end {
            let mut elem = std::ptr::null_mut();
            // SAFETY: `idx < len` on JS array `raw_arr`.
            let st = unsafe { napi::sys::napi_get_element(raw_env, raw_arr, idx, &mut elem) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg(format!("failed to read {label} element at index {idx}")));
            }
            out.push(parse_elem(raw_env, elem)?);
            idx += 1;
        }
    }
    Ok(out)
}

fn parse_finite_f32(raw_env: napi::sys::napi_env, raw_val: napi::sys::napi_value) -> Result<f32, Code> {
    let mut vtype = napi::sys::ValueType::napi_undefined;
    // SAFETY: `raw_env` and `raw_val` are valid on the current JS thread.
    let st = unsafe { napi::sys::napi_typeof(raw_env, raw_val, &mut vtype) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("failed to inspect embedding component"));
    }
    if vtype != napi::sys::ValueType::napi_number {
        return Err(bad_arg("embedding components must be finite numbers"));
    }
    let mut f = 0.0f64;
    let st = unsafe { napi::sys::napi_get_value_double(raw_env, raw_val, &mut f) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("failed to read embedding component"));
    }
    if !f.is_finite() {
        return Err(bad_arg("embedding components must be finite numbers"));
    }
    let out = f as f32;
    if !out.is_finite() {
        return Err(bad_arg("embedding component overflows f32 range"));
    }
    Ok(out)
}

/// Strictly converts an arbitrary JS value into `serde_json::Value` using UTF-16 surrogate
/// validation on every string value and object property key, rejecting non-plain objects
/// (`Date`, `Uint8Array`, `RegExp`, `Map`, `Set`, class instances), skipping `undefined` object
/// properties, enforcing both depth and total node budgets, and normalizing safe whole numbers / BigInts cleanly.
fn js_to_strict_json(
    raw_env: napi::sys::napi_env,
    raw_val: napi::sys::napi_value,
    depth: usize,
    budget: &mut usize,
) -> Result<serde_json::Value, Code> {
    if depth > MAX_JS_JSON_DEPTH {
        return Err(bad_arg(format!("JSON nesting exceeds max depth {MAX_JS_JSON_DEPTH}")));
    }
    if *budget == 0 {
        return Err(bad_arg(format!("JSON payload exceeds max node count {MAX_JS_JSON_NODES}")));
    }
    *budget -= 1;
    let mut vtype = napi::sys::ValueType::napi_undefined;
    // SAFETY: `raw_env` and `raw_val` are valid handles on the current JS thread.
    let st = unsafe { napi::sys::napi_typeof(raw_env, raw_val, &mut vtype) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("failed to inspect JS argument type"));
    }
    match vtype {
        napi::sys::ValueType::napi_null | napi::sys::ValueType::napi_undefined => Ok(serde_json::Value::Null),
        napi::sys::ValueType::napi_boolean => {
            let mut b = false;
            // SAFETY: `raw_val` is a JS boolean.
            let st = unsafe { napi::sys::napi_get_value_bool(raw_env, raw_val, &mut b) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("invalid boolean argument"));
            }
            Ok(serde_json::Value::Bool(b))
        }
        napi::sys::ValueType::napi_number => {
            let mut f = 0.0f64;
            // SAFETY: `raw_val` is a JS number.
            let st = unsafe { napi::sys::napi_get_value_double(raw_env, raw_val, &mut f) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("invalid number argument"));
            }
            if !f.is_finite() {
                return Err(bad_arg("non-finite number (NaN/Infinity) is not valid JSON"));
            }
            if f.fract() == 0.0 {
                if (0.0..=MAX_SAFE_JS_INT).contains(&f) {
                    return Ok(serde_json::Value::Number(serde_json::Number::from(f as u64)));
                }
                if (-MAX_SAFE_JS_INT..0.0).contains(&f) {
                    return Ok(serde_json::Value::Number(serde_json::Number::from(f as i64)));
                }
            }
            serde_json::Number::from_f64(f)
                .map(serde_json::Value::Number)
                .ok_or_else(|| bad_arg("invalid number argument"))
        }
        napi::sys::ValueType::napi_bigint => {
            let mut i = 0i64;
            let mut lossless = false;
            // SAFETY: `raw_val` is a JS BigInt.
            let st = unsafe { napi::sys::napi_get_value_bigint_int64(raw_env, raw_val, &mut i, &mut lossless) };
            if st == napi::sys::Status::napi_ok && lossless {
                return Ok(serde_json::Value::Number(serde_json::Number::from(i)));
            }
            let mut u = 0u64;
            let st = unsafe { napi::sys::napi_get_value_bigint_uint64(raw_env, raw_val, &mut u, &mut lossless) };
            if st == napi::sys::Status::napi_ok && lossless {
                return Ok(serde_json::Value::Number(serde_json::Number::from(u)));
            }
            clear_pending_exception(raw_env);
            Err(bad_arg("BigInt value is outside 64-bit integer range"))
        }
        napi::sys::ValueType::napi_string => Ok(serde_json::Value::String(strict_raw_str(raw_env, raw_val)?)),
        napi::sys::ValueType::napi_object => {
            let mut is_arr = false;
            // SAFETY: `raw_val` is a JS object.
            let st = unsafe { napi::sys::napi_is_array(raw_env, raw_val, &mut is_arr) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to inspect JS object"));
            }
            if is_arr {
                let mut len = 0u32;
                // SAFETY: `raw_val` is a JS array.
                let st = unsafe { napi::sys::napi_get_array_length(raw_env, raw_val, &mut len) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(raw_env);
                    return Err(bad_arg("failed to read JS array length"));
                }
                if (len as usize) > *budget {
                    return Err(bad_arg(format!("JSON payload exceeds max node count {MAX_JS_JSON_NODES}")));
                }
                let mut items = Vec::with_capacity((len as usize).min(1024));
                let mut idx = 0u32;
                while idx < len {
                    let _scope =
                        RawHandleScope::open(raw_env).map_err(|_| bad_arg("failed to open N-API handle scope"))?;
                    let end = len.min(idx.saturating_add(HANDLE_SCOPE_CHUNK as u32));
                    while idx < end {
                        let mut elem = std::ptr::null_mut();
                        // SAFETY: `idx < len` on JS array `raw_val`.
                        let st = unsafe { napi::sys::napi_get_element(raw_env, raw_val, idx, &mut elem) };
                        if st != napi::sys::Status::napi_ok {
                            clear_pending_exception(raw_env);
                            return Err(bad_arg("failed to read JS array element"));
                        }
                        items.push(js_to_strict_json(raw_env, elem, depth + 1, budget)?);
                        idx += 1;
                    }
                }
                return Ok(serde_json::Value::Array(items));
            }
            if !is_plain_js_object(raw_env, raw_val)? {
                return Err(bad_arg("non-plain object is not valid JSON"));
            }
            let mut keys_arr = std::ptr::null_mut();
            // SAFETY: `raw_val` is a JS object; enumerate own enumerable string keys.
            let st = unsafe {
                napi::sys::napi_get_all_property_names(
                    raw_env,
                    raw_val,
                    napi::sys::KeyCollectionMode::own_only,
                    napi::sys::KeyFilter::enumerable | napi::sys::KeyFilter::skip_symbols,
                    napi::sys::KeyConversion::numbers_to_strings,
                    &mut keys_arr,
                )
            };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to enumerate JS object properties"));
            }
            let mut len = 0u32;
            // SAFETY: `keys_arr` is a JS array returned by `napi_get_all_property_names`.
            let st = unsafe { napi::sys::napi_get_array_length(raw_env, keys_arr, &mut len) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to read JS object property count"));
            }
            if (len as usize) > *budget {
                return Err(bad_arg(format!("JSON payload exceeds max node count {MAX_JS_JSON_NODES}")));
            }
            let mut map = serde_json::Map::with_capacity((len as usize).min(64));
            let mut idx = 0u32;
            while idx < len {
                let _scope = RawHandleScope::open(raw_env).map_err(|_| bad_arg("failed to open N-API handle scope"))?;
                let end = len.min(idx.saturating_add(HANDLE_SCOPE_CHUNK as u32));
                while idx < end {
                    let mut key_raw = std::ptr::null_mut();
                    // SAFETY: `idx < len` on `keys_arr`.
                    let st = unsafe { napi::sys::napi_get_element(raw_env, keys_arr, idx, &mut key_raw) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(bad_arg("failed to read JS object property name"));
                    }
                    let key_str = strict_raw_str(raw_env, key_raw)?;
                    let mut val_raw = std::ptr::null_mut();
                    // SAFETY: `raw_val` is a JS object and `key_raw` is a JS string key.
                    let st = unsafe { napi::sys::napi_get_property(raw_env, raw_val, key_raw, &mut val_raw) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(bad_arg(format!("failed to read property '{key_str}'")));
                    }
                    let mut elem_type = napi::sys::ValueType::napi_undefined;
                    let st = unsafe { napi::sys::napi_typeof(raw_env, val_raw, &mut elem_type) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(bad_arg(format!("failed to inspect property '{key_str}'")));
                    }
                    if elem_type != napi::sys::ValueType::napi_undefined {
                        let val_json = js_to_strict_json(raw_env, val_raw, depth + 1, budget)?;
                        map.insert(key_str, val_json);
                    } else {
                        if *budget == 0 {
                            return Err(bad_arg(format!("JSON payload exceeds max node count {MAX_JS_JSON_NODES}")));
                        }
                        *budget -= 1;
                    }
                    idx += 1;
                }
            }
            Ok(serde_json::Value::Object(map))
        }
        _ => Err(bad_arg("unsupported JS value type in JSON argument")),
    }
}

/// Depth-bounded `serde_json::Value -> napi_value` serializer without `napi-rs`'s 1M total-node cap
/// (so `>= 1 MB` `bytes` fields and large multi-row query results materialize cleanly) while
/// preserving exact JS `number` vs `BigInt` fidelity for 64-bit integers.
fn json_value_to_raw(
    raw_env: napi::sys::napi_env,
    val: &serde_json::Value,
    depth: usize,
) -> napi::Result<napi::sys::napi_value> {
    if depth > MAX_JS_JSON_DEPTH {
        return Err(napi::Error::from_reason(format!("JSON nesting exceeds max depth {MAX_JS_JSON_DEPTH}")));
    }
    let mut out = std::ptr::null_mut();
    let st = match val {
        serde_json::Value::Null => {
            // SAFETY: `raw_env` is active on the current JS thread.
            unsafe { napi::sys::napi_get_null(raw_env, &mut out) }
        }
        serde_json::Value::Bool(b) => {
            // SAFETY: `raw_env` is active on the current JS thread.
            unsafe { napi::sys::napi_get_boolean(raw_env, *b, &mut out) }
        }
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if (-MAX_SAFE_JS_I64..=MAX_SAFE_JS_I64).contains(&i) {
                    // SAFETY: `raw_env` is active; `i` is exactly representable as IEEE 754 `f64`.
                    unsafe { napi::sys::napi_create_double(raw_env, i as f64, &mut out) }
                } else {
                    // SAFETY: `raw_env` is active; `|i| > 2^53 - 1` crosses as lossless JS BigInt.
                    unsafe { napi::sys::napi_create_bigint_int64(raw_env, i, &mut out) }
                }
            } else if let Some(u) = n.as_u64() {
                if u <= MAX_SAFE_JS_U64 {
                    // SAFETY: `raw_env` is active; `u` is exactly representable as IEEE 754 `f64`.
                    unsafe { napi::sys::napi_create_double(raw_env, u as f64, &mut out) }
                } else {
                    // SAFETY: `raw_env` is active; `u > 2^53 - 1` crosses as lossless JS BigInt.
                    unsafe { napi::sys::napi_create_bigint_uint64(raw_env, u, &mut out) }
                }
            } else {
                // SAFETY: `raw_env` is active.
                unsafe { napi::sys::napi_create_double(raw_env, n.as_f64().unwrap_or(f64::NAN), &mut out) }
            }
        }
        serde_json::Value::String(s) => {
            // SAFETY: `s` is valid UTF-8 and `raw_env` is active.
            unsafe { napi::sys::napi_create_string_utf8(raw_env, s.as_ptr().cast(), s.len() as isize, &mut out) }
        }
        serde_json::Value::Array(items) => {
            // SAFETY: `raw_env` is active.
            let st = unsafe { napi::sys::napi_create_array_with_length(raw_env, items.len(), &mut out) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(napi::Error::from_reason("failed to allocate JS array"));
            }
            for (chunk_idx, chunk) in items.chunks(HANDLE_SCOPE_CHUNK).enumerate() {
                let _scope = RawHandleScope::open(raw_env)
                    .map_err(|_| napi::Error::from_reason("failed to open N-API handle scope"))?;
                let base = chunk_idx * HANDLE_SCOPE_CHUNK;
                for (offset, item) in chunk.iter().enumerate() {
                    let elem = json_value_to_raw(raw_env, item, depth + 1)?;
                    let idx_u32 = u32::try_from(base + offset)
                        .map_err(|_| napi::Error::from_reason("JS array length exceeds u32::MAX"))?;
                    // SAFETY: `out` is a freshly created JS array in the outer scope and `elem` is valid.
                    let st = unsafe { napi::sys::napi_set_element(raw_env, out, idx_u32, elem) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(napi::Error::from_reason("failed to set JS array element"));
                    }
                }
            }
            napi::sys::Status::napi_ok
        }
        serde_json::Value::Object(map) => {
            // SAFETY: `raw_env` is active.
            let st = unsafe { napi::sys::napi_create_object(raw_env, &mut out) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(napi::Error::from_reason("failed to allocate JS object"));
            }
            let mut iter = map.iter();
            loop {
                let _scope = RawHandleScope::open(raw_env)
                    .map_err(|_| napi::Error::from_reason("failed to open N-API handle scope"))?;
                let mut processed = 0usize;
                for (k, v) in iter.by_ref().take(HANDLE_SCOPE_CHUNK) {
                    processed += 1;
                    let prop_val = json_value_to_raw(raw_env, v, depth + 1)?;
                    set_own_prop_utf8(raw_env, out, k, prop_val)?;
                }
                if processed < HANDLE_SCOPE_CHUNK {
                    break;
                }
            }
            napi::sys::Status::napi_ok
        }
    };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to materialize JS value"));
    }
    Ok(out)
}

/// Unified `serde_json::Value -> napi::Unknown` converter used by every N-API surface (sync, async,
/// and `beforeCommit` hooks) so finite JSON integers `> u32::MAX` (timestamps, `mapSizeBytes`, safe
/// integers like `5e9`) consistently cross as JS `number` matching `.d.ts` and `JSON.stringify`,
/// `|i| > 2^53 - 1` crosses as lossless JS `BigInt`, and large `bytes`/row payloads never hit a
/// 1M total-node cap.
pub(crate) fn json_value_to_js(env: &Env, val: serde_json::Value) -> napi::Result<Unknown<'static>> {
    let raw = json_value_to_raw(env.raw(), &val, 0)?;
    // SAFETY: `raw` was produced on `env.raw()` by `json_value_to_raw`.
    unsafe { Unknown::from_napi_value(env.raw(), raw) }
}

fn to_js_json(env: &Env, v: &impl serde::Serialize) -> Result<Unknown<'static>, Code> {
    let val = serde_json::to_value(v)
        .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), format!("serialize failed: {e}")))?;
    json_value_to_js(env, val).map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))
}

/// Losslessly converts a JS query literal value into a `CanonicalValue` (matching `client.js`
/// `WireWriter.value()`): genuine `Date` -> `Timestamp`, genuine `Uint8Array` -> `Bytes` (one memcpy),
/// finite numbers -> `Int`/`Float`, signed i64 `BigInt` -> `Int`, strict UTF-16 `string` -> `String`,
/// `null`/`undefined` -> `Null`, arrays -> `Array`, plain objects -> `Object`; rejects `Invalid Date`,
/// non-Uint8Array TypedArrays, `RegExp`/`Map`/`Set`/class instances, `__proto__`, lone surrogates,
/// and depth/node limits.
fn js_to_canonical_value(
    raw_env: napi::sys::napi_env,
    raw_val: napi::sys::napi_value,
    depth: usize,
    budget: &mut usize,
) -> Result<CanonicalValue, Code> {
    if depth > elmdb_wire::MAX_VALUE_DEPTH {
        return Err(bad_arg(format!("query value nesting exceeds max depth {}", elmdb_wire::MAX_VALUE_DEPTH)));
    }
    if *budget == 0 {
        return Err(bad_arg(format!("query payload exceeds max node count {MAX_JS_JSON_NODES}")));
    }
    *budget -= 1;
    let mut vtype = napi::sys::ValueType::napi_undefined;
    let st = unsafe { napi::sys::napi_typeof(raw_env, raw_val, &mut vtype) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("failed to inspect JS query value type"));
    }
    match vtype {
        napi::sys::ValueType::napi_null | napi::sys::ValueType::napi_undefined => Ok(CanonicalValue::Null),
        napi::sys::ValueType::napi_boolean => {
            let mut b = false;
            let st = unsafe { napi::sys::napi_get_value_bool(raw_env, raw_val, &mut b) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("invalid boolean query value"));
            }
            Ok(CanonicalValue::Bool(b))
        }
        napi::sys::ValueType::napi_number => {
            let mut f = 0.0f64;
            let st = unsafe { napi::sys::napi_get_value_double(raw_env, raw_val, &mut f) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("invalid numeric query value"));
            }
            if !f.is_finite() {
                return Err(bad_arg("non-finite number (NaN/Infinity) is not a valid query value"));
            }
            let norm = if f == 0.0 { 0.0 } else { f };
            if norm.fract() == 0.0 && (-MAX_SAFE_JS_INT..=MAX_SAFE_JS_INT).contains(&norm) {
                Ok(CanonicalValue::Int(norm as i64))
            } else {
                Ok(CanonicalValue::Float(norm))
            }
        }
        napi::sys::ValueType::napi_bigint => {
            let mut i = 0i64;
            let mut lossless = false;
            let st = unsafe { napi::sys::napi_get_value_bigint_int64(raw_env, raw_val, &mut i, &mut lossless) };
            if st == napi::sys::Status::napi_ok && lossless {
                return Ok(CanonicalValue::Int(i));
            }
            clear_pending_exception(raw_env);
            Err(bad_arg("BigInt query value is outside signed 64-bit integer range"))
        }
        napi::sys::ValueType::napi_string => Ok(CanonicalValue::String(strict_raw_str(raw_env, raw_val)?)),
        napi::sys::ValueType::napi_object => {
            // 1. Genuine JS `Date` (including cross-realm `Date`, rejecting spoofed prototypes).
            let mut is_date = false;
            let st = unsafe { napi::sys::napi_is_date(raw_env, raw_val, &mut is_date) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to inspect JS Date"));
            }
            if is_date {
                let mut ms = 0.0f64;
                let st = unsafe { napi::sys::napi_get_date_value(raw_env, raw_val, &mut ms) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(raw_env);
                    return Err(bad_arg("failed to read JS Date timestamp"));
                }
                if !ms.is_finite() {
                    return Err(bad_arg("Invalid Date passed as query value"));
                }
                return Ok(CanonicalValue::Timestamp { ms: ms.trunc() as i64, ns: 0 });
            }

            // 2. Genuine JS `Uint8Array` (including Node `Buffer` and cross-realm `Uint8Array`).
            let mut is_ta = false;
            let st = unsafe { napi::sys::napi_is_typedarray(raw_env, raw_val, &mut is_ta) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to inspect JS TypedArray"));
            }
            if is_ta {
                let mut ta_type = napi::sys::TypedarrayType::uint8_array;
                let mut len = 0usize;
                let mut data_ptr = std::ptr::null_mut();
                let mut ab = std::ptr::null_mut();
                let mut byte_offset = 0usize;
                let st = unsafe {
                    napi::sys::napi_get_typedarray_info(
                        raw_env,
                        raw_val,
                        &mut ta_type,
                        &mut len,
                        &mut data_ptr,
                        &mut ab,
                        &mut byte_offset,
                    )
                };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(raw_env);
                    return Err(bad_arg("failed to read JS TypedArray info"));
                }
                if ta_type != napi::sys::TypedarrayType::uint8_array {
                    return Err(bad_arg("only Uint8Array is supported for binary query values"));
                }
                if len > MAX_FILTER_BYTES {
                    return Err(bad_arg(format!("binary query value exceeds maximum {MAX_FILTER_BYTES} bytes")));
                }
                let bytes = if len == 0 {
                    Vec::new()
                } else {
                    if data_ptr.is_null() {
                        return Err(bad_arg("detached or invalid Uint8Array"));
                    }
                    // SAFETY: `napi_get_typedarray_info` succeeded for `napi_uint8_array` with `len > 0`
                    // and `data_ptr` already points to `buffer + byte_offset` for `len` bytes.
                    unsafe { std::slice::from_raw_parts(data_ptr.cast::<u8>(), len).to_vec() }
                };
                return Ok(CanonicalValue::Bytes(bytes));
            }

            // 3. JS `Array`.
            let mut is_arr = false;
            let st = unsafe { napi::sys::napi_is_array(raw_env, raw_val, &mut is_arr) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to inspect JS array"));
            }
            if is_arr {
                let cap = *budget;
                let items = extract_bounded_array(raw_env, raw_val, cap, "query array", |env, elem| {
                    js_to_canonical_value(env, elem, depth + 1, budget)
                })?;
                return Ok(CanonicalValue::Array(items));
            }

            // 4. Plain JS object only (rejects RegExp, Map, Set, class instances, spoofed prototypes).
            if !is_plain_js_object(raw_env, raw_val)? {
                return Err(bad_arg("non-plain object is not a supported query value"));
            }
            let mut keys_arr = std::ptr::null_mut();
            let st = unsafe {
                napi::sys::napi_get_all_property_names(
                    raw_env,
                    raw_val,
                    napi::sys::KeyCollectionMode::own_only,
                    napi::sys::KeyFilter::enumerable | napi::sys::KeyFilter::skip_symbols,
                    napi::sys::KeyConversion::numbers_to_strings,
                    &mut keys_arr,
                )
            };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to enumerate JS object properties"));
            }
            let cap = *budget;
            let mut entries: Vec<(String, CanonicalValue)> = Vec::new();
            let raw_keys = extract_bounded_array(raw_env, keys_arr, cap, "query object keys", |env, key_raw| {
                let key_str = strict_raw_str(env, key_raw)?;
                if key_str == "__proto__" {
                    return Err(bad_arg("reserved key '__proto__' is not permitted"));
                }
                let mut val_raw = std::ptr::null_mut();
                let st = unsafe { napi::sys::napi_get_property(env, raw_val, key_raw, &mut val_raw) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(env);
                    return Err(bad_arg(format!("failed to read property '{key_str}'")));
                }
                let mut elem_type = napi::sys::ValueType::napi_undefined;
                let st = unsafe { napi::sys::napi_typeof(env, val_raw, &mut elem_type) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(env);
                    return Err(bad_arg(format!("failed to inspect property '{key_str}'")));
                }
                if elem_type == napi::sys::ValueType::napi_undefined {
                    if *budget == 0 {
                        return Err(bad_arg(format!("query payload exceeds max node count {MAX_JS_JSON_NODES}")));
                    }
                    *budget -= 1;
                    Ok(None)
                } else {
                    Ok(Some((key_str, js_to_canonical_value(env, val_raw, depth + 1, budget)?)))
                }
            })?;
            for pair in raw_keys.into_iter().flatten() {
                entries.push(pair);
            }
            CanonicalValue::object(entries).map_err(to_js)
        }
        _ => Err(bad_arg("unsupported JS value type in query value")),
    }
}

/// Helper to read an own enumerable property from a plain JS object by UTF-8 name, returning
/// `Ok(None)` if absent or `undefined` (or not an own property).
fn get_own_prop_raw(
    raw_env: napi::sys::napi_env,
    raw_obj: napi::sys::napi_value,
    name: &str,
) -> Result<Option<napi::sys::napi_value>, Code> {
    let mut key_val = std::ptr::null_mut();
    let st =
        unsafe { napi::sys::napi_create_string_utf8(raw_env, name.as_ptr().cast(), name.len() as isize, &mut key_val) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg(format!("failed to allocate key '{name}'")));
    }
    let mut has_own = false;
    let st = unsafe { napi::sys::napi_has_own_property(raw_env, raw_obj, key_val, &mut has_own) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg(format!("failed to check property '{name}'")));
    }
    if !has_own {
        return Ok(None);
    }
    let mut val_raw = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_get_property(raw_env, raw_obj, key_val, &mut val_raw) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg(format!("failed to read property '{name}'")));
    }
    let mut vtype = napi::sys::ValueType::napi_undefined;
    let st = unsafe { napi::sys::napi_typeof(raw_env, val_raw, &mut vtype) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg(format!("failed to inspect property '{name}'")));
    }
    if vtype == napi::sys::ValueType::napi_undefined { Ok(None) } else { Ok(Some(val_raw)) }
}

/// Converts a JS `QueryFilter` object into structural JSON while extracting every filter literal
/// (`eq.value`, `ne.value`, `in.values[*]`, `range.low[0]` THEN `range.high[0]`, recursively through
/// `and`/`or`/`not`) in exact canonical traversal order via `js_to_canonical_value`.
fn js_to_query_filter_with_literals(
    raw_env: napi::sys::napi_env,
    raw_val: napi::sys::napi_value,
    literals: &mut Vec<CanonicalValue>,
    depth: usize,
    budget: &mut usize,
) -> Result<serde_json::Value, Code> {
    if depth > MAX_JS_JSON_DEPTH {
        return Err(bad_arg(format!("JSON nesting exceeds max depth {MAX_JS_JSON_DEPTH}")));
    }
    if *budget == 0 {
        return Err(bad_arg(format!("JSON payload exceeds max node count {MAX_JS_JSON_NODES}")));
    }
    *budget -= 1;
    let mut vtype = napi::sys::ValueType::napi_undefined;
    let st = unsafe { napi::sys::napi_typeof(raw_env, raw_val, &mut vtype) };
    if st != napi::sys::Status::napi_ok || vtype != napi::sys::ValueType::napi_object {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid query filter: expected plain object"));
    }
    let mut is_arr = false;
    let st = unsafe { napi::sys::napi_is_array(raw_env, raw_val, &mut is_arr) };
    if st != napi::sys::Status::napi_ok || is_arr || !is_plain_js_object(raw_env, raw_val)? {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid query filter: expected plain object"));
    }

    let op_raw =
        get_own_prop_raw(raw_env, raw_val, "op")?.ok_or_else(|| bad_arg("invalid query filter: missing 'op'"))?;
    let op = strict_raw_str(raw_env, op_raw)?;

    let mut map = serde_json::Map::new();
    map.insert("op".into(), serde_json::Value::String(op.clone()));

    match op.as_str() {
        "eq" | "ne" => {
            if let Some(f_raw) = get_own_prop_raw(raw_env, raw_val, "field")? {
                map.insert("field".into(), js_to_strict_json(raw_env, f_raw, depth + 1, budget)?);
            }
            if let Some(v_raw) = get_own_prop_raw(raw_env, raw_val, "value")? {
                let cv = js_to_canonical_value(raw_env, v_raw, 0, budget)?;
                literals.push(cv);
                map.insert("value".into(), serde_json::Value::Null);
            }
        }
        "in" => {
            if let Some(f_raw) = get_own_prop_raw(raw_env, raw_val, "field")? {
                map.insert("field".into(), js_to_strict_json(raw_env, f_raw, depth + 1, budget)?);
            }
            if let Some(vs_raw) = get_own_prop_raw(raw_env, raw_val, "values")? {
                let cap = *budget;
                let vals = extract_bounded_array(raw_env, vs_raw, cap, "in filter values", |env, elem| {
                    js_to_canonical_value(env, elem, 0, budget)
                })?;
                let placeholders = vec![serde_json::Value::Null; vals.len()];
                literals.extend(vals);
                map.insert("values".into(), serde_json::Value::Array(placeholders));
            }
        }
        "range" => {
            if let Some(f_raw) = get_own_prop_raw(raw_env, raw_val, "field")? {
                map.insert("field".into(), js_to_strict_json(raw_env, f_raw, depth + 1, budget)?);
            }
            // Extract `low` strictly BEFORE `high` to match `compile_filter` traversal order!
            for bound_key in ["low", "high"] {
                if let Some(b_raw) = get_own_prop_raw(raw_env, raw_val, bound_key)? {
                    let mut bt = napi::sys::ValueType::napi_undefined;
                    let st = unsafe { napi::sys::napi_typeof(raw_env, b_raw, &mut bt) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(bad_arg(format!("invalid range '{bound_key}'")));
                    }
                    if bt == napi::sys::ValueType::napi_null {
                        map.insert(bound_key.into(), serde_json::Value::Null);
                    } else {
                        // Parse elements into owned Rust values *inside* `extract_bounded_array`'s
                        // `RawHandleScope` so no raw `napi_value` escapes a closed handle scope.
                        enum RangeSlot {
                            Val(CanonicalValue),
                            Inc(serde_json::Value),
                        }
                        let mut slot_idx = 0usize;
                        let parsed_pair = extract_bounded_array(raw_env, b_raw, 2, bound_key, |env, elem| {
                            let res = if slot_idx == 0 {
                                RangeSlot::Val(js_to_canonical_value(env, elem, 0, budget)?)
                            } else {
                                RangeSlot::Inc(js_to_strict_json(env, elem, depth + 1, budget)?)
                            };
                            slot_idx += 1;
                            Ok(res)
                        })?;
                        if parsed_pair.len() != 2 {
                            return Err(bad_arg(format!("range '{bound_key}' must be a [value, inclusive] tuple")));
                        }
                        let mut iter = parsed_pair.into_iter();
                        let (Some(RangeSlot::Val(cv)), Some(RangeSlot::Inc(inc))) = (iter.next(), iter.next()) else {
                            return Err(bad_arg(format!("range '{bound_key}' must be a [value, inclusive] tuple")));
                        };
                        literals.push(cv);
                        map.insert(bound_key.into(), serde_json::Value::Array(vec![serde_json::Value::Null, inc]));
                    }
                }
            }
        }
        "and" | "or" => {
            if let Some(fs_raw) = get_own_prop_raw(raw_env, raw_val, "filters")? {
                let cap = *budget;
                let sub = extract_bounded_array(raw_env, fs_raw, cap, "compound filters", |env, elem| {
                    js_to_query_filter_with_literals(env, elem, literals, depth + 1, budget)
                })?;
                map.insert("filters".into(), serde_json::Value::Array(sub));
            }
        }
        "not" => {
            if let Some(f_raw) = get_own_prop_raw(raw_env, raw_val, "filter")? {
                let sub = js_to_query_filter_with_literals(raw_env, f_raw, literals, depth + 1, budget)?;
                map.insert("filter".into(), sub);
            }
        }
        _ => {
            return js_to_strict_json(raw_env, raw_val, depth, budget);
        }
    }
    Ok(serde_json::Value::Object(map))
}

fn js_to_query_step_with_literals(
    raw_env: napi::sys::napi_env,
    raw_val: napi::sys::napi_value,
    literals: &mut Vec<CanonicalValue>,
    depth: usize,
    budget: &mut usize,
) -> Result<serde_json::Value, Code> {
    if depth > MAX_JS_JSON_DEPTH {
        return Err(bad_arg(format!("JSON nesting exceeds max depth {MAX_JS_JSON_DEPTH}")));
    }
    let mut vtype = napi::sys::ValueType::napi_undefined;
    let st = unsafe { napi::sys::napi_typeof(raw_env, raw_val, &mut vtype) };
    if st != napi::sys::Status::napi_ok || vtype != napi::sys::ValueType::napi_object {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid query step: expected plain object"));
    }
    let mut is_arr = false;
    let st = unsafe { napi::sys::napi_is_array(raw_env, raw_val, &mut is_arr) };
    if st != napi::sys::Status::napi_ok || is_arr || !is_plain_js_object(raw_env, raw_val)? {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid query step: expected plain object"));
    }
    let Some(kind_raw) = get_own_prop_raw(raw_env, raw_val, "kind")? else {
        return js_to_strict_json(raw_env, raw_val, depth, budget);
    };
    let kind = strict_raw_str(raw_env, kind_raw)?;
    match kind.as_str() {
        "filter" => {
            let mut map = serde_json::Map::new();
            map.insert("kind".into(), serde_json::Value::String(kind));
            if let Some(expr_raw) = get_own_prop_raw(raw_env, raw_val, "expr")? {
                let expr_json = js_to_query_filter_with_literals(raw_env, expr_raw, literals, depth + 1, budget)?;
                map.insert("expr".into(), expr_json);
            }
            Ok(serde_json::Value::Object(map))
        }
        "orderSlice" => {
            let mut keys_arr = std::ptr::null_mut();
            let st = unsafe {
                napi::sys::napi_get_all_property_names(
                    raw_env,
                    raw_val,
                    napi::sys::KeyCollectionMode::own_only,
                    napi::sys::KeyFilter::enumerable | napi::sys::KeyFilter::skip_symbols,
                    napi::sys::KeyConversion::numbers_to_strings,
                    &mut keys_arr,
                )
            };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(bad_arg("failed to enumerate orderSlice properties"));
            }
            let cap = *budget;
            let mut map = serde_json::Map::new();
            let mut deferred_after_val: Option<CanonicalValue> = None;
            let _ = extract_bounded_array(raw_env, keys_arr, cap, "orderSlice keys", |env, key_raw| {
                let key_str = strict_raw_str(env, key_raw)?;
                let mut val_raw = std::ptr::null_mut();
                let st = unsafe { napi::sys::napi_get_property(env, raw_val, key_raw, &mut val_raw) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(env);
                    return Err(bad_arg(format!("failed to read property '{key_str}'")));
                }
                let mut et = napi::sys::ValueType::napi_undefined;
                let st = unsafe { napi::sys::napi_typeof(env, val_raw, &mut et) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(env);
                    return Err(bad_arg(format!("failed to inspect property '{key_str}'")));
                }
                if et == napi::sys::ValueType::napi_undefined {
                    if *budget == 0 {
                        return Err(bad_arg(format!("JSON payload exceeds max node count {MAX_JS_JSON_NODES}")));
                    }
                    *budget -= 1;
                    return Ok(());
                }
                if key_str == "afterValue" {
                    if et == napi::sys::ValueType::napi_null {
                        map.insert(key_str, serde_json::Value::Null);
                    } else {
                        // Parse into owned `CanonicalValue` BEFORE `extract_bounded_array`'s handle scope closes!
                        deferred_after_val = Some(js_to_canonical_value(env, val_raw, 0, budget)?);
                    }
                } else {
                    map.insert(key_str, js_to_strict_json(env, val_raw, depth + 1, budget)?);
                }
                Ok(())
            })?;
            if let Some(cv) = deferred_after_val {
                literals.push(cv);
                // Non-null placeholder ensures `serde_json::from_value` sets `after_value = Some(...)`
                // so `compile_query_spec_canonical` consumes the canonical literal cleanly.
                map.insert("afterValue".into(), serde_json::Value::Bool(true));
            }
            Ok(serde_json::Value::Object(map))
        }
        _ => js_to_strict_json(raw_env, raw_val, depth, budget),
    }
}

/// Lossless `CanonicalValue -> napi_value` serializer: emits genuine JS `Date` for `Timestamp`,
/// contiguous JS `Uint8Array` for `Bytes` (single allocation + memcpy, zero 16M-element JSON blowup),
/// safe `number` / lossless `BigInt` for `Int`, and `RawHandleScope`-chunked Arrays/Objects.
fn canonical_value_to_raw(
    raw_env: napi::sys::napi_env,
    val: &CanonicalValue,
    depth: usize,
) -> napi::Result<napi::sys::napi_value> {
    if depth > MAX_JS_JSON_DEPTH {
        return Err(napi::Error::from_reason(format!("value nesting exceeds max depth {MAX_JS_JSON_DEPTH}")));
    }
    let mut out = std::ptr::null_mut();
    let st = match val {
        CanonicalValue::Null => unsafe { napi::sys::napi_get_null(raw_env, &mut out) },
        CanonicalValue::Bool(b) => unsafe { napi::sys::napi_get_boolean(raw_env, *b, &mut out) },
        CanonicalValue::Int(i) => {
            if (-MAX_SAFE_JS_I64..=MAX_SAFE_JS_I64).contains(i) {
                unsafe { napi::sys::napi_create_double(raw_env, *i as f64, &mut out) }
            } else {
                unsafe { napi::sys::napi_create_bigint_int64(raw_env, *i, &mut out) }
            }
        }
        CanonicalValue::Float(f) => unsafe { napi::sys::napi_create_double(raw_env, *f, &mut out) },
        CanonicalValue::Timestamp { ms, .. } => unsafe { napi::sys::napi_create_date(raw_env, *ms as f64, &mut out) },
        CanonicalValue::String(s) | CanonicalValue::DanglingRef(s) => unsafe {
            napi::sys::napi_create_string_utf8(raw_env, s.as_ptr().cast(), s.len() as isize, &mut out)
        },
        CanonicalValue::EntityRef(k) => {
            let s = format!("__entity_key:{k}");
            unsafe { napi::sys::napi_create_string_utf8(raw_env, s.as_ptr().cast(), s.len() as isize, &mut out) }
        }
        CanonicalValue::Bytes(b) => {
            let mut data_ptr = std::ptr::null_mut();
            let mut ab = std::ptr::null_mut();
            let st = unsafe { napi::sys::napi_create_arraybuffer(raw_env, b.len(), &mut data_ptr, &mut ab) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(napi::Error::from_reason("failed to allocate ArrayBuffer for Bytes"));
            }
            if !b.is_empty() {
                if data_ptr.is_null() {
                    return Err(napi::Error::from_reason("null ArrayBuffer backing store"));
                }
                // SAFETY: `napi_create_arraybuffer` allocated `b.len()` writable bytes at `data_ptr`.
                unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), data_ptr.cast::<u8>(), b.len()) };
            }
            unsafe {
                napi::sys::napi_create_typedarray(
                    raw_env,
                    napi::sys::TypedarrayType::uint8_array,
                    b.len(),
                    ab,
                    0,
                    &mut out,
                )
            }
        }
        CanonicalValue::Array(items) => {
            let st = unsafe { napi::sys::napi_create_array_with_length(raw_env, items.len(), &mut out) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(napi::Error::from_reason("failed to allocate JS array"));
            }
            for (chunk_idx, chunk) in items.chunks(HANDLE_SCOPE_CHUNK).enumerate() {
                let _scope = RawHandleScope::open(raw_env)
                    .map_err(|_| napi::Error::from_reason("failed to open N-API handle scope"))?;
                let base = chunk_idx * HANDLE_SCOPE_CHUNK;
                for (offset, item) in chunk.iter().enumerate() {
                    let elem = canonical_value_to_raw(raw_env, item, depth + 1)?;
                    let idx_u32 = u32::try_from(base + offset)
                        .map_err(|_| napi::Error::from_reason("JS array length exceeds u32::MAX"))?;
                    let st = unsafe { napi::sys::napi_set_element(raw_env, out, idx_u32, elem) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(napi::Error::from_reason("failed to set JS array element"));
                    }
                }
            }
            napi::sys::Status::napi_ok
        }
        CanonicalValue::Object(entries) => {
            let st = unsafe { napi::sys::napi_create_object(raw_env, &mut out) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(napi::Error::from_reason("failed to allocate JS object"));
            }
            for chunk in entries.chunks(HANDLE_SCOPE_CHUNK) {
                let _scope = RawHandleScope::open(raw_env)
                    .map_err(|_| napi::Error::from_reason("failed to open N-API handle scope"))?;
                for (k, v) in chunk {
                    let prop_val = canonical_value_to_raw(raw_env, v, depth + 1)?;
                    set_own_prop_utf8(raw_env, out, k, prop_val)?;
                }
            }
            napi::sys::Status::napi_ok
        }
    };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to materialize canonical JS value"));
    }
    Ok(out)
}

fn set_own_prop_utf8(
    raw_env: napi::sys::napi_env,
    obj: napi::sys::napi_value,
    key: &str,
    val: napi::sys::napi_value,
) -> napi::Result<()> {
    let mut key_val = std::ptr::null_mut();
    let st =
        unsafe { napi::sys::napi_create_string_utf8(raw_env, key.as_ptr().cast(), key.len() as isize, &mut key_val) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to allocate JS property key"));
    }
    // Use `napi_define_properties` when key == "__proto__" to prevent prototype mutation.
    if key == "__proto__" {
        let desc = napi::sys::napi_property_descriptor {
            utf8name: std::ptr::null(),
            name: key_val,
            method: None,
            getter: None,
            setter: None,
            value: val,
            attributes: napi::sys::PropertyAttributes::writable
                | napi::sys::PropertyAttributes::enumerable
                | napi::sys::PropertyAttributes::configurable,
            data: std::ptr::null_mut(),
        };
        let st = unsafe { napi::sys::napi_define_properties(raw_env, obj, 1, &desc) };
        if st != napi::sys::Status::napi_ok {
            clear_pending_exception(raw_env);
            return Err(napi::Error::from_reason("failed to define own property"));
        }
        return Ok(());
    }
    let st = unsafe { napi::sys::napi_set_property(raw_env, obj, key_val, val) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to set JS object property"));
    }
    Ok(())
}

fn raw_utf8_str(raw_env: napi::sys::napi_env, s: &str) -> napi::Result<napi::sys::napi_value> {
    let mut out = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_create_string_utf8(raw_env, s.as_ptr().cast(), s.len() as isize, &mut out) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to create JS string"));
    }
    Ok(out)
}

fn raw_u64(raw_env: napi::sys::napi_env, n: u64) -> napi::Result<napi::sys::napi_value> {
    let mut out = std::ptr::null_mut();
    let st = if n <= MAX_SAFE_JS_U64 {
        unsafe { napi::sys::napi_create_double(raw_env, n as f64, &mut out) }
    } else {
        unsafe { napi::sys::napi_create_bigint_uint64(raw_env, n, &mut out) }
    };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to create JS integer"));
    }
    Ok(out)
}

fn raw_f64(raw_env: napi::sys::napi_env, f: f64) -> napi::Result<napi::sys::napi_value> {
    let mut out = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_create_double(raw_env, f, &mut out) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to create JS number"));
    }
    Ok(out)
}

fn raw_bool(raw_env: napi::sys::napi_env, b: bool) -> napi::Result<napi::sys::napi_value> {
    let mut out = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_get_boolean(raw_env, b, &mut out) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to create JS boolean"));
    }
    Ok(out)
}

fn raw_null(raw_env: napi::sys::napi_env) -> napi::Result<napi::sys::napi_value> {
    let mut out = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_get_null(raw_env, &mut out) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to get JS null"));
    }
    Ok(out)
}

fn raw_obj(raw_env: napi::sys::napi_env) -> napi::Result<napi::sys::napi_value> {
    let mut out = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_create_object(raw_env, &mut out) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to allocate JS object"));
    }
    Ok(out)
}

fn raw_arr<T>(
    raw_env: napi::sys::napi_env,
    items: &[T],
    mut encode: impl FnMut(napi::sys::napi_env, &T) -> napi::Result<napi::sys::napi_value>,
) -> napi::Result<napi::sys::napi_value> {
    let mut out = std::ptr::null_mut();
    let st = unsafe { napi::sys::napi_create_array_with_length(raw_env, items.len(), &mut out) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to allocate JS array"));
    }
    for (chunk_idx, chunk) in items.chunks(HANDLE_SCOPE_CHUNK).enumerate() {
        let _scope =
            RawHandleScope::open(raw_env).map_err(|_| napi::Error::from_reason("failed to open N-API handle scope"))?;
        let base = chunk_idx * HANDLE_SCOPE_CHUNK;
        for (offset, item) in chunk.iter().enumerate() {
            let elem = encode(raw_env, item)?;
            let idx_u32 = u32::try_from(base + offset)
                .map_err(|_| napi::Error::from_reason("JS array length exceeds u32::MAX"))?;
            let st = unsafe { napi::sys::napi_set_element(raw_env, out, idx_u32, elem) };
            if st != napi::sys::Status::napi_ok {
                clear_pending_exception(raw_env);
                return Err(napi::Error::from_reason("failed to set JS array element"));
            }
        }
    }
    Ok(out)
}

/// Per-response interned V8 property keys allocated in the outer N-API handle scope so every row
/// in a `Rows` / `Hits` response reuses the exact same V8 key handles (zero per-row key allocations).
struct RowKeyInterner<'a> {
    k_id: napi::sys::napi_value,
    k_type_name: napi::sys::napi_value,
    k_trashed: napi::sys::napi_value,
    k_fields: napi::sys::napi_value,
    field_keys: std::collections::HashMap<&'a str, napi::sys::napi_value>,
}

impl<'a> RowKeyInterner<'a> {
    /// Caps outer-scope interned field-name handles so wide `additional_fields: true` datasets never
    /// bloat the outer V8 handle scope; excess dynamic keys fall back to chunk-scoped `set_own_prop_utf8`.
    const MAX_INTERNED_FIELD_KEYS: usize = 256;

    fn from_rows(raw_env: napi::sys::napi_env, rows: impl Iterator<Item = &'a CanonicalRow>) -> napi::Result<Self> {
        let k_id = raw_utf8_str(raw_env, "id")?;
        let k_type_name = raw_utf8_str(raw_env, "typeName")?;
        let k_trashed = raw_utf8_str(raw_env, "trashed")?;
        let k_fields = raw_utf8_str(raw_env, "fields")?;
        let mut field_keys: std::collections::HashMap<&'a str, napi::sys::napi_value> =
            std::collections::HashMap::new();
        'outer: for r in rows {
            for k in r.fields.keys() {
                let ks = k.as_str();
                if ks != "__proto__" && !field_keys.contains_key(ks) {
                    if field_keys.len() >= Self::MAX_INTERNED_FIELD_KEYS {
                        break 'outer;
                    }
                    field_keys.insert(ks, raw_utf8_str(raw_env, ks)?);
                }
            }
        }
        Ok(Self { k_id, k_type_name, k_trashed, k_fields, field_keys })
    }
}

#[inline]
fn set_prop_interned(
    raw_env: napi::sys::napi_env,
    obj: napi::sys::napi_value,
    key: napi::sys::napi_value,
    val: napi::sys::napi_value,
) -> napi::Result<()> {
    let st = unsafe { napi::sys::napi_set_property(raw_env, obj, key, val) };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(napi::Error::from_reason("failed to set JS object property"));
    }
    Ok(())
}

/// Rows with at most this many fields skip an inner `RawHandleScope` (safe inside `raw_arr`'s
/// chunked scope while keeping worst-case handles per chunk tightly bounded).
const INLINE_ROW_SCOPE_THRESHOLD: usize = 64;

fn canonical_row_to_raw_interned(
    raw_env: napi::sys::napi_env,
    row: &CanonicalRow,
    keys: &RowKeyInterner<'_>,
) -> napi::Result<napi::sys::napi_value> {
    let obj = raw_obj(raw_env)?;
    set_prop_interned(raw_env, obj, keys.k_id, raw_utf8_str(raw_env, &row.id)?)?;
    set_prop_interned(raw_env, obj, keys.k_type_name, raw_utf8_str(raw_env, &row.type_name)?)?;
    set_prop_interned(raw_env, obj, keys.k_trashed, raw_bool(raw_env, row.trashed)?)?;
    let fields_obj = raw_obj(raw_env)?;
    if row.fields.len() <= INLINE_ROW_SCOPE_THRESHOLD {
        for (k, v) in &row.fields {
            let val = canonical_value_to_raw(raw_env, v, 0)?;
            if let Some(&kv) = keys.field_keys.get(k.as_str()) {
                set_prop_interned(raw_env, fields_obj, kv, val)?;
            } else {
                set_own_prop_utf8(raw_env, fields_obj, k, val)?;
            }
        }
    } else {
        let mut iter = row.fields.iter();
        loop {
            let _scope = RawHandleScope::open(raw_env)
                .map_err(|_| napi::Error::from_reason("failed to open N-API handle scope"))?;
            let mut processed = 0usize;
            for (k, v) in iter.by_ref().take(HANDLE_SCOPE_CHUNK) {
                processed += 1;
                let val = canonical_value_to_raw(raw_env, v, 0)?;
                if let Some(&kv) = keys.field_keys.get(k.as_str()) {
                    set_prop_interned(raw_env, fields_obj, kv, val)?;
                } else {
                    set_own_prop_utf8(raw_env, fields_obj, k, val)?;
                }
            }
            if processed < HANDLE_SCOPE_CHUNK {
                break;
            }
        }
    }
    set_prop_interned(raw_env, obj, keys.k_fields, fields_obj)?;
    Ok(obj)
}

fn canonical_row_to_raw(raw_env: napi::sys::napi_env, row: &CanonicalRow) -> napi::Result<napi::sys::napi_value> {
    let obj = raw_obj(raw_env)?;
    set_own_prop_utf8(raw_env, obj, "id", raw_utf8_str(raw_env, &row.id)?)?;
    set_own_prop_utf8(raw_env, obj, "typeName", raw_utf8_str(raw_env, &row.type_name)?)?;
    set_own_prop_utf8(raw_env, obj, "trashed", raw_bool(raw_env, row.trashed)?)?;
    let fields_obj = raw_obj(raw_env)?;
    if row.fields.len() <= INLINE_ROW_SCOPE_THRESHOLD {
        for (k, v) in &row.fields {
            let val = canonical_value_to_raw(raw_env, v, 0)?;
            set_own_prop_utf8(raw_env, fields_obj, k, val)?;
        }
    } else {
        let mut iter = row.fields.iter();
        loop {
            let _scope = RawHandleScope::open(raw_env)
                .map_err(|_| napi::Error::from_reason("failed to open N-API handle scope"))?;
            let mut processed = 0usize;
            for (k, v) in iter.by_ref().take(HANDLE_SCOPE_CHUNK) {
                processed += 1;
                let val = canonical_value_to_raw(raw_env, v, 0)?;
                set_own_prop_utf8(raw_env, fields_obj, k, val)?;
            }
            if processed < HANDLE_SCOPE_CHUNK {
                break;
            }
        }
    }
    set_own_prop_utf8(raw_env, obj, "fields", fields_obj)?;
    Ok(obj)
}

fn canonical_value_opt_to_js(env: &Env, val: Option<&CanonicalValue>) -> Result<Unknown<'static>, Code> {
    let raw = match val {
        None => {
            let mut out = std::ptr::null_mut();
            // SAFETY: `env.raw()` is a valid N-API env on this JS thread.
            let st = unsafe { napi::sys::napi_get_undefined(env.raw(), &mut out) };
            if st != napi::sys::Status::napi_ok {
                return Err(napi::Error::new(
                    Code(ErrorCode::Internal.as_str()),
                    "failed to construct JS undefined".to_owned(),
                ));
            }
            Ok(out)
        }
        Some(v) => canonical_value_to_raw(env.raw(), v, 0),
    }
    .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))?;
    // SAFETY: `raw` is a valid JS value handle allocated in `env.raw()`.
    unsafe { Unknown::from_napi_value(env.raw(), raw) }
        .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))
}

fn canonical_row_opt_to_js(env: &Env, row: Option<&CanonicalRow>) -> Result<Unknown<'static>, Code> {
    let raw = match row {
        None => raw_null(env.raw()),
        Some(r) => canonical_row_to_raw(env.raw(), r),
    }
    .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))?;
    unsafe { Unknown::from_napi_value(env.raw(), raw) }
        .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))
}

fn canonical_edges_to_js(env: &Env, edges: &[CanonicalRelationRow]) -> Result<Unknown<'static>, Code> {
    let raw = raw_arr(env.raw(), edges, |raw_env, e| {
        let obj = raw_obj(raw_env)?;
        set_own_prop_utf8(raw_env, obj, "relKind", raw_utf8_str(raw_env, &e.rel_kind)?)?;
        set_own_prop_utf8(raw_env, obj, "sourceId", raw_utf8_str(raw_env, &e.source_id)?)?;
        set_own_prop_utf8(raw_env, obj, "targetId", raw_utf8_str(raw_env, &e.target_id)?)?;
        set_own_prop_utf8(raw_env, obj, "weight", raw_f64(raw_env, e.weight)?)?;
        let info_val = match &e.info {
            None => raw_null(raw_env)?,
            Some(v) => canonical_value_to_raw(raw_env, v, 0)?,
        };
        set_own_prop_utf8(raw_env, obj, "info", info_val)?;
        Ok(obj)
    })
    .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))?;
    unsafe { Unknown::from_napi_value(env.raw(), raw) }
        .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))
}

fn canonical_hit_to_raw(
    raw_env: napi::sys::napi_env,
    hit: &CanonicalHit,
    row_keys: &RowKeyInterner<'_>,
) -> napi::Result<napi::sys::napi_value> {
    let obj = raw_obj(raw_env)?;
    set_prop_interned(raw_env, obj, row_keys.k_id, raw_utf8_str(raw_env, &hit.id)?)?;
    set_own_prop_utf8(raw_env, obj, "score", raw_f64(raw_env, hit.score)?)?;
    if let Some(ref r) = hit.row {
        set_own_prop_utf8(raw_env, obj, "row", canonical_row_to_raw_interned(raw_env, r, row_keys)?)?;
    }
    if let Some(ref hl) = hit.highlights {
        let hl_obj = raw_obj(raw_env)?;
        for (field, spans) in hl.as_ref() {
            let spans_arr = raw_arr(raw_env, spans, |env, &(el, s, e)| {
                let mut tuple = std::ptr::null_mut();
                let st = unsafe { napi::sys::napi_create_array_with_length(env, 3, &mut tuple) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(env);
                    return Err(napi::Error::from_reason("failed to allocate highlight span"));
                }
                for (i, val) in [raw_u64(env, u64::from(el))?, raw_u64(env, s as u64)?, raw_u64(env, e as u64)?]
                    .into_iter()
                    .enumerate()
                {
                    let st = unsafe { napi::sys::napi_set_element(env, tuple, i as u32, val) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(env);
                        return Err(napi::Error::from_reason("failed to set highlight span element"));
                    }
                }
                Ok(tuple)
            })?;
            set_own_prop_utf8(raw_env, hl_obj, field, spans_arr)?;
        }
        set_own_prop_utf8(raw_env, obj, "highlights", hl_obj)?;
    }
    Ok(obj)
}

pub(crate) fn canonical_answer_to_js(env: &Env, ans: &CanonicalQueryAnswer) -> napi::Result<Unknown<'static>> {
    let raw_env = env.raw();
    let obj = raw_obj(raw_env)?;
    match &ans.body {
        CanonicalQueryAnswerBody::Ids { ids } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "ids")?)?;
            set_own_prop_utf8(raw_env, obj, "ids", raw_arr(raw_env, ids, |e, s| raw_utf8_str(e, s))?)?;
        }
        CanonicalQueryAnswerBody::Rows { rows } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "rows")?)?;
            let row_keys = RowKeyInterner::from_rows(raw_env, rows.iter())?;
            set_own_prop_utf8(
                raw_env,
                obj,
                "rows",
                raw_arr(raw_env, rows, |e, r| canonical_row_to_raw_interned(e, r, &row_keys))?,
            )?;
        }
        CanonicalQueryAnswerBody::Hits { hits } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "hits")?)?;
            let row_keys = RowKeyInterner::from_rows(raw_env, hits.iter().filter_map(|h| h.row.as_deref()))?;
            set_own_prop_utf8(
                raw_env,
                obj,
                "hits",
                raw_arr(raw_env, hits, |e, h| canonical_hit_to_raw(e, h, &row_keys))?,
            )?;
        }
        CanonicalQueryAnswerBody::Count { count } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "count")?)?;
            set_own_prop_utf8(raw_env, obj, "count", raw_u64(raw_env, *count)?)?;
        }
        CanonicalQueryAnswerBody::Exists { exists } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "exists")?)?;
            set_own_prop_utf8(raw_env, obj, "exists", raw_bool(raw_env, *exists)?)?;
        }
        CanonicalQueryAnswerBody::Sum { sum } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "sum")?)?;
            set_own_prop_utf8(raw_env, obj, "sum", raw_f64(raw_env, *sum)?)?;
        }
        CanonicalQueryAnswerBody::MinMax { min, max } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "minMax")?)?;
            let min_v = match min {
                None => raw_null(raw_env)?,
                Some(v) => canonical_value_to_raw(raw_env, v, 0)?,
            };
            let max_v = match max {
                None => raw_null(raw_env)?,
                Some(v) => canonical_value_to_raw(raw_env, v, 0)?,
            };
            set_own_prop_utf8(raw_env, obj, "min", min_v)?;
            set_own_prop_utf8(raw_env, obj, "max", max_v)?;
        }
        CanonicalQueryAnswerBody::GroupCounts { groups } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "groupCounts")?)?;
            let g_arr = raw_arr(raw_env, groups, |e, (k, c)| {
                let mut pair = std::ptr::null_mut();
                let st = unsafe { napi::sys::napi_create_array_with_length(e, 2, &mut pair) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(e);
                    return Err(napi::Error::from_reason("failed to allocate groupCount pair"));
                }
                let kv = canonical_value_to_raw(e, k, 0)?;
                let cv = raw_u64(e, *c)?;
                unsafe {
                    if napi::sys::napi_set_element(e, pair, 0, kv) != napi::sys::Status::napi_ok
                        || napi::sys::napi_set_element(e, pair, 1, cv) != napi::sys::Status::napi_ok
                    {
                        clear_pending_exception(e);
                        return Err(napi::Error::from_reason("failed to populate groupCount pair"));
                    }
                }
                Ok(pair)
            })?;
            set_own_prop_utf8(raw_env, obj, "groups", g_arr)?;
        }
        CanonicalQueryAnswerBody::Groups { groups } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "groups")?)?;
            let g_arr = raw_arr(raw_env, groups, |e, (k, ids)| {
                let mut pair = std::ptr::null_mut();
                let st = unsafe { napi::sys::napi_create_array_with_length(e, 2, &mut pair) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(e);
                    return Err(napi::Error::from_reason("failed to allocate group pair"));
                }
                let kv = canonical_value_to_raw(e, k, 0)?;
                let id_arr = raw_arr(e, ids, |env2, s| raw_utf8_str(env2, s))?;
                unsafe {
                    if napi::sys::napi_set_element(e, pair, 0, kv) != napi::sys::Status::napi_ok
                        || napi::sys::napi_set_element(e, pair, 1, id_arr) != napi::sys::Status::napi_ok
                    {
                        clear_pending_exception(e);
                        return Err(napi::Error::from_reason("failed to populate group pair"));
                    }
                }
                Ok(pair)
            })?;
            set_own_prop_utf8(raw_env, obj, "groups", g_arr)?;
        }
        CanonicalQueryAnswerBody::Degrees { degrees } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "degrees")?)?;
            let d_arr = raw_arr(raw_env, degrees, |e, (id, d)| {
                let mut pair = std::ptr::null_mut();
                let st = unsafe { napi::sys::napi_create_array_with_length(e, 2, &mut pair) };
                if st != napi::sys::Status::napi_ok {
                    clear_pending_exception(e);
                    return Err(napi::Error::from_reason("failed to allocate degree pair"));
                }
                let iv = raw_utf8_str(e, id)?;
                let dv = raw_u64(e, *d)?;
                unsafe {
                    if napi::sys::napi_set_element(e, pair, 0, iv) != napi::sys::Status::napi_ok
                        || napi::sys::napi_set_element(e, pair, 1, dv) != napi::sys::Status::napi_ok
                    {
                        clear_pending_exception(e);
                        return Err(napi::Error::from_reason("failed to populate degree pair"));
                    }
                }
                Ok(pair)
            })?;
            set_own_prop_utf8(raw_env, obj, "degrees", d_arr)?;
        }
        CanonicalQueryAnswerBody::GraphGroups { groups } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "graphGroups")?)?;
            let g_arr = raw_arr(raw_env, groups, |e, grp| raw_arr(e, grp, |env2, s| raw_utf8_str(env2, s)))?;
            set_own_prop_utf8(raw_env, obj, "groups", g_arr)?;
        }
        CanonicalQueryAnswerBody::GraphTopo { order, cycles } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "graphTopo")?)?;
            set_own_prop_utf8(raw_env, obj, "order", raw_arr(raw_env, order, |e, s| raw_utf8_str(e, s))?)?;
            set_own_prop_utf8(raw_env, obj, "cycles", raw_u64(raw_env, u64::from(*cycles))?)?;
        }
        CanonicalQueryAnswerBody::GraphPpr { scores, converged, iterations } => {
            set_own_prop_utf8(raw_env, obj, "kind", raw_utf8_str(raw_env, "graphPpr")?)?;
            let row_keys = RowKeyInterner::from_rows(raw_env, scores.iter().filter_map(|h| h.row.as_deref()))?;
            set_own_prop_utf8(
                raw_env,
                obj,
                "scores",
                raw_arr(raw_env, scores, |e, h| canonical_hit_to_raw(e, h, &row_keys))?,
            )?;
            set_own_prop_utf8(raw_env, obj, "converged", raw_bool(raw_env, *converged)?)?;
            set_own_prop_utf8(raw_env, obj, "iterations", raw_u64(raw_env, u64::from(*iterations))?)?;
        }
    }
    if let Some(ref exp) = ans.explain {
        set_own_prop_utf8(raw_env, obj, "explain", json_value_to_raw(raw_env, exp, 0)?)?;
    }
    if let Some(ref cur) = ans.next_cursor {
        set_own_prop_utf8(raw_env, obj, "nextCursor", raw_utf8_str(raw_env, cur)?)?;
    }
    unsafe { Unknown::from_napi_value(raw_env, obj) }
}

fn canonical_answer_to_js_code(env: &Env, ans: &CanonicalQueryAnswer) -> Result<Unknown<'static>, Code> {
    canonical_answer_to_js(env, ans).map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))
}

fn parse_query_spec_js(env: &Env, spec: Unknown<'_>) -> Result<CanonicalQuerySpec, Code> {
    let raw_env = env.raw();
    let raw_val = spec.raw();
    let mut budget = MAX_JS_JSON_NODES;
    let mut vtype = napi::sys::ValueType::napi_undefined;
    let st = unsafe { napi::sys::napi_typeof(raw_env, raw_val, &mut vtype) };
    if st != napi::sys::Status::napi_ok || vtype != napi::sys::ValueType::napi_object {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid query spec: expected plain object"));
    }
    let mut is_arr = false;
    let st = unsafe { napi::sys::napi_is_array(raw_env, raw_val, &mut is_arr) };
    if st != napi::sys::Status::napi_ok || is_arr || !is_plain_js_object(raw_env, raw_val)? {
        clear_pending_exception(raw_env);
        return Err(bad_arg("invalid query spec: expected plain object"));
    }
    let mut keys_arr = std::ptr::null_mut();
    let st = unsafe {
        napi::sys::napi_get_all_property_names(
            raw_env,
            raw_val,
            napi::sys::KeyCollectionMode::own_only,
            napi::sys::KeyFilter::enumerable | napi::sys::KeyFilter::skip_symbols,
            napi::sys::KeyConversion::numbers_to_strings,
            &mut keys_arr,
        )
    };
    if st != napi::sys::Status::napi_ok {
        clear_pending_exception(raw_env);
        return Err(bad_arg("failed to enumerate query spec properties"));
    }
    let mut literals = Vec::new();
    let mut map = serde_json::Map::new();
    let cap = budget;
    let _ = extract_bounded_array(raw_env, keys_arr, cap, "query spec keys", |env2, key_raw| {
        let key_str = strict_raw_str(env2, key_raw)?;
        let mut val_raw = std::ptr::null_mut();
        let st = unsafe { napi::sys::napi_get_property(env2, raw_val, key_raw, &mut val_raw) };
        if st != napi::sys::Status::napi_ok {
            clear_pending_exception(env2);
            return Err(bad_arg(format!("failed to read property '{key_str}'")));
        }
        let mut et = napi::sys::ValueType::napi_undefined;
        let st = unsafe { napi::sys::napi_typeof(env2, val_raw, &mut et) };
        if st != napi::sys::Status::napi_ok {
            clear_pending_exception(env2);
            return Err(bad_arg(format!("failed to inspect property '{key_str}'")));
        }
        if et == napi::sys::ValueType::napi_undefined {
            return Ok(());
        }
        if key_str == "steps" {
            let cap2 = budget;
            let steps = extract_bounded_array(env2, val_raw, cap2, "query steps", |env3, step_raw| {
                js_to_query_step_with_literals(env3, step_raw, &mut literals, 1, &mut budget)
            })?;
            map.insert(key_str, serde_json::Value::Array(steps));
        } else {
            map.insert(key_str, js_to_strict_json(env2, val_raw, 1, &mut budget)?);
        }
        Ok(())
    })?;
    let parsed: QuerySpec = serde_json::from_value(serde_json::Value::Object(map))
        .map_err(|e| bad_arg(format!("invalid query spec: {e}")))?;
    Ok(CanonicalQuerySpec { spec: parsed, literals })
}

fn parse_schema_js(env: &Env, schema: Unknown<'_>) -> Result<Schema, Code> {
    let mut budget = MAX_JS_JSON_NODES;
    let val = js_to_strict_json(env.raw(), schema.raw(), 0, &mut budget)?;
    serde_json::from_value(val).map_err(|e| bad_arg(format!("invalid schema JSON: {e}")))
}

// ---------------------------------------------------------------------------
// Thread-local registry for synchronous JS `beforeCommit` hooks (zero unsafe)
// ---------------------------------------------------------------------------

type JsHookEntry = (napi::sys::napi_env, FunctionRef<serde_json::Value, Unknown<'static>>);

static NEXT_JS_HOOK_KEY: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static JS_HOOKS: RefCell<HashMap<u64, JsHookEntry>> = RefCell::new(HashMap::new());
    /// Tracks which `napi_env` pointers already have an env cleanup hook registered to drain `JS_HOOKS`
    /// BEFORE Node destroys `napi_env` (preventing `FunctionRef::drop` UAF at worker/process teardown).
    static CLEANUP_REGISTERED: RefCell<std::collections::HashSet<usize>> = RefCell::new(std::collections::HashSet::new());
}

fn ensure_js_hook_env_cleanup(env: &Env) -> Result<(), Code> {
    let raw_key = env.raw() as usize;
    let already = CLEANUP_REGISTERED.with(|s| s.borrow().contains(&raw_key));
    if already {
        return Ok(());
    }
    env.add_env_cleanup_hook(raw_key, |env_addr| {
        let _ = panics::caught("draining JS beforeCommit hooks at env teardown", || {
            let _ = JS_HOOKS.try_with(|m| {
                let mut map = m.borrow_mut();
                map.retain(|_, (hook_env, _)| (*hook_env as usize) != env_addr);
            });
            let _ = CLEANUP_REGISTERED.try_with(|s| {
                s.borrow_mut().remove(&env_addr);
            });
        });
    })
    .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))?;
    CLEANUP_REGISTERED.with(|s| s.borrow_mut().insert(raw_key));
    Ok(())
}

/// Options for `Database.open` / `Database.openAsync`.
#[napi(object)]
pub struct OpenOptions<'env> {
    pub read_only: Option<bool>,
    #[napi(ts_type = "Schema")]
    pub schema: Option<Unknown<'env>>,
    /// `"deferred"` (default, watermarked background builds) or `"eager"` (build inline on setSchema).
    pub build_policy: Option<String>,
    pub watch_turn_slice_ms: Option<f64>,
    /// Test-only journal segment retention cap forwarded to `hardwood::Options::feed_cap_segments`
    /// (`api-decisions.md` §5, §14).
    #[napi(js_name = "unsafeTestFeedCapSegments")]
    pub unsafe_test_feed_cap_segments: Option<f64>,
    /// Test-only no-sync mode forwarded to `hardwood::Options::test_no_sync` (`api-decisions.md` §6).
    #[napi(js_name = "unsafeTestNoSync")]
    pub unsafe_test_no_sync: Option<bool>,
}

/// Watch throttling & delivery mode policy for `registerWatch`.
#[napi(object)]
pub struct WatchPolicyOptions {
    /// `"declarative"` (default, 128-bit result dedup) or `"imperative"` (always deliver on invalidation).
    pub mode: Option<String>,
    pub min_gap_ms: Option<f64>,
    pub adaptive_multiplier: Option<f64>,
}

/// Return value of `registerWatch`.
#[napi(object)]
pub struct WatchRegistration {
    pub watch_id: f64,
    #[napi(ts_type = "QueryAnswer")]
    pub answer: Unknown<'static>,
}

/// Return value of `rerunWatch`.
#[napi(object)]
pub struct WatchRerun {
    #[napi(ts_type = "QueryAnswer")]
    pub answer: Unknown<'static>,
    pub changed: bool,
}

/// Return value of `nextDueWatch`.
#[napi(object)]
pub struct NextDueWatch {
    pub watch_id: Option<f64>,
    pub next_wake_delay_ms: Option<f64>,
    pub settled: bool,
}

/// Options for `Database.transact` and `Database.transactWithReceipt`.
///
/// Blocking `waitDurable` is intentionally omitted from the Node binding (`apack-state#187` §4):
/// JavaScript callers never block the JS thread on a sync and instead `await admin.waitDurable(...)`.
#[napi(object)]
pub struct TransactOptions {
    /// Whether registered `beforeCommit` hooks run when the outermost transaction commits (default `true`).
    pub run_before_commit: Option<bool>,
    /// When `true`, runs against ONE zero-hop pinned read-only snapshot (`Database::read_scoped`)
    /// without opening a write unit or hopping to the writer thread (default `false`).
    pub read_only: Option<bool>,
    /// Optional commit sequence that must still be held in database history under the writer lock
    /// before the callback executes. If recovery lost that commit, aborts before running the
    /// callback with `DURABILITY_LOST`. Cannot be combined with `readOnly: true` or nested transactions.
    pub holds: Option<f64>,
}

std::thread_local! {
    /// Active zero-hop `elmdb::ReadView` pointers scoped to synchronous JS `db.read()` /
    /// `db.transact(fn, { readOnly: true })` frames on this JS thread.
    static ACTIVE_READ_VIEWS: RefCell<Vec<(usize, *const ())>> = const { RefCell::new(Vec::new()) };
}

struct ActiveReadViewGuard {
    db_key: usize,
}

impl ActiveReadViewGuard {
    fn push(db_key: usize, view: &elmdb::ReadView<'_, '_>) -> Self {
        let ptr = std::ptr::from_ref(view).cast::<()>();
        ACTIVE_READ_VIEWS.with(|stack| stack.borrow_mut().push((db_key, ptr)));
        Self { db_key }
    }
}

impl Drop for ActiveReadViewGuard {
    fn drop(&mut self) {
        let _ = ACTIVE_READ_VIEWS.try_with(|stack| {
            if let Ok(mut s) = stack.try_borrow_mut()
                && let Some(pos) = s.iter().rposition(|(k, _)| *k == self.db_key)
            {
                s.remove(pos);
            }
        });
    }
}

fn js_safe_seq_f64(seq: u64) -> std::result::Result<f64, ElmdbError> {
    if seq > MAX_SAFE_JS_U64 {
        return Err(ElmdbError::new(
            ErrorCode::ResourceLimit,
            format!("commit sequence {seq} exceeds JavaScript Number.MAX_SAFE_INTEGER ({MAX_SAFE_JS_U64})"),
        ));
    }
    Ok(seq as f64)
}

fn take_pending_exception(raw_env: napi::sys::napi_env) -> Option<napi::sys::napi_value> {
    let mut is_pending = false;
    // SAFETY: `raw_env` is the active N-API environment on the current JS thread.
    if unsafe { napi::sys::napi_is_exception_pending(raw_env, &mut is_pending) } == napi::sys::Status::napi_ok
        && is_pending
    {
        let mut raw_exc = std::ptr::null_mut();
        if unsafe { napi::sys::napi_get_and_clear_last_exception(raw_env, &mut raw_exc) } == napi::sys::Status::napi_ok
            && !raw_exc.is_null()
        {
            return Some(raw_exc);
        }
    }
    None
}

fn clear_pending_exception(raw_env: napi::sys::napi_env) {
    let _ = take_pending_exception(raw_env);
}

fn extract_hook_error_value(
    raw_env: napi::sys::napi_env,
    raw_exc: Option<napi::sys::napi_value>,
    err: napi::Error,
) -> ElmdbError {
    let mut js_code: Option<String> = None;
    let mut extracted: Option<String> = None;

    // SAFETY: `raw_env` is the active N-API environment on the current JS thread and `raw_exc` came from it.
    if let Some(raw_exc) = raw_exc
        && let Ok(exc) = unsafe { Unknown::from_napi_value(raw_env, raw_exc) }
    {
        if let Ok(vtype) = exc.get_type()
            && matches!(vtype, ValueType::Object | ValueType::Function)
            && let Ok(obj) = exc.coerce_to_object()
        {
            if let Ok(code_val) = obj.get_named_property_unchecked::<Unknown<'_>>("code")
                && matches!(code_val.get_type(), Ok(ValueType::String))
                && let Ok(js_str) = code_val.coerce_to_string()
                && let Ok(utf8) = js_str.into_utf8()
                && let Ok(s) = utf8.as_str()
            {
                js_code = Some(s.to_owned());
            }
            // Clear any exception thrown by a hostile `.code` getter before reading `.message`.
            clear_pending_exception(raw_env);

            if let Ok(msg_val) = obj.get_named_property_unchecked::<Unknown<'_>>("message")
                && matches!(msg_val.get_type(), Ok(ValueType::String))
                && let Ok(js_str) = msg_val.coerce_to_string()
                && let Ok(utf8) = js_str.into_utf8()
                && let Ok(s) = utf8.as_str()
                && !s.is_empty()
            {
                extracted = Some(s.to_owned());
            }
            // If reading `.message` threw a hostile getter error, clear it before falling back.
            clear_pending_exception(raw_env);
        }

        if extracted.is_none() {
            if let Ok(js_str) = exc.coerce_to_string()
                && let Ok(utf8) = js_str.into_utf8()
                && let Ok(s) = utf8.as_str()
                && !s.is_empty()
            {
                extracted = Some(s.to_owned());
            }
            clear_pending_exception(raw_env);
        }
    }

    let message = extracted
        .or_else(|| (!err.reason.is_empty()).then_some(err.reason))
        .unwrap_or_else(|| "beforeCommit hook aborted".to_owned());
    let code = match js_code.as_deref() {
        Some(c) if c == ErrorCode::AsyncCallbackForbidden.as_str() => ErrorCode::AsyncCallbackForbidden,
        _ => ErrorCode::HookAborted,
    };
    ElmdbError::new(code, message)
}

/// Clears any pending N-API exception raised by a JS `beforeCommit` hook, extracts its `.message`
/// (or `String(err)` fallback), and returns `ElmdbError(HookAborted, message)` with a clean N-API env.
fn extract_and_clear_hook_error(env: &Env, err: napi::Error) -> ElmdbError {
    let raw_env = env.raw();
    let raw_exc = take_pending_exception(raw_env);
    extract_hook_error_value(raw_env, raw_exc, err)
}

/// Calls a synchronous JS `beforeCommit` callback via raw `napi_call_function` so any thrown JS value
/// (Error objects, primitive strings/numbers, or objects with throwing getters) is inspected and cleared
/// directly without collapsing primitives to `"Create Error reference failed"`.
fn call_js_hook_sync<'env>(
    env: &'env Env,
    func: Function<'env, serde_json::Value, Unknown<'static>>,
    payload: serde_json::Value,
) -> elmdb::Result<Unknown<'static>> {
    let raw_env = env.raw();
    let arg_val = json_value_to_js(env, payload).map_err(|e| extract_and_clear_hook_error(env, e))?;
    let raw_arg = arg_val.raw();
    let mut recv = std::ptr::null_mut();
    let mut ret = std::ptr::null_mut();
    // SAFETY: `raw_env`, `func.raw()`, and `raw_arg` are valid N-API handles on this JS thread.
    let recv_status = unsafe { napi::sys::napi_get_undefined(raw_env, &mut recv) };
    if recv_status != napi::sys::Status::napi_ok {
        return Err(extract_and_clear_hook_error(env, napi::Error::from_status(napi::Status::from(recv_status))));
    }
    let status = unsafe { napi::sys::napi_call_function(raw_env, recv, func.raw(), 1, &raw_arg, &mut ret) };
    if status != napi::sys::Status::napi_ok {
        return Err(extract_and_clear_hook_error(env, napi::Error::from_status(napi::Status::from(status))));
    }
    // SAFETY: `ret` was initialized by a successful `napi_call_function`.
    unsafe { Unknown::from_napi_value(raw_env, ret) }.map_err(|e| extract_and_clear_hook_error(env, e))
}

enum ThenableCheck {
    Value(Unknown<'static>),
    AsyncForbidden,
    JsThrown(Option<napi::sys::napi_value>, napi::Error),
}

/// Checks whether `raw_val` is a Promise or thenable using raw N-API calls so any exception thrown
/// by a hostile `.then` getter (including primitives) is captured and cleared cleanly without
/// leaving a pending exception active on `raw_env`.
fn check_not_thenable_raw(raw_env: napi::sys::napi_env, raw_val: napi::sys::napi_value) -> ThenableCheck {
    let fail = |status: napi::sys::napi_status| -> ThenableCheck {
        let raw_exc = take_pending_exception(raw_env);
        ThenableCheck::JsThrown(raw_exc, napi::Error::from_status(napi::Status::from(status)))
    };

    let mut is_promise = false;
    // SAFETY: `raw_env` and `raw_val` are valid handles on the current JS thread.
    let st = unsafe { napi::sys::napi_is_promise(raw_env, raw_val, &mut is_promise) };
    if st != napi::sys::Status::napi_ok {
        return fail(st);
    }
    if is_promise {
        return ThenableCheck::AsyncForbidden;
    }

    let mut vtype = napi::sys::ValueType::napi_undefined;
    // SAFETY: `raw_env` and `raw_val` are valid handles on the current JS thread.
    let st = unsafe { napi::sys::napi_typeof(raw_env, raw_val, &mut vtype) };
    if st != napi::sys::Status::napi_ok {
        return fail(st);
    }
    if vtype == napi::sys::ValueType::napi_object || vtype == napi::sys::ValueType::napi_function {
        // Call `Get(v, "then")` directly (matching ECMA-262 Promise resolution) rather than
        // pre-checking `HasProperty`, so a Proxy with `has: () => false` cannot bypass detection.
        let mut then_val = std::ptr::null_mut();
        // SAFETY: `c"then"` is NUL-terminated; `raw_val` is an object/function.
        let st = unsafe { napi::sys::napi_get_named_property(raw_env, raw_val, c"then".as_ptr(), &mut then_val) };
        if st != napi::sys::Status::napi_ok {
            return fail(st);
        }
        let mut then_type = napi::sys::ValueType::napi_undefined;
        let st = unsafe { napi::sys::napi_typeof(raw_env, then_val, &mut then_type) };
        if st != napi::sys::Status::napi_ok {
            return fail(st);
        }
        if then_type == napi::sys::ValueType::napi_function {
            return ThenableCheck::AsyncForbidden;
        }
    }

    // SAFETY: `raw_val` is a valid JS value on `raw_env`.
    match unsafe { Unknown::from_napi_value(raw_env, raw_val) } {
        Ok(val) => ThenableCheck::Value(val),
        Err(e) => ThenableCheck::JsThrown(take_pending_exception(raw_env), e),
    }
}

fn check_not_thenable(env: &Env, val: Unknown<'static>) -> ThenableCheck {
    check_not_thenable_raw(env.raw(), val.raw())
}

fn counter_to_js_safe(val: u64) -> Result<f64, Code> {
    if val > MAX_SAFE_JS_INT as u64 {
        return Err(to_js(ElmdbError::new(
            ErrorCode::ResourceLimit,
            format!("counter value {val} exceeds JS safe integer range"),
        )));
    }
    Ok(val as f64)
}

fn parse_open_options(env: &Env, opts: Option<OpenOptions<'_>>) -> Result<(elmdb::OpenOptions, Option<Schema>), Code> {
    let mut out = elmdb::OpenOptions::default();
    let mut schema = None;
    if let Some(o) = opts {
        if let Some(ro) = o.read_only {
            out.read_only = ro;
        }
        out.build_policy = parse_build_policy(o.build_policy.as_deref())?;
        if let Some(ts) = whole("watchTurnSliceMs", o.watch_turn_slice_ms, 1.0)? {
            out.watch_turn_slice_ms = ts;
        }
        if let Some(cap) = whole("unsafeTestFeedCapSegments", o.unsafe_test_feed_cap_segments, 1.0)? {
            out.unsafe_test_feed_cap_segments = Some(cap);
        }
        if let Some(no_sync) = o.unsafe_test_no_sync {
            if no_sync && out.read_only {
                return Err(bad_arg("unsafeTestNoSync cannot be combined with readOnly: true"));
            }
            out.unsafe_test_no_sync = no_sync;
        }
        if let Some(s) = o.schema {
            if out.read_only {
                return Err(to_js(ElmdbError::new(ErrorCode::ReadOnly, "cannot apply schema when opening read-only")));
            }
            let parsed = parse_schema_js(env, s)?;
            schema = Some(parsed);
        }
    }
    Ok((out, schema))
}

fn parse_watch_policy(opts: Option<WatchPolicyOptions>) -> Result<WatchPolicy, Code> {
    let mut p = WatchPolicy::default();
    if let Some(o) = opts {
        match o.mode.as_deref() {
            None | Some("declarative") => p.mode = WatchMode::Declarative,
            Some("imperative") => p.mode = WatchMode::Imperative,
            Some(other) => {
                return Err(bad_arg(format!("unknown watch mode '{other}' (expected declarative|imperative)")));
            }
        }
        if let Some(v) = whole("minGapMs", o.min_gap_ms, 0.0)? {
            p.min_gap_ms = v;
        }
        if let Some(v) = whole("adaptiveMultiplier", o.adaptive_multiplier, 0.0)? {
            p.adaptive_multiplier = v;
        }
    }
    Ok(p)
}

/// Handle to an open elmdb v2 database directory.
#[napi]
pub struct Database {
    inner: Held,
    health: Health,
    /// Tracks `(engine_hook_id, js_hook_key)` registered on this JS thread so `close()`/`Drop` cleans them up.
    js_hooks: RefCell<Vec<(u64, u64)>>,
    /// Tracks `onFoundElsewhere` listener IDs registered on this handle so `close()`/`Drop` drops their TSFNs.
    found_elsewhere_subs: RefCell<Vec<u64>>,
}

impl Drop for Database {
    fn drop(&mut self) {
        let subs = std::mem::take(&mut *self.found_elsewhere_subs.borrow_mut());
        for id in subs {
            let _ = self.inner.off_found_elsewhere(id);
        }
        let hooks = std::mem::take(&mut *self.js_hooks.borrow_mut());
        if !hooks.is_empty() {
            for (engine_id, js_key) in hooks {
                let _ = self.inner.unregister_before_commit(engine_id);
                let _ = JS_HOOKS.try_with(|m| m.borrow_mut().remove(&js_key));
            }
        }
    }
}

/// Async open task executed on Node's libuv worker pool.
pub struct OpenTask {
    dir: PathBuf,
    opts: elmdb::OpenOptions,
    schema: Option<Schema>,
    exit_registrar: exit::ExitRegistrar,
    failed: Option<elmdb::Error>,
}

impl Task for OpenTask {
    type Output = Arc<elmdb::Database>;
    type JsValue = Database;

    fn compute(&mut self) -> napi::Result<Self::Output> {
        let ran = panics::caught("Database.openAsync", || {
            let db = Arc::new(elmdb::Database::open(&self.dir, self.opts.clone())?);
            // Register for `close_at_exit` immediately upon opening (not only in `resolve()`),
            // so a process exit while the worker task is completing still syncs and closes `db`.
            self.exit_registrar.register(&db);
            if let Some(ref s) = self.schema {
                if self.opts.read_only {
                    let _ = db.close();
                    return Err(ElmdbError::new(ErrorCode::ReadOnly, "cannot apply schema when opening read-only"));
                }
                if let Err(err) = db.set_schema(s) {
                    let _ = db.close();
                    return Err(err);
                }
            }
            Ok(db)
        });
        ran.and_then(|res| res).map_err(|err| {
            let reason = err.message.clone();
            self.failed = Some(err);
            napi::Error::from_reason(reason)
        })
    }

    fn resolve(&mut self, _env: Env, db: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(Database {
            inner: Held::new(db),
            health: Health::default(),
            js_hooks: RefCell::new(Vec::new()),
            found_elsewhere_subs: RefCell::new(Vec::new()),
        })
    }

    fn reject(&mut self, env: Env, err: napi::Error) -> napi::Result<Self::JsValue> {
        match self.failed.take() {
            Some(failed) => Err(to_js_error_raw(&env, failed)),
            None => Err(err),
        }
    }
}

#[napi]
impl Database {
    /// Opens an existing elmdb v2 database or creates a new one in `dir`.
    #[napi(factory)]
    pub fn open(
        env: Env,
        #[napi(ts_arg_type = "string")] dir: napi::JsString<'_>,
        options: Option<OpenOptions<'_>>,
    ) -> napi::Result<Database> {
        panics::guarded_raw(&env, "Database.open", || {
            process::claim().map_err(|e| code_err_to_raw(&env, e))?;
            let dir = strict_str(dir).map_err(|e| code_err_to_raw(&env, e))?;
            let (opts, schema) = parse_open_options(&env, options).map_err(|e| code_err_to_raw(&env, e))?;
            let db = Arc::new(elmdb::Database::open(&dir, opts.clone()).map_err(|e| to_js_error_raw(&env, e))?);
            if let Some(s) = schema {
                if opts.read_only {
                    let _ = db.close();
                    return Err(to_js_error_raw(
                        &env,
                        ElmdbError::new(ErrorCode::ReadOnly, "cannot apply schema when opening read-only"),
                    ));
                }
                if let Err(err) = db.set_schema(&s) {
                    let _ = db.close();
                    return Err(to_js_error_raw(&env, err));
                }
            }
            exit::close_at_exit(&env, &db).map_err(|e| {
                code_err_to_raw(&env, napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))
            })?;
            Ok(Database {
                inner: Held::new(db),
                health: Health::default(),
                js_hooks: RefCell::new(Vec::new()),
                found_elsewhere_subs: RefCell::new(Vec::new()),
            })
        })
    }

    /// Opens an elmdb v2 database asynchronously on Node's worker pool.
    #[napi(ts_return_type = "Promise<Database>")]
    pub fn open_async(
        env: Env,
        #[napi(ts_arg_type = "string")] dir: napi::JsString<'_>,
        options: Option<OpenOptions<'_>>,
    ) -> Result<AsyncTask<OpenTask>, Code> {
        guarded("Database.openAsync", || {
            process::claim()?;
            let dir = strict_str(dir)?;
            let (mut opts, schema) = parse_open_options(&env, options)?;
            // Pin `owner_thread` to the JS event-loop thread (not the libuv worker thread that
            // runs `OpenTask::compute`) so synchronous JS reads use zero-hop direct snapshots and
            // libuv worker threads never cache leaked `ThreadReader` handles.
            opts.owner_thread = Some(std::thread::current().id());
            let exit_registrar = exit::prepare_close_at_exit(&env)
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))?;
            Ok(AsyncTask::new(OpenTask { dir: PathBuf::from(dir), opts, schema, exit_registrar, failed: None }))
        })
    }

    /// Loads a portable v2 JSON dump file into a brand-new database directory.
    #[napi(ts_return_type = "DumpReport")]
    pub fn load(
        env: Env,
        #[napi(ts_arg_type = "string")] dump_file: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] target_dir: napi::JsString<'_>,
    ) -> Result<Unknown<'static>, Code> {
        guarded("Database.load", || {
            process::claim()?;
            let dump_file = strict_str(dump_file)?;
            let target_dir = strict_str(target_dir)?;
            let report = elmdb::dump::load(&dump_file, &target_dir).map_err(to_js)?;
            to_js_json(&env, &report)
        })
    }

    #[napi(getter)]
    pub fn path(&self) -> Result<String, Code> {
        self.health.unrefused("Database.path", || Ok(self.inner.dir().to_string_lossy().into_owned()))
    }

    #[napi(getter)]
    pub fn read_only(&self) -> Result<bool, Code> {
        self.health.unrefused("Database.readOnly", || Ok(self.inner.is_read_only()))
    }

    #[napi(getter, ts_return_type = "OpenReport")]
    pub fn open_report(&self, env: Env) -> Result<Unknown<'static>, Code> {
        self.health.unrefused("Database.openReport", || to_js_json(&env, self.inner.open_report()))
    }

    #[napi(ts_return_type = "SchemaChange")]
    pub fn set_schema(
        &self,
        env: Env,
        #[napi(ts_arg_type = "Schema")] schema: Unknown<'_>,
    ) -> napi::Result<Unknown<'static>> {
        self.health.guarded_raw(&env, "Database.setSchema", || {
            self.forbid_inside_read_view("setSchema").map_err(|e| code_err_to_raw(&env, e))?;
            let parsed = parse_schema_js(&env, schema).map_err(|e| code_err_to_raw(&env, e))?;
            let change = self.inner.set_schema(&parsed).map_err(|e| to_js_error_raw(&env, e))?;
            to_js_json(&env, &change).map_err(|e| code_err_to_raw(&env, e))
        })
    }

    /// Monotonically declares additional types, fields, indexes, or relations without archiving omitted definitions.
    #[napi(ts_return_type = "SchemaChange")]
    pub fn declare_schema(
        &self,
        env: Env,
        #[napi(ts_arg_type = "Schema")] partial: Unknown<'_>,
    ) -> napi::Result<Unknown<'static>> {
        self.health.guarded_raw(&env, "Database.declareSchema", || {
            self.forbid_inside_read_view("declareSchema").map_err(|e| code_err_to_raw(&env, e))?;
            let parsed = parse_schema_js(&env, partial).map_err(|e| code_err_to_raw(&env, e))?;
            let change = self.inner.declare_schema(&parsed).map_err(|e| to_js_error_raw(&env, e))?;
            to_js_json(&env, &change).map_err(|e| code_err_to_raw(&env, e))
        })
    }

    #[napi(ts_return_type = "Schema")]
    pub fn get_schema(&self, env: Env) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.getSchema", || {
            let schema = match self.with_active_read_view(|view| Arc::clone(view.schema())) {
                Some(s) => s,
                None => self.inner.schema().map_err(to_js)?,
            };
            let proto = elmdb::protocol::compiled_to_protocol_schema(&schema, false);
            to_js_json(&env, &proto)
        })
    }

    #[napi]
    pub fn rename_type(
        &self,
        #[napi(ts_arg_type = "string")] old_type: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] new_type: napi::JsString<'_>,
        rewrite_ids: Option<bool>,
    ) -> Result<f64, Code> {
        self.health.guarded("Database.renameType", || {
            self.forbid_inside_read_view("renameType")?;
            let old_type = strict_str(old_type)?;
            let new_type = strict_str(new_type)?;
            let epoch = self.inner.rename_type(&old_type, &new_type, rewrite_ids.unwrap_or(false)).map_err(to_js)?;
            Ok(epoch as f64)
        })
    }

    #[napi]
    pub fn rename_field(
        &self,
        #[napi(ts_arg_type = "string")] type_name: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] old_field: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] new_field: napi::JsString<'_>,
    ) -> Result<f64, Code> {
        self.health.guarded("Database.renameField", || {
            self.forbid_inside_read_view("renameField")?;
            let type_name = strict_str(type_name)?;
            let old_field = strict_str(old_field)?;
            let new_field = strict_str(new_field)?;
            let epoch = self.inner.rename_field(&type_name, &old_field, &new_field).map_err(to_js)?;
            Ok(epoch as f64)
        })
    }

    #[napi]
    pub fn rename_relation(
        &self,
        #[napi(ts_arg_type = "string")] old_rel: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] new_rel: napi::JsString<'_>,
    ) -> Result<f64, Code> {
        self.health.guarded("Database.renameRelation", || {
            self.forbid_inside_read_view("renameRelation")?;
            let old_rel = strict_str(old_rel)?;
            let new_rel = strict_str(new_rel)?;
            let epoch = self.inner.rename_relation(&old_rel, &new_rel).map_err(to_js)?;
            Ok(epoch as f64)
        })
    }

    /// Executes an atomic `elmdb-wire` binary batch directly (single FFI crossing, zero MsgPack/JSON).
    #[napi(ts_return_type = "BatchResult")]
    pub fn execute_wire_batch(&self, env: Env, payload: Uint8Array) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.executeWireBatch", || {
            self.forbid_inside_read_view("executeWireBatch")?;
            let res = self.inner.execute_wire_batch(payload.as_ref()).map_err(to_js)?;
            to_js_json(&env, &res)
        })
    }

    /// Runs a strictly-synchronous read-only callback against ONE pinned MVCC snapshot with zero
    /// writer-thread hops (works on both writable and `readOnly: true` databases).
    #[napi(ts_return_type = "unknown")]
    pub fn read(
        &self,
        env: Env,
        #[napi(ts_arg_type = "() => unknown")] callback: Function<(), Unknown<'static>>,
    ) -> napi::Result<Unknown<'static>> {
        self.run_transact_inner(
            &env,
            callback,
            Some(TransactOptions { run_before_commit: None, read_only: Some(true), holds: None }),
            false,
        )
    }

    /// Executes a strictly-synchronous callback inside a write transaction (or native LMDB savepoint when nested).
    ///
    /// - Reads (`get`, `getEdges`, `query`, `getCounter`) and writes (`executeWireBatch`, `nextCounter`, `setCounter`)
    ///   see all uncommitted outer and inner writes immediately (RYOW).
    /// - Throwing rolls back this transaction (or nested savepoint only, preserving outer writes).
    /// - Returning a Promise or thenable aborts immediately with `ASYNC_CALLBACK_FORBIDDEN`.
    /// - `beforeCommit` hooks run once on the outermost commit unless `{ runBeforeCommit: false }`.
    /// - Pass `{ readOnly: true }` to share ONE zero-hop pinned snapshot across all reads in the callback.
    #[napi(ts_return_type = "unknown")]
    pub fn transact(
        &self,
        env: Env,
        #[napi(ts_arg_type = "() => unknown")] callback: Function<(), Unknown<'static>>,
        options: Option<TransactOptions>,
    ) -> napi::Result<Unknown<'static>> {
        self.run_transact_inner(&env, callback, options, false)
    }

    /// Executes a strictly-synchronous callback inside a write transaction (or native savepoint when nested)
    /// and returns a deterministic post-commit receipt `{ value, seq, readSeq, durable }`.
    #[napi(
        ts_return_type = "{ readonly value: unknown; readonly seq: number | null; readonly readSeq: number; readonly durable: boolean }"
    )]
    pub fn transact_with_receipt(
        &self,
        env: Env,
        #[napi(ts_arg_type = "() => unknown")] callback: Function<(), Unknown<'static>>,
        options: Option<TransactOptions>,
    ) -> napi::Result<Unknown<'static>> {
        self.run_transact_inner(&env, callback, options, true)
    }

    fn read_view_key(&self) -> usize {
        std::ptr::from_ref(&*self.inner) as usize
    }

    fn has_active_read_view(&self) -> bool {
        let key = self.read_view_key();
        ACTIVE_READ_VIEWS.with(|stack| stack.borrow().iter().any(|(k, _)| *k == key))
    }

    fn forbid_inside_read_view(&self, op: &str) -> Result<(), Code> {
        if self.has_active_read_view() {
            return Err(to_js(ElmdbError::new(
                ErrorCode::ReadOnly,
                format!("cannot call {op} inside a read-only snapshot scope"),
            )));
        }
        Ok(())
    }

    fn with_active_read_view<R>(&self, f: impl FnOnce(&elmdb::ReadView<'_, '_>) -> R) -> Option<R> {
        let key = self.read_view_key();
        let ptr =
            ACTIVE_READ_VIEWS.with(|stack| stack.borrow().iter().rev().find(|(k, _)| *k == key).map(|(_, p)| *p))?;
        // SAFETY: `ptr` was pushed by an active `Database::read_scoped` frame on this thread and
        // is guaranteed valid until its `ActiveReadViewGuard` drops when `read_scoped` unwinds/returns.
        let view: &elmdb::ReadView<'_, '_> = unsafe { &*ptr.cast::<elmdb::ReadView<'_, '_>>() };
        Some(f(view))
    }

    fn invoke_sync_js_callback(
        &self,
        label: &str,
        raw_env: napi::sys::napi_env,
        raw_fn: napi::sys::napi_value,
        thrown_raw_exc: &mut Option<napi::sys::napi_value>,
        thrown_js: &mut Option<napi::Error>,
    ) -> std::result::Result<Unknown<'static>, ElmdbError> {
        let mut recv = std::ptr::null_mut();
        let mut ret = std::ptr::null_mut();
        // SAFETY: `raw_env` and `raw_fn` are valid N-API handles on this JS thread.
        let recv_st = unsafe { napi::sys::napi_get_undefined(raw_env, &mut recv) };
        if recv_st != napi::sys::Status::napi_ok {
            *thrown_raw_exc = take_pending_exception(raw_env);
            *thrown_js = Some(napi::Error::from_status(napi::Status::from(recv_st)));
            return Err(ElmdbError::new(ErrorCode::Cancelled, "JS transaction receiver lookup failed"));
        }
        let call_st = unsafe { napi::sys::napi_call_function(raw_env, recv, raw_fn, 0, std::ptr::null(), &mut ret) };
        if call_st != napi::sys::Status::napi_ok {
            *thrown_raw_exc = take_pending_exception(raw_env);
            *thrown_js = Some(napi::Error::from_status(napi::Status::from(call_st)));
            return Err(ElmdbError::new(ErrorCode::Cancelled, "JS transaction callback threw"));
        }
        let val = match check_not_thenable_raw(raw_env, ret) {
            ThenableCheck::Value(v) => v,
            ThenableCheck::AsyncForbidden => {
                return Err(ElmdbError::new(
                    ErrorCode::AsyncCallbackForbidden,
                    "synchronous callback must not return a Promise or thenable",
                ));
            }
            ThenableCheck::JsThrown(raw_exc, js_err) => {
                *thrown_raw_exc = raw_exc;
                *thrown_js = Some(js_err);
                return Err(ElmdbError::new(ErrorCode::Cancelled, "JS getter threw while inspecting return value"));
            }
        };
        if let Some(refused) = self.health.refusal(label) {
            return Err(refused);
        }
        Ok(val)
    }

    fn run_transact_inner(
        &self,
        env: &Env,
        callback: Function<(), Unknown<'static>>,
        options: Option<TransactOptions>,
        with_receipt: bool,
    ) -> napi::Result<Unknown<'static>> {
        let read_only_opt = options.as_ref().and_then(|o| o.read_only).unwrap_or(false);
        let label = if read_only_opt && !with_receipt {
            "Database.read"
        } else if with_receipt {
            "Database.transactWithReceipt"
        } else {
            "Database.transact"
        };
        self.health.guarded_raw(env, label, || {
            let holds = whole("holds", options.as_ref().and_then(|o| o.holds), 0.0)
                .map_err(|e| napi::Error::from(JsError::from(e).into_unknown(*env)))?;
            if read_only_opt && holds.is_some() {
                let err = ElmdbError::new(ErrorCode::InvalidArgument, "holds cannot be combined with readOnly: true");
                return Err(napi::Error::from(JsError::from(to_js(err)).into_unknown(*env)));
            }
            let raw_env = env.raw();
            let raw_fn = callback.raw();
            let mut thrown_raw_exc: Option<napi::sys::napi_value> = None;
            let mut thrown_js: Option<napi::Error> = None;

            if read_only_opt {
                let db_key = self.read_view_key();
                let outcome: std::result::Result<(Unknown<'static>, u64, bool), ElmdbError> = if let Some(res) = self
                    .with_active_read_view(|view| {
                        let read_seq = view.read_seq();
                        let val =
                            self.invoke_sync_js_callback(label, raw_env, raw_fn, &mut thrown_raw_exc, &mut thrown_js)?;
                        let durable = if with_receipt { self.inner.is_read_seq_durable(read_seq)? } else { false };
                        Ok((val, read_seq, durable))
                    }) {
                    res
                } else if with_receipt {
                    self.inner
                        .read_scoped_receipt(|view| {
                            let _guard = ActiveReadViewGuard::push(db_key, view);
                            self.invoke_sync_js_callback(label, raw_env, raw_fn, &mut thrown_raw_exc, &mut thrown_js)
                        })
                        .map(|r| (r.value, r.read_seq, r.durable))
                } else {
                    self.inner.read_scoped(|view| {
                        let _guard = ActiveReadViewGuard::push(db_key, view);
                        let read_seq = view.read_seq();
                        let val =
                            self.invoke_sync_js_callback(label, raw_env, raw_fn, &mut thrown_raw_exc, &mut thrown_js)?;
                        Ok((val, read_seq, false))
                    })
                };
                return match outcome {
                    Ok((value, read_seq, durable)) => {
                        if !with_receipt {
                            return Ok(value);
                        }
                        let obj = raw_obj(raw_env)?;
                        set_own_prop_utf8(raw_env, obj, "value", value.raw())?;
                        set_own_prop_utf8(raw_env, obj, "seq", raw_null(raw_env)?)?;
                        let read_seq_f = js_safe_seq_f64(read_seq)
                            .map_err(|e| napi::Error::from(JsError::from(to_js(e)).into_unknown(*env)))?;
                        set_own_prop_utf8(raw_env, obj, "readSeq", raw_f64(raw_env, read_seq_f)?)?;
                        set_own_prop_utf8(raw_env, obj, "durable", raw_bool(raw_env, durable)?)?;
                        // SAFETY: `obj` is a freshly constructed JS object in `raw_env`.
                        unsafe { Unknown::from_napi_value(raw_env, obj) }
                    }
                    Err(elmdb_err) => {
                        if elmdb_err.code == ErrorCode::Cancelled
                            && let Some(raw_exc) = thrown_raw_exc
                        {
                            let _ = unsafe { napi::sys::napi_throw(raw_env, raw_exc) };
                            Err(napi::Error::from_status(napi::Status::PendingException))
                        } else if elmdb_err.code == ErrorCode::Cancelled
                            && let Some(js_err) = thrown_js
                        {
                            Err(js_err)
                        } else {
                            Err(to_js_error_raw(env, elmdb_err))
                        }
                    }
                };
            }

            if self.has_active_read_view() {
                let err = ElmdbError::new(
                    ErrorCode::ReadOnly,
                    "cannot open a writable transact() inside a read-only snapshot scope",
                );
                return Err(napi::Error::from(JsError::from(to_js(err)).into_unknown(*env)));
            }

            let opts = EngineTransactOptions {
                run_before_commit: options.as_ref().and_then(|o| o.run_before_commit).unwrap_or(true),
                wait_durable: false,
                holds,
            };

            let outcome = self.inner.transact_scoped_receipt(opts, || {
                self.invoke_sync_js_callback(label, raw_env, raw_fn, &mut thrown_raw_exc, &mut thrown_js)
            });

            match outcome {
                Ok(receipt) => {
                    if !with_receipt {
                        return Ok(receipt.value);
                    }
                    let obj = raw_obj(raw_env)?;
                    set_own_prop_utf8(raw_env, obj, "value", receipt.value.raw())?;
                    let seq_val = match receipt.seq {
                        Some(s) => {
                            let f = js_safe_seq_f64(s)
                                .map_err(|e| napi::Error::from(JsError::from(to_js(e)).into_unknown(*env)))?;
                            raw_f64(raw_env, f)?
                        }
                        None => raw_null(raw_env)?,
                    };
                    let read_seq_f = js_safe_seq_f64(receipt.read_seq)
                        .map_err(|e| napi::Error::from(JsError::from(to_js(e)).into_unknown(*env)))?;
                    set_own_prop_utf8(raw_env, obj, "seq", seq_val)?;
                    set_own_prop_utf8(raw_env, obj, "readSeq", raw_f64(raw_env, read_seq_f)?)?;
                    set_own_prop_utf8(raw_env, obj, "durable", raw_bool(raw_env, receipt.durable)?)?;
                    // SAFETY: `obj` is a freshly constructed JS object in `raw_env`.
                    unsafe { Unknown::from_napi_value(raw_env, obj) }
                }
                Err(elmdb_err) => {
                    if elmdb_err.code == ErrorCode::Cancelled
                        && let Some(raw_exc) = thrown_raw_exc
                    {
                        // SAFETY: Rethrow the exact captured JS value (Error or primitive) verbatim.
                        let _ = unsafe { napi::sys::napi_throw(raw_env, raw_exc) };
                        Err(napi::Error::from_status(napi::Status::PendingException))
                    } else if elmdb_err.code == ErrorCode::Cancelled
                        && let Some(js_err) = thrown_js
                    {
                        Err(js_err)
                    } else {
                        Err(to_js_error_raw(env, elmdb_err))
                    }
                }
            }
        })
    }

    /// Returns `true` when currently inside an active `transact()` or `beforeCommit` write unit on this handle.
    #[napi]
    pub fn in_unit(&self) -> Result<bool, Code> {
        self.health.guarded("Database.inUnit", || Ok(self.inner.in_unit()))
    }

    /// Returns the newest committed sequence number in O(1) without computing full `DatabaseStats`.
    #[napi]
    pub fn last_commit(&self) -> Result<f64, Code> {
        self.health.guarded("Database.lastCommit", || {
            let seq = match self.with_active_read_view(|view| view.read_seq()) {
                Some(s) => s,
                None => self.inner.last_commit().map_err(to_js)?,
            };
            js_safe_seq_f64(seq).map_err(to_js)
        })
    }

    /// Atomically increments and returns the named persistent counter (`1, 2, 3, ...`).
    /// Participates in the active `transact()` / `beforeCommit` savepoint and rolls back on abort.
    #[napi]
    pub fn next_counter(&self, #[napi(ts_arg_type = "string")] name: napi::JsString<'_>) -> Result<f64, Code> {
        self.health.guarded("Database.nextCounter", || {
            self.forbid_inside_read_view("nextCounter")?;
            let name = strict_str(name)?;
            let val = self.inner.next_counter_bounded(&name, MAX_SAFE_JS_U64).map_err(to_js)?;
            counter_to_js_safe(val)
        })
    }

    /// Reads the current value of the named persistent counter (`0` if unset), with RYOW inside `transact()`.
    #[napi]
    pub fn get_counter(&self, #[napi(ts_arg_type = "string")] name: napi::JsString<'_>) -> Result<f64, Code> {
        self.health.guarded("Database.getCounter", || {
            let name = strict_str(name)?;
            let val = match self.with_active_read_view(|view| view.get_counter(&name)) {
                Some(res) => res.map_err(to_js)?,
                None => self.inner.get_counter(&name).map_err(to_js)?,
            };
            counter_to_js_safe(val)
        })
    }

    /// Sets the named persistent counter (e.g. preserving imported high-water marks).
    /// Participates in the active `transact()` / `beforeCommit` savepoint and rolls back on abort.
    #[napi]
    pub fn set_counter(
        &self,
        #[napi(ts_arg_type = "string")] name: napi::JsString<'_>,
        value: f64,
    ) -> Result<(), Code> {
        self.health.guarded("Database.setCounter", || {
            self.forbid_inside_read_view("setCounter")?;
            let name = strict_str(name)?;
            let val = whole("value", Some(value), 0.0)?.expect("present");
            self.inner.set_counter(&name, val).map_err(to_js)
        })
    }

    /// Sets primary vector embeddings for `extId` on `indexName`.
    #[napi]
    pub fn set_embeddings(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] index_name: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] ext_id: napi::JsString<'_>,
        #[napi(ts_arg_type = "Array<Array<number>>")] vectors: Unknown<'_>,
    ) -> Result<(), Code> {
        self.health.guarded("Database.setEmbeddings", || {
            self.forbid_inside_read_view("setEmbeddings")?;
            let index_name = strict_str(index_name)?;
            let ext_id = strict_str(ext_id)?;
            let f32_vecs =
                extract_bounded_array(env.raw(), vectors.raw(), MAX_EMBEDDING_CHUNKS, "vectors", |raw_env, inner| {
                    extract_bounded_array(raw_env, inner, MAX_EMBEDDING_DIMS, "embedding vector", parse_finite_f32)
                })?;
            self.inner.set_embeddings(&index_name, &ext_id, &f32_vecs).map_err(to_js)
        })
    }

    /// Permanently destroys all entities belonging to an archived type.
    #[napi]
    pub fn purge_archived(&self, #[napi(ts_arg_type = "string")] type_name: napi::JsString<'_>) -> Result<f64, Code> {
        self.health.guarded("Database.purgeArchived", || {
            self.forbid_inside_read_view("purgeArchived")?;
            let type_name = strict_str(type_name)?;
            let count = self.inner.purge_archived(&type_name).map_err(to_js)?;
            Ok(count as f64)
        })
    }

    /// Registers a synchronous same-thread JS `beforeCommit` hook.
    ///
    /// The callback receives `{ entities, edges }` inside a native LMDB nested savepoint:
    /// - Full read-your-own-writes (`get`, `getField`, `getEdges`, `query`, `getCounter`, `nextCounter`, `setCounter`,
    ///   `executeWireBatch`, and nested `transact`) are available directly inside the hook.
    /// - Throwing an error aborts the commit cleanly with `HOOK_ABORTED`.
    /// - Returning a `Uint8Array`/`Buffer` containing an `elmdb-wire` batch applies those derived writes
    ///   in the same savepoint cascade (up to `MAX_HOOK_ROUNDS`).
    #[napi]
    pub fn register_before_commit(
        &self,
        env: Env,
        #[napi(ts_arg_type = "Array<string> | null | undefined")] type_names: Option<Unknown<'_>>,
        #[napi(
            ts_arg_type = "(delta: { entities: Array<{ id: string; typeName: string; op: 'create' | 'update' | 'trash' | 'restore' | 'destroy' }>; edges: Array<{ relKind: string; op: 'link' | 'unlink' | 'update'; sourceId: string; targetId: string }> }) => unknown"
        )]
        callback: Function<serde_json::Value, Unknown<'static>>,
    ) -> Result<f64, Code> {
        self.health.guarded("Database.registerBeforeCommit", || {
            self.forbid_inside_read_view("registerBeforeCommit")?;
            ensure_js_hook_env_cleanup(&env)?;
            let schema = self.inner.schema().map_err(to_js)?;
            let wants = match type_names {
                None => TypeMask::all(),
                Some(raw_names) => {
                    let vtype = raw_names.get_type().map_err(|_| {
                        clear_pending_exception(env.raw());
                        bad_arg("invalid typeNames argument")
                    })?;
                    if matches!(vtype, ValueType::Undefined | ValueType::Null) {
                        TypeMask::all()
                    } else {
                        let names = extract_bounded_array(
                            env.raw(),
                            raw_names.raw(),
                            MAX_BEFORE_COMMIT_TYPE_NAMES,
                            "typeNames",
                            strict_raw_str,
                        )?;
                        let mut m = TypeMask::empty();
                        for name in names {
                            let td = schema.type_by_name(&name).ok_or_else(|| {
                                to_js(ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{name}'")))
                            })?;
                            m.insert(td.id);
                        }
                        m
                    }
                }
            };

            let func_ref = callback
                .create_ref()
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))?;
            let js_key = NEXT_JS_HOOK_KEY.fetch_add(1, Ordering::Relaxed);
            JS_HOOKS.with(|m| m.borrow_mut().insert(js_key, (env.raw(), func_ref)));
            let expected_thread: ThreadId = std::thread::current().id();
            let hook_health = self.health.clone();

            let register_res = self.inner.register_host_before_commit(
                wants,
                Arc::new(move |delta| {
                    if std::thread::current().id() != expected_thread {
                        return Err(ElmdbError::new(
                            ErrorCode::HookAborted,
                            "JS beforeCommit hook cannot run from an off-thread write",
                        ));
                    }
                    let entities: Vec<serde_json::Value> = delta
                        .entities
                        .iter()
                        .map(|d| {
                            serde_json::json!({
                                "id": d.id,
                                "typeName": d.type_name,
                                "op": d.op,
                            })
                        })
                        .collect();
                    let edges: Vec<serde_json::Value> = delta
                        .edges
                        .iter()
                        .map(|e| {
                            serde_json::json!({
                                "relKind": e.rel_kind,
                                "op": e.op,
                                "sourceId": e.source_id,
                                "targetId": e.target_id,
                            })
                        })
                        .collect();
                    let payload = serde_json::json!({
                        "entities": entities,
                        "edges": edges,
                    });

                    // Extract `raw_env`, then borrow the local `Function` and DROP the `RefCell` borrow BEFORE
                    // calling into JS so re-entrant `registerBeforeCommit` / `unregisterBeforeCommit` / `close` never panics!
                    let maybe_raw_env: Option<napi::sys::napi_env> =
                        JS_HOOKS.with(|m| m.borrow().get(&js_key).map(|(e, _)| *e));
                    let maybe_frame: elmdb::Result<Option<Vec<u8>>> = match maybe_raw_env {
                        None => Ok(None),
                        Some(raw_env) => {
                            let js_env = Env::from_raw(raw_env);
                            let maybe_func: elmdb::Result<Option<Function<'_, serde_json::Value, Unknown<'static>>>> =
                                JS_HOOKS.with(|m| {
                                    let map = m.borrow();
                                    let Some((_, fref)) = map.get(&js_key) else {
                                        return Ok(None);
                                    };
                                    let func = fref
                                        .borrow_back(&js_env)
                                        .map_err(|e| ElmdbError::new(ErrorCode::HookAborted, e.reason.clone()))?;
                                    Ok(Some(func))
                                });
                            match maybe_func? {
                                None => Ok(None),
                                Some(func) => {
                                    let call_res = call_js_hook_sync(&js_env, func, payload);
                                    if let Some(refused) = hook_health.refusal("Database.beforeCommit") {
                                        return Err(refused);
                                    }
                                    let ret = call_res?;
                                    let ret = match check_not_thenable(&js_env, ret) {
                                        ThenableCheck::Value(v) => v,
                                        ThenableCheck::AsyncForbidden => {
                                            return Err(ElmdbError::new(
                                                ErrorCode::AsyncCallbackForbidden,
                                                "beforeCommit hooks must be synchronous (Promises and async callbacks are forbidden)",
                                            ));
                                        }
                                        ThenableCheck::JsThrown(raw_exc, e) => {
                                            if let Some(refused) = hook_health.refusal("Database.beforeCommit") {
                                                return Err(refused);
                                            }
                                            return Err(extract_hook_error_value(js_env.raw(), raw_exc, e));
                                        }
                                    };
                                    // Re-check handle health AFTER `.then` inspection too: a hostile `.then` getter
                                    // can trigger and swallow a nested panic before returning a wire batch!
                                    if let Some(refused) = hook_health.refusal("Database.beforeCommit") {
                                        return Err(refused);
                                    }
                                    let vtype = ret
                                        .get_type()
                                        .map_err(|e| extract_and_clear_hook_error(&js_env, e))?;
                                    if matches!(vtype, ValueType::Undefined | ValueType::Null) {
                                        Ok(None)
                                    } else {
                                        let bytes = Uint8Array::from_unknown(ret).map_err(|e| {
                                            clear_pending_exception(js_env.raw());
                                            ElmdbError::new(
                                                ErrorCode::InvalidArgument,
                                                format!(
                                                    "beforeCommit hook must return void/null or Uint8Array wire batch: {e}"
                                                ),
                                            )
                                        })?;
                                        Ok(Some(bytes.as_ref().to_vec()))
                                    }
                                }
                            }
                        }
                    };

                    maybe_frame
                }),
            );

            let engine_hook_id = match register_res {
                Ok(id) => id,
                Err(err) => {
                    let _ = JS_HOOKS.try_with(|m| m.borrow_mut().remove(&js_key));
                    return Err(to_js(err));
                }
            };

            self.js_hooks.borrow_mut().push((engine_hook_id, js_key));
            Ok(engine_hook_id as f64)
        })
    }

    #[napi]
    pub fn unregister_before_commit(&self, hook_id: f64) -> Result<bool, Code> {
        self.health.guarded("Database.unregisterBeforeCommit", || {
            let id = whole("hookId", Some(hook_id), 1.0)?.expect("present");
            let removed = self.inner.unregister_before_commit(id);
            let mut hooks = self.js_hooks.borrow_mut();
            if let Some(pos) = hooks.iter().position(|(eid, _)| *eid == id) {
                let (_, js_key) = hooks.remove(pos);
                let _ = JS_HOOKS.try_with(|m| m.borrow_mut().remove(&js_key));
            }
            Ok(removed)
        })
    }

    /// Reads one entity row by external ID with all `EntityRef`s resolved in a single pinned MVCC snapshot.
    #[napi(ts_return_type = "Row | null")]
    pub fn get(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] ext_id: napi::JsString<'_>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.get", || {
            let ext_id = strict_str(ext_id)?;
            let row = match self.with_active_read_view(|view| view.get_canonical_row_resolved(&ext_id)) {
                Some(res) => res.map_err(to_js)?,
                None => self.inner.get_canonical_row_resolved(&ext_id).map_err(to_js)?,
            };
            canonical_row_opt_to_js(&env, row.as_ref())
        })
    }

    /// Reads a single field of `extId` via O(log F) `FieldDir` binary search without decoding sibling fields.
    /// Returns `undefined` when the entity or field is absent, and `null` when the field value is explicitly `null`.
    #[napi(ts_return_type = "unknown")]
    pub fn get_field(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] ext_id: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] field_name: napi::JsString<'_>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.getField", || {
            let ext_id = strict_str(ext_id)?;
            let field_name = strict_str(field_name)?;
            let val = match self.with_active_read_view(|view| view.get_field(&ext_id, &field_name)) {
                Some(res) => res.map_err(to_js)?,
                None => self.inner.get_field(&ext_id, &field_name).map_err(to_js)?,
            };
            canonical_value_opt_to_js(&env, val.as_ref())
        })
    }

    /// Lists outgoing, incoming, or both-direction relations for `extId`, optionally filtered by `relKind` and `targetId`.
    #[napi(ts_return_type = "Array<RelationRow>")]
    pub fn get_edges(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] ext_id: napi::JsString<'_>,
        #[napi(ts_arg_type = "string | null | undefined")] rel_kind: Option<napi::JsString<'_>>,
        #[napi(ts_arg_type = "string | null | undefined")] dir: Option<napi::JsString<'_>>,
        #[napi(ts_arg_type = "string | null | undefined")] target_id: Option<napi::JsString<'_>>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.getEdges", || {
            let ext_id = strict_str(ext_id)?;
            let rel_kind = strict_opt_str(rel_kind)?;
            let dir = strict_opt_str(dir)?;
            let target_id = strict_opt_str(target_id)?;
            let d = parse_edge_dir(dir.as_deref())?;
            let out = match self.with_active_read_view(|view| {
                view.get_canonical_edges_resolved_filtered(&ext_id, rel_kind.as_deref(), d, target_id.as_deref())
            }) {
                Some(res) => res.map_err(to_js)?,
                None => self
                    .inner
                    .get_canonical_edges_resolved_filtered(&ext_id, rel_kind.as_deref(), d, target_id.as_deref())
                    .map_err(to_js)?,
            };
            canonical_edges_to_js(&env, &out)
        })
    }

    /// Executes a `QuerySpec` synchronously on a pinned lock-free MVCC read snapshot.
    #[napi(ts_return_type = "QueryAnswer")]
    pub fn query(
        &self,
        env: Env,
        #[napi(ts_arg_type = "QuerySpec")] spec: Unknown<'_>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.query", || {
            let parsed = parse_query_spec_js(&env, spec)?;
            let answer = match self
                .with_active_read_view(|view| view.execute_query_spec_canonical(&parsed, ExecBudgets::default()))
            {
                Some(res) => res.map_err(to_js)?,
                None => self.inner.execute_query_spec_canonical(&parsed, ExecBudgets::default()).map_err(to_js)?,
            };
            canonical_answer_to_js_code(&env, &answer)
        })
    }

    /// Executes a `QuerySpec` off-thread on Node's libuv worker pool.
    #[napi(ts_return_type = "Promise<QueryAnswer>")]
    pub fn query_async(
        &self,
        env: Env,
        #[napi(ts_arg_type = "QuerySpec")] spec: Unknown<'_>,
    ) -> Result<AsyncTask<Job<CanonicalQueryAnswer, Unknown<'static>>>, Code> {
        self.health.guarded("Database.queryAsync", || {
            let parsed = parse_query_spec_js(&env, spec)?;
            Ok(AsyncTask::new(Job::new(
                self.inner.again(),
                self.health.clone(),
                "Database.queryAsync",
                move |db| db.execute_query_spec_canonical(&parsed, ExecBudgets::default()),
                jobs::canonical_answer,
            )))
        })
    }

    // -----------------------------------------------------------------------
    // Sans-I/O Live Query Watch Hub
    // -----------------------------------------------------------------------

    #[napi]
    pub fn register_watch(
        &self,
        env: Env,
        #[napi(ts_arg_type = "QuerySpec")] spec: Unknown<'_>,
        policy: Option<WatchPolicyOptions>,
        now_ms: Option<f64>,
    ) -> Result<WatchRegistration, Code> {
        self.health.guarded("Database.registerWatch", || {
            self.forbid_inside_read_view("registerWatch")?;
            let parsed = parse_query_spec_js(&env, spec)?;
            let pol = parse_watch_policy(policy)?;
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let (wid, ans) = self.inner.register_query_watch_canonical(&parsed, pol, now).map_err(to_js)?;
            let answer = canonical_answer_to_js_code(&env, &ans)?;
            Ok(WatchRegistration { watch_id: wid.0 as f64, answer })
        })
    }

    #[napi]
    pub fn rerun_watch(
        &self,
        env: Env,
        watch_id: f64,
        #[napi(ts_arg_type = "QuerySpec")] spec: Unknown<'_>,
        now_ms: Option<f64>,
        cost_ms: Option<f64>,
    ) -> Result<WatchRerun, Code> {
        self.health.guarded("Database.rerunWatch", || {
            self.forbid_inside_read_view("rerunWatch")?;
            let id = WatchId(whole("watchId", Some(watch_id), 1.0)?.expect("present"));
            let parsed = parse_query_spec_js(&env, spec)?;
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let cost = whole("costMs", cost_ms, 0.0)?.unwrap_or(1);
            let (ans, changed) = self.inner.rerun_query_watch_canonical(id, &parsed, now, cost).map_err(to_js)?;
            let answer = canonical_answer_to_js_code(&env, &ans)?;
            Ok(WatchRerun { answer, changed })
        })
    }

    /// Reruns a registered watch using its stored canonical query spec (zero JS QuerySpec re-parse).
    #[napi]
    pub fn rerun_stored_watch(
        &self,
        env: Env,
        watch_id: f64,
        now_ms: Option<f64>,
        cost_ms: Option<f64>,
    ) -> Result<WatchRerun, Code> {
        self.health.guarded("Database.rerunStoredWatch", || {
            self.forbid_inside_read_view("rerunStoredWatch")?;
            let id = WatchId(whole("watchId", Some(watch_id), 1.0)?.expect("present"));
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let cost = whole("costMs", cost_ms, 0.0)?.unwrap_or(1);
            let (ans, changed) = self.inner.rerun_registered_watch(id, now, cost).map_err(to_js)?;
            let answer = canonical_answer_to_js_code(&env, &ans)?;
            Ok(WatchRerun { answer, changed })
        })
    }

    /// Single-crossing watch drain: claims the next due watch and executes its stored query in one
    /// N-API call when `expectedWatchCount` matches the database's active watch count.
    #[napi(
        ts_return_type = "{ kind: 'ownerFilter' } | { kind: 'idle'; nextWakeDelayMs: number | null; settled: boolean } | { kind: 'ran'; watchId: number; answer: QueryAnswer; changed: boolean; costMs: number } | { kind: 'error'; watchId: number; error: { code: string; message: string; path?: string; declaredBy?: string } }"
    )]
    pub fn drain_due_watch(
        &self,
        env: Env,
        now_ms: Option<f64>,
        elapsed_turn_ms: Option<f64>,
        expected_watch_count: Option<f64>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.drainDueWatch", || {
            self.forbid_inside_read_view("drainDueWatch")?;
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let elapsed = whole("elapsedTurnMs", elapsed_turn_ms, 0.0)?.unwrap_or(0);
            let expected = whole("expectedWatchCount", expected_watch_count, 0.0)?.map(|n| n as usize);
            let raw_env = env.raw();
            let obj = raw_obj(raw_env).map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
            let set_raw = |k: &str, v: napi::sys::napi_value| -> Result<(), Code> {
                set_own_prop_utf8(raw_env, obj, k, v)
                    .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))
            };
            let str_raw = |s: &str| -> Result<napi::sys::napi_value, Code> {
                raw_utf8_str(raw_env, s).map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))
            };
            match self.inner.drain_due_watch(now, elapsed, expected) {
                elmdb::DrainDueWatch::NeedsOwnerFilter => {
                    set_raw("kind", str_raw("ownerFilter")?)?;
                }
                elmdb::DrainDueWatch::Idle { next_wake_delay_ms, settled } => {
                    set_raw("kind", str_raw("idle")?)?;
                    let delay_val = match next_wake_delay_ms {
                        Some(d) => raw_f64(raw_env, d as f64)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?,
                        None => raw_null(raw_env)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?,
                    };
                    set_raw("nextWakeDelayMs", delay_val)?;
                    set_raw(
                        "settled",
                        raw_bool(raw_env, settled)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?,
                    )?;
                }
                elmdb::DrainDueWatch::Ran { watch_id, answer, changed, cost_ms } => {
                    set_raw("kind", str_raw("ran")?)?;
                    set_raw(
                        "watchId",
                        raw_f64(raw_env, watch_id.0 as f64)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?,
                    )?;
                    let ans_js = canonical_answer_to_js_code(&env, &answer)?;
                    set_raw("answer", ans_js.raw())?;
                    set_raw(
                        "changed",
                        raw_bool(raw_env, changed)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?,
                    )?;
                    set_raw(
                        "costMs",
                        raw_f64(raw_env, cost_ms as f64)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?,
                    )?;
                }
                elmdb::DrainDueWatch::WatchError { watch_id, error } => {
                    set_raw("kind", str_raw("error")?)?;
                    set_raw(
                        "watchId",
                        raw_f64(raw_env, watch_id.0 as f64)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?,
                    )?;
                    let err_obj =
                        raw_obj(raw_env).map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
                    set_own_prop_utf8(raw_env, err_obj, "code", str_raw(error.code.as_str())?)
                        .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
                    set_own_prop_utf8(raw_env, err_obj, "message", str_raw(&error.message)?)
                        .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
                    if let Some(ref p) = error.path {
                        set_own_prop_utf8(raw_env, err_obj, "path", str_raw(p)?)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
                    }
                    if let Some(ref d) = error.declared_by {
                        set_own_prop_utf8(raw_env, err_obj, "declaredBy", str_raw(d)?)
                            .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
                    }
                    set_raw("error", err_obj)?;
                }
            }
            unsafe { Unknown::from_napi_value(raw_env, obj) }
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))
        })
    }

    #[napi]
    pub fn unregister_watch(&self, watch_id: f64) -> Result<bool, Code> {
        self.health.guarded("Database.unregisterWatch", || {
            let id = WatchId(whole("watchId", Some(watch_id), 1.0)?.expect("present"));
            Ok(self.inner.unregister_watch(id))
        })
    }

    #[napi]
    pub fn catch_up_cross_process(&self, now_ms: Option<f64>) -> Result<Vec<f64>, Code> {
        self.health.guarded("Database.catchUpCrossProcess", || {
            self.forbid_inside_read_view("catchUpCrossProcess")?;
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let dirty = self.inner.catch_up_cross_process(now).map_err(to_js)?;
            Ok(dirty.into_iter().map(|id| id.0 as f64).collect())
        })
    }

    #[napi(ts_return_type = "WatchTick")]
    pub fn tick_watches(&self, env: Env, now_ms: Option<f64>) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.tickWatches", || {
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let t = self.inner.tick_watches(now);
            let raw_env = env.raw();
            let map_e = |e: napi::Error| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason);
            let obj = raw_obj(raw_env).map_err(map_e)?;
            let due_arr = raw_arr(raw_env, &t.due_ids, |e, id| raw_f64(e, id.0 as f64)).map_err(map_e)?;
            set_own_prop_utf8(raw_env, obj, "dueIds", due_arr).map_err(map_e)?;
            let delay_val = match t.next_wake_delay_ms {
                Some(d) => raw_f64(raw_env, d as f64).map_err(map_e)?,
                None => raw_null(raw_env).map_err(map_e)?,
            };
            set_own_prop_utf8(raw_env, obj, "nextWakeDelayMs", delay_val).map_err(map_e)?;
            set_own_prop_utf8(raw_env, obj, "settled", raw_bool(raw_env, t.settled).map_err(map_e)?).map_err(map_e)?;
            unsafe { Unknown::from_napi_value(raw_env, obj) }.map_err(map_e)
        })
    }

    #[napi]
    pub fn next_due_watch(&self, now_ms: Option<f64>, elapsed_turn_ms: Option<f64>) -> Result<NextDueWatch, Code> {
        self.health.guarded("Database.nextDueWatch", || {
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let elapsed = whole("elapsedTurnMs", elapsed_turn_ms, 0.0)?.unwrap_or(0);
            let nd = self.inner.next_due_watch(now, elapsed);
            Ok(NextDueWatch {
                watch_id: nd.watch_id.map(|id| id.0 as f64),
                next_wake_delay_ms: nd.next_wake_delay_ms.map(|d| d as f64),
                settled: nd.settled,
            })
        })
    }

    #[napi]
    pub fn begin_watch_run(&self, watch_id: f64) -> Result<bool, Code> {
        self.health.guarded("Database.beginWatchRun", || {
            let id = WatchId(whole("watchId", Some(watch_id), 1.0)?.expect("present"));
            Ok(self.inner.begin_watch_run(id))
        })
    }

    #[napi]
    pub fn abort_watch_run(&self, watch_id: f64, requeue_dirty: bool, now_ms: Option<f64>) -> Result<bool, Code> {
        self.health.guarded("Database.abortWatchRun", || {
            let id = WatchId(whole("watchId", Some(watch_id), 1.0)?.expect("present"));
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            Ok(self.inner.abort_watch_run(id, requeue_dirty, now))
        })
    }

    #[napi]
    pub fn caught_up(&self, now_ms: Option<f64>, soon: Option<bool>) -> Result<bool, Code> {
        self.health.guarded("Database.caughtUp", || {
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            Ok(self.inner.caught_up(now, soon.unwrap_or(false)))
        })
    }

    #[napi]
    pub fn watches_settled(&self) -> Result<bool, Code> {
        self.health.guarded("Database.watchesSettled", || Ok(self.inner.watches_settled()))
    }

    #[napi]
    pub fn stop_watches(&self) -> Result<(), Code> {
        self.health.unrefused("Database.stopWatches", || {
            self.forbid_inside_read_view("stopWatches")?;
            self.inner.stop_watches();
            Ok(())
        })
    }

    /// Executes a synchronous read-only closure watch callback inside ONE zero-hop tracked
    /// snapshot (`hardwood::Db::read_tracked`) and stores its exact read ranges under `watch_id`.
    #[napi(ts_return_type = "{ value: unknown; readSeq: number }")]
    pub fn read_tracked_watch(
        &self,
        env: &Env,
        watch_id: f64,
        callback: Function<'_, (), Unknown<'_>>,
    ) -> napi::Result<Unknown<'static>> {
        self.health.guarded_raw(env, "Database.readTrackedWatch", || {
            let wid = whole("watchId", Some(watch_id), 1.0)
                .map_err(|e| napi::Error::from(JsError::from(e).into_unknown(*env)))?
                .expect("required");
            let raw_env = env.raw();
            let raw_fn = callback.raw();
            let db_key = self.read_view_key();
            let mut thrown_raw_exc: Option<napi::sys::napi_value> = None;
            let mut thrown_js: Option<napi::Error> = None;
            let outcome = self.inner.read_tracked_watch(wid, |view| {
                thrown_raw_exc = None;
                thrown_js = None;
                let _guard = ActiveReadViewGuard::push(db_key, view);
                self.invoke_sync_js_callback(
                    "Database.readTrackedWatch",
                    raw_env,
                    raw_fn,
                    &mut thrown_raw_exc,
                    &mut thrown_js,
                )
            });
            match outcome {
                Ok((value, read_seq)) => {
                    let obj = raw_obj(raw_env)?;
                    set_own_prop_utf8(raw_env, obj, "value", value.raw())?;
                    let read_seq_f = js_safe_seq_f64(read_seq)
                        .map_err(|e| napi::Error::from(JsError::from(to_js(e)).into_unknown(*env)))?;
                    set_own_prop_utf8(raw_env, obj, "readSeq", raw_f64(raw_env, read_seq_f)?)?;
                    // SAFETY: `obj` is a freshly constructed JS object in `raw_env`.
                    unsafe { Unknown::from_napi_value(raw_env, obj) }
                }
                Err(elmdb_err) => {
                    if elmdb_err.code == ErrorCode::Cancelled
                        && let Some(raw_exc) = thrown_raw_exc
                    {
                        let _ = unsafe { napi::sys::napi_throw(raw_env, raw_exc) };
                        Err(napi::Error::from_status(napi::Status::PendingException))
                    } else if elmdb_err.code == ErrorCode::Cancelled
                        && let Some(js_err) = thrown_js
                    {
                        Err(js_err)
                    } else {
                        Err(to_js_error_raw(env, elmdb_err))
                    }
                }
            }
        })
    }

    /// Returns `true` iff any range observed by tracked watch `watch_id` may have changed since
    /// its last tracked snapshot (0 disk reads on hardwood's in-memory commit journal).
    #[napi]
    pub fn tracked_watch_changed(&self, watch_id: f64) -> Result<bool, Code> {
        self.health.guarded("Database.trackedWatchChanged", || {
            self.forbid_inside_read_view("trackedWatchChanged")?;
            let wid = whole("watchId", Some(watch_id), 1.0)?.expect("required");
            self.inner.tracked_watch_changed(wid).map_err(to_js)
        })
    }

    /// Releases the tracked read ranges recorded for closure watch `watch_id`.
    #[napi]
    pub fn unregister_tracked_watch(&self, watch_id: f64) -> Result<bool, Code> {
        self.health.guarded("Database.unregisterTrackedWatch", || {
            let wid = whole("watchId", Some(watch_id), 1.0)?.expect("required");
            Ok(self.inner.unregister_tracked_watch(wid))
        })
    }

    // -----------------------------------------------------------------------
    // Maintenance, Integrity, Backup, Dump, Close
    // -----------------------------------------------------------------------

    #[napi]
    pub fn drive_background_work(&self, max_entities: Option<f64>) -> Result<bool, Code> {
        self.health.guarded("Database.driveBackgroundWork", || {
            self.forbid_inside_read_view("driveBackgroundWork")?;
            let max = whole("maxEntities", max_entities, 1.0)?.unwrap_or(1024) as usize;
            self.inner.drive_background_work(max).map_err(to_js)
        })
    }

    #[napi]
    pub fn sync(&self) -> Result<(), Code> {
        self.health.guarded("Database.sync", || {
            self.forbid_inside_read_view("sync")?;
            self.inner.sync().map_err(to_js)
        })
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn sync_async(&self) -> Result<AsyncTask<Job<(), ()>>, Code> {
        self.health.guarded("Database.syncAsync", || {
            self.forbid_inside_read_view("syncAsync")?;
            Ok(AsyncTask::new(Job::new(
                self.inner.again(),
                self.health.clone(),
                "Database.syncAsync",
                |db| db.sync(),
                jobs::nothing,
            )))
        })
    }

    #[napi]
    pub fn flush(&self) -> Result<(), Code> {
        self.health.guarded("Database.flush", || {
            self.forbid_inside_read_view("flush")?;
            self.inner.flush().map_err(to_js)
        })
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn flush_async(&self) -> Result<AsyncTask<Job<(), ()>>, Code> {
        self.health.guarded("Database.flushAsync", || {
            self.forbid_inside_read_view("flushAsync")?;
            Ok(AsyncTask::new(Job::new(
                self.inner.again(),
                self.health.clone(),
                "Database.flushAsync",
                |db| db.flush(),
                jobs::nothing,
            )))
        })
    }

    #[napi(ts_return_type = "CheckReport")]
    pub fn check(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string | null | undefined")] index_name: Option<napi::JsString<'_>>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.check", || {
            self.forbid_inside_read_view("check")?;
            let index_name = strict_opt_str(index_name)?;
            let rep = self.inner.check(index_name.as_deref()).map_err(to_js)?;
            to_js_json(&env, &rep)
        })
    }

    #[napi(ts_return_type = "Promise<CheckReport>")]
    pub fn check_async(
        &self,
        #[napi(ts_arg_type = "string | null | undefined")] index_name: Option<napi::JsString<'_>>,
    ) -> Result<AsyncTask<Job<serde_json::Value, Unknown<'static>>>, Code> {
        self.health.guarded("Database.checkAsync", || {
            self.forbid_inside_read_view("checkAsync")?;
            let index_name = strict_opt_str(index_name)?;
            Ok(AsyncTask::new(Job::new(
                self.inner.again(),
                self.health.clone(),
                "Database.checkAsync",
                move |db| {
                    let rep = db.check(index_name.as_deref())?;
                    serde_json::to_value(&rep)
                        .map_err(|e| ElmdbError::new(ErrorCode::Internal, format!("serialize check report: {e}")))
                },
                jobs::value,
            )))
        })
    }

    #[napi]
    pub fn rebuild(
        &self,
        #[napi(ts_arg_type = "string | null | undefined")] index_name: Option<napi::JsString<'_>>,
    ) -> Result<(), Code> {
        self.health.guarded("Database.rebuild", || {
            self.forbid_inside_read_view("rebuild")?;
            let index_name = strict_opt_str(index_name)?;
            self.inner.rebuild(index_name.as_deref()).map_err(to_js)
        })
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn rebuild_async(
        &self,
        #[napi(ts_arg_type = "string | null | undefined")] index_name: Option<napi::JsString<'_>>,
    ) -> Result<AsyncTask<Job<(), ()>>, Code> {
        self.health.guarded("Database.rebuildAsync", || {
            self.forbid_inside_read_view("rebuildAsync")?;
            let index_name = strict_opt_str(index_name)?;
            Ok(AsyncTask::new(Job::new(
                self.inner.again(),
                self.health.clone(),
                "Database.rebuildAsync",
                move |db| db.rebuild(index_name.as_deref()),
                jobs::nothing,
            )))
        })
    }

    #[napi(ts_return_type = "DatabaseStats")]
    pub fn stats(&self, env: Env) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.stats", || {
            self.forbid_inside_read_view("stats")?;
            let st = self.inner.stats().map_err(to_js)?;
            to_js_json(&env, &st)
        })
    }

    #[napi(ts_return_type = "Array<IndexStatus>")]
    pub fn index_status(&self, env: Env) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.indexStatus", || {
            self.forbid_inside_read_view("indexStatus")?;
            let st = self.inner.index_status().map_err(to_js)?;
            to_js_json(&env, &st)
        })
    }

    #[napi]
    pub fn backup(
        &self,
        #[napi(ts_arg_type = "string")] target_dir: napi::JsString<'_>,
        overwrite_backup: Option<bool>,
    ) -> Result<(), Code> {
        self.health.guarded("Database.backup", || {
            self.forbid_inside_read_view("backup")?;
            let target_dir = strict_str(target_dir)?;
            let mode = if overwrite_backup.unwrap_or(false) { BackupInto::Backups } else { BackupInto::New };
            self.inner.backup_into(&target_dir, mode).map_err(to_js)
        })
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn backup_async(
        &self,
        #[napi(ts_arg_type = "string")] target_dir: napi::JsString<'_>,
        overwrite_backup: Option<bool>,
    ) -> Result<AsyncTask<Job<(), ()>>, Code> {
        self.health.guarded("Database.backupAsync", || {
            self.forbid_inside_read_view("backupAsync")?;
            let target_dir = strict_str(target_dir)?;
            let mode = if overwrite_backup.unwrap_or(false) { BackupInto::Backups } else { BackupInto::New };
            Ok(AsyncTask::new(Job::new(
                self.inner.again(),
                self.health.clone(),
                "Database.backupAsync",
                move |db| db.backup_into(&target_dir, mode),
                jobs::nothing,
            )))
        })
    }

    #[napi(ts_return_type = "DumpReport")]
    pub fn dump(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] target_file: napi::JsString<'_>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.dump", || {
            self.forbid_inside_read_view("dump")?;
            let target_file = strict_str(target_file)?;
            let rep = elmdb::dump::dump(&self.inner, &target_file).map_err(to_js)?;
            to_js_json(&env, &rep)
        })
    }

    // -----------------------------------------------------------------------
    // v3 Hardwood Durability, Replacement, Change Feed, Cursors, Wake
    // -----------------------------------------------------------------------

    #[napi(ts_return_type = "'durable' | 'not_yet' | 'lost'")]
    pub fn durable(&self, seq: f64) -> Result<String, Code> {
        self.health.guarded("Database.durable", || {
            self.forbid_inside_read_view("durable")?;
            let seq = whole("seq", Some(seq), 0.0)?.expect("present");
            let state = self.inner.durable(seq).map_err(to_js)?;
            Ok(match state {
                Durability::Durable => "durable".to_owned(),
                Durability::NotYet => "not_yet".to_owned(),
                Durability::Lost => "lost".to_owned(),
            })
        })
    }

    #[napi(
        ts_return_type = "Promise<{ readonly state: 'durable'; readonly durableSeq: number } | { readonly state: 'lost' }>"
    )]
    pub fn wait_durable(&self, env: Env, seq: f64) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.waitDurable", || {
            let seq = whole("seq", Some(seq), 0.0)?.expect("present");
            let (deferred, promise) = env
                .create_deferred::<Unknown<'static>, _>()
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
            self.inner.wait_durable_async(
                seq,
                Box::new(move |res| {
                    deferred.resolve(move |env| match res {
                        Ok(WaitDurableOutcome::Durable { durable_seq }) => match seq_to_js_safe(durable_seq) {
                            Ok(safe) => {
                                let raw_env = env.raw();
                                let obj = raw_obj(raw_env)?;
                                set_own_prop_utf8(raw_env, obj, "state", raw_utf8_str(raw_env, "durable")?)?;
                                set_own_prop_utf8(raw_env, obj, "durableSeq", raw_u64(raw_env, safe)?)?;
                                unsafe { Unknown::from_napi_value(raw_env, obj) }
                            }
                            Err(hw_err) => {
                                let err = elmdb::hardwood_error_to_elmdb(hw_err);
                                Err(napi::Error::from(JsError::from(to_js(err)).into_unknown(env)))
                            }
                        },
                        Ok(WaitDurableOutcome::Lost) => {
                            let raw_env = env.raw();
                            let obj = raw_obj(raw_env)?;
                            set_own_prop_utf8(raw_env, obj, "state", raw_utf8_str(raw_env, "lost")?)?;
                            unsafe { Unknown::from_napi_value(raw_env, obj) }
                        }
                        Err(hw_err) => {
                            let err = elmdb::hardwood_error_to_elmdb(hw_err);
                            Err(napi::Error::from(JsError::from(to_js(err)).into_unknown(env)))
                        }
                    });
                }),
            );
            // SAFETY: `promise` is a live N-API Promise created on `env`.
            let raw = promise.raw();
            unsafe { Unknown::from_napi_value(env.raw(), raw) }
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))
        })
    }

    #[napi]
    pub fn replace_with(&self, #[napi(ts_arg_type = "string")] source_dir: napi::JsString<'_>) -> Result<(), Code> {
        self.health.guarded("Database.replaceWith", || {
            self.forbid_inside_read_view("replaceWith")?;
            let dir = strict_str(source_dir)?;
            self.inner.replace_with(&dir).map_err(to_js)
        })
    }

    #[napi]
    pub fn clear(&self) -> Result<(), Code> {
        self.health.guarded("Database.clear", || {
            self.forbid_inside_read_view("clear")?;
            self.inner.clear().map_err(to_js)
        })
    }

    #[napi]
    pub fn reset(&self) -> Result<(), Code> {
        self.health.guarded("Database.reset", || {
            self.forbid_inside_read_view("reset")?;
            self.inner.reset().map_err(to_js)
        })
    }

    #[napi]
    pub fn replaced_elsewhere(&self) -> Result<Option<f64>, Code> {
        self.health.guarded("Database.replacedElsewhere", || {
            self.forbid_inside_read_view("replacedElsewhere")?;
            match self.inner.replaced_elsewhere().map_err(to_js)? {
                Some(epoch) => Ok(Some(js_safe_seq_f64(epoch).map_err(to_js)?)),
                None => Ok(None),
            }
        })
    }

    #[napi]
    pub fn adopt_replacement(&self, epoch: f64) -> Result<bool, Code> {
        self.health.guarded("Database.adoptReplacement", || {
            self.forbid_inside_read_view("adoptReplacement")?;
            let epoch = whole("epoch", Some(epoch), 0.0)?.expect("present");
            self.inner.adopt_replacement(epoch).map_err(to_js)
        })
    }

    #[napi(
        ts_return_type = "{ ids: string[]; sequences: number[]; destroyed: string[]; done: boolean; next: { sequence: number; key?: string }; complete: boolean }"
    )]
    pub fn changed_since(
        &self,
        env: Env,
        #[napi(ts_arg_type = "readonly string[]")] types: Unknown<'_>,
        #[napi(ts_arg_type = "{ sequence: number; key?: string }")] position: Unknown<'_>,
        limit: f64,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.changedSince", || {
            let limit = whole("limit", Some(limit), 1.0)?.expect("present") as usize;
            let mut budget = MAX_JS_JSON_NODES;
            let types_val = js_to_strict_json(env.raw(), types.raw(), 0, &mut budget)?;
            let type_names: Vec<String> = match types_val {
                serde_json::Value::Array(arr) => arr
                    .into_iter()
                    .map(|v| match v {
                        serde_json::Value::String(s) => Ok(s),
                        _ => Err(bad_arg("changedSince types must be an array of strings")),
                    })
                    .collect::<Result<Vec<_>, Code>>()?,
                _ => return Err(bad_arg("changedSince types must be an array of strings")),
            };
            let pos_val = js_to_strict_json(env.raw(), position.raw(), 0, &mut budget)?;
            let pos = parse_changed_position(&pos_val)?;
            let refs: Vec<&str> = type_names.iter().map(String::as_str).collect();
            let page = match self.with_active_read_view(|view| view.changed_since(&refs, &pos, limit)) {
                Some(res) => res.map_err(to_js)?,
                None => self.inner.changed_since(&refs, &pos, limit).map_err(to_js)?,
            };
            let seqs: Vec<f64> = page
                .sequences
                .iter()
                .map(|&s| {
                    let u = seq_to_js_safe(s).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
                    js_safe_seq_f64(u).map_err(to_js)
                })
                .collect::<Result<Vec<_>, Code>>()?;
            let next_seq_u =
                seq_to_js_safe(page.next.sequence).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
            let next_seq = js_safe_seq_f64(next_seq_u).map_err(to_js)?;
            let raw_env = env.raw();
            let map_e = |e: napi::Error| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason);
            let next_obj = raw_obj(raw_env).map_err(map_e)?;
            set_own_prop_utf8(raw_env, next_obj, "sequence", raw_f64(raw_env, next_seq).map_err(map_e)?)
                .map_err(map_e)?;
            if let Some(ref k) = page.next.key {
                set_own_prop_utf8(raw_env, next_obj, "key", raw_utf8_str(raw_env, k).map_err(map_e)?).map_err(map_e)?;
            }
            let out = raw_obj(raw_env).map_err(map_e)?;
            set_own_prop_utf8(
                raw_env,
                out,
                "ids",
                raw_arr(raw_env, &page.ids, |e, s| raw_utf8_str(e, s)).map_err(map_e)?,
            )
            .map_err(map_e)?;
            set_own_prop_utf8(
                raw_env,
                out,
                "sequences",
                raw_arr(raw_env, &seqs, |e, &f| raw_f64(e, f)).map_err(map_e)?,
            )
            .map_err(map_e)?;
            set_own_prop_utf8(
                raw_env,
                out,
                "destroyed",
                raw_arr(raw_env, &page.destroyed, |e, s| raw_utf8_str(e, s)).map_err(map_e)?,
            )
            .map_err(map_e)?;
            set_own_prop_utf8(raw_env, out, "done", raw_bool(raw_env, page.done).map_err(map_e)?).map_err(map_e)?;
            set_own_prop_utf8(raw_env, out, "next", next_obj).map_err(map_e)?;
            set_own_prop_utf8(raw_env, out, "complete", raw_bool(raw_env, page.complete).map_err(map_e)?)
                .map_err(map_e)?;
            unsafe { Unknown::from_napi_value(raw_env, out) }.map_err(map_e)
        })
    }

    #[napi(
        ts_return_type = "{ position: { sequence: number; key?: string }; pass?: number; version: number; nativePin: number; rev: number } | null"
    )]
    pub fn read_cursor_raw(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] name: napi::JsString<'_>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.readCursorRaw", || {
            let name = strict_str(name)?;
            let cur_opt = match self.with_active_read_view(|view| view.read_cursor(&name)) {
                Some(res) => res.map_err(to_js)?,
                None => self.inner.read_cursor(&name).map_err(to_js)?,
            };
            let raw_env = env.raw();
            let map_e = |e: napi::Error| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason);
            let Some(cur) = cur_opt else {
                let n = raw_null(raw_env).map_err(map_e)?;
                return unsafe { Unknown::from_napi_value(raw_env, n) }.map_err(map_e);
            };
            let raw = stored_cursor_to_raw(raw_env, &cur)?;
            unsafe { Unknown::from_napi_value(raw_env, raw) }.map_err(map_e)
        })
    }

    #[napi(
        ts_return_type = "{ position: { sequence: number; key?: string }; pass?: number; version: number; nativePin: number; rev: number }"
    )]
    pub fn advance_cursor_raw(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] name: napi::JsString<'_>,
        expected_native_pin: Option<f64>,
        expected_rev: Option<f64>,
        #[napi(
            ts_arg_type = "{ position: { sequence: number; key?: string } | 'thisCommit' | 'readsFrom'; pass?: number | 'thisCommit' | 'readsFrom'; version: number }"
        )]
        spec: Unknown<'_>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.advanceCursorRaw", || {
            self.forbid_inside_read_view("advanceCursorRaw")?;
            let name = strict_str(name)?;
            let expected = match (expected_native_pin, expected_rev) {
                (Some(pin_f), Some(rev_f)) => {
                    let pin_u = whole("expectedNativePin", Some(pin_f), 0.0)?.expect("present");
                    let rev_u = whole("expectedRev", Some(rev_f), 0.0)?.expect("present");
                    let pin_seq = js_safe_to_seq(pin_u).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
                    Some(StoredCursorValue {
                        position: ChangedPosition::at(pin_seq),
                        pass: None,
                        version: 0,
                        native_pin: pin_seq,
                        rev: rev_u,
                    })
                }
                (None, None) => None,
                _ => return Err(bad_arg("expectedNativePin and expectedRev must both be provided or both omitted")),
            };
            let mut budget = MAX_JS_JSON_NODES;
            let spec_val = js_to_strict_json(env.raw(), spec.raw(), 0, &mut budget)?;
            let parsed = parse_cursor_advance_spec(&spec_val)?;
            let stored = self.inner.advance_cursor(&name, expected.as_ref(), &parsed).map_err(to_js)?;
            let raw_env = env.raw();
            let raw = stored_cursor_to_raw(raw_env, &stored)?;
            unsafe { Unknown::from_napi_value(raw_env, raw) }
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))
        })
    }

    #[napi]
    pub fn reset_cursor(&self, #[napi(ts_arg_type = "string")] name: napi::JsString<'_>) -> Result<bool, Code> {
        self.health.guarded("Database.resetCursor", || {
            self.forbid_inside_read_view("resetCursor")?;
            let name = strict_str(name)?;
            self.inner.reset_cursor(&name).map_err(to_js)
        })
    }

    #[napi]
    pub fn register_found_elsewhere(
        &self,
        #[napi(ts_arg_type = "() => void")] callback: Function<'_, (), ()>,
    ) -> Result<f64, Code> {
        self.health.guarded("Database.registerFoundElsewhere", || {
            self.forbid_inside_read_view("registerFoundElsewhere")?;
            // Build a weak (unref'd) TSFN so an active `onFoundElsewhere` listener never keeps
            // Node.js's event loop alive on natural process exit (`exit.test.mjs`).
            let tsfn: ThreadsafeFunction<(), (), (), Status, false, true> = callback
                .build_threadsafe_function()
                .callee_handled::<false>()
                .weak::<true>()
                .build()
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason))?;
            let id = self
                .inner
                .on_found_elsewhere(Arc::new(move |_seq| {
                    let _ = tsfn.call((), ThreadsafeFunctionCallMode::NonBlocking);
                }))
                .map_err(to_js)?;
            self.found_elsewhere_subs.borrow_mut().push(id);
            Ok(id as f64)
        })
    }

    #[napi]
    pub fn unregister_found_elsewhere(&self, sub_id: f64) -> Result<bool, Code> {
        self.health.unrefused("Database.unregisterFoundElsewhere", || {
            let id = whole("subId", Some(sub_id), 1.0)?.expect("present");
            self.found_elsewhere_subs.borrow_mut().retain(|&existing| existing != id);
            Ok(self.inner.off_found_elsewhere(id))
        })
    }

    #[napi]
    pub fn changed_elsewhere(&self) -> Result<bool, Code> {
        self.health.guarded("Database.changedElsewhere", || {
            self.forbid_inside_read_view("changedElsewhere")?;
            self.inner.changed_elsewhere().map_err(to_js)
        })
    }

    #[napi]
    pub fn close(&self) -> Result<(), Code> {
        self.health.unrefused("Database.close", || {
            self.forbid_inside_read_view("close")?;
            let close_res = self.inner.close();
            let rejected_in_scope =
                matches!(&close_res, Err(e) if matches!(e.code, ErrorCode::InvalidArgument | ErrorCode::ReadOnly));
            if !rejected_in_scope {
                let subs = std::mem::take(&mut *self.found_elsewhere_subs.borrow_mut());
                for id in subs {
                    let _ = self.inner.off_found_elsewhere(id);
                }
                let hooks = std::mem::take(&mut *self.js_hooks.borrow_mut());
                for (engine_id, js_key) in hooks {
                    let _ = self.inner.unregister_before_commit(engine_id);
                    let _ = JS_HOOKS.try_with(|m| m.borrow_mut().remove(&js_key));
                }
            }
            close_res.map_err(to_js)
        })
    }
}

fn parse_changed_position(val: &serde_json::Value) -> Result<ChangedPosition, Code> {
    let Some(obj) = val.as_object() else {
        return Err(bad_arg("position must be an object { sequence, key? }"));
    };
    let seq_u = obj
        .get("sequence")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| bad_arg("position.sequence must be a non-negative safe integer"))?;
    let sequence = js_safe_to_seq(seq_u).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
    let key = match obj.get("key") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        _ => return Err(bad_arg("position.key must be a string")),
    };
    Ok(ChangedPosition { sequence, key })
}

fn parse_cursor_advance_spec(val: &serde_json::Value) -> Result<CursorAdvanceSpec, Code> {
    let Some(obj) = val.as_object() else {
        return Err(bad_arg("cursor advance value must be an object"));
    };
    let pos_val = obj.get("position").ok_or_else(|| bad_arg("cursor value requires position"))?;
    let position = match pos_val {
        serde_json::Value::String(s) if s == "thisCommit" => CursorPositionTarget::ThisCommit,
        serde_json::Value::String(s) if s == "readsFrom" => CursorPositionTarget::ReadsFrom,
        serde_json::Value::Object(_) => CursorPositionTarget::Concrete(parse_changed_position(pos_val)?),
        _ => return Err(bad_arg("cursor value.position must be { sequence, key? }, 'thisCommit', or 'readsFrom'")),
    };
    let pass = match obj.get("pass") {
        None | Some(serde_json::Value::Null) => CursorPassTarget::None,
        Some(serde_json::Value::String(s)) if s == "thisCommit" => CursorPassTarget::ThisCommit,
        Some(serde_json::Value::String(s)) if s == "readsFrom" => CursorPassTarget::ReadsFrom,
        Some(serde_json::Value::Number(n)) => {
            let u = n.as_u64().ok_or_else(|| bad_arg("cursor value.pass must be a non-negative safe integer"))?;
            let seq = js_safe_to_seq(u).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
            CursorPassTarget::Concrete(seq)
        }
        _ => return Err(bad_arg("cursor value.pass must be a number, 'thisCommit', or 'readsFrom'")),
    };
    let version_u64 = obj
        .get("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| bad_arg("cursor value.version must be a non-negative integer"))?;
    let version = u32::try_from(version_u64).map_err(|_| bad_arg("cursor value.version exceeds u32::MAX"))?;
    Ok(CursorAdvanceSpec { position, pass, version })
}

fn stored_cursor_to_raw(raw_env: napi::sys::napi_env, cur: &StoredCursorValue) -> Result<napi::sys::napi_value, Code> {
    let pos_seq_u = seq_to_js_safe(cur.position.sequence).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
    let pos_seq = js_safe_seq_f64(pos_seq_u).map_err(to_js)?;
    let pin_u = seq_to_js_safe(cur.native_pin).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
    let pin = js_safe_seq_f64(pin_u).map_err(to_js)?;
    let rev = js_safe_seq_f64(cur.rev).map_err(to_js)?;
    let pass_f = match cur.pass {
        Some(p) => {
            let p_u = seq_to_js_safe(p).map_err(|e| to_js(elmdb::hardwood_error_to_elmdb(e)))?;
            Some(js_safe_seq_f64(p_u).map_err(to_js)?)
        }
        None => None,
    };
    let map_e = |e: napi::Error| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason);
    let pos_obj = raw_obj(raw_env).map_err(map_e)?;
    set_own_prop_utf8(raw_env, pos_obj, "sequence", raw_f64(raw_env, pos_seq).map_err(map_e)?).map_err(map_e)?;
    if let Some(ref k) = cur.position.key {
        set_own_prop_utf8(raw_env, pos_obj, "key", raw_utf8_str(raw_env, k).map_err(map_e)?).map_err(map_e)?;
    }
    let out = raw_obj(raw_env).map_err(map_e)?;
    set_own_prop_utf8(raw_env, out, "position", pos_obj).map_err(map_e)?;
    if let Some(pf) = pass_f {
        set_own_prop_utf8(raw_env, out, "pass", raw_f64(raw_env, pf).map_err(map_e)?).map_err(map_e)?;
    }
    set_own_prop_utf8(raw_env, out, "version", raw_u64(raw_env, u64::from(cur.version)).map_err(map_e)?)
        .map_err(map_e)?;
    set_own_prop_utf8(raw_env, out, "nativePin", raw_f64(raw_env, pin).map_err(map_e)?).map_err(map_e)?;
    set_own_prop_utf8(raw_env, out, "rev", raw_f64(raw_env, rev).map_err(map_e)?).map_err(map_e)?;
    Ok(out)
}
