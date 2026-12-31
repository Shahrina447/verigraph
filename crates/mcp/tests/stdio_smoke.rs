/// Stdio smoke test for the Verigraph MCP server.
///
/// Spawns the compiled binary, sends JSON-RPC messages over stdio,
/// and asserts the protocol responses are well-formed.
///
/// Run with:
///   cargo test -p mcp --test stdio_smoke
///
/// The test creates a temporary repository by default and indexes it into the
/// OS application-data database. It can instead use:
///   - `cargo build --bin verigraph` to have been run first
///   - VERIGRAPH_DB and VERIGRAPH_REPO environment overrides
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

fn workspace_root() -> std::path::PathBuf {
    let manifest = env!("CARGO_MANIFEST_DIR");
    std::path::Path::new(manifest)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn binary_path() -> std::path::PathBuf {
    workspace_root().join("target/debug/verigraph")
}

fn user_data_dir() -> PathBuf {
    if let Some(path) = env::var_os("VERIGRAPH_DATA_DIR") {
        return PathBuf::from(path);
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(path) = env::var_os("LOCALAPPDATA") {
            return PathBuf::from(path).join("verigraph").join("data");
        }
        if let Some(home) = env::var_os("USERPROFILE") {
            return PathBuf::from(home)
                .join("AppData")
                .join("Local")
                .join("verigraph")
                .join("data");
        }
        PathBuf::from("C:\\")
    }

    #[cfg(target_os = "macos")]
    {
        env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| {
                home.join("Library")
                    .join("Application Support")
                    .join("verigraph")
            })
            .unwrap_or_else(env::temp_dir)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .map(|path| path.join("verigraph"))
            .or_else(|| {
                env::var_os("HOME").map(|home| {
                    PathBuf::from(home)
                        .join(".local")
                        .join("share")
                        .join("verigraph")
                })
            })
            .unwrap_or_else(env::temp_dir)
    }
}

fn default_db_path(repo: &Path) -> PathBuf {
    let canonical_repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in canonical_repo.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    user_data_dir()
        .join("repos")
        .join(format!("repo-{hash:016x}.db"))
}

