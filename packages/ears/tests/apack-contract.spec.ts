/**
 * Consumer contract suite for apack at the `@elmdb/ears` boundary.
 *
 * Each test states what an apack consumer actually needs — derived from the live call sites in:
 *   1. `apack-sdk/src/runtime/projections.ts` (`changedSince`, cursors, checkpoints)
 *   2. `apack-host/src/services/index.ts` (`onFoundElsewhere`, `changedElsewhere`, `committedElsewhere`)
 *   3. `apack-host/src/backup/index.ts` (`backup`, `replaceWith`, `reset`, `bulkLoad`)
 *   4. `apack-host/src/database/open.ts` (the open report & open lifecycle)
 *   5. `apack-state/checks/store-elmdb.mts` (`units`, `upsert`, `getRow`, `write`, `findRelations`, `catalog`, `lastCommit`)
 *
 * Contracts satisfied by the current `feat/elmdb-v3` branch run as regular `it(...)` specs.
 * Contracts not yet implemented on `feat/elmdb-v3` are kept active in the suite as
 * `it.fails('[owed to v3] ...')`: they execute against a real `@elmdb/ears` database, fail today
 * for the exact missing capability, and Vitest will require promoting them to `it(...)` as soon
 * as v3 satisfies them.
 */
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { afterEach, describe, expect, it } from 'vitest';
import {
  EarsError,
  createEarsEngine,
  isEarsError,
  type EarsClock,
  type EarsDatabase,
  type EarsEngine,
  type Schema,
} from '../src/index.ts';
import {
  createTemporaryDatabases,
  openDatabase,
  openEngine,
} from '../src/lmdb/index.ts';

const require = createRequire(import.meta.url);
const nativeElmdbPath = require.resolve('elmdb');
const clientElmdbPath = require.resolve('elmdb/client');

// ---------------------------------------------------------------------------
// Minimal consumer capability shapes for contracts owed to v3
// ---------------------------------------------------------------------------

interface ChangedPosition {
  readonly sequence: number;
  readonly key?: string;
}

interface ChangedEntities {
  readonly ids: readonly string[];
  readonly sequences: readonly number[];
  readonly destroyed: readonly string[];
  readonly done: boolean;
  readonly next: ChangedPosition;
  readonly complete: boolean;
}

interface ChangeFeedAdmin {
  changedSince(types: readonly string[], position: ChangedPosition, limit: number): ChangedEntities;
}

interface CheckpointAdmin {
  checkpoint(name: string): unknown;
  setCheckpoint(name: string, value: unknown): void;
}

interface ElsewhereAdmin {
  onFoundElsewhere(listener: () => void): () => void;
  changedElsewhere(): boolean;
  committedElsewhere(): boolean;
  replacedElsewhere(): number | undefined;
  adoptReplacement(epoch: number): boolean;
}

interface LiveLifecycleAdmin {
  replaceWith(sourceDir: string): void;
  reset(): void;
  bulkLoad(rows: ReadonlyArray<{ readonly typeName: string; readonly id: string; readonly fields: Record<string, unknown> }>): void;
}

interface UpsertEngine {
  upsert(typeName: string, externalId: string, fields: Record<string, unknown>): string;
}

interface WatchCatchUpHandle {
  caughtUp(options?: { readonly soon?: boolean }): Promise<void>;
}

/**
 * Probes an `@elmdb/ears` surface for a consumer capability owed to v3.
 * Fails cleanly inside `it.fails(...)` when absent; once v3 implements the method,
 * returns the bound function so the full behavioral contract below executes live.
 */
function requireMethod<T extends (...args: never[]) => unknown>(
  surface: object,
  name: string,
  reason: string,
): T {
  const fn = Reflect.get(surface, name) as unknown;
  expect(typeof fn, `Owed to v3: ${reason} (missing ${name})`).toBe('function');
  return (fn as (...args: unknown[]) => unknown).bind(surface) as unknown as T;
}

// ---------------------------------------------------------------------------
// Shared test fixtures & helpers
// ---------------------------------------------------------------------------

const temps = createTemporaryDatabases();
const extraDirs: string[] = [];
const openedDbs: EarsDatabase[] = [];
const openedEngines: EarsEngine[] = [];

