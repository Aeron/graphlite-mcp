use std::{
    env,
    hint::black_box,
    mem::size_of,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use criterion::{Criterion, SamplingMode, Throughput, criterion_group, criterion_main};
use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

const MAX_EMBEDDING_CHARS: usize = 2_000;
const SAMPLE_SIZE: usize = 10;
const MEASUREMENT_TIME: Duration = Duration::from_secs(20);
const WARM_UP_TIME: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct ModelSpec {
    name: &'static str,
    model: EmbeddingModel,
}

struct PreparedModel {
    name: &'static str,
    model: TextEmbedding,
}

struct Symbol {
    id: &'static str,
    language: &'static str,
    kind: &'static str,
    fqn: &'static str,
    content: &'static str,
}

struct Query {
    text: &'static str,
    relevant: &'static [&'static str],
}

struct QuerySuite {
    name: &'static str,
    queries: Vec<Query>,
}

fn model_specs() -> [ModelSpec; 5] {
    [
        ModelSpec {
            name: "jina-embeddings-v2-base-code",
            model: EmbeddingModel::JinaEmbeddingsV2BaseCode,
        },
        ModelSpec {
            name: "bge-small-en-v1.5",
            model: EmbeddingModel::BGESmallENV15,
        },
        ModelSpec {
            name: "bge-base-en-v1.5",
            model: EmbeddingModel::BGEBaseENV15,
        },
        ModelSpec {
            name: "bge-large-en-v1.5",
            model: EmbeddingModel::BGELargeENV15,
        },
        ModelSpec {
            name: "bge-m3",
            model: EmbeddingModel::BGEM3,
        },
    ]
}

fn selected_model_specs() -> Vec<ModelSpec> {
    let all = model_specs();
    let raw = match env::var("EMBEDDING_BENCH_MODELS") {
        Ok(raw) => raw,
        Err(env::VarError::NotPresent) => return vec![all[0].clone()],
        Err(env::VarError::NotUnicode(_)) => {
            panic!("EMBEDDING_BENCH_MODELS must contain Unicode model names")
        }
    };
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("all") {
        return all.into_iter().collect();
    }
    assert!(
        !raw.is_empty(),
        "EMBEDDING_BENCH_MODELS must name at least one model"
    );

    // Preserving requested order while removing duplicate names
    let mut selected = Vec::new();
    for name in raw.split(',').map(str::trim) {
        let spec = all
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| {
                let supported = all
                    .iter()
                    .map(|spec| spec.name)
                    .collect::<Vec<_>>()
                    .join(", ");
                panic!("unsupported embedding benchmark model {name:?}; expected one of: {supported}, all")
            });
        if !selected
            .iter()
            .any(|item: &ModelSpec| item.name == spec.name)
        {
            selected.push(spec.clone());
        }
    }
    selected
}

fn benchmark_cache_dir() -> PathBuf {
    env::var_os("EMBEDDING_BENCH_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::cache_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("graphlite-mcp")
        })
}

