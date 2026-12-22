# GraphLite MCP

A local MCP server and command-line tool for navigating code structure. It
uses [tree-sitter](https://github.com/tree-sitter/tree-sitter) to parse source
and [libSQL](https://github.com/tursodatabase/libsql) to store the code graph in
SQLite.

## Motivation

We already have [fff](https://github.com/dmtrKovalenko/fff) and various grep
tools for finding files and searching their contents. But say you want to know
what calls a particular method. Now imagine the method is called `run`.

We’re quite used to jumping to definitions, implementations, and references in
our editors and IDEs. Yet an agent working with text search alone has to go
through the matches, read the surrounding code, and work out which `run` is
which. And then do it all over again for the next method.

The agents I work with, however, don’t use language servers for code navigation,
at least as far as I can tell. Diagnostics at best. And I wanted them to have
some of the code navigation capabilities we take for granted.

The idea was quite straightforward: a tiny, fast, harness-agnostic local MCP
server. One that could scan a project directory, build a graph of symbols and
their relationships, and keep it up to date as files change.

With [MemLite](https://github.com/Aeron/memlite-mcp), an agent can remember why
a particular method works the way it does. I wanted it to be able to save the
method’s fully qualified name alongside that decision and jump straight back to
the code next time.

The building blocks were already there. tree-sitter parses the source files.
libSQL keeps the code graph in a portable SQLite database per project. Rust
brings everything together in a single binary.

Everything else was born naturally from my day-to-day personal and professional
workflows.

So, that’s it. I hope you’ll find it useful and enjoyable.

## Features

- **Code graph**: symbol lookup, file outlines, scope and import edges, inferred
  call edges, neighbors, traversal, hubs, and statistics
- **Incremental indexing**: scans on first use, watches for file changes, and
  supports on-demand rescans
- **Symbol references**: project-relative fully qualified names for exact
  lookups and saved references
- **Compact output**: [TOON](https://toonformat.dev) for structured results,
  optional CLI JSON
- **Per-project isolation**: one database per project path, shared by agents on
  that project
- **Direct CLI access**: all nine MCP tools without an MCP client
- **Shared worker election**: one worker per database directory, with automatic
  proxy takeover on exit
- **Resource sharing**: one database handle and, when enabled, one watcher per
  active project

### Supported languages

- Rust
- Go
- Python

## Usage

GraphLite runs as a standalone `graphlite` binary. Download it from the
[releases page](https://github.com/Aeron/graphlite-mcp/releases) or install with
Homebrew.

For Cargo installation, source builds, and development commands, see the
[building guide](docs/building.md).

Install with Homebrew:

```sh
brew install aeron/tap/graphlite-mcp
```

Configure your MCP client to run `graphlite serve`. No special `AGENTS.md`
instructions are required. You can optionally add
`Use GraphLite MCP for code navigation`.

See [client setup](docs/clients.md) for Claude Code, Codex, Pi, OpenCode, Kilo,
Hermes, and Zed.

> [!IMPORTANT]
> GraphLite indexes one project per session. In a multi-root workspace, set
> `GRAPHLITE_PROJECT_PATH` to the repository you want to index. See
> [project identity](docs/configuration.md#project-identity).

You can also index and query a project directly from the CLI:

```sh
graphlite tool index
graphlite tool --format json find GraphStore --kind struct
```

The [CLI reference](docs/cli.md) covers commands, flags, and environment
variables. See [configuration](docs/configuration.md) for storage, permissions,
project paths, shared workers, and upgrades.

### Other documentation

- [Code graph](docs/graph.md)
- [MCP tools](docs/tools.md)
- [Benchmarks and measured results](docs/benchmarks.md)

## Contributing

You’re welcome to report bugs, suggest improvements, fork GraphLite, and submit
pull requests. Search existing issues first and discuss your approach before
starting substantial work.

Please be kind and respectful of everyone’s time. Maintainers and authors
don’t owe you a response, support, a fix, or acceptance of your contribution.
Participation is an invitation to collaborate, not an obligation for anyone
else.

AI-assisted contributions are welcome, but you remain responsible for what you
submit. Read and follow the [AI usage policy](AI_POLICY.md) before contributing.

## Acknowledgments

- **[RMCP](https://github.com/modelcontextprotocol/rust-sdk)** by [Model Context
  Protocol](https://github.com/modelcontextprotocol): the official Rust MCP SDK (`mcp-name: io.github.Aeron/graphlite-mcp`)
- **[libSQL](https://github.com/tursodatabase/libsql)** by
  [Turso](https://github.com/tursodatabase): embedded SQLite storage
- **[tree-sitter](https://github.com/tree-sitter/tree-sitter)**: syntax parsing
  and grammars
