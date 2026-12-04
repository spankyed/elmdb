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
| `crates/elmdb-engine` (`commit.rs`) | `SystemDbs` (10 fixed sub-DBs: `meta`, `catalog`, `sequences`, `entities`, `blobs`, `ext_id`, `relations`, `adj`, `commit_log`, `counters`), `Engine::execute_batch`, `SavepointGuard`, `GroupCommitQueue`, `write_commit_summary` (4,096-entry JSON `commit_log`), `run_maintenance_write_opt`, `check_primary_integrity` | Serializes writers, batches `fdatasync`, publishes cross-process delta summaries for watches, tracks `commit_seq` / `maint_seq` / `schema_epoch` | **Simplified.** Named `hardwood` trees replace fixed sub-DBs; `Db::write` + `Tx::unit` replace `WriterLock` + `SavepointGuard`; `Db::durable` / `Db::wait_durable` replace `GroupCommitQueue` + `DurabilityMode`; `Db::changes` replaces `commit_log` for watch invalidation; `Tx::maintains()` replaces `maint_seq` filtering |
| `crates/elmdb-engine` (`row.rs`) | `PackedRow` with uncompressed `RowHeader` + `FieldDir` + per-field zstd (`FIELD_FLAG_ZSTD`), manual 4 KiB spill into `dbs.blobs` (`INLINE_BLOB_THRESHOLD = 4096`, `MAX_INLINE_ROW_BYTES = 16384`) | Keeps LMDB leaf pages from fragmenting on large fields and lets single-field reads skip sibling decompression | **Keep field-addressable `PackedRow` layout** above storage; evaluate replacing manual `dbs.blobs` spill with `hardwood` automatic overflow / `Db::stage` + `Tx::link` for values above inline threshold |
| `crates/elmdb-projections` (`value.rs`, `order.rs`, `text.rs`, `trigram.rs`, `rank.rs`, `registry.rs`) | Allocates `SubDbSlot` from `SubDbPool`; stores 1-byte table-tag prefixes inside each slot; `ValueIndexChunkCursor` + 256-entity `TAG_BUCKET` postings; `rank.rs` ZLG Push PageRank (`TAG_NODES`, `TAG_ORDER`, `TAG_DIRTY`); `registry.rs` watermark background builds + `BuildState` | Packs multiple logical tables per index into 1 pooled LMDB sub-DB to avoid `MDB_DBS_FULL` | **Simplified.** Each index owns named `hardwood` trees directly (no 128-slot pool, no `SubDbSlot` ping-pong recycling); `Db::load()` + `Tx::plant()` replaces chunked rebuild writes with atomic tree swap; `Tx::drop_tree()` replaces synchronous `truncate` + slot recycling |
| `crates/elmdb-vec` | HNSW graph + SQ8/SQ4/F16/F32 vectors + pending queue in 1 pooled `SubDbSlot`; ping-pong slot compaction (`compact_now`) | Works around LMDB sub-DB limits and lack of atomic tree replacement | **Simplified.** Compaction builds a fresh tree with `Db::load()` + `Tx::plant()` and retires the old tree via `Tx::drop_tree()` with `Tx::maintains()` |
| `crates/elmdb-query` | `QueryEngine`, `ExecCtx`, `StreamOp`, `QueryReadRecorder` (operator-level point/range/type/edge/topk dependency callbacks), `CsrCache` | Must manually record every read range inside every physical operator so watches stay sound | **Simplified.** `Db::read_tracked` replaces manual `QueryReadRecorder` instrumentation for soundness (including absent keys and gap scans); `Snap::count` / `Snap::count_in` / `Snap::rank` / `Snap::select` enable O(1) counts, offset seeks, and selectivity-based planning (#303) |
| `crates/elmdb-invalidation` | `InvalidationIndex` (3-tier point/range/type tables), `CommitRing` (lock-free catch-up), cross-process `commit_log` replay, `WatchScheduler` (sans-I/O debounce, turn-slice, backoff, `caughtUp`) | Rebuilds change-range invalidation above LMDB because LMDB provides no tracked reads or change ranges | **Split.** `InvalidationIndex` + `CommitRing` + `commit_log` replay are **deleted** and replaced by `Db::read_tracked` + `Db::changes(after)` + `Snap::changed_since` + `Ranges::maintains`. Sans-I/O `WatchScheduler` (debounce, adaptive delay, turn-slice, backoff, `caughtUp`) **stays** above the seam |
| `crates/elmdb` & `crates/elmdb-node` & `packages/ears` | `Database` facade, imperative `begin_txn` / `transact`, `queryAsync` / `checkAsync` worker pool, `backup` / `dump` / `load` / `compact`, N-API bindings, `@elmdb/ears` TypeScript facade | Exposes `Database` & `EarsEngine` contracts | **Updated for v3 API** per [api-decisions.md](api-decisions.md): lazy read-to-write `transact()`, `{ seq, durable }` receipts, `admin.cursor` / `admin.advanceCursor` / `admin.changedSince`, `admin.onFoundElsewhere` / `admin.changedElsewhere`, `replaceWith` / `adoptReplacement` (`DATA_REPLACED`), closure `engine.watch(read, heard)` |

---

## 2. Mapping `elmdb` Subsystems onto `hardwood` (`a1f0d697cf5a`)

Everything below is already present on `hardwood` `origin/master` at `a1f0d697cf5a`:

### 2.1 Named Trees & Catalog
- `hardwood` addresses trees by arbitrary `&[u8]` names (excluding a leading `0x00` byte, which is reserved for kernel metadata).
- `elmdb` drops `SubDbPool` (`MAX_POOLED_SLOTS = 128`) and maps primary tables and indexes directly to named trees:
  - Primary trees: `meta`, `catalog`, `sequences`, `entities`, `ext_id`, `relations`, `adj_out`, `adj_in`, `adj_by_kind`, `ref_in`, `type_list`, `counters`, `feed` (for `admin.changedSince` payloads if stored above the kernel).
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
- `Tx::advance(name, after, seq)` backs `admin.advanceCursor(...)`, returning `Error::CursorMoved` (`EarsError('CURSOR_MOVED')`) if another writer moved the cursor or recovery rolled it back, and `Error::NotInHistory` if `seq` is not in the active history.
- `elmdb` enforces structurally that a normal `advanceCursor` in a unit must have read that cursor earlier in the same unit (binding `after` automatically), with a separate explicit create/reset path (`after = None` or explicit reset) and direct exposure of `Tx::reads_from()` for full-pass rebuild cursor placement.

### 2.5 Query Acceleration Enabled by `hardwood` Primitives
- `Snap::count(tree)` and `Snap::count_in(tree, range)` give O(1) / O(log N) counts (sub-tree aggregate counts) without scanning keys or maintaining separate posting-header count totals.
  - Unblocks cost-based filter-vs-order pushdown for filtered Top-K queries (`openLowestTen`, tracked in #303).
- `Snap::rank(tree, key)` and `Snap::select(tree, n)` give O(log N) rank/offset queries on ordered value/rank trees.
- `Db::stage(len)` + `Staged::{fill, seal}` + `Tx::link` allow large blobs/embeddings to be written outside the writer lock and linked atomically at commit.
- `Db::load()` + `Loading::{put, seal}` + `Tx::plant` enable bulk index builds, compactions, and whole-database `replaceWith` / `load` without holding the writer lock during sorting or page construction.

### 2.6 Live Replacement & `DATA_REPLACED` Fence (§16)
- Instead of v1's directory-rename swap, `replaceWith` / `clear` / `reset` can build replacement trees off-lock via `Db::load()` and commit them in one atomic `Db::write` that drops old trees (`Tx::drop_tree`), plants the new trees (`Tx::plant`), and increments `meta["replacement_epoch"]`.
- Every open handle caches the `replacement_epoch` it opened (or last adopted) on; any handle observing a newer `replacement_epoch` reports `admin.replacedElsewhere() === true`, refuses writes with `DATA_REPLACED` (distinct from `WRITE_CONFLICT`), and resumes after `admin.adoptReplacement()`.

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

Each ask below states **what `elmdb` needs at the door** to implement [api-decisions.md](api-decisions.md) without regressing Step 5 performance, referencing what exists on `hardwood` `master` at `a1f0d697cf5a`.

### Ask 1 — Lazy Read-to-Write Unit Upgrade with Range-Precise Conflict Check (`api-decisions.md` §2)
- **What `a1f0d697cf5a` provides:** `Db::read_tracked(|snap| ...)` returns `(T, Seq, Ranges)` inside a closure, `Db::changes(after)` returns changed `Ranges` per commit since `after`, `Snap::changed_since` checks stamps when behind the journal, and `Db::write(|tx| ...)` takes the writer lock.
- **What `elmdb` needs:**
  1. A way for a scoped imperative unit (`transact(fn)`) — whose body re-enters across the Rust/N-API/JS boundary — to hold one tracked snapshot `S` across multiple reads (including reads of absent keys and range scans) **without** taking the writer lock, so a read-only unit never blocks on or acquires the writer.
  2. When that unit issues its first write, an atomic upgrade to the writer lock at head `W` that checks **only** whether any commit in `(S, W]` modified a range intersecting the unit's tracked read `Ranges` (including absent keys and scanned gaps, and handling the case where `(S, W]` exceeded journal retention via stamps). If no tracked range changed, the write proceeds under the writer lock; if any tracked range changed, the upgrade refuses with a distinct conflict error so `elmdb` throws `WRITE_CONFLICT` and poisons the unit.
  3. An explicit contract for what happens when a second `Db::open` handle on the same path exists in the same process during a `transact()` (matching §2 item 4's no-escape-hatch requirement on `elmdb`'s side).

### Ask 2 — Multi-Thread Concurrency & Cancellable `wait_for_commit` (`api-decisions.md` §2, §13, §15)
- **What `a1f0d697cf5a` provides:** `Db` is explicitly single-threaded (`!Send`, `Rc<RefCell<...>>`), and `Db::wait_for_commit(after)` blocks until a commit after `after` is published with no timeout or cancellation argument.
- **What `elmdb` needs:**
  1. Safe concurrent access from `elmdb`'s main thread plus worker threads (`queryAsync`, `checkAsync`, background HNSW/Rank/build maintenance, and cross-process watch wake) — either thread-safe handle cloning / `Send + Sync` reader handles, or documented semantics and reader-slot budgeting for opening multiple `Db` handles to the same path within one process.
  2. A cancellable or timed `wait_for_commit` (or an explicit wake/close hook) so `Database::close()` can terminate its cross-process wake thread promptly without leaking a permanently blocked OS thread.

### Ask 3 — Borrowing / Streaming Reads Without Per-Row `Vec<u8>` Cloning (Step 4 & Step 5 Performance)
- **What `a1f0d697cf5a` provides:** `Snap::get` and `Tx::get` allocate and return `Option<Vec<u8>>`; `Snap::scan` and `Tx::scan` allocate and return `Vec<(Vec<u8>, Vec<u8>)>`.
- **What `elmdb` needs:**
  1. A borrowing/visitor or cursor read path on `Snap` and `Tx` for point lookups (visiting `&[u8]` without cloning the full row when decoding a 40-byte header or a single field from `PackedRow`) and forward/reverse range scans (streaming `(&[u8], &[u8])` with early stop and seek-past-keyset without materializing a `Vec<Row>`).
  2. Preserves the Step 5 allocation wins (`field`: 2,700 B / 100 reads; `page_projected`: 17.5 MB / 100 reads; `graph/similarAdamicAdar`: ~30 µs; `pageByNumberNearEnd`: ~0.05 ms).

### Ask 4 — Cursor Lifecycle & Change-Feed Retention Semantics (`api-decisions.md` §14)
- **What `a1f0d697cf5a` provides:** `Snap::cursor(name) -> Option<Seq>`, `Tx::advance(name, after: Option<Seq>, seq: Seq)` (returning `Error::CursorMoved` or `Error::NotInHistory`), `Tx::reads_from() -> Seq`, `Tx::holds(seq) -> bool`, and `Db::changes(after) -> Option<Vec<(Seq, Ranges)>>`.
- **What `elmdb` needs:**
  1. Confirmation (or door support) for cursor reset / deletion when a caller explicitly resets a projection cursor (`admin.resetCursor(name)` / explicit create-or-reset path per §14) versus normal CAS advance (`after = Some(read_seq)`).
  2. Confirmation of whether `hardwood`'s journal retains only `(Seq, Ranges)` (in which case `elmdb` stores compact entity/relation delta records in an `elmdb`-owned `feed` tree pruned against `feed_cap` and `Snap::cursor`, using `Tx::reads_from()` + `Tx::advance` for crash-safe cursor CAS) or whether `hardwood` exposes an app-payload feed hook.

### Ask 5 — Read-Only Open, Storage Telemetry, Vacuum, and Hot Backup (`api-decisions.md` §10, §16)
- **What `a1f0d697cf5a` provides:** `Db::open(path)`, `Db::read_kept` (non-expiring snapshot suitable for backup reads), `Db::load()` + `Tx::plant()` (atomic tree replacement), and `Db::checkpoint_failed()`.
- **What `elmdb` needs:**
  1. **Read-only open mode** (`open({ readOnly: true })`) that never creates files, never writes recovery/lock state on read-only mounts, and refuses writes cleanly (`read_only_mount.rs`).
  2. **Physical storage telemetry** for `admin.stats()` (data file size, live/free pages, journal length, active reader count) — or explicit agreement on any v2 LMDB-only stats fields to retire in v3.
  3. **On-demand space reclamation / vacuum trigger** (`admin.compact()`) once `hardwood`'s vacuum lands, and a documented **hot-backup contract** (either a door-level backup primitive or documented safe use of `Db::read_kept` for consistent snapshot export).

---

## 5. Summary of Cross-Repo Decisions Referenced

- **§2 (`WRITE_CONFLICT` census & caller contract):** Closed in [spankyed/apack-state#165](https://github.com/spankyed/apack-state/pull/165) (`apack-state/docs/deferred/step-replay-on-write-conflict.md` and `apack-state/checks/write-conflict-check.mts`).
- **§14 (projection cursor ownership):** Closed in [api-decisions.md](api-decisions.md) §14 (no lease in `elmdb`; `Tx::advance` CAS + same-unit read requirement + direct `Tx::reads_from()` + rename to `cursor(name)`; single-consumer enforcement and bounded silent retry in `apack-host`/`apack-sdk`).
- **Step 5 deferred performance items awaiting v3 on `hardwood`:**
  - `#303`: Cost-based filter-vs-order pushdown for filtered Top-K (`openLowestTen`), unblocked by `Snap::count` / `Snap::count_in`.
  - `#306`: Global L1 budget early stop and quantized `TAG_ORDER` cells for Push PageRank.
