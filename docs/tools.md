# Tools reference

GraphLite exposes the nine MCP tools below. See [graph.md](graph.md) for the
schema and symbol names, the [CLI reference](cli.md) for direct commands,
[configuration](configuration.md) for storage and worker settings, or the
[README](../README.md#usage) for installation.

MCP requests and tool arguments use JSON. Structured tool results are
encoded as [TOON v4.1](https://toonformat.dev). Row-oriented results use tables
that avoid repeating keys; `graph_stats` and `graph_index` use nested
objects for grouped counts. TOON displays DEL, C1 controls, and Unicode line
separators in string values as visible `\u{...}` escapes. Use CLI `--format json`
when you need the original value, such as an FQN containing one of these
characters. Tool errors remain plain text.

Caller and neighbor rows are intentionally flat. Caller rows contain `fqn`,
node `kind`, `line`, edge kind as `via`, and `confidence`. Neighbor output
separates uniform `outgoing` and `incoming` tables. Edge confidence is
always present as `extracted` or `inferred` so TOON retains tabular
encoding. Edge navigation budgets count rows, not bytes. A truncation flag
means the row budget omitted results, not that the requested depth was reached.

## Direct CLI

Every tool below is also available as `graphlite tool <name>`. CLI names
omit the `graph_` prefix. See the [CLI reference](cli.md) for commands,
options, and flags.

## graph_index

Scans the project or a source path and repairs stale call edges.
Incremental scans use nanosecond mtimes. Use `force: true` after parser
upgrades or for changes that kept the same mtime. Returns updated counts as
a compact TOON object. Incomplete walks retain unseen indexed files instead of
treating filesystem errors as deletions. Even if a scan fails, GraphLite
attempts to publish calls for committed files before reporting the error.

Every MCP session can run this tool; proxy sessions forward it to the shared
worker that owns project maintenance. If the worker observes cancellation before
a scan starts, it skips the scan. Once a scan starts, the worker holds the lock
through call repair even if the caller cancels or disconnects. The proxy does
not replay cancelled requests. Direct `tool index` exits with an error when the
same per-project maintenance lock is held by the worker.

| Parameter | Required | Description |
|---|---|---|
| `path` | no | Source file or directory under the selected project root. Accepts a project-relative path, the same path prefixed by the selected root directory name, or an absolute path inside the root. Omit to scan the entire project. |
| `force` | no | Reparse files regardless of mtime and rebuild call edges. Defaults to `false`. |

## graph_stats

Returns node, edge, and file counts for the code graph, broken down by
language and kind, as a compact TOON object. Takes no parameters.

Both `graph_stats` and `graph_index` report `calls_current`. This flag means
inferred calls match the committed sites in the same snapshot, not that all
source files were read. CLI `stats` and `index` also report this flag.

MCP adds `startup` for the shared project's initial maintenance attempt:

- `pending`: poll again. Counts can be nonzero before indexing finishes.
- `ready`: the startup scan and call resolution succeeded.
- `skipped`: startup scanning was disabled. Call repair still ran.
- `failed`: the scan or call repair failed. Results may be partial.

After startup, run a full `graph_index` if startup failed or was skipped,
`total_nodes` is zero, or `calls_current` is false. A successful full index
supersedes the initial result. It does not change the historical `startup` field.

## graph_find

Matches the start of a symbol's unqualified name, with case sensitivity.
Use grep to search source text. The tool skips file nodes unless `kind` is
`file`. It returns TOON rows with `fqn`, `kind`, and `line`, sorted by name
then FQN.

| Parameter | Required | Description |
|---|---|---|
| `name` | yes | Case-sensitive prefix of an unqualified symbol name, not an FQN or full-text query |
| `language` | no | Exact source-language filter: `rust`, `go`, or `python` |
| `kind` | no | Exact node-kind filter: `file`, `fn`, `method`, `struct`, `enum`, `trait`, `interface`, `class`, `mod`, `const`, `var`, `type`, or `unknown` |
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
Returns a `callers` table with `fqn`, node `kind`, `line`, edge kind as `via`,
and `confidence`. The table has at most 250 rows. `truncated` is `true` if
more rows matched.
`extracted` is parser-derived; `inferred` is call-resolution-derived and may
miss polymorphic dispatch.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact node FQN for calls/contains, or raw import path for imports |

## graph_callees

Finds outgoing edges from an exact FQN: what the node contains, imports,
or calls. Returns a `callees` table with `to_fqn`, edge kind, and `confidence`.
The table has at most 250 rows. `truncated` is `true` if more rows matched.

`graph_callers` and `graph_callees` now wrap their former top-level arrays
in objects in MCP and both CLI formats.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact FQN returned by another graph tool; see [FQN format](graph.md#fqn-format) |

## graph_neighbors

Returns immediate incoming and outgoing neighbors of an exact FQN; lighter
than `graph_traverse` for one-hop navigation. Flat TOON output has outgoing
rows with `fqn` and edge kind as `via`; incoming rows also include node
`kind` and `line`. Each direction returns at most 250 rows. Check
`outgoing_truncated` and `incoming_truncated` separately.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact FQN returned by another graph tool |
| `kind` | no | Exact edge-kind filter: `contains` (parent scope to child), `imports` (file to module or path), or `calls` (caller to callee) |

## graph_traverse

Traverses deeper dependency chains from an exact start FQN; use after
locating a symbol, not for discovery from scratch. Returns TOON node rows
with `depth`, `fqn`, `kind`, and `line` plus edge rows with `from_fqn`,
`kind`, and `to_fqn`. Results follow breadth-first order and include up to
250 nodes (including the start) and 500 unique edges. `truncated` is `true`
if the next edge or node would exceed either budget. Edges to raw import
paths can appear without a matching node.

| Parameter | Required | Description |
|---|---|---|
| `fqn` | yes | Exact FQN returned by another graph tool |
| `direction` | no | `out` (default) follows dependencies, `in` follows dependents, `both` follows the local neighborhood |
| `depth` | no | Maximum BFS depth (default 2, max 5) |

## graph_hubs

Returns the top nodes by total edge degree as flat TOON rows with `fqn`,
`kind`, `line`, `in_degree`, and `out_degree`. Use early to orient in an
unfamiliar project and find architectural hotspots. Ties sort by FQN. High `out_degree` means
the node depends on many things; high `in_degree` means many things depend
on it.

| Parameter | Required | Description |
|---|---|---|
| `top_n` | no | Number of top hub nodes to return (default 10, max 50) |
