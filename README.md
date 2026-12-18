# GraphLite MCP

A local MCP server and CLI for navigating code structure. GraphLite parses source with **tree-sitter** and stores the resulting code graph in **libsql** (SQLite).

Companion to [memlite-mcp](https://github.com/Aeron/memlite-mcp). Where memlite stores agent memories, graphlite indexes the project's source code. They cross-link via memlite's `refs` field: memory entries can point to FQNs that graphlite resolves to real graph nodes.

## What it does

GraphLite parses Rust, Go, and Python source files using tree-sitter. It builds a directed graph of code symbols and their relationships:

- **Structural edges** (extracted): `contains` (scope hierarchy), `imports` (module imports)
- **Call edges** (inferred): `calls`, resolved from persisted call sites by name uniqueness across all indexed files after scans that change the graph

Agents can:

- Find symbol definitions by name without grepping
- See all symbols in a file (outline)
- Trace who imports a module or calls a function
- Navigate the architecture from high-degree hub nodes
- Run BFS traversal from any node

For the code graph schema and FQN format, see [docs/graph.md](docs/graph.md).

## Features

- **Local indexing and queries**: source code and queries stay on the machine; no API keys or model downloads
- **Single local database**: one libsql SQLite file per project
- **Three languages**: Rust, Go, Python (via tree-sitter)
- **Incremental indexing**: re-indexes only files whose mtime changed
- **File watching**: the shared worker automatically re-indexes changed files (opt-out with `--no-watch`)
- **Scan on start**: the shared worker indexes the project on first use (opt-out with `--no-scan-on-start`)
- **On-demand indexing**: `graph_index` or `tool index` triggers a scan at any time when maintenance ownership is available
- **Direct CLI access**: runs every graph tool without an MCP client
- **Call-graph resolution**: scans persist call sites; changed scans and watcher batches infer `calls` edges without reparsing source during resolution
- **Shared worker election**: ordinary `serve` processes elect one worker per database directory; the rest become lightweight proxies and promote automatically if the worker exits
- **Resource sharing**: active projects keep one database handle and, when enabled, one watcher each
- **Graph traversal**: BFS, callers, callees, neighbors, hub detection
- **Compact graph output**: structured tool results use TOON v4.1 objects and tables
- **FQN-based addressing**: every symbol has a stable `file::container::name` key

## Build

Requires Rust 1.91 or newer.

```sh
cargo build --release --locked
```

To install the release binary into Cargo's binary directory:

```sh
cargo install --path . --locked
```

Cargo's binary directory must be on your `PATH` to run the installed command.

## Development

With [just](https://just.systems/) installed, run `just` to list available commands.

```sh
just check
just release
just install
just run --help
just test -- --test-threads=1
```

`just check` checks formatting, runs Clippy on all targets, and runs tests. Build,
install, lint, and test recipes forward extra arguments to Cargo; `just run`
forwards them to GraphLite.

## Configuration

Run the MCP server with `graphlite serve`.

**Upgrading from a build with semantic search:** GraphLite does not migrate or
modify incompatible graph caches. Follow the
[upgrade steps](docs/configuration.md#upgrade-from-a-build-with-semantic-search)
to update all clients, restart the servers, and reindex. The
[decision record](docs/decisions/semantic-search-removal.md) explains why.

For all flags, env vars, and the full CLI reference, see
[docs/configuration.md](docs/configuration.md).

## MCP server

MCP host configurations must invoke the `serve` subcommand:

```sh
graphlite serve
```

The server exposes nine `graph_*` tools. See [docs/tools.md](docs/tools.md)
for the full reference.

All `serve` processes are peers. The first process for a database directory
elects itself as the shared worker; later processes keep their MCP sessions
local and proxy graph operations to it. One worker can host many projects,
with one database per active project and one watcher if enabled. If the worker
exits, a proxy promotes itself and the others reconnect automatically.
In-flight requests are not replayed and can fail even if a write committed.
Verify whether a write took effect before retrying it.

## Direct CLI

The same operations are available under the singular `tool` namespace. Tool
names omit the redundant `graph_` prefix:

```sh
graphlite tool index
graphlite tool find GraphStore --kind struct
graphlite tool callers 'src/db/store.rs::GraphStore::open'
graphlite tool stats --format json
```

Text output (TOON) is the default. Add `--format json` for scripts. Global
configuration flags can appear before or after nested subcommands. `tool index`
exits with an error when another process owns database maintenance. Other
direct commands do not acquire the maintenance lock.

For the full command and flag reference, see
[docs/configuration.md](docs/configuration.md). For the code graph schema,
FQN format and call-graph resolution, see
[docs/graph.md](docs/graph.md). For per-tool parameters, see
[docs/tools.md](docs/tools.md).

## Integration with memlite-mcp

memlite memories carry an optional `refs` field for file paths and symbol names. Point them at graphlite FQNs:

```json
{
  "content": "GraphStore::index_file deletes stale nodes before reinserting",
  "memory_type": "project",
  "refs": ["src/db/store.rs::GraphStore::index_file"]
}
```

An agent can resolve the ref via `graph_callers` or `graph_neighbors` to navigate from the memory to live code context.

**Reindex after upgrading the parser.** Run `graph_index` with `force: true`
or `graphlite tool index --force` to reparse unchanged files. Unambiguous
keys stay unchanged. Colliding Rust methods include the receiver and trait
arguments, as in `a.rs::S::From<u8>::from`. Remaining ties and repeated Go
initializers use source order within each group (`b.go::init#1`, `b.go::init#2`).
Adding, removing, or reordering declarations can change these keys or which
body an ordinal refers to. Reindexing does not rewrite external references.
Use `graph_file_symbols` to check affected keys and update memlite `refs`
and other saved references manually.

## Contributing

You’re welcome to fork GraphLite, report bugs, suggest improvements, and submit
pull requests. Please be kind and respectful of everyone’s time. Maintainers
and authors don’t owe you a response, support, a fix, or acceptance of your
contribution. Participation is an invitation to collaborate, not an obligation
for anyone else.

AI-assisted contributions are welcome, but you remain responsible for what you
submit. Read and follow the [AI usage policy](AI_POLICY.md) before contributing.
