# Decision: Remove semantic code search

## Decision

GraphLite looks up symbols by name, lists symbols in a file, and follows graph
edges. Agents choose what to inspect and verify answers in source. GraphLite
no longer ranks symbols by embedding similarity.

Semantic search made indexing slower and used more memory. It did not improve
task success or reduce tool calls in the replay. We first made semantic search
opt-in. Agents rarely used it in day-to-day work, though we did not track use
systematically. Making it optional cut the default runtime cost. We still had
to maintain model inference, settings, vector storage, and refresh code.
The [graph schema](../graph.md#graph-schema) keeps the graph and its maintenance
data. It drops vectors, model metadata, and stored source snippets. Before the
first release, incompatible caches can be deleted and rebuilt without bumping
the schema version.

## Navigation workflow

1. Look for likely symbol names, literals, or files. Use `graph_find` for
   name prefixes, grep for exact text, and graph edges to follow relationships
   between symbols. Search the repository if you do not know which files to
   open.
2. Run [`graph_file_symbols`](../tools.md#graph_file_symbols) on likely files.
   Use the names, scopes, kinds, and line numbers to choose what to read.
3. Read those source lines to verify behavior. An inferred call edge points
   to a possible call target. Check the source before relying on it.

The replay did not measure the effect of using file outlines before reading
source.

## Replay summary

December 7, 2026

The replay tested GraphLite's default code embedding model on 18 source
navigation tasks in Walkdir, pflag, and Click. Semantic search put an accepted
symbol in the top 10 for three of nine queries that described behavior without
naming the target. With or without semantic search, agents solved all 15 tasks
with answers and abstained on all three without answers. The baseline used 62
calls and the assisted workflow used 64. With CPU inference, semantic search
added 31 to 234 seconds to cold indexing. Warm worker memory was about 1 GiB.

## Methods

### Corpus and retrieval scoring

The [fixture at `aa1bc4d0c599`](https://github.com/Aeron/graphlite-mcp/blob/aa1bc4d0c599282815c78fad2ccfe138747e05c5/tests/search_replay/search_replay.json) pins Walkdir 2.5.0,
pflag 1.0.10, and Click 8.3.1. Each repository contributed one known-name
query, three queries describing behavior without naming the target, one query
combining a literal with prose, and one query with no answer in the repository.
We wrote the tasks by reading the source, not by looking at user telemetry.
We fixed the answer sets before running any semantic queries. Tests, comments,
and forwarding callers did not count as answers to implementation questions.

The [historical replay runner](https://github.com/Aeron/graphlite-mcp/blob/aa1bc4d0c599282815c78fad2ccfe138747e05c5/tests/search_replay/mod.rs)
ran each query as written. It used DiskANN without a filter and exact cosine
search with a language filter. Both searched the same embeddings because each
repository had indexed symbols in only one language. Walkdir's only Python
file contained no indexed symbols.

The top 3 and top 10 counts show how many queries found an accepted symbol
within each cutoff. For mean reciprocal rank at 10 (`MRR@10`), divide one by
the rank of the first accepted symbol, or use zero if none is in the top 10.
Average those scores across queries that have answers. We report queries with
no answer separately.

### Agent comparison

We started one fresh agent session per repository for each workflow. Agents
in both workflows got the same tasks and a limit of eight terminal calls per
task. They could revise `rg` searches, use `graph_find` and other graph tools,
and read source. In the assisted workflow, agents could also request the
recorded MCP DiskANN results once per task for the original query. Agents in
neither workflow saw the answer labels. We counted source reads and semantic
lookups as calls. We did not time the agent runs.

### Worker measurements

We ran the worker on the same sources with semantic search off and on. Cold
index runs started with an empty database and a cached model. We timed worker
startup and an explicit `graph_index` call. We measured database and sidecar
sizes after the worker shut down. We sampled the worker's resident set size
(RSS) with `ps`. We did not measure peak or system-wide memory use.

We measured warm latency over 30 calls per repository and mode. Each semantic
mode ran each query five times. We repeated one known-name lookup with
`graph_find` in each repository, so the timings compare different queries.

### Environment

The worker ran on an Apple M1 Max with 64 GiB of memory and macOS 27.2.1. We
used GraphLite revision [`b415a86`](https://github.com/Aeron/graphlite-mcp/tree/b415a8648bef647732fff21f9287a536db797355)
with fastembed 7.7.0 and ONNX Runtime 2.0.0-rc.15. The cached snapshot
`516f4baf13dec4ddddda8631e019b5737c8bc250` contained 614 MiB of model blobs for
`jina-embeddings-v2-base-code`.

The unmodified release used CoreML. The Walkdir run hit its time limit after
about two minutes without committing any vectors. A process sample showed that
CoreML was running inference and the worker was not downloading the model. To
complete the runs on CPU, we added
`.with_auto_device(fastembed::AutoDevicePolicy::PreferCPU)` to
`TextInitOptions` in [`src/embedding.rs`](https://github.com/Aeron/graphlite-mcp/blob/b415a8648bef647732fff21f9287a536db797355/src/embedding.rs).
We kept the model, batch cap of 32, embedding inputs, MCP routes, and database
code unchanged. The completed runs report CPU results only.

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

Both workflows solved all 15 tasks with answers. The correct answer was
always the first verified candidate. Both workflows abstained on all three
tasks without answers.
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

After indexing with semantic search on, worker RSS samples ranged from 2.28
to 2.59 GiB. A second Walkdir run produced the same ranks. Cold indexing took
0.03 s with semantic search off and 32.47 s with it on.

After restarting the worker with a populated index, the first semantic result
took 435 to 458 ms. That includes loading the model session. The first
`graph_find` result took 12 to 13 ms after restart. The watcher took 540 to 552
ms to index one new symbol without embeddings and 629 to 650 ms with them.
Both measurements include about 500 ms of watcher debounce.

| Repo | Warm `graph_find` p50 / p95 (ms) | Warm DiskANN p50 / p95 (ms) | Warm exact p50 / p95 (ms) |
|---|---:|---:|---:|
| Walkdir | 0.20 / 0.40 | 26.95 / 31.52 | 21.51 / 25.56 |
| pflag | 0.25 / 0.32 | 27.47 / 31.95 | 22.44 / 26.04 |
| Click | 0.24 / 0.32 | 32.20 / 36.27 | 26.32 / 31.39 |

## Interpretation and limits

The replay was the reason we first made semantic search optional. The
baseline solved all three queries that mixed literals and prose. We did not
test a ranker that combines text matches and embedding similarity. It would
still need embeddings.

The baseline already solved every task with an answer. It could not score
higher. We ran one session per workflow in each of three small public
repositories. That does not tell us how call counts vary across sessions or
what happens in larger, unfamiliar repositories. Agents received recorded
semantic results for the original queries. They could not revise those
queries and run them again.

Revisit the decision if agents repeatedly fail at real navigation tasks in
large, unfamiliar repositories after revising text searches and checking
likely files. Run multiple sessions and let agents revise semantic queries.
Compare task success, effort, and indexing cost with the file-outline
workflow above. Run a separate replay to measure the cost of CoreML, the
backend used by the unmodified release.

## Historical reproduction

The current tree no longer has the replay runner or fixture. Create a
separate worktree at [`aa1bc4d0c599`](https://github.com/Aeron/graphlite-mcp/tree/aa1bc4d0c599282815c78fad2ccfe138747e05c5):

```sh
git worktree add --detach ../graphlite-replay aa1bc4d0c599
cd ../graphlite-replay
```

We measured `b415a86`. The later revision above has the runner and supports
the flags it uses to turn semantic search on and off. Apply the `PreferCPU`
change from [Environment](#environment) to `src/embedding.rs` in the worktree
to match the CPU setup. The runner uses the binary Cargo builds for the test.
To use a separate release binary from the same revision with the same change,
set `GRAPHLITE_REPLAY_BINARY` to its absolute path.

Run the test in the new worktree with a cached Jina model. The timings exclude
the first download.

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

The [historical benchmark guide](https://github.com/Aeron/graphlite-mcp/blob/aa1bc4d0c599282815c78fad2ccfe138747e05c5/docs/benchmarks.md)
covers model-only measurements, not structural graph performance.
