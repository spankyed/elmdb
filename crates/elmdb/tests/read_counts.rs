//! Deterministic CI operation-count assertions for `elmdb` v3 on `hardwood`.
//!
//! Holds the v3 efficiency invariants by exact storage/crossing counts rather than wall-clock
//! timings:
//! - One snapshot and zero actor-thread hops per read operation on the reading thread.
//! - Zero redundant `meta["schema_epoch"]` descents when the snapshot sequence has not changed.
//! - `get(id)` / `get_field(id, field)` = 2 storage gets (`ext_id` + `entities`).
//! - Early stop on `exists` and `limit`, O(log n + page) keyset pagination near the end of a list.
//! - At most 1 primary-row fetch per returned row on index queries (zero duplicate/triple fetches).
//! - Indexed `Eq` count uses 0 row reads and 0 scans; untouched commits re-evaluate 0 watches.
//! - Multi-query thread-open inside one read-only `transact()` uses 1 snapshot.
//!
//! Run with: `cargo test -p elmdb --features op-counts --test read_counts`
#![cfg(feature = "op-counts")]

use std::sync::Mutex;

use elmdb::{
    CanonicalValue, Database, ExecBudgets, OpenOptions, QueryAnswerBody, QuerySpec, Schema, TransactOptions,
    WatchPolicy, WireOp,
};
use elmdb_hardwood::op_counts::{OpCounts, measure};
use serde_json::json;

/// Process-wide serialization lock so global `op_counts` counters never interleave across tests
/// when `cargo test` runs multiple test functions in parallel.
static COUNT_TEST_LOCK: Mutex<()> = Mutex::new(());

fn seed_fixture() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open(dir.path(), OpenOptions::default()).expect("open");
    let schema: Schema = serde_json::from_value(json!({
        "types": {
            "Item": {
                "fields": {
                    "tag": { "type": "string" },
                    "score": { "type": "integer" },
                    "body": { "type": "string" }
                },
                "indexes": {
                    "by_tag": { "kind": "value", "fields": ["tag"] },
                    "by_score": { "kind": "value", "fields": ["score"] }
                }
            },
            "Thread": {
                "fields": {
                    "topic": { "type": "string" }
                }
            },
            "Message": {
                "fields": {
                    "threadId": { "type": "string" },
                    "seq": { "type": "integer" },
                    "text": { "type": "string" }
                },
                "indexes": {
                    "by_thread_seq": { "kind": "value", "fields": ["threadId", "seq"] }
                }
            },
            "Other": {
                "fields": {
                    "note": { "type": "string" }
                }
            }
        },
        "relations": {
            "CONTAINS": { "from": "Thread", "to": "Message" }
        }
    }))
    .expect("schema");
    db.set_schema(&schema).expect("set_schema");

    let mut ops = Vec::with_capacity(1150);
    for i in 0..1000i64 {
        let tag = if i % 20 == 0 { "hot" } else { "cold" };
        ops.push(WireOp::Create {
            type_name: "Item".into(),
            external_id: Some(format!("item-{i:04}")),
            fields: vec![
                ("tag".into(), CanonicalValue::String(tag.into())),
                ("score".into(), CanonicalValue::Int(i)),
                ("body".into(), CanonicalValue::String(format!("payload-{i:04}"))),
            ],
        });
    }
    ops.push(WireOp::Create {
        type_name: "Thread".into(),
        external_id: Some("thread-1".into()),
        fields: vec![("topic".into(), CanonicalValue::String("Architecture".into()))],
    });
    for i in 0..100i64 {
        ops.push(WireOp::Create {
            type_name: "Message".into(),
            external_id: Some(format!("msg-{i:03}")),
            fields: vec![
                ("threadId".into(), CanonicalValue::String("thread-1".into())),
                ("seq".into(), CanonicalValue::Int(i)),
                ("text".into(), CanonicalValue::String(format!("message body {i}"))),
            ],
        });
        ops.push(WireOp::Link {
            source: elmdb::EntityTarget::ExternalId("thread-1".into()),
            rel_kind: "CONTAINS".into(),
            target: elmdb::EntityTarget::ExternalId(format!("msg-{i:03}")),
            weight: None,
            info: None,
        });
    }
    db.execute_batch(&ops).expect("seed batch");

    // Warm one read so the thread-local reader handle (and schema cache) are initialized.
    let _ = db.get_row("item-0000").expect("warmup get");
    (dir, db)
}

fn spec(v: serde_json::Value) -> QuerySpec {
    serde_json::from_value(v).expect("valid QuerySpec")
}

fn log_counts(label: &str, c: OpCounts) {
    eprintln!(
        "[op-counts] {label}: snapshots={} actor_hops={} pages_read={} hw_gets={} (meta={} ext_id={} entities={}) hw_scans={} scan_rows={} hw_counts={}",
        c.snapshots,
        c.actor_hops,
        c.pages_read,
        c.hw_gets,
        c.meta_gets,
        c.ext_id_gets,
        c.entity_gets,
        c.hw_scans,
        c.hw_scan_rows,
        c.hw_counts,
    );
}

