# Building

Building GraphLite requires Rust 1.91 or newer and a native build toolchain.
GraphLite uses Unix sockets and file locks for its shared worker. The commands
below are for macOS and Linux.

## Install with Cargo

From the repository root, install the release binary into Cargo's binary
directory:

```sh
cargo install --path . --locked
```

Cargo's binary directory must be on your `PATH` to run `graphlite`. See
[client setup](clients.md) to register the installed binary.

## Build from source

From the repository root:

```sh
cargo build --release --locked
```

Cargo writes the release binary to `target/release/graphlite` unless you
configured a different target directory.

## Development

With [just](https://just.systems/) installed, run `just` to list available
commands.

```sh
just check
just release
just install
just run --help
just test -- --test-threads=1
```

`just check` checks formatting, runs Clippy on all targets, and runs tests.
Build, install, lint, and test recipes forward extra arguments to Cargo.
`just run` forwards them to GraphLite.
