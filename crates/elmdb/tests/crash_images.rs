//! Real on-disk LMDB write-reordering crash-image generator, periodic Grouped sync timer,
//! freelist backpressure ceiling, Strict bootstrap sealing, and decoupled `sync()` tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use elmdb::protocol::{FieldDefinition, FieldSpec, IndexDefinition, Schema, TypeDefinition};
use elmdb::{BuildPolicy, CanonicalValue, Database, DurabilityMode, EntityTarget, OpenOptions, WireOp};
use elmdb_lmdb::meta::read_active_meta_page;
use elmdb_storage::{
    BootId, FSYNC_FAILED_MARKER, SYNC_FILE_BYTES, SYNC_SIDECAR_NAME, SYNC_SLOT_BYTES, SyncSlot, read_best_sync_slot,
};

fn note_schema() -> Schema {
    let mut fields = BTreeMap::new();
    fields.insert("body".into(), FieldDefinition { kind: FieldSpec::String, optional: false, nullable: false });
    let mut indexes = BTreeMap::new();
    indexes.insert("by_body".into(), IndexDefinition::Text { fields: vec![("body".into(), 1)] });
    let mut types = BTreeMap::new();
    types.insert("Note".into(), TypeDefinition { fields, indexes, ..Default::default() });
    Schema { dollar_schema: None, types, relations: BTreeMap::new() }
}

fn incompressible_string(seed: u64, len: usize) -> String {
    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ seed.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push((b'a' + (x % 26) as u8) as char);
    }
    out
}

/// Rewrites the boot ID inside all valid slots of `synced.v2` so opening the copied directory
/// with the live host `platform_boot_id()` deterministically simulates an OS reboot!
fn rewrite_sidecar_boot_id(sidecar_bytes: &[u8], fake_old_boot: BootId) -> Vec<u8> {
    let (_, best, _) = read_best_sync_slot(sidecar_bytes);
    let slot = best.expect("sidecar must contain at least one valid slot");
    let mut rewritten = SyncSlot { boot_id: fake_old_boot, ..slot };
    let mut out = vec![0u8; SYNC_FILE_BYTES];
    let idx = (rewritten.seq % 2) as usize;
    out[idx * SYNC_SLOT_BYTES..(idx + 1) * SYNC_SLOT_BYTES].copy_from_slice(&rewritten.encode());
    rewritten.seq = rewritten.seq.saturating_add(1);
    let idx2 = (rewritten.seq % 2) as usize;
    out[idx2 * SYNC_SLOT_BYTES..(idx2 + 1) * SYNC_SLOT_BYTES].copy_from_slice(&rewritten.encode());
    out
}

