/// <reference types="node" />
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { Database, type DumpReport, type OpenOptions, type Schema } from 'elmdb';
import type { BuildPolicy, DurabilityMode, EarsDatabase } from '../database.ts';
import { createEarsEngine, type AutoMaintainOptions, type EarsEngine } from '../engine.ts';
import { toEarsError, type EarsError } from '../errors.ts';
import type { EarsOperationObserver } from '../observer.ts';
import type { AfterClock, CrossProcessWakeSource, EarsClock } from '../watch.ts';

/** Canonical elmdb v2 on-disk format identifier. */
export const DATABASE_FORMAT = 'elmdb/2';

const DEFAULT_FALLBACK_POLL_MS = 250;

/**
 * Built-in OS filesystem cross-process wake source using non-persistent `fs.watch(dir)`
 * (instant kqueue/inotify/ReadDirectoryChangesW wake on cross-process commits) paired with
 * a low-frequency `.unref()` fallback poll for exotic filesystems. Lazily attached ONLY while
 * watches are active and torn down immediately on last unregister / `close()`.
 */
function createFsCrossProcessWake(dir: string, fallbackPollMs = DEFAULT_FALLBACK_POLL_MS): CrossProcessWakeSource {
  return {
    subscribe(onWake: () => void): () => void {
      let closed = false;
      let scheduled = false;
      let coalesceTimer: ReturnType<typeof setTimeout> | undefined;
      let pollTimer: ReturnType<typeof setInterval> | undefined;
      let watcher: fs.FSWatcher | undefined;

      const trigger = (): void => {
        if (closed || scheduled) return;
        scheduled = true;
        coalesceTimer = setTimeout(() => {
          coalesceTimer = undefined;
          scheduled = false;
          if (!closed) onWake();
        }, 4);
        coalesceTimer.unref?.();
      };

      try {
        watcher = fs.watch(dir, { persistent: false }, (_eventType, filename) => {
          if (closed) return;
          if (
            filename === null
            || filename === undefined
            || filename === 'data'
            || filename === 'lock'
            || String(filename).startsWith('journal-')
            || filename === 'data.mdb'
            || filename === 'synced.v2'
            || String(filename).endsWith('.mdb')
          ) {
            trigger();
          }
        });
        watcher.on('error', () => {
          // Fallback poll continues seamlessly if OS watcher emits an error.
        });
      } catch {
        // Fallback poll handles filesystems where fs.watch is unavailable.
      }

      if (fallbackPollMs > 0) {
        pollTimer = setInterval(() => {
          if (!closed) onWake();
        }, fallbackPollMs);
        pollTimer.unref?.();
      }

      return () => {
        closed = true;
        if (coalesceTimer !== undefined) {
          clearTimeout(coalesceTimer);
          coalesceTimer = undefined;
        }
        if (pollTimer !== undefined) {
          clearInterval(pollTimer);
          pollTimer = undefined;
        }
        if (watcher !== undefined) {
          try {
            watcher.close();
          } catch {
            // Ignore close errors.
          }
          watcher = undefined;
        }
      };
    },
  };
}

/** Options for opening an elmdb v2 database via `@elmdb/ears/database`. */
export interface DatabaseOptions {
  /** Database directory path (created unless `readOnly` is `true`). */
  readonly path: string;
  /** Schema to apply/evolve on open (omitted keeps stored schema; disallowed with `readOnly`). */
  readonly schema?: Schema;
  /** Opens existing database files in strict `MDB_RDONLY` read-only mode. */
  readonly readOnly?: boolean;
  /** Durability mode: `'strict'` (default), `'grouped'`, or `'unsafe'` (ephemeral/tests). */
  readonly durability?: DurabilityMode;
  /** Index build policy: `'deferred'` (default) or `'eager'`. */
  readonly buildPolicy?: BuildPolicy;
  readonly mapSizeBytes?: number;
  readonly maxDbs?: number;
  readonly maxReaders?: number;
  readonly planCacheCapacity?: number;
  readonly watchTurnSliceMs?: number;
  /** Periodic background fsync interval in milliseconds for `'grouped'` durability (`0` disables). */
  readonly groupCommitIntervalMs?: number;
}

