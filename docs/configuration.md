# Configuration

This guide covers storage, project identity, indexing settings, and shared
workers. See the [CLI reference](cli.md) for commands, flags, and environment
variables, or [client setup](clients.md) to connect an agent.

## Storage locations

Default paths follow the operating system's local data directory. On Linux,
`XDG_DATA_HOME` overrides its base directory.

| Platform | Databases |
|---|---|
| macOS | `~/Library/Application Support/graphlite-mcp` |
| Linux | `~/.local/share/graphlite-mcp` |

The database directory contains one database file per project, plus worker
and maintenance files. `--db-dir` or `GRAPHLITE_DB_DIR` overrides this location.
If GraphLite cannot determine the OS data directory, it uses `graphlite-mcp`
under the working directory.

### Database permissions

GraphLite creates missing storage directories with mode `0700` and new graph
files with mode `0600`, subject to the process umask. Missing log-file parent
directories also use mode `0700`. Existing permissions are not changed.

SQLite database files and their `-wal`, `-shm`, and `-journal` sidecars must be
regular files, not symlinks. Direct query commands open an existing index
read-only. SQLite can still create or use transient sidecars for a WAL database.

### Backup and restore

The graph is a cache, so you can rebuild it from source. To copy an existing
index, stop all `graphlite serve` peers and wait for direct commands using
that database to finish. Copy the `.db` file and any matching `-wal`, `-shm`,
and `-journal` files together, without renaming them. Copying only a live
`.db` file can miss updates still in its WAL. Do not copy sockets or locks.

Restore into an empty, private database directory. Use a compatible GraphLite
version and the same resolved project path. Point `--db-dir` at the restored
directory and use `graphlite tool stats` to check the graph before reconnecting
clients.

## Upgrading

Stop all `graphlite serve` processes that share the database directory and
wait for any `graphlite tool` commands to finish before replacing binaries.
Restart all peers with the same version. This build uses worker protocol 3.
Older peers that use temporary sockets cannot connect even if they share the
lock. Changing the worker protocol does not require reindexing compatible caches.