fn corpus() -> Vec<Symbol> {
    vec![
        Symbol {
            id: "rust_auth_replay",
            language: "rust",
            kind: "method",
            fqn: "src/auth/client.rs::ApiClient::send_with_reauth",
            content: r#"pub async fn send_with_reauth(&self, request: Request) -> Result<Response> {
    let response = self.transport.send(request.clone()).await?;
    if response.status() != StatusCode::UNAUTHORIZED {
        return Ok(response);
    }
    let token = self.credentials.refresh().await?;
    self.transport.send(request.with_bearer(token)).await
}"#,
        },
        Symbol {
            id: "rust_secret_debug",
            language: "rust",
            kind: "method",
            fqn: "src/security/secret.rs::SecretBox::fmt",
            content: r#"// Avoiding exposure of credentials in diagnostic output
fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter.debug_tuple("SecretBox").field(&"[redacted]").finish()
}"#,
        },
        Symbol {
            id: "rust_cache_prune",
            language: "rust",
            kind: "method",
            fqn: "src/cache/store.rs::CacheStore::prune_stale",
            content: r#"pub fn prune_stale(&mut self, now: Instant) {
    self.entries.retain(|_, entry| entry.expires_at > now);
    self.expiration_order.retain(|key| self.entries.contains_key(key));
}"#,
        },
        Symbol {
            id: "rust_work_coalescer",
            language: "rust",
            kind: "method",
            fqn: "src/runtime/coalescer.rs::Coalescer::run_shared",
            content: r#"pub async fn run_shared(&self, key: JobKey) -> Result<Output> {
    let task = self.in_flight.entry(key.clone()).or_insert_with(|| {
        tokio::spawn(self.worker.compute(key))
    });
    let output = task.await?;
    self.in_flight.remove(&key);
    output
}"#,
        },
        Symbol {
            id: "rust_packet_decoder",
            language: "rust",
            kind: "fn",
            fqn: "src/protocol/frame.rs::decode_header",
            content: r#"pub fn decode_header(bytes: &[u8]) -> Result<Header> {
    let version = u16::from_be_bytes(bytes[0..2].try_into()?);
    let payload_len = u32::from_be_bytes(bytes[2..6].try_into()?);
    Ok(Header { version, payload_len })
}"#,
        },
        Symbol {
            id: "rust_metrics_flush",
            language: "rust",
            kind: "method",
            fqn: "src/telemetry/histogram.rs::Histogram::drain",
            content: r#"// Emitting buffered telemetry during orderly shutdown
pub fn drain(&mut self, sink: &dyn MetricSink) {
    for sample in self.pending.drain(..) {
        sink.record(sample);
    }
}"#,
        },
        Symbol {
            id: "go_concurrency_gate",
            language: "go",
            kind: "method",
            fqn: "internal/upstream/client.go::Client::withPermit",
            content: r#"func (c *Client) withPermit(ctx context.Context, call func() error) error {
    select {
    case c.slots <- struct{}{}:
        defer func() { <-c.slots }()
        return call()
    case <-ctx.Done():
        return ctx.Err()
    }
}"#,
        },
        Symbol {
            id: "go_stream_cancel",
            language: "go",
            kind: "fn",
            fqn: "internal/stream/relay.go::relayBlocks",
            content: r#"// Canceling upstream work when the downstream client leaves before stream completion
func relayBlocks(ctx context.Context, source <-chan []byte, writer io.Writer) error {
    for {
        select {
        case block := <-source:
            if _, err := writer.Write(block); err != nil { return err }
        case <-ctx.Done():
            return ctx.Err()
        }
    }
}"#,
        },
        Symbol {
            id: "go_rate_limit",
            language: "go",
            kind: "method",
            fqn: "internal/http/limiter.go::Limiter::allow",
            content: r#"func (l *Limiter) allow(client string, now time.Time) bool {
    bucket := l.clients[client]
    bucket.tokens = min(l.capacity, bucket.tokens+now.Sub(bucket.updated).Seconds()*l.rate)
    bucket.updated = now
    if bucket.tokens < 1 { return false }
    bucket.tokens--
    return true
}"#,
        },
        Symbol {
            id: "go_idle_connections",
            language: "go",
            kind: "method",
            fqn: "internal/pool/pool.go::Pool::reap",
            content: r#"func (p *Pool) reap(now time.Time) {
    for id, conn := range p.open {
        if now.Sub(conn.lastUsed) > p.idleTimeout {
            conn.Close()
            delete(p.open, id)
        }
    }
}"#,
        },
        Symbol {
            id: "go_yaml_decode",
            language: "go",
            kind: "fn",
            fqn: "internal/config/yaml.go::decodeDocument",
            content: r#"func decodeDocument(data []byte) (Config, error) {
    var config Config
    decoder := yaml.NewDecoder(bytes.NewReader(data))
    decoder.KnownFields(true)
    return config, decoder.Decode(&config)
}"#,
        },
        Symbol {
            id: "go_checksum",
            language: "go",
            kind: "fn",
            fqn: "internal/storage/checksum.go::sumBlocks",
            content: r#"func sumBlocks(blocks [][]byte) [32]byte {
    hash := sha256.New()
    for _, block := range blocks { hash.Write(block) }
    var result [32]byte
    copy(result[:], hash.Sum(nil))
    return result
}"#,
        },
        Symbol {
            id: "python_transaction",
            language: "python",
            kind: "fn",
            fqn: "app/db/transaction.py::transaction_scope",
            content: r#"@contextmanager
def transaction_scope(connection):
    cursor = connection.cursor()
    try:
        yield cursor
        connection.commit()
    except Exception:
        connection.rollback()
        raise
    finally:
        cursor.close()"#,
        },
        Symbol {
            id: "python_config_fallback",
            language: "python",
            kind: "fn",
            fqn: "app/settings/profile.py::read_profile",
            content: r#"# Falling back to safe defaults when optional configuration is missing
def read_profile(path):
    try:
        return Profile.parse_file(path)
    except FileNotFoundError:
        return Profile.defaults()"#,
        },
        Symbol {
            id: "python_atomic_write",
            language: "python",
            kind: "fn",
            fqn: "app/storage/files.py::replace_safely",
            content: r#"def replace_safely(path, data):
    temporary = path.with_suffix(path.suffix + '.tmp')
    with temporary.open('wb') as handle:
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())
    temporary.replace(path)"#,
        },
        Symbol {
            id: "python_orphan_jobs",
            language: "python",
            kind: "method",
            fqn: "app/workers/registry.py::Registry::collect_strays",
            content: r#"# Eliminando tareas abandonadas cuando desaparece su proceso propietario
def collect_strays(self, live_processes):
    for job_id, owner in list(self.owners.items()):
        if owner not in live_processes:
            self.queue.cancel(job_id)
            del self.owners[job_id]"#,
        },
        Symbol {
            id: "python_thumbnail",
            language: "python",
            kind: "fn",
            fqn: "app/images/resize.py::make_thumbnail",
            content: r#"def make_thumbnail(image, bounds):
    copy = image.copy()
    copy.thumbnail(bounds, Image.Resampling.LANCZOS)
    copy.convert('RGB').save(bounds.output, quality=88, optimize=True)"#,
        },
        Symbol {
            id: "python_mail_batch",
            language: "python",
            kind: "fn",
            fqn: "app/mail/delivery.py::send_digest",
            content: r#"def send_digest(recipients, template, values):
    message = template.render(values)
    for chunk in batched(recipients, 100):
        provider.send_many(chunk, message)
        time.sleep(0.2)"#,
        },
    ]
}

