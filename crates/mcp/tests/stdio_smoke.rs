/// Stdio smoke test for the Verigraph MCP server.
///
/// Spawns the compiled binary, sends JSON-RPC messages over stdio,
/// and asserts the protocol responses are well-formed.
///
/// Run with:
///   cargo test -p mcp --test stdio_smoke
///
/// Requires:
///   - `cargo build --bin verigraph` to have been run first
///   - VERIGRAPH_DB and VERIGRAPH_REPO env vars, or the defaults below
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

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

fn db_path() -> String {
    env::var("VERIGRAPH_DB").unwrap_or_else(|_| {
        workspace_root()
            .join("requests.db")
            .to_string_lossy()
            .into_owned()
    })
}

fn repo_path() -> String {
    env::var("VERIGRAPH_REPO").unwrap_or_else(|_| {
        let home = env::var("HOME").unwrap_or_else(|_| "/home/shahrina-khan".to_string());
        let candidate = format!("{home}/codegraph-bench/repos/requests");
        if std::path::Path::new(&candidate).exists() {
            candidate
        } else {
            workspace_root().to_string_lossy().into_owned()
        }
    })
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

    let db = db_path();
    let repo = repo_path();

    assert!(
        std::path::Path::new(&db).exists(),
        "DB not found at {db}; configure VERIGRAPH_DB or index a repository first."
    );

    let mut child = Command::new(&bin)
        .args(["serve", "--db", &db, "--repo", &repo])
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
    send_msg(stdin, r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"smoke","version":"0.1"}}}"#);
    let init_resp = read_msg(&mut reader);
    let init: serde_json::Value = serde_json::from_str(&init_resp).expect("initialize response is valid JSON");
    assert_eq!(init["id"], 1, "initialize id mismatch");
    assert!(init["result"]["capabilities"]["tools"].is_object(), "tools capability missing");

    // initialized notification (no response expected)
    send_msg(stdin, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    // -----------------------------------------------------------------------
    // 2. tools/list — verify all tools are registered with valid JSON schemas
    // -----------------------------------------------------------------------
    send_msg(stdin, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#);
    let list_resp = read_msg(&mut reader);
    let list: serde_json::Value = serde_json::from_str(&list_resp).expect("tools/list is valid JSON");
    let tool_objs = list["result"]["tools"]
        .as_array()
        .expect("tools array");
    let tools: Vec<String> = tool_objs
        .iter()
        .map(|t| t["name"].as_str().unwrap_or("").to_string())
        .collect();

    let expected_tools = [
        "verigraph_stats",
        "verigraph_slice_context",
        "verigraph_verify_file",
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

    send_msg(stdin, r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"verigraph_stats","arguments":{}}}"#);
    let stats_resp = read_msg(&mut reader);
    let stats: serde_json::Value = serde_json::from_str(&stats_resp).expect("stats response valid JSON");
    let stats_text = stats["result"]["content"][0]["text"].as_str().unwrap_or("{}");
    let stats_data: serde_json::Value =
        serde_json::from_str(stats_text).expect("stats content is JSON");
    for field in ["files", "nodes", "edges", "unresolved", "resolution_rate"] {
        assert!(stats_data.get(field).is_some(), "missing stats field {field}");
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

    // -----------------------------------------------------------------------
    // 3. verigraph_search_symbol — must return at least 1 hit for "send"
    // -----------------------------------------------------------------------
    send_msg(stdin, r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"verigraph_search_symbol","arguments":{"query":"send","limit":5}}}"#);
    let search_resp = read_msg(&mut reader);
    let search: serde_json::Value = serde_json::from_str(&search_resp).expect("search response valid JSON");
    let search_text = search["result"]["content"][0]["text"].as_str().unwrap_or("[]");
    let hits: serde_json::Value = serde_json::from_str(search_text).unwrap_or(serde_json::json!([]));
    assert!(
        hits.as_array().map(|a| !a.is_empty()).unwrap_or(false),
        "verigraph_search_symbol returned no hits for 'send'"
    );

    // -----------------------------------------------------------------------
    // 4. verigraph_slice_context — must return Markdown within token budget
    // -----------------------------------------------------------------------
    send_msg(stdin, r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"verigraph_slice_context","arguments":{"node_id":"src/requests/adapters.py::HTTPAdapter.send","budget":1200,"hops":2}}}"#);
    let slice_resp = read_msg(&mut reader);
    let slice: serde_json::Value = serde_json::from_str(&slice_resp).expect("slice response valid JSON");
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
        assert!(used <= 1200, "reported token usage {used} exceeded budget 1200");
    } else {
        panic!("missing Token budget line in slice_context output");
    }
    // Rough char upper bound including Markdown framing overhead
    assert!(
        slice_text.len() <= 7500,
        "slice_context response exceeded char bound (got {} chars)", slice_text.len()
    );

    // -----------------------------------------------------------------------
    // Cleanup
    // -----------------------------------------------------------------------
    child.kill().ok();
    // Give it a moment to exit cleanly
    std::thread::sleep(Duration::from_millis(100));
    child.wait().ok();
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
        .args(["index", tmp_root.to_str().unwrap(), "--db", db_path.to_str().unwrap()])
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
    send_msg(stdin, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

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
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap_or("");
        last_text = text.to_string();
        if text.contains("src/app.ts::run") {
            found_caller = true;
            break;
        }
    }

    child.kill().ok();
    std::thread::sleep(Duration::from_millis(100));
    child.wait().ok();
    let _ = std::fs::remove_dir_all(&tmp_root);

    assert!(
        found_caller,
        "watcher did not auto-reindex src/app.ts -> src/barrel/math.ts::add within 2.5s. last_text={last_text}"
    );
}
