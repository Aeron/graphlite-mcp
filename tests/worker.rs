use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

fn fixture_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_graphlite"));
    // Keeping user settings out while preserving the runtime environment
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GRAPHLITE_") {
            command.env_remove(name);
        }
    }
    command.env("RUST_LOG", "info");
    command
}

struct ServerProcess {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Receiver<String>,
    log: PathBuf,
    timeout: Duration,
}

impl ServerProcess {
    fn start(project: &Path, db_dir: &Path, log: &Path) -> Self {
        Self::start_in(db_dir, Some(project), db_dir, log)
    }

    fn start_in(cwd: &Path, project: Option<&Path>, db_dir: &Path, log: &Path) -> Self {
        let mut command = Self::command(cwd, project, db_dir);
        command.args(["--no-scan-on-start", "--no-watch"]);
        Self::spawn(command, log, Duration::from_secs(15))
    }

    fn command(cwd: &Path, project: Option<&Path>, db_dir: &Path) -> Command {
        let mut command = fixture_command();
        command.arg("serve").current_dir(cwd);
        if let Some(project) = project {
            command.arg("--project-path").arg(project);
        }
        command.arg("--db-dir").arg(db_dir);
        command
    }

    fn spawn(mut command: Command, log: &Path, timeout: Duration) -> Self {
        let mut child = command
            .arg("--log-file")
            .arg(log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout: rx,
            log: log.to_path_buf(),
            timeout,
        }
    }

    fn initialize(&mut self) {
        self.initialize_with_capabilities(json!({}));
    }

