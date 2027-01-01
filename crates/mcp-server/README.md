# savfox-mcp-server

MCP (Model Context Protocol) server implementation for Savfox. This crate provides both a library and a binary (`savfox-mcp-server`) that exposes Savfox as a tool to other MCP-compatible AI agents over the JSON-RPC stdio transport.

The server reads JSON-RPC messages from stdin, processes them through a `MessageProcessor` that handles MCP requests, responses, and notifications, and writes outgoing messages to stdout. It supports tool execution with configurable approval policies for shell commands and file patches. Configuration is loaded from the standard Savfox config files with optional CLI overrides via `-c` flags. The crate depends on the `rmcp` library for MCP protocol types and message parsing.

The stdio writer uses a bounded FIFO queue. Responses, errors and events
wait for capacity, preserving event order when the client reads slowly.
An approval request that cannot be queued immediately is denied. No
callback is registered for that request. The writer skips queued approvals
that have expired or been cancelled before dequeue. For notifications without
parameters the wire message omits `params`.
