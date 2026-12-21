# Client setup

GraphLite runs as a local stdio MCP server. Configure your client to launch
`graphlite serve`, not the executable alone. No client plugin is needed.

## Shared setup

[Install GraphLite](building.md#install-with-cargo) first. Replace
`/absolute/path/to/graphlite` below with the installed binary's full path.
Use `command -v graphlite` to find it if it is on your `PATH`. Use the full
path because clients may not inherit your interactive shell's `PATH`.

Choose either the command or the config-file option for your client. Merge
snippets into existing files rather than replacing other settings. The examples
use user-level configuration so you do not need to repeat setup for each project.

With no explicit project path, GraphLite uses the server's working directory
for MCP `2026-07-28`. Legacy clients that advertise `roots` can supply a
workspace root instead. Clients resolving to the same project path and database
directory share its index. To select a repository explicitly, use
`--project-path` or `GRAPHLITE_PROJECT_PATH`. See
[project identity](configuration.md#project-identity).

## Claude Code

Register with the CLI:

```sh
claude mcp add --transport stdio --scope user graphlite -- /absolute/path/to/graphlite serve
```

Or merge this entry into `~/.claude.json`:

```json
{
  "mcpServers": {
    "graphlite": {
      "command": "/absolute/path/to/graphlite",
      "args": ["serve"]
    }
  }
}
```

Start a new session, then check `claude mcp list` or `/mcp`.
See the [Claude Code MCP reference][claude].

## Codex

Register with the CLI:

```sh
codex mcp add graphlite -- /absolute/path/to/graphlite serve
```

Or add this table to `~/.codex/config.toml`:

```toml
[mcp_servers.graphlite]
command = "/absolute/path/to/graphlite"
args = ["serve"]
```

Restart Codex or start a new task, then check `codex mcp list` or `/mcp`.
See the [Codex MCP reference][codex].

## Pi

Register with the CLI:

```sh
pi mcp add graphlite -- /absolute/path/to/graphlite serve
```

Or merge this entry into `~/.pi/agent/mcp.json`:

```json
{
  "mcpServers": {
    "graphlite": {
      "command": "/absolute/path/to/graphlite",
      "args": ["serve"]
    }
  }
}
```

Run `/reload` in an active session, then check `pi mcp list` or `/mcp`.
See [Pi's MCP documentation][pi].

## OpenCode 2

Register with the CLI:

```sh
opencode mcp add graphlite --global -- /absolute/path/to/graphlite serve
```

Or merge this entry into `~/.config/opencode/opencode.jsonc`:

```json
{
  "mcp": {
    "servers": {
      "graphlite": {
        "type": "local",
        "command": ["/absolute/path/to/graphlite", "serve"]
      }
    }
  }
}
```

OpenCode 2 uses `mcp.servers`, unlike the server map directly under `mcp` in
OpenCode 1 and Kilo. Start a new session, then check `opencode mcp list` or `/mcps`.
See [MCP settings][opencode2] and [config paths][opencode2-config].

## Kilo Code

Register with the CLI:

```sh
kilo mcp add graphlite -- /absolute/path/to/graphlite serve
```

Or merge this entry into `~/.config/kilo/kilo.json` (also accepts `.jsonc`):

```json
{
  "mcp": {
    "graphlite": {
      "type": "local",
      "command": ["/absolute/path/to/graphlite", "serve"]
    }
  }
}
```

Start a new session, then check `kilo mcp list`. In VS Code, open Settings, then
MCP. See [Kilo MCP setup][kilo] and [shared settings][kilo-settings].

## OpenCode 1

For guided setup, run `opencode mcp add`, choose the global config and local
server type, name it `graphlite`, and enter `/absolute/path/to/graphlite serve`.

Or merge this entry into `~/.config/opencode/opencode.json`:

```json
{
  "mcp": {
    "graphlite": {
      "type": "local",
      "command": ["/absolute/path/to/graphlite", "serve"]
    }
  }
}
```

Start a new session, then check `opencode mcp list`.
See [OpenCode 1 MCP setup][opencode1] and [config paths][opencode1-config].

## Hermes

Register with the CLI and review the discovered tools when prompted:

```sh
hermes mcp add graphlite --command /absolute/path/to/graphlite --args serve
```

Or merge this entry into `~/.hermes/config.yaml` or your active profile's
`config.yaml`:

```yaml
mcp_servers:
  graphlite:
    command: "/absolute/path/to/graphlite"
    args: ["serve"]
```

Run `/reload-mcp` in an active session, then check `hermes mcp test graphlite`.
See the [Hermes MCP guide][hermes] and [CLI reference][hermes-cli].

## Zed

Open `agent: open settings`, then MCP Servers, and choose Add Server, then Add
Local Server. Set the command to `/absolute/path/to/graphlite` and add `serve`
as an argument.

Or merge this entry into `~/.config/zed/settings.json`:

```json
{
  "context_servers": {
    "graphlite": {
      "command": "/absolute/path/to/graphlite",
      "args": ["serve"]
    }
  }
}
```

Check that GraphLite shows as active in MCP Servers. This configures Zed Agent;
terminal threads use their CLI's MCP configuration. See [Zed MCP setup][zed]
and [settings paths][zed-settings].

## First use

Ask the agent to call [`graph_stats`](tools.md#graph_stats). A new project
starts indexing on first use by default. Poll while `startup` is `pending`.
The tool reference explains when to run a full index before relying on results.
GraphLite exposes nine `graph_*` tools; clients may prefix their names. See the
[navigation workflow](graph.md#navigation-workflow) for what to do next.

If the graph is empty after a full scan and you expected results, check that
GraphLite selected the intended project and that its Rust, Go, or Python files
are not ignored. See [project identity](configuration.md#project-identity) and
[index freshness](graph.md#index-freshness).

[claude]: https://code.claude.com/docs/en/mcp
[codex]: https://developers.openai.com/codex/mcp/
[pi]: https://pi.dev/docs/latest/mcp
[opencode2]: https://opencode.ai/v2/docs/mcp-servers
[opencode2-config]: https://opencode.ai/v2/docs/config
[opencode1]: https://opencode.ai/v1/docs/mcp-servers/
[opencode1-config]: https://opencode.ai/v1/docs/config/
[kilo]: https://kilo.ai/docs/automate/mcp/using-in-kilo-code
[kilo-settings]: https://kilo.ai/docs/getting-started/settings
[hermes]: https://hermes-agent.nousresearch.com/docs/user-guide/features/mcp
[hermes-cli]: https://hermes-agent.nousresearch.com/docs/reference/cli-commands
[zed]: https://zed.dev/docs/ai/mcp
[zed-settings]: https://github.com/zed-industries/zed/blob/main/docs/src/configuring-zed.md
