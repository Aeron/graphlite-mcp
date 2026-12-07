# Benchmarks

This document covers GraphLite's Criterion embedding benchmark. The separate
[semantic search replay](search-replay.md) measures navigation benefit and
whole-worker cost on real repositories.

## Embedding Models

Bench source: `benches/embedding_models.rs`. It measures fastembed's local
ONNX inference across the five embedding models GraphLite supports (see
[configuration.md](configuration.md) for the production model list).

### Running it

Compare the default production embedding model:

```sh
cargo bench --bench embedding_models -- --noplot
```

Compare selected production models:

```sh
EMBEDDING_BENCH_MODELS=bge-small-en-v1.5,bge-base-en-v1.5 cargo bench --bench embedding_models -- --noplot
```

Compare every supported production model:

```sh
EMBEDDING_BENCH_MODELS=all cargo bench --bench embedding_models -- --noplot
```

The default runs only `jina-embeddings-v2-base-code`. Running all models is
opt-in because BGE Large and BGE M3 require large downloads, substantial disk
space, and longer inference time. `EMBEDDING_BENCH_CACHE_DIR` overrides the
model cache; otherwise the benchmark uses the same OS cache directory as
GraphLite. The bench loads one model at a time, so the all-model run stays
within practical memory limits even though `bge-m3` alone holds several
gigabytes resident.

The first run for a model may download its files. The reported cached init
duration measures initialization through the cache path, but it includes
download time when files are missing. Initial corpus and query durations show
the one-time quality setup cost of embedding the 19-symbol corpus and the
13 labeled queries. Criterion then measures steady-state single-query
embedding and batch code-chunk embedding. Criterion may exceed its target
measurement time to collect the minimum ten samples for a slow model.

### Batch size: fastembed default vs production capped

`EmbeddingService` (`src/embedding.rs`) never lets fastembed pick its own
batch size. It caps every inference call at
`model.max_batch_size().min(embedding_max_batch_size)`
(`src/config.rs`), where the per-model tier is a conservative limit chosen to
bound peak ONNX activation memory: 128 for `bge-small-en-v1.5`, 64 for
`bge-base-en-v1.5`, 32 for `jina-embeddings-v2-base-code` and
`bge-large-en-v1.5`, and 8 for `bge-m3`. fastembed's own unexported default,
used whenever a caller passes `None`, is 256.

The bench reproduces both policies over the same 128-item input. This input
meets `bge-small`'s production cap and exceeds the other four, unlike the
batch-32 group where `jina` and `bge-large` already sit at their cap:

- `steady_state_batch_128_fastembed_default_batching`: `embed(inputs, None)`,
  one ONNX call over all 128 items
- `steady_state_batch_128_production_capped_batching`:
  `embed(inputs, Some(production_batch_size))`, split into
  `ceil(128 / production_batch_size)` ONNX calls

Each `prepare_model` run also prints an `embedding_batching` line with the
recorded fastembed default, the model's production batch size, and
`GRAPHLITE_EMBEDDING_MAX_BATCH_SIZE`'s own default (128).

### Metrics

Quality output reports `recall_at_1` and `recall_at_3` as the mean fraction of
labeled relevant symbols retrieved in the first one or three results. `mrr` is
mean reciprocal rank of the first relevant symbol. Mean
relevant-vs-best-negative cosine margin measures separation between the best
labeled relevant result and the strongest non-relevant result; larger is
better. Quality suites cover semantic code intent, prose intent without
identifier overlap, and multilingual or cross-lingual intent. Metrics compare
models and do not enforce pass thresholds.

Storage output (`raw_bytes_per_vector`, `raw_mib_per_100k_vectors`) covers raw
float vector payload only. It excludes SQLite and vector-index overhead, model
files, tokenizer and ONNX session memory, and peak indexing memory. The
deterministic synthetic corpus isolates embedding behavior; validate promising
models on representative repositories before changing the production default.

