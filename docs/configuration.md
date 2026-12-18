# Configuration and CLI Reference

The defaults are sane. Run `graphlite serve` for the MCP server, or
`graphlite tool <command>` for direct graph queries. This document
covers every command, subcommand, and option; for the code graph schema and
FQN format, see [graph.md](graph.md), and for per-tool semantics, see
[tools.md](tools.md).

## Global options

All shared options are available as global CLI flags and env vars. Global
flags work before or after nested commands, under both `serve` and `tool`.
Run `graphlite --help` for Clap's own generated usage listing.

| Flag | Env var | Default | Description |
|---|---|---|---|
| `--project-path` | `GRAPHLITE_PROJECT_PATH` | first usable legacy MCP root, or CWD | Project root to index |
| `--db-dir` | `GRAPHLITE_DB_DIR` | OS data dir / `graphlite-mcp` | Directory for per-project DB files |
| `--scan-on-start[=<bool>]` | `GRAPHLITE_SCAN_ON_START` | `true` | Index project on server start |
| `--no-scan-on-start` | | `false` | Skip startup scan, overriding `--scan-on-start` and its env var |
| `--watch[=<bool>]` | `GRAPHLITE_WATCH` | `true` | Watch for file changes |
| `--no-watch` | | `false` | Disable watching, overriding `--watch` and its env var |
| `--allow-root` | `GRAPHLITE_ALLOW_ROOT` | `false` | Allow `/` as project path |
| `--allow-home` | `GRAPHLITE_ALLOW_HOME` | `false` | Allow home directory as project path |
| `--log-file` | `GRAPHLITE_LOG_FILE` | - | Write logs to file instead of stderr |
| `--log-level` | `GRAPHLITE_LOG_LEVEL` | `info` | Minimum log level |

After changing ignore rules, run `graph_index` without a path to reconcile
indexed files with the current rules.

## Upgrade from a build with semantic search

GraphLite keeps schema version 1. It rejects caches with an incompatible layout
or version without changing them.

1. Stop all `graphlite serve` processes and replace their binaries. Old and
   new processes cannot share a worker.
2. Remove `--semantic-search`, `--no-semantic-search`, `--embedding-model`,
   `--embedding-max-batch-size`, and `--embedding-cache-dir` from client
   commands and scripts. GraphLite ignores `GRAPHLITE_SEMANTIC_SEARCH`,
   `GRAPHLITE_NO_SEMANTIC_SEARCH`, and the `GRAPHLITE_EMBEDDING_*` variables.
3. Delete the old graph caches, or set `--db-dir` or `GRAPHLITE_DB_DIR` to the
   same new directory for all MCP clients and CLI commands that share an index.
4. Reindex each project. Run `graphlite tool index` before restarting `serve`,
   or restart `serve` and run `graph_index`. If startup scanning is on, the
   worker indexes each project on first use.

If you use a new directory, GraphLite leaves the old caches in place. You can
delete them once the new indexes work and nothing uses the old caches.

## Project identity

GraphLite and MemLite support MCP `2026-07-28` and legacy `initialize` sessions.
Both prefer an explicit project path from the CLI flag or env var. Otherwise,
only legacy `serve` sessions that advertise `roots` can use the first usable
local `file://` root. All other cases use the current working directory, including
`2026-07-28` sessions and direct CLI calls. The `file://` scheme and `localhost`
authority are case-insensitive; GraphLite preserves path case and decodes
percent-encoded UTF-8 names. Remote hosts, other schemes, malformed escapes,
and URI queries or fragments are skipped.

Relative paths become absolute before database hashing. GraphLite removes
redundant separators, including trailing slashes, without resolving symlinks.
Parent segments such as `/..` still use filesystem resolution when possible
and lexical normalization otherwise. Filesystem-root and home directory
aliases, including symlinks, require `--allow-root` or `--allow-home`,
respectively. These are bare switches, unlike `--watch` and `--scan-on-start`,
which also accept `=<bool>`. Other symlink paths retain their own database
identity.

