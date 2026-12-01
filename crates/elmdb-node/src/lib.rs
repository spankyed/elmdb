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

use elmdb::protocol::{QuerySpec, Schema};
use elmdb::{
    BackupInto, BuildPolicy, DurabilityMode, EdgeDir, ExecBudgets, TransactOptions as EngineTransactOptions, TypeMask,
    WatchId, WatchMode, WatchPolicy,
};
use elmdb_wire::{ElmdbError, ErrorCode};
use napi::bindgen_prelude::*;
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

fn parse_durability(s: Option<&str>) -> Result<DurabilityMode, Code> {
    match s {
        None | Some("strict") => Ok(DurabilityMode::Strict),
        Some("grouped") => Ok(DurabilityMode::Grouped),
        Some("unsafe") => Ok(DurabilityMode::Unsafe),
        Some(other) => Err(bad_arg(format!("unknown durability mode '{other}' (expected strict|grouped|unsafe)"))),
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

/// Strictly converts an arbitrary JS value into `serde_json::Value` using UTF-16 surrogate
/// validation on every string value and object property key, skipping `undefined` object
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
                    let mut key_val = std::ptr::null_mut();
                    // SAFETY: `k` is valid UTF-8 and `raw_env` is active.
                    let st = unsafe {
                        napi::sys::napi_create_string_utf8(raw_env, k.as_ptr().cast(), k.len() as isize, &mut key_val)
                    };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(napi::Error::from_reason("failed to allocate JS property key"));
                    }
                    let prop_val = json_value_to_raw(raw_env, v, depth + 1)?;
                    // SAFETY: `out` is a JS object in the outer scope; `key_val` and `prop_val` are valid.
                    let st = unsafe { napi::sys::napi_set_property(raw_env, out, key_val, prop_val) };
                    if st != napi::sys::Status::napi_ok {
                        clear_pending_exception(raw_env);
                        return Err(napi::Error::from_reason("failed to set JS object property"));
                    }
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

fn parse_query_spec_js(env: &Env, spec: Unknown<'_>) -> Result<QuerySpec, Code> {
    let mut budget = MAX_JS_JSON_NODES;
    let val = js_to_strict_json(env.raw(), spec.raw(), 0, &mut budget)?;
    serde_json::from_value(val).map_err(|e| bad_arg(format!("invalid query spec: {e}")))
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
    /// `"strict"` (default), `"grouped"`, or `"unsafe"` (tests).
    pub durability: Option<String>,
    /// `"deferred"` (default, watermarked background builds) or `"eager"` (build inline on setSchema).
    pub build_policy: Option<String>,
    pub map_size_bytes: Option<f64>,
    pub max_dbs: Option<f64>,
    pub max_readers: Option<f64>,
    pub plan_cache_capacity: Option<f64>,
    pub watch_turn_slice_ms: Option<f64>,
    /// Periodic durability sync interval in milliseconds for `durability: "grouped"` (default 250; `0` disables timer).
    pub group_commit_interval_ms: Option<f64>,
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

/// Options for `Database.transact`.
#[napi(object)]
pub struct TransactOptions {
    /// Whether registered `beforeCommit` hooks run when the outermost transaction commits (default `true`).
    pub run_before_commit: Option<bool>,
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
        Some(c) if c == ErrorCode::StorageFull.as_str() && message.starts_with("storage map is full") => {
            ErrorCode::StorageFull
        }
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
        out.durability = parse_durability(o.durability.as_deref())?;
        out.build_policy = parse_build_policy(o.build_policy.as_deref())?;
        if let Some(ms) = whole_bounded("mapSizeBytes", o.map_size_bytes, 4096.0, usize::MAX as f64)? {
            out.map_size = Some(ms as usize);
        }
        if let Some(md) = whole_bounded("maxDbs", o.max_dbs, 16.0, u32::MAX as f64)? {
            out.max_dbs = Some(md as u32);
        }
        if let Some(mr) = whole_bounded("maxReaders", o.max_readers, 16.0, u32::MAX as f64)? {
            out.max_readers = Some(mr as u32);
        }
        if let Some(pc) = whole_bounded("planCacheCapacity", o.plan_cache_capacity, 1.0, usize::MAX as f64)? {
            out.plan_cache_capacity = pc as usize;
        }
        if let Some(ts) = whole("watchTurnSliceMs", o.watch_turn_slice_ms, 1.0)? {
            out.watch_turn_slice_ms = ts;
        }
        if let Some(gc) = whole("groupCommitIntervalMs", o.group_commit_interval_ms, 0.0)? {
            out.group_commit_interval = std::time::Duration::from_millis(gc);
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
}

impl Drop for Database {
    fn drop(&mut self) {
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
                    return Err(ElmdbError::new(ErrorCode::ReadOnly, "cannot apply schema when opening read-only"));
                }
                db.set_schema(s)?;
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
        Ok(Database { inner: Held::new(db), health: Health::default(), js_hooks: RefCell::new(Vec::new()) })
    }

    fn reject(&mut self, env: Env, err: napi::Error) -> napi::Result<Self::JsValue> {
        match self.failed.take() {
            Some(failed) => Err(napi::Error::from(JsError::from(to_js(failed)).into_unknown(env))),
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
    ) -> Result<Database, Code> {
        guarded("Database.open", || {
            process::claim()?;
            let dir = strict_str(dir)?;
            let (opts, schema) = parse_open_options(&env, options)?;
            let db = Arc::new(elmdb::Database::open(&dir, opts.clone()).map_err(to_js)?);
            if let Some(s) = schema {
                if opts.read_only {
                    return Err(to_js(ElmdbError::new(
                        ErrorCode::ReadOnly,
                        "cannot apply schema when opening read-only",
                    )));
                }
                db.set_schema(&s).map_err(to_js)?;
            }
            exit::close_at_exit(&env, &db)
                .map_err(|e| napi::Error::new(Code(ErrorCode::Internal.as_str()), e.reason.clone()))?;
            Ok(Database { inner: Held::new(db), health: Health::default(), js_hooks: RefCell::new(Vec::new()) })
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
            let (opts, schema) = parse_open_options(&env, options)?;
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

    #[napi(ts_return_type = "OpenReport")]
    pub fn open_report(&self, env: Env) -> Result<Unknown<'static>, Code> {
        self.health.unrefused("Database.openReport", || to_js_json(&env, self.inner.open_report()))
    }

    #[napi(ts_return_type = "SchemaChange")]
    pub fn set_schema(
        &self,
        env: Env,
        #[napi(ts_arg_type = "Schema")] schema: Unknown<'_>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.setSchema", || {
            let parsed = parse_schema_js(&env, schema)?;
            let change = self.inner.set_schema(&parsed).map_err(to_js)?;
            to_js_json(&env, &change)
        })
    }

    #[napi(ts_return_type = "Schema")]
    pub fn get_schema(&self, env: Env) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.getSchema", || {
            let schema = self.inner.schema().map_err(to_js)?;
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
            let res = self.inner.execute_wire_batch(payload.as_ref()).map_err(to_js)?;
            to_js_json(&env, &res)
        })
    }

    /// Executes a strictly-synchronous callback inside a write transaction (or native LMDB savepoint when nested).
    ///
    /// - Reads (`get`, `getEdges`, `query`, `getCounter`) and writes (`executeWireBatch`, `nextCounter`, `setCounter`)
    ///   see all uncommitted outer and inner writes immediately (RYOW).
    /// - Throwing rolls back this transaction (or nested savepoint only, preserving outer writes).
    /// - Returning a Promise or thenable aborts immediately with `ASYNC_CALLBACK_FORBIDDEN`.
    /// - `beforeCommit` hooks run once on the outermost commit unless `{ runBeforeCommit: false }`.
    #[napi(ts_return_type = "unknown")]
    pub fn transact(
        &self,
        env: Env,
        #[napi(ts_arg_type = "() => unknown")] callback: Function<(), Unknown<'static>>,
        options: Option<TransactOptions>,
    ) -> napi::Result<Unknown<'static>> {
        self.health.guarded_raw(&env, "Database.transact", || {
            let opts =
                EngineTransactOptions { run_before_commit: options.and_then(|o| o.run_before_commit).unwrap_or(true) };
            let raw_env = env.raw();
            let raw_fn = callback.raw();
            let mut thrown_raw_exc: Option<napi::sys::napi_value> = None;
            let mut thrown_js: Option<napi::Error> = None;

            let outcome = self.inner.transact_scoped(opts, || {
                let mut recv = std::ptr::null_mut();
                let mut ret = std::ptr::null_mut();
                // SAFETY: `raw_env` and `raw_fn` are valid N-API handles on this JS thread.
                let recv_st = unsafe { napi::sys::napi_get_undefined(raw_env, &mut recv) };
                if recv_st != napi::sys::Status::napi_ok {
                    thrown_raw_exc = take_pending_exception(raw_env);
                    thrown_js = Some(napi::Error::from_status(napi::Status::from(recv_st)));
                    return Err(ElmdbError::new(ErrorCode::Cancelled, "JS transaction receiver lookup failed"));
                }
                let call_st =
                    unsafe { napi::sys::napi_call_function(raw_env, recv, raw_fn, 0, std::ptr::null(), &mut ret) };
                if call_st != napi::sys::Status::napi_ok {
                    thrown_raw_exc = take_pending_exception(raw_env);
                    thrown_js = Some(napi::Error::from_status(napi::Status::from(call_st)));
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
                        thrown_raw_exc = raw_exc;
                        thrown_js = Some(js_err);
                        return Err(ElmdbError::new(
                            ErrorCode::Cancelled,
                            "JS getter threw while inspecting return value",
                        ));
                    }
                };
                // Re-check handle health AFTER both callback execution and `.then` inspection (which can
                // run arbitrary JS getters): a poisoned handle must NEVER commit partial writes!
                if let Some(refused) = self.health.refusal("Database.transact") {
                    return Err(refused);
                }
                Ok(val)
            });

            match outcome {
                Ok(val) => Ok(val),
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
                        Err(napi::Error::from(JsError::from(to_js(elmdb_err)).into_unknown(env)))
                    }
                }
            }
        })
    }

    /// Returns the pending commit sequence while inside `transact()` or `beforeCommit`, or `null` outside a write txn.
    #[napi]
    pub fn pending_commit_seq(&self) -> Result<Option<f64>, Code> {
        self.health.guarded("Database.pendingCommitSeq", || Ok(self.inner.pending_commit_seq().map(|s| s as f64)))
    }

    /// Atomically increments and returns the named persistent counter (`1, 2, 3, ...`).
    /// Participates in the active `transact()` / `beforeCommit` savepoint and rolls back on abort.
    #[napi]
    pub fn next_counter(&self, #[napi(ts_arg_type = "string")] name: napi::JsString<'_>) -> Result<f64, Code> {
        self.health.guarded("Database.nextCounter", || {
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
            let val = self.inner.get_counter(&name).map_err(to_js)?;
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
            let name = strict_str(name)?;
            let val = whole("value", Some(value), 0.0)?.expect("present");
            self.inner.set_counter(&name, val).map_err(to_js)
        })
    }

    /// Sets primary vector embeddings for `extId` on `indexName`.
    #[napi]
    pub fn set_embeddings(
        &self,
        #[napi(ts_arg_type = "string")] index_name: napi::JsString<'_>,
        #[napi(ts_arg_type = "string")] ext_id: napi::JsString<'_>,
        vectors: Vec<Vec<f64>>,
    ) -> Result<(), Code> {
        self.health.guarded("Database.setEmbeddings", || {
            let index_name = strict_str(index_name)?;
            let ext_id = strict_str(ext_id)?;
            let mut f32_vecs = Vec::with_capacity(vectors.len());
            for v in vectors {
                let mut out = Vec::with_capacity(v.len());
                for x in v {
                    if !x.is_finite() {
                        return Err(bad_arg("embedding components must be finite numbers"));
                    }
                    out.push(x as f32);
                }
                f32_vecs.push(out);
            }
            self.inner.set_embeddings(&index_name, &ext_id, &f32_vecs).map_err(to_js)
        })
    }

    /// Permanently destroys all entities belonging to an archived type.
    #[napi]
    pub fn purge_archived(&self, #[napi(ts_arg_type = "string")] type_name: napi::JsString<'_>) -> Result<f64, Code> {
        self.health.guarded("Database.purgeArchived", || {
            let type_name = strict_str(type_name)?;
            let count = self.inner.purge_archived(&type_name).map_err(to_js)?;
            Ok(count as f64)
        })
    }

    /// Registers a synchronous same-thread JS `beforeCommit` hook.
    ///
    /// The callback receives `{ commitSeq, entities, edges }` inside a native LMDB nested savepoint:
    /// - Full read-your-own-writes (`get`, `getEdges`, `query`, `getCounter`, `nextCounter`, `setCounter`,
    ///   `pendingCommitSeq`, `executeWireBatch`, and nested `transact`) are available directly inside the hook.
    /// - Throwing an error aborts the commit cleanly with `HOOK_ABORTED`.
    /// - Returning a `Uint8Array`/`Buffer` containing an `elmdb-wire` batch applies those derived writes
    ///   in the same savepoint cascade (up to `MAX_HOOK_ROUNDS`).
    #[napi]
    pub fn register_before_commit(
        &self,
        env: Env,
        #[napi(ts_arg_type = "Array<string> | null | undefined")] type_names: Option<Vec<napi::JsString<'_>>>,
        #[napi(
            ts_arg_type = "(delta: { commitSeq: number; entities: Array<{ id: string; typeName: string; op: 'create' | 'update' | 'trash' | 'restore' | 'destroy' }>; edges: Array<{ relKind: string; op: 'link' | 'unlink' | 'update'; sourceId: string; targetId: string }> }) => unknown"
        )]
        callback: Function<serde_json::Value, Unknown<'static>>,
    ) -> Result<f64, Code> {
        self.health.guarded("Database.registerBeforeCommit", || {
            ensure_js_hook_env_cleanup(&env)?;
            let schema = self.inner.schema().map_err(to_js)?;
            let wants = match type_names {
                None => TypeMask::all(),
                Some(names) => {
                    let mut m = TypeMask::empty();
                    for raw_name in names {
                        let name = strict_str(raw_name)?;
                        let td = schema.type_by_name(&name).ok_or_else(|| {
                            to_js(ElmdbError::new(ErrorCode::UnknownType, format!("unknown type '{name}'")))
                        })?;
                        m.insert(td.id);
                    }
                    m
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
                        "commitSeq": delta.commit_seq,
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
            let row = self.inner.get_row_resolved(&ext_id).map_err(to_js)?;
            to_js_json(&env, &row)
        })
    }

    /// Lists outgoing, incoming, or both-direction relations for `extId`.
    #[napi(ts_return_type = "Array<RelationRow>")]
    pub fn get_edges(
        &self,
        env: Env,
        #[napi(ts_arg_type = "string")] ext_id: napi::JsString<'_>,
        #[napi(ts_arg_type = "string | null | undefined")] rel_kind: Option<napi::JsString<'_>>,
        #[napi(ts_arg_type = "string | null | undefined")] dir: Option<napi::JsString<'_>>,
    ) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.getEdges", || {
            let ext_id = strict_str(ext_id)?;
            let rel_kind = strict_opt_str(rel_kind)?;
            let dir = strict_opt_str(dir)?;
            let d = parse_edge_dir(dir.as_deref())?;
            let out = self.inner.get_edges_resolved(&ext_id, rel_kind.as_deref(), d).map_err(to_js)?;
            to_js_json(&env, &out)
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
            let answer = self.inner.execute_query_spec(&parsed, ExecBudgets::default()).map_err(to_js)?;
            to_js_json(&env, &answer)
        })
    }

    /// Executes a `QuerySpec` off-thread on Node's libuv worker pool.
    #[napi(ts_return_type = "Promise<QueryAnswer>")]
    pub fn query_async(
        &self,
        env: Env,
        #[napi(ts_arg_type = "QuerySpec")] spec: Unknown<'_>,
    ) -> Result<AsyncTask<Job<serde_json::Value, Unknown<'static>>>, Code> {
        self.health.guarded("Database.queryAsync", || {
            let parsed = parse_query_spec_js(&env, spec)?;
            Ok(AsyncTask::new(Job::new(
                self.inner.again(),
                self.health.clone(),
                "Database.queryAsync",
                move |db| {
                    let ans = db.execute_query_spec(&parsed, ExecBudgets::default())?;
                    serde_json::to_value(&ans)
                        .map_err(|e| ElmdbError::new(ErrorCode::Internal, format!("serialize answer: {e}")))
                },
                jobs::value,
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
            let parsed = parse_query_spec_js(&env, spec)?;
            let pol = parse_watch_policy(policy)?;
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let (wid, ans) = self.inner.register_query_watch(&parsed, pol, now).map_err(to_js)?;
            let answer = to_js_json(&env, &ans)?;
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
            let id = WatchId(whole("watchId", Some(watch_id), 1.0)?.expect("present"));
            let parsed = parse_query_spec_js(&env, spec)?;
            let now = whole("nowMs", now_ms, 0.0)?.unwrap_or_else(now_unix_ms);
            let cost = whole("costMs", cost_ms, 0.0)?.unwrap_or(1);
            let (ans, changed) = self.inner.rerun_query_watch(id, &parsed, now, cost).map_err(to_js)?;
            let answer = to_js_json(&env, &ans)?;
            Ok(WatchRerun { answer, changed })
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
            let wire = elmdb::protocol::WatchTick {
                due_ids: t.due_ids.into_iter().map(|id| id.0).collect(),
                next_wake_delay_ms: t.next_wake_delay_ms,
                settled: t.settled,
            };
            to_js_json(&env, &wire)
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
            self.inner.stop_watches();
            Ok(())
        })
    }

    // -----------------------------------------------------------------------
    // Maintenance, Integrity, Backup, Dump, Close
    // -----------------------------------------------------------------------

    #[napi]
    pub fn drive_background_work(&self, max_entities: Option<f64>) -> Result<bool, Code> {
        self.health.guarded("Database.driveBackgroundWork", || {
            let max = whole("maxEntities", max_entities, 1.0)?.unwrap_or(1024) as usize;
            self.inner.drive_background_work(max).map_err(to_js)
        })
    }

    #[napi]
    pub fn sync(&self) -> Result<(), Code> {
        self.health.guarded("Database.sync", || self.inner.sync().map_err(to_js))
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn sync_async(&self) -> Result<AsyncTask<Job<(), ()>>, Code> {
        self.health.guarded("Database.syncAsync", || {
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
        self.health.guarded("Database.flush", || self.inner.flush().map_err(to_js))
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn flush_async(&self) -> Result<AsyncTask<Job<(), ()>>, Code> {
        self.health.guarded("Database.flushAsync", || {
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
            let st = self.inner.stats().map_err(to_js)?;
            to_js_json(&env, &st)
        })
    }

    #[napi(ts_return_type = "Array<IndexStatus>")]
    pub fn index_status(&self, env: Env) -> Result<Unknown<'static>, Code> {
        self.health.guarded("Database.indexStatus", || {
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
            let target_file = strict_str(target_file)?;
            let rep = elmdb::dump::dump(&self.inner, &target_file).map_err(to_js)?;
            to_js_json(&env, &rep)
        })
    }

    #[napi]
    pub fn close(&self) -> Result<(), Code> {
        self.health.unrefused("Database.close", || {
            // Close the underlying engine FIRST so rejecting `close()` inside `transact()`
            // (`InvalidArgument`) never wipes registered JS `beforeCommit` hooks on a live DB.
            // On any other error (`DurabilityFailed` / `DatabaseLocked`), `inner` is permanently
            // closed, so we must still drain `JS_HOOKS` to avoid leaking `FunctionRef` GC cycles.
            let close_res = self.inner.close();
            let rejected_in_txn = matches!(&close_res, Err(e) if e.code == ErrorCode::InvalidArgument);
            if !rejected_in_txn {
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