/** Options for opening an `EarsEngine` directly in one call. */
export interface OpenEngineOptions extends DatabaseOptions {
  readonly clock?: EarsClock | AfterClock;
  readonly onWatchError?: (error: EarsError) => void;
  readonly observer?: EarsOperationObserver;
  /** Optional cooperative background maintenance scheduler configuration. */
  readonly autoMaintain?: AutoMaintainOptions;
  /**
   * Optional cross-process wake source override. Defaults to the built-in OS directory watcher
   * with fallback polling; pass `false` to disable automatic cross-process wake.
   */
  readonly crossProcessWake?: CrossProcessWakeSource | false;
}

function toNativeOpenOptions(options: DatabaseOptions): OpenOptions {
  const out: OpenOptions = {};
  if (options.readOnly !== undefined) out.readOnly = options.readOnly;
  if (options.schema !== undefined) out.schema = options.schema;
  if (options.durability !== undefined) out.durability = options.durability;
  if (options.buildPolicy !== undefined) out.buildPolicy = options.buildPolicy;
  if (options.mapSizeBytes !== undefined) out.mapSizeBytes = options.mapSizeBytes;
  if (options.maxDbs !== undefined) out.maxDbs = options.maxDbs;
  if (options.maxReaders !== undefined) out.maxReaders = options.maxReaders;
  if (options.planCacheCapacity !== undefined) out.planCacheCapacity = options.planCacheCapacity;
  if (options.watchTurnSliceMs !== undefined) out.watchTurnSliceMs = options.watchTurnSliceMs;
  if (options.groupCommitIntervalMs !== undefined) out.groupCommitIntervalMs = options.groupCommitIntervalMs;
  const raw = options as unknown as Record<string, unknown>;
  if (typeof raw['unsafeTestFeedCapSegments'] === 'number') {
    (out as unknown as Record<string, unknown>)['unsafeTestFeedCapSegments'] = raw['unsafeTestFeedCapSegments'];
  }
  return out;
}

/**
 * Opens an elmdb v2 database at `options.path` and returns it as an `EarsDatabase` with zero casts.
 */
export function openDatabase(options: DatabaseOptions): EarsDatabase {
  try {
    return Database.open(options.path, toNativeOpenOptions(options));
  } catch (error) {
    throw toEarsError(error);
  }
}

/**
 * Opens an elmdb v2 database asynchronously on Node's worker pool.
 */
export async function openDatabaseAsync(options: DatabaseOptions): Promise<EarsDatabase> {
  try {
    return await Database.openAsync(options.path, toNativeOpenOptions(options));
  } catch (error) {
    throw toEarsError(error);
  }
}

/** Opens an elmdb v2 database and wraps it in an `EarsEngine` in a single call. */
export function openEngine(options: OpenEngineOptions): EarsEngine {
  const database = openDatabase(options);
  try {
    const crossProcessWake =
      options.crossProcessWake === false
        ? undefined
        : (options.crossProcessWake ?? createFsCrossProcessWake(database.path));
    return createEarsEngine({
      database,
      ...(options.clock !== undefined && { clock: options.clock }),
      ...(options.onWatchError !== undefined && { onWatchError: options.onWatchError }),
      ...(options.observer !== undefined && { observer: options.observer }),
      ...(options.watchTurnSliceMs !== undefined && { watchTurnSliceMs: options.watchTurnSliceMs }),
      ...(options.autoMaintain !== undefined && { autoMaintain: options.autoMaintain }),
      ...(crossProcessWake !== undefined && { crossProcessWake }),
    });
  } catch (error) {
    try {
      database.close();
    } catch {
      // Preserve original failure.
    }
    throw toEarsError(error);
  }
}

