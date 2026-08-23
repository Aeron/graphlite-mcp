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

## CLI

Run the MCP server over stdio:

```sh
graphlite-mcp serve
```

MCP client configurations must include `serve` in the command arguments.

Run graph tools directly against the project database:

```sh
graphlite-mcp tool index
graphlite-mcp tool find GraphStore --kind struct
graphlite-mcp tool semantic-search 'intent query' --language rust --kind fn --limit 20
graphlite-mcp tool callers 'src/db/store.rs::GraphStore::open'
graphlite-mcp tool stats --format json
```

Direct tool names match the MCP tools without the `graph_` prefix. Global configuration flags can appear before or after nested subcommands. Direct commands resolve `--project-path`, then `GRAPHLITE_PROJECT_PATH`, then the current working directory.

## Configuration

| Flag | Env var | Default | Description |
|---|---|---|---|
| `--project-path` | `GRAPHLITE_PROJECT_PATH` | first MCP workspace root, or CWD | Project root to index |
| `--db-dir` | `GRAPHLITE_DB_DIR` | OS data dir / `graphlite-mcp` | Directory for per-project DB files |
| `--no-semantic-search` | `GRAPHLITE_NO_SEMANTIC_SEARCH` | `false` | Disable embeddings and remove `graph_semantic_search` from MCP tools |
| `--embedding-model` | `GRAPHLITE_EMBEDDING_MODEL` | `jina-embeddings-v2-base-code` | Code embedding model; BGE Small, Base, Large, and multilingual M3 remain available |
| `--embedding-cache-dir` | `GRAPHLITE_EMBEDDING_CACHE_DIR` | OS cache dir / `graphlite-mcp` | Directory for downloaded embedding model files |
| `--scan-on-start` | `GRAPHLITE_SCAN_ON_START` | `true` | Index project on server start |
| `--watch` | `GRAPHLITE_WATCH` | `true` | Watch for file changes |
| `--allow-root` | `GRAPHLITE_ALLOW_ROOT` | `false` | Allow `/` as project path |
| `--allow-home` | `GRAPHLITE_ALLOW_HOME` | `false` | Allow home directory as project path |
| `--log-file` | `GRAPHLITE_LOG_FILE` | - | Write logs to file instead of stderr |
| `--log-level` | `GRAPHLITE_LOG_LEVEL` | `info` | Minimum log level |

After changing ignore rules, run `graph_index` without a path to reconcile indexed files with the current rules.

`bge-m3` provides 1024-dimensional embeddings, 100+ language support, and an
8192-token context. Its roughly 2.3 GB download and higher runtime cost make it
an opt-in alternative to the default code-specific Jina model.

## Tools

| Tool | Description |
|---|---|
| `graph_index` | Re-scans the project (or a specific path). Incremental; skips unchanged files. |
| `graph_stats` | Node/edge/file counts by language and kind. Call first to check if graph is populated. |
| `graph_find` | Finds symbols by name prefix. Optional language and kind filters. |
| `graph_semantic_search` | Finds symbols by intent. Unavailable with `--no-semantic-search`. `query` is required. Optional `language` is `rust`, `go`, or `python`; optional `kind` is any non-file node kind; `limit` defaults to 20 and has a maximum of 100. |
| `graph_file_symbols` | All symbols in a file, ordered by line. |
| `graph_callers` | Nodes with an edge pointing to a given FQN; finds callers (`calls`), importers (`imports`), and parent containers (`contains`). |
| `graph_callees` | All outgoing edges from a given FQN: what it contains, imports, or calls. |
| `graph_neighbors` | Direct in/out neighbors. Optional `kind` filter: contains/imports/calls. |
| `graph_traverse` | BFS traversal from a start FQN. direction: out/in/both. depth: 1-5. |
| `graph_hubs` | Top-N nodes by total edge degree (architectural hotspots). |

## Output format

The MCP and JSON-RPC envelopes remain JSON. Graph tools encode their structured text payloads as [TOON](https://toonformat.dev/). Row-oriented results use tables that avoid repeating keys; `graph_stats` and `graph_index` use nested objects for grouped counts.

Caller and neighbor rows are intentionally flat. Caller rows contain `fqn`, node `kind`, `line`, edge kind as `via`, and `confidence`. Neighbor output separates uniform `outgoing` and `incoming` tables. Edge confidence is always present as `extracted` or `inferred` so TOON retains tabular encoding.

Semantic search returns flat TOON rows with `fqn`, `kind`, `file`, `line`, and `score`. The score is cosine similarity; higher values are better.

## FQN format

All symbols use: `{relative_file_path}::{container}::{name}` or `{relative_file_path}::{name}` for top-level.

Examples:
- `src/db/store.rs` — file node
- `src/db/store.rs::GraphStore` — struct
- `src/db/store.rs::GraphStore::open` — method
- `src/models.rs::User::Display::fmt` — trait-impl method
- `cmd/main.go::main` — Go function
- `mymodule/utils.py::MyClass::process` — Python method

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

## Architecture

```
project source files
       |
  tree-sitter parsers (Rust, Go, Python)
       |
  ParseResult (nodes + edges + exact AST node source)
       |
  GraphStore (libsql SQLite graph rows + f32_blob embeddings + DiskANN)
       |
  MCP tools (graph_find, graph_semantic_search, graph_traverse, ...)
       |
  AI agent
```

The graph schema:
- **nodes**: id, kind, name, fqn, file, line, col, language, exact AST node content
- **edges**: from_id, to_fqn, kind (cascade-deleted when the source node is removed)
  - Edge kinds: `contains`, `imports`, `calls`
- **files**: path, language, mtime (staleness tracking)
- **node_embeddings**: one `f32_blob` vector per semantic code chunk, keyed to its node

### Semantic search

Each code symbol is one semantic chunk. Indexing embeds its language, kind, FQN, and up to 2,000 characters of exact AST node source using fastembed locally. Full AST node source remains in the node row; embeddings are stored as `f32_blob` values in the same libsql database as the graph.

Unfiltered searches use the `libsql_vector_idx` DiskANN index for approximate nearest neighbor retrieval. Searches filtered by language or kind use an exact cosine scan. Both paths return cosine similarity scores, where higher values indicate better matches.

Embeddings refresh automatically after startup scans, `graph_index`, direct `tool index`, and file-watcher batches unless `--no-semantic-search` is set. An existing database re-indexes source files during the next full startup scan or explicit `graph_index`; when startup scanning is disabled, run `graph_index` once after upgrading. Changing `--embedding-model` for an existing database is rejected. Databases created with the previous BGE Small default must keep using `--embedding-model bge-small-en-v1.5`, or be deleted and rebuilt with the Jina code model.

### Call-graph resolution

After every scan (startup, `graph_index`, file watcher batch), a resolution pass:
1. Reads all indexed files from the store and re-parses each for call sites
2. Resolves raw callee names against a same-language name index using name-uniqueness heuristics
3. Stores resolved edges as `calls` with `inferred` confidence

External/stdlib calls and ambiguous dispatch (multiple candidates, no type info) are dropped. No LSP required.

## Index freshness

Incremental scans compare mtimes at Unix-second granularity. Two writes to the same file within one second may need explicit `graph_index` after the final write.

## Semantic search status

Semantic code search is implemented through `graph_semantic_search` and `tool semantic-search`.