#[test]
fn v3_read_and_watch_operation_counts_hold_invariants() {
    let _serial = COUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = seed_fixture();

    // 1. Point get (`get_row`, `get_canonical_row_resolved`, `get_field`):
    //    Use disjoint cold keys so `Snap::pages_read()` measures real page visits (not warm hits),
    //    verifying 1 snapshot, 0 actor hops on the owner thread, 0 meta descents, 2 storage gets.
    let (row, c_get) = measure(|| db.get_row("item-0500").expect("get_row"));
    assert!(row.is_some());
    log_counts("get_row", c_get);

    let (resolved, c_resolved) =
        measure(|| db.get_canonical_row_resolved("item-0750").expect("get_canonical_row_resolved"));
    assert!(resolved.is_some());
    log_counts("get_canonical_row_resolved", c_resolved);

    let (field, c_field) = measure(|| db.get_field("item-0250", "score").expect("get_field"));
    assert_eq!(field, Some(CanonicalValue::Int(250)));
    log_counts("get_field", c_field);

    // 2. Index `exists` early stop on 1,000 rows (cold snapshot meta cache + warm snapshot).
    let q_exists = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [
            { "kind": "filter", "expr": { "op": "eq", "field": "tag", "value": "hot" } }
        ],
        "terminal": { "kind": "exists" }
    }));
    let (ans_exists_cold, c_exists_cold) =
        measure(|| db.execute_query_spec(&q_exists, ExecBudgets::default()).expect("exists cold"));
    assert!(matches!(ans_exists_cold.body, QueryAnswerBody::Exists { exists: true }));
    log_counts("index_exists(1000) [cold meta]", c_exists_cold);

    let (ans_exists, c_exists) =
        measure(|| db.execute_query_spec(&q_exists, ExecBudgets::default()).expect("exists warm"));
    assert!(matches!(ans_exists.body, QueryAnswerBody::Exists { exists: true }));
    log_counts("index_exists(1000)", c_exists);

    // 3. Index `limit(5)` returning rows (non-covering: 1 entity_get per returned row).
    let q_limit_rows = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [
            { "kind": "orderSlice", "by": "field", "field": "score", "dir": "asc", "limit": 5 }
        ],
        "terminal": { "kind": "rows", "fields": ["score", "body"] }
    }));
    let (ans_lim, c_lim) =
        measure(|| db.execute_query_spec(&q_limit_rows, ExecBudgets::default()).expect("limit rows"));
    assert!(matches!(&ans_lim.body, QueryAnswerBody::Rows { rows } if rows.len() == 5));
    log_counts("index_limit_rows(5)", c_lim);

    // 3b. Index query returning IDs only (50 hits; baseline before per-index `store_ext_id` in postings).
    let q_index_ids = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [
            { "kind": "filter", "expr": { "op": "eq", "field": "tag", "value": "hot" } }
        ],
        "terminal": { "kind": "ids" }
    }));
    let (ans_ids, c_ids) = measure(|| db.execute_query_spec(&q_index_ids, ExecBudgets::default()).expect("index ids"));
    assert!(matches!(&ans_ids.body, QueryAnswerBody::Ids { ids } if ids.len() == 50));
    log_counts("index_query_ids(hot=50)", c_ids);

    // 4. Non-covering filter + rows (must fetch each matching row at most once, never 2-3x).
    let q_filter_rows = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [
            { "kind": "filter", "expr": { "op": "eq", "field": "tag", "value": "hot" } },
            { "kind": "filter", "expr": { "op": "range", "field": "score", "low": [800, true] } }
        ],
        "terminal": { "kind": "rows", "fields": ["tag", "score", "body"] }
    }));
    let (ans_flt, c_flt) =
        measure(|| db.execute_query_spec(&q_filter_rows, ExecBudgets::default()).expect("filter rows"));
    let hot_count = 50u64; // 1000 / 20 = 50 hot items
    assert!(matches!(&ans_flt.body, QueryAnswerBody::Rows { rows } if rows.len() == 10)); // 800, 820, ..., 980
    log_counts("filter_and_rows(50->10)", c_flt);

    // 5. Pagination near the end of a 1,000-row list via keyset `after` cursor (O(log n + page)).
    let q_page_end = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [
            {
                "kind": "orderSlice",
                "by": "field",
                "field": "score",
                "dir": "asc",
                "afterValue": 979,
                "afterId": "item-0979",
                "limit": 10
            }
        ],
        "terminal": { "kind": "rows", "fields": ["score"] }
    }));
    let (ans_page, c_page) =
        measure(|| db.execute_query_spec(&q_page_end, ExecBudgets::default()).expect("page near end"));
    assert!(matches!(&ans_page.body, QueryAnswerBody::Rows { rows } if rows.len() == 10));
    log_counts("page_near_end(980..990/1000)", c_page);

    // 6. Indexed `Eq` count (0 row reads, 0 scans).
    let q_count_eq = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [
            { "kind": "filter", "expr": { "op": "eq", "field": "tag", "value": "hot" } }
        ],
        "terminal": { "kind": "count" }
    }));
    let (ans_cnt_eq, c_cnt_eq) =
        measure(|| db.execute_query_spec(&q_count_eq, ExecBudgets::default()).expect("count eq"));
    assert!(matches!(ans_cnt_eq.body, QueryAnswerBody::Count { count } if count == hot_count));
    log_counts("indexed_count_eq(hot=50)", c_cnt_eq);

    // 7. Type count via Trash-in-key (`TAG_TYPE_LIVE` / `TAG_TYPE_TRASHED` `count_in` — O(log n), 0 row reads).
    let q_type_cnt = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [],
        "terminal": { "kind": "count" }
    }));
    let (ans_type_cnt, c_type_cnt) =
        measure(|| db.execute_query_spec(&q_type_cnt, ExecBudgets::default()).expect("type count"));
    assert!(matches!(ans_type_cnt.body, QueryAnswerBody::Count { count: 1000 }));
    log_counts("type_count(1000)", c_type_cnt);

    let q_type_cnt_trashed = spec(json!({
        "source": { "kind": "type", "typeName": "Item", "includeTrashed": true },
        "steps": [],
        "terminal": { "kind": "count" }
    }));
    let (ans_type_cnt_trashed, c_type_cnt_trashed) = measure(|| {
        db.execute_query_spec(&q_type_cnt_trashed, ExecBudgets::default()).expect("type count with trashed")
    });
    assert!(matches!(ans_type_cnt_trashed.body, QueryAnswerBody::Count { count: 1000 }));
    log_counts("type_count_with_trashed(1000)", c_type_cnt_trashed);

    // 8a. Thread-open multi-query read inside ONE zero-hop `read_scoped()` (1 snapshot, 0 actor hops).
    let q_thread_msgs = spec(json!({
        "source": { "kind": "ids", "ids": ["thread-1"] },
        "steps": [
            { "kind": "hops", "relKinds": ["CONTAINS"], "dir": "out", "minHops": 1, "maxHops": 1 }
        ],
        "terminal": { "kind": "rows", "fields": ["threadId", "seq", "text"] }
    }));
    let ((thread_row_ro, msgs_ans_ro), c_thread_ro) = measure(|| {
        db.read_scoped(|ro| {
            let t = ro.get_row("thread-1")?;
            let m = ro.execute_query_spec(&q_thread_msgs, ExecBudgets::default())?;
            Ok((t, m))
        })
        .expect("read_scoped thread open")
    });
    assert!(thread_row_ro.is_some());
    assert!(matches!(&msgs_ans_ro.body, QueryAnswerBody::Rows { rows } if rows.len() == 100));
    log_counts("thread_open_in_read_scoped(100 msgs)", c_thread_ro);

    // 8b. Thread-open inside read-only `transact_scoped()` (1 snapshot; lazy unit stays on actor thread).
    let ((thread_row, msgs_ans), c_thread) = measure(|| {
        db.transact_scoped(TransactOptions::default(), || {
            let t = db.get_row("thread-1")?;
            let m = db.execute_query_spec(&q_thread_msgs, ExecBudgets::default())?;
            Ok((t, m))
        })
        .expect("read-only transact thread open")
    });
    assert!(thread_row.is_some());
    assert!(matches!(&msgs_ans.body, QueryAnswerBody::Rows { rows } if rows.len() == 100));
    log_counts("thread_open_in_ro_transact(100 msgs)", c_thread);

    // 9. Watch untouched-commit invariant: a commit outside the watched range re-evaluates 0 watches.
    let (_wid, _init_ans) = db.register_query_watch(&q_count_eq, WatchPolicy::default(), 1000).expect("register watch");
    db.execute_batch(&[WireOp::Create {
        type_name: "Other".into(),
        external_id: Some("other-1".into()),
        fields: vec![("note".into(), CanonicalValue::String("unrelated".into()))],
    }])
    .expect("unrelated commit");
    let (next_due, c_watch) = measure(|| db.next_due_watch(2000, 0));
    assert!(
        next_due.watch_id.is_none() && next_due.settled,
        "unrelated commit must re-evaluate 0 watches, got {next_due:?}"
    );
    log_counts("watch_poll_after_unrelated_commit", c_watch);

    // 10. `stats()` single snapshot + 0 actor hops.
    let (_st, c_stats) = measure(|| db.stats().expect("stats"));
    log_counts("stats", c_stats);

    // --- Target assertions (operation counts AND `hardwood::Snap::pages_read()` bounds) ---
    assert_eq!(c_get.snapshots, 1, "get_row must open 1 snapshot: {c_get:?}");
    assert_eq!(c_get.actor_hops, 0, "get_row on reading thread must do 0 actor hops: {c_get:?}");
    assert_eq!(c_get.meta_gets, 0, "get_row must skip meta schema_epoch descent: {c_get:?}");
    assert_eq!(c_get.hw_gets, 2, "get_row must do exactly 2 gets (ext_id + entities): {c_get:?}");
    assert!(c_get.pages_read > 0 && c_get.pages_read <= 6, "get_row must read O(log n) cold pages: {c_get:?}");

    assert_eq!(c_resolved.snapshots, 1, "get_canonical_row_resolved snapshots: {c_resolved:?}");
    assert_eq!(c_resolved.actor_hops, 0, "get_canonical_row_resolved actor_hops: {c_resolved:?}");
    assert_eq!(c_resolved.meta_gets, 0, "get_canonical_row_resolved meta_gets: {c_resolved:?}");
    assert_eq!(c_resolved.hw_gets, 2, "get_canonical_row_resolved hw_gets: {c_resolved:?}");
    assert!(
        c_resolved.pages_read > 0 && c_resolved.pages_read <= 6,
        "get_canonical_row_resolved cold pages_read: {c_resolved:?}"
    );

    assert_eq!(c_field.snapshots, 1, "get_field snapshots: {c_field:?}");
    assert_eq!(c_field.actor_hops, 0, "get_field actor_hops: {c_field:?}");
    assert_eq!(c_field.meta_gets, 0, "get_field meta_gets: {c_field:?}");
    assert_eq!(c_field.hw_gets, 2, "get_field hw_gets: {c_field:?}");
    assert!(c_field.pages_read > 0 && c_field.pages_read <= 6, "get_field cold pages_read: {c_field:?}");

    assert_eq!(c_exists_cold.snapshots, 1, "index_exists(cold) snapshots: {c_exists_cold:?}");
    assert_eq!(c_exists_cold.actor_hops, 0, "index_exists(cold) actor_hops: {c_exists_cold:?}");
    assert!(c_exists_cold.meta_gets <= 3, "index_exists(cold) meta_gets: {c_exists_cold:?}");
    assert_eq!(c_exists_cold.entity_gets, 0, "index_exists(cold) must read 0 entity rows: {c_exists_cold:?}");
    assert!(c_exists_cold.pages_read <= 6, "index_exists(cold) pages_read: {c_exists_cold:?}");

    assert_eq!(c_exists.snapshots, 1, "index_exists snapshots: {c_exists:?}");
    assert_eq!(c_exists.actor_hops, 0, "index_exists actor_hops: {c_exists:?}");
    assert_eq!(c_exists.meta_gets, 0, "index_exists meta_gets: {c_exists:?}");
    assert_eq!(c_exists.entity_gets, 0, "index_exists must read 0 entity rows: {c_exists:?}");
    assert!(c_exists.hw_scan_rows <= 4, "index_exists must stop early: {c_exists:?}");
    assert!(c_exists.pages_read <= 4, "index_exists pages_read: {c_exists:?}");

    assert_eq!(c_lim.snapshots, 1, "index_limit_rows snapshots: {c_lim:?}");
    assert_eq!(c_lim.actor_hops, 0, "index_limit_rows actor_hops: {c_lim:?}");
    assert_eq!(c_lim.meta_gets, 0, "index_limit_rows meta_gets: {c_lim:?}");
    assert_eq!(c_lim.entity_gets, 5, "index_limit_rows(5) must read at most 1 entity per row: {c_lim:?}");
    assert!(c_lim.hw_scan_rows <= 16, "index_limit_rows(5) must stop early: {c_lim:?}");
    assert!(c_lim.pages_read <= 12, "index_limit_rows(5) pages_read: {c_lim:?}");

    assert_eq!(c_flt.snapshots, 1, "filter_and_rows snapshots: {c_flt:?}");
    assert_eq!(c_flt.actor_hops, 0, "filter_and_rows actor_hops: {c_flt:?}");
    assert_eq!(c_flt.meta_gets, 0, "filter_and_rows meta_gets: {c_flt:?}");
    assert!(
        c_flt.entity_gets <= hot_count,
        "filter_and_rows must never fetch the same candidate row twice (got {} for {} candidates): {c_flt:?}",
        c_flt.entity_gets,
        hot_count,
    );
    assert!(c_flt.pages_read <= 40, "filter_and_rows pages_read: {c_flt:?}");

    assert_eq!(c_page.snapshots, 1, "page_near_end snapshots: {c_page:?}");
    assert_eq!(c_page.actor_hops, 0, "page_near_end actor_hops: {c_page:?}");
    assert_eq!(c_page.meta_gets, 0, "page_near_end meta_gets: {c_page:?}");
    assert!(c_page.hw_scan_rows <= 32, "page_near_end must seek O(log n + page), not walk 980 rows: {c_page:?}");
    assert!(c_page.pages_read <= 14, "page_near_end pages_read: {c_page:?}");
    // Covering scan currently reads 1 row header per hit for `ext_id` (0 duplicate cursor fetches;
    // drops to 0 once per-index `ext_id`-in-posting from `docs/v3/clustering-and-covering.md` lands).
    assert!(
        c_page.entity_gets <= 10,
        "covering page_near_end(10 rows) must do at most 1 header read per row (0 cursor re-reads): {c_page:?}"
    );

    assert_eq!(c_cnt_eq.snapshots, 1, "indexed_count_eq snapshots: {c_cnt_eq:?}");
    assert_eq!(c_cnt_eq.actor_hops, 0, "indexed_count_eq actor_hops: {c_cnt_eq:?}");
    assert_eq!(c_cnt_eq.meta_gets, 0, "indexed_count_eq meta_gets: {c_cnt_eq:?}");
    assert_eq!(c_cnt_eq.entity_gets, 0, "indexed_count_eq must read 0 entity rows: {c_cnt_eq:?}");
    assert_eq!(c_cnt_eq.hw_scan_rows, 0, "indexed_count_eq must scan 0 rows: {c_cnt_eq:?}");
    assert!(c_cnt_eq.pages_read <= 4, "indexed_count_eq pages_read: {c_cnt_eq:?}");

    assert_eq!(c_type_cnt.snapshots, 1, "type_count snapshots: {c_type_cnt:?}");
    assert_eq!(c_type_cnt.actor_hops, 0, "type_count actor_hops: {c_type_cnt:?}");
    assert_eq!(c_type_cnt.meta_gets, 0, "type_count meta_gets: {c_type_cnt:?}");
    assert_eq!(c_type_cnt.hw_gets, 0, "type_count must read 0 rows (trash-in-key): {c_type_cnt:?}");
    assert_eq!(c_type_cnt.hw_scans, 0, "type_count must do 0 scans (O(log n) count_in): {c_type_cnt:?}");
    assert_eq!(c_type_cnt.hw_counts, 1, "type_count must issue 1 count_in on TAG_TYPE_LIVE: {c_type_cnt:?}");
    assert!(c_type_cnt.pages_read <= 4, "type_count must visit O(log n) pages: {c_type_cnt:?}");

    assert_eq!(c_type_cnt_trashed.snapshots, 1, "type_count_with_trashed snapshots: {c_type_cnt_trashed:?}");
    assert_eq!(c_type_cnt_trashed.actor_hops, 0, "type_count_with_trashed actor_hops: {c_type_cnt_trashed:?}");
    assert_eq!(c_type_cnt_trashed.hw_gets, 0, "type_count_with_trashed hw_gets: {c_type_cnt_trashed:?}");
    assert_eq!(c_type_cnt_trashed.hw_scans, 0, "type_count_with_trashed hw_scans: {c_type_cnt_trashed:?}");
    assert_eq!(
        c_type_cnt_trashed.hw_counts, 2,
        "type_count_with_trashed must issue 2 count_in (live + trashed): {c_type_cnt_trashed:?}"
    );
    assert!(c_type_cnt_trashed.pages_read <= 6, "type_count_with_trashed pages_read: {c_type_cnt_trashed:?}");

    assert_eq!(c_ids.snapshots, 1, "index_query_ids snapshots: {c_ids:?}");
    assert_eq!(c_ids.actor_hops, 0, "index_query_ids actor_hops: {c_ids:?}");
    assert_eq!(c_ids.meta_gets, 0, "index_query_ids meta_gets: {c_ids:?}");
    assert!(c_ids.entity_gets <= hot_count, "index_query_ids must do at most 1 header read per hit: {c_ids:?}");
    assert!(c_ids.pages_read <= 40, "index_query_ids pages_read: {c_ids:?}");

    assert_eq!(c_thread_ro.snapshots, 1, "thread_open in read_scoped must open 1 snapshot: {c_thread_ro:?}");
    assert_eq!(c_thread_ro.actor_hops, 0, "thread_open in read_scoped must do 0 actor hops: {c_thread_ro:?}");
    assert!(c_thread_ro.pages_read <= 20, "thread_open_in_read_scoped(100 short msgs) pages_read: {c_thread_ro:?}");
    assert!(
        c_thread_ro.entity_gets <= 102,
        "thread_open_in_read_scoped(100 msgs) must not double-fetch messages (got {}): {c_thread_ro:?}",
        c_thread_ro.entity_gets
    );

    assert_eq!(c_thread.snapshots, 1, "thread_open in read-only transact must open 1 snapshot: {c_thread:?}");
    assert!(
        c_thread.entity_gets <= 102,
        "thread_open(100 msgs) must not double-fetch messages (got {}): {c_thread:?}",
        c_thread.entity_gets
    );
    assert_eq!(c_watch.snapshots, 0, "untouched commit must open 0 snapshots on watch poll: {c_watch:?}");
    assert_eq!(c_watch.actor_hops, 0, "untouched commit must do 0 actor hops on watch poll: {c_watch:?}");
    assert_eq!(c_watch.entity_gets, 0, "untouched commit must re-evaluate 0 watches (0 entity gets): {c_watch:?}");
    assert_eq!(c_watch.pages_read, 0, "untouched commit must read 0 pages on watch poll: {c_watch:?}");

    assert_eq!(c_stats.snapshots, 1, "stats snapshots: {c_stats:?}");
    assert_eq!(c_stats.actor_hops, 0, "stats actor_hops: {c_stats:?}");
    assert_eq!(c_stats.meta_gets, 0, "stats meta_gets: {c_stats:?}");
    assert_eq!(c_stats.hw_scans, 0, "stats must count types via O(log n) count_in, not full scans: {c_stats:?}");
    assert_eq!(
        c_stats.hw_counts, 8,
        "stats must issue 2 count_in (live + trashed) per declared type (4*2=8): {c_stats:?}"
    );
    assert!(c_stats.pages_read <= 8, "stats pages_read: {c_stats:?}");

    db.close().expect("close");
}