fn verify_image_recovers_to_sealed_prefix(
    img_dir: &Path,
    data_bytes: &[u8],
    sidecar_bytes: &[u8],
    expected_rows: &BTreeMap<String, String>,
    label: &str,
) {
    fs::create_dir_all(img_dir).unwrap();
    fs::write(img_dir.join("data.mdb"), data_bytes).unwrap();
    fs::write(img_dir.join(SYNC_SIDECAR_NAME), sidecar_bytes).unwrap();

    let db = Database::open(
        img_dir,
        OpenOptions {
            durability: DurabilityMode::Grouped,
            build_policy: BuildPolicy::EagerInSchemaChange,
            group_commit_interval: Duration::ZERO,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("[{label}] failed to open crash image cleanly: {e}"));

    assert!(
        matches!(db.open_report().status.as_str(), "rebootRolledBack" | "rebootVerified"),
        "[{label}] unexpected open_report: {:?}",
        db.open_report()
    );
    let check = db.check(None).unwrap_or_else(|e| panic!("[{label}] check failed: {e}"));
    assert!(check.clean, "[{label}] check reported issues: {check:?}");

    for (id, expected_body) in expected_rows {
        let row = db
            .get_row_resolved(id)
            .unwrap_or_else(|e| panic!("[{label}] get_row({id}) failed: {e}"))
            .unwrap_or_else(|| panic!("[{label}] missing sealed row {id}"));
        assert_eq!(row.fields.get("body").and_then(|v| v.as_str()), Some(expected_body.as_str()), "[{label}] row {id}");
    }
    for i in 1..=6 {
        let unsynced_id = format!("unsynced-{i}");
        assert!(
            db.get_row_resolved(&unsynced_id).unwrap().is_none(),
            "[{label}] unsynced row {unsynced_id} must not survive rollback"
        );
    }

    // Verify post-rollback database accepts new commits and reopens cleanly!
    db.execute_batch(&[WireOp::Create {
        type_name: "Note".into(),
        external_id: Some("post-rollback".into()),
        fields: vec![("body".into(), CanonicalValue::String("recovered-ok".into()))],
    }])
    .unwrap();
    db.sync().unwrap();
    db.close().unwrap();

    let db2 = Database::open(
        img_dir,
        OpenOptions { durability: DurabilityMode::Strict, group_commit_interval: Duration::ZERO, ..Default::default() },
    )
    .unwrap();
    assert_eq!(db2.open_report().status, "clean", "[{label}] post-rollback reopen must be clean");
    assert!(db2.get_row_resolved("post-rollback").unwrap().is_some());
    assert!(db2.check(None).unwrap().clean);
    db2.close().unwrap();
}

#[test]
fn real_lmdb_crash_image_generator_recovers_every_write_reordering_to_consistent_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tmp.path().join("src");

    // 1. Open in Grouped mode with timer disabled so we control exact seal point D.
    let db = Database::open(
        &src_dir,
        OpenOptions {
            durability: DurabilityMode::Grouped,
            build_policy: BuildPolicy::EagerInSchemaChange,
            map_size: Some(2 * 1024 * 1024),
            group_commit_interval: Duration::ZERO,
            ..Default::default()
        },
    )
    .unwrap();
    db.set_schema(&note_schema()).unwrap();

    let mut expected_sealed = BTreeMap::new();
    for i in 0..12u64 {
        let id = format!("sealed-{i:02}");
        let body = format!("alpha{i} {}", incompressible_string(i + 1, 4096));
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some(id.clone()),
            fields: vec![("body".into(), CanonicalValue::String(body.clone()))],
        }])
        .unwrap();
        expected_sealed.insert(id, body);
    }
    db.sync().unwrap();

    // Snapshot exact sealed `data.mdb` and `synced.v2` at commit D (while pin is live!).
    let data_d = fs::read(src_dir.join("data.mdb")).unwrap();
    let sidecar_d_raw = fs::read(src_dir.join(SYNC_SIDECAR_NAME)).unwrap();
    let meta_d = read_active_meta_page(&src_dir.join("data.mdb")).unwrap();
    let page_size = meta_d.page_size as usize;

    // 2. Commit 4 unsynced commits D+1..D+4 (overwriting, deleting, and inserting while D is pinned).
    let mut snapshots_after_k = Vec::new();
    for k in 1..=4u64 {
        let ops = vec![
            WireOp::Patch {
                target: EntityTarget::ExternalId(format!("sealed-{:02}", k)),
                fields: vec![(
                    "body".into(),
                    CanonicalValue::String(format!("mutated-{k} {}", incompressible_string(100 + k, 4096))),
                )],
            },
            WireOp::Create {
                type_name: "Note".into(),
                external_id: Some(format!("unsynced-{k}")),
                fields: vec![(
                    "body".into(),
                    CanonicalValue::String(format!("tail-{k} {}", incompressible_string(200 + k, 8192))),
                )],
            },
        ];
        db.execute_batch(&ops).unwrap();
        snapshots_after_k.push(fs::read(src_dir.join("data.mdb")).unwrap());
    }
    // Close without leaking the handle; we already have exact snapshots before close's final sync.
    db.close().unwrap();

    // Synthesize a fake prior BootId in `synced.v2` so every image triggers post-reboot recovery!
    let host_boot = elmdb_lmdb::platform_boot_id();
    let mut old_boot = host_boot.0;
    old_boot[0] ^= 0xFF;
    let reboot_sidecar = rewrite_sidecar_boot_id(&sidecar_d_raw, BootId(old_boot));

    // 3. Test EVERY write-reordering image for each unsynced commit k = 1..=4:
    for (idx, data_k) in snapshots_after_k.iter().enumerate() {
        let k = idx + 1;

        // (a) Full unsynced image (both meta and data of D+k hit disk before reboot, sidecar still at D).
        verify_image_recovers_to_sealed_prefix(
            &tmp.path().join(format!("img_full_{k}")),
            data_k,
            &reboot_sidecar,
            &expected_sealed,
            &format!("full-unsynced-k{k}"),
        );

        // (b) Meta-before-data: meta pages 0 & 1 from D+k, data pages from D (tail zeroed/old)!
        let mut meta_before_data = data_d.clone();
        if data_k.len() > meta_before_data.len() {
            meta_before_data.resize(data_k.len(), 0);
        }
        meta_before_data[..page_size * 2].copy_from_slice(&data_k[..page_size * 2]);
        verify_image_recovers_to_sealed_prefix(
            &tmp.path().join(format!("img_meta_before_data_{k}")),
            &meta_before_data,
            &reboot_sidecar,
            &expected_sealed,
            &format!("meta-before-data-k{k}"),
        );

        // (c) Meta-before-data WITH truncated tail (main_root of D+k points PAST data_d EOF!).
        let mut meta_past_eof = data_d.clone();
        meta_past_eof[..page_size * 2].copy_from_slice(&data_k[..page_size * 2]);
        verify_image_recovers_to_sealed_prefix(
            &tmp.path().join(format!("img_meta_past_eof_{k}")),
            &meta_past_eof,
            &reboot_sidecar,
            &expected_sealed,
            &format!("meta-past-eof-k{k}"),
        );

        // (d) Data-before-meta: data pages from D+k persisted, meta pages still at D (durable pin protects D!).
        let mut data_before_meta = data_k.clone();
        data_before_meta[..page_size * 2].copy_from_slice(&data_d[..page_size * 2]);
        verify_image_recovers_to_sealed_prefix(
            &tmp.path().join(format!("img_data_before_meta_{k}")),
            &data_before_meta,
            &reboot_sidecar,
            &expected_sealed,
            &format!("data-before-meta-k{k}"),
        );

        // (e) Partial dirty data pages (every odd dirty page flushed) + meta from D+k.
        let mut partial_data_and_meta = data_d.clone();
        if data_k.len() > partial_data_and_meta.len() {
            partial_data_and_meta.resize(data_k.len(), 0);
        }
        partial_data_and_meta[..page_size * 2].copy_from_slice(&data_k[..page_size * 2]);
        let total_pages = data_k.len() / page_size;
        for pg in 2..total_pages {
            if pg % 2 == 1 {
                let start = pg * page_size;
                partial_data_and_meta[start..start + page_size].copy_from_slice(&data_k[start..start + page_size]);
            }
        }
        verify_image_recovers_to_sealed_prefix(
            &tmp.path().join(format!("img_partial_data_meta_{k}")),
            &partial_data_and_meta,
            &reboot_sidecar,
            &expected_sealed,
            &format!("partial-data-meta-k{k}"),
        );

        // (f) Torn newer meta page: corrupt meta slot 1 while keeping slot 0 (or corrupt slot 0 keeping slot 1).
        for torn_slot in [0usize, 1usize] {
            let mut torn_meta = data_k.clone();
            let off = torn_slot * page_size;
            for b in &mut torn_meta[off..off + 128] {
                *b ^= 0xA5;
            }
            verify_image_recovers_to_sealed_prefix(
                &tmp.path().join(format!("img_torn_meta_{k}_slot{torn_slot}")),
                &torn_meta,
                &reboot_sidecar,
                &expected_sealed,
                &format!("torn-meta-k{k}-slot{torn_slot}"),
            );
        }
    }

    // 4. Test `mm_mapsize` growth between seal D and crash (simulated by patching larger `mm_mapsize`
    //    on D+4's meta pages and extending file size beyond sealed map_size).
    {
        let mut grown_img = snapshots_after_k[3].clone();
        let bigger_map: u64 = 16 * 1024 * 1024;
        for slot in 0..2 {
            let off = slot * page_size + 16 + 16; // PAGE_HDR_SIZE(16) + mm_mapsize offset(16)
            grown_img[off..off + 8].copy_from_slice(&bigger_map.to_ne_bytes());
        }
        let img_dir = tmp.path().join("img_mapsize_grown");
        verify_image_recovers_to_sealed_prefix(
            &img_dir,
            &grown_img,
            &reboot_sidecar,
            &expected_sealed,
            "mapsize-grown-between-seal-and-crash",
        );
        let post_meta = read_active_meta_page(&img_dir.join("data.mdb")).unwrap();
        assert!(
            post_meta.map_size >= bigger_map,
            "rollback must preserve grown mm_mapsize (>= {bigger_map}), got {}",
            post_meta.map_size
        );
    }

    // 5. Same-boot `FSYNC_FAILED_MARKER`: even when `boot_id` matches host, presence of the
    //    fsync-failure marker MUST force rollback to sealed snapshot D instead of auto-sealing!
    {
        let img_dir = tmp.path().join("img_same_boot_fsync_failed");
        fs::create_dir_all(&img_dir).unwrap();
        fs::write(img_dir.join("data.mdb"), &snapshots_after_k[3]).unwrap();
        fs::write(img_dir.join(SYNC_SIDECAR_NAME), &sidecar_d_raw).unwrap();
        fs::write(img_dir.join(FSYNC_FAILED_MARKER), b"simulated fsync EIO\n").unwrap();

        // Read-only open while marker is present must fail closed with DurabilityFailed!
        let ro_err = Database::open(&img_dir, OpenOptions { read_only: true, ..Default::default() })
            .err()
            .expect("read-only open with fsync-failed marker must fail closed");
        assert_eq!(ro_err.code, elmdb::ErrorCode::DurabilityFailed);

        // Writable open automatically rolls back to sealed D and removes the marker!
        let db = Database::open(
            &img_dir,
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::ZERO,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(db.open_report().status, "rebootRolledBack");
        assert!(!img_dir.join(FSYNC_FAILED_MARKER).exists());
        assert!(db.get_row_resolved("unsynced-1").unwrap().is_none());
        assert!(db.get_row_resolved("sealed-00").unwrap().is_some());
        db.close().unwrap();
    }
}