fn db_path(repo: &Path) -> String {
    env::var("VERIGRAPH_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| default_db_path(repo))
        .to_string_lossy()
        .into_owned()
}

fn repo_path() -> String {
    env::var("VERIGRAPH_REPO").unwrap_or_else(|_| {
        workspace_root()
            .join("test-fixtures")
            .join("requests-smoke")
            .to_string_lossy()
            .into_owned()
    })
}

fn create_smoke_repo() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let repo = env::temp_dir().join(format!(
        "verigraph_mcp_smoke_{}_{}",
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(repo.join("src/requests")).unwrap();
    std::fs::write(
        repo.join("src/requests/adapters.py"),
        "class HTTPAdapter:\n    def send(self):\n        return True\n",
    )
    .unwrap();
    repo
}

/// Send a newline-delimited JSON-RPC message over MCP stdio.
fn send_msg(stdin: &mut impl Write, msg: &str) {
    let body = msg.trim();
    writeln!(stdin, "{body}").unwrap();
    stdin.flush().unwrap();
}

/// Read one newline-delimited JSON-RPC response line (skipping blank lines).
fn read_msg(reader: &mut impl BufRead) -> String {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF while reading MCP response");
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
}

#[test]
fn test_mcp_smoke() {
    let bin = binary_path();
    assert!(
        bin.exists(),
        "Binary not found at {bin:?}. Run `cargo build --bin verigraph` first."
    );

    let synthetic_repo = env::var_os("VERIGRAPH_REPO").is_none();
    let repo = if synthetic_repo {
        create_smoke_repo()
    } else {
        PathBuf::from(repo_path())
    };
    let repo = repo.canonicalize().unwrap_or(repo);
    let db = db_path(&repo);

    let mut index_args = vec!["index".to_string(), repo.to_string_lossy().into_owned()];
    if let Some(explicit_db) = env::var_os("VERIGRAPH_DB") {
        index_args.push("--db".to_string());
        index_args.push(explicit_db.to_string_lossy().into_owned());
    }
    let index_status = Command::new(&bin)
        .args(index_args)
        .status()
        .expect("failed to run verigraph index");
    assert!(index_status.success(), "verigraph index failed");

    let mut child = Command::new(&bin)
        .args(["serve", "--db", &db, "--repo", repo.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn verigraph binary");

    let stdin = child.stdin.as_mut().unwrap();
    // Wrap stdout in a BufReader using a byte-level reader
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    // -----------------------------------------------------------------------
    // 1. initialize
    // -----------------------------------------------------------------------
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"smoke","version":"0.1"}}}"#,
    );
    let init_resp = read_msg(&mut reader);
    let init: serde_json::Value =
        serde_json::from_str(&init_resp).expect("initialize response is valid JSON");
    assert_eq!(init["id"], 1, "initialize id mismatch");
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "tools capability missing"
    );

    // initialized notification (no response expected)
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );

    // -----------------------------------------------------------------------
    // 2. tools/list — verify all tools are registered with valid JSON schemas
    // -----------------------------------------------------------------------
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
    );
    let list_resp = read_msg(&mut reader);
    let list: serde_json::Value =
        serde_json::from_str(&list_resp).expect("tools/list is valid JSON");
    let tool_objs = list["result"]["tools"].as_array().expect("tools array");
    let tools: Vec<String> = tool_objs
        .iter()
        .map(|t| t["name"].as_str().unwrap_or("").to_string())
        .collect();

    let expected_tools = [
        "verigraph_stats",
        "verigraph_slice_context",
        "verigraph_verify_file",
        "verigraph_reset_verification_baseline",
        "verigraph_search_symbol",
        "verigraph_trace_callers",
        "verigraph_trace_callees",
        "verigraph_reindex_file",
        "verigraph_find_dead_code",
        "verigraph_find_hotspots",
    ];
    for tool in &expected_tools {
        assert!(
            tools.contains(&tool.to_string()),
            "missing tool: {tool}. registered tools: {tools:?}"
        );
    }

    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"verigraph_stats","arguments":{}}}"#,
    );
    let stats_resp = read_msg(&mut reader);
    let stats: serde_json::Value =
        serde_json::from_str(&stats_resp).expect("stats response valid JSON");
    let stats_text = stats["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("{}");
    let stats_data: serde_json::Value =
        serde_json::from_str(stats_text).expect("stats content is JSON");
    for field in ["files", "nodes", "edges", "unresolved", "resolution_rate"] {
        assert!(
            stats_data.get(field).is_some(),
            "missing stats field {field}"
        );
    }

    for tool_obj in tool_objs {
        let name = tool_obj["name"].as_str().unwrap_or("<unnamed>");
        let schema = &tool_obj["inputSchema"];
        assert!(
            schema.is_object(),
            "tool {name} inputSchema is not an object: {schema:?}"
        );
        assert_eq!(
            schema["type"].as_str(),
            Some("object"),
            "tool {name} inputSchema.type must be 'object': {schema:?}"
        );
        assert!(
            schema["properties"].is_object(),
            "tool {name} inputSchema.properties must be an object: {schema:?}"
        );
    }

    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"verigraph_reset_verification_baseline","arguments":{}}}"#,
    );
    let reset_resp = read_msg(&mut reader);
    let reset: serde_json::Value =
        serde_json::from_str(&reset_resp).expect("baseline reset response valid JSON");
    assert_eq!(reset["id"], 10);
    assert_eq!(
        reset["result"]["content"][0]["text"].as_str(),
        Some(r#"{"status":"baseline_reset"}"#)
    );

    // -----------------------------------------------------------------------
    // 3. verigraph_search_symbol — must return at least 1 hit for "send"
    // -----------------------------------------------------------------------
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"verigraph_search_symbol","arguments":{"query":"send","limit":5}}}"#,
    );
    let search_resp = read_msg(&mut reader);
    let search: serde_json::Value =
        serde_json::from_str(&search_resp).expect("search response valid JSON");
    let search_text = search["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("[]");
    let hits: serde_json::Value =
        serde_json::from_str(search_text).unwrap_or(serde_json::json!([]));
    assert!(
        hits.as_array().map(|a| !a.is_empty()).unwrap_or(false),
        "verigraph_search_symbol returned no hits for 'send'"
    );

    // -----------------------------------------------------------------------
    // 4. verigraph_slice_context — must return Markdown within token budget
    // -----------------------------------------------------------------------
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"verigraph_slice_context","arguments":{"node_id":"src/requests/adapters.py::HTTPAdapter.send","budget":1200,"hops":2}}}"#,
    );
    let slice_resp = read_msg(&mut reader);
    let slice: serde_json::Value =
        serde_json::from_str(&slice_resp).expect("slice response valid JSON");
    let slice_text = slice["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        slice_text.contains("Verigraph Context Slice"),
        "slice_context did not return expected Markdown header"
    );
    // Verify reported token usage is within the 1200-token budget
    if let Some(budget_line) = slice_text.lines().find(|l| l.contains("Token budget:")) {
        let used: usize = budget_line
            .split("**Token budget:**")
            .nth(1)
            .and_then(|s| s.trim().split('/').next())
            .and_then(|s| s.trim().parse().ok())
            .expect("parseable Token budget line");
        assert!(
            used <= 1200,
            "reported token usage {used} exceeded budget 1200"
        );
    } else {
        panic!("missing Token budget line in slice_context output");
    }
    // Rough char upper bound including Markdown framing overhead
    assert!(
        slice_text.len() <= 7500,
        "slice_context response exceeded char bound (got {} chars)",
        slice_text.len()
    );

    // -----------------------------------------------------------------------
    // Cleanup
    // -----------------------------------------------------------------------
    child.kill().ok();
    // Give it a moment to exit cleanly
    std::thread::sleep(Duration::from_millis(100));
    child.wait().ok();

    if synthetic_repo {
        let canonical_path = repo.to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&repo);
        let db = PathBuf::from(&db);
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(format!("{}-wal", db.display()));
        let _ = std::fs::remove_file(format!("{}-shm", db.display()));
        let registry = user_data_dir().join("registry.db");
        if registry.exists()
            && let Ok(conn) = rusqlite::Connection::open(registry)
        {
            let _ = conn.execute(
                "DELETE FROM projects WHERE canonical_path = ?1",
                rusqlite::params![canonical_path],
            );
        }
    }
}

