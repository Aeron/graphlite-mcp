Local agent code graph and semantic symbol index. Rust/Go/Python AST. Structural graph (contains/imports), inferred call graph (calls), local code embeddings.

## Tool schemas

Use runtime tool descriptions and JSON schemas for exact parameters, limits, defaults, and return shapes. This guide defines workflow and graph semantics only, avoiding duplicate tool reference that can drift from server.

Structured tool text uses TOON v4.1. Row-oriented results use tables; `graph_stats` and `graph_index` use nested objects for grouped counts. Inputs remain JSON. Errors remain plain text.

## Workflow

### Session start

1. `graph_stats`; if `total_nodes=0`, run `graph_index` first
2. `graph_hubs`; orient in architecture, find hotspots
3. `graph_semantic_search` when available; find code by intent when names unknown
4. `graph_find` or `graph_file_symbols`; locate known symbols
5. `graph_callers`/`graph_callees`; trace dependencies and callers

### Graph vs grep

Graph tools for structural and intent questions. grep for exact text.

- Find code by intent: `graph_semantic_search` when available
- Locate known symbol: `graph_find`
- All symbols in file: `graph_file_symbols`
- Who imports/calls something: `graph_callers`; use raw import path for importers
- What something depends on/calls: `graph_callees`
- Navigate architecture: `graph_hubs` -> `graph_traverse`

### Graph navigation

Use when you have FQNs and want to explore connections, not discover from scratch. Start from best FQN; expand one hop with `graph_neighbors`, deeper chains with `graph_traverse`, directional edges with `graph_callers`/`graph_callees`.

## FQN format

`{rel_file_path}::{container}::{name}` or `{rel_file_path}::{name}` for top-level.

Examples:
- `src/db/store.rs` (file node)
- `src/db/store.rs::GraphStore` (struct)
- `src/db/store.rs::GraphStore::open` (method)
- `src/models.rs::User::Display::fmt` (Rust trait-impl method)
- `cmd/main.go::main` (Go function)

## Edge kinds

| Kind | Meaning |
|---|---|
| `contains` | Parent scope contains child (file -> top-level, struct -> method) |
| `imports` | File imports module or path |
| `calls` | Function or method directly invokes another (inferred) |

`imports` targets are raw language-specific paths, not resolved node FQNs. `calls` edges: resolved from persisted parser call sites by same-language name and scope hints. Resolution does not read or reparse source. Unmatched external calls and ambiguous dispatch are dropped; receiver-based calls may still be misattributed. Edge `confidence`: `extracted` = parser-derived (`contains`/`imports`); `inferred` = call-resolution-derived (`calls`).

## Semantic search

Code symbol = semantic chunk. Embedded text: language + kind + FQN + first 2,000 chars of exact AST node source. Embeddings computed and stored locally; no API key; source and queries never leave machine.

No language/kind filter: ANN retrieval via vector index. Language or kind filter present: exact cosine scan, filters apply before selection. Result missing: drop filters first; still absent, rephrase with different vocabulary (semantic = embedding-based, not keyword-based).

## Index freshness

Graph updates on file change (watcher) and first project use (startup scan). Maintenance repairs stale call edges from persisted call sites, even when source files are unchanged. Pending embeddings refresh on startup and after explicit `graph_index` when enabled. Incremental scans compare nanosecond mtimes. Use `graph_index` with `force: true` after a parser upgrade or when edits preserve mtimes.

## Shared worker

Ordinary server processes elect one shared worker per database directory. Other processes proxy graph operations while keeping their client MCP sessions local. The worker holds one database and watcher per active project and loads each selected embedding model lazily once across projects. If it exits, one proxy promotes automatically and the others reconnect. In-flight requests are not replayed. Check whether a write took effect before retrying it.