Caches keyed by an old spelling are not migrated. If an existing cache was
keyed by a trailing slash or another spelling that now resolves differently,
reindex the project. For source path changes that affect an existing cache,
see [FQN format](graph.md#fqn-format).

Both servers select one project, not an entire MCP root set. In multi-root
workspaces, set a stable absolute `GRAPHLITE_PROJECT_PATH` to the repository
GraphLite should index. Automatic selection can vary with the host's roots or
working directory; changing the selected path selects a different database.

### Database filenames

Each project database uses `<slug>-<hash>.db` inside `--db-dir`. The hash is the
first 16 lowercase hexadecimal characters of the SHA256 of the resolved full
project path, using the same hash input as the previous full-hash scheme.
For example, `/home/user/My Project` selects `my-project-78ce1d89993df547.db`.

The slug is the lowercase ASCII basename, with runs of punctuation or non-ASCII
characters replaced by single hyphens and leading/trailing hyphens removed.
It is capped at 80 characters (without a trailing hyphen), falling back to
`project` when empty or missing. Equal slugs still hash the entire project path.

### Database permissions and compatibility

New storage directories use mode 0700 and new graph databases use mode 0600
(subject to the process umask). Missing log-file parent directories also use
mode 0700. Existing permissions are not changed. The SQLite database and its
`-wal`, `-shm`, and `-journal` sidecars must be regular files, not symlinks.
Direct query commands open an existing database read-only; SQLite can still
create or use transient sidecars for a WAL database.

GraphLite rejects incompatible schemas without changing their version. Use a
new `--db-dir` and reindex from source. Before moving or backing up a graph,
stop all workers and direct tools that use it. Keep the database and any
remaining SQLite sidecars together.

## Shared worker election

Every `serve` process starts as a peer. The first process for a database
directory takes the worker lock and hosts graph operations for all connected
MCP sessions. Later processes keep their editor-facing MCP session local and
proxy graph operations over a mode-0600 Unix socket at
`<db-dir>/worker.sock`, beside `worker.lock`. No temporary socket directory
or path hash is needed. The canonical database directory must be a real
directory owned by the current effective user, with no group or other write
access. Modes such as 0700, 0750, and 0755 are accepted without changing
permissions. Both ends verify that peer credentials match the current
effective user before exchanging protocol data, including on systems that
do not enforce socket permission bits. One worker serves one user per
database directory; different users must use separate directories. There
is no separate daemon command or detached process.

The canonical socket path must fit the operating system's Unix socket limit
(103 bytes on macOS, 107 on Linux). Longer paths fail immediately with a
request to use a shorter `--db-dir`. A shorter symlink alias does not help
because the database directory is canonicalized.

Workers and proxies must use the same protocol version and socket path.
Older peers that use temporary sockets cannot connect even if they share the
lock. This build uses worker protocol 3. Stop all `graphlite serve` processes
before replacing their binaries. The worker protocol change does not require
reindexing compatible caches.

The worker opens one database per active project. It also starts one watcher
per project if watching is on. Sessions on the same project must agree on
scan and watch settings. Sessions with different settings fail to initialize.
Slow setup for one project does not hold up connections to ready projects.
If a session times out during setup, compatible retries can join the same open.
The worker prunes expired project entries after every 64 new project handles.
Reusing an active project does not count toward the next sweep.

On normal shutdown, the worker removes its socket while holding the election
lock, before the operating system releases that lock. The lock file stays in
place so peers always lock the same file. Forced termination can leave a
stale socket; the next elected worker replaces it while holding the lock.
Non-socket paths are preserved, not removed. Test sockets live inside their
managed temporary database directories and are removed with those directories.

Modern MCP requests wait up to 10 seconds to acquire a worker connection,
including time waiting for another request to initialize it. Worker session setup
has a two-second deadline for the socket handshake and MCP initialization.
These deadlines do not limit tool execution.

When the worker exits, connected proxies re-elect immediately; one promotes
and the others reconnect. Client MCP sessions remain open. The proxy stops waiting
on cancelled requests. It does not replay in-flight requests after cancellation
or failover because a write may already have committed. Check whether a write
took effect before retrying it.

A per-project maintenance lock remains separate from worker election. It
prevents direct `tool index` from writing while the shared worker owns that
project. Direct `tool index` acquires this lock before opening the store;
contention exits with an error. Other direct commands do not acquire it.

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

Point your MCP client at `graphlite serve`. See [tools.md](tools.md) for the
nine `graph_*` tools.

### `tool`

Runs one graph operation directly against the project database and writes
the result to stdout.

```
graphlite tool [--format <text|json>] <TOOL COMMAND>
```

| Option | Default | Description |
|---|---|---|
| `--format <text\|json>` | `text` | Output format for the command below; `text` emits TOON matching MCP tool shapes, `json` emits structured JSON |

Conventions shared by every subcommand below:

- Required scalar inputs (names, FQNs, paths) are positional;
  everything else is a kebab-case flag.
- Direct tool names match the MCP tools without the `graph_` prefix.
- Run `graphlite tool <command> --help` for Clap's own generated usage
  line.

Each subcommand below wraps the identically named MCP tool; see
[tools.md](tools.md) for full parameter semantics, defaults, and behavior.

#### `tool index`

Re-scans the project or one path. Wraps [`graph_index`](tools.md#graph_index).

```
graphlite tool index [PATH] [--force]
```

| Argument | Kind | Description |
|---|---|---|
| `path` | positional, optional | Source file or directory under the selected project root; omit to scan the entire project |
| `--force` | flag | Reparse files even when their mtimes match the index and rebuild call edges |

Use `--force` after parser upgrades or when edits preserve modification times.
The command exits with an error when another process owns maintenance for the
same project database.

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
graphlite tool find <NAME> [OPTIONS]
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
graphlite tool file-symbols <FILE>
```

| Argument | Kind | Description |
|---|---|---|
| `file` | positional, required | Source file under the selected project root |

#### `tool callers`

Lists nodes with edges pointing to one symbol. Wraps
[`graph_callers`](tools.md#graph_callers).

```
graphlite tool callers <FQN>
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact node FQN, or raw language-specific import path for importers |

#### `tool callees`

Lists outgoing edges from one symbol. Wraps
[`graph_callees`](tools.md#graph_callees).

```
graphlite tool callees <FQN>
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact FQN returned by another graph tool |

#### `tool neighbors`

Lists immediate incoming and outgoing neighbors. Wraps
[`graph_neighbors`](tools.md#graph_neighbors).

```
graphlite tool neighbors <FQN> [OPTIONS]
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact FQN returned by another graph tool |
| `--kind` | flag | Exact edge-kind filter: `contains`/`imports`/`calls` |

#### `tool traverse`

Traverses graph dependencies breadth first. Wraps
[`graph_traverse`](tools.md#graph_traverse).

```
graphlite tool traverse <FQN> [OPTIONS]
```

| Argument | Kind | Description |
|---|---|---|
| `fqn` | positional, required | Exact FQN returned by another graph tool |
| `--direction` | flag | Edge direction: `out` (default), `in`, or `both` |
| `--depth` | flag | Maximum BFS depth (default 2, max 5) |

#### `tool hubs`

Lists nodes with the highest total edge degree. Wraps
[`graph_hubs`](tools.md#graph_hubs).

```
graphlite tool hubs [OPTIONS]
```

| Argument | Kind | Description |
|---|---|---|
| `--top-n` | flag | Maximum hub count (default 10, max 50) |
