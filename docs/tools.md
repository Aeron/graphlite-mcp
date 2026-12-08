# Tools Reference

This document describes every MCP tool the server exposes. For the code
graph schema and FQN format, see [graph.md](graph.md). For installation, the
full CLI shape, and configuration, see [configuration.md](configuration.md).

MCP requests and tool arguments use JSON. Structured tool results are
encoded as [TOON](https://toonformat.dev). Row-oriented results use tables
that avoid repeating keys; `graph_stats` and `graph_index` use nested
objects for grouped counts. TOON displays DEL, C1 controls, and Unicode line
separators in string values as visible `\u{...}` escapes. Use CLI `--format json`
when you need the original value, such as an FQN containing one of these
characters. Tool errors remain plain text.

Caller and neighbor rows are intentionally flat. Caller rows contain `fqn`,
node `kind`, `line`, edge kind as `via`, and `confidence`. Neighbor output
separates uniform `outgoing` and `incoming` tables. Edge confidence is
always present as `extracted` or `inferred` so TOON retains tabular
encoding. Semantic search rows carry `fqn`, `kind`, `file`, `line`, and
`score` (cosine similarity; higher is better).

## Direct CLI

Every tool below is also available as `graphlite tool <name>` (names
omit the `graph_` prefix). See [configuration.md](configuration.md) for the
full command and flag reference.

## graph_index

Scans the project or a source path and repairs stale call edges. Pending
semantic embeddings refresh when enabled, even when the scan is unchanged.
Incremental scans use nanosecond mtimes. Use `force: true` after parser
upgrades or for changes that kept the same mtime. Returns updated counts as
a compact TOON object. Incomplete walks retain unseen indexed files instead of
treating filesystem errors as deletions. If embedding refresh fails, the tool
reports the failure and keeps the committed structural index and vectors.

Every MCP session can run this tool; proxy sessions forward it to the shared
worker that owns project maintenance. Direct `tool index` exits with an error
when the same per-project maintenance lock is held by the worker.

| Parameter | Required | Description |
|---|---|---|
| `path` | no | Source file or directory under the selected project root. Accepts a project-relative path, the same path prefixed by the selected root directory name, or an absolute path inside the root. Omit to scan the entire project. |
| `force` | no | Reparse files regardless of mtime and rebuild call edges. Defaults to `false`. |

## graph_stats

Returns node, edge, and file counts for the code graph, broken down by
language and kind, as a compact TOON object. Call this before other graph
tools; if `total_nodes` is 0, run `graph_index` first. Takes no parameters.

## graph_find

Locates code symbols by case-sensitive unqualified name prefix, not full
text. Use grep for exact text or `graph_semantic_search` for concepts when
enabled. File nodes are excluded unless `kind` is `file`. Returns flat TOON
rows with `fqn`, `kind`, and `line`.

| Parameter | Required | Description |
|---|---|---|
| `name` | yes | Case-sensitive prefix of an unqualified symbol name, not an FQN or full-text query |
| `language` | no | Exact source-language filter: `rust`, `go`, or `python` |
| `kind` | no | Exact node-kind filter: `file`, `fn`, `method`, `struct`, `enum`, `trait`, `interface`, `class`, `mod`, `const`, `var`, `type`, or `unknown` |
| `limit` | no | Maximum number of results to return (default 20, max 100) |

## graph_semantic_search

Finds code symbols by semantic meaning rather than identifier spelling. Use
for intent queries such as "retry failed requests", then pass returned FQNs
to `graph_neighbors` or `graph_traverse`. Only available when
[semantic search is enabled](configuration.md#semantic-search). Returns flat
TOON rows with `fqn`, `kind`, `file`, `line`, and cosine similarity `score`;
higher scores are better. If matching symbols exist but none have vectors,
the tool asks you to build embeddings. If only some have vectors, it searches
those available.

| Parameter | Required | Description |
|---|---|---|
| `query` | yes | Natural-language intent or concept to find in code |
| `language` | no | Exact source-language filter: `rust`, `go`, or `python` |
| `kind` | no | Exact non-file node-kind filter; `file` is rejected, it is not searchable |
| `limit` | no | Maximum number of results to return (default 20, max 100) |

## graph_file_symbols

Lists all code symbols in a known source file, ordered by line. Returns the
normalized project-relative `file` once and a `symbols` table with `symbol`,
`kind`, and `line`. An empty result has `symbols: []`.

`symbol` keeps the full scope within the file. To use a symbol with another
graph tool, join the returned `file`, `::`, and `symbol`. For example:

```toon
file: src/db/store.rs
symbols[2]{kind,line,symbol}:
  struct,30,GraphStore
  method,52,GraphStore::open
```

The method's FQN is `src/db/store.rs::GraphStore::open`. Use the returned
`file`, not the input path, which may be absolute or root-prefixed. This
shape replaces the previous array of `fqn` rows in MCP and both CLI formats.

| Parameter | Required | Description |
|---|---|---|
| `file` | yes | Source file under the selected project root. Accepts a project-relative path, the same path prefixed by the root directory name, or an absolute path inside the root |

## graph_callers

Finds nodes with edges pointing to an exact target: callers (`calls`),
importers (`imports`), or parent containers (`contains`). Import edges retain
raw language-specific paths, not node FQNs; pass that path to find importers.
Returns flat TOON rows with `fqn`, node `kind`, `line`, edge kind as `via`, and `confidence`.
`extracted` is parser-derived; `inferred` is call-resolution-derived and may
miss polymorphic dispatch.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact node FQN for calls/contains, or raw import path for imports |

## graph_callees

Finds all outgoing edges from an exact FQN: what the node contains,
imports, or calls. Returns flat TOON rows with `to_fqn`, edge kind, and
`confidence`.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact FQN returned by another graph tool; see [FQN format](graph.md#fqn-format) |

## graph_neighbors

Returns immediate incoming and outgoing neighbors of an exact FQN; lighter
than `graph_traverse` for one-hop navigation. Flat TOON output has outgoing
rows with `fqn` and edge kind as `via`; incoming rows also include node
`kind` and `line`.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact FQN returned by another graph tool |
| `kind` | no | Exact edge-kind filter: `contains` (parent scope to child), `imports` (file to module or path), or `calls` (caller to callee) |

## graph_traverse

Traverses deeper dependency chains from an exact start FQN; use after
locating a symbol, not for discovery from scratch. Returns TOON node rows
with `depth`, `fqn`, `kind`, and `line` plus edge rows with `from_fqn`,
`kind`, and `to_fqn`.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact FQN returned by another graph tool |
| `direction` | no | `out` (default) follows dependencies, `in` follows dependents, `both` follows the local neighborhood |
| `depth` | no | Maximum BFS depth (default 2, max 5) |

## graph_hubs

Returns the top nodes by total edge degree as flat TOON rows with `fqn`,
`kind`, `line`, `in_degree`, and `out_degree`. Use early to orient in an
unfamiliar project and find architectural hotspots. High `out_degree` means
the node depends on many things; high `in_degree` means many things depend
on it.

| Parameter | Required | Description |
|---|---|---|
| `top_n` | no | Number of top hub nodes to return (default 10, max 50) |
