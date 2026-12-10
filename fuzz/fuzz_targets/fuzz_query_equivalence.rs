#![no_main]

use std::collections::BTreeMap;
use std::sync::Arc;

use arbitrary::Arbitrary;
use elmdb_engine::{Engine, RawField, RawFieldKind, RawIndex, RawIndexKind, RawSchema, RawType};
use elmdb_projections::{BuildPolicy, ProjectionRegistry};
use elmdb_query::{
    ExecBudgets, ExecMode, FilterExpr, LogicalNode, LogicalPlan, OrderDir, OrderSpec, QueryEngine, QueryResult,
    SourceSpec, TerminalSpec,
};
use elmdb_sim::{SimClock, SimKvConfig, SimKvStore, SimVfs};
use elmdb_storage::{BootId, DurabilityMode};
use elmdb_wire::{CanonicalValue, WireOp};
use libfuzzer_sys::fuzz_target;

#[derive(Debug, Arbitrary)]
struct FuzzQueryInput {
    include_trashed: bool,
    filter_kind: u8,
    cat_pick: u8,
    score_lo: i8,
    score_hi: i8,
    order_kind: u8,
    desc: bool,
    limit: Option<u8>,
    terminal_kind: u8,
}

fn pick_cat(v: u8) -> CanonicalValue {
    match v % 5 {
        0 => CanonicalValue::String("alpha".into()),
        1 => CanonicalValue::String("beta".into()),
        2 => CanonicalValue::String("gamma".into()),
        3 => CanonicalValue::Null,
        _ => CanonicalValue::String(format!("long_{}", "x".repeat(480))),
    }
}

fuzz_target!(|input: FuzzQueryInput| {
    let mut fields = BTreeMap::new();
    fields.insert("cat".into(), RawField { kind: RawFieldKind::String, optional: true, nullable: true });
    fields.insert("score".into(), RawField { kind: RawFieldKind::Integer, optional: true, nullable: true });
    let mut indexes = BTreeMap::new();
    indexes.insert(
        "by_cat".into(),
        RawIndex {
            kind: RawIndexKind::Value {
                fields: vec!["cat".into()],
                unique: false,
                store_ext_id: true,
                include: vec![],
                preview_field: None,
            },
        },
    );
    indexes.insert(
        "by_cat_score".into(),
        RawIndex {
            kind: RawIndexKind::Value {
                fields: vec!["cat".into(), "score".into()],
                unique: false,
                store_ext_id: true,
                include: vec![],
                preview_field: None,
            },
        },
    );
    let mut types = BTreeMap::new();
    types.insert("Item".into(), RawType { fields, indexes, ..Default::default() });
    let raw_schema = RawSchema { types, relations: BTreeMap::new() };

    let store = SimKvStore::new(SimKvConfig::default());
    let vfs = SimVfs::new(BootId([0xF1; 16]));
    let clock = SimClock::default();
    let reg = Arc::new(ProjectionRegistry::new(BuildPolicy::EagerInSchemaChange));
    let (engine, _) =
        Engine::open_with_options(store, vfs, clock, "/fuzz-q", DurabilityMode::Unsafe, reg as _, false).unwrap();
    engine.set_schema(&raw_schema).unwrap();

    let ops = vec![
        WireOp::Create {
            type_name: "Item".into(),
            external_id: Some("i1".into()),
            fields: vec![("cat".into(), CanonicalValue::String("alpha".into())), ("score".into(), CanonicalValue::Int(10))],
        },
        WireOp::Create {
            type_name: "Item".into(),
            external_id: Some("i2".into()),
            fields: vec![("cat".into(), CanonicalValue::String("beta".into())), ("score".into(), CanonicalValue::Int(20))],
        },
        WireOp::Create {
            type_name: "Item".into(),
            external_id: Some("i3".into()),
            fields: vec![("cat".into(), CanonicalValue::Null), ("score".into(), CanonicalValue::Int(-5))],
        },
        WireOp::Create {
            type_name: "Item".into(),
            external_id: Some("i4".into()),
            fields: vec![
                ("cat".into(), CanonicalValue::String(format!("long_{}", "x".repeat(480)))),
                ("score".into(), CanonicalValue::Int(42)),
            ],
        },
    ];
    engine.execute_batch(&ops).unwrap();

    let schema = engine.schema();
    let td = schema.type_by_name("Item").unwrap();
    let f_cat = td.field_by_name("cat").unwrap().id;
    let f_score = td.field_by_name("score").unwrap().id;

    let mut node = LogicalNode::Source(SourceSpec::Type { type_id: td.id, include_trashed: input.include_trashed });
    let expr = match input.filter_kind % 5 {
        0 => FilterExpr::Eq(f_cat, pick_cat(input.cat_pick)),
        1 => FilterExpr::Range {
            field: f_score,
            low: Some((CanonicalValue::Int(i64::from(input.score_lo)), true)),
            high: Some((CanonicalValue::Int(i64::from(input.score_hi)), true)),
        },
        2 => FilterExpr::And(vec![
            FilterExpr::Eq(f_cat, pick_cat(input.cat_pick)),
            FilterExpr::Range {
                field: f_score,
                low: Some((CanonicalValue::Int(i64::from(input.score_lo)), false)),
                high: None,
            },
        ]),
        3 => FilterExpr::IsNull(f_cat),
        _ => FilterExpr::Not(Box::new(FilterExpr::Eq(f_cat, pick_cat(input.cat_pick)))),
    };
    node = LogicalNode::Filter { input: Box::new(node), expr };

    let dir = if input.desc { OrderDir::Desc } else { OrderDir::Asc };
    let order = match input.order_kind % 3 {
        0 => OrderSpec::EntityKey(dir),
        1 => OrderSpec::Field { field: f_score, dir, locale: None },
        _ => OrderSpec::Field { field: f_cat, dir, locale: None },
    };
    node = LogicalNode::OrderSlice {
        input: Box::new(node),
        order,
        after: None,
        limit: input.limit.map(|l| u64::from(l % 8)),
    };
    let terminal = match input.terminal_kind % 5 {
        0 => TerminalSpec::Ids,
        1 => TerminalSpec::Count,
        2 => TerminalSpec::Exists,
        3 => TerminalSpec::Sum(f_score),
        _ => TerminalSpec::MinMax(f_score),
    };
    let plan = LogicalPlan::new(LogicalNode::Terminal { input: Box::new(node), terminal });

    let qe = QueryEngine::new(8);
    let opt = qe.execute_with_mode(&engine, &plan, ExecBudgets::default(), ExecMode::Optimized).unwrap();
    let unopt = qe.execute_with_mode(&engine, &plan, ExecBudgets::default(), ExecMode::ForceUnoptimizedScan).unwrap();
    match (&opt.result, &unopt.result) {
        (QueryResult::Sum(a), QueryResult::Sum(b)) => assert!((a - b).abs() <= 1e-9),
        (a, b) => assert_eq!(a, b),
    }
});
