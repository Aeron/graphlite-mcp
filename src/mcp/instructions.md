Local code graph and semantic symbol index for agents. Rust, Go, Python ASTs. Structural edges (`contains`, `imports`), inferred call edges (`calls`), local code embeddings.

## Tool schemas

Use tool descriptions and JSON schemas for exact params, limits, defaults, and result shapes. This guide covers workflow and graph semantics.

Structured results: TOON v4.1. Rows use tables. `graph_stats` and `graph_index` use nested objects for grouped counts. Inputs: JSON. Errors: plain text.

## Workflow

### Session start

1. `graph_stats`: if `total_nodes=0`, run `graph_index` first.
2. `graph_hubs`: spot architecture hotspots.
3. `graph_semantic_search` when available: find code by intent when names unknown.
4. `graph_find` or `graph_file_symbols`: locate known symbols.
5. `graph_callers` or `graph_callees`: trace incoming or outgoing edges.

### Graph vs grep

Graph for structure and intent. Grep for exact text.

- Intent: `graph_semantic_search` when available.
- Known name: `graph_find`.
- Known file: `graph_file_symbols`.
- Incoming edges: `graph_callers`. Pass raw import path for importers.
- Outgoing edges: `graph_callees`.
- Architecture: `graph_hubs`, then `graph_traverse`.

### Graph navigation

Find FQN first. One hop: `graph_neighbors`. Deeper chains: `graph_traverse`. Incoming or outgoing only: `graph_callers` or `graph_callees`.

## FQN format

`{rel_file_path}::{container}::{name}`. Top-level: `{rel_file_path}::{name}`.

- `src/db/store.rs` (file node)
- `src/db/store.rs::GraphStore` (struct)
- `src/db/store.rs::GraphStore::open` (method)
- `src/models.rs::User::Display::fmt` (Rust trait-impl method)
- `cmd/main.go::main` (Go function)

## Edge kinds

| Kind | Meaning |
|---|---|
| `contains` | Parent scope to child (file to top-level symbol, struct to method) |
| `imports` | File to raw language-specific import path, not node FQN |
| `calls` | Caller to direct callee (inferred) |

Resolve `calls` from saved parser call sites using same-language names and scope hints. No source read or reparse. Drop unmatched external calls and ambiguous dispatch. Receiver-based calls may resolve to wrong callee.

`confidence`: `extracted` = parser (`contains`, `imports`); `inferred` = call resolution (`calls`).

## Semantic search

One symbol per chunk. Embed language + kind + FQN + first 2,000 chars of symbol content. Rust and Go: up to 500 chars of adjacent leading comments before AST node source. Compute and store embeddings locally. No API key. Source and queries stay on machine.

No language or kind filter: ANN via vector index. Either filter: exact cosine scan; filter before selecting results. Missing result? Drop filters first, then try different words. Search uses embeddings, not keywords.

## Index freshness

When enabled, watcher updates graph on file changes. Startup scan runs on first project use if enabled. Maintenance repairs stale call edges from saved call sites, even if source unchanged. With semantic search on, refresh pending embeddings on startup and after explicit `graph_index`. Incremental scans compare nanosecond mtimes. Use `graph_index` with `force: true` after parser upgrade or edits that preserve mtimes.

## Shared worker

One elected worker per database directory. Other servers proxy graph work; MCP client sessions stay local. Worker keeps one database and optional watcher per active project. Load each selected embedding model lazily, once across projects.

Worker exits: one proxy takes over automatically. Others reconnect. No replay for in-flight requests. Check whether the write took effect before retrying.
