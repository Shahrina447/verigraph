//! Schema ownership lives in the `graphdb` crate; this module remains as the
//! historical import path (`slicer::schema::…`) and re-exports the canonical API.

pub use graphdb::schema::{
    SECONDARY_INDEXES, SECONDARY_INDEX_COUNT, TABLES, create_secondary_indexes,
    database_is_clean, drop_secondary_indexes, init_db, is_semantic_kind,
    migrate_db, refresh_call_counts, tune_read_connection,
};
