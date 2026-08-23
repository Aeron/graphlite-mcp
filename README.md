# GraphLite MCP

A local MCP server and CLI that gives AI agents structural and semantic understanding of a codebase through an AST-derived code graph and local code embeddings, backed by **libsql** (SQLite), **tree-sitter**, and **fastembed**.

Companion to [memlite-mcp](https://github.com/Aeron/memlite-mcp). Where memlite stores agent memories, graphlite indexes the project's source code. They cross-link via memlite's `refs` field: memory entries can point to FQNs that graphlite resolves to real graph nodes.

## What it does

graphlite-mcp parses Rust, Go, and Python source files using tree-sitter. It builds a directed graph of code symbols and their relationships, then treats each symbol as a semantic code chunk for intent-based search:

- **Structural edges** (extracted): `contains` (scope hierarchy), `imports` (module imports)
- **Call edges** (inferred): `calls` — resolved by name uniqueness across all indexed files after every scan

Agents can:

- Find symbol definitions by name without grepping
- Find code by intent when names are unknown
- See all symbols in a file (outline)
- Trace who imports a module or calls a function
- Navigate the architecture from high-degree hub nodes
- Run BFS traversal from any node

For the code graph schema and FQN format, see [docs/graph.md](docs/graph.md).

## Features

- **Local search, no API keys**: source code and queries stay on the machine; fastembed downloads the selected model once on first embedding use
- **Single local database**: graph data and `f32_blob` embeddings share one libsql SQLite file per project
- **Three languages**: Rust, Go, Python (via tree-sitter)
- **Semantic code search**: symbol language, kind, FQN, and up to 2,000 characters of exact AST node source are embedded locally
- **Incremental indexing**: re-indexes only files whose mtime changed
- **File watching**: automatically re-indexes changed files (opt-out with `--no-watch`)
- **Scan on start**: indexes the project on server startup (opt-out with `--no-scan-on-start`)
- **On-demand indexing**: `graph_index` or `tool index` triggers a scan at any time
- **Automatic embedding refresh**: runs after startup scans, `graph_index`, direct `tool index`, and file-watcher batches
- **Direct CLI access**: runs every graph tool without an MCP client
- **Call-graph resolution**: after every scan and file-watcher batch, infers `calls` edges across same-language files using name-uniqueness resolution (no LSP required)
- **Graph traversal**: BFS, callers, callees, neighbors, hub detection
- **Compact graph output**: structured tool results use TOON objects and tables
- **FQN-based addressing**: every symbol has a stable `file::container::name` key

## Build

```sh
cargo build --release
```

## Configuration

The defaults are fine for most setups. Run the MCP server with
`graphlite-mcp serve`. The main option worth a look is `--embedding-model`
(`GRAPHLITE_EMBEDDING_MODEL`): the default `jina-embeddings-v2-base-code`
model is tuned for source code, and multilingual `bge-m3` remains available
for codebases spanning many languages.

For all flags, env vars, and the full CLI reference, see
[docs/configuration.md](docs/configuration.md).

## MCP server

MCP host configurations must invoke the `serve` subcommand:

```sh
graphlite-mcp serve
```

The server exposes 10 `graph_*` tools: indexing, symbol lookup, semantic
search, file outline, callers/callees, neighbors, traversal, and hub
detection. See [docs/tools.md](docs/tools.md) for the full reference.

## Direct CLI

The same operations are available under the singular `tool` namespace. Tool
names omit the redundant `graph_` prefix:

```sh
graphlite-mcp tool index
graphlite-mcp tool find GraphStore --kind struct
graphlite-mcp tool semantic-search 'intent query' --language rust --kind fn --limit 20
graphlite-mcp tool callers 'src/db/store.rs::GraphStore::open'
graphlite-mcp tool stats --format json
```

Text output (TOON) is the default. Add `--format json` for scripts. Global
configuration flags can appear before or after nested subcommands.

For the full command and flag reference, see
[docs/configuration.md](docs/configuration.md). For the code graph schema,
FQN format, semantic search, and call-graph resolution, see
[docs/graph.md](docs/graph.md). For per-tool parameters, see
[docs/tools.md](docs/tools.md).

## Integration with memlite-mcp

memlite memories carry an optional `refs` field for file paths and symbol names. Point them at graphlite FQNs:

```json
{
  "content": "GraphStore::index_file deletes stale nodes before reinserting",
  "memory_type": "project",
  "refs": ["src/db/store.rs::GraphStore::index_file"]
}
```

An agent can resolve the ref via `graph_callers` or `graph_neighbors` to navigate from the memory to live code context.

## Benchmarks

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
GraphLite.

The first run for a model may download its files. The reported cached init
duration measures initialization through the cache path, but it includes
download time when files are missing. Initial corpus and query durations show
the quality setup cost. Criterion then measures steady-state single-query
embedding and batch-32 short formatted code chunk embedding. Criterion may
exceed its target measurement time to collect the minimum ten samples for a
slow model.

Quality output reports `recall_at_1` and `recall_at_3` as the mean fraction of
labeled relevant symbols retrieved in the first one or three results. `mrr` is
mean reciprocal rank of the first relevant symbol. Mean
relevant-vs-best-negative cosine margin measures separation between the best
labeled relevant result and the strongest non-relevant result; larger is
better. Quality suites cover semantic code intent, prose intent without
identifier overlap, and multilingual or cross-lingual intent. Metrics compare
models and do not enforce pass thresholds.

Storage output covers raw float vector payload only. It excludes SQLite and
vector-index overhead, model files, tokenizer and ONNX session memory, and peak
indexing memory. The deterministic synthetic corpus isolates embedding
behavior; validate promising models on representative repositories before
changing the production default.
