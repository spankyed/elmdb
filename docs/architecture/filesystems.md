# Filesystem support and coverage

Status: as-built policy and evidence boundary for **elmdb v2**. This is a support policy and an evidence boundary, not a universal filesystem certification.

## Supported operating envelope

Keep a writable open database on a local filesystem that provides coherent shared memory mappings, working interprocess locks, atomic same-filesystem publication, and the synchronization operations requested by elmdb (`fsync`/`fdatasync` + parent directory sync).

### Read-only mounts (`EROFS` / immutable volumes)

Unlike v1, **elmdb v2 supports opening databases on genuinely read-only filesystems (`EROFS`) without writing any lock or sidecar file**:

- Opening with `read_only: true` opens `hardwood` in read-only mode without creating any lock or sidecar files (`crates/elmdb-hardwood/src/kv_store/mod.rs`, `crates/elmdb-hardwood/src/store.rs`).
- All read queries, point lookups, `stats()`, `check()`, `backup_into()`, and `dump()` work on read-only mounts; any write attempt is refused immediately with `ErrorCode::ReadOnly`.
- Real Linux read-only bind-mount verification runs in CI via `scripts/check-read-only-mount.py` and `crates/elmdb/tests/read_only_mount.rs`.

### Crash durability and automatic recovery

- elmdb v3 delegates crash durability and epoch recovery to `hardwood` (`crates/elmdb-hardwood/src/store.rs`, `crates/elmdb-hardwood/src/durability.rs`), exposing explicit asynchronous durability confirmation via `wait_durable_async` / `admin.waitDurable(seq)`.
- On recovery after an unclean shutdown, `hardwood` automatically replays the durable journal prefix and reports any cut-short tail via `OpenReport.restored` (`Db::restored()`).
- Cross-process watch wakeups in `@elmdb/ears` use hardwood's native `on_found_elsewhere` / `wait_for_commit` wake channel (`Database.registerFoundElsewhere` in `packages/ears/src/database/database.ts`), falling back to a non-writing directory watch only on `readOnly` handles so readers require zero write permissions in the database directory.

### Unsupported live-database filesystems

An OS appearing in the CI matrix does not establish support for every filesystem available on that OS. Network-mounted live databases (including NFS/SMB), cloud-synchronized live database directories, and removable-media configurations are outside the validated operating envelope. A filesystem that accepts a syscall has not thereby demonstrated crash durability, correct remote locking, or coherent shared mappings.

### Atomic publication for backups, dumps, and loads

Backup, dump, and load destinations must support the operation's write and synchronization contract (`crates/elmdb/src/fs_publish.rs`, `crates/elmdb/src/dump.rs`):

- **Loads (`dump::load`)** build the new database in a sibling staging directory, fsync files and directories, and publish it via `atomic_publish_dir_new` (atomic `rename(2)` on Unix, native move on Windows, refusing pre-existing targets). Existing targets are never overwritten and partial directories are never exposed at the final path.
- **Dumps (`dump::dump`)** stream into a sibling temporary staging file, flush and `sync_all()` the file, publish it via `atomic_publish_file_no_overwrite` (`fs::hard_link` with `OpenOptions::create_new` copy + `sync_all` fallback when hard links are unsupported), and sync the parent directory (`crates/elmdb/src/dump.rs`, `crates/elmdb/src/fs_publish.rs`). On failure, the staging file is cleaned up automatically.
- **Backups (`backup_into`)** write a live compacted LMDB copy (`mdb_env_copyfd2` / `MDB_CP_COMPACT`) into a staging directory alongside a verified `synced.v2`, then atomically replace or publish the backup directory (`atomic_publish_dir_replace` using `swap_dirs_atomic` with a staged-rename fallback, `crates/elmdb/src/fs_publish.rs`). Callers must exclusively own the backup destination against other processes.

For an untested storage destination, create and verify a complete backup or dump on validated local storage, then transfer the closed artifact. Restore onto local storage and verify with `elmdb check` before switching the application.

## What the tests establish

| Configuration | Evidence | Limit |
|---|---|---|
| Linux glibc/musl, x64/arm64, CI runner/container local storage | Rust, Node, and `@elmdb/ears` suites, DST/model/crash suites, publication checks | Exact mount types/options are not recorded as a certified filesystem matrix |
| macOS arm64/x64, CI runner local storage | Functional suites, POSIX-semaphore dead-writer recovery (`crates/elmdb/tests/multiprocess_stress.rs`), native publication, process/worker teardown | No general APFS-volume, external-disk, or hardware power-loss guarantee |
| Windows x64, CI runner local storage | Functional suites, `MDB_RDONLY` + `copy_compacted` + backup-attribute publication checks | No general NTFS/exFAT/SMB or hardware power-loss guarantee |
| Linux real read-only bind mount (`scripts/check-read-only-mount.py`) | `read_only: true` open succeeds on `EROFS` without creating `lock.mdb` or `synced.v2.lock`; writes return `READ_ONLY`; negative-control mutation fails | Tests read-only mount safety, not network-storage compatibility |
| Injected publication fallback paths (`crates/elmdb/src/fs_publish.rs`, `crates/elmdb/src/db/tests.rs`) | `swap_dirs_atomic` staged-rename fallback and `hard_link` → `create_new` copy fallback work and refuse collisions | No actual NFS/SMB server exercised |
| Linux, LazyFS at a pinned commit (`.github/workflows/lossy-filesystem.yml`, `crates/elmdb/tests/power_loss.rs`) | Drops unsynced writes (`clear-cache`), persists unsynced data without meta (`torn-seq` proving Grouped durable pin + automatic reboot rollback), and tears data-file writes (`torn-op`), paired with negative controls that must fail | Single Linux FUSE fault-injection model; no physical disk-controller cache or macOS/Windows power cut |
| NFS, SMB, exFAT, and cloud-synchronized directories | No dedicated deployment test record | Unvalidated; not advertised as supported live-database storage |

`SIGKILL` tests establish process-crash behavior under the tested host (including macOS dead-writer semaphore recovery). They do not emulate disk-controller caches, server failover, or a disconnected network mount. Power loss is modelled in `crates/elmdb-sim` DST and replayed via LazyFS in `crates/elmdb/tests/power_loss.rs`.

## Adding a supported configuration

Record OS/kernel, filesystem/server/protocol versions, mount options, architecture, storage/cache assumptions, and elmdb revision. Run interprocess reader/writer and lock-registration tests, publication/collision tests, sync-failure handling, dump/load and backup/replacement verification, and bounded crash/reopen tests. Include disconnect/reconnect or failover behavior where relevant. Demonstrate negative assertions on disposable mutations or controlled failures.

Keep distinct evidence for an open database, backup publication, dump publication, and restoration; passing one does not establish the others. Record what was actually tested and any unavailable failure modes before broadening support.
