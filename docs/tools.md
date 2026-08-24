# Tools Reference

This document describes every MCP tool the server exposes. For the code
graph schema and FQN format, see [graph.md](graph.md). For installation, the
full CLI shape, and configuration, see [configuration.md](configuration.md).

MCP requests and tool arguments use JSON. Structured tool results are
encoded as [TOON](https://toonformat.dev). Row-oriented results use tables
that avoid repeating keys; `graph_stats` and `graph_index` use nested
objects for grouped counts. Tool errors remain plain text.

Caller and neighbor rows are intentionally flat. Caller rows contain `fqn`,
node `kind`, `line`, edge kind as `via`, and `confidence`. Neighbor output
separates uniform `outgoing` and `incoming` tables. Edge confidence is
always present as `extracted` or `inferred` so TOON retains tabular
encoding. Semantic search rows carry `fqn`, `kind`, `file`, `line`, and
`score` (cosine similarity; higher is better).

## Direct CLI

Every tool below is also available as `graphlite-mcp tool <name>` (names
omit the `graph_` prefix). See [configuration.md](configuration.md) for the
full command and flag reference.

## graph_index

Forces a fresh scan of the project or a source path under the selected
project root. Call-graph resolution runs only when the scan changes the graph.
Pending semantic embeddings refresh whenever semantic search is enabled, even
when the scan is unchanged. Use after the final write when multiple writes may
share a Unix-second mtime. Returns updated counts as a compact TOON object.

Only the maintenance leader can run this tool. Follower servers return a
normal tool error and continue serving read and query tools. Followers do not
promote automatically; restart the follower or start a new process after the
leader exits. Direct `tool index` exits with an error when the same maintenance
lock is held by another process.

| Parameter | Required | Description |
|---|---|---|
| `path` | no | Source file or directory under the selected project root. Accepts a project-relative path, the same path prefixed by the selected root directory name, or an absolute path inside the root. Omit to scan the entire project. |

## graph_stats

Returns node, edge, and file counts for the code graph, broken down by
language and kind, as a compact TOON object. Call this before other graph
tools; if `total_nodes` is 0, run `graph_index` first. Takes no parameters.

## graph_find

Locates code symbols by case-sensitive unqualified name prefix, not full
text. Use `graph_semantic_search` for concepts and grep for exact text.
File nodes are excluded unless `kind` is `file`. Returns flat TOON rows with
`fqn`, `kind`, and `line`.

| Parameter | Required | Description |
|---|---|---|
| `name` | yes | Case-sensitive prefix of an unqualified symbol name, not an FQN or full-text query |
| `language` | no | Exact source-language filter: `rust`, `go`, or `python` |
| `kind` | no | Exact node-kind filter: `file`, `fn`, `method`, `struct`, `enum`, `trait`, `interface`, `class`, `mod`, `const`, `var`, `type`, or `unknown` |
| `limit` | no | Maximum number of results to return (default 20, max 100) |

## graph_semantic_search

Finds code symbols by semantic meaning rather than identifier spelling. Use
for intent queries such as "retry failed requests", then pass returned FQNs
to `graph_neighbors` or `graph_traverse`. Unavailable with
`--no-semantic-search`. Returns flat TOON rows with `fqn`, `kind`, `file`,
`line`, and cosine similarity `score`; higher scores are better.

| Parameter | Required | Description |
|---|---|---|
| `query` | yes | Natural-language intent or concept to find in code |
| `language` | no | Exact source-language filter: `rust`, `go`, or `python` |
| `kind` | no | Exact non-file node-kind filter; `file` is rejected, it is not searchable |
| `limit` | no | Maximum number of results to return (default 20, max 100) |

## graph_file_symbols

Lists all code symbols in a known source file, ordered by line. Returns
flat TOON rows with `fqn`, `kind`, and `line`.

| Parameter | Required | Description |
|---|---|---|
| `file` | yes | Source file under the selected project root. Accepts a project-relative path, the same path prefixed by the root directory name, or an absolute path inside the root |

## graph_callers

Finds nodes with edges pointing to an exact FQN: callers (`calls`),
importers (`imports`), or parent containers (`contains`). Returns flat TOON
rows with `fqn`, node `kind`, `line`, edge kind as `via`, and `confidence`.
`extracted` is parser-derived; `inferred` is call-resolution-derived and may
miss polymorphic dispatch.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact FQN returned by another graph tool; see [FQN format](graph.md#fqn-format) |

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
