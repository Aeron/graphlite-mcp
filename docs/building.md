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

## Releases

Update `Cargo.toml`, `Cargo.lock`, and `server.json` together. Run
`mcp-publisher validate` to check the Registry manifest without publishing.
Push the version bump to `main` and wait for Testing to pass on that exact
push. Then push a bare numeric tag matching `Cargo.toml`. Manual Testing runs
do not count toward the release gate.

Release builds and smoke-tests the extracted archive on Linux x86-64, Linux
ARM64, and Apple Silicon. It checks the packaged Cargo source and promotes a
GitHub draft only after verifying the uploaded archive digests. Do not publish
the draft by hand. Use **Re-run failed jobs** to retry. If staged artifacts have
expired, rerun all jobs or dispatch Release on the tag.