GraphLite keeps schema version 1 and rejects incompatible database layouts or
versions without modifying the cache. Use a fresh database directory and
reindex if your cache is incompatible. For changes to the parser rather than
the schema, see [index freshness](graph.md#index-freshness).

### Upgrade from a build with semantic search

After stopping all peers and replacing their binaries:

1. Remove `--semantic-search`, `--no-semantic-search`, `--embedding-model`,
   `--embedding-max-batch-size`, and `--embedding-cache-dir` from client
   commands and scripts. GraphLite ignores `GRAPHLITE_SEMANTIC_SEARCH`,
   `GRAPHLITE_NO_SEMANTIC_SEARCH`, and the `GRAPHLITE_EMBEDDING_*` variables.
2. Set `--db-dir` or `GRAPHLITE_DB_DIR` to the same new directory for all MCP
   clients and CLI commands that should share an index. Alternatively, delete
   the old graph caches if you no longer need them.
3. Reindex each project. Run `graphlite tool index` before restarting `serve`,
   or restart `serve` and run `graph_index`. If startup scanning is on, the
   worker indexes each project on first use.

If you use a new directory, the old caches stay in place. Delete them only
once the new indexes work and nothing uses the old caches. See the
[decision record](decisions/semantic-search-removal.md) for the reason for
this change.

## Project identity

GraphLite resolves the project path in this order:

1. The explicit `--project-path` flag or `GRAPHLITE_PROJECT_PATH` variable.
2. The first usable local `file://` root in a legacy `serve` session that advertises `roots`.
3. The current working directory.

MCP `2026-07-28` sessions and direct CLI calls use only the explicit project
path or the working directory. An explicit path skips the legacy MCP roots
request. The `file://` scheme and `localhost` authority are case-insensitive.
GraphLite preserves path case and decodes percent-encoded UTF-8 names. It
skips remote hosts, other schemes, malformed escapes, and URI queries or
fragments.

GraphLite makes relative paths absolute and removes redundant separators,
including trailing slashes, before choosing the database. It resolves parent
segments such as `/..` through the filesystem when possible and normalizes
them lexically otherwise. Paths without parent segments retain symlinks in
their database identity. Filesystem-root and home-directory aliases, including
symlinks, require `--allow-root` or `--allow-home`, respectively.

GraphLite selects one project, not the entire MCP root set. Multi-root hosts
may start server processes with different working directories or advertise
roots in a different order. Set one absolute `GRAPHLITE_PROJECT_PATH` in the
client configuration and use the same value for direct commands that should
share its graph.

For example, add this field to an existing Zed context server entry. See
[client setup](clients.md#zed) for the complete entry.

```json
"env": {
  "GRAPHLITE_PROJECT_PATH": "/Users/me/Development/my-repo"
}
```

Changing the resolved project path selects a different database. GraphLite does
not migrate caches keyed by an older spelling. If an old cache used a trailing
slash or another spelling that now resolves differently, reindex the project.
For source path changes within a cache, see [FQN format](graph.md#fqn-format).

### Database filenames

Each project database uses `<slug>-<hash>.db` inside `--db-dir`. The hash is the
first 16 lowercase hexadecimal characters of the SHA-256 of the resolved full
project path, using the same input as the previous full-hash scheme.
For example, `/home/user/My Project` selects `my-project-78ce1d89993df547.db`.

The slug is the lowercase ASCII basename. GraphLite replaces runs of punctuation
or non-ASCII characters with single hyphens and removes leading and trailing
hyphens. It caps the slug at 80 characters without a trailing hyphen, and uses
`project` when the result is empty or missing. Equal slugs still hash the entire
project path.

## Shared worker election

Every `serve` process starts as a peer. The first process for a canonical
database directory takes `worker.lock` and runs graph operations for connected
MCP sessions. Later processes retain their client-facing MCP session and proxy
tool operations over a mode-0600 Unix socket at `<db-dir>/worker.sock`, beside
`worker.lock`. No temporary socket directory or path hash is needed.

The canonical database directory must be a real directory owned by the current
effective user, with no group or other write access. Modes such as 0700, 0750,
and 0755 are accepted without changing permissions. Both ends verify that peer
credentials match the current effective user before exchanging protocol data,
including on systems that do not enforce socket permission bits. One worker
serves one user per database directory; different users must use separate
directories. There is no separate daemon command or detached process.

The canonical socket path must fit the operating system's Unix socket limit
(103 bytes on macOS, 107 on Linux). Longer paths fail immediately with a
request to use a shorter `--db-dir`. A shorter symlink alias does not help
because the database directory is canonicalized.

The worker opens one database per active project. By default, it scans on
first use and starts one watcher per project. Use `--no-scan-on-start` or
`--no-watch` to change these settings. Sessions on the same project must agree
on both settings or initialization fails. Slow setup for one project does not
hold up connections to ready projects. If setup times out, compatible retries
can join the same open. The worker prunes expired project entries after every
64 new project handles. Reusing an active project does not count toward the
next sweep.

Modern MCP requests wait up to 10 seconds to acquire a worker connection,
including time waiting for another request to initialize it. Worker session
setup has a two-second deadline for the socket handshake and MCP initialization.
These deadlines do not limit tool execution.

On normal shutdown, the worker removes its socket before the operating system
releases its lock. The lock file stays in place so peers always lock the same
file. Forced termination can leave a stale socket. The next elected worker
replaces it while holding the lock, but preserves non-socket paths. Test
sockets live inside their managed temporary database directories and are
removed with those directories.

When the worker exits, one connected proxy becomes the worker and the others
reconnect. Client MCP sessions remain open. The proxy stops waiting on
cancelled requests. It does not replay in-flight requests after cancellation
or failover because a write may already have committed. Check whether a write
took effect before retrying it.

A separate per-project maintenance lock prevents direct `tool index` from
writing while the shared worker owns that project. The command acquires the
lock before opening the store and exits with an error on contention. Other
direct commands do not acquire this lock.