#[test]
fn trash_and_restore_invalidate_both_live_and_with_trashed_count_watches() {
    let _serial = COUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = seed_fixture();

    let q_live = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [],
        "terminal": { "kind": "count" }
    }));
    let q_with_trashed = spec(json!({
        "source": { "kind": "type", "typeName": "Item", "includeTrashed": true },
        "steps": [],
        "terminal": { "kind": "count" }
    }));

    let (w_live, init_live) = db.register_query_watch(&q_live, WatchPolicy::default(), 1000).expect("reg live");
    let (w_all, init_all) =
        db.register_query_watch(&q_with_trashed, WatchPolicy::default(), 1000).expect("reg with_trashed");
    assert!(matches!(init_live.body, QueryAnswerBody::Count { count: 1000 }));
    assert!(matches!(init_all.body, QueryAnswerBody::Count { count: 1000 }));

    // 1. Trash one Item: BOTH watches (live AND with-trashed) MUST be marked dirty/invalidated!
    db.execute_batch(&[WireOp::Trash { target: elmdb::EntityTarget::ExternalId("item-0001".into()) }]).expect("trash");
    assert!(db.check(None).expect("check after trash").clean, "bijection check must be clean after Trash");

    let mut dirty_after_trash = Vec::new();
    for _ in 0..4 {
        let due = db.next_due_watch(2000, 0);
        let Some(wid) = due.watch_id else { break };
        dirty_after_trash.push(wid);
        let q = if wid == w_live { &q_live } else { &q_with_trashed };
        let (ans, changed) = db.rerun_query_watch(wid, q, 2000, 0).expect("rerun after trash");
        if wid == w_live {
            assert!(changed, "live count watch must report changed=true after Trash");
            assert!(
                matches!(ans.body, QueryAnswerBody::Count { count: 999 }),
                "live count watch must emit 999 after Trash, got {ans:?}"
            );
        } else {
            assert!(
                matches!(ans.body, QueryAnswerBody::Count { count: 1000 }),
                "with-trashed count watch must still see 1000 after Trash, got {ans:?}"
            );
        }
    }
    assert!(
        dirty_after_trash.contains(&w_live) && dirty_after_trash.contains(&w_all),
        "Trash MUST invalidate BOTH live ({w_live:?}) and with-trashed ({w_all:?}) count watches; got {dirty_after_trash:?}"
    );
    assert!(matches!(
        db.execute_query_spec(&q_live, ExecBudgets::default()).expect("live count").body,
        QueryAnswerBody::Count { count: 999 }
    ));
    assert!(matches!(
        db.execute_query_spec(&q_with_trashed, ExecBudgets::default()).expect("all count").body,
        QueryAnswerBody::Count { count: 1000 }
    ));

    // 2. Restore that Item: BOTH watches MUST be marked dirty/invalidated again!
    db.execute_batch(&[WireOp::Restore { target: elmdb::EntityTarget::ExternalId("item-0001".into()) }])
        .expect("restore");
    assert!(db.check(None).expect("check after restore").clean, "bijection check must be clean after Restore");

    let mut dirty_after_restore = Vec::new();
    for _ in 0..4 {
        let due = db.next_due_watch(3000, 0);
        let Some(wid) = due.watch_id else { break };
        dirty_after_restore.push(wid);
        let q = if wid == w_live { &q_live } else { &q_with_trashed };
        let (ans, changed) = db.rerun_query_watch(wid, q, 3000, 0).expect("rerun after restore");
        if wid == w_live {
            assert!(changed, "live count watch must report changed=true after Restore");
            assert!(
                matches!(ans.body, QueryAnswerBody::Count { count: 1000 }),
                "live count watch must emit 1000 after Restore, got {ans:?}"
            );
        } else {
            assert!(
                matches!(ans.body, QueryAnswerBody::Count { count: 1000 }),
                "with-trashed count watch must still see 1000 after Restore, got {ans:?}"
            );
        }
    }
    assert!(
        dirty_after_restore.contains(&w_live) && dirty_after_restore.contains(&w_all),
        "Restore MUST invalidate BOTH live ({w_live:?}) and with-trashed ({w_all:?}) count watches; got {dirty_after_restore:?}"
    );

    // 3. Non-empty trashed count: verify O(log n) `count_in` with both live and trashed partitions non-empty.
    db.execute_batch(&[
        WireOp::Trash { target: elmdb::EntityTarget::ExternalId("item-0000".into()) },
        WireOp::Trash { target: elmdb::EntityTarget::ExternalId("item-0002".into()) },
        WireOp::Trash { target: elmdb::EntityTarget::ExternalId("item-0003".into()) },
    ])
    .expect("trash 3 items");
    let (ans_live_after, c_live_after) =
        measure(|| db.execute_query_spec(&q_live, ExecBudgets::default()).expect("live count with trashed present"));
    assert!(matches!(ans_live_after.body, QueryAnswerBody::Count { count: 997 }));
    assert_eq!(c_live_after.entity_gets, 0);
    assert!(c_live_after.meta_gets <= 1);
    assert_eq!(c_live_after.hw_scans, 0);
    assert_eq!(c_live_after.hw_counts, 1);
    assert!(c_live_after.pages_read <= 5);

    let (ans_all_after, c_all_after) = measure(|| {
        db.execute_query_spec(&q_with_trashed, ExecBudgets::default()).expect("all count with trashed present")
    });
    assert!(matches!(ans_all_after.body, QueryAnswerBody::Count { count: 1000 }));
    assert_eq!(c_all_after.hw_gets, 0);
    assert_eq!(c_all_after.hw_scans, 0);
    assert_eq!(c_all_after.hw_counts, 2);
    assert!(c_all_after.pages_read <= 6);

    // 4. Live `TypeScan` with trashed items skips row headers (`exists()` does 0 `entity_gets`).
    let q_live_type_exists = spec(json!({
        "source": { "kind": "type", "typeName": "Item" },
        "steps": [],
        "terminal": { "kind": "exists" }
    }));
    let (ans_ex, c_ex) =
        measure(|| db.execute_query_spec(&q_live_type_exists, ExecBudgets::default()).expect("live type exists"));
    assert!(matches!(ans_ex.body, QueryAnswerBody::Exists { exists: true }));
    assert_eq!(c_ex.entity_gets, 0, "live TypeScan exists must read 0 entity headers: {c_ex:?}");
    assert_eq!(c_ex.snapshots, 1);
    assert_eq!(c_ex.actor_hops, 0);

    db.close().expect("close");
}

