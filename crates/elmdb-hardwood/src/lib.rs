#![forbid(unsafe_code)]

//! Hardwood storage backend for elmdb v3.
//!
//! Pins `spankyed/hardwood` (`master` @ `82f2845`) and adapts its public door
//! (`Db`, `Snap`, `Tx`, `TxLoading`, `Ranges`, `Seq`, `Durability`) to `elmdb`'s
//! v3 storage seam (`docs/v3/seam.md`).

pub use hardwood::{
    Commit, Db, Durability, Error, Loaded, Loading, Ranges, Row, Sealed, Seq, Snap, Staged, Tx, TxLoading,
};

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn hardwood_door_smoke_open_write_read_unit_and_restored() {
        let dir = tempdir().expect("tempdir");
        let db = Db::open(dir.path()).expect("open hardwood db");
        assert!(db.restored().is_none(), "fresh database must report no recovery");

        let ((), commit) = db
            .write(|tx| {
                tx.put(b"meta", b"k1", b"v1")?;
                // Nested unit rollback must undo its write while outer write commits.
                let _ = tx.unit(|inner| -> Result<(), Error> {
                    inner.put(b"meta", b"rolled_back", b"nope")?;
                    Err(Error::Reserved)
                });
                Ok::<_, Error>(())
            })
            .expect("write");

        let (got, read_seq) = db
            .read(|snap| {
                let k1 = snap.get(b"meta", b"k1")?;
                let rb = snap.get(b"meta", b"rolled_back")?;
                let count = snap.count(b"meta")?;
                Ok::<_, Error>((k1, rb, count))
            })
            .expect("read");

        assert_eq!(read_seq, commit.seq);
        assert_eq!(got.0.as_deref(), Some(&b"v1"[..]));
        assert_eq!(got.1, None);
        assert_eq!(got.2, 1);

        let dur = db.wait_durable(commit.seq).expect("wait_durable");
        assert_eq!(dur, Durability::Durable);

        drop(db);
        let reopened = Db::open(dir.path()).expect("reopen hardwood db");
        assert!(reopened.restored().is_none(), "clean close + reopen must report no recovery");
    }
}
