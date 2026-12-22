# Agent instructions

## Rust development builds

Use `cargo check --locked` and targeted tests during development. When a
runnable build is needed, use `cargo build --locked` and run
`target/debug/agentbridge.exe`. Build Release only when the user explicitly
requests a release or verification in the Release profile.

## Local tool calls for coding agents

When Codex or another local coding agent tests AgentBridge tools or controls this
machine, call the public tool methods directly and dispatch to the real local
`CommandHandler` in the same process. Use the pattern in
`tests/LocalMcp.IntegrationTests/DirectToolCallTests.cs`; do not route these local
calls through Gateway HTTP/MCP or SignalR. Referencing the tool classes in
`LocalMcp.Gateway` is compatible with this direct execution path.

Run the existing direct tests with:

```powershell
dotnet test .\tests\LocalMcp.IntegrationTests --filter FullyQualifiedName~DirectToolCallTests --logger "console;verbosity=detailed"
```

Set `AGENTBRIDGE_TEST_DIRECT_DESKTOP=1` to include the real desktop window and
screenshot tests. For other local desktop actions, reuse the direct dispatcher
pattern with real executors and the configuration appropriate to the task.

This preference applies only to local coding agents and local tool testing.
ChatGPT web and other remote MCP clients continue using the existing Gateway/MCP
and SignalR path. Preserve that production routing and its authorization behavior.
When explicitly testing Gateway, authentication, or MCP/SignalR transport, use the
existing Gateway-based tests.
