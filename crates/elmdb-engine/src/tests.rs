use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use elmdb_sim::{SimClock, SimKvConfig, SimKvStore};
use elmdb_storage::{CommitReceipt, DbFlags, KvBytes, KvMut, KvRead, KvStore, KvWrite, StorageError, SubDbHandle};

use crate::Engine;

#[test]
fn stage1a_txn_ctx_abort_savepoint_breaks_on_underlying_error() {
    struct WrapRw<W> {
        inner: W,
        fail_abort: Arc<AtomicBool>,
        abort_calls: Arc<AtomicUsize>,
    }
    impl<W: KvRead> KvRead for WrapRw<W> {
        type Cursor<'a>
            = W::Cursor<'a>
        where
            Self: 'a;
        fn get(&self, db: SubDbHandle, key: &[u8]) -> std::result::Result<Option<KvBytes<'_>>, StorageError> {
            self.inner.get(db, key)
        }
        fn cursor(&self, db: SubDbHandle) -> std::result::Result<Self::Cursor<'_>, StorageError> {
            self.inner.cursor(db)
        }
        fn entries(&self, db: SubDbHandle) -> std::result::Result<u64, StorageError> {
            self.inner.entries(db)
        }
        fn txnid(&self) -> u64 {
            self.inner.txnid()
        }
        fn open_subdb_existing(
            &self,
            name: &str,
            flags: DbFlags,
        ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
            self.inner.open_subdb_existing(name, flags)
        }
        fn is_integer_key(&self, db: SubDbHandle) -> std::result::Result<bool, StorageError> {
            self.inner.is_integer_key(db)
        }
    }
    impl<W: KvMut> KvMut for WrapRw<W> {
        fn open_subdb(&mut self, name: &str, flags: DbFlags) -> std::result::Result<SubDbHandle, StorageError> {
            self.inner.open_subdb(name, flags)
        }
        fn put(&mut self, db: SubDbHandle, key: &[u8], val: &[u8]) -> std::result::Result<(), StorageError> {
            self.inner.put(db, key, val)
        }
        fn put_no_overwrite(
            &mut self,
            db: SubDbHandle,
            key: &[u8],
            val: &[u8],
        ) -> std::result::Result<bool, StorageError> {
            self.inner.put_no_overwrite(db, key, val)
        }
        fn del(&mut self, db: SubDbHandle, key: &[u8]) -> std::result::Result<bool, StorageError> {
            self.inner.del(db, key)
        }
        fn truncate(&mut self, db: SubDbHandle) -> std::result::Result<(), StorageError> {
            self.inner.truncate(db)
        }
    }
    impl<W: KvWrite> KvWrite for WrapRw<W> {
        fn begin_savepoint(&mut self) -> std::result::Result<u32, StorageError> {
            self.inner.begin_savepoint()
        }
        fn commit_savepoint(&mut self, depth: u32) -> std::result::Result<(), StorageError> {
            self.inner.commit_savepoint(depth)
        }
        fn abort_savepoint(&mut self, depth: u32) -> std::result::Result<(), StorageError> {
            self.abort_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_abort.load(Ordering::SeqCst) {
                return Err(StorageError::Closed);
            }
            self.inner.abort_savepoint(depth)
        }
        fn savepoint_depth(&self) -> u32 {
            self.inner.savepoint_depth()
        }
        fn commit(self) -> std::result::Result<CommitReceipt, StorageError> {
            self.inner.commit()
        }
        fn abort(self) {
            self.inner.abort();
        }
    }
    struct WrapStore {
        inner: SimKvStore,
        fail_abort: Arc<AtomicBool>,
        abort_calls: Arc<AtomicUsize>,
    }
    impl KvStore for WrapStore {
        type RoTxn<'a> = <SimKvStore as KvStore>::RoTxn<'a>;
        type DirectRoTxn<'a> = <SimKvStore as KvStore>::DirectRoTxn<'a>;
        type RwTxn = WrapRw<<SimKvStore as KvStore>::RwTxn>;
        fn lock_scope_id(&self) -> elmdb_storage::locks::LockScopeId {
            self.inner.lock_scope_id()
        }
        fn begin_read(&self) -> std::result::Result<Self::RoTxn<'_>, StorageError> {
            self.inner.begin_read()
        }
        fn with_read<
            R,
            E: From<StorageError>,
            F: for<'a> FnOnce(&Self::DirectRoTxn<'a>) -> std::result::Result<R, E>,
        >(
            &self,
            f: F,
        ) -> std::result::Result<R, E> {
            self.inner.with_read(f)
        }
        fn open_subdb_ro(
            &self,
            txn: &Self::RoTxn<'_>,
            name: &str,
            flags: DbFlags,
        ) -> std::result::Result<Option<SubDbHandle>, StorageError> {
            self.inner.open_subdb_ro(txn, name, flags)
        }
        fn begin_write(&self) -> std::result::Result<Self::RwTxn, StorageError> {
            Ok(WrapRw {
                inner: self.inner.begin_write()?,
                fail_abort: Arc::clone(&self.fail_abort),
                abort_calls: Arc::clone(&self.abort_calls),
            })
        }
        fn sync(&self) -> std::result::Result<(), StorageError> {
            self.inner.sync()
        }
        fn last_txnid(&self) -> std::result::Result<u64, StorageError> {
            self.inner.last_txnid()
        }
        fn page_size(&self) -> usize {
            self.inner.page_size()
        }
    }

    let fail_abort = Arc::new(AtomicBool::new(false));
    let abort_calls = Arc::new(AtomicUsize::new(0));
    let eng = Engine::open(
        WrapStore {
            inner: SimKvStore::new(SimKvConfig::default()),
            fail_abort: Arc::clone(&fail_abort),
            abort_calls: Arc::clone(&abort_calls),
        },
        SimClock::new(1),
    )
    .unwrap();

    let eng = Arc::new(eng);
    let mut ctx = eng.begin_owned_txn().unwrap();
    let guard = ctx.begin_savepoint_guard().unwrap();
    fail_abort.store(true, Ordering::SeqCst);
    drop(guard);
    assert_eq!(
        abort_calls.load(Ordering::SeqCst),
        1,
        "TxnCtx::abort_savepoint must break immediately on abort_savepoint Err"
    );
    drop(ctx);
}
