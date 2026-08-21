# GraphLite MCP

A local-only MCP server and CLI that gives AI agents structural understanding of a codebase via an AST-derived code graph, backed by **libsql** (SQLite) and **tree-sitter**.

Companion to [memlite-mcp](https://github.com/Aeron/memlite-mcp). Where memlite stores agent memories, graphlite indexes the project's source code. They cross-link via memlite's `refs` field: memory entries can point to FQNs that graphlite resolves to real graph nodes.

## What it does

graphlite-mcp parses your source files (Rust, Go, Python) using tree-sitter and builds a directed graph of code symbols (functions, structs, classes, modules) and their relationships:

- **Structural edges** (extracted): `contains` (scope hierarchy), `imports` (module imports), `implements` (trait/interface)
- **Call edges** (inferred): `calls` — resolved by name uniqueness across all indexed files after every scan

Agents can:

- Find symbol definitions by name without grepping
- See all symbols in a file (outline)
- Trace who imports a module or calls a function
- Navigate the architecture from high-degree hub nodes
- Run BFS traversal from any node

## Features

- **Local-only, no API keys**: one SQLite file per project; nothing leaves the machine
- **Three languages**: Rust, Go, Python (via tree-sitter)
- **Incremental indexing**: re-indexes only files whose mtime changed
- **File watching**: automatically re-indexes changed files (opt-out with `--no-watch`)
- **Scan on start**: indexes the project on server startup (opt-out with `--no-scan-on-start`)
- **On-demand indexing**: `graph_index` or `tool index` triggers a scan at any time
- **Direct CLI access**: runs every graph tool without an MCP client
- **Call-graph resolution**: after every scan and file-watcher batch, infers `calls` edges across same-language files using name-uniqueness resolution (no LSP required)
- **Graph traversal**: BFS, callers, callees, neighbors, hub detection
- **Compact graph output**: structured tool results use TOON objects and tables
- **FQN-based addressing**: every symbol has a stable `file::container::name` key

## Build

```sh
cargo build --release
```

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
graphlite-mcp tool callers 'src/db/store.rs::GraphStore::open'
graphlite-mcp tool stats --format json
```

Direct tool names match the MCP tools without the `graph_` prefix. Global configuration flags can appear before or after nested subcommands. Direct commands resolve `--project-path`, then `GRAPHLITE_PROJECT_PATH`, then the current working directory.

## Configuration

| Flag | Env var | Default | Description |
|---|---|---|---|
| `--project-path` | `GRAPHLITE_PROJECT_PATH` | first MCP workspace root, or CWD | Project root to index |
| `--db-dir` | `GRAPHLITE_DB_DIR` | OS data dir / `graphlite-mcp` | Directory for per-project DB files |
| `--scan-on-start` | `GRAPHLITE_SCAN_ON_START` | `true` | Index project on server start |
| `--prune-on-start` | `GRAPHLITE_PRUNE_ON_START` | `false` | Remove indexed files now covered by ignore rules on server start |
| `--watch` | `GRAPHLITE_WATCH` | `true` | Watch for file changes |
| `--allow-root` | `GRAPHLITE_ALLOW_ROOT` | `false` | Allow `/` as project path |
| `--allow-home` | `GRAPHLITE_ALLOW_HOME` | `false` | Allow home directory as project path |
| `--log-file` | `GRAPHLITE_LOG_FILE` | - | Write logs to file instead of stderr |
| `--log-level` | `GRAPHLITE_LOG_LEVEL` | `info` | Minimum log level |

## Tools

| Tool | Description |
|---|---|
| `graph_index` | Re-scans the project (or a specific path). Incremental; skips unchanged files. |
| `graph_stats` | Node/edge/file counts by language and kind. Call first to check if graph is populated. |
| `graph_find` | Finds symbols by name prefix. Optional language and kind filters. |
| `graph_file_symbols` | All symbols in a file, ordered by line. |
| `graph_callers` | Nodes with an edge pointing to a given FQN; finds callers (`calls`), importers (`imports`), and parent containers (`contains`). |
| `graph_callees` | All outgoing edges from a given FQN: what it contains, imports, calls, or implements. |
| `graph_neighbors` | Direct in/out neighbors. Optional `kind` filter: contains/imports/implements/calls. |
| `graph_traverse` | BFS traversal from a start FQN. direction: out/in/both. depth: 1-5. |
| `graph_hubs` | Top-N nodes by total edge degree (architectural hotspots). |

## Output format

The MCP and JSON-RPC envelopes remain JSON. Graph tools encode their structured text payloads as [TOON](https://toonformat.dev/). Row-oriented results use tables that avoid repeating keys; `graph_stats` and `graph_index` use nested objects for grouped counts.

Caller and neighbor rows are intentionally flat. Caller rows contain `fqn`, node `kind`, `line`, edge kind as `via`, and `confidence`. Neighbor output separates uniform `outgoing` and `incoming` tables. Edge confidence is always present as `extracted` or `inferred` so TOON retains tabular encoding.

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
  ParseResult (nodes + edges)
       |
  GraphStore (libsql SQLite)
       |
  MCP tools (graph_find, graph_traverse, ...)
       |
  AI agent
```

The graph schema:
- **nodes**: id, kind, name, fqn, file, line, language, confidence
- **edges**: from_id, to_fqn, kind, confidence (cascade-deleted when source node is removed)
  - Edge kinds: `contains`, `imports`, `implements`, `calls`
- **files**: path, language, mtime, node_count, edge_count (staleness tracking)

### Call-graph resolution

After every scan (startup, `graph_index`, file watcher batch), a resolution pass:
1. Reads all indexed files from the store and re-parses each for call sites
2. Resolves raw callee names against a same-language name index using name-uniqueness heuristics
3. Stores resolved edges as `calls` with `inferred` confidence

External/stdlib calls and ambiguous dispatch (multiple candidates, no type info) are dropped. No LSP required.

## Index freshness

Incremental scans compare mtimes at Unix-second granularity. Two writes to the same file within one second may need explicit `graph_index` after the final write.

## Roadmap

Phase 2b (planned): semantic search over code chunks using fastembed embeddings, brute-force cosine over SQLite BLOBs.
