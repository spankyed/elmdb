#![no_main]

use elmdb::protocol::fuzz_decode_opaque_cursor;
use elmdb_projections::{text, trigram, value};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. Value & covering value decoders must never panic on untrusted bytes.
    let _ = value::decode_covering_ext_id(data);
    for expected_len in [0usize, 1, 2, 4] {
        let _ = value::decode_covering_value(data, expected_len);
    }
    let _ = value::decode_covering_value_projected(data, 2, &[true, false]);
    for hint in [
        value::ValueDecodeHint::Bool,
        value::ValueDecodeHint::Int,
        value::ValueDecodeHint::Timestamp,
        value::ValueDecodeHint::Ref,
        value::ValueDecodeHint::String,
    ] {
        let _ = value::decode_value_part_with_hint(data, hint);
        let _ = value::decode_compound_column(data, 0, hint);
        let _ = value::decode_compound_column(data, 1, hint);
    }
    let _ = value::decode_compound_numeric_pair(data, 0);

    // 2. Opaque pagination cursor decoder.
    let _ = fuzz_decode_opaque_cursor(data);

    // 3. Text & trigram analyzers.
    if let Ok(s) = std::str::from_utf8(data) {
        let tokens = text::analyze_text(s);
        let _ = text::analyze_query_terms(s);
        let spans: Vec<(usize, usize)> = tokens.iter().map(|t| (t.byte_start, t.byte_end)).collect();
        let _ = text::map_utf8_spans_to_utf16(s, &spans);
        let _ = trigram::fold_case(s);
        let _ = trigram::extract_trigrams(s);
    }
});
