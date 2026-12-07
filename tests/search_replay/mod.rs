use std::{collections::BTreeSet, env, thread, time::Instant};

use serde::Deserialize;

use super::{Command, Duration, Path, ServerProcess, Value, fs, json};

const MODEL: &str = "jina-embeddings-v2-base-code";
const SAMPLES: usize = 5;

#[derive(Deserialize)]
struct Corpus {
    repo: String,
    commit: String,
    language: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    class: String,
    query: String,
    accept: Vec<String>,
}

#[test]
#[ignore = "requires pinned checkouts and the cached Jina model"]
fn semantic_search_replay() {
    let sources = env::var_os("GRAPHLITE_REPLAY_CORPUS").expect("set GRAPHLITE_REPLAY_CORPUS");
    let sources = Path::new(&sources).canonicalize().unwrap();
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let mut corpora: Vec<Corpus> =
        serde_json::from_str(include_str!("search_replay.json")).unwrap();
    if let Ok(repo) = env::var("GRAPHLITE_REPLAY_REPO") {
        corpora.retain(|corpus| corpus.repo == repo);
        assert!(!corpora.is_empty(), "unknown replay repo: {repo}");
    }
    for corpus in corpora {
        let project = temp.path().join(&corpus.repo);
        let source = sources.join(&corpus.repo);
        let cloned = Command::new("git")
            .args([
                "-c",
                "advice.detachedHead=false",
                "clone",
                "--quiet",
                "--local",
            ])
            .args([&source, &project])
            .status()
            .unwrap();
        assert!(cloned.success(), "could not clone {}", source.display());
        let revision = output(
            Command::new("git")
                .arg("rev-parse")
                .arg("HEAD")
                .current_dir(&project),
        );
        assert_eq!(
            revision, corpus.commit,
            "wrong revision for {}",
            corpus.repo
        );

        for semantic in [false, true] {
            let db = tempfile::tempdir_in(temp.path()).unwrap();
            let start = Instant::now();
            let mut server = start_worker(&project, db.path(), semantic);
            let stats = call(&mut server, "graph_index", json!({}));
            let cold_index_ms = millis(start.elapsed());
            let indexed_rss_kib = rss_kib(&server);
            validate_corpus(&mut server, &corpus, &stats);
            server.shutdown();
            let db_bytes = fs::read_dir(db.path())
                .unwrap()
                .map(|entry| entry.unwrap())
                .filter(|entry| entry.file_name().to_string_lossy().contains(".db"))
                .map(|entry| entry.metadata().unwrap().len())
                .sum::<u64>();

            let start = Instant::now();
            let mut server = start_worker(&project, db.path(), semantic);
            let tool = if semantic {
                "graph_semantic_search"
            } else {
                "graph_find"
            };
            let args = if semantic {
                json!({"query": corpus.cases[0].query, "limit": 10})
            } else {
                json!({"name": corpus.cases[0].accept[0].rsplit("::").next().unwrap(), "limit": 10})
            };
            let first_call = Instant::now();
            call(&mut server, tool, args.clone());
            let first_call_ms = millis(first_call.elapsed());
            let restart_to_first_result_ms = millis(start.elapsed());
            let mut warm_find_ms = Vec::new();
            if semantic {
                rank(&mut server, &corpus);
            } else {
                for _ in 0..corpus.cases.len() * SAMPLES {
                    let start = Instant::now();
                    call(&mut server, tool, args.clone());
                    warm_find_ms.push(millis(start.elapsed()));
                }
            }
            let warm_rss_kib = rss_kib(&server);
            let watcher_edit_ms = watcher_edit(&server, &project, &corpus.language, semantic);
            server.shutdown();
            println!(
                "{}",
                json!({
                    "repo": corpus.repo, "semantic": semantic, "stats": stats,
                    "cold_index_ms": cold_index_ms, "indexed_rss_kib": indexed_rss_kib,
                    "db_bytes": db_bytes, "first_call_ms": first_call_ms,
                    "restart_to_first_result_ms": restart_to_first_result_ms,
                    "warm_rss_kib": warm_rss_kib, "watcher_edit_ms": watcher_edit_ms,
                    "warm_find_ms": (!semantic).then(|| percentiles(&mut warm_find_ms)),
                })
            );
        }
    }
}

