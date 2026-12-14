Local code graph for agents. Rust, Go, Python ASTs. Structural edges (`contains`, `imports`), inferred call edges (`calls`).

## Tool schemas

Use tool descriptions and JSON schemas for exact params, limits, defaults, and result shapes. This guide covers workflow and graph semantics.

Structured results: TOON v4.1. Rows use tables. `graph_stats` and `graph_index` use nested objects for grouped counts. Inputs: JSON. Errors: plain text.

## Workflow

### Session start

1. `graph_stats`: if `total_nodes=0`, run `graph_index` first.
2. `graph_hubs`: spot architecture hotspots.
3. `graph_find`: find by name. `graph_file_symbols`: outline a candidate file.
4. `graph_callers` or `graph_callees`: trace incoming or outgoing edges.

### Code discovery

Graph for structure. Grep for exact text.

- Known name: `graph_find`.
- Candidate file, not sure it matters? Run `graph_file_symbols` before reading. Skip irrelevant files. Need source? Use line numbers to read only relevant ranges.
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

## Index freshness

When enabled, watcher updates graph on file changes. Startup scan runs on first project use if enabled. Maintenance repairs stale call edges from saved call sites, even if source unchanged. Incremental scans compare nanosecond mtimes. Use `graph_index` with `force: true` after parser upgrade or edits that preserve mtimes.

## Shared worker

One elected worker per database directory. Other servers proxy graph work; MCP client sessions stay local. Worker keeps one database and optional watcher per active project.

Worker exits: one proxy takes over automatically. Others reconnect. No replay for in-flight requests. Check whether the write took effect before retrying.
