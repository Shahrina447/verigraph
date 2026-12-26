use std::path::Path;

use rusqlite::Connection;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let db_path = args.next().expect("usage: resolve_existing_db <db> <repo>");
    let repo_path = args.next().expect("usage: resolve_existing_db <db> <repo>");
    let conn = Connection::open(db_path)?;
    let stats = resolver::resolve_edges_with_repo(&conn, Some(Path::new(&repo_path)))?;

    println!("Resolved calls: {}", stats.resolved_calls);
    println!("Resolved imports: {}", stats.resolved_imports);
    println!("Resolved inherits: {}", stats.resolved_inherits);
    println!("Dropped calls/inherkaky its: {}", stats.dropped_external_or_ambiguous);
    println!("External/builtin skipped: {}", stats.external_skipped);
    println!("Dropped builtins: {}", stats.dropped_builtin);
    println!("Dropped ambiguous: {}", stats.dropped_ambiguous);
    println!("Dropped unknown receiver: {}", stats.dropped_unknown_receiver);
    Ok(())
}