#[test]
fn test_mcp_watch_live_reindex() {
    let bin = binary_path();
    assert!(
        bin.exists(),
        "Binary not found at {bin:?}. Run `cargo build --bin verigraph` first."
    );

    let tmp_root = env::temp_dir().join(format!("verigraph_watch_smoke_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    std::fs::create_dir_all(tmp_root.join("src/barrel")).unwrap();

    std::fs::write(
        tmp_root.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/*"]}}}"#,
    )
    .unwrap();
    std::fs::write(
        tmp_root.join("src/barrel/math.ts"),
        "export function add(a: number, b: number): number { return a + b; }\n",
    )
    .unwrap();
    std::fs::write(
        tmp_root.join("src/barrel/index.ts"),
        "export * from './math';\n",
    )
    .unwrap();
    std::fs::write(
        tmp_root.join("src/app.ts"),
        "import { add } from '@app/barrel';\nexport function run(): number { return 0; }\n",
    )
    .unwrap();

    let db_path = tmp_root.join("watch.db");
    let index_status = Command::new(&bin)
        .args([
            "index",
            tmp_root.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
        ])
        .status()
        .expect("failed to run verigraph index");
    assert!(index_status.success(), "verigraph index failed");

    let mut child = Command::new(&bin)
        .args([
            "serve",
            "--db",
            db_path.to_str().unwrap(),
            "--repo",
            tmp_root.to_str().unwrap(),
            "--watch",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn verigraph serve --watch");

    let stdin = child.stdin.as_mut().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"watch-smoke","version":"0.1"}}}"#,
    );
    let _ = read_msg(&mut reader);
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );

    // Give notify watcher a brief moment to register inotify watches
    std::thread::sleep(Duration::from_millis(150));

    // Edit src/app.ts on disk to call `add(1, 2)` via `@app/barrel` -> `export * from './math'`
    std::fs::write(
        tmp_root.join("src/app.ts"),
        "import { add } from '@app/barrel';\nexport function run(): number { return add(1, 2); }\n",
    )
    .unwrap();

    // Poll verigraph_trace_callers without calling verigraph_reindex_file
    let mut found_caller = false;
    let mut last_text = String::new();
    for attempt in 0..10 {
        std::thread::sleep(Duration::from_millis(250));
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"verigraph_trace_callers","arguments":{{"node_id":"src/barrel/math.ts::add","depth":1}}}}}}"#,
            attempt + 10
        );
        send_msg(stdin, &req);
        let resp = read_msg(&mut reader);
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        last_text = text.to_string();
        if text.contains("src/app.ts::run") {
            found_caller = true;
            break;
        }
    }

    child.kill().ok();
    std::thread::sleep(Duration::from_millis(100));
    child.wait().ok();
    let canonical_path = tmp_root.to_string_lossy().replace('\\', "/");
    let _ = std::fs::remove_dir_all(&tmp_root);
    let registry = user_data_dir().join("registry.db");
    if registry.exists()
        && let Ok(conn) = rusqlite::Connection::open(registry)
    {
        let _ = conn.execute(
            "DELETE FROM projects WHERE canonical_path = ?1",
            rusqlite::params![canonical_path],
        );
    }

    assert!(
        found_caller,
        "watcher did not auto-reindex src/app.ts -> src/barrel/math.ts::add within 2.5s. last_text={last_text}"
    );
}

#[test]
fn test_mcp_watch_new_file_baseline_keeps_import_diagnostics() {
    let bin = binary_path();
    assert!(
        bin.exists(),
        "Binary not found at {bin:?}. Run `cargo build --bin verigraph` first."
    );

    let tmp_root = env::temp_dir().join(format!("verigraph_watch_baseline_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    std::fs::create_dir_all(tmp_root.join("src")).unwrap();
    std::fs::write(
        tmp_root.join("src/existing.py"),
        "def existing():\n    return 1\n",
    )
    .unwrap();

    let db_path = tmp_root.join("watch.db");
    let index_status = Command::new(&bin)
        .args([
            "index",
            tmp_root.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
        ])
        .status()
        .expect("failed to run verigraph index");
    assert!(index_status.success(), "verigraph index failed");

    let mut child = Command::new(&bin)
        .args([
            "serve",
            "--db",
            db_path.to_str().unwrap(),
            "--repo",
            tmp_root.to_str().unwrap(),
            "--watch",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn verigraph serve --watch");

    let stdin = child.stdin.as_mut().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"watch-baseline","version":"0.1"}}}"#,
    );
    let _ = read_msg(&mut reader);
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );

    std::thread::sleep(Duration::from_millis(150));
    std::fs::write(
        tmp_root.join("src/new_file.py"),
        "from src.existing import missing\ndef created():\n    return missing()\n",
    )
    .unwrap();

    let mut found_broken_import = false;
    let mut last_verify_text = String::new();
    for attempt in 0..12 {
        std::thread::sleep(Duration::from_millis(250));
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"verigraph_verify_file","arguments":{{"file_path":"src/new_file.py"}}}}}}"#,
            attempt + 10
        );
        send_msg(stdin, &req);
        let resp = read_msg(&mut reader);
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        last_verify_text = text.to_string();
        if text.contains("broken_import") {
            found_broken_import = true;
            break;
        }
    }

    child.kill().ok();
    std::thread::sleep(Duration::from_millis(100));
    child.wait().ok();
    let canonical_path = tmp_root.to_string_lossy().replace('\\', "/");
    let _ = std::fs::remove_dir_all(&tmp_root);
    let registry = user_data_dir().join("registry.db");
    if registry.exists()
        && let Ok(conn) = rusqlite::Connection::open(registry)
    {
        let _ = conn.execute(
            "DELETE FROM projects WHERE canonical_path = ?1",
            rusqlite::params![canonical_path],
        );
    }

    assert!(
        found_broken_import,
        "watcher-created file import was added to the verification baseline. last_text={last_verify_text}"
    );
}

#[test]
fn test_mcp_watch_fixed_caller_does_not_use_stale_baseline() {
    let bin = binary_path();
    assert!(
        bin.exists(),
        "Binary not found at {bin:?}. Run `cargo build --bin verigraph` first."
    );

    let tmp_root = env::temp_dir().join(format!("verigraph_watch_fixed_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    std::fs::create_dir_all(&tmp_root).unwrap();
    std::fs::write(
        tmp_root.join("a.py"),
        "def target(value):\n    return value\n",
    )
    .unwrap();
    std::fs::create_dir_all(tmp_root.join("pkg")).unwrap();
    std::fs::write(
        tmp_root.join("pkg/caller.py"),
        "from a import target\ndef run():\n    return target(1)\n",
    )
    .unwrap();

    let db_path = tmp_root.join("watch.db");
    let index_status = Command::new(&bin)
        .args([
            "index",
            tmp_root.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
        ])
        .status()
        .expect("failed to run verigraph index");
    assert!(index_status.success(), "verigraph index failed");

    let mut child = Command::new(&bin)
        .args([
            "serve",
            "--db",
            db_path.to_str().unwrap(),
            "--repo",
            tmp_root.to_str().unwrap(),
            "--watch",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn verigraph serve --watch");

    let stdin = child.stdin.as_mut().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"watch-fixed","version":"0.1"}}}"#,
    );
    let _ = read_msg(&mut reader);
    send_msg(
        stdin,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );
    std::thread::sleep(Duration::from_millis(150));

    std::fs::write(
        tmp_root.join("a.py"),
        "def replacement(value):\n    return value\n",
    )
    .unwrap();
    std::fs::write(
        tmp_root.join("pkg/caller.py"),
        "from a import replacement\ndef run():\n    return replacement(1)\n",
    )
    .unwrap();

    let mut passed = false;
    let mut last_verify_text = String::new();
    for attempt in 0..12 {
        std::thread::sleep(Duration::from_millis(250));
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"verigraph_verify_file","arguments":{{"file_path":"a.py"}}}}}}"#,
            attempt + 10
        );
        send_msg(stdin, &req);
        let resp = read_msg(&mut reader);
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        last_verify_text = text.to_string();
        if text.contains(r#""status": "pass""#) {
            passed = true;
            break;
        }
    }

    child.kill().ok();
    std::thread::sleep(Duration::from_millis(100));
    child.wait().ok();
    let canonical_path = tmp_root.to_string_lossy().replace('\\', "/");
    let _ = std::fs::remove_dir_all(&tmp_root);
    let registry = user_data_dir().join("registry.db");
    if registry.exists()
        && let Ok(conn) = rusqlite::Connection::open(registry)
    {
        let _ = conn.execute(
            "DELETE FROM projects WHERE canonical_path = ?1",
            rusqlite::params![canonical_path],
        );
    }
    assert!(
        passed,
        "watcher retained stale baseline caller diagnostics. last_text={last_verify_text}"
    );
}