#[test]
fn rank_select_and_second_thread_readers_are_zero_hop_o_log_n() {
    let _serial = COUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use elmdb_hardwood::HardwoodKvStore;
    use elmdb_storage::{DbFlags, KvRead, KvStore, KvWrite};

    let dir = tempfile::tempdir().expect("tempdir");
    let store = HardwoodKvStore::open(dir.path(), false).expect("open store");
    let tree = {
        let mut tx = store.begin_write(()).expect("begin_write");
        let h = tx.open_subdb("ranked", DbFlags::DEFAULT).expect("open_subdb");
        for i in 0u32..1000 {
            tx.put(h, &i.to_be_bytes(), &i.to_le_bytes()).expect("put");
        }
        let _ = tx.commit_raw().expect("commit");
        h
    };

    // Warm main thread reader, then verify O(log n) rank/select takes 1 snapshot, 0 hops, 0 scans, 2 counts.
    store.with_read(|ro| ro.entries(tree)).expect("warm");
    let ((rank_980, sel_980), c_rs) = measure(|| {
        store
            .with_read(|ro| -> Result<_, elmdb_storage::StorageError> {
                let r = ro.rank(tree, &980u32.to_be_bytes())?;
                let s = ro.select(tree, 980)?.map(|opt| opt.map(|(k, v)| (k.into_owned(), v.into_owned())));
                Ok((r, s))
            })
            .expect("rank/select")
    });
    log_counts("rank_and_select(980/1000)", c_rs);
    assert_eq!(rank_980, Some(980));
    assert_eq!(sel_980, Some(Some((980u32.to_be_bytes().to_vec(), 980u32.to_le_bytes().to_vec()))));
    assert_eq!(c_rs.snapshots, 1);
    assert_eq!(c_rs.actor_hops, 0);
    assert_eq!(c_rs.hw_gets, 0);
    assert_eq!(c_rs.hw_scans, 0);
    assert_eq!(c_rs.hw_counts, 2);
    assert!(c_rs.pages_read <= 6, "rank+select must visit O(log n) pages: {c_rs:?}");

    // Two-case reader policy (C2): a non-owner worker thread routes through the actor instead of
    // caching a TLS `hardwood::Db` handle (1 snapshot, 0 leaked `own-*` session files).
    let store_worker = store.clone();
    let worker_counts = std::thread::spawn(move || {
        let (val, c) = measure(|| {
            store_worker
                .with_read(|ro| {
                    Ok::<_, elmdb_storage::StorageError>(ro.get(tree, &999u32.to_be_bytes())?.map(|v| v.into_owned()))
                })
                .expect("worker read")
        });
        assert_eq!(val, Some(999u32.to_le_bytes().to_vec()));
        c
    })
    .join()
    .expect("join worker");
    log_counts("worker_thread_get", worker_counts);
    assert_eq!(worker_counts.snapshots, 1);
    assert!(worker_counts.actor_hops >= 1, "foreign thread must route through actor: {worker_counts:?}");
    assert_eq!(worker_counts.hw_gets, 1);
    assert!(worker_counts.pages_read <= 4);
    let own_files = std::fs::read_dir(dir.path())
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("own-")))
        .count();
    assert!(own_files <= 2, "foreign worker must not leak own-* session files (found {own_files})");

    store.close();
}

