# pluto-acp

An [Agent Client Protocol](https://zed.dev/docs/ai/external-agents) server over
[`pluto-engine`](../pluto-engine/README.md), letting editors such as Zed drive
[Pluto](../README.md) as an external agent.

The crate depends on `pluto-engine` and the pinned `agent-client-protocol` SDK
(`=2.0.0`, an exact pin because the protocol is pre-stable). It imports no
terminal code and no renderer — `pluto-cli` reaches it through the `pluto acp`
subcommand, and the dependency runs one way only:

```text
pluto-cli --acp subcommand --> pluto-acp --sessions/events--> pluto-engine
       \-- default TUI ------> pluto-engine
```

## Surface

`serve(AcpServeOptions)` runs the server over stdio. `PlutoAcpAgent` implements
the SDK's agent trait, mapping engine events onto protocol notifications.

Stdout is reserved for ACP JSON-RPC. Diagnostics go to the normal Pluto log,
and to stderr with `--verbose`.

## Permissions

Each engine approval request becomes one `session/request_permission`, carrying
the exact tool-call id and the parsed arguments the engine retained. The client
may answer `allow_once`, `allow_session` (remembered for that session only), or
`deny`, which returns a tool error to the model while sibling calls continue.

Responses are scoped to the originating session, request id, and call id.
Sessions inherit no grants from each other or from the TUI. Unknown options,
cancelled permission requests, and transport errors all deny.

## Not supported

MCP servers that the client sends. `mcpServers` is rejected explicitly rather
than accepted and ignored — an ignored server list would look like it worked.
Leave Zed's MCP forwarding disabled for this agent entry until Pluto advertises
the capability. Pluto uses the servers of its own
[`config.toml`](../docs/CONFIGURATION.md#mcp).

## Tests

```bash
cargo test -p pluto-acp
```

Zed setup instructions are in [`docs/TOOLS.md`](../docs/TOOLS.md).

## License

MIT OR Apache-2.0, at your option. See the [workspace README](../README.md).
