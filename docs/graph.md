# Code Graph

This document describes the shape of the code graph GraphLite builds from
project source files. It applies uniformly to the MCP tools (see
[tools.md](tools.md)) and the direct CLI (see
[configuration.md](configuration.md)); both are thin interfaces over the
same underlying store.

## Graph schema

- **nodes**: id, kind, name, fqn, file, line, col, language, exact AST node content
- **edges**: from_id, to_fqn, kind (cascade-deleted when the source node is removed)
  - Edge kinds: `contains`, `imports`, `calls`
- **files**: path, language, mtime (staleness tracking)
- **node_embeddings**: one `f32_blob` vector per semantic code chunk, keyed to its node

Structural edges (`contains`, `imports`) are extracted directly from the AST
during parsing. Call edges (`calls`) are inferred after every scan by
resolving raw callee names against a same-language name index; see
[call-graph resolution](#call-graph-resolution) below.

## FQN format

All symbols use: `{relative_file_path}::{container}::{name}` or
`{relative_file_path}::{name}` for top-level.

Examples:
- `src/db/store.rs`: file node
- `src/db/store.rs::GraphStore`: struct
- `src/db/store.rs::GraphStore::open`: method
- `src/models.rs::User::Display::fmt`: trait-impl method
- `cmd/main.go::main`: Go function
- `mymodule/utils.py::MyClass::process`: Python method

## Semantic search

Each code symbol is one semantic chunk. Indexing embeds its language, kind,
FQN, and up to 2,000 characters of exact AST node source using fastembed
locally. Full AST node source remains in the node row; embeddings are stored
as `f32_blob` values in the same libsql database as the graph.

Unfiltered searches use the `libsql_vector_idx` DiskANN index for approximate
nearest neighbor retrieval. Searches filtered by language or kind use an
exact cosine scan. Both paths return cosine similarity scores, where higher
values indicate better matches.

Embeddings refresh automatically after startup scans, `graph_index`, direct
`tool index`, and file-watcher batches unless `--no-semantic-search` is set.
An existing database re-indexes source files during the next full startup
scan or explicit `graph_index`; when startup scanning is disabled, run
`graph_index` once after upgrading. See
[configuration.md](configuration.md#embedding-models) for the rules around
changing `--embedding-model` on an existing database.

## Call-graph resolution

After every scan (startup, `graph_index`, file watcher batch), a resolution
pass:
1. Reads all indexed files from the store and re-parses each for call sites
2. Resolves raw callee names against a same-language name index using
   name-uniqueness heuristics
3. Stores resolved edges as `calls` with `inferred` confidence

External/stdlib calls and ambiguous dispatch (multiple candidates, no type
info) are dropped. No LSP required.

## Index freshness

Incremental scans compare mtimes at Unix-second granularity. Two writes to
the same file within one second may need explicit `graph_index` after the
final write.
