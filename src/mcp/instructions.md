Local agent code graph and semantic symbol index. Rust/Go/Python AST. Structural graph (contains/imports), inferred call graph (calls), local code embeddings.

## Tools

- `graph_stats`: graph counts; node/edge totals, language and kind breakdown
- `graph_index`: re-scans project or specific path; skips unchanged files; re-resolves call graph. No args = full re-index; `path` accepts a project-relative path, the same path prefixed by selected root directory name, or an absolute path inside selected root
- `graph_find`: prefix search by symbol name; returns FQN, kind, line. Optional: `language` ("rust"|"go"|"python"), `kind` ("fn"|"struct"|"class"|...), `limit` (default 20)
- `graph_semantic_search`: intent search over semantic code chunks. Required: `query`. Optional: `language` ("rust"|"go"|"python"), `kind` (non-file node kind), `limit` (default 20, max 100)
- `graph_file_symbols`: all symbols in file ordered by line. Accepts a project-relative path, the same path prefixed by selected root directory name, or an absolute path inside selected root
- `graph_callers`: nodes with edges pointing to FQN; finds callers (`calls`), importers (`imports`), or parent containers (`contains`)
- `graph_callees`: outgoing edges from FQN; what it contains, imports, or calls
- `graph_neighbors`: direct in/out edges of node; one-hop; lighter than traverse. Optional: `kind` filter ("contains"/"imports"/"calls")
- `graph_traverse`: BFS from start FQN. `direction`: "out" (default)/"in"/"both"; `depth`: 1-5 (default 2). "out" = what node depends on; "in" = what depends on node; "both" = local neighborhood
- `graph_hubs`: top-N nodes by total degree (in+out); architectural hotspots. Optional: `top_n` (default 10)

## Output

JSON-RPC envelope stays JSON. Structured tool text uses TOON. Row-oriented results use tables; `graph_stats` and `graph_index` use nested objects for grouped counts.

- Symbol rows: `fqn`, `kind`, `line`
- Semantic rows: flat `fqn`, `kind`, `file`, `line`, `score`; higher cosine similarity score is better
- Caller rows: `fqn`, node `kind`, `line`, edge kind as `via`, `confidence`
- Callee rows: `to_fqn`, edge `kind`, `confidence`
- Neighbor rows: outgoing = `fqn`, `via`; incoming = `fqn`, node `kind`, `line`, `via`
- Traversal rows: `nodes` = `depth`, `fqn`, `kind`, `line`; `edges` = `from_fqn`, `kind`, `to_fqn`
- Hub rows: `fqn`, `kind`, `line`, `in_degree`, `out_degree`

`confidence` always present; keeps rows uniform, TOON-encodable as tables. `extracted` = parser-derived; `inferred` = call-resolution-derived. Callers omit queried target; hubs omit derivable total degree.

## Semantic search

Code symbol = semantic chunk. Embedded text: language + kind + FQN + first 2,000 chars of exact AST node source. fastembed local. Embeddings: `f32_blob` in same libsql DB.

No language/kind filter: `libsql_vector_idx` DiskANN, unfiltered ANN retrieval. Language or kind filter present: exact cosine scan.

Default model: code-specific `jina-embeddings-v2-base-code` (768 dimensions). BGE Small, Base, Large, and multilingual M3 remain available. M3 uses 1024 dimensions and an 8192-token context, but downloads roughly 2.3 GB. Model downloads once on first embedding use into OS cache / `graphlite-mcp`; cache configurable by `--embedding-cache-dir` or `GRAPHLITE_EMBEDDING_CACHE_DIR`. Model selection: `--embedding-model` or `GRAPHLITE_EMBEDDING_MODEL`. Existing DB requires original model or rebuild; databases using the previous BGE Small default must select it explicitly. Source and queries stay local. No API key.

CLI: `graphlite-mcp tool semantic-search 'intent query' [--language ...] [--kind ...] [--limit ...]`.

## Edge kinds

| Kind | Meaning |
|---|---|
| `contains` | Parent scope contains child (file -> top-level, struct -> method) |
| `imports` | File imports module or path |
| `calls` | Function or method directly invokes another (inferred; confidence = inferred) |

`calls` edges: resolved by same-language name uniqueness. External/stdlib calls and ambiguous dispatch are dropped. Confidence is `inferred`; may miss polymorphic dispatch.

## Workflow

### Session start

1. `graph_stats`; if `total_nodes=0`, run `graph_index` first
2. `graph_hubs`; orient in architecture, find hotspots
3. `graph_semantic_search`; find code by intent when names unknown
4. `graph_find` or `graph_file_symbols`; locate known symbols
5. `graph_callers`/`graph_callees`; trace dependencies and callers

### Finding code by intent

```
graph_semantic_search(query="retry failed network requests", language="rust", kind="fn", limit=20)
```

Returns ranked symbol rows. Start from best FQN; expand with `graph_neighbors`, `graph_callers`, or `graph_callees`.

### Finding who calls function

```
graph_callers("src/db/store.rs::GraphStore::index_file")
```

Returns nodes with `calls` edge pointing to FQN. Use `graph_neighbors` with `kind="calls"` for same result with directional control.

### Graph vs grep

Graph tools for structural and intent questions. grep for exact text.

Prefer graph for:
- Find code by intent: `graph_semantic_search`
- Locate known symbol: `graph_find`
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

Graph updates on file change (`--watch`) and server start (`--scan-on-start`). Call graph and embeddings refresh after startup scans, `graph_index`, direct `tool index`, and watcher batches. Call `graph_index` to force fresh graph and embeddings; required once after upgrade when startup scan disabled. Incremental scans compare mtimes at Unix-second granularity; two writes within one second may need `graph_index` after final write.
