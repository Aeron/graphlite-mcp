use std::{fs, process::Command};

#[test]
fn tool_json_output_omits_logs() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    fs::write(project.path().join("main.rs"), "fn main() {}\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_graphlite-mcp"))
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
}

#[test]
fn tool_writes_logs_to_explicit_file() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let log_file = project.path().join("graphlite.log");
    fs::write(project.path().join("main.rs"), "fn main() {}\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_graphlite-mcp"))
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
