# graphlite-mcp

Code graph server. Indexes Rust/Go/Python via AST. SQLite per project. Local only.

## When to use

Use **before** grep for structural questions:
- Locate symbol: `graph_find`
- All symbols in file: `graph_file_symbols`
- Who imports/calls something: `graph_callers`
- What something depends on: `graph_callees`
- Navigate architecture: `graph_hubs` -> `graph_traverse`

Grep for full-text. Graph tools for structure.

## New session order

1. `graph_stats` -- if total_nodes=0, run `graph_index` first
2. `graph_hubs` -- top connected nodes; orient in architecture
3. `graph_find` or `graph_file_symbols` -- locate specific symbols
4. `graph_callers`/`graph_callees` -- trace dependencies

## `graph_index`

Re-scans project or specific path. Skips unchanged files.
- No args: re-index everything.
- With path: re-index one file or directory.

## `graph_find`

Prefix search by symbol name. Returns FQN, file, line.
- Filter by language ("rust"|"go"|"python") or kind ("fn"|"struct"|"class"|...).

## `graph_file_symbols`

All symbols in file, ordered by line. Use project-relative path ("src/db/store.rs").

## `graph_callers`

Nodes with edges pointing **to** FQN. Finds all callers or importers.

## `graph_callees`

Outgoing edges **from** FQN: what it contains, imports, or implements.

## `graph_neighbors`

Direct in/out edges of node. One-hop; lighter than traverse.

## `graph_traverse`

BFS from start FQN. direction: "out" (default)/"in"/"both". depth: 1-5 (default 2).
- "out": what node depends on.
- "in": what depends on node.
- "both": local neighborhood.

## `graph_hubs`

Top N nodes by total degree (in+out). Architectural hotspots.
- High out_degree: depends on many things (core utilities).
- High in_degree: depended on by many things (stable interfaces).

## FQN format

`{rel_file_path}::{container}::{name}` or `{rel_file_path}::{name}` for top-level.

Examples:
- `src/db/store.rs` -- file node
- `src/db/store.rs::GraphStore` -- struct
- `src/db/store.rs::GraphStore::open` -- method
- `cmd/main.go::main` -- Go function

## Index freshness

Graph updates on file change (`--watch`) and server start (`--scan-on-start`). Call `graph_index` to force fresh scan.