    fn begin_initialize(&mut self, capabilities: Value) -> Value {
        let response = self.request(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": capabilities,
                "clientInfo": { "name": "worker-test", "version": "1" }
            }
        }));
        assert_eq!(
            response["result"]["protocolVersion"], "2025-06-18",
            "{response}"
        );
        assert_eq!(response["result"]["serverInfo"]["name"], "graphlite");
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        response
    }

    fn initialize_with_capabilities(&mut self, capabilities: Value) {
        self.begin_initialize(capabilities);
        self.list_tools(json!({}));
    }

    fn list_tools(&mut self, params: Value) -> Value {
        let response = self.request(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": params
        }));
        assert!(response["result"]["tools"].is_array(), "{response}");
        response["result"]["tools"].clone()
    }

    fn request(&mut self, request: Value) -> Value {
        let id = request["id"].clone();
        self.send(request);
        loop {
            let response = self.receive();
            assert!(
                response.get("method").is_none(),
                "unexpected server request: {response}"
            );
            if response.get("id") == Some(&id) {
                return response;
            }
        }
    }

    fn assert_project(&self, expected: &Path) {
        let log = fs::read_to_string(&self.log).unwrap();
        assert!(
            log.lines()
                .any(|line| line.contains("connected to shared worker")
                    && line.contains(expected.to_str().unwrap())),
            "{log}"
        );
    }

    fn receive(&self) -> Value {
        let line = self
            .stdout
            .recv_timeout(self.timeout)
            .unwrap_or_else(|error| {
                let log = fs::read_to_string(&self.log).unwrap_or_default();
                panic!("failed to receive MCP message: {error}\n{log}")
            });
        serde_json::from_str(&line).unwrap()
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        serde_json::to_writer(&mut *stdin, &message).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn shutdown(&mut self) {
        self.stdin.take();
        let status = self.wait_for_exit();
        assert!(status.success(), "server exited with {status}");
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        for _ in 0..100 {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                self.child.take();
                return status;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("server did not exit; stdin open: {}", self.stdin.is_some());
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn explicit_project_does_not_request_roots() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("explicit.log");
    let mut server = ServerProcess::start(project.path(), db_dir.path(), &log);
    server.initialize_with_capabilities(json!({"roots": {"listChanged": true}}));
}

#[test]
fn legacy_client_selects_advertised_root() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("roots.log");
    let mut server = ServerProcess::start_in(db_dir.path(), None, db_dir.path(), &log);
    server.begin_initialize(json!({"roots": {}}));
    let request = server.receive();
    assert_eq!(request["method"], "roots/list", "{request}");
    server.send(json!({
        "jsonrpc": "2.0", "id": request["id"], "result": {
            "roots": [{"uri": format!("file://{}", project.path().display())}]
        }
    }));
    server.list_tools(json!({}));
    server.assert_project(project.path());
    server.shutdown();
}

#[test]
fn unanswered_roots_allow_listing_without_forwarding_a_cancelled_call() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log_path = db_dir.path().join("unanswered-roots.log");
    let mut command = ServerProcess::command(project.path(), None, db_dir.path());
    command.args(["--no-scan-on-start", "--no-watch"]);
    command.env("RUST_LOG", "info,rmcp::service=debug");
    let mut server = ServerProcess::spawn(command, &log_path, Duration::from_secs(30));
    server.begin_initialize(json!({"roots": {}}));
    let request = server.receive();
    assert_eq!(request["method"], "roots/list", "{request}");

    server.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "graph_stats", "arguments": {}}
    }));
    server.send(json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 3}
    }));
    server.list_tools(json!({}));
    server.assert_project(&project.path().canonicalize().unwrap());

    // Waiting for the cancelled handler to finish before counting worker calls
    for _ in 0..100 {
        let log = fs::read_to_string(&log_path).unwrap();
        if log.contains("dropping response for cancelled request") {
            let calls = log
                .lines()
                .filter(|line| line.contains("received request") && line.contains("graph_stats"))
                .count();
            assert_eq!(
                calls, 1,
                "only the proxy should receive graph_stats:\n{log}"
            );
            server.shutdown();
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("cancelled handler did not finish");
}

#[test]
fn modern_client_uses_explicit_project_or_cwd_without_roots() {
    let cwd = tempfile::tempdir().unwrap();
    let cwd_path = cwd.path().canonicalize().unwrap();
    let project = tempfile::tempdir().unwrap();
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {"roots": {}}
    });
    for explicit in [None, Some(project.path())] {
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let log = db_dir.path().join("modern.log");
        let mut server = ServerProcess::start_in(cwd.path(), explicit, db_dir.path(), &log);
        if explicit.is_none() {
            let response = server.request(json!({
                "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta}
            }));
            assert!(
                response["result"]["supportedVersions"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("2026-07-28")),
                "{response}"
            );
            assert!(!db_dir.path().join("worker.sock").exists());
        }
        server.list_tools(json!({"_meta": meta}));
        let response = server.request(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"_meta": meta, "name": "graph_stats", "arguments": {}}
        }));
        assert!(
            response["result"]["content"][0]["text"].is_string()
                && response["result"]["isError"] != true,
            "{response}"
        );
        server.assert_project(explicit.unwrap_or(&cwd_path));
        server.shutdown();
    }
}

#[test]
fn concurrent_modern_requests_share_the_worker_connection_deadline() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let lock = fs::File::create(db_dir.path().join("worker.lock")).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    let log = db_dir.path().join("deadline.log");
    let mut server = ServerProcess::start(project.path(), db_dir.path(), &log);
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    for id in 10..13 {
        server.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/list", "params": {"_meta": meta}
        }));
    }

    let mut ids = Vec::new();
    for _ in 10..13 {
        let line = server
            .stdout
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("requests waited for serial worker connection deadlines");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["error"]["code"], -32603, "{response}");
        ids.push(response["id"].as_u64().unwrap());
    }
    ids.sort_unstable();
    assert_eq!(ids, [10, 11, 12]);

    drop(lock);
    server.list_tools(json!({"_meta": meta}));
    server.shutdown();
}

fn call(server: &mut ServerProcess, name: &str, arguments: Value) -> Value {
    let response = server.request(json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }));
    assert_ne!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{response}"));
    serde_toon::from_str(text).unwrap_or_else(|error| panic!("{name}: {error}: {text}"))
}

