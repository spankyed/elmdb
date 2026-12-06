# elmdb v3 Storage Seam (Against `hardwood` `master` @ `a1f0d697cf5a`)

Step 6 architectural map of every place `elmdb`'s upper layers touch storage today (`feat/elmdb-v3`), what replaces each boundary on `hardwood`, what gets deleted, and what `elmdb` needs from `hardwood`'s public door to satisfy [api-decisions.md](api-decisions.md).

- **Pinned `hardwood` reference:** `spankyed/hardwood` `master` at commit `a1f0d697cf5a65a98872b3222d0536dce3580094` (`a1f0d697cf5a`, 2026-12-04).
- **Scope boundary:** This document specifies the seam on `elmdb`'s side and lists `elmdb`'s asks of `hardwood`'s door. It does **not** design `hardwood`'s internals or prescribe `hardwood`'s implementation.

---

## 1. Current `elmdb` Storage Surface Audit

Today's storage seam is split across seven workspace crates:

| Layer / Crate | Current Storage Touchpoints | Why It Exists on LMDB Today | Fate in v3 on `hardwood` |
| --- | --- | --- | --- |
| `crates/elmdb-storage` | `KvStore`, `KvRead`, `KvWrite`, `KvCursor`, `with_savepoint`, `DurabilityGate`, `GatedWriteTxn`, `DurabilityMode`, `synced.v2` sidecar, `SubDbPool` (128 fixed slots), 5-domain lock hierarchy (`MapGate`, `WriterLock`, `DbiPublishGate`, `SchemaEpochLock`, `MetaLock`), `Vfs`, `BootId` | Works around LMDB's fixed `max_dbs`, `MDB_MAP_FULL` remap lock, lack of group-commit durability status, and crash-recovery sealing | **Replaced.** `hardwood`'s door owns durability, recovery, space growth, named trees, and savepoints (`Tx::unit`). Only a thin `elmdb` adapter + test clock/simulation hook remains above the door |
| `crates/elmdb-lmdb` | `LmdbStore`, `LmdbRoTxn`, `LmdbRwTxn`, `LmdbCursor`, `MDB_NOTLS` / `MDB_NOSYNC`, `mdb_env_copy2`, freelist page counting | LMDB FFI wrapper and map-resize machinery | **Deleted** once v3 cuts over |
| `crates/elmdb-sim` | `SimKvStore`, `SimVfs`, `SimClock`, fault/failpoint injection | In-memory KV simulator for DST tests | Keep `SimClock`; evaluate whether `elmdb`'s upper-layer DST runs over `hardwood` directly or a thin seam trait mirroring `hardwood`'s door |
| `crates/elmdb-engine` (`commit.rs`) | `SystemDbs` (10 fixed sub-DBs: `meta`, `ext_id`, `entities`, `blobs`, `relations`, `rel_blobs`, `embeddings`, `sequences`, `commit_log`, `adj`; schema catalog and counters live inside `meta`), `Engine::execute_batch`, `SavepointGuard`, `GroupCommitQueue`, `write_commit_summary` (4,096-entry JSON `commit_log`), `run_maintenance_write_opt`, `check_primary_integrity` | Serializes writers, batches `fdatasync`, publishes cross-process delta summaries for watches, tracks `commit_seq` / `maint_seq` / `schema_epoch` | **Simplified.** Named `hardwood` trees replace fixed sub-DBs; `Db::write` + `Tx::unit` replace `WriterLock` + `SavepointGuard`; `Db::durable` / `Db::wait_durable` replace `GroupCommitQueue` + `DurabilityMode`; `Db::changes` replaces `commit_log` for watch invalidation; `Tx::maintains()` replaces `maint_seq` filtering |
| `crates/elmdb-engine` (`row.rs`) | `PackedRow` with uncompressed `RowHeader` + `FieldDir` + per-field zstd (`FIELD_FLAG_ZSTD`), manual 4 KiB spill into `dbs.blobs` (`INLINE_BLOB_THRESHOLD = 4096`, `MAX_INLINE_ROW_BYTES = 16384`) | Keeps LMDB leaf pages from fragmenting on large fields and lets single-field reads skip sibling decompression | **Keep field-addressable `PackedRow` layout** above storage; evaluate replacing manual `dbs.blobs` spill with `hardwood` automatic overflow / `Db::stage` + `Tx::link` for values above inline threshold |
| `crates/elmdb-projections` (`value.rs`, `order.rs`, `text.rs`, `trigram.rs`, `rank.rs`, `registry.rs`) | Allocates `SubDbSlot` from `SubDbPool`; stores 1-byte table-tag prefixes inside each slot; `ValueIndexChunkCursor` + 256-entity `TAG_BUCKET` postings; `rank.rs` ZLG Push PageRank (`TAG_NODES`, `TAG_ORDER`, `TAG_DIRTY`); `registry.rs` watermark background builds + `BuildState` | Packs multiple logical tables per index into 1 pooled LMDB sub-DB to avoid `MDB_DBS_FULL` | **Simplified.** Each index owns named `hardwood` trees directly (no 128-slot pool, no `SubDbSlot` ping-pong recycling); `Db::load()` + `Tx::plant()` replaces chunked rebuild writes with atomic tree swap; `Tx::drop_tree()` replaces synchronous `truncate` + slot recycling |
| `crates/elmdb-vec` | HNSW graph + SQ8/SQ4/F16/F32 vectors + pending queue in 1 pooled `SubDbSlot`; ping-pong slot compaction (`compact_now`) | Works around LMDB sub-DB limits and lack of atomic tree replacement | **Simplified.** Compaction builds a fresh tree with `Db::load()` + `Tx::plant()` and retires the old tree via `Tx::drop_tree()` with `Tx::maintains()` |
| `crates/elmdb-query` | `QueryEngine`, `ExecCtx`, `StreamOp`, `QueryReadRecorder` (operator-level point/range/type/edge/topk dependency callbacks), `CsrCache` | Must manually record every read range inside every physical operator so watches stay sound | **Simplified.** `Db::read_tracked` replaces manual `QueryReadRecorder` instrumentation for soundness (including absent keys and gap scans); `Snap::count` / `Snap::count_in` / `Snap::rank` / `Snap::select` enable O(1) counts, offset seeks, and selectivity-based planning (#303) |
| `crates/elmdb-invalidation` | `InvalidationIndex` (3-tier point/range/type tables), `CommitRing` (lock-free catch-up), cross-process `commit_log` replay, `WatchScheduler` (sans-I/O debounce, turn-slice, backoff, `caughtUp`) | Rebuilds change-range invalidation above LMDB because LMDB provides no tracked reads or change ranges | **Split.** `InvalidationIndex` + `CommitRing` + `commit_log` replay are **deleted** and replaced by `Db::read_tracked` + `Db::changes(after)` + `Snap::changed_since` + `Ranges::maintains`. Sans-I/O `WatchScheduler` (debounce, adaptive delay, turn-slice, backoff, `caughtUp`) **stays** above the seam |
| `crates/elmdb` & `crates/elmdb-node` & `packages/ears` | `Database` facade, imperative `begin_txn` / `transact`, `queryAsync` / `checkAsync` worker pool, `backup` / `dump` / `load` / `compact_vector_index`, N-API bindings, `@elmdb/ears` TypeScript facade | Exposes `Database` & `EarsEngine` contracts | **Updated for v3 API** per [api-decisions.md](api-decisions.md): lazy read-to-write `transact()`, `transactWithReceipt` `{ value, seq, durable }`, `admin.cursor` / `admin.advanceCursor` / `admin.resetCursor` / `admin.changedSince`, `admin.onFoundElsewhere` / `admin.changedElsewhere`, `replaceWith` / `replacedElsewhere` / `adoptReplacement(epoch)` (`DATA_REPLACED`), closure `engine.watch(read, heard)` |

---

## 2. Mapping `elmdb` Subsystems onto `hardwood` (`a1f0d697cf5a`)

Everything below is already present on `hardwood` `origin/master` at `a1f0d697cf5a`:

### 2.1 Named Trees & Catalog
- `hardwood` addresses trees by arbitrary `&[u8]` names (excluding a leading `0x00` byte, which is reserved for kernel metadata).
- `elmdb` drops `SubDbPool` (`MAX_POOLED_SLOTS = 128`) and maps primary tables and indexes directly to named trees:
  - Primary trees: `meta`, `catalog`, `sequences`, `entities`, `ext_id`, `relations`, `embeddings`, `adj_out`, `adj_in`, `adj_by_kind`, `ref_in`, `type_list`, `counters`, `feed` (for `admin.changedSince` delta payloads written in the same commit as the mutations, pruned against `min(cursors())` and a maintenance `Db::changes` / size safety cap tracked via `meta["feed_deleted_through"]`), plus `blobs` / `rel_blobs` until overflow/staging migration completes.
  - Per-index trees: `idx/<index_id>/<subtable>` (e.g., `main`, `buckets`, `order`, `postings`, `nodes`, `dirty`), identified by `Tx::made(tree)` / `Snap::made(tree)` so stale index handles or concurrent rebuilds are detected cleanly without a synthetic `schema_epoch` / slot-generation table.
  - Dropping or replacing an index uses `Tx::drop_tree` (incremental background reclamation) and `Db::load()` + `Tx::plant()` (atomic root swap).

### 2.2 Transactions, Savepoints, and Durability
- **Write transactions:** `Db::write(|tx| ...)` returns `(T, Commit { seq })`.
- **Nested savepoints:** `Tx::unit(|tx| ...)` replaces `SavepointGuard` / `with_savepoint` (nested `transact()` and `beforeCommit` hook rollback).
- **Durability outside the writer lock:** `Db::durable(seq) -> Durability` (`Durable` / `NotYet` / `Lost`) and `Db::wait_durable(seq) -> Durability` replace `DurabilityMode::{Strict, Grouped, Unsafe}`, `GroupCommitQueue`, and the `synced.v2` sidecar.
  - `Database` surfaces `{ seq, durable }` on commit, exposes `admin.durable(seq)` / `admin.waitDurable(seq)`, and supports `transact(fn, { waitDurable: true })` ([api-decisions.md](api-decisions.md) §2).
  - `Db::checkpoint_failed()` surfaces background checkpoint errors to health/diagnostics.

### 2.3 Tracked Reads, Live Watches, and Cross-Process Wake
- **Tracked reads:** `Db::read_tracked(|snap| ...)` returns `(T, Seq, Ranges)`, recording every key read (including absent keys) and every range scanned (including gaps).
  - Powers **both** v2's `query.watch*` AND v1's restored synchronous closure `engine.watch(read, heard)` ([api-decisions.md](api-decisions.md) §13) with zero manual `QueryReadRecorder` maintenance burden.
- **Invalidation:**
  - Normal catch-up: `Db::changes(after)` returns `Some(Vec<(Seq, Ranges)>)` for every commit published by any process after `after`. Watches check range intersection and skip commits marked `Ranges::maintains` (produced by `Tx::maintains()` on background HNSW/Rank/index folds).
  - Fallback when behind journal: when `Db::changes(after)` returns `None`, each watch checks `Snap::changed_since(tree, range, since)` against its tracked ranges (`hardwood/docs/design.md`, *"Tracked reads"*).
- **Cross-process wake:** `Db::committed()` provides O(1) `engine.lastCommit()`, and `Db::wait_for_commit(after)` powers `admin.onFoundElsewhere` and cross-process watch wakeups ([api-decisions.md](api-decisions.md) §11, §15).

### 2.4 Projection Cursors & Feed Catch-Up (§14)
- Per [api-decisions.md](api-decisions.md) §14, `elmdb` implements **no cursor lease**.
- `Snap::cursor(name)` backs `admin.cursor(name)` (renamed from `checkpoint(name)` to avoid colliding with `hardwood`'s journal checkpoint).
- `Tx::advance(name, after, seq)` backs `admin.advanceCursor(...)`, returning `Error::CursorMoved` (another writer moved the cursor or recovery rolled it back) or `Error::NotInHistory` (the target commit was lost by recovery or has not been made yet); both map to retryable `EarsError('CURSOR_MOVED')` per [api-decisions.md](api-decisions.md) §14.
- `elmdb` enforces structurally that a normal `advanceCursor` in a unit must have read that cursor earlier in the same unit (binding `after` automatically), supports symbolic `'thisCommit'` (resolved at commit finalization from `Tx::commit_seq()`) and `'readsFrom'` (resolved from `Tx::reads_from()`) on both `position` and multi-chunk `pass` envelopes (pinning `Tx::advance` to `pass` while active), and provides explicit initial-create and `admin.resetCursor(name)` paths.

### 2.5 Query Acceleration Enabled by `hardwood` Primitives
- `Snap::count(tree)` and `Snap::count_in(tree, range)` give O(1) / O(log N) counts (sub-tree aggregate counts) without scanning keys or maintaining separate posting-header count totals.
  - Unblocks cost-based filter-vs-order pushdown for filtered Top-K queries (`openLowestTen`, tracked in #303).
- `Snap::rank(tree, key)` and `Snap::select(tree, n)` give O(log N) rank/offset queries on ordered value/rank trees.
- `Db::stage(len)` + `Staged::{fill, seal}` + `Tx::link` allow large blobs/embeddings to be written outside the writer lock and linked atomically at commit.
- `Db::load()` + `Loading::{put, seal}` + `Tx::plant` enable bulk index builds, compactions, and whole-database `replaceWith` / `load` without holding the writer lock during sorting or page construction.

### 2.6 Live Replacement & `DATA_REPLACED` Fence (§16)
- Instead of v1's directory-rename swap, `replaceWith` / `clear` / `reset` builds replacement trees and commits them in one atomic `Db::write` that drops old trees (`Tx::drop_tree`, including `feed`), plants the new trees (`Tx::plant`), sets `meta["feed_deleted_through"] = replace_commit_seq` (so pre-replacement `changedSince` positions always receive `complete: false`), and increments `meta["replacement_epoch"]`.
- Every open handle caches the `replacement_epoch` it opened (or last adopted) on; any handle observing a newer `replacement_epoch` returns that new `epoch` token from `admin.replacedElsewhere()` (or `undefined` when current), refuses writes with `DATA_REPLACED` (distinct from `WRITE_CONFLICT`) universally at `elmdb`'s write-transaction open boundary, and resumes after `admin.adoptReplacement(epoch)` verifies `meta["replacement_epoch"] === epoch` (returning `false` if another replacement landed during shutdown hooks; [api-decisions.md](api-decisions.md) §16).
- **Ordering against read-to-write upgrade refusal:** Because a replacement commit's `drop_tree` + `plant` meets every range read by an in-flight unit, a unit that has read anything hits `hardwood`'s upgrade refusal *before* reaching `elmdb`'s write body. Whenever the door refuses an upgrade as stale, `elmdb` reads `meta["replacement_epoch"]` at head before surfacing the error — if it moved past `handle.known_replacement_epoch`, `elmdb` throws `EarsError('DATA_REPLACED')` instead of `WRITE_CONFLICT`, ensuring `apack-host` detects and adopts the replacement cleanly.

---

## 3. What Gets Deleted in v3

Once `elmdb` cuts over to `hardwood`, the following v2 LMDB-specific subsystems are removed cleanly (per `hardwood/docs/elmdb.md`, *"What gets deleted"*):

1. `crates/elmdb-lmdb` (all LMDB FFI, `MDB_NOTLS`, `MDB_MAP_FULL` auto-grow, freelist pressure caps).
2. `crates/elmdb-storage/src/durability.rs` (`DurabilityGate`, `synced.v2` dual-slot sidecar, `FSYNC_FAILED_MARKER`, `BootId` / crash-marker recovery).
3. `crates/elmdb-storage/src/slot.rs` (`SubDbPool`, `MAX_POOLED_SLOTS = 128`, slot recycling/quarantine).
4. `crates/elmdb-storage/src/locks.rs` (`MapGate`, `DbiPublishGate`, `GroupCommitQueue` fsync batching, and the 5-domain LMDB lock hierarchy).
5. `crates/elmdb-engine`'s `commit_log` sub-DB and `write_commit_summary` JSON serialization on every commit (saving a major slice of `small_write` CPU).
6. `crates/elmdb-invalidation`'s `InvalidationIndex`, `CommitRing`, `ReadSet`, and `elmdb-query`'s per-operator `QueryReadRecorder` callbacks (replaced by `hardwood`'s `Db::read_tracked`, `Db::changes`, and `Snap::changed_since`).
7. `crates/elmdb-engine`'s manual `dbs.blobs` 4 KiB spill table (once `hardwood`'s overflow/staging path is wired and benchmarked).

---

## 4. Asks of `hardwood`'s Door

This is the single canonical inventory of what `elmdb` needs at `hardwood`'s public door (referenced from [api-decisions.md](api-decisions.md)), split into what is decided in [spankyed/hardwood#202](https://github.com/spankyed/hardwood/pull/202) (open) (§4.1) and open pre-stage-5 asks (§4.2) identified from `api-decisions.md` and the write-path spike on `spike/hardwood-v3-write-path` (`bd044c4f`).

### 4.1 Decided in `spankyed/hardwood#202` (open)

Each item below records the `hardwood` session's decision in [spankyed/hardwood#202](https://github.com/spankyed/hardwood/pull/202) (open; *"What v3 asks of the door"*, in `hardwood/docs/plan.md`, Owed; all stage 5 unless noted).

#### Ask 1 — Lazy Read-to-Write Unit Upgrade with Range-Precise Conflict Check (`api-decisions.md` §2)
- **What `a1f0d697cf5a` provides:** `Db::read_tracked(|snap| ...)` returns `(T, Seq, Ranges)` inside a closure, `Db::changes(after)` returns changed `Ranges` per commit since `after`, `Snap::changed_since` checks stamps when behind the journal, and `Db::write(|tx| ...)` takes the writer lock.
- **What `elmdb` needs:**
  1. A way for a scoped imperative unit (`transact(fn)`) — whose body re-enters across the Rust/N-API/JS boundary — to hold one tracked snapshot `S` across multiple reads (including reads of absent keys and range scans) **without** taking the writer lock, so a read-only unit never blocks on or acquires the writer.
  2. When that unit issues its first write, an atomic upgrade to the writer lock at head `W` that checks **only** whether any commit in `(S, W]` modified a range intersecting the unit's tracked read `Ranges` (including absent keys and scanned gaps, and falling back to stamps once `(S, W]` is past what the journal holds). If no tracked range changed, the write proceeds under the writer lock; if any tracked range changed, the upgrade refuses with a distinct conflict error so `elmdb` throws `WRITE_CONFLICT` and poisons the unit.
- **Same-process second handle (already answered by `hardwood`, enforced by `elmdb`):** `hardwood/docs/design.md` (`Db::open`, and *"One environment per file per process"*) already specifies that a second open of the same directory in the same process is handed the same database. Because a second `openDatabase()` handle reaches the same `Db`, keeping reads inside `transact()` bound to the active unit's snapshot — or refusing reads through a second handle — is `elmdb`'s own responsibility under [api-decisions.md](api-decisions.md) §2 item 4 (not a `hardwood` ask).
- **Decided in `spankyed/hardwood#202` (open, stage 5):** The read that upgrades to a write is built in the door from `read_tracked` + `changes`, falling back to stamps once `(S, W]` is past what the journal holds, with a refusal error of its own (no kernel change). *(See §4.2 items 7, 10, & 11 for the owned N-API unit handle, `Tx::maintains()` / reopen epoch-start semantics, and the door's stamp-fallback behavior on absent/empty trees and `of_catalog()`.)*

#### Ask 2 — Multi-Thread Concurrency & Bounded `wait_for_commit` (`api-decisions.md` §2, §13, §15)
- **What `a1f0d697cf5a` provides:** `Db` is currently single-threaded (`!Send`, `Rc<RefCell<...>>`), and `Db::wait_for_commit(after)` blocks until a commit after `after` is published with no deadline.
- **What `elmdb` needs:**
  1. **Multi-thread access (already owed in `hardwood`):** `hardwood/docs/plan.md`'s decision row *"A door database is one thread's"* already names the code index's worker thread at stage 5 as what changes this. `elmdb`'s worker threads (`queryAsync`, `checkAsync`, background HNSW/Rank/build maintenance, and cross-process watch wake) are a second consumer of that same stage 5 change.
  2. **Bounded `wait_for_commit`:** A deadline on `wait_for_commit` so `Database::close()` can stop its cross-process wake thread promptly without leaking a permanently blocked OS thread.
- **Decided in `spankyed/hardwood#202` (open, stage 5):** `elmdb` v3 is recorded as a second consumer of *"A door database is one thread's"*. `wait_for_commit` gets a deadline; an immediate interrupt is declined because it would require a second wake mechanism.

#### Ask 3 — Closure/Visitor Reads Without Per-Row `Vec<u8>` Cloning (Step 4 & Step 5 Performance)
- **What `a1f0d697cf5a` provides:** `Snap::get` and `Tx::get` allocate and return `Option<Vec<u8>>`; `Snap::scan` and `Tx::scan` allocate and return `Vec<(Vec<u8>, Vec<u8>)>`.
- **What `elmdb` needs:**
  1. A closure/visitor read path on `Snap` and `Tx` that hands `&[u8]` (borrowed from `hardwood`'s page copy for the duration of the call, never outliving the call — fitting `hardwood/docs/plan.md`, Decisions, *"A read is answered from a page's bytes"*, and [spankyed/hardwood#192](https://github.com/spankyed/hardwood/pull/192)) for point lookups and forward/reverse range scans with early stop and a seek.
  2. Preserves the Step 5 allocation wins (`field`: 2,700 B / 100 reads; `page_projected`: 17.5 MB / 100 reads; `graph/similarAdamicAdar`: ~30 µs; `pageByNumberNearEnd`: ~0.05 ms; see PRs `#301`, `#302`, `#304`, `#305`).
- **Decided in `spankyed/hardwood#202` (open, stage 5):** Closure reads are in — the page copy is borrowed for the length of the call, with early stop and a seek. A borrow that outlives the call is declined (`spankyed/hardwood#192`). *(See §4.2 item 10 for closure reads on `Tx` in reverse with exact `Bound`s, break-key tracking, and spilled-value `&[u8]` delivery.)*

#### Ask 4 — Cursor Lifecycle & Change-Feed Retention Semantics (`api-decisions.md` §14)
- **What `a1f0d697cf5a` provides:** `Snap::cursor(name) -> Option<Seq>`, `Tx::advance(name, after: Option<Seq>, seq: Seq)` (returning `Error::CursorMoved` or `Error::NotInHistory`), `Tx::reads_from() -> Seq`, `Tx::holds(seq) -> bool`, and `Db::changes(after) -> Option<Vec<(Seq, Ranges)>>`.
- **What `elmdb` needs:**
  1. Explicit cursor deletion/reset support for `admin.resetCursor(name)` alongside normal CAS advance (`after = Some(read_seq)`).
  2. Clarity on journal payload scope so `elmdb` knows whether to store compact entity/relation delta records in its own `feed` tree.
- **Decided in `spankyed/hardwood#202` (open, stage 5):** Cursor delete is in. The journal keeps `(Seq, Ranges)` only, and a payload hook is declined; `elmdb` keeps its own `feed` tree written in the same commit as the change it records (pruned on `elmdb`'s side against `min(cursors())` and a background maintenance cap; see `api-decisions.md` §14).

#### Ask 5 — Read-Only Open, Storage Telemetry, Vacuum, and Hot Backup (`api-decisions.md` §5, §10, §16)
- **What `a1f0d697cf5a` provides:** `Db::open(path)`, `Db::read_kept` (non-expiring snapshot suitable for backup reads), `Db::load()` + `Tx::plant()` (atomic tree replacement), and `Db::checkpoint_failed()`.
- **What `elmdb` needs:**
  1. **Read-only open mode** (`open({ readOnly: true })`) that refuses writes cleanly, refuses when no database exists (`NO_DATABASE`), and works on both writable and unwritable/read-only mounts (`read_only_mount.rs`).
  2. **Physical storage telemetry** for `admin.stats()`.
  3. **On-demand space reclamation / vacuum trigger** (for future `Db::vacuum` wiring) and a documented **hot-backup contract**.
- **Decided in `spankyed/hardwood#202` (open, stage 5 unless noted):**
  - Read-only open: refused where there is no database (`NO_DATABASE`); on a writable directory it attaches, refuses writes, and writes only reader slots; on an unwritable directory it recovers into memory with no slot.
  - `stat` provides the numbers for `admin.stats()`: **file length, pages kept, free and waiting, journal length, and readers**.
  - `Db::vacuum` comes once [spankyed/hardwood#194](https://github.com/spankyed/hardwood/pull/194) lands.
  - Hot backup is `Db::read_kept` + export.

---

### 4.2 Open Pre-Stage-5 Asks (Not Yet Covered by `spankyed/hardwood#202`)

Items below are required by [api-decisions.md](api-decisions.md) or were empirically exposed by `spike/hardwood-v3-write-path` (`bd044c4f`) against `a1f0d697cf5a`, and are **not yet covered** by `hardwood#202`:

#### From `api-decisions.md` (not yet in `#202`)
1. **Open recovery report (`api-decisions.md` §4):** `Db::open` needs to report whether crash recovery rolled back an unsynced tail and the durable `Seq` recovered to, backing `database.openReport.restored`.
2. **Distinct header / unreadable errors (`api-decisions.md` §4):** Today `attach()` collapses `Header::from_bytes(...).ok()?` into `None` and falls through to `Hold::make`. Propagate `Malformed::NotADataFile` (`NOT_A_DATABASE`), `Malformed::UnknownVersion` (`WRONG_FORMAT`), and `Malformed::Checksum` / `TooShort` / `PageSize` / identity mismatch (`CORRUPTED`).
3. **Test-only `feed_cap` option (`api-decisions.md` §5, §14):** Expose `Hold::set_feed_cap(segments)` via a test-only open option (`unsafeTestFeedCapSegments`) so `changedSince` `complete: false` can be exercised without writing 64 full journal segments.
4. **Named test-only no-sync mode (`api-decisions.md` §5):** Expose an explicitly named test-only no-sync open option (`unsafeTestNoSync`) per `hardwood/docs/design.md` (*"Principles"*, rule 5).

#### From `spike/hardwood-v3-write-path` & adversarial audit (critical before stage 5)
5. **Multi-tree `replaceWith` restore shape vs. global 64-lease cap (`commit::Error::NoLease`):** `hardwood/docs/plan.md` notes that 40 small trees plus two of 141 MB need 66 leases (exceeding `LEASES = 64`), names the remedy (*a load inside a write takes its extents as a spill does, leasing none*), and asks what restore shape `apack` actually makes. **`elmdb` / `apack`'s restore shape:** a typical `apack` workspace database has **14 primary trees** (`meta`, `catalog`, `sequences`, `entities`, `ext_id`, `relations`, `embeddings`, `adj_out`, `adj_in`, `adj_by_kind`, `ref_in`, `type_list`, `counters`, `feed`, plus `blobs`/`rel_blobs` until migrated) plus **~15–45 index subtrees** across installed packs (value/unique/order/text/trigram/vector/rank — **~30–60 trees total**, growing further as more packs install), with the largest trees (`entities`, `blobs`/`rel_blobs`, `embeddings`, text postings, and HNSW/vector trees) reaching tens to low hundreds of MB on mature desktop workspaces. That sits right at/above `plan.md`'s 40-tree / 64-lease boundary, so `elmdb` needs `plan.md`'s in-write load remedy for atomic whole-DB `replaceWith`.
6. **Point-lookup `Snap::cursor(name)` + `Tx::cursor(name)` + `cursors()` (`api-decisions.md` §14):**
   - Today `Snap::cursor(name)` (`hardwood/crates/hardwood/src/lib.rs:522`) scans the **entire** `\0cursors` tree, recording `(b"\0cursors", ALL)` in `read_tracked` — so reading cursor `"proj_a"` falsely conflicts whenever unrelated cursor `"proj_b"` advances concurrently.
   - `Tx` has no `cursor(name)` at all (blocking §14's read-before-advance rule inside an already-upgraded write), and neither `Snap` nor `Tx` exposes `cursors()` (needed for `feed` pruning / `feed_deleted_through`, `replaceWith`, `clear`/`reset`, and `admin.stats()`, though `tree::Db::cursors` already exists).
7. **Owned / imperative unit handle (`commit`, `abort`, `savepoint`/`release`/`rollback`) for Ask 1 across N-API (`api-decisions.md` §2):** `elmdb-node`'s `transact(fn)` re-enters Rust per JS call (`get`, `executeWireBatch`, nested `transact`) without passing `&mut Tx`. A closure-only stage-5 read-to-write upgrade forces `unsafe` lifetime erasure across FFI. `elmdb` needs an owned `Unit` exposing imperative **`savepoint()` / `release()` / `rollback()`** (already in `hardwood-kernel`) AND explicit **`commit()` / `abort()`** — note that `elmdb`'s empty-write skip (avoiding a `Seq` bump when nested savepoints roll back every write, tracking a dirty counter on `elmdb`'s side) specifically depends on `Unit::abort()`!
8. **Public / matchable `hardwood::Error` variants:** `Error::Tree(tree::Error)` and `Error::Kernel(commit::Error)` wrap private un-re-exported types, preventing door-only callers from matching `Expired`, `NoLease`, `TooLarge`, `Fault::Full`, `TreeThere`, `OutOfOrder`, `Poisoned`, or `Unknown` without depending directly on `hardwood-kernel`.
9. **Values `> 1 MiB` inside an already-upgraded write (`commit::Error::TooLarge`):** `Tx::put` rejects values above `Record::MOST` (~1 MiB), `Db::stage` panics inside a write, and `elmdb` supports fields up to 64 MiB inside `transact()`. Confirm whether stage 5 auto-spills large `Tx::put` values outside the journal (`hardwood/docs/plan.md`) or `elmdb` should chunk via `Tx::put` + `Tx::append`.
10. **Small clean wins & Ask 1 / Ask 3 refinements:**
    - `Tx::commit_seq()` (thin wrapper over existing `tree::Db::making()`) so same-commit `feed` keying, symbolic `'thisCommit'` cursor placement (§14), and `replaceWith`'s `meta["feed_deleted_through"] = replace_commit_seq` (§16) do not rely on `tx.reads_from()?.next()` + internal epoch-start timing.
    - `Snap::trees()` / `Tx::trees()` (filtering `0x00` kernel trees) for `replaceWith`, `clear`/`reset`, and `check()` orphan detection.
    - **Ask 1 (`maintains()` & reopen commits):** Clarify that the read-to-write upgrade conflict check skips `Tx::maintains()` commits — including the empty `maintains` commits `hardwood#194` takes to give the tail back — and never treats a reopen epoch-start commit `(E+1, 1)` as a user conflict.
    - **Ask 3 (closure reads):** Confirm closure reads exist on **both `Snap` and `Tx`** (for RYOW inside `transact()`), run **both forward and in reverse with exact `Bound`s**, record the **exact break key** in `read_tracked`, and deliver `&[u8]` transparently for spilled/overflow values.
11. **Door upgrade stamp fallback on absent/empty trees and `Ranges::of_catalog()` (`hardwood#204` item 6):** Because `#202` puts the read-to-write upgrade's behind-the-journal stamp fallback **inside `hardwood`'s door**, `Snap::changed_since` unconditionally answering `true` for an absent or empty tree — and lacking a stamp check for `Ranges::of_catalog()` — turns into spurious `WRITE_CONFLICT`s that `elmdb` cannot prevent. Keep this as a door ask for Ask 1's stamp fallback (only the watch-side stamp fallback belongs to `elmdb`).

*(Note: Big-endian `Seq` key bytes via `Seq::epoch()`/`place()`, skipping empty writes via a savepoint-scoped dirty counter + `Unit::abort()` from item 7, and watch-side `Snap::changed_since` fallback are handled on `elmdb`'s side.)*

---

## 5. Summary of Cross-Repo Decisions Referenced

- **§2 (`WRITE_CONFLICT` census & caller contract):** Closed in [spankyed/apack-state#165](https://github.com/spankyed/apack-state/pull/165) (`apack-state/docs/deferred/step-replay-on-write-conflict.md` and `apack-state/checks/write-conflict-check.mts`).
- **§14 (projection cursor ownership):** Closed in [api-decisions.md](api-decisions.md) §14 (no lease in `elmdb`; `Tx::advance` CAS + same-unit read requirement + direct `Tx::reads_from()` + rename to `cursor(name)`; single-consumer enforcement and bounded silent retry in `apack-host`/`apack-sdk`).
- **Step 5 deferred performance items awaiting v3 on `hardwood`:**
  - `#303`: Cost-based filter-vs-order pushdown for filtered Top-K (`openLowestTen`), unblocked by `Snap::count` / `Snap::count_in`.
  - `#306`: Global L1 budget early stop and quantized `TAG_ORDER` cells for Push PageRank.
