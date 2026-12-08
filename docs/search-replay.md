# Semantic code search in GraphLite

December 7, 2026

## Abstract

This study evaluated GraphLite's default code embedding model on 18 source
navigation tasks across Walkdir, pflag, and Click. Semantic search returned an
accepted symbol in the top 10 for three of nine queries that described behavior
without naming the target. Agents with and without access to semantic results
solved all 15 tasks with answers and abstained on all three without answers.
The baseline used 62 calls and the assisted workflow used 64. With CPU
inference, enabling semantic search added 31 to 234 seconds to cold indexing
and brought warm worker memory to about 1 GiB.

## Methods

### Corpus and retrieval scoring

The [fixture](../tests/search_replay/search_replay.json) pins Walkdir 2.5.0,
pflag 1.0.10, and Click 8.3.1. Each repository contributed one known-name
query, three queries describing behavior without naming the target, one query
combining a literal with prose, and one query with no answer in the repository.
The tasks came from source inspection rather than user telemetry. The answer
sets were fixed before any semantic queries ran. Tests, comments, and
forwarding callers did not count as hits for questions about an implementation.

The [replay runner](../tests/search_replay/mod.rs) sent each query unchanged to
unfiltered DiskANN and to exact cosine search with a language filter. Both
modes searched the same symbol embeddings. The filter excluded no symbols
because each repository had symbols in only one language. Walkdir's only
Python file contained no indexed symbols.

Top-3 and top-10 counts show how many queries returned an accepted symbol
within each cutoff. Mean reciprocal rank at 10, or `MRR@10`, averages one
divided by the rank of the first accepted symbol. A query with no accepted
symbol in the top 10 contributes zero. Queries with no answer are reported
separately and do not count toward `MRR@10`.

### Agent comparison

Each workflow had one fresh agent session per repository. Both workflows used
the same tasks and had a budget of eight terminal invocations per task. Agents
could reformulate `rg` searches, use `graph_find` and graph navigation, and
read source. In the assisted workflow, agents could also request the recorded
MCP DiskANN results once per task, using the original query wording. Neither
workflow saw the answer labels. The call counts include source reads for
verification and any semantic lookup. They do not measure elapsed time.

### Worker measurements

Each worker comparison used the same sources with semantic search off and on.
Cold indexing starts with an empty database and a cached model. The timing
includes worker startup and an explicit `graph_index` call. Database sizes
include sidecar files and were measured after worker shutdown. The memory
figures are samples of worker resident set size, or RSS, from `ps`. They are
not peak or system-wide memory measurements.

Warm latency percentiles use 30 calls per repository and mode. Each semantic
mode ran each query five times. `graph_find` repeated one representative
known-name lookup per repository, so its latency is not a comparison of the
same queries.

### Environment

The worker ran on an Apple M1 Max with 64 GiB of memory and macOS 27.2.1. The
GraphLite revision was `b415a86`, with fastembed 7.7.0 and ONNX Runtime
2.0.0-rc.15. The cached `jina-embeddings-v2-base-code` model snapshot was
`516f4baf13dec4ddddda8631e019b5737c8bc250` and contained 614 MiB of model blobs.

The unmodified release selected CoreML. The Walkdir run reached its external
time limit after roughly two minutes without committing any vectors. A process
sample showed CoreML inference rather than a model download. The completed
runs used a separate release binary that added
`.with_auto_device(fastembed::AutoDevicePolicy::PreferCPU)` to
`TextInitOptions` in [`src/embedding.rs`](../src/embedding.rs). The model,
effective batch cap of 32, embedding inputs, MCP routes, and database code
stayed the same. The completed runs do not establish timings or rankings for
CoreML.

## Results

### Semantic retrieval

| Query class | Cases | Semantic top 3 | Semantic top 10 | Semantic MRR@10 |
|---|---:|---:|---:|---:|
| Known name | 3 | 3/3 | 3/3 | 0.778 |
| Unknown-name intent | 9 | 3/9 | 3/9 | 0.204 |
| Mixed literal and prose | 3 | 1/3 | 2/3 | 0.400 |

DiskANN and exact cosine returned identical ordered top 10 lists on all 18
queries. Exact search did not recover any of the targets missed by DiskANN.
Both modes returned 10 irrelevant symbols for each no-answer query.

### Agent navigation

Both workflows solved all 15 tasks with answers, with the first verified
candidate at rank 1 in every case. Both abstained on all three no-answer tasks.
The baseline used 62 calls and the assisted workflow used 64. For the nine
unknown-name intent tasks, the baseline used 30 calls and the assisted workflow
used 33.

Agents requested semantic results on six tasks. The results contained the
target on one task and provided an indirect lead on two others. The assisted
workflow used more calls on each of those three tasks.

