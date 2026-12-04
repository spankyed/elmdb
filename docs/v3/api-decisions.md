# elmdb v3 Consumer API Decisions

Decisions for every consumer-facing API where `elmdb` v2 (`feat/elmdb-v2` @ `99996373`) diverged from v1 (`main` @ `9aafb09b`), evaluated for v3 on `hardwood` (`hardwood/docs/elmdb.md` and `hardwood/docs/design.md` in `spankyed/hardwood`).

**Rule:** Prefer less churn in `apack` (`monorepo/packages` and `apack-state`) unless v2's shape is clearly better or `hardwood`'s architecture eliminates the underlying mechanism.

**Call-site census methodology:** Counts below were measured on `2026-12-04` across `/Users/spankyed/Develop/Projects/apack/monorepo/packages` (excluding `node_modules/`, `dist/`, `.temp/`) and `/Users/spankyed/Develop/Projects/apack/apack-state/{src,checks}` (`212` import lines across `105` files). Because `apack-sdk/src/ears/index.ts` re-exports `@elmdb/ears` (`export * from '@elmdb/ears'`), pack-facing primitives (`upsert`, `watch`, `query`, `write`) carry high churn while host-only wiring (`openDatabase`, `beforeCommit`, `transactWithoutHook`, `openReport`) is concentrated in `1–4` files.

---

## Summary Table

| # | Area | apack footprint | v3 decision | Origin |
|---|---|---|---|---|
| 1 | Schema format & evolution | `apack-host/src/database/schema.ts`, `open.ts` (`3` `declare` hits / `2` files) | Keep v2 `Schema` + add additive `admin.declare(partial)` | **v2 + additive `declare`** |
| 2 | Units, lazy writer & durability | `transact` everywhere; `transactWithoutHook` (`10` / `2` files); `database.begin()` (`0` prod, `3` / `1` test file) | Keep v2 callback `transact(fn, opts)` + make writer acquisition lazy + hardwood `durable(seq)` | **v2 + lazy writer + hardwood** |
| 3 | `upsert` | `36` hits / `17` files | Restore v1 merging `upsert(type, { id, ...fields })` (also on `BatchWriter`) | **v1** |
| 4 | Open report & unreadable/format codes | `openReport` (`2` / `2` files); `acknowledgeRestore` (`1` / `1` file); `UNREADABLE_CODES` (`open.ts`, `backup/index.ts`) | Property `database.openReport` (`{ restored? }`), drop `notBorneOut` & `acknowledgeRestore()`, restore `NOT_A_DATABASE` & `WRONG_FORMAT` | **Hybrid (hardwood-native)** |
| 5 | Engine & database options | `createEarsEngine` (`12` / `9` files); `openDatabase` (`15` / `9` files) | Keep v2 options + restore `warn` & `clock.monotonic?`; drop `freeze`, `callSites`/`admin.calls`, and all LMDB knobs; add `journalRetentionBytes` | **v2 + `warn` + hardwood** |
| 6 | Row shape & field reads (`getRow`/`getAttr` vs `get`) | `getRow` (`39` / `23` files); `getAttr` (`8` / `6` files) | Keep v2 `get(id)` returning `{ id, typeName, trashed, fields }` + add single-field `getField(id, field)` | **v2 + `getField`** |
| 7 | Write surface (`write(id)` vs `patch`/`batch`) | `.write(` (`98` / `29` files) | Keep v2 `patch`/`unset`/`trash`/`restore`/`destroy`/`link`/`unlink` + `batch(b => ...)` + `upsert` | **v2 + `upsert`** |
| 8 | Query surface (`query(type)` vs `query.of(type)`) | `.query(` (`66` / `32` files); `pickOne` (`97` / `47` files) | Keep v2 `query.of` / `ofTypes` / `ids` / `allEntities` + `first(fields)` / `all(fields)` | **v2** |
| 9 | Relations (`findRelations` vs `getEdges`) | `findRelations` (`9` / `6` files) | Keep v2 `getEdges(id, opts)` + add optional `targetId` filter | **v2 + `targetId`** |
| 10 | Catalog & counts (`catalog`/`countEntities` vs `stats`) | `catalog()` (`1` / `1` file); `countEntities()` (`1` / `1` file) | Keep v2 `admin.stats().typeCounts` + `query.of(type).count()` | **v2** |
| 11 | Commit sequences (`lastCommit`/`nextSequence`) | `lastCommit` (`6` / `4` files); `nextSequence` (`1` / `1` file) | Keep v2 `pendingCommitSeq()` + restore O(1) `engine.lastCommit()` | **Hybrid** |
| 12 | `beforeCommit` & `pendingChanges` | `beforeCommit` (`2` / `2` files); `pendingChanges` (`2` / `2` files) | Keep v2 multi-hook `engine.beforeCommit(types, (delta) => ...)` | **v2** |
| 13 | Live watches & `caughtUp` | `engine.watch(` (`34` / `20` files); `caughtUp(` (`18` / `5` files); `watchesSettled` (`3` / `3` files) | Keep v2 `query.watch*` + restore closure `engine.watch(read, heard)` (on hardwood tracked reads), per-watch `caughtUp({ soon })`, and `watches.settledAsync()` | **v1 + v2 (hardwood tracked reads)** |
| 14 | Change feed & checkpoints | `changedSince` (`6` / `3` files); `checkpoint`/`setCheckpoint` (`4` / `3` files) | Restore `admin.changedSince` + `admin.checkpoint`/`setCheckpoint`, backed by hardwood's journal & `journalRetentionBytes` | **v1 (hardwood journal)** |
| 15 | Cross-process awareness | `onFoundElsewhere` (`1` / `1` file); `changedElsewhere` (`4` / `3` files) | Restore `admin.onFoundElsewhere` + `admin.changedElsewhere()` backed by hardwood's wake word + journal tailing | **v1 (hardwood wake)** |
| 16 | Live replacement, clear/reset & replace fence | `replaceWith` (`8` / `4` files); `clear()` (`3` / `3`); `reset()` (`4` / `4`); `replacedElsewhere` (`5` / `3`); `adoptReplacement` (`3` / `2`) | Restore all five on hardwood atomic root-swap commits + `meta["replacement_epoch"]` fence (`ErrorCode::DataReplaced` / `DATA_REPLACED`) | **v1 contract on hardwood commits** |

