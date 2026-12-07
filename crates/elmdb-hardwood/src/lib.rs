#![forbid(unsafe_code)]

//! Hardwood storage backend for elmdb v3.
//!
//! Pins `spankyed/hardwood` (`master` @ `82f2845`) and adapts its public door
//! (`Db`, `Snap`, `Tx`, `TxLoading`, `Ranges`, `Seq`, `Durability`) to `elmdb`'s
//! v3 storage seam (`docs/v3/seam.md`).

pub mod durability;
pub mod error;
pub mod kv;
pub mod layout;
pub mod replace;
pub mod store;

pub use durability::{DurabilityCallback, DurabilityWaitHandle};
pub use error::HardwoodError;
pub use hardwood::{
    Commit, Db, Durability, Error, Loaded, Loading, Ranges, Row, Sealed, Seq, Snap, Staged, Tx, TxLoading,
};
pub use kv::{HardwoodCursor, HardwoodSnapTxn, HardwoodWriteTxn, SubDbRegistry};
pub use layout::{
    HARDWOOD_DATA_MAGIC, HARDWOOD_FORMAT_VERSION, HARDWOOD_HEADER_BYTES, INDEX_TREE_PREFIX, MAX_JS_SAFE_EPOCH,
    MAX_JS_SAFE_SEQ_U64, MAX_TREE_NAME_BYTES, META_FEED_DELETED_THROUGH, META_FORMAT_VERSION, META_REPLACEMENT_EPOCH,
    META_TREE_MANIFEST, PRIMARY_TREES, TREE_ADJ_BY_KIND, TREE_ADJ_IN, TREE_ADJ_OUT, TREE_BLOBS, TREE_CATALOG,
    TREE_COUNTERS, TREE_EMBEDDINGS, TREE_ENTITIES, TREE_EXT_ID, TREE_FEED, TREE_META, TREE_REF_IN, TREE_REL_BLOBS,
    TREE_RELATIONS, TREE_SEQUENCES, TREE_TYPE_LIST, decode_meta_u64, decode_tree_manifest, encode_meta_u64,
    encode_tree_manifest, index_tree_name, js_safe_to_seq, seq_from_be_bytes, seq_to_be_bytes, seq_to_js_safe,
    seq_to_u64, u64_to_seq, validate_tree_name,
};
pub use replace::{
    BackupReceipt, NamedTreeRows, ReplaceReceipt, register_dynamic_trees_tx, unregister_dynamic_trees_tx,
};
pub use store::{HardwoodOpenReport, HardwoodStore, OpenMode, RestoredInfo};