| Case | Semantic rank | Baseline calls | Assisted calls | Semantic lookup |
|---|---:|---:|---:|---|
| `walkdir-skip` | 1 | 4 | 4 | No |
| `walkdir-handles` | 2 | 3 | 4 | Yes, target |
| `walkdir-io` | Miss | 3 | 4 | No |
| `walkdir-symlink` | 1 | 4 | 3 | No |
| `walkdir-count` | 1 | 3 | 3 | No |
| `walkdir-ignore` | No answer | 4 | 5 | Yes, no help |
| `pflag-stdlib` | 1 | 2 | 2 | No |
| `pflag-time` | Miss | 3 | 3 | No |
| `pflag-list` | Miss | 4 | 5 | Yes, indirect lead |
| `pflag-help` | Miss | 3 | 3 | No |
| `pflag-missing` | 5 | 4 | 3 | No |
| `pflag-bash` | No answer | 5 | 5 | Yes, no help |
| `click-isolate` | 3 | 3 | 2 | No |
| `click-short` | Miss | 3 | 5 | Yes, indirect lead |
| `click-atomic` | 3 | 4 | 3 | No |
| `click-wrap` | Miss | 3 | 3 | No |
| `click-unknown` | Miss | 3 | 2 | No |
| `click-toml` | No answer | 4 | 5 | Yes, no help |

### Worker cost

| Repo | Symbols | Cold index off / on (s) | Database off / on (MiB) | Warm RSS off / on (MiB) |
|---|---:|---:|---:|---:|
| Walkdir | 160 | 0.53 / 31.17 | 0.28 / 25.44 | 17.9 / 1066 |
| pflag | 1013 | 0.06 / 177.64 | 0.87 / 160.16 | 17.3 / 1068 |
| Click | 1027 | 0.06 / 234.52 | 1.71 / 163.21 | 17.5 / 1069 |

After indexing, sampled worker RSS with semantic search enabled was 2.28 to
2.59 GiB. A repeat run on Walkdir produced the same ranks. Cold indexing in
that run took 0.03 s with semantic search off and 32.47 s with it on.

With a populated index, the first semantic result took 435 to 458 ms from
worker restart, including model session load. The first `graph_find` result
took 12 to 13 ms from restart. The watcher update for one new symbol took 540
to 552 ms without embeddings and 629 to 650 ms with embeddings. Both include
the roughly 500 ms watcher debounce.

| Repo | Warm `graph_find` p50 / p95 (ms) | Warm DiskANN p50 / p95 (ms) | Warm exact p50 / p95 (ms) |
|---|---:|---:|---:|
| Walkdir | 0.20 / 0.40 | 26.95 / 31.52 | 21.51 / 25.56 |
| pflag | 0.25 / 0.32 | 27.47 / 31.95 | 22.44 / 26.04 |
| Click | 0.24 / 0.32 | 32.20 / 36.27 | 26.32 / 31.39 |

## Discussion

Semantic search provided useful leads on three tasks but did not improve task
success or reduce total calls. Given the added indexing time and memory use,
these results support keeping the lookup optional for similar tasks. The study
did not test a combined lexical and semantic ranker. The baseline solved all
three mixed queries, and a combined ranker would still need embeddings.

The baseline solved every task with an answer, leaving no room to observe an
increase in task success. The tasks came from three small public repositories,
with one agent session per repository and workflow. The call counts therefore
do not show how much results vary across sessions. The assisted workflow used
recorded results for fixed queries, so the study did not test live semantic
query reformulation.

A follow-up could use real navigation tasks on larger, unfamiliar repositories,
including cases where reformulating lexical searches fails. Repeated sessions
with live semantic queries would test whether access to semantic search
increases task success or reduces navigation effort. A separate CoreML replay
would test the cost of the default provider. GraphLite subsequently made
[semantic search opt-in](configuration.md#semantic-search).

## Reproduction

Run the command from the GraphLite repository with a cached Jina model. The
reported timings exclude the first model download. To reproduce the CPU
configuration, build a release binary with the provider change described above
and set `GRAPHLITE_REPLAY_BINARY` to its absolute path when running the test.
Use a revision that supports `--semantic-search`; the runner explicitly sets
both arms rather than relying on the binary's default.

```sh
corpus=$(mktemp -d)
git clone --depth 1 --branch 2.5.0 https://github.com/BurntSushi/walkdir.git "$corpus/walkdir"
git clone --depth 1 --branch v1.0.10 https://github.com/spf13/pflag.git "$corpus/pflag"
git clone --depth 1 --branch 8.3.1 https://github.com/pallets/click.git "$corpus/click"
GRAPHLITE_REPLAY_CORPUS="$corpus" just test --release --test worker semantic_search_replay -- --ignored --nocapture
```

The runner clones each checkout locally, verifies its commit, and uses fresh
databases under `/tmp`. The watcher probe changes only the disposable copy.
`GRAPHLITE_REPLAY_REPO` restricts the run to `walkdir`, `pflag`, or `click`.
`GRAPHLITE_EMBEDDING_CACHE_DIR` can point the worker at a model cache.

The test emits JSON lines with the ranked top 10, the first accepted rank, and
worker measurements. It does not run the agent comparison.
