//! Integration tests for trash-in-key (`TAG_TYPE_LIVE = 0x05` / `TAG_TYPE_TRASHED = 0x06`),
//! format version cutover (H3), and watch invalidation for live + with-trashed count watches (Condition 2).

use std::collections::BTreeMap;

use elmdb::{
    BuildPolicy, CanonicalValue, Database, DurabilityMode, EntityTarget, ErrorCode, OpenOptions, QueryAnswerBody,
    QuerySpec, Schema, WatchPolicy, WireOp,
};
use elmdb_engine::DB_FORMAT_VERSION;
use elmdb_hardwood::{HardwoodError, HardwoodStore, TREE_META};

fn item_schema() -> Schema {
    serde_json::from_value(serde_json::json!({
        "types": {
            "Item": {
                "fields": {
                    "title": { "type": "string" }
                }
            }
        }
    }))
    .unwrap()
}

/// H3: Repurposing `TAG_TYPE_LIVE = 0x05` from "all entities" to "live only" is an incompatible
/// on-disk key layout change. `DB_FORMAT_VERSION` must be bumped to `4` so pre-cutover format-3
/// databases fail closed on open instead of silently surfacing trashed rows as live.
#[test]
fn format_version_is_4_and_rejects_pre_trash_in_key_format_3_database() {
    assert_eq!(DB_FORMAT_VERSION, 4, "trash-in-key cutover must bump DB_FORMAT_VERSION to 4");

    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(
            dir.path(),
            OpenOptions {
                durability: DurabilityMode::Unsafe,
                build_policy: BuildPolicy::EagerInSchemaChange,
                ..Default::default()
            },
        )
        .unwrap();
        db.set_schema(&item_schema()).unwrap();
        db.close().unwrap();
    }

    // Rewrite `meta::format_version` to 3 directly in hardwood to simulate a pre-cutover database.
    {
        let store = HardwoodStore::open_existing(dir.path()).unwrap();
        store
            .write(|tx| {
                tx.put(TREE_META, b"format_version", &3u32.to_le_bytes())?;
                Ok::<_, HardwoodError>(())
            })
            .unwrap();
        store.close();
    }

    let err = Database::open(
        dir.path(),
        OpenOptions {
            durability: DurabilityMode::Unsafe,
            build_policy: BuildPolicy::EagerInSchemaChange,
            ..Default::default()
        },
    )
    .err()
    .expect("format_version == 3 database must fail closed after trash-in-key cutover");
    assert_eq!(err.code, ErrorCode::Corrupted, "unexpected error: {err:?}");
    assert!(err.message.contains("format_version 3 (expected 4)"), "unexpected message: {}", err.message);
}

/// Condition 2: `Trash` and `Restore` must invalidate watches on BOTH the live count and the
/// with-trashed count of that type; `Destroy` of a trashed item must update the with-trashed count.
#[test]
fn trash_and_restore_invalidate_both_live_and_with_trashed_count_watches() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(
        dir.path(),
        OpenOptions {
            durability: DurabilityMode::Unsafe,
            build_policy: BuildPolicy::EagerInSchemaChange,
            ..Default::default()
        },
    )
    .unwrap();
    db.set_schema(&item_schema()).unwrap();

    let ops: Vec<WireOp> = (0..10usize)
        .map(|i| WireOp::Create {
            type_name: "Item".into(),
            external_id: Some(format!("item-{i:02}")),
            fields: vec![("title".into(), CanonicalValue::String(format!("t-{i}")))],
        })
        .collect();
    db.execute_batch(&ops).unwrap();

    let q_live: QuerySpec = serde_json::from_value(serde_json::json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [],
        "terminal": { "kind": "count" }
    }))
    .unwrap();
    let q_all: QuerySpec = serde_json::from_value(serde_json::json!({
        "source": { "kind": "type", "typeName": "Item", "includeTrashed": true },
        "steps": [],
        "terminal": { "kind": "count" }
    }))
    .unwrap();

    let policy = WatchPolicy { min_gap_ms: 0, ..Default::default() };
    let (w_live, r_live) = db.register_query_watch(&q_live, policy, 1000).unwrap();
    let (w_all, r_all) = db.register_query_watch(&q_all, policy, 1000).unwrap();
    assert_eq!(r_live.body, QueryAnswerBody::Count { count: 10 });
    assert_eq!(r_all.body, QueryAnswerBody::Count { count: 10 });

    // 1. Trash one item -> BOTH live and with-trashed count watches must become dirty.
    db.execute_batch(&[WireOp::Trash { target: EntityTarget::ExternalId("item-00".into()) }]).unwrap();
    let tick1 = db.tick_watches(2000);
    assert!(tick1.due_ids.contains(&w_live), "live count watch must be invalidated on Trash");
    assert!(tick1.due_ids.contains(&w_all), "with-trashed count watch must be invalidated on Trash");

    let (ans_live_1, changed_live_1) = db.rerun_query_watch(w_live, &q_live, 2000, 0).unwrap();
    let (ans_all_1, changed_all_1) = db.rerun_query_watch(w_all, &q_all, 2000, 0).unwrap();
    assert!(changed_live_1);
    assert_eq!(ans_live_1.body, QueryAnswerBody::Count { count: 9 });
    assert!(!changed_all_1, "with-trashed count stays 10 across Trash");
    assert_eq!(ans_all_1.body, QueryAnswerBody::Count { count: 10 });

    // 2. Restore that item -> BOTH live and with-trashed count watches must become dirty again.
    db.execute_batch(&[WireOp::Restore { target: EntityTarget::ExternalId("item-00".into()) }]).unwrap();
    let tick2 = db.tick_watches(3000);
    assert!(tick2.due_ids.contains(&w_live), "live count watch must be invalidated on Restore");
    assert!(tick2.due_ids.contains(&w_all), "with-trashed count watch must be invalidated on Restore");

    let (ans_live_2, changed_live_2) = db.rerun_query_watch(w_live, &q_live, 3000, 0).unwrap();
    let (ans_all_2, changed_all_2) = db.rerun_query_watch(w_all, &q_all, 3000, 0).unwrap();
    assert!(changed_live_2);
    assert_eq!(ans_live_2.body, QueryAnswerBody::Count { count: 10 });
    assert!(!changed_all_2, "with-trashed count stays 10 across Restore");
    assert_eq!(ans_all_2.body, QueryAnswerBody::Count { count: 10 });

    // 3. Trash then Destroy -> with-trashed count watch transitions 10 -> 9 (`changed == true`).
    db.execute_batch(&[WireOp::Trash { target: EntityTarget::ExternalId("item-00".into()) }]).unwrap();
    let _ = db.tick_watches(4000);
    let _ = db.rerun_query_watch(w_live, &q_live, 4000, 0).unwrap();
    let _ = db.rerun_query_watch(w_all, &q_all, 4000, 0).unwrap();

    db.execute_batch(&[WireOp::Destroy { target: EntityTarget::ExternalId("item-00".into()) }]).unwrap();
    let tick3 = db.tick_watches(5000);
    assert!(tick3.due_ids.contains(&w_all), "with-trashed count watch must be invalidated on Destroy");
    let (ans_all_3, changed_all_3) = db.rerun_query_watch(w_all, &q_all, 5000, 0).unwrap();
    assert!(changed_all_3);
    assert_eq!(ans_all_3.body, QueryAnswerBody::Count { count: 9 });

    // Verify stats() matches live + trashed total (9).
    let stats = db.stats().unwrap();
    assert_eq!(stats.type_counts, BTreeMap::from([("Item".to_owned(), 9)]));
    db.check(None).unwrap();
}