#[test]
fn stats_distinguish_skipped_and_failed_startup() {
    for (scan, expected) in [(false, "skipped"), (true, "failed")] {
        let project = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir_in("/tmp").unwrap();
        fs::write(project.path().join("a.rs"), "fn good() {}").unwrap();
        fs::write(project.path().join("legacy.py"), [0xff]).unwrap();
        let mut command = ServerProcess::command(db.path(), Some(project.path()), db.path());
        command.arg("--no-watch");
        if !scan {
            command.arg("--no-scan-on-start");
        }
        let mut server = ServerProcess::spawn(
            command,
            &db.path().join("startup.log"),
            Duration::from_secs(15),
        );
        server.initialize();
        let start = Instant::now();
        loop {
            let stats = call(&mut server, "graph_stats", json!({}));
            if stats["startup"] != "pending" {
                assert_eq!(stats["startup"], expected, "{stats}");
                assert_eq!(stats["calls_current"], true);
                assert_eq!(stats["total_files"], usize::from(scan));
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(20));
        }
        server.shutdown();
    }
}

#[test]
fn startup_and_watcher_maintain_graph() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let db = db_dir.path();
    let worker_log = db.join("worker.log");
    fs::write(project.path().join("startup.rs"), "fn startup() {}\n").unwrap();

    let wait_for_symbol = |server: &mut ServerProcess, name| {
        let fqn = format!("{name}.rs::{name}");
        let start = Instant::now();
        while call(server, "graph_find", json!({"name": name}))[0]["fqn"] != fqn {
            assert!(start.elapsed() < Duration::from_secs(5), "missing {fqn}");
            thread::sleep(Duration::from_millis(20));
        }
    };

    let command = ServerProcess::command(db, Some(project.path()), db);
    let mut worker = ServerProcess::spawn(command, &worker_log, Duration::from_secs(15));
    worker.begin_initialize(json!({}));
    assert_eq!(worker.list_tools(json!({})).as_array().unwrap().len(), 9);
    wait_for_symbol(&mut worker, "startup");
    fs::write(project.path().join("watched.rs"), "fn watched() {}\n").unwrap();
    wait_for_symbol(&mut worker, "watched");
    assert_eq!(
        call(&mut worker, "graph_index", json!({}))["total_files"],
        2
    );
    worker.shutdown();
}

#[test]
fn partial_index_publishes_calls_even_on_retry() {
    let project = tempfile::tempdir().unwrap();
    let db = tempfile::tempdir_in("/tmp").unwrap();
    let mut server = ServerProcess::start(project.path(), db.path(), &db.path().join("scan.log"));
    server.initialize();
    let source = project.path().join("a.rs");
    fs::write(&source, "fn caller() { first(); } fn first() {}").unwrap();
    call(&mut server, "graph_index", json!({}));
    fs::write(&source, "fn caller() { second(); } fn second() {}").unwrap();
    fs::write(project.path().join("legacy.py"), [0xff]).unwrap();
    for force in [true, false] {
        let response = server.request(json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "graph_index", "arguments": {"force": force}}
        }));
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(response.to_string().contains("index scan incomplete"));
        let calls = call(&mut server, "graph_callees", json!({"fqn": "a.rs::caller"}));
        assert_eq!(calls["callees"][0]["to_fqn"], "a.rs::second");
    }
    server.shutdown();
}

#[test]
fn mcp_force_index_reparses_same_timestamp_source() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let source = project.path().join("source.rs");
    fs::write(&source, "fn before() {}\n").unwrap();
    let mtime = source.metadata().unwrap().modified().unwrap();
    let mut server = ServerProcess::start(
        project.path(),
        db_dir.path(),
        &db_dir.path().join("force.log"),
    );
    server.initialize();

    let mut call = |id, name, arguments| {
        let response = server.request(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }));
        let result = &response["result"];
        assert!(
            result.is_object() && result["isError"] != true,
            "{response}"
        );
        result["content"][0]["text"].as_str().unwrap().to_owned()
    };
    call(3, "graph_index", json!({}));
    fs::write(&source, "fn after() {}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    assert!(!call(4, "graph_find", json!({"name": "after"})).contains("source.rs::after"));
    call(
        5,
        "graph_index",
        json!({"path": "source.rs", "force": true}),
    );
    assert!(call(6, "graph_find", json!({"name": "after"})).contains("source.rs::after"));
}

