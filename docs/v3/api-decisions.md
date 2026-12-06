# elmdb v3 Consumer API Decisions

Decisions for every consumer-facing API where `elmdb` v2 (`feat/elmdb-v2` @ `99996373`) diverged from v1 (`main` @ `9aafb09b`), evaluated for v3 on `hardwood` (`spankyed/hardwood`, citing section names in `hardwood/docs/elmdb.md` and `hardwood/docs/design.md` and current door/kernel crates `hardwood/crates/hardwood/src/lib.rs`, `hardwood/crates/format/src/file.rs`, `hardwood/crates/kernel/src/commit.rs`, and `hardwood/crates/kernel/src/tree.rs`).

**Rule:** Prefer less churn in `apack` (`monorepo/packages` and `apack-state`) unless v2's shape is clearly better or `hardwood`'s architecture eliminates the underlying mechanism.

**Call-site census methodology:** Counts below were measured on `2026-12-04` across `apack`'s `monorepo/packages` (excluding `node_modules/`, `dist/`, `.temp/`) and `apack-state/{src,checks}` (`212` import lines across `105` files). Because `apack-sdk/src/ears/index.ts` re-exports `@elmdb/ears` (`export * from '@elmdb/ears'`), pack-facing primitives (`upsert`, `watch`, `query`, `write`) carry high churn while host-only wiring (`openDatabase`, `beforeCommit`, `transactWithoutHook`, `openReport`) is concentrated in `1–4` files.

---

## Summary Table

| # | Area | apack footprint | v3 decision | Origin |
|---|---|---|---|---|
| 1 | Schema format & evolution | `apack-host/src/database/schema.ts`, `open.ts` (`3` `declare` hits / `2` files) | Keep v2 `Schema` + add additive `admin.declare(partial)` | **v2 + additive `declare`** |
| 2 | Units, lazy writer & durability | `transact` everywhere; `transactWithoutHook` (`10` / `2` files); `database.begin()` (`0` prod, `3` / `1` test file) | Keep v2 callback `transact(fn, opts)` + lazy writer via upgradable tracked snapshot + hardwood `durable(seq)` | **v2 + snapshot upgrade + hardwood** |
| 3 | `upsert` | `36` hits / `17` files | Restore v1 merging `upsert(typeName, { id, ...fields })` with one unified signature on `EarsEngine` & `BatchWriter` | **v1** |
| 4 | Open report & unreadable/format codes | `openReport` (`2` / `2` files); `acknowledgeRestore` (`1` / `1` file); `UNREADABLE_CODES` (`open.ts`, `backup/index.ts`) | Property `database.openReport` (`{ restored? }`), drop `notBorneOut` & `acknowledgeRestore()`, pre-open v2 dir check + distinct `NOT_A_DATABASE`, `WRONG_FORMAT`, `CORRUPTED` | **Hybrid (hardwood-native)** |
| 5 | Engine & database options | `createEarsEngine` (`12` / `9` files); `openDatabase` (`15` / `9` files) | Keep v2 options + restore `warn` & `clock.monotonic?`; drop `freeze`, `callSites`/`admin.calls`, and all LMDB knobs; keep `feed_cap` database-wide (test-only cap override) | **v2 + `warn` + hardwood** |
| 6 | Row shape & field reads (`getRow`/`getAttr` vs `get`) | `getRow` (`39` / `23` files); `getAttr` (`8` / `6` files) | Keep v2 `get(id)` returning `{ id, typeName, trashed, fields }` + add single-field `getField(id, field)` | **v2 + `getField`** |
| 7 | Write surface (`write(id)` vs `patch`/`batch`) | `.write(` (`98` / `29` files) | Keep v2 `patch`/`unset`/`trash`/`restore`/`destroy`/`link`/`unlink` + `batch(b => ...)` + `upsert` | **v2 + `upsert`** |
| 8 | Query surface (`query(type)` vs `query.of(type)`) | `.query(` (`66` / `32` files); `pickOne` (`97` / `47` files) | Keep v2 `query.of` / `ofTypes` / `ids` / `allEntities` + `first(fields)` / `all(fields)` | **v2** |
| 9 | Relations (`findRelations` vs `getEdges`) | `findRelations` (`9` / `6` files) | Keep v2 `getEdges(id, opts)` + add optional `targetId` filter | **v2 + `targetId`** |
| 10 | Catalog & counts (`catalog`/`countEntities` vs `stats`) | `catalog()` (`1` / `1` file); `countEntities()` (`1` / `1` file) | Keep v2 `admin.stats().typeCounts` + `query.of(type).count()` | **v2** |
| 11 | Commit sequences (`lastCommit`/`nextSequence`) | `lastCommit` (`6` / `4` files); `nextSequence` (`1` / `1` file) | Drop `nextSequence()`, `pendingCommitSeq()` (across all surfaces), & provisional `CommitDelta.commitSeq`; add `engine.transactWithReceipt(fn, opts)` (`{ value, seq, durable }`), symbolic cursor targets (`'thisCommit'` / `'readsFrom'`), + restore O(1) `engine.lastCommit()` | **Receipt + symbolic cursor + v1 `lastCommit`** |
| 12 | `beforeCommit` & `pendingChanges` | `beforeCommit` (`2` / `2` files); `pendingChanges` (`2` / `2` files) | Keep v2 multi-hook `engine.beforeCommit(types, (delta) => ...)` (dropping provisional `CommitDelta.commitSeq`) and drop `pendingChanges()` | **v2 (no provisional `commitSeq`)** |
| 13 | Live watches & `caughtUp` | `engine.watch(` (`34` / `20` files); `caughtUp(` (`18` / `5` files); `watchesSettled` (`3` / `3` files) | Keep v2 `query.watch*` + restore synchronous closure `engine.watch(read, heard)` (on Stage 3 tracked reads), per-watch `caughtUp({ soon })`, and `watches.settledAsync()` | **v1 + v2 (hardwood Stage 3)** |
| 14 | Change feed & cursors | `changedSince` (`6` / `3` files); `checkpoint`/`setCheckpoint` (`4` / `3` files) | Restore `admin.changedSince` (on a same-commit `feed` tree with `feed_deleted_through`) + rename `checkpoint`/`setCheckpoint` to `admin.cursor(name)` / `admin.advanceCursor` / `admin.resetCursor(name)` (with symbolic `'thisCommit'`/`'readsFrom'` targets on `position` & `pass`), backed by hardwood feed cursors (`Tx::advance`, `Snap::cursor`, cursor delete) and `feed_cap`; no lease in `elmdb` | **v1 (hardwood cursors)** |
| 15 | Cross-process awareness | `onFoundElsewhere` (`1` / `1` file); `changedElsewhere` (`4` / `3` files) | Restore `admin.onFoundElsewhere` + `admin.changedElsewhere()` backed by hardwood's wake word + journal tailing | **v1 (hardwood wake)** |
| 16 | Live replacement, clear/reset & replace fence | `replaceWith` (`8` / `4` files); `clear()` (`3` / `3`); `reset()` (`4` / `4`); `replacedElsewhere` (`5` / `3`); `adoptReplacement` (`3` / `2`) | Restore all five on hardwood atomic root-swap commits (planted builds) + `meta["replacement_epoch"]` fence (`DATA_REPLACED`) | **v1 contract on hardwood commits** |

---

## Detailed Decisions

### 1. Schema Format and Additive Declaration

