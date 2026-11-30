#![no_main]

use elmdb::protocol::{QuerySpec, Schema, compile_query_spec, json_to_canonical};
use elmdb_engine::{CompiledSchema, EntityKey, RawSchema};
use elmdb_storage::SubDbPool;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(json_val) = serde_json::from_slice::<serde_json::Value>(data) {
        let _ = json_to_canonical(&json_val);
    }
    if let Ok(raw) = serde_json::from_slice::<RawSchema>(data) {
        let mut pool = SubDbPool::default();
        let _ = CompiledSchema::compile(&raw, None, &mut pool);
    }
    if let Ok(proto_schema) = serde_json::from_slice::<Schema>(data) {
        let raw: RawSchema = (&proto_schema).into();
        let mut pool = SubDbPool::default();
        let _ = CompiledSchema::compile(&raw, None, &mut pool);
    }
    if let Ok(spec) = serde_json::from_slice::<QuerySpec>(data) {
        let mut pool = SubDbPool::default();
        let (empty, _) = CompiledSchema::compile(&RawSchema::default(), None, &mut pool).expect("empty schema compiles");
        let _ = compile_query_spec(&empty, &spec, |_ext| Ok(Some(EntityKey(1))));
    }
});
