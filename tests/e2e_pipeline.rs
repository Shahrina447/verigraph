use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

#[test]
fn verification_baseline_unions_live_callers() {
    let repo = temp_repo("baseline-live");
    let db_path = repo.join("test.db");
    fs::write(repo.join("a.py"), "def helper(value):\n    return value\n").unwrap();
    fs::write(
        repo.join("b.py"),
        "from a import helper\n\ndef old_caller():\n    return helper(1)\n",
    )
    .unwrap();

    let conn = Connection::open(&db_path).unwrap();
    slicer::schema::init_db(&conn).unwrap();
    indexer::index_repository(&conn, &repo).unwrap();
    resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();
    graphdb::reset_verification_baseline(&conn).unwrap();

    fs::write(
        repo.join("b.py"),
        "def old_caller_removed():\n    return 0\n",
    )
    .unwrap();
    fs::write(
        repo.join("c.py"),
        "from a import helper\n\ndef new_caller():\n    return helper(1)\n",
    )
    .unwrap();
    fs::write(
        repo.join("a.py"),
        "def helper(value, required):\n    return value + required\n",
    )
    .unwrap();

    indexer::index_repository(&conn, &repo).unwrap();
    resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();

    let report = verifier::verify_file(&conn, &repo, "a.py").unwrap();
    assert_eq!(report.status, "fail");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == "arity_mismatch" && diagnostic.file == "c.py"),
        "expected live caller in c.py to be checked, got {:?}",
        report.diagnostics
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn new_file_is_added_to_baseline_without_basing_its_imports() {
    let repo = temp_repo("baseline-new-file");
    let db_path = repo.join("test.db");
    fs::write(repo.join("a.py"), "def existing():\n    return 1\n").unwrap();

    let conn = Connection::open(&db_path).unwrap();
    slicer::schema::init_db(&conn).unwrap();
    indexer::index_repository(&conn, &repo).unwrap();
    resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();
    graphdb::reset_verification_baseline(&conn).unwrap();

    fs::write(
        repo.join("new_file.py"),
        "from a import missing\ndef created():\n    return missing()\n",
    )
    .unwrap();
    indexer::index_file(&conn, &repo, "new_file.py", 1).unwrap();
    resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();
    graphdb::snapshot_verification_baseline_for_file(&conn, "new_file.py").unwrap();

    let report = verifier::verify_file(&conn, &repo, "new_file.py").unwrap();
    assert_eq!(report.status, "fail");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == "broken_import"),
        "new-file imports must remain new rather than entering the baseline"
    );

    let baseline_node_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM verification_baseline_nodes
             WHERE file_path='new_file.py' AND kind != 'file'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(baseline_node_count, 1);

    let baseline_import_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM verification_baseline_imports WHERE file_path='new_file.py'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(baseline_import_count, 0);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn edit_sequences_match_full_rebuild() {
    let repo = temp_repo("edit-sequence");
    fs::write(repo.join("a.py"), "def helper(value):\n    return value\n").unwrap();
    fs::write(
        repo.join("b.py"),
        "from a import helper\n\ndef main():\n    return helper(1)\n",
    )
    .unwrap();

    let incremental = repo.join("incremental.db");
    let conn = Connection::open(&incremental).unwrap();
    slicer::schema::init_db(&conn).unwrap();
    indexer::index_repository(&conn, &repo).unwrap();
    resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();

    for step in 0..12 {
        let source = if step % 3 == 0 {
            format!("def helper(value, extra{step}):\n    return value\n")
        } else if step % 3 == 1 {
            format!("# edit {step}\ndef helper(value):\n    return value\n")
        } else {
            format!("def helper(value):\n    return value + {step}\n")
        };
        fs::write(repo.join("a.py"), source).unwrap();
        indexer::index_repository(&conn, &repo).unwrap();
        resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();

        let full = repo.join(format!("full-{step}.db"));
        let full_conn = Connection::open(&full).unwrap();
        slicer::schema::init_db(&full_conn).unwrap();
        indexer::index_repository(&full_conn, &repo).unwrap();
        resolver::resolve_edges_with_repo(&full_conn, Some(&repo)).unwrap();

        let incremental_edges: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT s.qualified_name,d.qualified_name,e.kind
                 FROM edges e JOIN nodes s ON s.id=e.src_id JOIN nodes d ON d.id=e.dst_id
                 ORDER BY s.qualified_name,d.qualified_name,e.kind",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let full_edges: Vec<(String, String, String)> = full_conn
            .prepare(
                "SELECT s.qualified_name,d.qualified_name,e.kind
                 FROM edges e JOIN nodes s ON s.id=e.src_id JOIN nodes d ON d.id=e.dst_id
                 ORDER BY s.qualified_name,d.qualified_name,e.kind",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            incremental_edges, full_edges,
            "incremental graph differed from full rebuild at step {step}"
        );
        let _ = fs::remove_file(full);
    }

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn incremental_reindex_preserves_dependents() {
    let repo = temp_repo("incremental");
    let db_path = repo.join("test.db");
    fs::write(repo.join("a.py"), "def helper():\n    return 1\n").unwrap();
    fs::write(
        repo.join("b.py"),
        "from a import helper\n\ndef main():\n    return helper()\n",
    )
    .unwrap();

    let conn = Connection::open(&db_path).unwrap();
    slicer::schema::init_db(&conn).unwrap();
    indexer::index_repository(&conn, &repo).unwrap();
    resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();

    fs::write(
        repo.join("a.py"),
        "# comment only\ndef helper():\n    return 1\n",
    )
    .unwrap();
    indexer::index_repository(&conn, &repo).unwrap();
    resolver::resolve_edges_with_repo(&conn, Some(&repo)).unwrap();

    let edge_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM edges e
             JOIN nodes s ON s.id=e.src_id
             JOIN nodes d ON d.id=e.dst_id
             WHERE s.file_path='b.py' AND d.file_path='a.py' AND e.kind='calls'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(edge_count > 0, "incremental reindex lost the caller edge");

    let _ = fs::remove_dir_all(&repo);
}

fn temp_repo(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("verigraph_e2e_{label}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn e2e_index_resolve_fts_and_verify() {
    let repo = temp_repo("pipeline");
    let db_path = repo.join("test.db");

    // Create synthetic Python package
    fs::create_dir_all(repo.join("pkg/sub")).unwrap();
    fs::write(repo.join("pkg/__init__.py"), "").unwrap();
    fs::write(repo.join("pkg/sub/__init__.py"), "").unwrap();

    fs::write(
        repo.join("pkg/shared.py"),
        "def helper():\n    return 42\n\nclass Greeter:\n    def hello(self):\n        return helper()\n",
    )
    .unwrap();

    fs::write(
        repo.join("pkg/sub/caller.py"),
        "from ..shared import helper, Greeter\n\ndef run():\n    Greeter.hello()\n    return helper()\n",
    )
    .unwrap();

    // 1. Open DB, init schema, index + resolve
    let conn = Connection::open(&db_path).unwrap();
    slicer::schema::init_db(&conn).unwrap();

    indexer::index_repository(&conn, &repo).unwrap();
    resolver::resolve_edges(&conn).unwrap();
    slicer::schema::refresh_call_counts(&conn).unwrap();

    // 2. Assert relative import call edge exists
    let calls: Vec<(String, String)> = conn
        .prepare("SELECT src_id, dst_id FROM edges WHERE kind = 'calls'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    assert!(
        calls
            .iter()
            .any(|(s, d)| s.contains("caller.py::run") && d.contains("shared.py::helper")),
        "expected relative-import call edge run -> helper, got: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(s, d)| s.contains("caller.py::run") && d.contains("shared.py::Greeter.hello")),
        "expected imported class-method call edge run -> Greeter.hello, got: {calls:?}"
    );

    // 3. Verify broken-caller detection catches removed symbol BEFORE re-indexing
    fs::write(
        repo.join("pkg/shared.py"),
        "def helper_v2():\n    return 99\n\nclass Greeter:\n    def hello(self):\n        return helper_v2()\n",
    )
    .unwrap();

    let report = verifier::verify_file(&conn, &repo, "pkg/shared.py").unwrap();
    assert!(
        report.status == "fail"
            && report.diagnostics.iter().any(|d| {
                matches!(d.kind.as_str(), "removed_callee" | "renamed_export")
                    && d.file.ends_with("caller.py")
            }),
        "expected verifier to flag removed helper() referenced by caller.py, got {:?}",
        report.diagnostics
    );

    // 4. Re-index and verify FTS has no stale row for 'helper'
    indexer::index_repository(&conn, &repo).unwrap();
    // NOTE: a bare MATCH 'helper' also matches the surviving helper_v2 node
    // (the FTS tokenizer splits helper_v2 into helper + v2), so assert on the
    // exact node_id of the removed symbol instead.
    let stale_fts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_fts WHERE node_id = 'pkg/shared.py::helper'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    assert_eq!(
        stale_fts, 0,
        "expected 0 stale kb_fts rows for deleted 'helper'"
    );

    // Stronger invariant: exactly one kb_fts row per indexed non-file node,
    // i.e. re-indexing leaves no duplicates and no orphans.
    let (fts_rows, symbol_nodes): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM kb_fts),
                    (SELECT COUNT(*) FROM nodes WHERE kind != 'file')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        fts_rows, symbol_nodes,
        "kb_fts row count should match indexed symbol node count"
    );

    let _ = fs::remove_dir_all(&repo);
}
