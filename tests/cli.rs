use std::{fs, process::Command};

#[test]
fn help_and_version_use_graphlite_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("Usage: graphlite "), "{help}");

    // Checking the version name independently of the Cargo package name
    let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("graphlite {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn index_outputs_json() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    fs::write(project.path().join("main.rs"), "fn main() {}\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
        .args(["tool", "index", "main.rs", "--format", "json"])
        .arg("--project-path")
        .arg(project.path())
        .arg("--db-dir")
        .arg(db_dir.path())
        .env("RUST_LOG", "trace")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());

    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["total_files"], 1);
    assert_eq!(value["calls_current"], true);
    assert!(value.get("startup").is_none());
}

#[test]
fn text_escapes_filename_controls_but_json_keeps_the_fqn() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let path = "a\u{85}b.rs";
    fs::write(project.path().join(path), "fn example() {}\n").unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
            .arg("tool")
            .args(args)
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
        String::from_utf8(output.stdout).unwrap()
    };
    run(&["index"]);
    let text = run(&["find", "example"]);
    assert!(!text.contains('\u{85}'));
    assert!(text.contains(r"a\\u{85}b.rs::example"), "{text}");
    let json =
        serde_json::from_str::<serde_json::Value>(&run(&["find", "example", "--format", "json"]))
            .unwrap();
    assert_eq!(json[0]["fqn"], format!("{path}::example"));
}

#[test]
fn file_keys_keep_backslashes_distinct_during_lookup_and_scoped_pruning() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let nested = "a/b.rs";
    let flat = r"a\b.rs";
    fs::create_dir(project.path().join("a")).unwrap();
    fs::write(project.path().join(nested), "fn nested() {}").unwrap();
    fs::write(project.path().join(flat), "fn flat() {}").unwrap();

    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
            .args(["tool", "--format", "json", "--db-dir"])
            .arg(db_dir.path())
            .args(args)
            .current_dir(project.path())
            .env_remove("GRAPHLITE_PROJECT_PATH")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let root = project.path().canonicalize().unwrap();
    assert_eq!(
        run(&["index", "--project-path", &format!("{}/", root.display())])["total_files"],
        2
    );
    for (file, symbol) in [(nested, "nested"), (flat, "flat")] {
        let outline = run(&["file-symbols", file]);
        assert_eq!(outline["file"], file);
        assert_eq!(outline["symbols"][0]["symbol"], symbol);
    }

    fs::remove_file(project.path().join(nested)).unwrap();
    assert_eq!(run(&["index", "a"])["total_files"], 1);
    assert_eq!(run(&["find", "flat"])[0]["fqn"], format!("{flat}::flat"));
    assert_eq!(run(&["find", "nested"]), serde_json::json!([]));
}

#[test]
fn limited_find_and_hubs_keep_fqn_order_after_forced_index() {
    let project = tempfile::tempdir().unwrap();
    let db = tempfile::tempdir().unwrap();
    for file in ["c.rs", "b.rs", "a.rs"] {
        fs::write(project.path().join(file), "fn run() {}\n").unwrap();
    }
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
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
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    for index in [&["index"][..], &["index", "a.rs", "--force"]] {
        run(index);
        for args in [
            &["find", "run", "--limit", "2"][..],
            &["hubs", "--top-n", "2"],
        ] {
            let result = run(args);
            let fqns: Vec<_> = result
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["fqn"].as_str().unwrap())
                .collect();
            assert_eq!(fqns, ["a.rs::run", "b.rs::run"]);
        }
    }
}

#[test]
fn invalid_index_target_does_not_create_storage() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = project.path().join("missing-db-dir");
    let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
        .args(["tool", "index", "missing.rs", "--project-path"])
        .arg(project.path())
        .arg("--db-dir")
        .arg(&db_dir)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("path not found"));
    assert!(!db_dir.exists());
}

#[test]
fn forced_index_repairs_same_timestamp_edits() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let source = project.path().join("main.rs");
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
            .arg("tool")
            .args(args)
            .args(["--format", "json", "--project-path"])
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
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };

    fs::write(&source, "fn caller() { before(); } fn before() {}\n").unwrap();
    let mtime = source.metadata().unwrap().modified().unwrap();
    run(&["index"]);
    fs::write(&source, "fn caller() { after(); } fn after() {}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    assert_eq!(source.metadata().unwrap().modified().unwrap(), mtime);

    run(&["index"]);
    assert_eq!(run(&["find", "after"]), serde_json::json!([]));
    run(&["index", "main.rs", "--force"]);
    assert_eq!(run(&["find", "after"])[0]["fqn"], "main.rs::after");
    assert_eq!(
        run(&["callees", "main.rs::caller"])["callees"][0]["to_fqn"],
        "main.rs::after"
    );
}

#[test]
fn partial_index_publishes_calls_even_on_retry() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_graphlite"))
            .arg("tool")
            .args(args)
            .args(["--format", "json", "--project-path"])
            .arg(project.path())
            .arg("--db-dir")
            .arg(db_dir.path())
            .output()
            .unwrap()
    };
    let source = project.path().join("a.rs");
    fs::write(&source, "fn caller() { first(); } fn first() {}").unwrap();
    assert!(run(&["index"]).status.success());
    fs::write(&source, "fn caller() { second(); } fn second() {}").unwrap();
    fs::write(project.path().join("legacy.py"), [0xff]).unwrap();
    for args in [&["index", "--force"][..], &["index"]] {
        let output = run(args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("index scan incomplete"));
        let output = run(&["callees", "a.rs::caller"]);
        let calls: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(calls["callees"][0]["to_fqn"], "a.rs::second");
    }
}

#[test]
fn tool_writes_logs_to_explicit_file() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let log_file = project.path().join("graphlite.log");
    fs::write(project.path().join("main.rs"), "fn main() {}\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
        .args(["tool", "index", "main.rs", "--format", "json"])
        .arg("--project-path")
        .arg(project.path())
        .arg("--db-dir")
        .arg(db_dir.path())
        .arg("--log-file")
        .arg(&log_file)
        .env("RUST_LOG", "info")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());

    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["total_files"], 1);

    let logs = fs::read_to_string(log_file).unwrap();
    assert!(logs.contains("starting project scan"), "{logs}");
}