#[test]
fn grouped_periodic_sync_timer_and_strict_bootstrap_and_decoupled_sync() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Strict mode bootstrap immediately seals `synced.v2` on disk before any user write.
    {
        let strict_dir = tmp.path().join("strict_bootstrap");
        let db = Database::open(&strict_dir, OpenOptions { durability: DurabilityMode::Strict, ..Default::default() })
            .unwrap();
        assert!(strict_dir.join(SYNC_SIDECAR_NAME).exists(), "Strict open must seal bootstrap commit");
        let bytes = fs::read(strict_dir.join(SYNC_SIDECAR_NAME)).unwrap();
        let (valid, best, _) = read_best_sync_slot(&bytes);
        assert!(valid >= 1);
        assert!(best.unwrap().sealed_meta.is_some(), "synced.v2 must store full SealedMeta");
        db.close().unwrap();
    }

    // 2. Periodic Grouped sync timer automatically seals unsynced commits without calling sync()/flush().
    {
        let timer_dir = tmp.path().join("grouped_timer");
        let db = Database::open(
            &timer_dir,
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::from_millis(30),
                ..Default::default()
            },
        )
        .unwrap();
        db.set_schema(&note_schema()).unwrap();
        let initial_durable = {
            let bytes = fs::read(timer_dir.join(SYNC_SIDECAR_NAME)).unwrap();
            read_best_sync_slot(&bytes).1.map_or(0, |s| s.txnid)
        };
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("auto-timer-1".into()),
            fields: vec![("body".into(), CanonicalValue::String("timer sealed".into()))],
        }])
        .unwrap();
        let target_txnid = db.stats().unwrap().txnid;
        assert!(target_txnid > initial_durable);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut sealed = false;
        while Instant::now() < deadline {
            if let Ok(bytes) = fs::read(timer_dir.join(SYNC_SIDECAR_NAME))
                && let (_, Some(slot), _) = read_best_sync_slot(&bytes)
                && slot.txnid >= target_txnid
            {
                sealed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(sealed, "Grouped periodic sync timer must seal unsynced commits automatically");
        db.close().unwrap();
    }

    // 3. `Database::sync()` is decoupled from deferred index builds and HNSW pending drain.
    {
        let decouple_dir = tmp.path().join("decoupled_sync");
        let db = Database::open(
            &decouple_dir,
            OpenOptions {
                durability: DurabilityMode::Grouped,
                build_policy: BuildPolicy::DeferredWatermark,
                group_commit_interval: Duration::ZERO,
                ..Default::default()
            },
        )
        .unwrap();
        let s1: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "Doc": {
                    "fields": { "body": { "type": "string" } },
                    "indexes": {}
                }
            }
        }))
        .unwrap();
        db.set_schema(&s1).unwrap();
        db.execute_batch(&[WireOp::Create {
            type_name: "Doc".into(),
            external_id: Some("d1".into()),
            fields: vec![("body".into(), CanonicalValue::String("hello world".into()))],
        }])
        .unwrap();

        // Add deferred text + vector index after data exists -> text index starts in Building state.
        let s2: Schema = serde_json::from_value(serde_json::json!({
            "types": {
                "Doc": {
                    "fields": { "body": { "type": "string" } },
                    "indexes": {
                        "txt": { "kind": "text", "fields": [["body", 1]] },
                        "emb": { "kind": "vector", "fields": ["body"], "dims": 4, "metric": "cosine" }
                    }
                }
            }
        }))
        .unwrap();
        db.set_schema(&s2).unwrap();
        db.set_embeddings("emb", "d1", &[vec![1.0, 0.0, 0.0, 0.0]]).unwrap();

        // `db.sync()` seals durability WITHOUT finishing the deferred build or draining HNSW!
        db.sync().unwrap();
        let statuses = db.index_status().unwrap();
        let txt = statuses.iter().find(|s| s.name == "txt").unwrap();
        let emb = statuses.iter().find(|s| s.name == "emb").unwrap();
        assert_eq!(txt.state, "building", "sync() must NOT drain deferred index builds");
        assert!(emb.pending_count.unwrap_or(0) > 0, "sync() must NOT drain HNSW pending queue");
        let bytes = fs::read(decouple_dir.join(SYNC_SIDECAR_NAME)).unwrap();
        let (_, best, _) = read_best_sync_slot(&bytes);
        assert_eq!(best.unwrap().txnid, db.stats().unwrap().txnid, "sync() must still seal durability");

        // `db.flush()` drains both and syncs cleanly!
        db.flush().unwrap();
        let statuses_after = db.index_status().unwrap();
        assert_eq!(statuses_after.iter().find(|s| s.name == "txt").unwrap().state, "ready");
        assert_eq!(statuses_after.iter().find(|s| s.name == "emb").unwrap().pending_count, Some(0));
        db.close().unwrap();
    }

    // 4. Real LMDB Grouped freelist backpressure auto-syncs when retained freelist reaches ceiling.
    {
        let bp_dir = tmp.path().join("freelist_bp");
        let db = Database::open(
            &bp_dir,
            OpenOptions {
                durability: DurabilityMode::Grouped,
                build_policy: BuildPolicy::EagerInSchemaChange,
                group_commit_interval: Duration::ZERO,
                freelist_backpressure_min_bytes: Some(64 * 1024),
                ..Default::default()
            },
        )
        .unwrap();
        db.set_schema(&note_schema()).unwrap();
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("big".into()),
            fields: vec![("body".into(), CanonicalValue::String(incompressible_string(1, 32 * 1024)))],
        }])
        .unwrap();
        db.sync().unwrap();
        let sealed_before = read_best_sync_slot(&fs::read(bp_dir.join(SYNC_SIDECAR_NAME)).unwrap()).1.unwrap().txnid;

        // Overwrite a 32 KiB value 8 times without calling sync() -> retained freelist exceeds ceiling -> auto-sync!
        for i in 2..=10u64 {
            db.execute_batch(&[WireOp::Patch {
                target: EntityTarget::ExternalId("big".into()),
                fields: vec![("body".into(), CanonicalValue::String(incompressible_string(i, 32 * 1024)))],
            }])
            .unwrap();
        }
        let sealed_after = read_best_sync_slot(&fs::read(bp_dir.join(SYNC_SIDECAR_NAME)).unwrap()).1.unwrap().txnid;
        assert!(
            sealed_after > sealed_before,
            "Grouped freelist backpressure must auto-sync and advance sealed txnid ({sealed_before} -> {sealed_after})"
        );
        db.close().unwrap();
    }
}

