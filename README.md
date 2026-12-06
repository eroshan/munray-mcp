# munray

Rust host for a persistent Lua runtime exposed through the
official Rust MCP SDK.

Development and CI use the exact Rust version pinned in `rust-toolchain.toml`
(currently 1.99.0), including rustfmt and Clippy. Install
[rustup](https://rust-lang.org/tools/install/) and ensure its command shims take
precedence over standalone Rust installations in `PATH`. Rustup selects the
pinned toolchain automatically inside this repository.

```sh
# Install/verify the pinned toolchain and its components.
rustup show
cargo build --release

# Pipe Lua directly to the CLI (there is intentionally no interactive REPL).
printf 'print("hello")\nreturn 6 * 7\n' | target/release/munray

# Or execute a file.
target/release/munray run script.lua

# Start the MCP stdio server and load external service packs.
target/release/munray mcp --svc-dir ./services

# Keep store values and saved Lua snippets across restarts.
target/release/munray --store-path ~/.local/share/munray/store.db \
  --svc-dir ./services mcp

# Push text into an existing MCP session (server id is the MCP process id).
some-command | target/release/munray ingest \
  --server <pid> --session <session-id> --json
```

The repository includes the canonical service packs under `services/`:
Their original Lua logic and tests live together in each pack.

```sh
# Build, lint, run Rust tests, then run every service-pack Lua test.
make test-all

# Validate or test only the bundled service packs.
make validate
make test-services

# Start MCP with the bundled packs.
make mcp
```

`--svc-dir` points at the existing service-pack tree. Rust replaces the
host application; it does not translate or alter service Lua source.
The SQLite store defaults to `$MUNRAY_MCP_HOME/store.db`, where
`MUNRAY_MCP_HOME` defaults to `$HOME/.local/share/munray`. `--store-path`
(or `MUNRAY_MCP_STORE_PATH`) overrides it. Saved functions, schemas, examples,
metrics, and expiring KV values are durable and shared by runtimes using the
same store path.

The MCP tools are `runLuaScript` (read-only) and
`runGuardedLuaScript` (guarded). Both take the Lua source in the required
`script` argument. Supplying the same `session_id` keeps
Lua globals alive across calls. Guarded calls require MCP Form elicitation by
default. For a harness without elicitation support, start the server with
`munray mcp --delegate-guarded-approval-to-harness` only when that harness
independently confirms or restricts every guarded tool call.
Idle sessions can expire after 30 minutes. At capacity, Munray evicts the least
recently used session that has no pending calls, running tasks, or uncollected
task results. A call to an evicted session returns `SESSION_CLOSED`. Omit
`session_id` to start a new session. Independent sessions execute in parallel,
and calls reusing one session are processed FIFO.

The runtime includes schema discovery, CLI/HTTP/GraphQL transports,
page/offset/cursor iterators, async CLI tasks, optional persistent storage,
VFS, binary-safe CLI/HTTP blobs, execution timeouts, raw API introspection,
and ingest. Unix ingest sockets are created with owner-only permissions.

## Import tools from an external MCP server

```sh
munray svc bootstrap sonos --mcp-url "$SONOS_MCP_URL" --transport sse --oauth
munray svc bootstrap sonos --config mcp.json --server sonos
munray svc refresh sonos
```

Choose one bootstrap command for a new pack. Streamable HTTP is the default.
Both remote transports support anonymous access, a bearer token from
`--token-env`, or OAuth with PKCE. The JSON import reads `mcpServers` entries
with `url`, `transport`, `tokenEnv`, and optional `oauth` settings
(`clientId`, `clientSecretEnv`, `callbackUrl`, and `scope`).
For a pre-registered OAuth client, use `--oauth-client-id`,
`--oauth-callback-url`, and, if needed, `--oauth-client-secret-env`.

The pack's `config.lua` stores the remote URL and connection settings under
`connection` and the tool policy under `tools`. Each imported tool starts
enabled and guarded. In `config.lua`,
remove an entry or set `enabled = false` to hide it. Set `guarded = false`
only for an operation you want available through read-only scripts.
`schema("sonos")` exposes the Lua names and advertised input and output JSON
schemas. Pass an argument table to the Lua function. A successful result
contains the MCP `content` and, when provided, `structuredContent`.

`svc refresh` updates the catalog and reports new tools for opt-in through
`config.lua`. Catalog and policy changes take effect in new Lua sessions.

OAuth uses one account per pack and opens the browser for initial or renewed
authorization. `--no-browser` prints the authorization link to stderr. A
headless installation can use a fixed loopback callback port and forward it to
the browser machine. Tokens and client registration are stored outside the
pack in `$MUNRAY_MCP_HOME/mcp-auth`, overridable with
`MUNRAY_MCP_AUTH_DIR`. Credentials are stored as unencrypted JSON in
owner-only files on Unix.
Build with `--no-default-features` to omit the remote MCP client.

## Configuration

| Option | Environment | Purpose |
| --- | --- | --- |
| `--svc-dir` | `MUNRAY_MCP_SVC_DIR` | Service-pack directory; defaults to `$MUNRAY_MCP_HOME/services` |
| `--store-path` | `MUNRAY_MCP_STORE_PATH` | SQLite durable store, saved snippets, expiring KV values, and usage metrics; defaults to `$MUNRAY_MCP_HOME/store.db` |
| `--logs-dir` | `MUNRAY_MCP_LOGS_DIR` | Owner-only JSONL execution logging |
| `mcp --delegate-guarded-approval-to-harness` | — | Delegate approval for guarded calls to a harness that lacks MCP Form elicitation; the harness must enforce confirmation or restrictions for every guarded call |

`munray stats` reports wrapped public function availability and usage metrics
from the durable store:

```sh
target/release/munray stats
target/release/munray stats --json
```

## Installation

```sh
make install

# Install a service pack over HTTPS or SSH.
munray svc install https://github.com/<owner>/munray-<service>.git
munray svc install git@github.com:<owner>/munray-<service>.git
```

The binary is installed to `~/.local/bin/munray` by default. `svc install`
clones the service pack into `~/.local/share/munray/services`; a repository
named `munray-<service>` is installed as `<service>`. Override
`INSTALL_BIN_DIR` when invoking Make, or use `--svc-dir` or
`MUNRAY_MCP_HOME` to select the service directory.

### Release binaries

Every `v*` tag publishes installable archives on the GitHub release. Download
the archive for the current version and platform:

| Platform | Archive suffix |
| --- | --- |
| Linux x86_64 | `linux-amd64.tar.gz` |
| Linux ARM64 | `linux-arm64.tar.gz` |
| macOS x86_64 | `darwin-amd64.tar.gz` |
| macOS ARM64 | `darwin-arm64.tar.gz` |
| Windows x86_64 | `windows-amd64.zip` |

On Linux or macOS, extract the archive and put `munray` somewhere on `PATH`:

```sh
tar -xzf munray-<version>-<platform>.tar.gz
install -m 755 munray ~/.local/bin/munray
```

On Windows, extract the ZIP and add the directory containing `munray.exe` to
`PATH`. Each release includes `SHA256SUMS.txt` for verifying downloads.

At runtime, service-directory precedence is `--svc-dir`, then
`MUNRAY_MCP_SVC_DIR`, then `$MUNRAY_MCP_HOME/services`. If `MUNRAY_MCP_HOME` is unset,
it defaults to `$HOME/.local/share/munray`.
