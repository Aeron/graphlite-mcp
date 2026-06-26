# graphlite-mcp

Code graph MCP server. Indexes Rust, Go, Python source via AST. Persistent SQLite per project. No cloud.

## When to use graph tools

Use these tools **before** grepping when you need to:
- Find where a symbol is defined (`graph_find`)
- See all symbols in a file (`graph_file_symbols`)
- Find what imports or calls a symbol (`graph_callers`)
- Understand what a function depends on (`graph_callees`)
- Navigate the architecture from a hub node (`graph_hubs` -> `graph_traverse`)

Grepping is fine for full-text search. Graph tools are faster for structural navigation.

## Tool order for a new session

1. `graph_stats` to check if graph is populated; if total_nodes = 0, call graph_index first
2. `graph_hubs` to see top connected nodes; orient yourself in the architecture
3. `graph_find` or `graph_file_symbols` to locate specific symbols
4. `graph_callers` / `graph_callees` to trace dependencies

## `graph_index`

Triggers a re-scan of the project (or a specific path).
- Call without arguments to re-index everything.
- Call with path to re-index one file or subdirectory.
- Runs incrementally: skips files unchanged since last index.

## `graph_find`

Prefix search by symbol name. Returns nodes matching the prefix across all files.
- Narrow with language ("rust" | "go" | "python") or kind ("fn" | "struct" | "class" | ...).
- Returns fqn, file, line for each match.

## `graph_file_symbols`

Returns all symbols in a given file, ordered by line.
- Use the project-relative path (e.g. "src/db/store.rs").

## `graph_callers`

Returns nodes that import or contain-edge-point-to a given FQN.
- Useful for finding all callers or all files that import a module.

## `graph_callees`

Returns all outgoing edges (imports, contains) from a given FQN.

## `graph_neighbors`

Direct in/out edges of a node. Lighter than traverse for one-hop lookups.

## `graph_traverse`

BFS from a start FQN. direction: "out" (default), "in", "both". depth: 1-5 (default 2).
- Use "out" to see what a node depends on.
- Use "in" to see what depends on a node.
- Use "both" to see the local neighborhood.

## `graph_hubs`

Top N nodes by total degree (in + out). These are the architectural hotspots.
- High out_degree: imports/uses many things (likely core utilities).
- High in_degree: imported/used by many things (likely stable interfaces).

## FQN format

All FQNs follow: `{rel_file_path}::{container}::{name}` or `{rel_file_path}::{name}` for top-level.

Examples:
- `src/db/store.rs` -- file node
- `src/db/store.rs::GraphStore` -- struct
- `src/db/store.rs::GraphStore::open` -- method
- `cmd/main.go::main` -- Go function

## Index freshness

The graph is updated on file changes (if `--watch` is enabled) and on server start (if `--scan-on-start` is enabled).
Call `graph_index` to force a fresh scan at any time.
