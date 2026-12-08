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
fn default_index_outputs_json_without_loading_embeddings() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let cache = db_dir.path().join("model-cache");
    fs::write(project.path().join("main.rs"), "fn main() {}\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
        .args(["tool", "index", "main.rs", "--format", "json"])
        .arg("--project-path")
        .arg(project.path())
        .arg("--db-dir")
        .arg(db_dir.path())
        .arg("--embedding-cache-dir")
        .arg(&cache)
        .env_remove("GRAPHLITE_SEMANTIC_SEARCH")
        .env_remove("GRAPHLITE_NO_SEMANTIC_SEARCH")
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
    assert!(!cache.exists());
}

#[test]
fn semantic_search_requires_opt_in_and_legacy_disable_wins() {
    let project = tempfile::tempdir().unwrap();
    for (flags, enable, disable, enabled) in [
        (&[][..], None, None, false),
        (&[], Some("false"), None, false),
        (&[], None, Some("false"), false),
        (&[], Some("true"), Some("false"), true),
        (&["--semantic-search"], None, None, true),
        (&["--no-semantic-search"], Some("true"), None, false),
        (&["--semantic-search"], None, Some("true"), false),
        (
            &["--no-semantic-search", "--semantic-search"],
            None,
            None,
            false,
        ),
        (&[], Some("true"), Some("true"), false),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_graphlite"));
        command
            .args(["tool", "semantic-search", "query", "--format", "json"])
            .args(flags)
            .arg("--db-dir")
            .arg(project.path().join("missing-db"))
            .arg("--project-path")
            .arg(project.path());
        for (key, value) in [
            ("GRAPHLITE_SEMANTIC_SEARCH", enable),
            ("GRAPHLITE_NO_SEMANTIC_SEARCH", disable),
        ] {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), enabled, "{command:?}: {stderr}");
        if enabled {
            assert_eq!(output.stdout, b"[]\n");
        } else {
            assert!(
                stderr.contains("enable it with --semantic-search"),
                "{stderr}"
            );
        }
    }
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
            .args(["--no-semantic-search", "--project-path"])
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
fn invalid_index_target_does_not_create_storage() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = project.path().join("missing-db-dir");
    let output = Command::new(env!("CARGO_BIN_EXE_graphlite"))
        .args([
            "tool",
            "index",
            "missing.rs",
            "--no-semantic-search",
            "--project-path",
        ])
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
            .args(["--no-semantic-search", "--format", "json", "--project-path"])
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
        run(&["callees", "main.rs::caller"])[0]["to_fqn"],
        "main.rs::after"
    );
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
        .arg("--no-semantic-search")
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
