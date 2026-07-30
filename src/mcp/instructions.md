Local agent code graph store. Indexes Rust/Go/Python via AST. Builds structural graph (contains/imports) plus inferred call graph (calls edges).

## Tools

- `graph_stats`: graph counts; node/edge totals, language and kind breakdown
- `graph_index`: re-scans project or specific path; skips unchanged files; re-resolves call graph. No args = full re-index; with `path` = single file or directory
- `graph_find`: prefix search by symbol name; returns FQN, kind, line. Optional: `language` ("rust"|"go"|"python"), `kind` ("fn"|"struct"|"class"|...), `limit` (default 20)
- `graph_file_symbols`: all symbols in file ordered by line. Use project-relative path (e.g. "src/db/store.rs")
- `graph_callers`: nodes with edges pointing to FQN; finds callers (`calls`), importers (`imports`), or parent containers (`contains`)
- `graph_callees`: outgoing edges from FQN; what it contains, imports, calls, or implements
- `graph_neighbors`: direct in/out edges of node; one-hop; lighter than traverse. Optional: `kind` filter ("contains"/"imports"/"implements"/"calls")
- `graph_traverse`: BFS from start FQN. `direction`: "out" (default)/"in"/"both"; `depth`: 1-5 (default 2). "out" = what node depends on; "in" = what depends on node; "both" = local neighborhood
- `graph_hubs`: top-N nodes by total degree (in+out); architectural hotspots. Optional: `top_n` (default 10)

## Output

JSON-RPC envelope stays JSON. Row-oriented tool text = TOON tables; field names not repeated per row. `graph_stats`/`graph_index` keep compact JSON; small aggregate objects, no TOON win.

- Symbol rows: `fqn`, `kind`, `line`
- Caller rows: `fqn`, node `kind`, `line`, edge kind as `via`, `confidence`
- Callee rows: `to_fqn`, edge `kind`, `confidence`
- Neighbor rows: outgoing = `fqn`, `via`; incoming = `fqn`, node `kind`, `line`, `via`
- Traversal rows: `nodes` = `depth`, `fqn`, `kind`, `line`; `edges` = `from_fqn`, `kind`, `to_fqn`
- Hub rows: `fqn`, `kind`, `line`, `in_degree`, `out_degree`

`confidence` always present; keeps rows uniform, TOON-encodable as tables. `extracted` = parser-derived; `inferred` = call-resolution-derived. Callers omit queried target; hubs omit derivable total degree.

## Edge kinds

| Kind | Meaning |
|---|---|
| `contains` | Parent scope contains child (file -> top-level, struct -> method) |
| `imports` | File imports module or path |
| `implements` | Type implements trait or interface |
| `calls` | Function or method directly invokes another (inferred; confidence = inferred) |

`calls` edges: resolved by same-language name uniqueness. External/stdlib calls and ambiguous dispatch are dropped. Confidence is `inferred`; may miss polymorphic dispatch.

## Workflow

### Session start

1. `graph_stats`; if `total_nodes=0`, run `graph_index` first
2. `graph_hubs`; orient in architecture, find hotspots
3. `graph_find` or `graph_file_symbols`; locate specific symbols
4. `graph_callers`/`graph_callees`; trace dependencies and callers

### Finding who calls function

```
graph_callers("src/db/store.rs::GraphStore::index_file")
```

Returns nodes with `calls` edge pointing to FQN. Use `graph_neighbors` with `kind="calls"` for same result with directional control.

### Graph vs grep

Graph tools for structural questions; grep for full-text search.

Prefer graph for:
- Locate symbol: `graph_find`
- All symbols in file: `graph_file_symbols`
- Who imports/calls something: `graph_callers`
- What something depends on/calls: `graph_callees`
- Navigate architecture: `graph_hubs` -> `graph_traverse`

### Graph navigation

Use when you have FQNs and want to explore connections, not discover from scratch:

- `graph_neighbors`: immediate links from/to node; one hop
- `graph_traverse`: BFS cluster from seed; deeper dependency chains
- `graph_hubs`: most-connected nodes; good orientation on unfamiliar project
- `graph_stats`: graph shape overview; check before any session

### Degree interpretation

| Metric | High value means |
|---|---|
| `out_degree` | Depends on many things; core utilities |
| `in_degree` | Depended on by many; stable interfaces |

## FQN format

`{rel_file_path}::{container}::{name}` or `{rel_file_path}::{name}` for top-level.

Examples:
- `src/db/store.rs` (file node)
- `src/db/store.rs::GraphStore` (struct)
- `src/db/store.rs::GraphStore::open` (method)
- `src/models.rs::User::Display::fmt` (Rust trait-impl method)
- `cmd/main.go::main` (Go function)

## Index freshness

Graph updates on file change (`--watch`) and server start (`--scan-on-start`). Call-graph resolution runs automatically after every scan and after every file-watcher batch. Call `graph_index` to force fresh scan and re-resolution. Incremental scans compare mtimes at Unix-second granularity; two writes within one second may need `graph_index` after the final write.
