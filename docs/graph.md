# Code Graph

This document describes the shape of the code graph GraphLite builds from
project source files. It applies uniformly to the MCP tools (see
[tools.md](tools.md)) and the direct CLI (see
[configuration.md](configuration.md)); both are thin interfaces over the
same underlying store.

## Graph schema

The graph schema stores symbols, source locations, and relationships. It does
not store source text.

- `nodes`: `id`, `kind`, `name`, `fqn`, `file`, `line`, `col`, `language`
- `edges`: `id`, `from_id`, `to_fqn`, `kind`
- `call_sites`: `caller_id` and `raw_callee` pairs from the parser
- `files`: `path`, `language`, `mtime`. Scans use `mtime` to detect changes.
- `meta`: `key` and `value` entries that track whether saved call edges are current.

Edge kinds are `contains`, `imports`, and `calls`. Deleting a node also
removes its outgoing edges.

Structural edges (`contains`, `imports`) and call sites are extracted directly
from the AST during parsing. Import targets are raw language-specific paths,
not resolved node FQNs. Call edges (`calls`) are inferred after scans that
change the graph by resolving persisted raw callees against a same-language
name index; see
[call-graph resolution](#call-graph-resolution) below.

## FQN format

All symbols use: `{relative_file_path}::{container}::{name}` or
`{relative_file_path}::{name}` for top-level. File keys use UTF-8 and preserve
literal backslashes on Unix. Scans report non-UTF-8 source paths as unsupported
rather than indexing them under lossy aliases.

If an older cache indexed a filename containing a literal backslash, run a
full forced index to repair keys and their FQNs. Update any saved references
that used the old keys.

Examples:
- `src/db/store.rs`: file node
- `src/db/store.rs::GraphStore`: struct
- `src/db/store.rs::GraphStore::open`: method
- `src/models.rs::User::Display::fmt`: trait-impl method
- `cmd/main.go::main`: Go function
- `mymodule/utils.py::MyClass::process`: Python method

## Call-graph resolution

Source updates mark call edges stale in the same database transaction.
The next startup, explicit index, or watcher maintenance pass resolves names
from persisted call sites and atomically replaces `calls` edges. This repairs
interrupted rebuilds even when no source files changed. Resolution does not
read or reparse project source.

Unmatched external calls and ambiguous dispatch (multiple candidates, no type
info) are dropped. Direct Rust `self::name()` and `super::name()` calls can
resolve to functions in the same file's lexical modules. Other supported
Rust scopes match module paths or FQN suffixes. Receiver-based calls in all languages remain heuristic and may still match a
same-named but unrelated project symbol. No LSP required.

## Index freshness

Incremental scans compare nanosecond-resolution mtimes. Upgrades do not
invalidate stored mtimes. For parser changes or edits that preserve mtimes,
use `graph_index` with `force: true` or `graphlite tool index --force`.
Watcher and explicit scans use the same project ignore rules and index only
regular source files. The watcher reconciles directory moves and rescans after
backend errors or missed-event notifications.

The elected worker manages one database per active project and starts one
watcher per project if watching is on. MCP proxies forward graph operations
to the worker. When it exits, the proxies elect a replacement. See
[shared worker election](configuration.md#shared-worker-election).
