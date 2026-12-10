//! Red-first regression tests for PR #328 adversarial review findings C4, C5, H4, H6, and H7.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use elmdb::{
    BuildPolicy, CanonicalValue, Database, DurabilityMode, ErrorCode, OpenOptions, Schema, TransactOptions, WireOp,
};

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

/// C4: Calling `clear()`, `reset()`, `replace_with()`, or `adopt_replacement()` inside
/// `Database::read_scoped()` must fail immediately with `ErrorCode::ReadOnly` instead of
/// permanently self-deadlocking in `DbLifecycle::with_exclusive_replace`.
#[test]
fn c4_exclusive_lifecycle_ops_inside_read_scoped_fail_fast_without_deadlocking() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        Database::open(
            dir.path(),
            OpenOptions {
                durability: DurabilityMode::Unsafe,
                build_policy: BuildPolicy::EagerInSchemaChange,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    db.set_schema(&item_schema()).unwrap();

    let (tx, rx) = mpsc::channel();
    let db_t = Arc::clone(&db);
    std::thread::spawn(move || {
        let res = db_t.read_scoped(|_v| {
            let e_clear = db_t.clear().expect_err("clear() inside read_scoped must fail");
            let e_reset = db_t.reset().expect_err("reset() inside read_scoped must fail");
            Ok((e_clear.code, e_reset.code))
        });
        let _ = tx.send(res);
    });

    let res = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("DEADLOCK: clear()/reset() inside read_scoped hung for >2s")
        .unwrap();
    assert_eq!(res.0, ErrorCode::ReadOnly);
    assert_eq!(res.1, ErrorCode::ReadOnly);
    db.close().unwrap();
}

/// C5: Calling write / maintenance / close operations inside `Database::read_scoped()` must fail
/// immediately with `ErrorCode::ReadOnly` — never mutate disk and never hang 5s in `close()`.
#[test]
fn c5_write_maintenance_and_close_inside_read_scoped_fail_fast_with_read_only() {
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

    let start = std::time::Instant::now();
    db.read_scoped(|_v| {
        let e_batch = db
            .execute_batch(&[WireOp::Create {
                type_name: "Item".into(),
                external_id: Some("bad".into()),
                fields: vec![("title".into(), CanonicalValue::String("should not commit".into()))],
            }])
            .expect_err("execute_batch inside read_scoped must fail");
        assert_eq!(e_batch.code, ErrorCode::ReadOnly, "execute_batch error: {e_batch:?}");

        let e_tx = db
            .transact_scoped(TransactOptions::default(), || Ok(()))
            .expect_err("transact_scoped inside read_scoped must fail");
        assert_eq!(e_tx.code, ErrorCode::ReadOnly, "transact_scoped error: {e_tx:?}");

        let e_rebuild = db.rebuild(None).expect_err("rebuild inside read_scoped must fail");
        assert_eq!(e_rebuild.code, ErrorCode::ReadOnly, "rebuild error: {e_rebuild:?}");

        let e_flush = db.flush().expect_err("flush inside read_scoped must fail");
        assert_eq!(e_flush.code, ErrorCode::ReadOnly, "flush error: {e_flush:?}");

        let e_cursor = db.reset_cursor("c1").expect_err("reset_cursor inside read_scoped must fail");
        assert_eq!(e_cursor.code, ErrorCode::ReadOnly, "reset_cursor error: {e_cursor:?}");

        let e_close = db.close().expect_err("close inside read_scoped must fail");
        assert_eq!(e_close.code, ErrorCode::ReadOnly, "close error: {e_close:?}");
        Ok(())
    })
    .unwrap();

    assert!(start.elapsed() < Duration::from_secs(2), "close() inside read_scoped hung instead of failing fast");
    // Handle must still be open and healthy, and no mutation committed!
    assert!(db.get_row("bad").unwrap().is_none(), "no write may have committed inside read_scoped");
    db.close().unwrap();
}

/// H4: `ReadView::read_seq()` inside a dirty `transact_scoped()` must return `reads_from_seq`
/// (the committed base snapshot sequence), NOT the uncommitted pending `commit_seq`.
#[test]
fn h4_read_view_read_seq_inside_dirty_transact_returns_committed_reads_from_seq() {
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
    db.execute_batch(&[WireOp::Create {
        type_name: "Item".into(),
        external_id: Some("i1".into()),
        fields: vec![("title".into(), CanonicalValue::String("one".into()))],
    }])
    .unwrap();

    let committed_head = db.last_commit().unwrap();
    assert!(committed_head > 0);

    db.transact_scoped(TransactOptions::default(), || {
        // Dirty the transaction (upgrades lazy Unit so `commit_seq == Some(committed_head + 1)`).
        db.execute_batch(&[WireOp::Create {
            type_name: "Item".into(),
            external_id: Some("i2".into()),
            fields: vec![("title".into(), CanonicalValue::String("two".into()))],
        }])?;
        let direct_last = db.last_commit()?;
        assert_eq!(direct_last, committed_head);

        let view_seq = db.read_scoped(|view| Ok(view.read_seq()))?;
        assert_eq!(
            view_seq, committed_head,
            "ReadView::read_seq() inside dirty transact must return reads_from_seq ({committed_head}), not uncommitted commit_seq ({view_seq})"
        );
        Ok(())
    })
    .unwrap();
    db.close().unwrap();
}

/// H7: Writing inside `transact_scoped(|| read_scoped(|_| execute_batch(...)))` must return
/// `ErrorCode::ReadOnly`, NOT the bogus `"cannot call Database methods re-entrantly inside a Rust beforeCommit hook"` error.
#[test]
fn h7_write_inside_nested_read_scoped_returns_read_only_not_before_commit_hook_error() {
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

    db.transact_scoped(TransactOptions::default(), || {
        db.read_scoped(|_v| {
            let err = db
                .execute_batch(&[WireOp::Create {
                    type_name: "Item".into(),
                    external_id: Some("nested".into()),
                    fields: vec![("title".into(), CanonicalValue::String("nope".into()))],
                }])
                .expect_err("write inside nested read_scoped must fail");
            assert_eq!(err.code, ErrorCode::ReadOnly, "expected ReadOnly, got {err:?}");
            assert!(
                !err.message.contains("beforeCommit"),
                "must not emit bogus beforeCommit hook message: {}",
                err.message
            );
            Ok(())
        })
    })
    .unwrap();
    db.close().unwrap();
}