fn query_suites() -> Vec<QuerySuite> {
    vec![
        QuerySuite {
            name: "semantic_code_intent",
            queries: vec![
                Query {
                    text: "renew expired credentials and repeat a rejected network request",
                    relevant: &["rust_auth_replay"],
                },
                Query {
                    text: "keep concurrent callers below an upstream capacity limit",
                    relevant: &["go_concurrency_gate"],
                },
                Query {
                    text: "undo partial database work after an exception",
                    relevant: &["python_transaction"],
                },
                Query {
                    text: "share one in-flight computation among duplicate callers",
                    relevant: &["rust_work_coalescer"],
                },
            ],
        },
        QuerySuite {
            name: "comment_prose_without_identifier_overlap",
            queries: vec![
                Query {
                    text: "prevent confidential values from appearing in logs",
                    relevant: &["rust_secret_debug"],
                },
                Query {
                    text: "stop producing chunks after the reader disappears early",
                    relevant: &["go_stream_cancel"],
                },
                Query {
                    text: "continue with built-in settings when no preferences file exists",
                    relevant: &["python_config_fallback"],
                },
                Query {
                    text: "publish observations before the process exits cleanly",
                    relevant: &["rust_metrics_flush"],
                },
            ],
        },
        QuerySuite {
            name: "multilingual_cross_lingual_intent",
            queries: vec![
                Query {
                    text: "rechaza solicitudes cuando un cliente supera el limite de velocidad",
                    relevant: &["go_rate_limit"],
                },
                Query {
                    text: "期限切れのキャッシュ項目を削除する",
                    relevant: &["rust_cache_prune"],
                },
                Query {
                    text: "写入文件时先使用临时文件以避免数据损坏",
                    relevant: &["python_atomic_write"],
                },
                Query {
                    text: "fermer les connexions restees inactives trop longtemps",
                    relevant: &["go_idle_connections"],
                },
                Query {
                    text: "remove abandoned background work after its owner vanishes",
                    relevant: &["python_orphan_jobs"],
                },
            ],
        },
    ]
}

fn format_symbol(symbol: &Symbol) -> String {
    let content: String = symbol.content.chars().take(MAX_EMBEDDING_CHARS).collect();
    format!(
        "{} {} {}\n{}",
        symbol.language, symbol.kind, symbol.fqn, content
    )
}

fn assert_embeddings(
    label: &str,
    embeddings: &[Vec<f32>],
    expected_count: usize,
    dimensions: usize,
) {
    assert_eq!(
        embeddings.len(),
        expected_count,
        "{label} returned the wrong vector count"
    );
    for embedding in embeddings {
        assert_eq!(
            embedding.len(),
            dimensions,
            "{label} returned the wrong vector dimensions"
        );
        assert!(
            embedding.iter().all(|value| value.is_finite()),
            "{label} returned a non-finite value"
        );
    }
}