#[test]
fn file_symbols_share_normalized_path_and_keep_scope() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let file = "server::impl.rs";
    let source = project.path().join(file);
    fs::write(
        &source,
        "struct Server;\nimpl Server {\n    fn run() {}\n}\n",
    )
    .unwrap();
    let cli_file_symbols = || {
        let output = fixture_command()
            .args(["tool", "file-symbols", "--format", "json"])
            .arg(&source)
            .arg("--project-path")
            .arg(project.path())
            .arg("--db-dir")
            .arg(db_dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let empty = json!({"file": file, "symbols": []});
    assert_eq!(cli_file_symbols(), empty);

    let mut server = ServerProcess::start(
        project.path(),
        db_dir.path(),
        &db_dir.path().join("file-symbols.log"),
    );
    server.initialize();
    let mut call = |id, name, arguments| {
        let response = server.request(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }));
        let result = &response["result"];
        assert!(
            result.is_object() && result["isError"] != true,
            "{response}"
        );
        serde_toon::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(call(3, "graph_file_symbols", json!({"file": file})), empty);
    call(4, "graph_index", json!({}));
    let listing = call(5, "graph_file_symbols", json!({"file": source}));
    assert_eq!(
        listing,
        json!({
            "file": file,
            "symbols": [
                {"symbol": "Server", "kind": "struct", "line": 1},
                {"symbol": "Server::run", "kind": "method", "line": 3},
            ],
        })
    );
    let fqn = format!(
        "{}::{}",
        listing["file"].as_str().unwrap(),
        listing["symbols"][1]["symbol"].as_str().unwrap()
    );
    assert_eq!(call(6, "graph_find", json!({"name": "run"}))[0]["fqn"], fqn);
    server.shutdown();
    assert_eq!(cli_file_symbols(), listing);
}