#[test]
fn stack1_review_regressions_storage_rollback_zeroed_meta_and_close_within_timeout() {
    use std::sync::{Arc, mpsc};

    use elmdb_wire::ErrorCode;

    let tmp = tempfile::tempdir().unwrap();

    // 1 & 2. Pre-open rollback MUST fail closed with `Corrupted` (never silently overwrite meta pages)
    //        on both storage rollback (`max(m0, m1) < durable.txnid`) and zeroed `data.mdb` (`(None, None)`).
    {
        let src = tmp.path().join("rollback_src");
        let db = Database::open(
            &src,
            OpenOptions {
                durability: DurabilityMode::Grouped,
                build_policy: BuildPolicy::EagerInSchemaChange,
                group_commit_interval: Duration::ZERO,
                ..Default::default()
            },
        )
        .unwrap();
        db.set_schema(&note_schema()).unwrap();
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("n1".into()),
            fields: vec![("body".into(), CanonicalValue::String("v1".into()))],
        }])
        .unwrap();
        db.sync().unwrap();
        let older_data = fs::read(src.join("data.mdb")).unwrap();

        for i in 2..=5 {
            db.execute_batch(&[WireOp::Create {
                type_name: "Note".into(),
                external_id: Some(format!("n{i}")),
                fields: vec![("body".into(), CanonicalValue::String(format!("v{i}")))],
            }])
            .unwrap();
        }
        db.sync().unwrap();
        let newer_sidecar = fs::read(src.join(SYNC_SIDECAR_NAME)).unwrap();
        db.close().unwrap();

        let prev_boot = BootId([0xEE; 16]);
        let rebooted_sidecar = rewrite_sidecar_boot_id(&newer_sidecar, prev_boot);

        // 1a. Storage rollback across reboot (`older_data` at lower txnid + `newer_sidecar` from prior boot):
        let rb_dir = tmp.path().join("storage_rollback");
        fs::create_dir_all(&rb_dir).unwrap();
        fs::write(rb_dir.join("data.mdb"), &older_data).unwrap();
        fs::write(rb_dir.join(SYNC_SIDECAR_NAME), &rebooted_sidecar).unwrap();
        let err = Database::open(
            &rb_dir,
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::ZERO,
                ..Default::default()
            },
        )
        .err()
        .expect("storage rollback across reboot must fail closed");
        assert_eq!(err.code, ErrorCode::Corrupted, "expected Corrupted on storage rollback, got {err:?}");

        // 1b. Zeroed `data.mdb` (`(None, None)` meta pages) across reboot:
        let zero_dir = tmp.path().join("zeroed_data");
        fs::create_dir_all(&zero_dir).unwrap();
        fs::write(zero_dir.join("data.mdb"), vec![0u8; older_data.len()]).unwrap();
        fs::write(zero_dir.join(SYNC_SIDECAR_NAME), &rebooted_sidecar).unwrap();
        let err = Database::open(
            &zero_dir,
            OpenOptions {
                durability: DurabilityMode::Grouped,
                group_commit_interval: Duration::ZERO,
                ..Default::default()
            },
        )
        .err()
        .expect("zeroed data.mdb across reboot must fail closed");
        assert_eq!(err.code, ErrorCode::Corrupted, "expected Corrupted on zeroed data.mdb, got {err:?}");
    }

    // 3. `close_within(Some(timeout))` MUST honor `timeout` and NOT hang when `GroupedSyncWorker`
    //    is blocked inside `eng.sync()` waiting on an active write transaction!
    {
        let cw_dir = tmp.path().join("close_within_grouped");
        let db = Arc::new(
            Database::open(
                &cw_dir,
                OpenOptions {
                    durability: DurabilityMode::Grouped,
                    build_policy: BuildPolicy::EagerInSchemaChange,
                    group_commit_interval: Duration::from_millis(10),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        db.set_schema(&note_schema()).unwrap();
        // Leave an unsynced commit so the 10ms GroupedSyncWorker wakes up and enters `eng.sync()`.
        db.execute_batch(&[WireOp::Create {
            type_name: "Note".into(),
            external_id: Some("unsynced".into()),
            fields: vec![("body".into(), CanonicalValue::String("pending".into()))],
        }])
        .unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let db_writer = Arc::clone(&db);
        let writer = std::thread::spawn(move || {
            let _ = db_writer.transact(|_| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            });
        });

        entered_rx.recv().unwrap();
        // Give the 10ms GroupedSyncWorker time to wake up and block on `WriterLock` inside `eng.sync()`.
        std::thread::sleep(Duration::from_millis(35));

        let start = std::time::Instant::now();
        let err = db.close_within(Some(Duration::from_millis(60))).unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(
            err.code,
            ErrorCode::DurabilityFailed,
            "expected DurabilityFailed from close_within timeout, got {err:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "close_within hung past timeout: {elapsed:?}");

        release_tx.send(()).unwrap();
        writer.join().unwrap();
        // Subsequent `close()` replays the cached close outcome cleanly without hanging; drop releases handle.
        assert_eq!(db.close().unwrap_err().code, ErrorCode::DurabilityFailed);
        drop(db);
    }
}