fn cosine(left: &[f32], right: &[f32]) -> f64 {
    assert_eq!(left.len(), right.len(), "cosine vector length mismatch");
    assert!(!left.is_empty(), "cosine vectors must not be empty");
    let (mut dot, mut left_norm, mut right_norm) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (&left, &right) in left.iter().zip(right) {
        let left = f64::from(left);
        let right = f64::from(right);
        dot += left * right;
        left_norm += left * left;
        right_norm += right * right;
    }
    assert!(
        left_norm > 0.0 && right_norm > 0.0,
        "cosine vectors must have nonzero norms"
    );
    dot / (left_norm.sqrt() * right_norm.sqrt())
}

fn print_suite_metrics(
    model_name: &str,
    suite: &QuerySuite,
    query_embeddings: &[Vec<f32>],
    corpus: &[Symbol],
    corpus_embeddings: &[Vec<f32>],
) {
    assert_eq!(query_embeddings.len(), suite.queries.len());
    let mut recall_at_1 = 0.0;
    let mut recall_at_3 = 0.0;
    let mut reciprocal_rank = 0.0;
    let mut margin = 0.0;

    // Ranking every query with cosine only and evaluating labeled relevance
    for (query, query_embedding) in suite.queries.iter().zip(query_embeddings) {
        assert!(
            !query.relevant.is_empty(),
            "query must have a relevant symbol"
        );
        for relevant in query.relevant {
            assert!(
                corpus.iter().any(|symbol| symbol.id == *relevant),
                "unknown relevant symbol {relevant}"
            );
        }

        let mut ranked: Vec<(&str, f64)> = corpus
            .iter()
            .zip(corpus_embeddings)
            .map(|(symbol, embedding)| (symbol.id, cosine(query_embedding, embedding)))
            .collect();
        ranked.sort_by(|left, right| right.1.total_cmp(&left.1));

        let relevant_count = query.relevant.len() as f64;
        recall_at_1 += ranked
            .iter()
            .take(1)
            .filter(|(id, _)| query.relevant.contains(id))
            .count() as f64
            / relevant_count;
        recall_at_3 += ranked
            .iter()
            .take(3)
            .filter(|(id, _)| query.relevant.contains(id))
            .count() as f64
            / relevant_count;
        let first_relevant = ranked
            .iter()
            .position(|(id, _)| query.relevant.contains(id))
            .expect("relevant symbol must be ranked");
        reciprocal_rank += 1.0 / (first_relevant + 1) as f64;

        let best_relevant = ranked
            .iter()
            .filter(|(id, _)| query.relevant.contains(id))
            .map(|(_, score)| *score)
            .fold(f64::NEG_INFINITY, f64::max);
        let best_negative = ranked
            .iter()
            .filter(|(id, _)| !query.relevant.contains(id))
            .map(|(_, score)| *score)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(best_relevant.is_finite() && best_negative.is_finite());
        margin += best_relevant - best_negative;
    }

    let query_count = suite.queries.len() as f64;
    println!(
        "embedding_quality model={model_name} suite={} recall_at_1={:.3} recall_at_3={:.3} mrr={:.3} mean_relevant_best_negative_cosine_margin={:.4}",
        suite.name,
        recall_at_1 / query_count,
        recall_at_3 / query_count,
        reciprocal_rank / query_count,
        margin / query_count
    );
}