#[test]
fn cli_and_mcp_report_navigation_truncation() {
    use std::fmt::Write;

    let project = tempfile::tempdir().unwrap();
    let db = tempfile::tempdir_in("/tmp").unwrap();
    let mut source = String::from("fn target() {}\n");
    for i in 0..250 {
        writeln!(source, "fn caller{i:03}() {{ target(); }}").unwrap();
    }
    fs::write(project.path().join("wide.rs"), source).unwrap();
    let cli = |args: &[&str]| {
        let output = fixture_command()
            .args(["tool", "--format", "json", "--project-path"])
            .arg(project.path())
            .arg("--db-dir")
            .arg(db.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let target = "wide.rs::target";
    assert_eq!(
        cli(&["callers", target]),
        json!({"callers": [], "truncated": false})
    );

    let mut server = ServerProcess::start(project.path(), db.path(), &db.path().join("wide.log"));
    server.initialize();
    call(&mut server, "graph_index", json!({}));
    for (tool, mcp, fqn) in [
        ("callers", "graph_callers", target),
        ("callees", "graph_callees", "wide.rs"),
    ] {
        let listing = call(&mut server, mcp, json!({"fqn": fqn}));
        assert_eq!(listing[tool].as_array().unwrap().len(), 250);
        assert_eq!(listing["truncated"], true);
        assert_eq!(cli(&[tool, fqn]), listing);
    }
    let neighbors = call(&mut server, "graph_neighbors", json!({"fqn": target}));
    assert_eq!(neighbors["incoming_truncated"], true);
    assert_eq!(neighbors["outgoing_truncated"], false);
    assert_eq!(cli(&["neighbors", target]), neighbors);
    let filtered = call(
        &mut server,
        "graph_neighbors",
        json!({"fqn": target, "kind": "calls"}),
    );
    assert_eq!(filtered["incoming"].as_array().unwrap().len(), 250);
    assert_eq!(filtered["incoming_truncated"], false);

    let traversal = call(
        &mut server,
        "graph_traverse",
        json!({"fqn": target, "direction": "in"}),
    );
    let nodes = traversal["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 250);
    assert_eq!(nodes[0]["depth"], 0);
    assert!(nodes[1..].iter().all(|node| node["depth"] == 1));
    assert_eq!(traversal["edges"].as_array().unwrap().len(), 249);
    assert_eq!(traversal["truncated"], true);
    assert_eq!(cli(&["traverse", target, "--direction", "in"]), traversal);
    server.shutdown();
}

#[test]
fn rejected_project_exits_without_stdin_eof_and_releases_worker() {
    let project = tempfile::tempdir().unwrap();
    let invalid_root = project.path().join("not-a-directory");
    fs::write(&invalid_root, "").unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("rejected.log");
    let mut server = ServerProcess::start(&invalid_root, db_dir.path(), &log);
    server.begin_initialize(json!({}));

    let message = server.stdout.recv_timeout(Duration::from_secs(5)).unwrap();
    let message: Value = serde_json::from_str(&message).unwrap();
    assert_eq!(message["method"], "notifications/message");
    assert!(
        message["params"]["data"]
            .as_str()
            .unwrap()
            .contains("shared worker rejected project"),
        "{message}"
    );
    assert_eq!(server.wait_for_exit().code(), Some(1));
    assert!(!db_dir.path().join("worker.sock").exists());
    assert!(db_dir.path().join("worker.lock").exists());

    let mut restarted = ServerProcess::start(project.path(), db_dir.path(), &log);
    restarted.initialize();
    restarted.shutdown();
}

#[test]
fn fresh_database_directory_with_log_is_private() {
    let project = tempfile::tempdir().unwrap();
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let db_dir = temp.path().join("db");
    let log = db_dir.join("logs/worker.log");
    let mut server = ServerProcess::start_in(project.path(), Some(project.path()), &db_dir, &log);
    server.initialize();

    for path in [&db_dir, &db_dir.join("logs")] {
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    }
    assert!(log.is_file());
    server.shutdown();
}

#[test]
fn shutdown_removes_socket_and_allows_restart() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("shutdown.log");
    let socket = db_dir.path().join("worker.sock");
    let lock = db_dir.path().join("worker.lock");

    for _ in 0..2 {
        let mut server = ServerProcess::start(project.path(), db_dir.path(), &log);
        server.initialize();
        assert!(socket.exists());
        assert!(lock.exists());

        server.shutdown();
        assert!(!socket.exists(), "worker left its socket after shutdown");
        assert!(lock.exists(), "removing lock path breaks election safety");
    }

    let path = db_dir.path().to_path_buf();
    db_dir.close().unwrap();
    assert!(!path.exists(), "test left its database directory behind");
}

#[test]
fn proxies_share_worker_and_promote_after_worker_exit() {
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log_a = db_dir.path().join("a.log");
    let log_b = db_dir.path().join("b.log");

    let mut first = ServerProcess::start(project_a.path(), db_dir.path(), &log_a);
    first.initialize();
    let mut second = ServerProcess::start(project_b.path(), db_dir.path(), &log_b);
    second.initialize();

    let first_log = fs::read_to_string(&log_a).unwrap();
    let second_log = fs::read_to_string(&log_b).unwrap();
    assert_eq!(first_log.matches("shared worker elected").count(), 1);
    assert_eq!(first_log.matches("shared project opened").count(), 2);
    assert_eq!(second_log.matches("shared worker elected").count(), 0);
    assert_eq!(second_log.matches("shared project opened").count(), 0);

    first.kill();
    let is_successful_stats = |response: &Value| {
        response["result"]["isError"] == false
            && response["result"]["content"][0]["text"].is_string()
    };
    let mut response = Value::Null;
    for id in 10..15 {
        response = second.request(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "graph_stats", "arguments": {} }
        }));
        if is_successful_stats(&response) {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        is_successful_stats(&response),
        "proxy never recovered after worker exit: {response}"
    );

    let second_log = fs::read_to_string(&log_b).unwrap();
    assert_eq!(second_log.matches("shared worker elected").count(), 1);
}