#[test]
fn whole_thread_open_three_queries_single_snapshot_zero_hops_baseline() {
    let _serial = COUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open(dir.path(), OpenOptions::default()).expect("open");
    let schema: Schema = serde_json::from_value(json!({
        "types": {
            "Thread": { "fields": { "topic": { "type": "string" } } },
            "Message": {
                "fields": {
                    "threadId": { "type": "string" },
                    "timestamp": { "type": "integer" },
                    "text": { "type": "string" }
                }
            },
            "Block": {
                "fields": {
                    "threadId": { "type": "string" },
                    "messageId": { "type": "string" },
                    "idx": { "type": "integer" },
                    "type": { "type": "string" },
                    "props": { "type": "string" }
                }
            },
            "MessageText": {
                "fields": {
                    "threadId": { "type": "string" },
                    "messageId": { "type": "string" },
                    "at": { "type": "integer" },
                    "text": { "type": "string" }
                }
            }
        },
        "relations": {
            "CONTAINS": { "from": "Thread", "to": "Message" },
            "has_block": { "from": "Message", "to": "Block" },
            "has_message_text": { "from": "Message", "to": "MessageText" }
        }
    }))
    .expect("schema");
    db.set_schema(&schema).expect("set_schema");

    // Seed 5 interleaved threads × 100 median 2 KiB messages + 100 blocks (~320 B each).
    let n_threads = 5usize;
    let msgs_per_thread = 100usize;
    let body_2k: String = "assistant median reply content with varied tokens ".repeat(40); // ~2,000 B
    let block_props: String = "folded tool activity summary payload ".repeat(8); // ~296 B
    {
        let mut ops = Vec::with_capacity(n_threads);
        for t in 0..n_threads {
            ops.push(WireOp::Create {
                type_name: "Thread".into(),
                external_id: Some(format!("thr-{t:02}")),
                fields: vec![("topic".into(), CanonicalValue::String(format!("Thread {t}")))],
            });
        }
        db.execute_batch(&ops).expect("seed threads");
    }
    for m in 0..msgs_per_thread {
        let mut ops = Vec::with_capacity(n_threads * 4);
        for t in 0..n_threads {
            let thr_id = format!("thr-{t:02}");
            let msg_id = format!("msg-{t:02}-{m:03}");
            let blk_id = format!("blk-{t:02}-{m:03}");
            ops.push(WireOp::Create {
                type_name: "Message".into(),
                external_id: Some(msg_id.clone()),
                fields: vec![
                    ("threadId".into(), CanonicalValue::String(thr_id.clone())),
                    ("timestamp".into(), CanonicalValue::Int((m as i64) * 1000)),
                    ("text".into(), CanonicalValue::String(format!("{msg_id} {body_2k}"))),
                ],
            });
            ops.push(WireOp::Link {
                source: elmdb::EntityTarget::ExternalId(thr_id.clone()),
                rel_kind: "CONTAINS".into(),
                target: elmdb::EntityTarget::ExternalId(msg_id.clone()),
                weight: None,
                info: None,
            });
            ops.push(WireOp::Create {
                type_name: "Block".into(),
                external_id: Some(blk_id.clone()),
                fields: vec![
                    ("threadId".into(), CanonicalValue::String(thr_id)),
                    ("messageId".into(), CanonicalValue::String(msg_id.clone())),
                    ("idx".into(), CanonicalValue::Int(0)),
                    ("type".into(), CanonicalValue::String("tool_activity".into())),
                    ("props".into(), CanonicalValue::String(format!("{blk_id} {block_props}"))),
                ],
            });
            ops.push(WireOp::Link {
                source: elmdb::EntityTarget::ExternalId(msg_id),
                rel_kind: "has_block".into(),
                target: elmdb::EntityTarget::ExternalId(blk_id),
                weight: None,
                info: None,
            });
        }
        db.execute_batch(&ops).expect("seed interleaved round");
    }
    // Warm reader handle & schema cache without touching target thread `thr-00`.
    let _ = db.get_row("thr-01").expect("warm");

    let q_msgs = spec(json!({
        "source": { "kind": "ids", "ids": ["thr-00"] },
        "steps": [{ "kind": "hops", "relKinds": ["CONTAINS"], "dir": "out", "minHops": 1, "maxHops": 1 }],
        "terminal": { "kind": "rows" }
    }));
    let ((n_msgs, n_blks, n_mt), c_whole) = measure(|| {
        db.read_scoped(|ro| {
            let ans_msgs = ro.execute_query_spec(&q_msgs, ExecBudgets::default())?;
            let msg_ids: Vec<String> = match &ans_msgs.body {
                QueryAnswerBody::Rows { rows } => rows.iter().map(|r| r.id.clone()).collect(),
                _ => unreachable!(),
            };
            let q_blks = spec(json!({
                "source": { "kind": "ids", "ids": msg_ids },
                "steps": [{ "kind": "hops", "relKinds": ["has_block"], "dir": "out", "minHops": 1, "maxHops": 1 }],
                "terminal": { "kind": "rows" }
            }));
            let ans_blks = ro.execute_query_spec(&q_blks, ExecBudgets::default())?;
            let n_blks = match &ans_blks.body {
                QueryAnswerBody::Rows { rows } => rows.len(),
                _ => unreachable!(),
            };
            let q_mt = spec(json!({
                "source": { "kind": "ids", "ids": msg_ids },
                "steps": [{ "kind": "hops", "relKinds": ["has_message_text"], "dir": "out", "minHops": 1, "maxHops": 1 }],
                "terminal": { "kind": "rows" }
            }));
            let ans_mt = ro.execute_query_spec(&q_mt, ExecBudgets::default())?;
            let n_mt = match &ans_mt.body {
                QueryAnswerBody::Rows { rows } => rows.len(),
                _ => unreachable!(),
            };
            Ok((msg_ids.len(), n_blks, n_mt))
        })
        .expect("whole thread open")
    });
    assert_eq!((n_msgs, n_blks, n_mt), (100, 100, 0));
    log_counts("whole_thread_open(100x2KiB msgs + 100 blocks + textOf)", c_whole);

    // Whole-open baseline assertions (tightened to 5 scans / 0 ext_id / 0-to-M_long entity_gets once covering lands):
    assert_eq!(c_whole.snapshots, 1, "whole thread open must share 1 snapshot: {c_whole:?}");
    assert_eq!(c_whole.actor_hops, 0, "whole thread open via read_scoped must do 0 actor hops: {c_whole:?}");
    assert!(c_whole.pages_read <= 180, "whole thread open baseline tree pages_read regression guard: {c_whole:?}");
    assert!(c_whole.entity_gets <= 420, "whole thread open baseline entity_gets regression guard: {c_whole:?}");

    db.close().expect("close");
}
