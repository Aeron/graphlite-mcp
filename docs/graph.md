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
from the AST during parsing. Rust and Python imports use the file node as the
source, including imports inside local and conditional blocks. Targets are raw
paths, not resolved node FQNs. A grouped Rust `use` keeps its full argument;
Python `from` imports keep the module path. Call edges (`calls`) are inferred
from persisted call sites against a same-language name index; see
[call-graph resolution](#call-graph-resolution).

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

Go uses the base receiver type, so `*Box[T]` produces `file.go::Box::Run`.
Rust uses the declaration's lexical path for same-file impl targets it can
identify, including `impl super::S` and `use super::{S}; impl S` in inline
modules. `crate::` type lookup is limited to conventional `lib.rs` and `main.rs`
crate roots. Trait-qualified method names remain distinct. If there is no
matching same-file type declaration, the file node contains the method instead.
GraphLite does not guess cross-file type links or chase reexports.

## Call-graph resolution

Source updates mark call edges stale in the same database transaction.
The next startup, explicit index, or watcher maintenance pass resolves names
from persisted call sites and atomically replaces `calls` edges. This repairs
interrupted rebuilds even when no source files changed. Resolution does not
read or reparse project source.

Rust and Python call collection skips nested callable bodies, including Rust
closures and Python lambdas. Calls in ordinary control flow and in Python
nested function or lambda defaults still belong to the outer callable. Local
callables are not added as symbols.

Unmatched external calls and ambiguous dispatch are dropped. Direct Rust
`self::name()` and `super::name()` calls can resolve to functions in the same
file's lexical modules. Direct Rust `Self::name()` binds only to an unambiguous
method declared in the same impl. Other supported Rust scopes match module
paths or FQN suffixes. Receiver-based calls remain heuristic and may match a
same-named but unrelated project symbol. No LSP is required.

## Index freshness

Incremental scans compare nanosecond-resolution mtimes. Upgrades do not
invalidate stored mtimes. For parser changes or edits that preserve mtimes,
use `graph_index` with `force: true` or `graphlite tool index --force`.
Run a full forced reindex after upgrading to refresh containment, imports, and
call sites. Update saved references to affected method FQNs, for example
`file.go::Box[T]::Run` now uses `file.go::Box::Run`, and
`lib.rs::nested::super::S::run` or `lib.rs::grouped::S::run` now uses
`lib.rs::S::run` when `S` is declared there.

Watcher and explicit scans use the same project ignore rules and index only
regular source files. The watcher reconciles directory moves and rescans after
backend errors or missed-event notifications.

The elected worker manages one database per active project and starts one
watcher per project if watching is on. MCP proxies forward graph operations
to the worker. When it exits, the proxies elect a replacement. See
[shared worker election](configuration.md#shared-worker-election).