afterEach(() => {
  for (const engine of openedEngines.splice(0)) {
    try {
      engine.admin.close();
    } catch {
      // Ignore already-closed engines.
    }
  }
  for (const db of openedDbs.splice(0)) {
    try {
      db.close();
    } catch {
      // Ignore already-closed databases.
    }
  }
  temps.disposeAll();
  for (const dir of extraDirs.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

function makeTempDir(prefix: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  extraDirs.push(dir);
  return dir;
}

function makeFakeClock(initialMs = 1_000): EarsClock & { advance(ms: number): void } {
  let nowMs = initialMs;
  let nextId = 1;
  const timers = new Map<number, { readonly at: number; readonly cb: () => void }>();
  return {
    now: () => nowMs,
    setTimeout(callback: () => void, delayMs: number): unknown {
      const id = nextId++;
      timers.set(id, { at: nowMs + Math.max(0, delayMs), cb: callback });
      return id;
    },
    clearTimeout(handle: unknown): void {
      if (typeof handle === 'number') timers.delete(handle);
    },
    advance(ms: number): void {
      const target = nowMs + ms;
      for (;;) {
        let earliestId: number | undefined;
        let earliestAt = Infinity;
        for (const [id, entry] of timers) {
          if (entry.at <= target && entry.at < earliestAt) {
            earliestAt = entry.at;
            earliestId = id;
          }
        }
        if (earliestId === undefined) break;
        const entry = timers.get(earliestId)!;
        timers.delete(earliestId);
        nowMs = entry.at;
        entry.cb();
      }
      nowMs = target;
    },
  };
}

function commitFromChildProcess(
  dbPath: string,
  typeName: string,
  externalId: string,
  fields: Record<string, unknown>,
): void {
  execFileSync(
    process.execPath,
    [
      '-e',
      `const { Database } = require(${JSON.stringify(nativeElmdbPath)});
       const { buildWireBatch } = require(${JSON.stringify(clientElmdbPath)});
       const db = Database.open(${JSON.stringify(dbPath)}, { durability: 'strict' });
       try {
         db.executeWireBatch(buildWireBatch((b) => {
           b.create(${JSON.stringify(typeName)}, ${JSON.stringify(fields)}, ${JSON.stringify(externalId)});
         }));
       } finally {
         db.close();
       }`,
    ],
    { stdio: 'pipe' },
  );
}

const apackContractSchema: Schema = {
  types: {
    Collection: {
      fields: {
        name: { type: 'string' },
        description: { type: 'string', optional: true },
      },
      indexes: {
        byName: { kind: 'value', fields: ['name'] },
      },
    },
    DerivedSummary: {
      fields: {
        sourceId: { type: 'string' },
        label: { type: 'string' },
      },
    },
    Note: {
      fields: {
        title: { type: 'string' },
        body: { type: 'string', optional: true },
      },
      indexes: {
        byTitle: { kind: 'value', fields: ['title'] },
      },
    },
    Thread: {
      fields: {
        topic: { type: 'string' },
      },
    },
    Link: {
      fields: {
        kind: { type: 'string', optional: true },
        to: { type: 'string', optional: true },
      },
    },
    Import: {
      fields: {
        state: { type: 'string' },
      },
    },
  },
  relations: {
    parent_of: {
      cardinality: 'manyToMany',
      endpoints: [
        { source: 'Collection', target: 'Collection' },
        { source: 'Thread', target: 'Thread' },
      ],
    },
  },
};

// ===========================================================================
// 1. apack-sdk/src/runtime/projections.ts
//    changedSince, its cursors and checkpoints
// ===========================================================================

describe('apack contract: projections (apack-sdk/src/runtime/projections.ts)', () => {
  it('runs in-write derivation atomically with the primary write, rolls back both on throw, and skips unrelated types', () => {
    const handle = temps.open({ schema: apackContractSchema });
    const engine = createEarsEngine({ database: handle.database });

    const seen: string[] = [];
    let shouldFail = false;

    const unsub = engine.beforeCommit(['Collection'], (delta) => {
      if (shouldFail) {
        throw new Error('projection derivation failed');
      }
      const created = delta.entities.filter((ev) => ev.typeName === 'Collection' && ev.op === 'create');
      if (created.length === 0) return;
      for (const ev of created) seen.push(ev.id);
      return (batch) => {
        for (const ev of created) {
          batch.create('DerivedSummary', { sourceId: ev.id, label: `derived:${ev.id}` }, `DerivedSummary-${ev.id}`);
        }
      };
    });

    // Primary write + derived write commit together in one unit.
    const colId = engine.create('Collection', { name: 'Alpha' }, 'Collection-1');
    expect(seen).toEqual([colId]);
    expect(engine.get(colId)?.fields['name']).toBe('Alpha');
    expect(engine.get(`DerivedSummary-${colId}`)?.fields['label']).toBe(`derived:${colId}`);

    // Unrelated type does not invoke the projection hook.
    engine.create('Note', { title: 'Unrelated' }, 'Note-1');
    expect(seen).toEqual([colId]);

    // Failure inside the projection hook undoes both the primary write and any derived write.
    shouldFail = true;
    expect(() => engine.create('Collection', { name: 'RolledBack' }, 'Collection-2')).toThrow(
      'projection derivation failed',
    );
    expect(engine.get('Collection-2')).toBeNull();
    expect(engine.get('DerivedSummary-Collection-2')).toBeNull();

    unsub();
  });

  it('supports hook-bypassing catch-up units and exposes pendingCommitSeq only inside an active write unit', () => {
    const handle = temps.open({ schema: apackContractSchema });
    const engine = createEarsEngine({ database: handle.database });

    let hookCalls = 0;
    const unsub = engine.beforeCommit(['Collection'], () => {
      hookCalls++;
    });

    // Outside any unit, pendingCommitSeq is null.
    expect(engine.pendingCommitSeq()).toBeNull();

    // Catch-up runs in a unit with beforeCommit bypassed and observes its pending sequence.
    let seqInCatchUp: number | null = null;
    engine.transact(
      () => {
        seqInCatchUp = engine.pendingCommitSeq();
        engine.create('Collection', { name: 'Backlog' }, 'Collection-backlog');
      },
      { runBeforeCommit: false },
    );
    expect(hookCalls).toBe(0);
    expect(seqInCatchUp).toBeTypeOf('number');
    expect(engine.admin.stats().commitSeq).toBe(seqInCatchUp);
    expect(engine.pendingCommitSeq()).toBeNull();

    // A refused catch-up unit must not advance commitSeq or poison the next commit's sequence.
    const beforeAbort = engine.admin.stats().commitSeq;
    let refusedSeq: number | null = null;
    expect(() =>
      engine.transact(
        () => {
          refusedSeq = engine.pendingCommitSeq();
          engine.create('Collection', { name: 'Aborted' }, 'Collection-aborted');
          throw new Error('commit refused');
        },
        { runBeforeCommit: false },
      ),
    ).toThrow('commit refused');
    expect(engine.admin.stats().commitSeq).toBe(beforeAbort);
    expect(engine.get('Collection-aborted')).toBeNull();

    // The next real commit takes the sequence cleanly.
    let nextSeq: number | null = null;
    engine.transact(
      () => {
        nextSeq = engine.pendingCommitSeq();
        engine.create('Collection', { name: 'AfterAbort' }, 'Collection-after');
      },
      { runBeforeCommit: false },
    );
    expect(nextSeq).toBe(refusedSeq);
    expect(engine.admin.stats().commitSeq).toBe(beforeAbort + 1);

    unsub();
  });

  it.fails('[owed to v3] stores and reads structured projection checkpoints atomically inside the write unit', () => {
    const dir = makeTempDir('elmdb-contract-checkpoint-');
    const engine = openEngine({ path: dir, schema: apackContractSchema, crossProcessWake: false });
    openedEngines.push(engine);

    const checkpoint = requireMethod<CheckpointAdmin['checkpoint']>(
      engine.admin,
      'checkpoint',
      'projections read structured cursor checkpoints without declaring user entity types',
    );
    const setCheckpoint = requireMethod<CheckpointAdmin['setCheckpoint']>(
      engine.admin,
      'setCheckpoint',
      'projections persist cursor checkpoints atomically in the same unit as derived writes',
    );

    const name = 'projection:test/derived';
    expect(checkpoint(name)).toBeUndefined();

    // Setting a checkpoint outside a unit is refused so cursor and derived rows cannot drift.
    expect(() => setCheckpoint(name, { position: { sequence: 1 }, version: 1 })).toThrow();

    // Written in the same unit as derived rows: RYOW inside unit, persisted on commit.
    engine.transact(() => {
      engine.create('DerivedSummary', { sourceId: 'Collection-1', label: 'ok' }, 'DerivedSummary-1');
      setCheckpoint(name, { position: { sequence: 1 }, version: 1 });
      expect(checkpoint(name)).toEqual({ position: { sequence: 1 }, version: 1 });
    });

    // Rolling back a unit rolls back both the checkpoint update and derived rows.
    expect(() =>
      engine.transact(() => {
        engine.create('DerivedSummary', { sourceId: 'Collection-2', label: 'rolled-back' }, 'DerivedSummary-2');
        setCheckpoint(name, { position: { sequence: 2 }, version: 1 });
        throw new Error('abort checkpoint update');
      }),
    ).toThrow('abort checkpoint update');
    expect(engine.get('DerivedSummary-2')).toBeNull();
    expect(checkpoint(name)).toEqual({ position: { sequence: 1 }, version: 1 });

    // Persists across close and reopen.
    engine.admin.close();
    const reopened = openEngine({ path: dir, crossProcessWake: false });
    openedEngines.push(reopened);
    const readReopened = requireMethod<CheckpointAdmin['checkpoint']>(
      reopened.admin,
      'checkpoint',
      'reopened engine reads persisted checkpoints',
    );
    expect(readReopened(name)).toEqual({ position: { sequence: 1 }, version: 1 });
  });

  it.fails(
    '[owed to v3] reads chunked changedSince in change order with cursors, commit sequences for self-write filtering, relation endpoints, and destroys',
    () => {
      const handle = temps.open({ schema: apackContractSchema });
      const engine = createEarsEngine({ database: handle.database });

      const changedSince = requireMethod<ChangeFeedAdmin['changedSince']>(
        engine.admin,
        'changedSince',
        'projections catch up on missed commits, backlogs, destroys, and relation endpoints in bounded chunks',
      );

      // Seed 5 entities in a hook-bypassed unit (as an external process or bulk load would).
      engine.transact(
        () => {
          for (let i = 1; i <= 5; i++) {
            engine.create('Collection', { name: `Item ${i}` }, `Collection-${i}`);
          }
        },
        { runBeforeCommit: false },
      );

      // A fresh cursor ({ sequence: 0 }) signals complete: false so the projection knows to do a full pass,
      // and pages through every entity in bounded chunks of 2.
      const seen: string[] = [];
      let cursor: ChangedPosition = { sequence: 0 };
      const firstPage = changedSince(['Collection'], cursor, 2);
      expect(firstPage.complete).toBe(false);
      expect(firstPage.ids.length).toBeLessThanOrEqual(2);
      expect(firstPage.sequences).toHaveLength(firstPage.ids.length);
      seen.push(...firstPage.ids);
      cursor = firstPage.next;

      let guard = 0;
      while (!firstPage.done && guard < 10) {
        guard++;
        const page = changedSince(['Collection'], cursor, 2);
        seen.push(...page.ids);
        cursor = page.next;
        if (page.done) break;
      }
      expect(new Set(seen)).toEqual(
        new Set(['Collection-1', 'Collection-2', 'Collection-3', 'Collection-4', 'Collection-5']),
      );

      // From a known sequence, linking two Collections marks both endpoints as changed,
      // and destroying a Collection reports it in `destroyed`.
      const highWater = engine.admin.stats().commitSeq;
      engine.transact(
        () => {
          engine.link('Collection-1', 'parent_of', 'Collection-2');
          engine.destroy('Collection-5');
        },
        { runBeforeCommit: false },
      );
      const delta = changedSince(['Collection'], { sequence: highWater }, 50);
      expect(delta.complete).toBe(true);
      expect(delta.done).toBe(true);
      expect(new Set(delta.ids)).toEqual(new Set(['Collection-1', 'Collection-2']));
      expect(delta.destroyed).toContain('Collection-5');

      // Self-write filtering: a projection writing back to its own source type reads changedSince
      // inside its catch-up unit (before its own writes are stamped) and filters out its own catch-up
      // commit sequences so it converges in one pass instead of looping forever.
      const beforeSelfWrite = engine.admin.stats().commitSeq;
      let ownSeq = 0;
      engine.transact(
        () => {
          ownSeq = engine.pendingCommitSeq() ?? 0;
          const underWriteLock = changedSince(['Collection'], { sequence: beforeSelfWrite }, 50);
          expect(underWriteLock.complete).toBe(true);
          expect(underWriteLock.done).toBe(true);
          engine.patch('Collection-1', { description: 'derived-back' });
        },
        { runBeforeCommit: false },
      );
      const afterSelf = changedSince(['Collection'], { sequence: beforeSelfWrite }, 50);
      const nonOwn = afterSelf.ids.filter((_, idx) => afterSelf.sequences[idx] !== ownSeq);
      expect(nonOwn).toEqual([]);
    },
  );
});

// ===========================================================================
// 2. apack-host/src/services/index.ts
//    onFoundElsewhere, changedElsewhere, committedElsewhere
// ===========================================================================

describe('apack contract: cross-process awareness (apack-host/src/services/index.ts)', () => {
  it('automatically wakes active live watches when another process commits to the same database', async () => {
    const dir = makeTempDir('elmdb-contract-xproc-watch-');
    const engine = openEngine({ path: dir, schema: apackContractSchema });
    openedEngines.push(engine);

    const seen: string[][] = [];
    let resolveWake: (() => void) | undefined;
    const woke = new Promise<void>((resolve, reject) => {
      resolveWake = resolve;
      const timer = setTimeout(() => reject(new Error('timed out waiting for automatic cross-process watch wake')), 5_000);
      timer.unref?.();
    });

    const handle = engine.query.of('Note').orderById('asc').watchIds((ids) => {
      seen.push(ids);
      if (ids.includes('Note-external')) resolveWake?.();
    });

    expect(seen).toEqual([[]]);

    // Process B commits while Process A stays open with an active watch.
    commitFromChildProcess(dir, 'Note', 'Note-external', { title: 'From external process' });

    await woke;
    expect(seen.at(-1)).toEqual(['Note-external']);
    handle.stop();
  });

  it('discovers cross-process commits via manual watches.catchUpCrossProcess() when auto-wake is disabled', () => {
    const dir = makeTempDir('elmdb-contract-xproc-pull-');
    const clock = makeFakeClock();
    const engine = openEngine({
      path: dir,
      schema: apackContractSchema,
      clock,
      crossProcessWake: false,
    });
    openedEngines.push(engine);

    const seen: string[][] = [];
    const handle = engine.query.of('Note').orderById('asc').watchIds((ids) => {
      seen.push(ids);
    });
    expect(seen).toEqual([[]]);

    commitFromChildProcess(dir, 'Note', 'Note-pulled', { title: 'Pulled from external process' });

    const dirtied = engine.watches.catchUpCrossProcess();
    expect(dirtied).toContain(handle.id);
    clock.advance(50);
    expect(seen.at(-1)).toEqual(['Note-pulled']);
    handle.stop();
  });

  it.fails(
    '[owed to v3] notifies the host via onFoundElsewhere when another process commits even with zero live watches registered',
    async () => {
      const dir = makeTempDir('elmdb-contract-on-found-elsewhere-');
      const engine = openEngine({ path: dir, schema: apackContractSchema });
      openedEngines.push(engine);

      const onFoundElsewhere = requireMethod<ElsewhereAdmin['onFoundElsewhere']>(
        engine.admin,
        'onFoundElsewhere',
        'host must hear cross-process commits to adopt settings, catch up projections, and emit DATA_CHANGED_ELSEWHERE even with 0 watches',
      );

      let resolveFound: (() => void) | undefined;
      const found = new Promise<void>((resolve, reject) => {
        resolveFound = resolve;
        const timer = setTimeout(() => reject(new Error('timed out waiting for onFoundElsewhere')), 5_000);
        timer.unref?.();
      });

      expect(engine.watches.activeCount).toBe(0);
      const unsub = onFoundElsewhere(() => {
        resolveFound?.();
      });

      commitFromChildProcess(dir, 'Note', 'Note-unwatched', { title: 'Unwatched external write' });
      await found;
      unsub();
    },
  );

  it.fails(
    '[owed to v3] distinguishes external commits from local commits via changedElsewhere and committedElsewhere',
    () => {
      const dir = makeTempDir('elmdb-contract-changed-elsewhere-');
      const engine = openEngine({ path: dir, schema: apackContractSchema, crossProcessWake: false });
      openedEngines.push(engine);

      const changedElsewhere = requireMethod<ElsewhereAdmin['changedElsewhere']>(
        engine.admin,
        'changedElsewhere',
        'host refreshes watches and broadcasts DATA_CHANGED_ELSEWHERE only when another process actually committed',
      );
      const committedElsewhere = requireMethod<ElsewhereAdmin['committedElsewhere']>(
        engine.admin,
        'committedElsewhere',
        'host inspects whether external commits occurred since its last check',
      );

      // Fresh open and local commits must NOT report external changes.
      expect(committedElsewhere()).toBe(false);
      expect(changedElsewhere()).toBe(false);
      engine.create('Note', { title: 'Local only' }, 'Note-local');
      expect(committedElsewhere()).toBe(false);
      expect(changedElsewhere()).toBe(false);

      // Another process's commit IS reported once, then cleared.
      commitFromChildProcess(dir, 'Note', 'Note-remote', { title: 'Remote write' });
      expect(committedElsewhere()).toBe(true);
      expect(changedElsewhere()).toBe(true);
      expect(changedElsewhere()).toBe(false);
    },
  );

  it.fails(
    '[owed to v3] detects whole-database replacement from another process via replacedElsewhere and fences writes until adoptReplacement',
    () => {
      const dir = makeTempDir('elmdb-contract-replaced-elsewhere-');
      const engine = openEngine({ path: dir, schema: apackContractSchema, crossProcessWake: false });
      openedEngines.push(engine);

      const replacedElsewhere = requireMethod<ElsewhereAdmin['replacedElsewhere']>(
        engine.admin,
        'replacedElsewhere',
        'host detects when another process reset or replaced the database before allowing stale writes',
      );
      const adoptReplacement = requireMethod<ElsewhereAdmin['adoptReplacement']>(
        engine.admin,
        'adoptReplacement',
        'host adopts an external replacement after running shutdown hooks',
      );

      expect(replacedElsewhere()).toBeUndefined();

      // Another process resets the database in place while Process A holds it open.
      execFileSync(
        process.execPath,
        [
          '-e',
          `const { Database } = require(${JSON.stringify(nativeElmdbPath)});
           const db = Database.open(${JSON.stringify(dir)}, { durability: 'strict' });
           try {
             db.reset();
           } finally {
             db.close();
           }`,
        ],
        { stdio: 'pipe' },
      );

      const epoch = replacedElsewhere();
      expect(epoch).toBeTypeOf('number');
      // Local writes are refused until the host runs shutdown hooks and adopts the replacement.
      expect(() => engine.create('Note', { title: 'Stale write' }, 'Note-stale')).toThrow();
      expect(adoptReplacement(epoch!)).toBe(true);
      expect(replacedElsewhere()).toBeUndefined();
      // Once adopted, writes succeed again.
      engine.create('Note', { title: 'After adopt' }, 'Note-adopted');
      expect(engine.get('Note-adopted')?.fields['title']).toBe('After adopt');
    },
  );
});

// ===========================================================================
// 3. apack-host/src/backup/index.ts
//    backup, replaceWith, reset, bulkLoad
// ===========================================================================

describe('apack contract: backup, restore, reset, and bulkLoad (apack-host/src/backup/index.ts)', () => {
  it('creates a consistent online backup while open that can be inspected read-only without mutating it', async () => {
    const liveDir = makeTempDir('elmdb-contract-backup-live-');
    const backupDir = path.join(makeTempDir('elmdb-contract-backup-out-'), 'snapshot');

    const engine = openEngine({ path: liveDir, schema: apackContractSchema, crossProcessWake: false });
    openedEngines.push(engine);

    engine.transact(() => {
      engine.create('Note', { title: 'Before backup' }, 'Note-1');
      engine.create('Thread', { topic: 'Parent' }, 'Thread-1');
      engine.create('Thread', { topic: 'Child' }, 'Thread-2');
      engine.link('Thread-1', 'parent_of', 'Thread-2');
    });

    // Online backup while the live engine stays open.
    await engine.admin.backupAsync(backupDir);

    // Further live writes after backup must NOT leak into the backup snapshot.
    engine.create('Note', { title: 'After backup' }, 'Note-2');
    expect(engine.query.of('Note').count()).toBe(2);

    // Preflight inspection of the backup opens it read-only and reads schema & per-type counts.
    const backupDb = openDatabase({ path: backupDir, readOnly: true });
    openedDbs.push(backupDb);
    const backupEngine = createEarsEngine({ database: backupDb });

    expect(backupEngine.admin.readOnly).toBe(true);
    expect(Object.keys(backupEngine.admin.getSchema().types ?? {})).toContain('Note');
    expect(backupEngine.admin.stats().typeCounts['Note']).toBe(1);
    expect(backupEngine.admin.stats().typeCounts['Thread']).toBe(2);
    expect(backupEngine.get('Note-1')?.fields['title']).toBe('Before backup');
    expect(backupEngine.get('Note-2')).toBeNull();
    expect(backupEngine.getEdges('Thread-1', { relKind: 'parent_of', dir: 'out' }).map((e) => e.targetId)).toEqual([
      'Thread-2',
    ]);

    // Read-only backup inspection refuses writes.
    let writeErr: unknown;
    try {
      backupEngine.create('Note', { title: 'Must fail' }, 'Note-ro');
    } catch (err) {
      writeErr = err;
    }
    expect(isEarsError(writeErr)).toBe(true);
    expect((writeErr as EarsError).code).toBe('READ_ONLY');
  });

  it.fails(
    '[owed to v3] replaces an open database atomically via replaceWith, refreshes live watches, and rolls back cleanly',
    async () => {
      const liveDir = makeTempDir('elmdb-contract-replace-live-');
      const candidateDir = makeTempDir('elmdb-contract-replace-candidate-');
      const rollbackDir = path.join(makeTempDir('elmdb-contract-replace-rollback-'), 'prev');

      // Prepare candidate backup database.
      const candidate = openEngine({ path: candidateDir, schema: apackContractSchema, crossProcessWake: false });
      candidate.create('Note', { title: 'From candidate' }, 'Note-candidate');
      candidate.admin.close();

      // Open live database with current data and an active watch.
      const clock = makeFakeClock();
      const live = openEngine({ path: liveDir, schema: apackContractSchema, clock, crossProcessWake: false });
      openedEngines.push(live);
      live.create('Note', { title: 'Current data' }, 'Note-current');

      const replaceWith = requireMethod<LiveLifecycleAdmin['replaceWith']>(
        live.admin,
        'replaceWith',
        'backup import replaces an open database in one atomic unit while keeping handles and watches alive',
      );

      const snapshots: string[][] = [];
      const watch = live.query.of('Note').orderById('asc').watchIds((ids) => {
        snapshots.push(ids);
      });
      expect(snapshots).toEqual([['Note-current']]);

      // Save rollback copy before replacing, mirroring importDatabase().
      await live.admin.backupAsync(rollbackDir);

      // Replace live open database with candidate.
      replaceWith(candidateDir);
      expect(live.query.of('Note').ids()).toEqual(['Note-candidate']);
      clock.advance(50);
      expect(snapshots.at(-1)).toEqual(['Note-candidate']);

      // Roll back to previous state when acceptance fails.
      replaceWith(rollbackDir);
      expect(live.query.of('Note').ids()).toEqual(['Note-current']);
      clock.advance(50);
      expect(snapshots.at(-1)).toEqual(['Note-current']);

      watch.stop();
    },
  );

  it.fails(
    '[owed to v3] resets an open database in place via reset while preserving its schema and notifying watches',
    () => {
      const clock = makeFakeClock();
      const handle = temps.open({ schema: apackContractSchema });
      const engine = createEarsEngine({ database: handle.database, clock });

      engine.transact(() => {
        engine.create('Note', { title: 'Will be cleared' }, 'Note-1');
        engine.create('Thread', { topic: 'A' }, 'Thread-1');
        engine.create('Thread', { topic: 'B' }, 'Thread-2');
        engine.link('Thread-1', 'parent_of', 'Thread-2');
        engine.nextCounter('seq');
      });

      const reset = requireMethod<LiveLifecycleAdmin['reset']>(
        engine.admin,
        'reset',
        'appData.reset() and resetRunHistoryInPlace() empty an open database in place while preserving its schema',
      );

      const counts: number[] = [];
      const watch = engine.query.of('Note').watchCount((count) => counts.push(count));
      expect(counts).toEqual([1]);

      reset();

      expect(engine.query.of('Note').count()).toBe(0);
      expect(engine.query.of('Thread').count()).toBe(0);
      expect(engine.getEdges('Thread-1')).toEqual([]);
      expect(engine.getCounter('seq')).toBe(0);
      // Schema stays intact so new writes succeed immediately without re-declaring.
      expect(Object.keys(engine.admin.getSchema().types ?? {})).toContain('Note');
      clock.advance(50);
      expect(counts.at(-1)).toBe(0);

      engine.create('Note', { title: 'Fresh after reset' }, 'Note-after');
      expect(engine.get('Note-after')?.fields['title']).toBe('Fresh after reset');
      watch.stop();
    },
  );

  it.fails(
    '[owed to v3] bulkLoads rows into an open database bypassing beforeCommit hooks while keeping indexes consistent',
    () => {
      const handle = temps.open({ schema: apackContractSchema });
      const engine = createEarsEngine({ database: handle.database });

      let hookCalls = 0;
      const unsub = engine.beforeCommit(['Note'], () => {
        hookCalls++;
      });

      const bulkLoad = requireMethod<LiveLifecycleAdmin['bulkLoad']>(
        engine.admin,
        'bulkLoad',
        'bulk seeding and migration load rows into an open database bypassing beforeCommit while keeping indexes consistent',
      );

      bulkLoad([
        { typeName: 'Note', id: 'Note-b1', fields: { title: 'Bulk 1' } },
        { typeName: 'Note', id: 'Note-b2', fields: { title: 'Bulk 2' } },
      ]);

      expect(hookCalls).toBe(0);
      expect(engine.get('Note-b1')?.fields['title']).toBe('Bulk 1');
      expect(engine.query.of('Note').where('title', 'Bulk 2').ids()).toEqual(['Note-b2']);
      expect(engine.admin.check().clean).toBe(true);
      unsub();
    },
  );
});

// ===========================================================================
// 4. apack-host/src/database/open.ts
//    the open report and open lifecycle
// ===========================================================================

describe('apack contract: open report and open lifecycle (apack-host/src/database/open.ts)', () => {
  it('reports fresh on initial open, clean on normal reopen, and fails with NO_DATABASE on uninitialized readOnly open', () => {
    const emptyDir = makeTempDir('elmdb-contract-open-empty-');
    let missingErr: unknown;
    try {
      openDatabase({ path: emptyDir, readOnly: true });
    } catch (err) {
      missingErr = err;
    }
    expect(isEarsError(missingErr)).toBe(true);
    expect((missingErr as EarsError).code).toBe('NO_DATABASE');

    const dir = makeTempDir('elmdb-contract-open-life-');
    const first = openEngine({ path: dir, schema: apackContractSchema, crossProcessWake: false });
    expect(first.admin.openReport().status).toBe('fresh');
    first.create('Note', { title: 'Persisted' }, 'Note-1');
    first.admin.close();

    const reopened = openEngine({ path: dir, crossProcessWake: false });
    openedEngines.push(reopened);
    expect(reopened.admin.openReport().status).toBe('clean');
    expect(reopened.get('Note-1')?.fields['title']).toBe('Persisted');
    expect(Object.keys(reopened.admin.getSchema().types ?? {})).toContain('Note');
  });

  it('fails closed with a structured CORRUPTED error on damaged database files without mutating them on readOnly open', () => {
    const dir = makeTempDir('elmdb-contract-open-corrupt-');
    const dataFile = path.join(dir, 'data.mdb');
    const garbage = Buffer.from('not-an-elmdb-database-file-at-all');
    fs.writeFileSync(dataFile, garbage);

    let roErr: unknown;
    try {
      openDatabase({ path: dir, readOnly: true });
    } catch (err) {
      roErr = err;
    }
    expect(isEarsError(roErr)).toBe(true);
    expect((roErr as EarsError).code).toBe('CORRUPTED');
    // Read-only open must leave the files untouched.
    expect(fs.readFileSync(dataFile)).toEqual(garbage);

    let rwErr: unknown;
    try {
      openDatabase({ path: dir });
    } catch (err) {
      rwErr = err;
    }
    expect(isEarsError(rwErr)).toBe(true);
    expect((rwErr as EarsError).code).toBe('CORRUPTED');
  });

  it.fails(
    '[owed to v3] reports recovery in commit-sequence terms without leaking LMDB internals or requiring manual acknowledgeRestore',
    () => {
      const dir = makeTempDir('elmdb-contract-open-report-');
      const engine = openEngine({ path: dir, schema: apackContractSchema, crossProcessWake: false });
      openedEngines.push(engine);

      const report = engine.admin.openReport() as Record<string, unknown>;
      // Consumer needs storage-agnostic commit-sequence recovery reporting (not raw LMDB txnid / ping-pong validSlots).
      expect('recoveredCommitSeq' in report || 'restored' in report).toBe(true);
      expect('validSlots' in report).toBe(false);
    },
  );
});

// ===========================================================================
// 5. apack-state/checks/store-elmdb.mts
//    units, upsert, getRow, write, findRelations, catalog, lastCommit
// ===========================================================================

describe('apack contract: state store semantics (apack-state/checks/store-elmdb.mts)', () => {
  it('executes synchronous atomic units with nested savepoints, RYOW, and refuses async callbacks', () => {
    const handle = temps.open({ schema: apackContractSchema });
    const engine = createEarsEngine({ database: handle.database });

    // Inner throw undoes ONLY inner writes while outer writes commit in one commit (rows-check BOTH scenario).
    const beforeBoth = engine.admin.stats().commitSeq;
    engine.transact(() => {
      engine.create('Thread', { topic: 'kept' }, 'Thread-a');
      expect(engine.get('Thread-a')?.fields['topic']).toBe('kept');

      expect(() =>
        engine.transact(() => {
          engine.create('Thread', { topic: 'broken' }, 'Thread-b');
          engine.create('Link', { to: 'nowhere' }, 'Link-b');
          // RYOW sees uncommitted inner writes before throw.
          expect(engine.get('Thread-b')?.fields['topic']).toBe('broken');
          throw new Error('inner handler broke');
        }),
      ).toThrow('inner handler broke');

      // After inner rollback, outer still sees its own writes and no longer sees inner writes.
      expect(engine.get('Thread-a')?.fields['topic']).toBe('kept');
      expect(engine.get('Thread-b')).toBeNull();
      expect(engine.get('Link-b')).toBeNull();
    });
    expect(engine.get('Thread-a')?.fields['topic']).toBe('kept');
    expect(engine.get('Thread-b')).toBeNull();
    expect(engine.admin.stats().commitSeq).toBe(beforeBoth + 1);

    // Outer throw after nested units returned undoes BOTH nested and outer writes (rows-check FORK refusal).
    expect(() =>
      engine.transact(() => {
        engine.transact(() => {
          engine.create('Thread', { topic: 'fork 1' }, 'Thread-f1');
          engine.link('Thread-a', 'parent_of', 'Thread-f1');
        });
        engine.transact(() => {
          engine.create('Thread', { topic: 'fork 2' }, 'Thread-f2');
          engine.link('Thread-a', 'parent_of', 'Thread-f2');
        });
        throw new Error('refused after nested commands returned');
      }),
    ).toThrow('refused after nested commands returned');
    expect(engine.get('Thread-f1')).toBeNull();
    expect(engine.get('Thread-f2')).toBeNull();
    expect(engine.getEdges('Thread-a', { relKind: 'parent_of', dir: 'out' })).toEqual([]);

    // Async callback is refused synchronously and rolls back uncommitted writes.
    let asyncErr: unknown;
    try {
      engine.transact((async () => {
        engine.create('Thread', { topic: 'async-must-rollback' }, 'Thread-async');
      }) as unknown as () => void);
    } catch (err) {
      asyncErr = err;
    }
    expect(isEarsError(asyncErr)).toBe(true);
    expect((asyncErr as EarsError).code).toBe('ASYNC_CALLBACK_FORBIDDEN');
    expect(engine.get('Thread-async')).toBeNull();
  });

  it('does not advance lastCommit on read-only or aborted units and advances by 1 per committing unit', () => {
    const handle = temps.open({ schema: apackContractSchema });
    const engine = createEarsEngine({ database: handle.database });

    const started = engine.admin.stats().commitSeq;

    // Pure read-only units must not commit.
    engine.transact(() => {
      expect(engine.get('Thread-missing')).toBeNull();
    });
    engine.transact(() => {});
    expect(engine.admin.stats().commitSeq).toBe(started);

    // Aborted writing unit must not advance commitSeq.
    expect(() =>
      engine.transact(() => {
        engine.create('Thread', { topic: 'aborted' }, 'Thread-aborted');
        throw new Error('abort');
      }),
    ).toThrow('abort');
    expect(engine.admin.stats().commitSeq).toBe(started);

    // Two nested sub-units inside one outer unit commit once.
    engine.transact(() => {
      engine.transact(() => {
        engine.create('Thread', { topic: 'first' }, 'Thread-1');
      });
      engine.transact(() => {
        engine.create('Thread', { topic: 'second' }, 'Thread-2');
      });
    });
    expect(engine.admin.stats().commitSeq).toBe(started + 1);
  });

  it('reads rows, destroys entities, validates relation endpoints immediately on link, and finds matching relations', () => {
    const handle = temps.open({ schema: apackContractSchema });
    const engine = createEarsEngine({ database: handle.database });

    engine.transact(() => {
      engine.create('Thread', { topic: 'root' }, 'Thread-a');
    });

    // JOIN_AHEAD scenario: linking to a thread not yet created fails immediately where written,
    // aborting its nested handler alone while the outer unit continues and creates the target.
    engine.transact(() => {
      let linkErr: unknown;
      try {
        engine.transact(() => {
          engine.link('Thread-a', 'parent_of', 'Thread-b');
        });
      } catch (err) {
        linkErr = err;
      }
      expect(isEarsError(linkErr)).toBe(true);
      expect((linkErr as EarsError).code).toBe('ENTITY_NOT_FOUND');

      engine.transact(() => {
        engine.create('Thread', { topic: 'created-after' }, 'Thread-b');
      });
    });

    const joined = (from: string, to: string): boolean =>
      engine.getEdges(from, { relKind: 'parent_of', dir: 'out' }).some((edge) => edge.targetId === to);

    expect(joined('Thread-a', 'Thread-b')).toBe(false);
    expect(engine.get('Thread-b')?.fields['topic']).toBe('created-after');

    // Once both endpoints exist, link succeeds and findRelations / getEdges sees it with RYOW.
    engine.transact(() => {
      engine.link('Thread-a', 'parent_of', 'Thread-b');
      expect(joined('Thread-a', 'Thread-b')).toBe(true);
    });
    expect(joined('Thread-a', 'Thread-b')).toBe(true);

    // Destroying an entity removes the row and its incident edges.
    engine.transact(() => {
      engine.destroy('Thread-b');
    });
    expect(engine.get('Thread-b')).toBeNull();
    expect(joined('Thread-a', 'Thread-b')).toBe(false);
  });

  it('reports per-type entity counts (catalog) and delivers live watch updates after commit while callers read immediately', () => {
    const clock = makeFakeClock();
    const handle = temps.open({ schema: apackContractSchema });
    const engine = createEarsEngine({ database: handle.database, clock });

    const seen: number[] = [];
    const watch = engine.query.of('Thread').watchCount((count) => {
      seen.push(count);
    });
    expect(seen).toEqual([0]);

    // Caller reads committed row immediately after transact returns, before watch delivery.
    engine.transact(() => {
      engine.create('Thread', { topic: 'watched' }, 'Thread-a');
    });
    expect(engine.get('Thread-a')?.fields['topic']).toBe('watched');
    expect(engine.admin.stats().typeCounts['Thread']).toBe(1);
    expect(seen).toEqual([0]);

    // Watch settles asynchronously after commit.
    let settled = false;
    engine.watches.onSettled(() => {
      settled = true;
    });
    clock.advance(50);
    expect(settled).toBe(true);
    expect(seen).toEqual([0, 1]);

    // Catalog counts reflect destroys.
    engine.destroy('Thread-a');
    expect(engine.admin.stats().typeCounts['Thread'] ?? 0).toBe(0);
    watch.stop();
  });

  it.fails('[owed to v3] supports idempotent upsert (create-or-update by external ID in one operation)', () => {
    const handle = temps.open({ schema: apackContractSchema });
    const engine = createEarsEngine({ database: handle.database });

    const upsert = requireMethod<UpsertEngine['upsert']>(
      engine,
      'upsert',
      'apack-state store.put() writes rows by (type, id) without branching on prior existence',
    );

    // Creates when absent, updates in place when present, and participates in nested savepoint rollback.
    engine.transact(() => {
      upsert('Thread', 'Thread-a', { topic: 'v1' });
      expect(engine.get('Thread-a')?.fields['topic']).toBe('v1');

      upsert('Thread', 'Thread-a', { topic: 'v2' });
      expect(engine.get('Thread-a')?.fields['topic']).toBe('v2');

      expect(() =>
        engine.transact(() => {
          upsert('Thread', 'Thread-a', { topic: 'rolled-back' });
          expect(engine.get('Thread-a')?.fields['topic']).toBe('rolled-back');
          throw new Error('rollback upsert');
        }),
      ).toThrow('rollback upsert');

      expect(engine.get('Thread-a')?.fields['topic']).toBe('v2');
    });

    expect(engine.get('Thread-a')?.fields['topic']).toBe('v2');
  });

  it.fails(
    '[owed to v3] supports per-watch caughtUp({ soon }) Promise and delivers the commit sequence with each watch update',
    async () => {
      const clock = makeFakeClock();
      const handle = temps.open({ schema: apackContractSchema });
      const engine = createEarsEngine({ database: handle.database, clock });

      const seen: Array<{ readonly count: number; readonly commit: unknown }> = [];
      const watch = engine.query.of('Thread').watchCount(
        ((count: number, commit?: unknown) => {
          seen.push({ count, commit });
        }) as (count: number) => void,
        { minGapMs: 200 },
      );

      const caughtUp = requireMethod<WatchCatchUpHandle['caughtUp']>(
        watch,
        'caughtUp',
        'apack-state and apack-host view subscriptions wait on per-watch caughtUp({ soon }) before releasing a step output',
      );

      engine.create('Thread', { topic: 'first' }, 'Thread-1');
      const expectedCommit = engine.admin.stats().commitSeq;

      const waiting = caughtUp({ soon: true });
      clock.advance(10);
      await waiting;

      expect(seen.at(-1)?.count).toBe(1);
      expect(seen.at(-1)?.commit).toBe(expectedCommit);
      watch.stop();
    },
  );

  it.fails(
    '[owed to v3] does not acquire the writer lock on a unit that performs zero writes (lazy writer acquisition)',
    () => {
      const dir = makeTempDir('elmdb-contract-lazy-writer-');
      const setup = openEngine({ path: dir, schema: apackContractSchema, crossProcessWake: false });
      setup.create('Thread', { topic: 'existing' }, 'Thread-a');
      setup.admin.close();

      // A pure read-only step wrapped in transact() must never take the writer lock —
      // proven directly by running a zero-write transact() on a readOnly handle.
      const ro = openEngine({ path: dir, readOnly: true, crossProcessWake: false });
      openedEngines.push(ro);

      const topic = ro.transact(() => ro.get('Thread-a')?.fields['topic']);
      expect(topic).toBe('existing');
    },
  );
});