fn start_worker(project: &Path, db: &Path, semantic: bool) -> ServerProcess {
    let binary = env::var_os("GRAPHLITE_REPLAY_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_graphlite").into());
    let mut command = Command::new(binary);
    command
        .arg("serve")
        .arg("--project-path")
        .arg(project)
        .arg("--db-dir")
        .arg(db)
        .args([
            "--no-scan-on-start",
            "--watch=true",
            "--embedding-model",
            MODEL,
        ])
        .args(["--embedding-max-batch-size", "128", "--log-level", "info"])
        .env(
            "GRAPHLITE_NO_SEMANTIC_SEARCH",
            if semantic { "false" } else { "true" },
        );
    let mut server =
        ServerProcess::spawn(command, &db.join("worker.log"), Duration::from_secs(900));
    server.initialize();
    server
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

fn validate_corpus(server: &mut ServerProcess, corpus: &Corpus, stats: &Value) {
    // Checking that the language filter excludes no embedding candidates
    let languages = stats["nodes_by_language"].as_object().unwrap();
    assert!(languages.contains_key(&corpus.language));
    if corpus.repo == "walkdir" {
        assert_eq!(languages.len(), 2);
        assert_eq!(languages["python"], 1);
        let symbols = call(
            server,
            "graph_file_symbols",
            json!({"file": "compare/walk.py"}),
        );
        assert_eq!(symbols["symbols"], json!([]));
    } else {
        assert_eq!(languages.len(), 1);
    }

    for case in &corpus.cases {
        assert_eq!(
            case.class == "absent",
            case.accept.is_empty(),
            "{}",
            case.id
        );
        for fqn in &case.accept {
            let (file, symbol) = fqn.split_once("::").unwrap();
            let symbols = call(server, "graph_file_symbols", json!({"file": file}));
            assert!(
                symbols["symbols"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["symbol"] == symbol),
                "missing {fqn}"
            );
        }
    }
}

fn rank(server: &mut ServerProcess, corpus: &Corpus) {
    for (mode, filter) in [("ann", None), ("exact", Some(&corpus.language))] {
        let mut timings = Vec::new();
        for case in &corpus.cases {
            let mut args = json!({"query": case.query, "limit": 10});
            if let Some(language) = filter {
                args["language"] = json!(language);
            }
            for sample in 0..SAMPLES {
                let start = Instant::now();
                let result = call(server, "graph_semantic_search", args.clone());
                timings.push(millis(start.elapsed()));
                if sample == 0 {
                    let rows = result.as_array().unwrap();
                    let fqns: BTreeSet<_> = rows
                        .iter()
                        .map(|row| row["fqn"].as_str().unwrap())
                        .collect();
                    assert!(rows.len() <= 10 && rows.len() == fqns.len(), "{result}");
                    let rank = rows
                        .iter()
                        .position(|row| case.accept.iter().any(|fqn| row["fqn"] == *fqn));
                    println!(
                        "{}",
                        json!({
                            "repo": corpus.repo, "case": case.id, "class": case.class,
                            "mode": mode, "rank": rank.map(|index| index + 1), "results": rows,
                        })
                    );
                }
            }
        }
        println!(
            "{}",
            json!({"repo": corpus.repo, "mode": mode, "warm_search_ms": percentiles(&mut timings)})
        );
    }
}

fn watcher_edit(server: &ServerProcess, project: &Path, language: &str, semantic: bool) -> f64 {
    let (ext, code) = match language {
        "rust" => ("rs", "fn replay_watch_probe() {}\n"),
        "go" => ("go", "package pflag\nfunc replayWatchProbe() {}\n"),
        "python" => ("py", "def replay_watch_probe():\n    pass\n"),
        _ => unreachable!(),
    };
    let probe = project.join(format!("replay_watch_probe.{ext}"));
    assert!(!probe.exists());
    let offset = fs::metadata(&server.log).unwrap().len() as usize;
    let start = Instant::now();
    fs::write(&probe, code).unwrap();
    loop {
        let log = fs::read_to_string(&server.log).unwrap();
        let after = &log[offset..];
        let graph_ready = after.contains("call-graph resolution complete");
        let embedding_ready = after.lines().any(|line| {
            line.contains("semantic embedding refresh complete") && line.ends_with("stored=1")
        });
        if graph_ready && (!semantic || embedding_ready) {
            let elapsed = millis(start.elapsed());
            fs::remove_file(probe).unwrap();
            return elapsed;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "watcher did not finish: {after}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn rss_kib(server: &ServerProcess) -> u64 {
    let pid = server.child.as_ref().unwrap().id();
    output(Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]))
        .parse()
        .unwrap()
}

fn output(command: &mut Command) -> String {
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn percentiles(timings: &mut [f64]) -> Value {
    timings.sort_unstable_by(f64::total_cmp);
    json!({"samples": timings.len(), "p50": timings[(timings.len() * 50).div_ceil(100) - 1],
        "p95": timings[(timings.len() * 95).div_ceil(100) - 1]})
}