fn prepare_model(
    spec: ModelSpec,
    cache_dir: &Path,
    corpus: &[Symbol],
    suites: &[QuerySuite],
) -> PreparedModel {
    let corpus_inputs: Vec<String> = corpus.iter().map(format_symbol).collect();
    let query_inputs: Vec<String> = suites
        .iter()
        .flat_map(|suite| suite.queries.iter())
        .map(|query| query.text.to_owned())
        .collect();

    let info = TextEmbedding::get_model_info(&spec.model)
        .unwrap_or_else(|error| panic!("missing fastembed model info for {}: {error}", spec.name));
    let dimensions = info.dim;
    let bytes_per_vector = dimensions * size_of::<f32>();
    let mib_per_100k = bytes_per_vector as f64 * 100_000.0 / (1024.0 * 1024.0);

    // Initializing with production options and cache behavior
    let init_started = Instant::now();
    let options = TextInitOptions::new(spec.model.clone())
        .with_cache_dir(cache_dir.to_path_buf())
        .with_show_download_progress(false);
    let mut model = TextEmbedding::try_new(options)
        .unwrap_or_else(|error| panic!("failed to initialize {}: {error}", spec.name));
    let init_duration = init_started.elapsed();

    // Embedding formatted corpus and raw queries once before steady-state timing
    let corpus_started = Instant::now();
    let corpus_embeddings = model
        .embed(&corpus_inputs, None)
        .unwrap_or_else(|error| panic!("failed to embed corpus with {}: {error}", spec.name));
    let corpus_duration = corpus_started.elapsed();
    assert_embeddings(
        "initial corpus embedding",
        &corpus_embeddings,
        corpus_inputs.len(),
        dimensions,
    );

    let query_started = Instant::now();
    let query_embeddings = model
        .embed(&query_inputs, None)
        .unwrap_or_else(|error| panic!("failed to embed queries with {}: {error}", spec.name));
    let query_duration = query_started.elapsed();
    assert_embeddings(
        "initial query embedding",
        &query_embeddings,
        query_inputs.len(),
        dimensions,
    );

    println!(
        "embedding_model model={} dimensions={} raw_bytes_per_vector={} raw_mib_per_100k_vectors={:.2}",
        spec.name, dimensions, bytes_per_vector, mib_per_100k
    );
    println!(
        "embedding_timing model={} cached_init_duration_ms={:.3} initial_corpus_embedding_ms={:.3} initial_query_embedding_ms={:.3} note=first_uncached_run_may_include_download cache_dir={}",
        spec.name,
        init_duration.as_secs_f64() * 1_000.0,
        corpus_duration.as_secs_f64() * 1_000.0,
        query_duration.as_secs_f64() * 1_000.0,
        cache_dir.display()
    );

    let mut offset = 0;
    for suite in suites {
        let end = offset + suite.queries.len();
        print_suite_metrics(
            spec.name,
            suite,
            &query_embeddings[offset..end],
            corpus,
            &corpus_embeddings,
        );
        offset = end;
    }
    assert_eq!(offset, query_embeddings.len());

    PreparedModel {
        name: spec.name,
        model,
    }
}

fn benchmark_embedding_models(criterion: &mut Criterion) {
    let cache_dir = benchmark_cache_dir();
    let corpus = corpus();
    let suites = query_suites();
    println!(
        "embedding benchmark cache directory: {}",
        cache_dir.display()
    );

    let single_query = vec![suites[0].queries[0].text.to_owned()];
    let formatted_corpus: Vec<String> = corpus.iter().map(format_symbol).collect();
    let batch_32: Vec<String> = formatted_corpus.iter().cycle().take(32).cloned().collect();

    // Loading one model at a time to keep the all-model run within practical memory limits
    for spec in selected_model_specs() {
        // Preparing quality metrics first so Criterion measures a warmed runtime
        let mut prepared = prepare_model(spec, &cache_dir, &corpus, &suites);

        {
            let mut group = criterion.benchmark_group(format!(
                "steady_state_single_query_embedding/{}",
                prepared.name
            ));
            group.sample_size(SAMPLE_SIZE);
            group.sampling_mode(SamplingMode::Flat);
            group.measurement_time(MEASUREMENT_TIME);
            group.warm_up_time(WARM_UP_TIME);
            group.throughput(Throughput::Elements(1));
            group.bench_function("raw_query", |bencher| {
                bencher.iter(|| {
                    black_box(
                        prepared
                            .model
                            .embed(black_box(&single_query), None)
                            .expect("single-query embedding failed"),
                    )
                });
            });
            group.finish();
        }

        {
            let mut group = criterion.benchmark_group(format!(
                "steady_state_batch_32_code_chunk_embedding/{}",
                prepared.name
            ));
            group.sample_size(SAMPLE_SIZE);
            group.sampling_mode(SamplingMode::Flat);
            group.measurement_time(MEASUREMENT_TIME);
            group.warm_up_time(WARM_UP_TIME);
            group.throughput(Throughput::Elements(32));
            group.bench_function("formatted_code_chunks", |bencher| {
                bencher.iter(|| {
                    black_box(
                        prepared
                            .model
                            .embed(black_box(&batch_32), None)
                            .expect("batch-32 embedding failed"),
                    )
                });
            });
            group.finish();
        }
    }
}

criterion_group!(benches, benchmark_embedding_models);
criterion_main!(benches);