- **v1:** `EngineSchema` (`types: Record<string, RowRules>`, `relations: Record<string, RelationRules>`, `roles: string[]`, `ranks?: Record<string, RankDeclaration>`), applied via full `admin.setSchema(schema)` or additive `admin.declare(schema)`.
- **v2:** Canonical `Schema` (`types` with typed `FieldDefinition` + `ref`/`onDelete`, named `IndexDefinition` across `value`/`unique`/`order`/`text`/`trigram`/`vector`/`rank`, `relations` with `cardinality`/`endpoints`/`acyclic`/`weighted`/`key`), applied only via full-snapshot `admin.setSchema(schema)` (omitted types are archived) plus O(1) `renameType`, `renameField`, `renameRelation`, and `purgeArchived`.
- **Decision:** **Keep v2's `Schema` format, and add additive `admin.declare(partial: Schema): SchemaChange`.**
- **Exact `declare` semantics on existing declarations:**
  - **Omitted declarations:** Any type, relation, or index already stored in the database that is not named in `partial` is preserved untouched (never archived).
  - **Identical re-declaration:** Idempotent no-op.
  - **Compatible evolution of an existing type or relation:** Additive changes (adding optional fields, adding new indexes, adding relation endpoints, widening compatible constraints) evolve the existing definition in place using the same rules as `setSchema`, building newly added indexes according to `buildPolicy`.
  - **Incompatible re-declaration of an existing type or relation:** Changing an existing field's type, tightening an optional field to required without migration, changing a relation's cardinality/keys incompatibly, or conflicting index definitions with the same name is **refused atomically** with `EarsError('INVALID_SCHEMA')`, leaving the stored schema unchanged.