Disk size (`embedding_disk_usage`) is the file-byte total under the model's
hf-hub blob directory (`models--<org>--<repo>/blobs`), read straight from
`EMBEDDING_BENCH_CACHE_DIR` (or GraphLite's default OS cache dir) with no
network call.

### Results

Captured on an Apple M1 Max (10 cores, 64 GiB RAM), macOS 26.6.2, by running
`cargo bench --bench embedding_models -- --noplot` separately for each model
via `EMBEDDING_BENCH_MODELS=<model>`. `bge-base-en-v1.5`,
`bge-large-en-v1.5`, and `bge-m3` were not yet cached, so their cached-init
numbers below include a first-time
download. Peak RSS is the whole benchmark process (`/usr/bin/time -l`
`maximum resident set size`) across all four steady-state groups for that
model; it is dominated by model weights and the ONNX session, not by the
batch-size choice, so it does not isolate the marginal memory cost of one
batch call. These are single-run numbers on one machine: read them as
relative, not absolute, guidance, and re-run before relying on them for a
capacity decision.

#### Footprint and batching policy

| Model | Dimensions | Disk size | Peak RSS | fastembed default batch | Production batch cap |
|---|---:|---:|---:|---:|---:|
| jina-embeddings-v2-base-code | 768 | 614 MiB | 1,916 MiB | 256 | 32 |
| bge-small-en-v1.5 | 384 | 128 MiB | 936 MiB | 256 | 128 |
| bge-base-en-v1.5 | 768 | 416 MiB | 1,534 MiB | 256 | 64 |
| bge-large-en-v1.5 | 1024 | 1,276 MiB | 3,136 MiB | 256 | 32 |
| bge-m3 | 1024 | 2,179 MiB | 3,241 MiB | 256 | 8 |

#### Latency and throughput

Mean of ten Criterion samples; throughput is elements divided by the mean.

| Model | Single query | Batch-32 | Batch-128, default (1 call) | Batch-128, capped (N calls) |
|---|---:|---:|---:|---:|
| jina-embeddings-v2-base-code | 15.7 ms (63.7 elem/s) | 1.431 s (22.4 elem/s) | 6.039 s (21.2 elem/s) | 6.332 s (20.2 elem/s), 4 calls |
| bge-small-en-v1.5 | 6.0 ms (165.4 elem/s) | 361 ms (88.7 elem/s) | 1.410 s (90.8 elem/s) | 1.345 s (95.2 elem/s), 1 call |
| bge-base-en-v1.5 | 11.5 ms (86.8 elem/s) | 1.161 s (27.6 elem/s) | 4.690 s (27.3 elem/s) | 4.666 s (27.4 elem/s), 2 calls |
| bge-large-en-v1.5 | 32.1 ms (31.1 elem/s) | 3.951 s (8.1 elem/s) | 15.703 s (8.2 elem/s) | 15.956 s (8.0 elem/s), 4 calls |
| bge-m3 | 38.7 ms (25.8 elem/s) | 4.523 s (7.1 elem/s) | 17.932 s (7.1 elem/s) | 17.474 s (7.3 elem/s), 16 calls |

`bge-small-en-v1.5`'s production cap (128) equals fastembed's one-shot chunk
for 128 items, so its two right-hand columns are the same policy; the small
gap is run-to-run noise. For the other four models, capping trades a single
digit percentage of throughput (worse for `jina` and `bge-large`, roughly
neutral for `bge-base`, better for `bge-m3` in this run) for a batch matrix
that is 2 to 16 times smaller per ONNX call, which is what keeps peak
inference memory bounded on large indexing batches or long inputs, even
though it does not show up as a large whole-process RSS difference on this
corpus's short (<=2,000 character) chunks.

#### Quality: semantic_code_intent

| Model | recall@1 | recall@3 | mrr | margin |
|---|---:|---:|---:|---:|
| jina-embeddings-v2-base-code | 0.750 | 1.000 | 0.833 | 0.0847 |
| bge-small-en-v1.5 | 0.750 | 1.000 | 0.833 | 0.0108 |
| bge-base-en-v1.5 | 0.750 | 1.000 | 0.833 | 0.0247 |
| bge-large-en-v1.5 | 0.750 | 0.750 | 0.786 | 0.0382 |
| bge-m3 | 0.500 | 1.000 | 0.708 | 0.0234 |

#### Quality: comment_prose_without_identifier_overlap

| Model | recall@1 | recall@3 | mrr | margin |
|---|---:|---:|---:|---:|
| jina-embeddings-v2-base-code | 0.750 | 1.000 | 0.875 | 0.1801 |
| bge-small-en-v1.5 | 0.500 | 1.000 | 0.750 | 0.0114 |
| bge-base-en-v1.5 | 1.000 | 1.000 | 1.000 | 0.0478 |
| bge-large-en-v1.5 | 0.750 | 1.000 | 0.875 | 0.0601 |
| bge-m3 | 0.750 | 0.750 | 0.812 | 0.0523 |

#### Quality: multilingual_cross_lingual_intent

| Model | recall@1 | recall@3 | mrr | margin |
|---|---:|---:|---:|---:|
| jina-embeddings-v2-base-code | 0.800 | 1.000 | 0.900 | 0.1098 |
| bge-small-en-v1.5 | 0.600 | 0.800 | 0.750 | -0.0018 |
| bge-base-en-v1.5 | 0.400 | 1.000 | 0.667 | 0.0192 |
| bge-large-en-v1.5 | 0.400 | 0.600 | 0.558 | 0.0104 |
| bge-m3 | 0.800 | 0.800 | 0.850 | 0.0410 |

`bge-m3` is the only model whose training explicitly targets 100+ languages.
Among the BGE variants, it has the best cross-lingual recall@1 and MRR, but
`jina` still leads this suite overall: tied recall@1, higher recall@3, higher
MRR, and a wider margin. `jina` also ties the best semantic-code recall and MRR
with the widest margin. `bge-base` leads prose recall and MRR, while `jina` has
the widest prose margin. These results favor `jina` among the tested models;
they do not establish whether semantic search should be enabled by default.
Consider `bge-m3` only when its broader multilingual training matters beyond
this small suite and its batch cap of 8 plus multi-gigabyte footprint fit your
deployment.
