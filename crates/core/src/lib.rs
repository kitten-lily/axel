#![doc = include_str!("../README.md")]

use anyhow::{Context, Result, ensure};
use axel_acp::{
    headless,
    protocol::{self, Agent, Client, ConnectionTo, Responder, schema::ProtocolVersion},
};
pub use protocol::schema::v1 as acp;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

/// Bounds a text turn to a small document; tool results have a separate frame limit.
pub const PROMPT_BYTES_MAX: usize = 64 * 1024;
/// Bound session notification floods without allocating an internal event queue.
const UPDATES_MAX: u32 = 4096;
/// This API is for finite supervisor work, not an unattended perpetual session.
const SESSION_TIMEOUT_MAX: Duration = Duration::from_secs(3600);
/// Bound startup inputs before spawning a process or serializing protocol data.
const CONFIG_BYTES_MAX: usize = 256 * 1024;
/// Enough launch configuration for an adapter without unlimited OS arguments.
const ARGUMENTS_MAX: usize = 128;
const ENVIRONMENT_MAX: usize = 128;
/// Keep supervisor tool surfaces small and auditable.
const MCP_SERVERS_MAX: usize = 16;

/// Explicit process authority and finite session deadlines.
pub struct Config {
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub cwd: PathBuf,
    pub environment: Vec<(String, String)>,
    pub mcp_servers: Vec<acp::McpServer>,
    pub startup_timeout: Duration,
    pub turn_timeout: Duration,
    pub session_timeout: Duration,
}

/// A connection valid only inside `run`'s callback. One prompt at a time.
pub struct Session {
    connection: ConnectionTo<Agent>,
    id: acp::SessionId,
    turn_timeout: Duration,
    is_ready: bool,
}

/// Cloneable cooperative cancellation for a turn currently in progress.
#[derive(Clone)]
pub struct Cancellation {
    connection: ConnectionTo<Agent>,
    id: acp::SessionId,
}

impl Cancellation {
    /// Request cancellation. Completion is observed through the prompt result.
    pub fn cancel(&self) -> Result<()> {
        self.connection
            .send_notification(acp::CancelNotification::new(self.id.clone()))
            .map_err(|error| anyhow::anyhow!("cancel: {error}"))
    }
}

impl Session {
    pub fn id(&self) -> &acp::SessionId {
        &self.id
    }

    pub fn cancellation(&self) -> Cancellation {
        Cancellation {
            connection: self.connection.clone(),
            id: self.id.clone(),
        }
    }

    /// A failed or dropped prompt invalidates this session. This prevents
    /// retrying ambiguous tool effects on a connection still finishing a turn.
    pub async fn prompt(&mut self, text: String) -> Result<acp::PromptResponse> {
        ensure!(
            self.is_ready,
            "session invalidated by an interrupted or failed prompt"
        );
        ensure!(
            !text.is_empty() && text.len() <= PROMPT_BYTES_MAX,
            "prompt size outside bounds"
        );
        self.is_ready = false;
        let request = acp::PromptRequest::new(
            self.id.clone(),
            vec![acp::ContentBlock::Text(acp::TextContent::new(text))],
        );
        let response = tokio::time::timeout(
            self.turn_timeout,
            self.connection.send_request(request).block_task(),
        )
        .await
        .context("agent turn timed out")?
        .map_err(|error| anyhow::anyhow!("prompt: {error}"))?;
        assert!(!self.is_ready);
        self.is_ready = true;
        Ok(response)
    }
}

/// Run a finite session. `on_update` must not block; use a bounded `try_send`
/// when handing updates to another task. Returning an error closes the session.
/// Filesystem/terminal capabilities are absent and permissions always cancel.
pub async fn run<T, U, W>(config: Config, on_update: U, work: W) -> Result<T>
where
    U: Fn(acp::SessionNotification) -> Result<()> + Send + Sync + 'static,
    W: AsyncFnOnce(Session) -> Result<T>,
{
    validate(&config)?;
    let (process, transport) = headless::spawn(
        &config.executable,
        &config.arguments,
        &config.cwd,
        &config.environment,
    )?;
    let (failure, mut failures) = tokio::sync::watch::channel(None);
    // Keep the channel open until normal connection teardown has completed.
    let observer_lifetime = failure.clone();
    let connection = client(on_update, failure).connect_with(
        transport,
        async |connection: ConnectionTo<Agent>| {
            let result = async {
                let session =
                    tokio::time::timeout(config.startup_timeout, initialize(connection, &config))
                        .await
                        .context("agent startup timed out")??;
                work(session).await
            }
            .await;
            Ok::<_, acp::Error>(result)
        },
    );
    let result = tokio::time::timeout(config.session_timeout, async {
        tokio::select! {
            biased;
            changed = failures.changed() => {
                changed.context("agent update observer closed")?;
                anyhow::bail!("agent update rejected: {}", failures.borrow().as_deref().unwrap_or("unknown error"));
            }
            result = connection => result.map_err(|error| anyhow::anyhow!("agent connection: {error}"))?,
        }
    }).await;
    process.shutdown().await.context("agent cleanup failed")?;
    drop(observer_lifetime);
    if let Some(error) = failures.borrow().as_ref() {
        anyhow::bail!("agent update rejected: {error}");
    }
    let result = result.context("agent session timed out")??;
    Ok(result)
}

