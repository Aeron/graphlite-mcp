# CLI reference

Run `graphlite serve` for the MCP server or `graphlite tool <command>` for
direct graph management. Both use the same project database.

See [configuration](configuration.md) for storage, project identity, and
shared workers. See [client setup](clients.md) to connect an agent and
[tools.md](tools.md) for tool behavior.

## Global options

Shared options accept CLI flags and, where listed, environment variables.
Flags take precedence. Global flags work before or after nested commands
under both `serve` and `tool`. Run `graphlite --help` for generated usage.

| Flag | Environment variable | Default | Description |
|---|---|---|---|
| `--project-path` | `GRAPHLITE_PROJECT_PATH` | First usable legacy MCP root under `serve`, otherwise the working directory. The working directory under `tool`. | Selects the project root to index. See [project identity](configuration.md#project-identity). |
| `--db-dir` | `GRAPHLITE_DB_DIR` | OS data directory / `graphlite-mcp` | Directory for per-project databases. See [storage locations](configuration.md#storage-locations). |
| `--allow-root` | `GRAPHLITE_ALLOW_ROOT` | `false` | Allows `/` as the project path. |
| `--allow-home` | `GRAPHLITE_ALLOW_HOME` | `false` | Allows the home directory as the project path. |
| `--scan-on-start[=<bool>]` | `GRAPHLITE_SCAN_ON_START` | `true` | Indexes the project on first server use. |
| `--no-scan-on-start` | None | `false` | Skips the startup scan, overriding `--scan-on-start` and its environment variable. |
| `--watch[=<bool>]` | `GRAPHLITE_WATCH` | `true` | Watches for file changes and reindexes affected files. |
| `--no-watch` | None | `false` | Disables watching, overriding `--watch` and its environment variable. |
| `--log-file` | `GRAPHLITE_LOG_FILE` | None | Appends logs to this file. Without it, `serve` logs to stderr and `tool` does not enable tracing. |
| `--log-level` | `GRAPHLITE_LOG_LEVEL` | `info` | Sets the minimum log level when no valid `RUST_LOG` filter is set. Accepts `trace`, `debug`, `info`, `warn`, or `error`. |
| None | `RUST_LOG` | None | Sets a `tracing` filter and overrides `--log-level`. |

`--allow-root` and `--allow-home` are presence flags. To disable an allowance
enabled through the environment, unset its variable or set it to `false`.
`--watch` and `--scan-on-start` accept an optional boolean with `=`. With no
value, they mean `true`. These two settings only affect `serve`.

## Commands

```
graphlite [GLOBAL OPTIONS] <COMMAND>
```

| Command | Description |
|---|---|
| [`serve`](#serve) | Runs the MCP server over stdio |
| [`tool`](#tool) | Runs one graph tool directly against the project database |

A subcommand is required; `graphlite` alone prints usage and exits.

### `serve`

Runs the MCP server over stdio. Takes no options beyond the
[global options](#global-options).

```sh
graphlite serve
```

MCP clients must invoke this subcommand. The server exposes nine `graph_*`
tools, documented in [tools.md](tools.md). See [client setup](clients.md)
for registration examples.

### `tool`

Runs one graph operation directly against the project database and writes
the result to stdout. CLI command names omit the MCP tools' `graph_` prefix.

```sh
graphlite tool index
graphlite tool find GraphStore --kind struct
graphlite tool callers 'src/db/store.rs::GraphStore::open'
graphlite tool stats --format json
```

Use the same project path and database directory as the MCP client to query
its graph. Query commands open an existing index read-only and return empty
results if it does not exist. Text output is the default. Use JSON for scripts.

```
graphlite tool [--format <text|json>] <tool-command>
```

| Option | Default | Description |
|---|---|---|
| `--format <text\|json>` | `text` | Selects output for the command. `text` emits TOON. `json` emits structured JSON. |

Conventions shared by every subcommand below:

- Scalar inputs such as names, fully qualified names (FQNs), and file paths
  are positional. Everything else is a kebab-case flag.
- Run `graphlite tool <command> --help` for generated usage.

Each subcommand below wraps the identically named MCP tool; see
[tools.md](tools.md) for full parameter semantics, defaults, and behavior.

#### `tool index`

Rescans the project or one path. Wraps [`graph_index`](tools.md#graph_index).

```
graphlite tool index [path] [--force]
```

| Argument | Kind | Description |
|---|---|---|
| `path` | positional, optional | Source file or directory under the selected project root; omit to scan the entire project |
| `--force` | flag | Reparse files even when their mtimes match the index and rebuild call edges |

Use `--force` after parser upgrades or when edits preserve modification times.
The command exits with an error if another process owns maintenance for the
same project. Run `graph_index` through the MCP client if its worker already
owns that project. See [shared worker election](configuration.md#shared-worker-election).

#### `tool stats`

Shows graph-level statistics. Wraps [`graph_stats`](tools.md#graph_stats).
Takes no arguments beyond `--format`.

```sh
graphlite tool stats
```

#### `tool find`

Finds symbols by case-sensitive name prefix. Wraps
[`graph_find`](tools.md#graph_find).

```
graphlite tool find <name> [options]
```

| Argument | Kind | Description |
|---|---|---|
| `name` | positional, required | Case-sensitive unqualified symbol name prefix |
| `--language` | flag | Exact source-language filter |
| `--kind` | flag | Exact node-kind filter |
| `--limit` | flag | Maximum number of results (default 20, max 100) |

#### `tool file-symbols`

Lists all symbols in one source file. Wraps
[`graph_file_symbols`](tools.md#graph_file_symbols).

```
graphlite tool file-symbols <file>
```

| Argument | Kind | Description |
|---|---|---|
| `file` | positional, required | Source file under the selected project root |

#### `tool callers`

Lists nodes with edges pointing to one symbol. Wraps
[`graph_callers`](tools.md#graph_callers).

```
graphlite tool callers <fqn>
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact node FQN, or raw language-specific import path for importers |

#### `tool callees`

Lists outgoing edges from one symbol. Wraps
[`graph_callees`](tools.md#graph_callees).

```
graphlite tool callees <fqn>
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact FQN returned by another graph tool |

#### `tool neighbors`

Lists immediate incoming and outgoing neighbors. Wraps
[`graph_neighbors`](tools.md#graph_neighbors).

```
graphlite tool neighbors <fqn> [options]
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact FQN returned by another graph tool |
| `--kind` | flag | Exact edge-kind filter: `contains`, `imports`, or `calls` |

#### `tool traverse`

Traverses graph dependencies breadth first. Wraps
[`graph_traverse`](tools.md#graph_traverse).

```
graphlite tool traverse <fqn> [options]
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact FQN returned by another graph tool |
| `--direction` | flag | Edge direction: `out` (default), `in`, or `both` |
| `--depth` | flag | Maximum breadth-first traversal depth (default 2, max 5) |

#### `tool hubs`

Lists nodes with the highest total edge degree. Wraps
[`graph_hubs`](tools.md#graph_hubs).

```
graphlite tool hubs [options]
```

| Argument | Kind | Description |
|---|---|---|
| `--top-n` | flag | Maximum hub count (default 10, max 50) |