/** Opens an elmdb v2 database asynchronously and wraps it in an `EarsEngine`. */
export async function openEngineAsync(options: OpenEngineOptions): Promise<EarsEngine> {
  const database = await openDatabaseAsync(options);
  try {
    const crossProcessWake =
      options.crossProcessWake === false
        ? undefined
        : (options.crossProcessWake ?? createFsCrossProcessWake(database.path));
    return createEarsEngine({
      database,
      ...(options.clock !== undefined && { clock: options.clock }),
      ...(options.onWatchError !== undefined && { onWatchError: options.onWatchError }),
      ...(options.observer !== undefined && { observer: options.observer }),
      ...(options.watchTurnSliceMs !== undefined && { watchTurnSliceMs: options.watchTurnSliceMs }),
      ...(options.autoMaintain !== undefined && { autoMaintain: options.autoMaintain }),
      ...(crossProcessWake !== undefined && { crossProcessWake }),
    });
  } catch (error) {
    try {
      database.close();
    } catch {
      // Preserve original failure.
    }
    throw toEarsError(error);
  }
}

/** Loads a portable elmdb v2 JSON dump file into a brand-new database directory. */
export function loadDump(dumpFile: string, targetDir: string): DumpReport {
  try {
    return Database.load(dumpFile, targetDir);
  } catch (error) {
    throw toEarsError(error);
  }
}

/** Temporary database handle created by `createTemporaryDatabases()`. */
export interface TemporaryDatabaseHandle {
  readonly path: string;
  readonly database: EarsDatabase;
  dispose(): void;
}

/** Factory for isolated temporary elmdb v2 databases (tests & ephemeral tooling). */
export interface TemporaryDatabases {
  open(options?: Omit<DatabaseOptions, 'path'>): TemporaryDatabaseHandle;
  disposeAll(): void;
}

/**
 * Creates a temporary database registry whose directories are removed on `dispose()`,
 * `disposeAll()`, or best-effort on process exit.
 */
export function createTemporaryDatabases(): TemporaryDatabases {
  const open = new Map<string, EarsDatabase>();
  let listening = false;

  const detach = (): void => {
    if (!listening) return;
    listening = false;
    process.off('exit', atExit);
  };

  const remove = (dir: string): void => {
    const database = open.get(dir);
    if (!database) return;
    open.delete(dir);
    if (open.size === 0) detach();
    let failure: unknown;
    try {
      database.close();
    } catch (error) {
      failure = error;
    }
    try {
      fs.rmSync(dir, { recursive: true, force: true });
    } catch (error) {
      if (failure === undefined) failure = error;
    }
    if (failure !== undefined) throw toEarsError(failure);
  };

  const atExit = (): void => {
    listening = false;
    for (const dir of [...open.keys()]) {
      try {
        remove(dir);
      } catch {
        // Best-effort cleanup at process exit.
      }
    }
  };

  const disposeAll = (): void => {
    const errors: unknown[] = [];
    for (const dir of [...open.keys()]) {
      try {
        remove(dir);
      } catch (error) {
        errors.push(error);
      }
    }
    detach();
    if (errors.length === 1) throw errors[0];
    if (errors.length > 1) throw new AggregateError(errors, 'Failed to dispose multiple temporary databases');
  };

  return {
    open(options?: Omit<DatabaseOptions, 'path'>): TemporaryDatabaseHandle {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ears-v2-'));
      let database: EarsDatabase;
      try {
        database = openDatabase({
          ...options,
          durability: options?.durability ?? 'unsafe',
          buildPolicy: options?.buildPolicy ?? 'eager',
          path: dir,
        });
      } catch (error) {
        fs.rmSync(dir, { recursive: true, force: true });
        throw error;
      }
      open.set(dir, database);
      if (!listening) {
        listening = true;
        process.once('exit', atExit);
      }
      return { path: dir, database, dispose: () => remove(dir) };
    },
    disposeAll,
  };
}
