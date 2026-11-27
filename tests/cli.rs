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
fn tool_json_output_omits_logs() {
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
