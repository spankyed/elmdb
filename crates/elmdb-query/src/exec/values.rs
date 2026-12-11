use super::*;

// ---------------------------------------------------------------------------
// Canonical value comparison & hashing helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(super) enum ValueView<'a> {
    Ref(ScalarRef<'a>),
    Canon(&'a CanonicalValue),
}

impl<'a> ValueView<'a> {
    pub(super) fn is_null(self) -> bool {
        matches!(self, Self::Ref(ScalarRef::Null) | Self::Canon(CanonicalValue::Null))
    }

    pub(super) fn as_str(self) -> Option<&'a str> {
        match self {
            Self::Ref(ScalarRef::String(s)) => Some(s),
            Self::Canon(CanonicalValue::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }
}

pub(super) fn compare_scalar_ref_numeric(a: ScalarRef<'_>, b: &CanonicalValue) -> Option<Ordering> {
    // IEEE 754 `partial_cmp` orders `-0.0 == +0.0`; guard finiteness on both sides for exact
    // parity with `elmdb_wire::compare_numeric` even for directly constructed `ScalarRef::Float`.
    match (a, b) {
        (ScalarRef::Int(x), CanonicalValue::Int(y)) => Some(x.cmp(y)),
        (ScalarRef::Float(x), CanonicalValue::Float(y)) if x.is_finite() && y.is_finite() => x.partial_cmp(y),
        (ScalarRef::Int(x), CanonicalValue::Float(y)) if y.is_finite() => Some(compare_int_float(x, *y)),
        (ScalarRef::Float(x), CanonicalValue::Int(y)) if x.is_finite() => Some(compare_int_float(*y, x).reverse()),
        _ => None,
    }
}

pub(super) fn value_view_equal(a: ValueView<'_>, b: &CanonicalValue) -> bool {
    match a {
        ValueView::Canon(cv) => values_equal(cv, b),
        ValueView::Ref(sr) => {
            if let Some(ord) = compare_scalar_ref_numeric(sr, b) {
                return ord == Ordering::Equal;
            }
            match (sr, b) {
                (ScalarRef::Null, CanonicalValue::Null) => true,
                (ScalarRef::Bool(x), CanonicalValue::Bool(y)) => x == *y,
                (ScalarRef::Timestamp { ms: m1, ns: n1 }, CanonicalValue::Timestamp { ms: m2, ns: n2 }) => {
                    m1 == *m2 && n1 == *n2
                }
                (ScalarRef::EntityRef(x), CanonicalValue::EntityRef(y)) => x == *y,
                (ScalarRef::DanglingRef(x), CanonicalValue::DanglingRef(y)) => x == y.as_str(),
                (ScalarRef::String(x), CanonicalValue::String(y)) => x == y.as_str(),
                (ScalarRef::Bytes(x), CanonicalValue::Bytes(y)) => x == y.as_slice(),
                _ => false,
            }
        }
    }
}

pub(super) fn compare_value_view(a: ValueView<'_>, b: &CanonicalValue) -> Option<Ordering> {
    match a {
        ValueView::Canon(cv) => compare_values(cv, b),
        ValueView::Ref(sr) => {
            if let Some(ord) = compare_scalar_ref_numeric(sr, b) {
                return Some(ord);
            }
            match (sr, b) {
                (ScalarRef::Bool(x), CanonicalValue::Bool(y)) => Some(x.cmp(y)),
                (ScalarRef::Timestamp { ms: m1, ns: n1 }, CanonicalValue::Timestamp { ms: m2, ns: n2 }) => {
                    Some(m1.cmp(m2).then_with(|| n1.cmp(n2)))
                }
                (ScalarRef::EntityRef(x), CanonicalValue::EntityRef(y)) => Some(x.cmp(y)),
                (ScalarRef::String(x), CanonicalValue::String(y)) => Some(x.cmp(y.as_str())),
                (ScalarRef::DanglingRef(x), CanonicalValue::DanglingRef(y)) => Some(x.cmp(y.as_str())),
                _ => None,
            }
        }
    }
}

pub(super) fn values_equal(a: &CanonicalValue, b: &CanonicalValue) -> bool {
    if let Some(ord) = compare_numeric(a, b) {
        return ord == Ordering::Equal;
    }
    a == b
}

pub(super) fn compare_values(a: &CanonicalValue, b: &CanonicalValue) -> Option<Ordering> {
    if let Some(ord) = compare_numeric(a, b) {
        return Some(ord);
    }
    match (a, b) {
        (CanonicalValue::Bool(x), CanonicalValue::Bool(y)) => Some(x.cmp(y)),
        (CanonicalValue::Timestamp { ms: m1, ns: n1 }, CanonicalValue::Timestamp { ms: m2, ns: n2 }) => {
            Some(m1.cmp(m2).then_with(|| n1.cmp(n2)))
        }
        (CanonicalValue::EntityRef(x), CanonicalValue::EntityRef(y)) => Some(x.cmp(y)),
        (CanonicalValue::String(x), CanonicalValue::String(y)) => Some(x.cmp(y)),
        (CanonicalValue::DanglingRef(x), CanonicalValue::DanglingRef(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

pub(super) fn type_rank(v: &CanonicalValue) -> u8 {
    match v {
        CanonicalValue::Null => 0,
        CanonicalValue::Bool(_) => 1,
        CanonicalValue::Int(_) | CanonicalValue::Float(_) => 2,
        CanonicalValue::Timestamp { .. } => 3,
        CanonicalValue::EntityRef(_) => 4,
        CanonicalValue::String(_) => 5,
        CanonicalValue::DanglingRef(_) => 6,
        CanonicalValue::Bytes(_) => 7,
        CanonicalValue::Array(_) => 8,
        CanonicalValue::Object(_) => 9,
    }
}

pub(super) fn cached_levenshtein_builder(dist: u8) -> &'static LevenshteinAutomatonBuilder {
    static B0: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
    static B1: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
    static B2: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
    match dist {
        0 => B0.get_or_init(|| LevenshteinAutomatonBuilder::new(0, true)),
        1 => B1.get_or_init(|| LevenshteinAutomatonBuilder::new(1, true)),
        _ => B2.get_or_init(|| LevenshteinAutomatonBuilder::new(2, true)),
    }
}

pub fn compare_values_total(a: &CanonicalValue, b: &CanonicalValue) -> Ordering {
    if let Some(ord) = compare_values(a, b) {
        return ord;
    }
    type_rank(a).cmp(&type_rank(b)).then_with(|| match (a, b) {
        (CanonicalValue::Float(x), CanonicalValue::Float(y)) => x.total_cmp(y),
        (CanonicalValue::Int(_), CanonicalValue::Float(y)) => {
            if y.is_sign_negative() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (CanonicalValue::Float(x), CanonicalValue::Int(_)) => {
            if x.is_sign_negative() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (CanonicalValue::Bytes(x), CanonicalValue::Bytes(y)) => x.cmp(y),
        (CanonicalValue::Array(xs), CanonicalValue::Array(ys)) => {
            for (x, y) in xs.iter().zip(ys.iter()) {
                let ord = compare_values_total(x, y);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            xs.len().cmp(&ys.len())
        }
        (CanonicalValue::Object(xs), CanonicalValue::Object(ys)) => {
            for ((kx, vx), (ky, vy)) in xs.iter().zip(ys.iter()) {
                let ord = kx.cmp(ky).then_with(|| compare_values_total(vx, vy));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            xs.len().cmp(&ys.len())
        }
        _ => Ordering::Equal,
    })
}

pub(super) fn encode_canonical_value_key(val: &CanonicalValue, out: &mut Vec<u8>) {
    match val {
        CanonicalValue::Null => out.push(0x00),
        CanonicalValue::Bool(b) => {
            out.push(0x01);
            out.push(u8::from(*b));
        }
        CanonicalValue::Int(_) | CanonicalValue::Float(_) => {
            if let Some(num) = elmdb_wire::encode_numeric_index_key(val) {
                out.push(0x02);
                out.extend_from_slice(&num);
            } else if let CanonicalValue::Float(f) = val {
                out.push(0x03);
                if f.is_nan() {
                    out.push(2);
                } else if f.is_sign_negative() {
                    out.push(0);
                } else {
                    out.push(1);
                }
            }
        }
        CanonicalValue::Timestamp { ms, ns } => {
            out.push(0x04);
            out.extend_from_slice(&ms.to_le_bytes());
            out.extend_from_slice(&ns.to_le_bytes());
        }
        CanonicalValue::EntityRef(k) => {
            out.push(0x05);
            out.extend_from_slice(&k.to_le_bytes());
        }
        CanonicalValue::String(s) => {
            out.push(0x06);
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        CanonicalValue::DanglingRef(s) => {
            out.push(0x07);
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        CanonicalValue::Bytes(b) => {
            out.push(0x08);
            out.extend_from_slice(&(b.len() as u64).to_le_bytes());
            out.extend_from_slice(b);
        }
        CanonicalValue::Array(xs) => {
            out.push(0x09);
            out.extend_from_slice(&(xs.len() as u64).to_le_bytes());
            for x in xs {
                encode_canonical_value_key(x, out);
            }
        }
        CanonicalValue::Object(map) => {
            out.push(0x0A);
            out.extend_from_slice(&(map.len() as u64).to_le_bytes());
            for (k, v) in map {
                out.extend_from_slice(&(k.len() as u64).to_le_bytes());
                out.extend_from_slice(k.as_bytes());
                encode_canonical_value_key(v, out);
            }
        }
    }
}

pub(super) fn canonical_group_key(val: &CanonicalValue) -> Vec<u8> {
    let mut out = Vec::new();
    match value::encode_compound_values(&[val]) {
        ValueKeyClass::Indexed(bytes) => {
            out.push(1);
            out.extend_from_slice(&bytes);
        }
        ValueKeyClass::Long | ValueKeyClass::Without | ValueKeyClass::Unordered => {
            out.push(2);
            encode_canonical_value_key(val, &mut out);
        }
    }
    out
}

pub(super) fn compare_with_collator(
    a: &CanonicalValue,
    b: &CanonicalValue,
    coll: Option<&elmdb_projections::CachedCollator>,
) -> Ordering {
    if let Some(c) = coll
        && let (CanonicalValue::String(sa), CanonicalValue::String(sb)) = (a, b)
    {
        return c.collator.compare(sa, sb);
    }
    compare_values_total(a, b)
}

/// Stable 64-bit value hash for Tier-1 `IndexedEq(IndexId, ValueHash64)` read tracking!
/// Uses `encode_compound_values` so `Int(5)` and `Float(5.0)` hash identically (both top-level and nested)!
pub fn hash_canonical_value(val: &CanonicalValue) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
    };
    match value::encode_compound_values(&[val]) {
        ValueKeyClass::Indexed(bytes) => {
            mix(&[1]);
            mix(&bytes);
        }
        ValueKeyClass::Long | ValueKeyClass::Without | ValueKeyClass::Unordered => {
            let mut enc = Vec::new();
            encode_canonical_value_key(val, &mut enc);
            mix(&[2]);
            mix(&enc);
        }
    }
    h
}
