# axel-core

Embed a finite agent session without Axel's CLI, store, identity, Rex, or TUI.
The crate uses the headless `axel-acp` transport. Default `axel-acp` users
retain the existing managed host and adapters.

```rust,no_run
use std::{path::PathBuf, time::Duration};
use axel_core::{Config, run};

# async fn example() -> anyhow::Result<()> {
let config = Config {
    executable: PathBuf::from("/opt/agents/my-acp-adapter"),
    arguments: vec![],
    cwd: PathBuf::from("/srv/agent-workspace"),
    environment: vec![],
    mcp_servers: vec![],
    startup_timeout: Duration::from_secs(30),
    turn_timeout: Duration::from_secs(120),
    session_timeout: Duration::from_secs(300),
};
run(config, |update| {
    // Forward to a bounded application channel with try_send.
    // Returning an error terminates the session.
    println!("{update:?}");
    Ok(())
}, async |mut session| {
    let result = session.prompt("Explain the pending prerequisite.".into()).await?;
    println!("{:?}", result.stop_reason);
    Ok(())
}).await
# }
```

`Session::cancellation()` returns a cloneable cooperative cancellation handle.
A failed, timed-out, or dropped prompt invalidates the session. Leaving `run`,
including dropping its future, kills the adapter process group. Normal return
also reaps the direct child. There are no detached session tasks.

The environment is cleared. Supply only the credentials and environment the
adapter needs. Client filesystem and terminal capabilities are disabled;
permission requests receive `cancelled`. An ACP adapter can still execute
its own tools: this library is **not an OS sandbox**. Isolate the worker and
give its MCP servers narrowly scoped authority before using it in production.
MCP servers are passed through using ACP's typed configuration. Elicitation
handling and durable human decisions belong to the application and MCP host.

Limits: 64 KiB text prompts, 1 MiB frames, 64 MiB incoming traffic, 16,384
incoming frames, 4,096 updates per session, and a one-hour maximum session
lifetime. Startup and turn deadlines must fit within that lifetime. Stderr
is discarded; protocol errors are returned. The update callback must not
block. This API provides no persistence, automatic retry, scheduler, or
provider selection. Select the provider/model through the adapter's explicit
launch configuration.

Run `cargo test -p axel-core` and
`cargo test -p axel-acp --no-default-features --lib`. The integration peer
uses `/usr/bin/python3`; it makes no network or model calls. The process
transport currently targets Unix, matching Axel's managed host.