- **Reason:**
  - v2's schema language is strictly more expressive (typed fields, referential integrity, multi-field/unique/collated indexes, O(1) renames), and `apack`'s manifest-to-schema translation is already centralized in one file (`apack-host/src/database/schema.ts`'s `engineSchemaOf`).
  - `apack-host/src/database/open.ts` (`openDatabaseStore`) calls `declare` incrementally as packs register (`onRegistrationChanged`), so additive merging without archiving other packs' types is required.
  - `roles` can be represented as a typed string-list field with a value index (or a thin `apack-sdk` helper), and `shortCode` numbering is served by v2's transactional `nextCounter`/`getCounter`/`setCounter`.

### 2. Units, Lazy Writer Acquisition, and Durability

- **v1:** Exposed raw `EarsUnit` handles (`database.begin()` / `unit.commit(durable)` / `unit.abort()`) alongside `engine.transact(fn, { durable? })` and `engine.admin.transactWithoutHook(fn)`. Writer acquisition was lazy: `transact` opened a write unit only on the first write.
- **v2:** Removed `database.begin()`; `engine.transact(fn, { runBeforeCommit? })` owns native savepoint lifetimes synchronously and acquires the writer lock eagerly on entry. Durability is a database-wide open mode (`strict` / `grouped` / `unsafe`) plus `admin.sync()`.
- **Decision:** **Keep v2's callback `transact(fn, opts)` (do not restore raw `database.begin()`), make writer acquisition lazy with a tracked-read stale-read check on upgrade, keep `{ runBeforeCommit: false }`, and replace durability modes with hardwood's `{ seq, durable }` receipts plus `admin.durable(seq)` / `admin.waitDurable(seq)`.**
- **Stale-read rule for lazy writer upgrade:**
  - Hardwood's write transaction reads from the newest commit taken under the writer lock (`Tx::reads_from()`). Any reads performed inside `transact()` *before* the first mutation ran against an earlier snapshot `S`. Without a conflict check, if another process commits between the read and the first write, a step that read `X` and writes `f(X)` would silently overwrite that concurrent commit.
  - Because `elmdb`'s `transact()` runs a synchronous JS callback and learns of its first write partway through, it cannot enter hardwood's closure-based `db.write` at that point. Two designs can handle a write begun after a unit's reads have begun:
    - **(a) Upgrade at the first write (chosen for v3, decided in `spankyed/hardwood#202` (merged)):** A unit's reads run in a tracked read snapshot `S`, and its first write promotes that snapshot to a write transaction in `hardwood`'s door (built from `read_tracked` + `changes`, falling back to stamps once `(S, W]` is past what the journal holds, with a distinct conflict error and no kernel change; see [seam.md](seam.md) §4). No read-merge overlay is needed; the writer lock is held from the first write to the end of the unit.
    - **(b) Buffer writes and validate at commit inside an ordinary `db.write` (deferred):** The writer lock is held only for the commit itself, but every read inside the unit — index reads included — must merge the buffered writes over the snapshot (see [`docs/roadmap/javascript-boundary.md`](../roadmap/javascript-boundary.md)). Revisit if writer lock-hold time measured under v3 calls for it.
  - Under design (a):
    1. On entering `transact()`, `elmdb` opens a tracked read snapshot at sequence `S` without acquiring hardwood's writer lock. All reads prior to the first write execute in this tracked snapshot and accumulate their touched key ranges.
    2. If `transact()` returns without writing, the tracked snapshot closes; the writer lock was never taken and `commitSeq` does not advance.
    3. At the first mutation, `elmdb` upgrades the tracked snapshot to a write transaction. The door takes the writer lock and checks hardwood's *"tracked reads miss nothing"* property once: if nothing committed since `S` (`tx.reads_from() == S`, the common case), the check costs one integer comparison; if a commit landed since `S` and touched any range the snapshot read (or stamps report a change once `(S, W]` exceeds journal retention), the upgrade refuses as stale before anything is written (`EarsError('WRITE_CONFLICT')`). The upgrade refuses **only** when a commit since `S` changed a range the unit read (or stamps conservatively report one past journal retention), never on "anything committed since" — a coarse rule would refuse whenever any other process committed, which for `apack-state` (which stops on a failed commit) would stop the app on any CLI write or backup.
    4. **What the check covers (and does not cover):**
       - **Covered:** Every read made through the unit's tracked snapshot, including keys read as absent and ranges scanned (which tracked reads record as gaps).
       - **v3 no-escape-hatch requirement:** Every read through any handle on the same database inside `transact()` either binds to the active unit's tracked snapshot or is refused. Specifically: all synchronous reads on the active handle bind to the unit's tracked snapshot, while async reads (`queryAsync`, `checkAsync`), non-transactional admin operations (`stats`, `dump`, `backup`, `check`), and reads through a second `openDatabase()` handle on the same path in the same process are refused inside `transact()` (never binding a second handle to the first handle's snapshot, which would break handle isolation).
       - **Not covered:** Decisions made on data already in memory — a watch's last value, a mirror, a JS cache, or `apack-state`'s own state data. For `apack-state`, that is by design, since its in-memory states are the authority.
    5. **Whole-unit poisoning:** A refused upgrade poisons the entire unit, so every subsequent write and the commit itself refuse with `WRITE_CONFLICT` — nested code that catches the error cannot continue executing against a stale read.
    6. **Caller handling:** `WRITE_CONFLICT` reaches `apack-state` as a commit that failed and stops the system as any failed commit does (its in-memory states are already ahead of its rows, so it will not replay steps). The writer census and decision are recorded in [spankyed/apack-state#165](https://github.com/spankyed/apack-state/pull/165) (`apack-state/docs/deferred/step-replay-on-write-conflict.md`): the census found three live CLI writers in `monorepo` — `apack db exec`, `repl --write`, and `script` — which are owed a fix there to route through the running app. Stopping on `WRITE_CONFLICT` (with no retry and step replay deferred) is correct under that premise. Once v3's lazy writer lands, `apack-state/checks/write-conflict-check.mts` (15 cases covering snapshot-at-`transact()`-entry, absent keys, range scans, caught nested transacts, `run`/`failed`, `setup`/`run` on start, and `onExit` at stop) will run against `elmdb` v3 as well. Callers that are pure functions of rows — such as the SDK's projections, CLI commands, and backfills — may retry on `WRITE_CONFLICT`. `WRITE_CONFLICT` is **not** `DATA_REPLACED` (§16): both reach the caller as a failed commit, but `apack-host` adopts a replacement, and a replacement is not a stale read.
    7. **Drop `pendingCommitSeq()` (and provisional `CommitDelta.commitSeq`) in favor of `transactWithReceipt` + symbolic cursor placement:** Because a lazy `transact()` does not acquire the writer lock on entry, the eventual commit sequence is unknown until the first write upgrades the unit — and even after upgrade, if every write is subsequently rolled back via nested savepoints (or a later `beforeCommit` hook throws) and the empty commit is skipped (`Unit::abort`), the next commit by any process takes that sequence. Returning an in-unit provisional sequence invites callers to filter self-writes or call `admin.durable(seq)` against a sequence that another process can reuse, silently dropping a foreign change. Therefore **v3 removes `pendingCommitSeq()` from every public surface** (`EarsEngine`, `EarsDatabase`, `TypedEars`, and the native binding — replacing `watch.ts:431`'s active-unit guard with `database.inUnit()`, covering zero-write lazy `transact()` as required by `watch.spec.ts`, and migrating `engine.ts:756`'s observer sequence from `pendingCommitSeq()` to the native commit receipt) **and removes provisional `CommitDelta.commitSeq`** (§12):
       - **In-unit cursor placement** (`apack-sdk/src/runtime/projections.ts`'s `inWrite` hook, `chunk` `changed.done`, and chunk-0 full-pass start `pass`, which previously called `nextSequence()` inside a write) uses **symbolic cursor targets** on `admin.advanceCursor(name, value)` — `'thisCommit'` (resolved at unit commit finalization from `Tx::commit_seq()`) and `'readsFrom'` (resolved from `Tx::reads_from()`) on both `value.position` and `value.pass` (§14) — without ever exposing a provisional integer to JS.
       - **Post-commit exact sequences** (self-write filtering and `admin.durable(seq)`) use `engine.transactWithReceipt<T>(fn, opts?: { readonly runBeforeCommit?: boolean; readonly waitDurable?: boolean }): { readonly value: T; readonly seq: number | null; readonly durable: boolean }`, where:
       - `seq` is the exact committed `Seq` (or `null` when the unit wrote nothing or aborted an empty rolled-back write);
       - `waitDurable?: boolean` (default `false`) waits on `db.wait_durable(seq)` before returning when `true` (throwing if `Durability::Lost` is observed);
       - `durable: boolean` reports whether the commit is already durable at return (`true` when `seq === null`, when `waitDurable: true` succeeded, or when `db.durable(seq)` already answers `Durable`; `false` when `db.durable(seq)` answers `NotYet`).
- **Reason:**
  - `database.begin()` has **0 production call sites** across `monorepo` and `apack-state`; its only caller is the test wrapper `apack-state/checks/store-elmdb.mts`, which proxied `begin()` solely to count writer acquisitions and inject commit failures. Scoped `transact()` prevents leaked open transactions across JS/FFI exceptions.
  - Lazy writer acquisition is required by `apack-state` (`rows-check.mts`: *"a step that writes nothing never takes the writer"*). As measured on `feat/elmdb-v3` (`packages/ears/tests/apack-contract.spec.ts`), v2's eager writer lock blocks a zero-write `transact()` for the full duration of a concurrent writer (~604 ms against a 600 ms holder).
  - `{ runBeforeCommit: false }` replaces `transactWithoutHook` (`2` files in `apack`: `projections.ts` and its spec).
  - Hardwood's `commit -> { seq, durable }` and `db.durable(seq)` / `db.wait_durable(seq)` (`hardwood/docs/design.md`, *"Commit, durability and recovery — Durability"*) replace `strict`/`grouped` open modes and directly enable `apack-state`'s output gate (hold step output until `durable(seq)` answers `'durable'`; drop if `'lost'`). Optional `transact(fn, { waitDurable: true })` covers callers requiring durability before returning.

### 3. `upsert`

- **v1:** `engine.upsert(type, { id, ...fields })` creates the entity if absent or merges `fields` into the existing row if present, leaving omitted fields and fields passed as `undefined` untouched (`apack-host/src/app-state/index.ts`, `features/settings/be/store.ts`, `apack-state/checks/store-elmdb.mts`).
- **v2:** Removed `upsert`; callers must choose `create` (throws `ENTITY_ALREADY_EXISTS`) or `patch` (throws `ENTITY_NOT_FOUND`).
- **Decision:** **Restore v1's merging `upsert` with one unified signature across both `EarsEngine` and `BatchWriter`:**
  ```ts
  upsert(typeName: string, row: { readonly id: string } & Record<string, unknown>): BatchResult; // on EarsEngine
  upsert(typeName: string, row: { readonly id: string } & Record<string, unknown>): this;        // on BatchWriter
  ```
- **Exact semantics:**
  - `row.id` must be a non-empty external ID string (refused with `INVALID_ARGUMENT` otherwise).
  - If no entity exists with `row.id`, creates it as `typeName` with the defined fields in `row` (excluding `id`), enforcing required-field validation.
  - If an entity exists with `row.id` and matches `typeName`, merges all defined fields in `row` (excluding `id`) into the existing row, leaving omitted fields and keys with value `undefined` untouched.
  - **Cross-type ID collision:** If an entity already exists with `row.id` under a **different** `typeName`, refuse immediately with `EarsError('TYPE_MISMATCH')` (never silently re-typing or mutating another type's row).
- **Reason:** `36` call sites across `17` files in `apack` and `apack-state` rely on idempotent create-or-merge writes. Keeping one identical signature on `EarsEngine` and `BatchWriter` avoids split call shapes and eliminates racy read-then-branch boilerplate.

### 4. The Open Report and Unreadable / Incompatible Format Error Codes

- **v1:** `database.openReport` is a readable **object property** `{ restored: { sequence: number | null } | null; notBorneOut: boolean }`, paired with `database.acknowledgeRestore()`. Unreadable/format errors distinguish `NOT_A_DATABASE`, `WRONG_FORMAT`, and `CORRUPTED` (`apack-host/src/database/open.ts`, `backup/index.ts`).
- **v2:** `database.openReport()` is a **method** returning `{ status, durableTxnid, observedTxnid, validSlots }`. Only `CORRUPTED` exists in `ErrorCode`; `NOT_A_DATABASE` and `WRONG_FORMAT` were collapsed into `CORRUPTED`.
- **Decision:**
  1. **Expose `database.openReport` (and `engine.admin.openReport`) as a readable object property (v1 shape, not a method):** `{ readonly restored?: { readonly sequence: number | null } }` (storage-agnostic commit sequence; no LMDB `txnid`/`validSlots` fields).
  2. **Drop `notBorneOut` and `acknowledgeRestore()`.**
  3. **Restore distinct `NOT_A_DATABASE` and `WRONG_FORMAT` alongside `CORRUPTED` (`UNREADABLE_CODES`), with an explicit pre-open v2 directory guard in `elmdb`.**
- **How each unreadable/incompatible case is detected on hardwood:**
  - **v1/v2 LMDB directory opened by v3 (`WRONG_FORMAT`):** Hardwood's data file is named `data` (`hardwood/crates/hardwood/src/lib.rs`, `attach`), so calling `hardwood::Db::open` directly on a v1/v2 directory (which has `data.mdb` and no `data`) would silently initialize a brand-new empty hardwood database beside `data.mdb`, making the user's data appear lost! Therefore **`elmdb` itself must inspect the directory before calling hardwood**: if `data.mdb` exists and no hardwood `data` file exists, immediately refuse with `EarsError('WRONG_FORMAT')` without creating or mutating any file.
  - **Hardwood data-file header errors:** `hardwood/crates/format/src/file.rs` (`Header::from_bytes`) already distinguishes:
    - `Malformed::NotADataFile` → `EarsError('NOT_A_DATABASE')`
    - `Malformed::UnknownVersion(_)` → `EarsError('WRONG_FORMAT')`
    - `Malformed::Checksum` / `TooShort` / `PageSize` → `EarsError('CORRUPTED')`
    (Requires hardwood's door to propagate these distinct header errors; see *What v3 Asks of Hardwood's Door* below.)
  - **Mismatched data-file vs. journal database identity:** Hardwood refuses a data file whose 16-byte database ID disagrees with its journal (`hardwood/docs/design.md`, *"The kernel: file, pages and trees — Files"*). `elmdb` maps this unambiguously to **`EarsError('CORRUPTED')`** (one single code, already in `apack-host`'s `UNREADABLE_CODES`), rather than opening with a `notBorneOut` warning.
  - **Why `acknowledgeRestore()` is dropped:** Hardwood recovers automatically on open with no human acknowledgement gate (`hardwood/docs/design.md`, *"Principles"*, rule 8; `hardwood/docs/elmdb.md`, *"What elmdb needs"*). `openReport.restored` still lets `apack-host/src/database/open.ts` log when crash recovery rolled back an unsynced tail; removing the 3-line `acknowledgeRestore()` / `notBorneOut` branch in `open.ts` deletes an entire LMDB sidecar state machine.

### 5. Engine and Database Options (Removed Options)

- **v1 `CreateEarsEngineOptions` (`EARSRuntimeDeps`):** `{ database, freeze?, warn?, callSites?, clock?, schedule? }` plus `admin.calls` tally.
- **v2 `CreateEarsEngineOptions`:** `{ database, clock?, onWatchError?, observer?, watchTurnSliceMs?, autoMaintain?, crossProcessWake? }`.
- **v1 `DatabaseOptions`:** `{ path, schema?, readOnly?, syncs?, syncEachCommit?, syncIdleMs?, syncIntervalMs?, mapSizeBytes? }`.
- **v2 `DatabaseOptions`:** `{ path, schema?, readOnly?, durability?, buildPolicy?, mapSizeBytes?, maxDbs?, maxReaders?, planCacheCapacity?, watchTurnSliceMs?, groupCommitIntervalMs? }`.
- **Decision:**
  - **On `CreateEarsEngineOptions`:** Keep v2's options, restore optional `warn` (`unindexedWalk` / `slowWatch`) and `clock.monotonic?`, and do NOT restore `freeze`, `callSites`, `schedule`, or `admin.calls`.
  - **On `DatabaseOptions`:** Remove every LMDB-specific and unsafe-mode knob (`mapSizeBytes`, `maxDbs`, `maxReaders`, `planCacheCapacity`, `durability`, `syncs`, `syncEachCommit`, `syncIdleMs`, `syncIntervalMs`, `groupCommitIntervalMs`), keeping `{ path, schema?, readOnly?, buildPolicy?, unsafeTestNoSync?, unsafeTestFeedCapSegments? }`.
- **Reason:**
  - `observer: EarsOperationObserver` already supersedes `admin.calls` and `callSites` (`apack-host/src/diagnostics/ears.ts` implements `EarsOperationObserver` directly).
  - Restoring optional `warn?: (message: string, warning: EarsWarning) => void` preserves `apack-host/src/database/open.ts`'s dev warnings for unindexed walks and slow watches at zero cost when omitted.
  - Accepting optional `clock.monotonic?(): number` alongside `now()` and `after()`/`setTimeout()` preserves monotonic watch timing under wall-clock jumps.
  - Removing all LMDB knobs honors `hardwood/docs/design.md` (*"Principles"*, rule 5: *"No option can corrupt"*). `unsafeTestNoSync` is an explicitly named test mode for ephemeral fixtures (requires door support; see below).
  - Journal retention (`feed_cap`) is NOT a per-open `DatabaseOptions` field (see §14).

### 6. Row Shape and Field Reads (`getRow` / `getAttr` vs `get`)

- **v1:** `getRow(id)` returned a flat object `{ id, entityType, createdAt, updatedAt, ...fields } | undefined`; `getAttr(id, field)` read one field.
- **v2:** `get(id)` returns `{ id, typeName, trashed, fields } | null`.
- **Decision:** **Keep v2's nested `{ id, typeName, trashed, fields }` shape and `get(id)`, and add single-field `getField(id, field): unknown | undefined` (replacing `getAttr`).**
- **Reason:** Separating `.fields` from system metadata (`id`, `typeName`, `trashed`) permanently eliminates reserved-field and `__proto__` collisions and simplifies `defineEars` typing. Adding `getField(id, field)` backed by Step 5's field-addressable row layout gives `settings.ts` and `app-state/index.ts` single-field reads without decoding the whole row.

### 7. Write Surface (`write(id)` Builder vs `patch` / `batch`)

- **v1:** Chainable `engine.write(id).set(k, v).setMany(obj).append(...).merge(...).delete(k).link(...).unlink(...).trash().restore().destroy()`.
- **v2:** Direct `engine.create` / `patch` / `unset` / `trash` / `restore` / `destroy` / `link` / `unlink` plus atomic `engine.batch((b) => ...)` compiling to a single zero-copy `EWB2` binary frame with intra-batch `BatchSlot` references.
- **Decision:** **Keep v2's write surface (plus `upsert` from §3). Do not restore the chainable `write(id)` builder.**
- **Reason:** v1's chainable `write(id)` hid per-call FFI crossings and atomicity boundaries; v2's `batch(b => ...)` makes single-crossing atomic batches explicit and supports create-and-link via `BatchSlot`. Although `.write(` has `98` hits across `29` files, all pack calls funnel through `@apackdev/sdk/ears` / `#generated/ears` and translate mechanically.

### 8. Query Surface (`query(type)` + `pickOne` vs `query.of(type)` + `first(fields)`)

- **v1:** Callable `engine.query('Note')` with `.withTrashed`, `.trashed`, and `.pickOne(fields)` / `.pickAll(fields)`.
- **v2:** `engine.query.of('Note', { includeTrashed? })`, `.ofTypes(...)`, `.ids(...)`, `.allEntities(...)`, `.first(fields)` / `.all(fields)` returning `ProjectedEntityRow<TResult, TKey>`.
- **Decision:** **Keep v2's `QueryRoot` and `QueryBuilder`.**
- **Reason:** Non-callable object methods avoid `Object.assign(fn, ...)` hacks (`apack-sdk/src/ears/index.ts`), unify trash inclusion into `{ includeTrashed }`, and provide strict zero-`any` TypeScript inference on projected field subsets.

### 9. Relations (`findRelations` vs `getEdges`)

- **v1:** `findRelations({ kind?, source?, target? })`, `getRelation(id)`, `updateRelation(id, patch)`, `removeRelation(id)`.
- **v2:** `getEdges(id, { relKind?, dir? })`.
- **Decision:** **Keep v2's `getEdges(id, opts)`, extended with optional `targetId?: string` in `GetEdgesOptions`.**
- **Reason:** Only `6` files call `findRelations`. Adding optional `targetId?: string` lets callers like `apack-state/checks/store-elmdb.mts` check a specific `(source, kind, target)` edge directly in one lookup without scanning all outgoing edges or inviting unfiltered full-graph scans.

### 10. Catalog and Entity Counts (`catalog()` / `countEntities()` vs `stats().typeCounts`)

- **v1:** `engine.catalog()` and `engine.admin.countEntities()`.
- **v2:** `engine.admin.stats().typeCounts` and `engine.query.of(type).count()`.
- **Decision:** **Keep v2's `admin.stats().typeCounts` and `query.of(type).count()`.**
- **Reason:** Only `2` call sites exist (`store-elmdb.mts` and `backup/index.ts`). On hardwood, `query.of(type).count()` reads subtree entry counts in O(log n) and is tracked by watches, while `admin.stats().typeCounts` serves `backup/index.ts` in one call.

### 11. Commit Sequences (`lastCommit` and `transactWithReceipt`)

- **v1:** `engine.lastCommit()` on `Ears` and `engine.admin.nextSequence()`.
- **v2:** `engine.admin.stats().commitSeq` and `engine.pendingCommitSeq()`.
- **Decision:** **Drop `nextSequence()`, `pendingCommitSeq()` (across `EarsEngine`, `EarsDatabase`, `TypedEars`, and the N-API binding), and provisional `CommitDelta.commitSeq` (§12); add `engine.transactWithReceipt(fn, opts)` for deterministic post-commit `{ value, seq, durable }` receipts, symbolic `'thisCommit'` / `'readsFrom'` cursor targets on `admin.advanceCursor` (§14), and restore `engine.lastCommit(): number` on `EarsEngine`, defined as the newest commit sequence published by any process.**
- **`Seq` representation (`number`):** Hardwood's `Seq` packs `(epoch << 32) | place` into an integer (`number` in JS, exact up to `2^53 - 1`), so `seq` is strictly monotonic but **not contiguous across sessions/epochs** (`seq + 1` holds only within a single session, never across reopen; callers must treat `Seq` as an opaque ordered token and never synthesize sequences like `1` or `prev + 1`).
- **Reason:** Under lazy writer acquisition, empty-write rollback skipping, and abortable `beforeCommit` hooks (§2 item 7), any sequence integer handed to JS inside a unit is provisional and unsafe for both self-write filtering and `admin.durable(seq)`. `nextSequence` has `1` call site (`apack-sdk/src/runtime/projections.ts`), which used it inside `inWrite` and `chunk` to advance cursors to the current commit; symbolic `position: 'thisCommit'` lets Rust bind `Tx::commit_seq()` atomically at write time while `transactWithReceipt` gives post-commit callers the exact committed `seq`. `lastCommit()` serves `4` files on `Ears` without `admin` (`apack-host/src/views/index.ts`, `apack-state/checks/store-elmdb.mts`) via an O(1) atomic load from hardwood's lock file without allocating a 15-field `DatabaseStats` object.

### 12. `beforeCommit` and `pendingChanges`

- **v1:** Single-slot `engine.admin.beforeCommit({ wants, run })` + `admin.pendingChanges()`.
- **v2:** Multi-hook `engine.beforeCommit(typeNames, (delta: CommitDelta) => ...): () => void`.
- **Decision:** **Keep v2's `engine.beforeCommit(typeNames, callback)` (dropping provisional `CommitDelta.commitSeq` so hooks never observe a rollback-reusable sequence; projection hooks advance cursors via symbolic `position: 'thisCommit'`) and drop `pendingChanges()`.**
- **Reason:** Only `2` call sites exist in `apack` (`projections.ts`, `settings-rule.ts`). Multi-hook composition with unsubscribe handles, Rust-side `TypeMask` filtering, and direct `CommitDelta` delivery are strictly better.

### 13. Live Watches (`engine.watch`, `caughtUp`, and `watchesSettled`)

- **v1:** `engine.watch(read, heard)` watches an arbitrary JS read closure (delivering `(value, commit)`), returning `{ stop(), caughtUp({ soon? }): Promise<void> }`; `admin.watchesSettled(): Promise<void>` waits for all watches.
- **v2:** `query.watch*` watches a single `QueryBuilder` pipeline without delivering `commit` or per-watch `caughtUp({ soon })`; `engine.watches` exposes synchronous `settled()`, `caughtUp(soon?)`, and `onSettled(cb)`.
- **Decision:** **Keep v2's `query.watch*` builders AND restore closure `engine.watch(read, heard, opts?)` (delivering `(value, commit)`), per-watch `handle.caughtUp({ soon? }): Promise<void>`, and `engine.watches.settledAsync(): Promise<void>`.**
- **Execution rules for `engine.watch(read, heard)`:**
  - `read()` runs **synchronously inside a single tracked hardwood snapshot** (so all reads inside `read()` observe one consistent commit sequence `commit` and record their exact touched key ranges in the kernel).
  - A `read()` closure that returns a Promise / thenable is **refused synchronously** with `EarsError('ASYNC_CALLBACK_FORBIDDEN')`, matching `transact()` and `beforeCommit()`.
  - `heard(value, commit)` is delivered asynchronously after commit with the snapshot's `commit` sequence.
- **Hardwood backing:** Backed directly by hardwood's Stage 3 tracked reads (`db.read_tracked`, `db.changes`, `changed_since`), already exposed on hardwood's door (`hardwood/crates/hardwood/src/lib.rs`).
- **Reason:** `apack-host/src/views/index.ts` and `20` files (`34` call sites) subscribe to multi-query JS view closures, and `apack-state` + `apack-host` (`18` call sites) depend on per-watch `caughtUp({ soon: true })` to hold step outputs until subscribed views show the commit. Tracked reads eliminate the per-operator `ReadSet` proof burden that prevented closure watches on LMDB.

### 14. Change Feed (`changedSince`), Projection Cursors, and History Retention

- **v1:** `admin.changedSince(types, position, limit)` returning `{ ids, sequences, destroyed, done, next, complete }`, plus transactional `admin.checkpoint(name)` / `admin.setCheckpoint(name, value)`.
- **v2:** Removed both (`commit_log` is internal to watch invalidation with a hardcoded 4,096-commit ring).
- **Decision:** **Restore `admin.changedSince(types, position, limit)` (backed by an `elmdb`-owned `feed` tree written in the same commit as the change it records, decided in `spankyed/hardwood#202` (merged)) and rename v1's projection `checkpoint(name)` / `setCheckpoint(name, value)` (`4` call sites across `3` files) to `admin.cursor(name)`, `admin.advanceCursor(name, value)`, and `admin.resetCursor(name)` (with explicit create/reset and direct `Tx::reads_from()` full-pass placement) — backed directly by hardwood's native feed cursors (`Tx::advance`, `Snap::cursor`, and stage-5 cursor delete) and bounded by hardwood's database-wide `feed_cap`, with no cursor lease in `elmdb`.**
- **Naming (`cursor` vs. hardwood `checkpoint`):** In hardwood, a **checkpoint** is the background journal-to-data-file flush (`hardwood/docs/design.md`, *"Commit, durability and recovery — Checkpointing"*). To avoid colliding with that term, `elmdb` v3 calls a projection's named change-feed position a **cursor** (`admin.cursor(name)` / `admin.advanceCursor(...)` / `admin.resetCursor(name)`) rather than `checkpoint(name)`.
- **Critical hardwood cursor protocol (preventing premature journal trim):**
  - Projection cursors **must NOT** be stored solely in an `elmdb`-owned `meta` tree: if hardwood does not know a projection's cursor, hardwood's background checkpointer will trim journal segments as soon as two checkpoints pass, causing `changedSince` to answer `complete: false` long before any retention cap is reached.
  - Instead:
    1. **Read before advance (no blind set):** `admin.cursor(name)` reads the cursor sequence from hardwood's **`Snap::cursor(name)`** (or `Tx::cursor(name)` inside an upgraded write; see [seam.md](seam.md) §4.1 Ask 4 / Ask 6) paired with its structured envelope (`version`, `pass`, in-commit continuation `key`). Inside `transact()`, this read executes in the unit's tracked snapshot, so the lazy-writer OCC check (§2) also catches a cursor moved before the first write.
    2. **CAS-checked advance, symbolic targets, same-unit read-back, & explicit reset:** `admin.advanceCursor(name, value)` requires `admin.cursor(name)` to have been read earlier in the same unit, binding `after` from that read and calling hardwood's **`Tx::advance(name, after, seq)`** inside the same write commit (so segment trimming holds back segments needed by `name`, up to `feed_cap`), writing the structured envelope alongside it in the same commit.
       - **Symbolic targets on `position` and `pass`:** `value.position` accepts either an explicit `{ sequence, key? }` (for mid-backlog chunked catch-up or full-pass walk progress), `'thisCommit'` (used by `projections.ts`'s `inWrite` hook and `chunk` `changed.done`), or `'readsFrom'` (single-unit full rebuilds). `value.pass` likewise accepts an explicit `number` (carried across chunks `1..K-1` of a multi-chunk rebuild) or symbolic `'readsFrom'` / `'thisCommit'` (used by chunk 0 of a multi-chunk rebuild; item 5).
       - **No provisional-sequence leak on same-unit read-back:** `'thisCommit'` targets are resolved from `Tx::commit_seq()` at unit commit finalization (never handed back to JS as an integer inside the uncommitted unit). Calling `admin.cursor(name)` again in the same uncommitted unit after advancing `name` to `'thisCommit'` is refused with `EarsError('INVALID_ARGUMENT')`.
       - Attempting to advance a cursor without reading it in the same unit is refused as a programmer error (`INVALID_ARGUMENT`); there is no blind set except an explicit initial create (`after: None` when absent) or `admin.resetCursor(name)` (backed by hardwood's stage-5 cursor delete).
    3. **Error handling for `Tx::advance` (`hardwood/crates/kernel/src/tree.rs`, `hardwood/crates/hardwood/src/lib.rs`):**
       - Both `tree::Error::CursorMoved` (another writer moved the cursor, or a recovery lost it) and `tree::Error::NotInHistory { seq }` (the target commit was lost by a recovery or has not been made yet) map to a single retryable code: **`EarsError('CURSOR_MOVED')`**. Neither indicates falling behind retained history, and neither triggers a rebuild: the remedy for both is to abandon the write, re-read the cursor, and retry in a fresh catch-up unit.
    4. **Same-commit `feed` tree, bounded scans, & `feed_deleted_through` pruning (`complete: false`):** Because hardwood's journal stores `(Seq, Ranges)` only (decided in `spankyed/hardwood#202` (merged)), `elmdb` records compact entity/relation delta entries in its own `feed` tree inside the same `Db::write` commit as the mutations (keyed by big-endian `Seq`).
       - **Bounded scan (`<= BE(S)`):** Inside a lazy `transact()` catch-up unit, `changedSince` **must** bound its `feed` scan to keys `<= BE(S)` (the unit's tracked snapshot sequence `S`, never open-ended `..`), so it does not track the tail gap past `S` and concurrent commits from other processes never falsely conflict with the unit's first derived write.
       - **`feed_deleted_through` watermark (exact, zero off-by-one) & `Db::write` safety:** `elmdb` persists `meta["feed_deleted_through"]` as the highest `Seq` **actually deleted** from `feed` (`0` when nothing has been pruned; set to the replacement commit's `Seq` on `replaceWith`/`clear`/`reset`, see §16). Because `Db::changes(P)` cannot run inside `Db::write` (double-borrows `Hold` and scans retained journal segments from disk), `changedSince` **never calls `db.changes(P)` inside `Db::write`**:
         - **Outside `Db::write` (RO reads and pre-upgrade lazy `transact()`):** returns `complete: false` iff `P < feed_deleted_through` (for `{ sequence: P }`) or `P <= feed_deleted_through` (for in-commit continuation `{ sequence: P, key }`), **or** `P < handle.known_retained_floor` and `db.changes(P)` answers `None` (updating `handle.known_trimmed_through = max(existing, P)` when `None`, and advancing `handle.known_retained_floor` when `Some` so hot calls avoid scanning the journal).
         - **Inside an already-upgraded `Db::write` (`beforeCommit` / `passChunk`):** checks `feed_deleted_through` (same exact `<` / `<=` inequality) **or** `P <= handle.known_trimmed_through` (populated on open, cross-process wake, pre-upgrade `changedSince`, and background maintenance — zero `Db::changes` calls inside `Db::write`). *(Future optimization: an O(1) `Snap::journal_floor()` / `Tx::journal_floor()` can be filed as a `hardwood` issue later to replace `Db::changes` probes completely without changing `hardwood`'s current plan.)*
       - **Two-part `feed` pruning (no hot-write overhead, no abandoned-cursor leak, no new hardwood ask):**
         1. **Active-cursor advancement (once at unit commit finalization):** Whenever any cursor was advanced or reset in a write unit and `cursors()` ([seam.md](seam.md) §4.1 Ask 4 / Ask 6) is non-empty, `elmdb` runs one prune pass at unit commit finalization (avoiding N cursor scans when N projections advance in `beforeCommit` and avoiding mid-unit deletion before later hooks read `changedSince`): compute `cursor_floor = min(cursors())`, locate the highest key `< BE(cursor_floor)` via a 1-key reverse `Tx` read ([seam.md](seam.md) §4.1 Ask 3), delete `< BE(cursor_floor)` via `Tx::delete_range` (preserving any in-commit continuation at `cursor_floor`), and set `meta["feed_deleted_through"] = max(existing, highest_deleted)` (no-op if no entry was deleted).
         2. **Abandoned-cursor & zero-cursor maintenance pruning (`Tx::maintains()`):** An uninstalled/disabled pack that leaves a stale cursor pins `min(cursors())` even after hardwood's `feed_cap` trims older journal segments; likewise, a database with zero registered cursors (or after `resetCursor` deletes the last cursor) has no `advanceCursor` calls. On open and during background maintenance (outside hot user writes), `elmdb` inspects the oldest `feed` key in a read snapshot and checks `db.changes(oldest_seq)` outside `Db::write`. Whenever `db.changes(oldest_seq)` is `None` (or, when `cursors()` is empty, an `elmdb`-owned `feed` size cap is exceeded — never evicting entries still retained by hardwood's `feed_cap` / `unsafeTestFeedCapSegments` for an active cursor), maintenance opens a short **`Tx::maintains()`** write (so it neither wakes `onFoundElsewhere` nor triggers spurious `WRITE_CONFLICT`s), re-reads the actual highest key in the unretained prefix via a 1-key reverse `Tx` read, deletes that prefix via `Tx::delete_range`, and raises `meta["feed_deleted_through"] = max(existing, highest_actually_deleted)` (TOCTOU-safe against concurrent `replaceWith` / `advanceCursor`). **Owed `apack`-side task:** call `admin.resetCursor(name)` during pack uninstall for orphaned pack cursors so uninstalled packs do not hold journal segments up to `feed_cap`.
    5. **Full-pass cursor placement (`'readsFrom'` for single-unit & multi-chunk rebuilds):**
       - **Single-unit full rebuild (no `pass`):** Place the cursor directly at `Tx::reads_from()` via `admin.advanceCursor(name, { position: 'readsFrom', version })`.
       - **Multi-chunk full rebuild (`projections.ts`'s `chunk` / `passChunk`):** At chunk 0 (start of pass), call `admin.advanceCursor(name, { position: START, pass: 'readsFrom', version })` (or `pass: 'thisCommit'`). While `pass` is present on the cursor envelope (chunks `0..K-1`), `elmdb` pins hardwood's native cursor (`Tx::advance`) at `pass` (`began`) rather than the walking `position` (`START -> changed.next`), keeping journal segments from `began` onward protected while walking primary rows across chunks. On the final chunk `K` (`changed.done`), clearing `pass` and setting `position: { sequence: began }` leaves hardwood's cursor cleanly at `began`, so every create, update, and destroy that landed during chunks `1..K` is replayed in incremental catch-up (`projections.spec.ts`).
    6. **One consumer per cursor name (closed — no lease in `elmdb`):**
       - **No cursor lease in `elmdb`:** Leases introduce wall-clock TTL/heartbeat failure modes (sleep/pause false expiry and crash zombies) into a crash-instant storage engine. Hardwood's `Tx::advance(name, after, seq)` CAS (`CURSOR_MOVED`) already guarantees crash-safe correctness even if two consumers race.
       - **Single-consumer ownership on the `apack` side:** Today `apack` has one production call site that installs projections (`createHostRuntime` in `apack-host/src/services/index.ts`, called by `openAppStore` in `monorepo/packages/server/src/runtime/index.ts`), and `_installProjections` in `apack-sdk/src/runtime/projections.ts` already enforces an in-process duplicate-install guard. Because the single-instance lock covers the server process only, nothing currently enforces that no other production code path installs projections; **owed `apack`-side rule:** add a spec or `check:specifiers`-style guard that fails if production code outside `createHostRuntime` installs projections.
       - **SDK catch-up retry and `OwnUnits`:** Today `pass()` in `apack-sdk/src/runtime/projections.ts` catches any non-`CLOSED` error, logs it, breaks out of that projection's loop, and tries again on the next catch-up trigger. Under v3, `pass()` retries `CURSOR_MOVED` and `WRITE_CONFLICT` at once, a bounded number of times and without logging an error, in a fresh unit that re-reads the cursor; every other error keeps today's behaviour. `OwnUnits` remains strictly an in-memory optimization, never a durability requirement.
- **How `feed_cap` works (and why there is no per-open `journalRetentionBytes`):**
  - Hardwood's journal retention cap is `feed_cap`, measured in **journal segments** (default `64` segments, `FEED_CAP` in `hardwood/crates/kernel/src/commit.rs`), not bytes.
  - Because trimming is performed by whichever process runs a checkpoint using its own `feed_cap`, a per-open `DatabaseOptions` knob would let two processes open the same database with different caps and trim to conflicting points.
  - Therefore `feed_cap` is a **single database-wide constant** (`64` segments by default) in production, paired with a **test-only open option** (`DatabaseOptions.unsafeTestFeedCapSegments`, exposing `Hold::set_feed_cap(segments)` only for tests, never on the production `admin` surface) so `complete: false` can be verified without writing 64 full segments or inventing a test-only `compactChangeHistory` admin API.

### 15. Cross-Process Awareness (`onFoundElsewhere` and `changedElsewhere`)

- **v1:** `admin.onFoundElsewhere(listener): () => void` (fires on external commits even with 0 watches) and `admin.changedElsewhere(): boolean` (refreshes active watches and reports whether another process actually committed).
- **v2:** `openEngine`'s `fs.watch` + poll wake only subscribes while `activeCount > 0`; `watches.catchUpCrossProcess()` returns `number[]` of dirtied watch IDs rather than a boolean for whether external commits occurred.
- **Decision:** **Restore `admin.onFoundElsewhere(listener): () => void` and `admin.changedElsewhere(): boolean`, backed by hardwood's lock-file wake word and journal tailing (`hardwood/docs/design.md`, *"Change detection — Wake"* and *"Other processes"*).**
- **Reason:** `apack-host/src/services/index.ts` must wake on external commits even when 0 live views are subscribed (to adopt stored settings, catch up projections, and emit `DATA_CHANGED_ELSEWHERE` only when another process actually committed). Hardwood's lock-file wake word eliminates `fs.watch` fragility and drives both `onFoundElsewhere` and watch refresh cleanly.

### 16. Live Replacement, Clear/Reset, and the Replace Fence

- **v1:** `admin.replaceWith(dir)` / `database.replaceWith(dir)`, `admin.clear()`, `database.reset()`, `admin.replacedElsewhere()`, `admin.adoptReplacement(epoch)`, and error code `DATA_REPLACED`.
- **v2:** Removed all five (kept only offline `dump`/`loadDump` into a brand-new directory).
- **Decision:** **Restore `replaceWith(dir)`, `admin.clear()`, `database.reset()`, `admin.replacedElsewhere()`, and `admin.adoptReplacement(epoch)`, using `ErrorCode::DataReplaced` (`DATA_REPLACED`) for the write fence — implemented in `elmdb` on top of hardwood's atomic root-swap commits.**
- **How v3 meets apack's replace fence on hardwood:**
  - In `hardwood/docs/design.md` (*"Commit, durability and recovery — Staging"*), a restore (`replaceWith`) or reset (`clear`/`reset`) is an ordinary atomic commit: replacement or empty subtrees are built aside in leased extents and linked via root swap in one journaled commit. Planted builds (`Db::load()` + `Tx::plant()`, `hardwood#183`, exercised in `hardwood#212`) are already shipped on `hardwood` `master` (`fe6321d`), though whole-database multi-tree `replaceWith` against `hardwood`'s 64-lease global limit is tracked as an open pre-stage-5 ask in [seam.md](seam.md) §4.2.
  - To preserve `apack-host/src/services/app-data.ts`'s write fence (refusing a stopping pack's last writes rather than letting them land on replaced data), `elmdb` adds an upper-layer fence needing no special replace mode in hardwood:
    1. `elmdb`'s `meta` tree stores a monotonic `replacement_epoch: u64` (initialized to `0`).
    2. `replaceWith(dir)`, `admin.clear()`, and `database.reset()` swap the primary & index roots, drop `feed`, set `meta["feed_deleted_through"] = replace_commit_seq` (so pre-replacement `changedSince` positions always receive `complete: false` even though hardwood's journal is not trimmed), **and increment `meta["replacement_epoch"]`** inside the same atomic hardwood commit. The performing handle updates its own cached `known_replacement_epoch` and refreshes its watches.
    3. Every other open handle still holds its older `known_replacement_epoch`. **Universally at `elmdb`'s single write-transaction open boundary** (covering every write entrypoint without exception — `transact` upgrade, `executeWireBatch`, `create`/`patch`/`unset`/`trash`/`restore`/`destroy`/`link`/`unlink`/`upsert`, `setSchema`, `declare`, `renameType`/`renameField`/`renameRelation`, `purgeArchived`, `setCounter`/`nextCounter`, `setEmbeddings`, `advanceCursor`, `resetCursor`), `elmdb` verifies `meta["replacement_epoch"] == handle.known_replacement_epoch` under the writer lock. Any mismatch aborts immediately with `EarsError('DATA_REPLACED')`. **Crucially, because a replacement commit's `drop_tree` + `plant` meets every range read by an in-flight unit, a unit that has read anything hits `hardwood`'s read-to-write upgrade refusal first:** whenever the door refuses an upgrade as stale, `elmdb` reads `meta["replacement_epoch"]` at head before returning — if it moved past `handle.known_replacement_epoch`, `elmdb` throws `EarsError('DATA_REPLACED')` instead of `WRITE_CONFLICT` so `apack-host` always adopts the replacement.
    4. `admin.replacedElsewhere()` reads `meta["replacement_epoch"]` and returns the new epoch when it differs from `handle.known_replacement_epoch`, or `undefined` otherwise.
    5. `admin.adoptReplacement(epoch)` verifies `meta["replacement_epoch"] === epoch` (returning `false` if another replacement landed while shutdown hooks ran), updates `handle.known_replacement_epoch = epoch`, refreshes active watches, and returns `true`.

---

## What v3 Asks of Hardwood's Door

The complete, authoritative inventory of `elmdb`'s asks of `hardwood`'s public door — separating what is decided in [spankyed/hardwood#202](https://github.com/spankyed/hardwood/pull/202) (merged on `master` `fe6321d`) from open pre-stage-5 asks — is maintained in **[seam.md](seam.md) §4** so both documents never drift. Nothing in `hardwood` is edited from the `elmdb` side.

---

## Contract Suite Alignment Status

[`packages/ears/tests/apack-contract.spec.ts`](../../packages/ears/tests/apack-contract.spec.ts) encodes the v3 consumer contract via single-feature `owed(...)` specs alongside active specs. Every `owed(...)` spec is promoted to `it(...)` as the corresponding v3 feature lands (never leaving dead `OwedToV3` guards):

### Promoted to active `it(...)` on `feat/elmdb-v3` (11 hardwood-independent v3 contracts; 22 active `it(...)` total)
1. **`openReport` property (§4):** `database.openReport` and `engine.admin.openReport` are readable object properties (`{ restored? }`) without dropped restore-ack gates.
2. **Additive `admin.declare(partial)` (§1):** Preserves omitted types/fields/indexes/relations and refuses incompatible re-declarations atomically with `INVALID_SCHEMA`.
3. **`transactWithReceipt` + provisional sequence removal (§2, §11, §12):** `transactWithReceipt` returns `{ value, seq, durable }` (`seq: null` on zero-write units); provisional `pendingCommitSeq()` is removed from `engine`, `database`, and `TypedEars`; provisional `CommitDelta.commitSeq` is omitted from `beforeCommit`.
4. **Merging `upsert` & `TYPE_MISMATCH` (§3):** `upsert(type, { id, ...fields })` creates when absent, merges when present (leaving omitted and `undefined` fields intact, preserving `BatchSlot` indices in batches), and refuses cross-type ID collisions with `TYPE_MISMATCH`.
5. **Single-field `getField(id, field)` (§6):** Reads a single field via `O(log F)` packed-row lookup without decoding sibling fields, distinguishing `null` (stored) from `undefined` (absent).
6. **`getEdges(id, { relKind, targetId })` (§9):** Filters edges by optional `targetId` in Rust.
7. **`O(1)` `engine.lastCommit()` (§11):** Reads the committed sequence directly without allocating full `DatabaseStats`.
8. **`engine.watches.settledAsync()` (§13):** Returns a `Promise<void>` that resolves once pending watch deliveries have settled.

### Remaining `owed(...)` in `apack-contract.spec.ts` (15 specs awaiting hardwood cutover / closure watch)
1. **`openReport.restored.sequence` (§4):** Populates `openReport.restored.sequence` after unsynced-tail recovery on hardwood.
2. **`WRONG_FORMAT` (§4):** Probes `hasKnownErrorCode({ code: 'WRONG_FORMAT' })` and verifies that a legacy v2 LMDB directory (`data.mdb`) is refused with `WRONG_FORMAT` without creating a hardwood `data` file beside it.
3. **Cursors, symbolic targets & `changedSince` `complete: false` (§14):** Uses `admin.cursor(name)` / `admin.advanceCursor(name, value)` / `admin.resetCursor(name)` (including symbolic `'thisCommit'` / `'readsFrom'` targets), and exercises `complete: false` via `DatabaseOptions.unsafeTestFeedCapSegments` writing past two ~1 MiB journal segments + checkpoint.
4. **Durability polling & lazy writer (§2):** `admin.durable(seq)` / `waitDurable(seq)` and zero-write lazy writer acquisition.
5. **Cross-process awareness & live replace fence (§15, §16):** `onFoundElsewhere` / `changedElsewhere`, `replaceWith` / `clear` / `reset`, `replacedElsewhere` / `adoptReplacement`, and `DATA_REPLACED` write fence.
6. **Closure-based `engine.watch(read, heard)` + `caughtUp` (§13):** Closure watch subscription delivering `(value, commit)` with per-watch `caughtUp({ soon })` (requires hardwood's `Db::read_tracked`, `Db::changes`, and `Snap::changed_since`).

### To be added when v3 cutover lands on `hardwood`
1. **Unsupported hardwood `Header` version (`WRONG_FORMAT`, §4):** Craft a real hardwood `data` header with an unsupported format version and verify `EarsError('WRONG_FORMAT')` (distinct from the v2 `data.mdb` guard).
2. **`Tx::reads_from()` full-pass cursor placement & `CURSOR_MOVED` (§14):** Verify full rebuild pass places the cursor at `Tx::reads_from()` directly and concurrent cursor advance refuses with `CURSOR_MOVED`.
3. **Lazy-writer stale-read `WRITE_CONFLICT` & snapshot confinement (§2):** Verify:
   - a unit that read a row another process then changed is refused with `WRITE_CONFLICT` at its first write;
   - a unit that read a key as absent, which another process then inserts, is refused with `WRITE_CONFLICT` at its first write;
   - a unit that scanned a range, into which another process then inserts a key, is refused with `WRITE_CONFLICT` at its first write;
   - a unit whose reads another process's commit did not touch commits normally;
   - after a refusal, a later write and the commit in the same unit also refuse (whole-unit poisoning);
   - reads around the active unit's snapshot inside `transact()` (`queryAsync`, `checkAsync`, `stats`/`dump`/`backup`, and a read through a second `openDatabase()` handle on the same path in the same process) are refused;
   - a replacement landing while a unit has read data surfaces `DATA_REPLACED` (not `WRITE_CONFLICT`) on upgrade refusal (§16).
