# preci-mcp

The MCP server behind `preci mcp`: JSON-RPC 2.0 over stdio, one message per line.

It handles `initialize` (protocol version negotiation across 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05), `ping`, `tools/list` and `tools/call`. Notifications are accepted and get no reply.

## Decision: hand-rolled protocol layer, no `rmcp`

`rmcp` 3.16.0 was the current release when this was written. We did not use it:

- The design doc says the Rust MCP SDK has broken compatibility often, and offers pinning or hand-rolling the small stdio layer as the two options.
- We need four methods and seven tools. That is about 150 lines, with no macro layer, no async runtime and no `schemars` version to keep in step with the rest of the workspace.
- `serve` takes a plain `BufRead` and `Write`, so the protocol tests run in memory with a fake `Backend`.

Revisit this if we need resources, prompts, streaming or progress notifications.

## Shape

- `Backend` (lib.rs): what the tools read. `preci-cli` implements it, so this crate never depends on the run pipeline.
- `tools.rs`: tool descriptions, input schemas, argument checks, and the 4000-character output cap. The cap is applied in one function, `finish`.
- Input is read on its own thread. Tool calls run one at a time, but `ping` is answered and `notifications/cancelled` is honoured while one is running (a cancelled request gets no response). `preci_wait` waits at most 120 s (default 30 s) and says to call it again, so it stays inside common client tool timeouts.
- Non-UTF-8 or non-JSON lines get a -32700 error and the server carries on; a message with an `id` but no `method` gets -32600.