---

## Detailed Decisions

### 1. Schema Format and Additive Declaration

- **v1:** `EngineSchema` (`types: Record<string, RowRules>`, `relations: Record<string, RelationRules>`, `roles: string[]`, `ranks?: Record<string, RankDeclaration>`), applied via full `admin.setSchema(schema)` or additive `admin.declare(schema)` (which merges into the stored schema without removing types registered by other packs).
- **v2:** Canonical `Schema` (`types` with typed `FieldDefinition` + `ref`/`onDelete`, named `IndexDefinition` across `value`/`unique`/`order`/`text`/`trigram`/`vector`/`rank`, `relations` with `cardinality`/`endpoints`/`acyclic`/`weighted`/`key`), applied only via full-snapshot `admin.setSchema(schema)` (omitted types are archived) plus O(1) `renameType`, `renameField`, `renameRelation`, and `purgeArchived`.
- **Decision:** **Keep v2's `Schema` format, and add additive `admin.declare(partial: Schema): SchemaChange`.**
- **Reason:**
  - v2's schema language is strictly more expressive and eliminates runtime surprises (typed fields, referential integrity, multi-field/unique/collated indexes, O(1) schema renames).
  - In `apack`, schema translation is already centralized in a single adapter (`apack-host/src/database/schema.ts`'s `engineSchemaOf`), so adapting manifest compilation to v2's `Schema` is localized to `1` host module.
  - However, `apack-host/src/database/open.ts` (`openDatabaseStore`) calls `declare` incrementally as packs register (`onRegistrationChanged`). Without additive `declare`, registering pack A before pack B would archive pack B's existing types on disk. Keeping `admin.declare(partial)` merges incoming types/relations/indexes into the stored schema without archiving omitted declarations, while `admin.setSchema(full)` remains available for explicit full-schema transitions and archival.
  - Note on `roles` and `shortCode`: `roles` can be represented as a typed string-list field with a value index (or kept as a thin schema helper in `apack-sdk`), and `shortCode` numbering is already served by v2's transactional `nextCounter`/`getCounter`/`setCounter`.

### 2. Units, Lazy Writer Acquisition, and Durability

- **v1:** Exposed raw `EarsUnit` handles (`database.begin()` / `unit.commit(durable)` / `unit.abort()`) alongside `engine.transact(fn, { durable? })` and `engine.admin.transactWithoutHook(fn)`. Writer acquisition was lazy: `transact` opened a write unit only on the first write.
- **v2:** Removed `database.begin()`; `engine.transact(fn, { runBeforeCommit? })` owns native savepoint lifetimes synchronously and acquires the writer lock eagerly on entry. Durability is a database-wide open mode (`strict` / `grouped` / `unsafe`) plus `admin.sync()`.
- **Decision:** **Keep v2's callback `transact(fn, opts)` (do not restore raw `database.begin()`), make writer acquisition lazy on first write, keep `{ runBeforeCommit: false }`, and replace durability modes with hardwood's `{ commitSeq, durable(seq) }`.**
- **Reason:**
  - `database.begin()` has **0 production call sites** across `monorepo` and `apack-state`; its only caller is the test wrapper `apack-state/checks/store-elmdb.mts`, which proxied `begin()` solely to count writer acquisitions and inject commit failures. Keeping unit lifetimes scoped to callback `transact()` prevents leaked open write transactions across JS exceptions or FFI errors.
  - **Lazy writer acquisition is required:** `apack-state` wraps every state-machine step in `transact()`, including pure read/in-memory steps (`rows-check.mts:314`, *"a step that writes nothing never takes the writer"*). As verified empirically on `feat/elmdb-v3` (`packages/ears/tests/apack-contract.spec.ts`), eager writer acquisition blocks a zero-write `transact()` for the full duration of another process's write transaction (~604 ms against a 600 ms holder). In v3, `transact()` enters a unit scope without taking hardwood's writer lock until the first mutation (`create`/`upsert`/`patch`/`unset`/`link`/`unlink`/`destroy`/`setCounter`/`setCheckpoint`), and `EarsOperationObserver` reports whether a unit took the writer.
  - **`{ runBeforeCommit: false }` replaces `transactWithoutHook`:** only `2` files in `apack` call `transactWithoutHook` (`apack-sdk/src/runtime/projections.ts` and its spec). Keeping one `transact(fn, opts)` entrypoint is cleaner.
  - **Durability on hardwood:** Every committing write/unit returns or exposes `commitSeq`, and `engine.durable(seq): Promise<'durable' | 'lost'>` (or `admin.durable(seq)`) waits for hardwood's group-commit journal sync outside the write lock (`hardwood/docs/design.md`, `elmdb.md`). Optional `transact(fn, { waitDurable: true })` covers callers that want synchronous durability before returning. This directly enables `apack-state`'s output gate (hold step output until `durable(seq)` resolves `'durable'`; drop if `'lost'`) without forcing 10 ms strict fsync latency on every step.

### 3. `upsert`

- **v1:** `engine.upsert(type, { id, ...fields })` creates the entity if absent or merges `fields` into the existing row if present, leaving omitted fields and fields passed as `undefined` untouched (`apack-host/src/app-state/index.ts:103-104`, `features/settings/be/store.ts:115`, `apack-state/checks/store-elmdb.mts:101`).
- **v2:** Removed `upsert`; callers must choose `create` (throws `ENTITY_ALREADY_EXISTS`) or `patch` (throws `ENTITY_NOT_FOUND`).
- **Decision:** **Restore v1's merging `upsert(typeName, row)` on `EarsEngine` (and `BatchWriter.upsert(typeName, fields, externalId)`).**
- **Reason:**
  - `36` call sites across `17` files in `apack` and `apack-state` rely on idempotent create-or-merge writes.
  - Without `upsert`, every caller must open a `transact()`, call `get(id)`, strip `undefined` keys, and branch between `create` and `patch` — adding an extra read FFI crossing and subtle merge bugs.
  - Implementing `upsert` natively inside `elmdb-engine`'s write path (skipping `undefined` keys, validating required fields on create, merging into the existing row on update) is clean, atomic, participates in nested savepoints, and eliminates churn across 17 files.

### 4. The Open Report and Unreadable / Incompatible Format Error Codes

- **v1:** `database.openReport` is a readable **object property** `{ restored: { sequence: number | null } | null; notBorneOut: boolean }`, paired with `database.acknowledgeRestore()`. Unreadable/format errors use three distinct codes: `NOT_A_DATABASE`, `WRONG_FORMAT`, `CORRUPTED` (`apack-host/src/database/open.ts:91`, `backup/index.ts:52`).
- **v2:** `database.openReport()` is a **method** returning `{ status, durableTxnid, observedTxnid, validSlots }` (exposing LMDB `txnid` and ping-pong slot internals). Only `CORRUPTED` exists in `ErrorCode`; `NOT_A_DATABASE` and `WRONG_FORMAT` were collapsed into `CORRUPTED`.
- **Decision:**
  1. **Make `database.openReport` a readable object property (v1 shape, not a method) exposing `{ restored?: { readonly sequence: number | null } }` (storage-agnostic commit sequence, zero LMDB `txnid`/`validSlots` fields).**
  2. **Drop `notBorneOut` and `acknowledgeRestore()`.**
  3. **Restore distinct `NOT_A_DATABASE` and `WRONG_FORMAT` error codes alongside `CORRUPTED` (`UNREADABLE_CODES`), with `WRONG_FORMAT` driven by hardwood's data-file header (`magic` + `format_version`).**
- **Reason:**
  - Reading `database.openReport` as a property matches `apack-host/src/database/open.ts:27` and prevents the silent destructure bug (`const { restored } = database.openReport` yielding `undefined` when `openReport` is a method).
  - Keeping `restored?: { sequence: number | null }` lets `open.ts` log when crash recovery rolled back an unsynced tail after a power cut or failed sync, using the engine's own `commitSeq`.
  - On hardwood (`design.md` Principle 8, `elmdb.md:46`), recovery runs automatically on open without requiring human acknowledgement, and a data file whose 16-byte database ID disagrees with its journal is **refused** at open (`CORRUPTED` / `DATABASE_MISMATCH`) rather than opened with a `notBorneOut` warning. Updating the single call site in `apack-host/src/database/open.ts` (3 lines) deletes dead LMDB sidecar semantics instead of carrying them into v3.
  - Distinct `WRONG_FORMAT`, `NOT_A_DATABASE`, and `CORRUPTED` error codes directly support `apack-host/src/backup/index.ts:52` (refusing an incompatible backup before replacing live data) and `apack-host/src/database/open.ts:91` (moving unreadable run-history files aside). On hardwood, the data-file page-0 header carries `magic` + `format_version` (`design.md:30`): a valid v2 LMDB file (`data.mdb`) or an unsupported hardwood `format_version` produces `WRONG_FORMAT`; non-database files produce `NOT_A_DATABASE`; checksum/chain/content-hash failures produce `CORRUPTED`.
  - *Contract suite follow-up (`packages/ears/tests/apack-contract.spec.ts`):* Once v3 implements hardwood open, update the `openReport` owed spec to drop `acknowledgeRestore`/`notBorneOut`, and point the `WRONG_FORMAT` owed spec at a real v2 database directory (or mismatched hardwood header version) rather than a placeholder `FORMAT` file.

### 5. Engine and Database Options (Removed Options)

- **v1 `CreateEarsEngineOptions` (`EARSRuntimeDeps`):** `{ database, freeze?, warn?, callSites?, clock?, schedule? }` plus `admin.calls` tally.
- **v2 `CreateEarsEngineOptions`:** `{ database, clock?, onWatchError?, observer?, watchTurnSliceMs?, autoMaintain?, crossProcessWake? }`.
- **v1 `DatabaseOptions`:** `{ path, schema?, readOnly?, syncs?, syncEachCommit?, syncIdleMs?, syncIntervalMs?, mapSizeBytes? }`.
- **v2 `DatabaseOptions`:** `{ path, schema?, readOnly?, durability?, buildPolicy?, mapSizeBytes?, maxDbs?, maxReaders?, planCacheCapacity?, watchTurnSliceMs?, groupCommitIntervalMs? }`.
- **Decision:**
  - **On `CreateEarsEngineOptions`: keep v2's options, restore optional `warn` (`unindexedWalk` / `slowWatch`) and `clock.monotonic?`, and do NOT restore `freeze`, `callSites`, `schedule`, or `admin.calls`.**
  - **On `DatabaseOptions`: remove every LMDB-specific and unsafe-mode knob (`mapSizeBytes`, `maxDbs`, `maxReaders`, `planCacheCapacity`, `durability`, `syncs`, `syncEachCommit`, `syncIdleMs`, `syncIntervalMs`, `groupCommitIntervalMs`), keeping `{ path, schema?, readOnly?, buildPolicy?, journalRetentionBytes?, unsafeTestNoSync? }`.**
- **Reason:**
  - `observer: EarsOperationObserver` already replaces `admin.calls` and `callSites` for OpenTelemetry (`apack-host/src/diagnostics/ears.ts` already implements `EarsOperationObserver` directly; `admin.calls` is only wired in `services/index.ts` for dev counts). Maintaining a second call-counting + stack-frame-parsing subsystem inside `@elmdb/ears` is pure duplication.
  - Restoring optional `warn?: (message: string, warning: EarsWarning) => void` preserves `apack-host/src/database/open.ts:72-74`'s development feedback for unindexed walks and slow watches at zero overhead when omitted.
  - Accepting optional `clock.monotonic?(): number` alongside `now()` and `after()`/`setTimeout()` preserves deterministic watch timing under wall-clock jumps with zero breaking change to `AfterClock`/`EarsClock`.
  - `freeze` is a test-only deep-freeze wrapper easily applied by a test harness if needed; it doesn't belong on every hot read path in `@elmdb/ears`.
  - Removing all LMDB knobs honors hardwood Principle 5 (*"No option can corrupt"*): one reservation that never remaps, no fixed DB/reader table, no plan cache, and journal-backed durability by default (`unsafeTestNoSync` exists solely as an explicitly named test mode for ephemeral fixtures).
  - Adding `journalRetentionBytes?: number` exposes hardwood's journal retention cap (`design.md:170,339`) directly as a first-class option (see §14).

### 6. Row Shape and Field Reads (`getRow` / `getAttr` vs `get`)

- **v1:** `getRow(id)` returned a flat object `{ id, entityType, createdAt, updatedAt, ...fields } | undefined`; `getAttr(id, field)` read one field.
- **v2:** `get(id)` returns `{ id, typeName, trashed, fields } | null`.
- **Decision:** **Keep v2's nested `{ id, typeName, trashed, fields }` shape and `get(id)`, and add single-field `getField(id, field): unknown | undefined` (replacing `getAttr`).**
- **Reason:**
  - v2's separated `.fields` object is **clearly better**: it permanently eliminates namespace collisions between system metadata (`id`, `typeName`, `trashed`) and user/pack fields (including hostile keys like `__proto__` or `constructor`), simplifying `defineEars` typing and the N-API boundary.
  - Adding `getField(id, field)` backed by Step 5's field-addressable row layout gives `apack-host/src/database/settings.ts` and `app-state/index.ts` single-field reads without decoding the whole row (addressing the 3.6x v2 single-field read regression).

### 7. Write Surface (`write(id)` Builder vs `patch` / `batch`)

- **v1:** Chainable `engine.write(id).set(k, v).setMany(obj).append(...).merge(...).delete(k).link(...).unlink(...).trash().restore().destroy()`.
- **v2:** Direct `engine.create` / `patch` / `unset` / `trash` / `restore` / `destroy` / `link` / `unlink` plus atomic `engine.batch((b) => ...)` compiling to a single zero-copy `EWB2` binary frame with intra-batch `BatchSlot` references.
- **Decision:** **Keep v2's write surface (plus `upsert` from §3). Do not restore the chainable `write(id)` builder.**
- **Reason:**
  - v1's chainable `write(id)` issued a separate FFI crossing per chained step unless wrapped in `transact()`, and hid whether a sequence of calls was atomic.
  - v2's `batch(b => ...)` makes atomicity and single-crossing FFI explicit and supports creating + linking entities in one round-trip via `BatchSlot`.
  - Although `.write(` has `98` hits across `29` files, all pack writes are mechanical single-method calls (`set`/`setMany`/`destroy`/`link`) mediated through `@apackdev/sdk/ears` and `#generated/ears`, making migration straightforward once v3 lands.

### 8. Query Surface (`query(type)` + `pickOne` vs `query.of(type)` + `first(fields)`)

- **v1:** Callable `engine.query('Note')` with `.withTrashed`, `.trashed`, and `.pickOne(fields)` / `.pickAll(fields)`.
- **v2:** `engine.query.of('Note', { includeTrashed? })`, `.ofTypes(...)`, `.ids(...)`, `.allEntities(...)`, `.first(fields)` / `.all(fields)` returning `ProjectedEntityRow<TResult, TKey>`.
- **Decision:** **Keep v2's `QueryRoot` and `QueryBuilder`.**
- **Reason:**
  - v2's non-callable `QueryRoot` avoids callable-intersection boilerplate (`Object.assign(fn, ...)` in `apack-sdk/src/ears/index.ts:65-85`), unifies trash filtering into `{ includeTrashed }` instead of triplicating every entrypoint, and gives strict TypeScript inference on projected fields (`first(['title'])`) with zero `any`.

### 9. Relations (`findRelations` vs `getEdges`)

- **v1:** `findRelations({ kind?, source?, target? })`, `getRelation(id)`, `updateRelation(id, patch)`, `removeRelation(id)`.
- **v2:** `getEdges(id, { relKind?, dir? })`.
- **Decision:** **Keep v2's `getEdges(id, opts)`, extended with optional `targetId?: string` in `GetEdgesOptions`.**
- **Reason:**
  - Only `6` files call `findRelations`. Adding `targetId?: string` to `GetEdgesOptions` lets callers like `apack-state/checks/store-elmdb.mts:112` check `{ source, target, kind }` directly via `getEdges(source, { relKind: kind, dir: 'out', targetId: target })` in a single targeted lookup without scanning every outgoing edge of `source` or inviting unfiltered full-graph edge scans.

### 10. Catalog and Entity Counts (`catalog()` / `countEntities()` vs `stats().typeCounts`)

- **v1:** `engine.catalog()` (per-type live counts + observed field names) and `engine.admin.countEntities()` (per-type total counts).
- **v2:** `engine.admin.stats().typeCounts` and `engine.query.of(type).count()`.
- **Decision:** **Keep v2's `admin.stats().typeCounts` and `query.of(type).count()`.**
- **Reason:**
  - Only `2` call sites exist (`apack-state/checks/store-elmdb.mts:114` and `apack-host/src/backup/index.ts:318`).
  - On hardwood, `query.of(type).count()` reads the B+tree root's subtree entry count in O(log n) and participates in tracked-read watch invalidation, while `admin.stats().typeCounts` serves `backup/index.ts`'s full per-type count map in one call.

### 11. Commit Sequences (`lastCommit` and `nextSequence`)

- **v1:** `engine.lastCommit()` on `Ears` (returns current commit sequence) and `engine.admin.nextSequence()` (returns pending sequence inside a unit).
- **v2:** `engine.admin.stats().commitSeq` and `engine.pendingCommitSeq()`.
- **Decision:** **Keep v2's `engine.pendingCommitSeq(): number | null`, and restore `engine.lastCommit(): number` on `EarsEngine`.**
- **Reason:**
  - `nextSequence` has only `1` call site (`projections.ts:59`), and `pendingCommitSeq()` is clearer about returning `null` outside a write unit.
  - `lastCommit()` is called from `4` files on `Ears` (without `admin`, e.g., `apack-host/src/views/index.ts:107` and `apack-state/checks/store-elmdb.mts:78,119`). Calling `admin.stats().commitSeq` requires admin privileges and builds a 15-field stats object just to read one `u64`. On hardwood, `engine.lastCommit()` is a single O(1) atomic read of the lock file's committed sequence number.

### 12. `beforeCommit` and `pendingChanges`

- **v1:** Single-slot `engine.admin.beforeCommit({ wants: (type) => boolean, run: () => void })` paired with `engine.admin.pendingChanges()`.
- **v2:** Multi-hook `engine.beforeCommit(typeNames: readonly string[] | null, (delta: CommitDelta) => void | Uint8Array | ((b: BatchWriter) => void)): () => void`.
- **Decision:** **Keep v2's `engine.beforeCommit(typeNames, callback)` and drop `pendingChanges()`.**
- **Reason:**
  - Only `2` call sites exist across all of `apack` (`projections.ts:203` and `settings-rule.ts:35`).
  - v2's design is strictly superior: multiple hooks compose cleanly without overwriting each other (each returns an unsubscribe function), type filtering happens in Rust via `TypeMask` before crossing FFI, `CommitDelta` delivers changed entities/edges directly into the callback without a second `pendingChanges()` round-trip, and derived writes execute inside the same savepoint cascade.

### 13. Live Watches (`engine.watch`, `caughtUp`, and `watchesSettled`)

- **v1:** `engine.watch(read, heard)` watches an arbitrary JS read closure (delivering `(value, commit)`), returning `{ stop(), caughtUp({ soon? }): Promise<void> }`; `admin.watchesSettled(): Promise<void>` waits for all watches.
- **v2:** `query.watch` / `watchIds` / `watchCount` / `watchHits` watch a single `QueryBuilder` pipeline (callback receives only `(result)` without `commit`), returning `{ id, active, stop() }`; `engine.watches` exposes synchronous `settled()`, `caughtUp(soon?)`, and `onSettled(cb)`.
- **Decision:** **Keep v2's `query.watch*` builders AND restore closure `engine.watch(read, heard, opts?)` (delivering `(value, commit)`), per-watch `handle.caughtUp({ soon? }): Promise<void>`, and `engine.watches.settledAsync(): Promise<void>`.**
- **Reason:**
  - `apack-host/src/views/index.ts` and `20` files subscribe to multi-query JS view functions (`34` `engine.watch(` call sites), and `apack-state` + `apack-host` (`18` `caughtUp(` call sites) hold step outputs until subscribed views have delivered the commit (`caughtUp({ soon: true })` lifts frame-floor throttling when a caller is waiting).
  - On LMDB (v2), arbitrary closure watches were avoided because every query operator had to hand-record `ReadSet`s. On **hardwood**, tracked reads (`design.md:329`) record every key range touched by any read inside a tracked read transaction automatically in the kernel! Running `read()` inside a tracked snapshot captures the exact dependency ranges for multi-query JS closures with zero per-operator proof burden, and delivers `(value, snapshotSeq)` directly.
  - *Contract suite note:* In `packages/ears/tests/apack-contract.spec.ts`, `engine.watch` already reads `engine.query.of('Thread').count()` (a tracked tree read) rather than `admin.stats()`.

### 14. Change Feed (`changedSince`), Checkpoints, and History Retention

- **v1:** `admin.changedSince(types, position, limit)` returning `{ ids, sequences, destroyed, done, next, complete }`, plus transactional `admin.checkpoint(name)` / `admin.setCheckpoint(name, value)`.
- **v2:** Removed both (`commit_log` is internal to watch invalidation with a hardcoded 4,096-commit ring).
- **Decision:** **Restore `admin.changedSince(types, position, limit)`, `admin.checkpoint(name)`, and `admin.setCheckpoint(name, value)`, backed directly by hardwood's commit journal and bounded by `DatabaseOptions.journalRetentionBytes`.**
- **Reason:**
  - `apack-sdk/src/runtime/projections.ts` depends on chunked change-order catch-up, per-entity commit `sequences` for self-write filtering, `destroyed` IDs, relation endpoint notifications, and transactional checkpoints committed in the same unit as derived rows.
  - Hardwood's commit journal natively stores key-level records (`design.md:327,337-339`) and retains segments past registered cursors up to a size cap (`journalRetentionBytes`). When a cursor falls behind the retention cap, `changedSince` returns `complete: false`, prompting the projection to perform a full pass from the primary tree.
  - **How `complete: false` is bounded and tested:** Retention is bounded solely by `DatabaseOptions.journalRetentionBytes` (generous production default, e.g. `64 MiB`; configurable small in tests, e.g. `64 KiB`). No test-only `compactChangeHistory` admin method is needed or exposed: writing past `journalRetentionBytes` triggers hardwood's normal checkpoint + segment trim, after which `changedSince` from the old cursor returns `complete: false`.
  - *Contract suite follow-up:* Update the `complete: false` owed spec in `packages/ears/tests/apack-contract.spec.ts` to open with a small `journalRetentionBytes` option and advance past the cap instead of probing `compactChangeHistory`.

### 15. Cross-Process Awareness (`onFoundElsewhere` and `changedElsewhere`)

- **v1:** `admin.onFoundElsewhere(listener): () => void` (fires when another process commits, even with 0 active watches) and `admin.changedElsewhere(): boolean` (refreshes active watches and reports whether another process actually committed since the last check).
- **v2:** Built-in `fs.watch` + poll wake in `openEngine` wakes *active watches only* (unsubscribed when `activeCount === 0`); `watches.catchUpCrossProcess()` returns `number[]` of dirtied watch IDs rather than a boolean for whether external commits occurred.
- **Decision:** **Restore `admin.onFoundElsewhere(listener): () => void` and `admin.changedElsewhere(): boolean`, backed by hardwood's lock-file wake word and journal tailing.**
- **Reason:**
  - `apack-host/src/services/index.ts` must wake on external commits even when 0 UI views are open (to adopt stored settings, catch up projections, and emit `DATA_CHANGED_ELSEWHERE` only when another process actually committed).
  - Hardwood bumps a wake word in the lock file on every commit (`design.md:341`). A single cross-process wake listener drives both active watches and `onFoundElsewhere` listeners without `fs.watch` quirks, and `changedElsewhere()` compares the lock file's committed sequence against the handle's last-seen sequence, refreshes watches from journal dirty ranges (or tree stamps if past retention), and returns `true` iff external commits occurred.

### 16. Live Replacement, Clear/Reset, and the Replace Fence

- **v1:** `admin.replaceWith(dir)` / `database.replaceWith(dir)`, `admin.clear()`, `database.reset()`, `admin.replacedElsewhere()`, `admin.adoptReplacement(epoch)`, and error code `DATA_REPLACED`.
- **v2:** Removed all five (kept only offline `dump`/`loadDump` into a brand-new directory).
- **Decision:** **Restore `replaceWith(dir)`, `admin.clear()`, `database.reset()`, `admin.replacedElsewhere()`, and `admin.adoptReplacement(epoch)`, using `ErrorCode::DataReplaced` (`DATA_REPLACED`) for the write fence — implemented entirely in `elmdb` on top of hardwood's atomic root-swap commit.**
- **Reason (resolving the hardwood vs. apack tension):**
  - In `hardwood/docs/design.md:150`, a restore (`replaceWith`) or reset (`clear`/`reset`) is an ordinary atomic commit: the replacement or empty subtrees are staged in leased extents outside the writer lock and linked via root swap in one journaled commit. Hardwood itself needs no special "replace mode" or kernel-level epoch fence.
  - Meanwhile, `apack-host/src/services/app-data.ts:62-81` relies on a **write fence**: when another process runs `apack db reset` or restores a backup, stopping packs in the live app must have their last in-flight writes **refused** rather than silently landing on the newly replaced database, until the host runs `registry.runShutdownHooks()` and adopts the replacement.
  - **How v3 meets both without changing hardwood:**
    1. `elmdb`'s own `meta` tree stores a monotonic `replacement_epoch: u64` (initialized to `0`).
    2. `replaceWith(dir)`, `admin.clear()`, and `database.reset()` stage the new/empty primary & index subtrees via hardwood's extent staging and atomically swap roots **and increment `meta["replacement_epoch"]`** in the same commit. The handle that performed the replacement updates its own cached `known_replacement_epoch` to the new value and notifies its watches.
    3. Every other open handle still holds its older `known_replacement_epoch`. On any write (`transact` first mutation, `executeWireBatch`, `setSchema`, `declare`, `setCounter`, `setCheckpoint`), `elmdb` checks `meta["replacement_epoch"] == handle.known_replacement_epoch` under the writer lock. On mismatch, the write fails immediately with `EarsError('DATA_REPLACED')` — zero writes land on the replaced data.
    4. `admin.replacedElsewhere()` reads `meta["replacement_epoch"]` and returns the new epoch (`number`) when it differs from `handle.known_replacement_epoch`, or `undefined` otherwise.
    5. `admin.adoptReplacement(epoch)` verifies `meta["replacement_epoch"] === epoch` (returning `false` if a *second* replacement landed while shutdown hooks ran, matching `app-data.ts:73-75`), updates `handle.known_replacement_epoch = epoch`, refreshes active watches against the new roots, and returns `true`.
  - *Contract suite follow-up:* Update the `replacedElsewhere` owed spec in `packages/ears/tests/apack-contract.spec.ts` to assert `isEarsError(err) && err.code === 'DATA_REPLACED'` on the fenced write.

---

## Contract Suite Alignment Plan (When v3 Implementation Lands)

Four minor adjustments to [`packages/ears/tests/apack-contract.spec.ts`](../../packages/ears/tests/apack-contract.spec.ts) follow directly from these decisions and will be applied as the corresponding v3 features land (not before, so the current `owed(...)` specs remain untouched while v2 is on the branch):

1. **`openReport` (§4):** Drop `acknowledgeRestore` and `notBorneOut` assertions once hardwood automatic recovery replaces LMDB's sidecar; test `database.openReport.restored` directly.
2. **`WRONG_FORMAT` (§4):** Replace the placeholder `FORMAT` file with a real v2 database directory (or mismatched hardwood page-0 header) and assert `EarsError('WRONG_FORMAT')`.
3. **`changedSince` `complete: false` (§14):** Open with a small `DatabaseOptions.journalRetentionBytes` cap and write past it instead of probing `compactChangeHistory`.
4. **`replacedElsewhere` (§16):** Narrow the fenced-write assertion from bare `.toThrow()` to `EarsError` with `code === 'DATA_REPLACED'`.