fn client<U>(
    on_update: U,
    failure: tokio::sync::watch::Sender<Option<String>>,
) -> protocol::Builder<Client, impl protocol::HandleDispatchFrom<Agent>>
where
    U: Fn(acp::SessionNotification) -> Result<()> + Send + Sync + 'static,
{
    let updates = AtomicU32::new(0);
    Client
        .builder()
        .name("axel-core")
        .on_receive_notification(
            async move |notification: acp::SessionNotification,
                        _connection: ConnectionTo<Agent>| {
                let count = updates
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                        Some(value.saturating_add(1))
                    })
                    .expect("update always supplies a value");
                let result = if count >= UPDATES_MAX {
                    Err(anyhow::anyhow!("session update limit exceeded"))
                } else {
                    on_update(notification)
                };
                if let Err(error) = result {
                    failure.send_replace(Some(error.to_string()));
                }
                Ok(())
            },
            protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |_request: acp::RequestPermissionRequest,
                        responder: Responder<acp::RequestPermissionResponse>,
                        _connection: ConnectionTo<Agent>| {
                responder.respond(acp::RequestPermissionResponse::new(
                    acp::RequestPermissionOutcome::Cancelled,
                ))
            },
            protocol::on_receive_request!(),
        )
}

async fn initialize(connection: ConnectionTo<Agent>, config: &Config) -> Result<Session> {
    let response = connection
        .send_request(
            acp::InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(acp::ClientCapabilities::new())
                .client_info(acp::Implementation::new(
                    "axel-core",
                    env!("CARGO_PKG_VERSION"),
                )),
        )
        .block_task()
        .await
        .map_err(|error| anyhow::anyhow!("initialize: {error}"))?;
    ensure!(
        response.protocol_version == ProtocolVersion::V1,
        "unsupported ACP protocol version"
    );
    let response = connection
        .send_request(
            acp::NewSessionRequest::new(config.cwd.clone()).mcp_servers(config.mcp_servers.clone()),
        )
        .block_task()
        .await
        .map_err(|error| anyhow::anyhow!("new session: {error}"))?;
    Ok(Session {
        connection,
        id: response.session_id,
        turn_timeout: config.turn_timeout,
        is_ready: true,
    })
}

fn validate(config: &Config) -> Result<()> {
    ensure!(
        config.executable.is_absolute() && config.cwd.is_absolute(),
        "executable and cwd must be absolute"
    );
    ensure!(
        !config.startup_timeout.is_zero() && !config.turn_timeout.is_zero(),
        "timeouts must be positive"
    );
    ensure!(
        config.session_timeout <= SESSION_TIMEOUT_MAX,
        "session timeout exceeds limit"
    );
    ensure!(
        config.startup_timeout <= config.session_timeout
            && config.turn_timeout <= config.session_timeout,
        "startup and turn timeouts exceed session deadline"
    );
    ensure!(
        config.arguments.len() <= ARGUMENTS_MAX
            && config.environment.len() <= ENVIRONMENT_MAX
            && config.mcp_servers.len() <= MCP_SERVERS_MAX,
        "too many process arguments, environment variables, or MCP servers"
    );
    let bytes = config
        .arguments
        .iter()
        .map(String::len)
        .chain(
            config
                .environment
                .iter()
                .map(|(key, value)| key.len().saturating_add(value.len())),
        )
        .try_fold(0usize, |total, bytes| total.checked_add(bytes))
        .context("configuration size overflow")?;
    ensure!(
        bytes <= CONFIG_BYTES_MAX,
        "process configuration exceeds size limit"
    );
    ensure!(
        serde_json::to_vec(&config.mcp_servers)?.len() <= CONFIG_BYTES_MAX,
        "MCP configuration exceeds size limit"
    );
    Ok(())
}
