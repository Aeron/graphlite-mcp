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
- **call_sites**: parser-extracted caller and raw callee pairs persisted with indexed nodes
- **files**: path, language, mtime (staleness tracking)
- **node_embeddings**: one `f32_blob` vector per semantic code chunk, keyed to its node

Structural edges (`contains`, `imports`) and call sites are extracted directly
from the AST during parsing. Call edges (`calls`) are inferred after scans that
change the graph by resolving persisted raw callees against a same-language
name index; see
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

The maintenance leader refreshes pending embeddings on startup and after
`graph_index` or direct `tool index`, even when a scan finds no source changes.
Watcher batches refresh embeddings after graph changes. Set
`--no-semantic-search` to disable this work. An existing database re-indexes
source files during the next full startup scan or explicit `graph_index`; when
startup scanning is disabled, run `graph_index` once after upgrading. See
[configuration.md](configuration.md#embedding-models) for the rules around
changing `--embedding-model` on an existing database.

## Call-graph resolution

After a startup or explicit scan changes the graph, or after a changed watcher
batch, a resolution pass:
1. Reads persisted call sites and the same-language name index from the store
2. Resolves raw callee names using name-uniqueness heuristics
3. Atomically replaces `calls` edges with `inferred` confidence

Resolution does not read or reparse project source.

External/stdlib calls and ambiguous dispatch (multiple candidates, no type
info) are dropped. No LSP required.

## Index freshness

Incremental scans compare mtimes at Unix-second granularity. Two writes to
the same file within one second may need explicit `graph_index` after the
final write.

One process owns database maintenance. Follower servers continue serving read
and query tools, but skip startup maintenance and watcher setup. They do not
promote automatically after the leader exits; restart the follower or start a
new process. See [configuration.md](configuration.md#database-maintenance-leadership).
