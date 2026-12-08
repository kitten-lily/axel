//! `axel session …` — hosting and controlling managed (ACP) sessions.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axel_i18n::t;
use axel_acp::{HostConfig, HostOutcome, HostRestart};
use axel_store::{HostSchema, SessionFilter, SessionRuntime, SessionState};

use super::{Ctx, claude_profile::ClaudeProfile};
use crate::cli::SessionCommand;
use crate::paths;

pub fn run(cmd: SessionCommand) -> Result<()> {
    match cmd {
        SessionCommand::Host { session, single_turn, timeout_seconds, completion_file, schema_handoff } => {
            let handoff = schema_handoff.as_deref().map(serde_json::from_str).transpose()?;
            host(&session, single_turn, timeout_seconds, handoff)?;
            if let Some(path) = completion_file { write_completion(&path, &session)?; }
            Ok(())
        },
        SessionCommand::SchemaVersion => {
            println!("{}", axel_store::SCHEMA_VERSION);
            Ok(())
        }
        SessionCommand::Resume { session } => resume(&session),
        SessionCommand::Restart { session } => restart(&session),
        SessionCommand::Stop { session } => {
            let ctx = Ctx::open()?;
            let s = ctx.store.get_session(&session)?.with_context(|| t!("no session {id}", id = session))?;
            if s.state == SessionState::Paused { super::process_control::resume(&ctx, &s)?; }
            // A host that doesn't answer has already gone; ending the row is what counts.
            if let Some(sock) = &s.socket_path {
                let _ = axel_acp::socket::send(sock, &axel_acp::socket::Command::Stop);
            }
            ctx.store.end_session(&ctx.owner()?, &s.id, Some("stopped by owner"))?;
            if let (Some(rex), Some(block)) = (&ctx.rex, s.rex_block_id.as_deref()) {
                rex.api_call("block.close", serde_json::json!({"block_id": block})).ok();
            }
            println!("{}", t!("ended {session}", session = s.id));
            Ok(())
        }
        SessionCommand::Move { session, to } => {
            let ctx = Ctx::open()?;
            let s = resolve_session(&ctx, &session)?;
            let (id, place) = super::host::move_session(&ctx, &s, &to)?;
            println!("{}", t!("moved to {place}: session {session} resumes the conversation", place = place, session = id));
            Ok(())
        }
        SessionCommand::Ls { all } => {
            let ctx = Ctx::open()?;
            // A session whose host is gone lists as ended, not running.
            super::reconcile::run(&ctx).ok();
            let states = if all { None } else { Some(vec![SessionState::Starting, SessionState::Running, SessionState::Blocked, SessionState::Idle, SessionState::Paused]) };
            let agents = ctx.store.list_agents()?;
            let local = ctx.store.local_environment()?.id;
            let database = ctx.store.schema_version()?;
            let mut stale = 0;
            for s in ctx.store.list_sessions(SessionFilter { states, limit: Some(LIST_SESSIONS_MAX), ..Default::default() })? {
                let agent = agents.iter().find(|a| a.pubkey == s.agent_pubkey).map(|a| a.name.as_str()).unwrap_or("?");
                let thread = ctx.store.get_thread(&s.thread_id)?.map(|t| t.title).unwrap_or_default();
                // The host's build is recorded on this machine only.
                let host = if s.environment_id == local { s.host_schema_state(database) } else { None };
                stale += usize::from(matches!(host, Some(HostSchema::Stale { .. })));
                let host = host_schema_label(host).map(|l| format!("  {l}")).unwrap_or_default();
                println!("{}  {:<8} {:<7} {} {} {}{}", s.id, s.state, s.runtime, super::text::pad(agent, 12), super::text::pad(&s.environment_label, 10), thread, host);
            }
            if stale > 0 {
                eprintln!("{}", t!("{n} session hosts are older than the database and write nothing: restart each with `axel session restart SESSION`", n = stale));
            }
            Ok(())
        }
    }
}

/// What `axel session ls` says about a session's host build, if anything.
/// `Unknown` is said too: a host from before hosts reported their build may
/// be just as stale.
pub(crate) fn host_schema_label(host: Option<HostSchema>) -> Option<String> {
    match host? {
        HostSchema::Current => None,
        HostSchema::Stale { host, database } => Some(t!("stale host (schema {host} < {database})", host = host, database = database).to_string()),
        HostSchema::Unknown => Some(t!("host schema unknown").to_string()),
    }
}

/// How long `axel session restart` waits for the old host, its adapter and
/// its harness to exit (letting go of the conversation) before it gives up.
const RESTART_STOP_SECS_MAX: u64 = 15;

/// `axel session restart SESSION`: stop a managed session's host and start a
/// new session on this axel's build that continues that session's own
/// conversation (its native id, not just the agent's newest on the thread),
/// in the same mode or a narrower one.  Prompts still queued in the old host
/// are not carried over.
fn restart(id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let s = ctx.store.get_session(&resolve_session(&ctx, id)?)?.with_context(|| t!("no session {id}", id = id))?;
    if s.state == SessionState::Ended {
        bail!("{}", t!("session {id} has ended; `axel thread resume {thread}` starts a new one", id = s.id, thread = s.thread_id));
    }
    if s.runtime != SessionRuntime::Managed {
        bail!("{}", t!("session {id} is a pane session: it has no host to restart", id = s.id));
    }
    if s.environment_id != ctx.store.local_environment()?.id {
        bail!("{}", t!("session {id} runs on {host}; restart it there", id = s.id, host = s.environment_label));
    }
    let native = s.harness_session_id.clone().with_context(|| t!("session {id} has no conversation to continue yet", id = s.id))?;
    // Listed before it is stopped: once the host exits, its adapter and
    // harness are no longer its children, and they may still hold the
    // conversation.  The new session opens it only once all of them are gone.
    // Without the host's processes, or a socket that says it closed, its
    // shutdown can't be confirmed: nothing is restarted.
    let tree = super::process_control::HostTree::of(&s.id)?;
    if tree.is_empty() {
        bail!("{}", t!("can't find the host process of session {id}, so it can't be stopped safely; end it with `axel session stop {id}`, then `axel thread resume {thread}`", id = s.id, thread = s.thread_id));
    }
    super::host::stop_local(&ctx, &s);
    let socket = s.socket_path.clone().unwrap_or_else(|| socket_path(&s.id));
    let started = std::time::Instant::now();
    while tree.running()? || super::reconcile::probe(&socket) != super::reconcile::Probe::Refused {
        if started.elapsed() > std::time::Duration::from_secs(RESTART_STOP_SECS_MAX) {
            bail!("{}", t!("the host of session {id} didn't stop; nothing was restarted", id = s.id));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    ctx.store.end_session(&ctx.owner()?, &s.id, Some("restarted"))?;
    let thread = ctx.store.get_thread(&s.thread_id)?.context(t!("the thread vanished"))?;
    let req = axel_tui::LaunchRequest {
        title: thread.title.clone(),
        projects: vec![],
        agent_pubkey: s.agent_pubkey.clone(),
        workspace: axel_store::WorkspaceKind::InPlace,
        branch: None,
        thread_id: Some(thread.id.clone()),
        attachments: vec![],
    };
    let opts = super::launch::LaunchOptions {
        mode_cap: Some(s.runtime_mode),
        runtime: Some(SessionRuntime::Managed),
        resume: Some(native),
        ..Default::default()
    };
    super::thread::report(&ctx, super::launch::launch(&ctx, req, opts)?, false)
}

/// Publish only after run_host has confirmed adapter cleanup. Rename hides partial writes.
fn write_completion(path: &Path, session: &str) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("completion file needs a parent")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(session.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist_noclobber(path).context("publishing host completion")?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Most sessions `axel session ls` lists, newest first.
const LIST_SESSIONS_MAX: usize = 200;
/// How many of the newest sessions an id prefix is matched against: an old
/// session is still reachable by its full id.
const RESOLVE_SESSIONS_MAX: usize = 2000;

/// A full session id or a unique prefix.
fn resolve_session(ctx: &Ctx, id: &str) -> Result<String> {
    if ctx.store.get_session(id)?.is_some() {
        return Ok(id.to_string());
    }
    let hits: Vec<_> = ctx
        .store
        .list_sessions(SessionFilter { limit: Some(RESOLVE_SESSIONS_MAX), ..Default::default() })?
        .into_iter()
        .filter(|s| s.id.starts_with(id))
        .collect();
    match hits.len() {
        1 => Ok(hits[0].id.clone()),
        0 => bail!("{}", t!("no session matches {query}", query = format!("{id:?}"))),
        n => bail!("{}", t!("{n} sessions match {query}; be more specific", n = n, query = format!("{id:?}"))),
    }
}

/// Socket path for a session (local).
pub fn socket_path(session_id: &str) -> PathBuf {
    paths::home().join("run").join(format!("{session_id}.sock"))
}

pub fn log_path(session_id: &str) -> PathBuf {
    paths::home().join("logs").join(format!("{session_id}.jsonl"))
}

/// `_meta` for `session/new`: Claude gets the guard-only hook settings through
/// the adapter's `claudeCode.options.extraArgs` (`--settings <file>`).
/// The adapter runs the `claude` you have installed (the built-in one starts
/// `$CLAUDE_CODE_EXECUTABLE`; Zed's Node adapter would otherwise use the one
/// bundled in its SDK, which lags), so pane and managed sessions behave alike.
/// `$CLAUDE_CODE_EXECUTABLE`, when set, wins.
fn claude_executable_env() -> Option<(String, String)> {
    if let Ok(v) = std::env::var("CLAUDE_CODE_EXECUTABLE")
        && !v.trim().is_empty()
    {
        return Some(("CLAUDE_CODE_EXECUTABLE".into(), v));
    }
    let exe = claude_executable(super::launch::which("claude")?);
    Some(("CLAUDE_CODE_EXECUTABLE".into(), exe.to_string_lossy().into_owned()))
}

/// The path to start Claude Code from, given where `claude` was found on
/// `PATH`.  An npm install links `claude` to a JavaScript entry point, which
/// the adapter runs with node, so that link is resolved.  Any other link is
/// kept as found: a version manager's shim (mise) links to the manager's own
/// binary, which only acts as claude under the shim's name, so resolving it
/// would start the manager instead.
fn claude_executable(found: PathBuf) -> PathBuf {
    let is_js = |p: &Path| matches!(p.extension().and_then(|e| e.to_str()), Some("js" | "mjs" | "cjs"));
    match std::fs::canonicalize(&found) {
        Ok(real) if is_js(&real) => real,
        _ => std::path::absolute(&found).unwrap_or(found),
    }
}

fn session_meta(agent: &axel_store::Agent, cwd: &Path, roster: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    // Codex gets who it is as developer instructions (the built-in adapter
    // reads `systemPrompt.append`); the Claude extras below don't apply.
    if agent.harness == axel_store::Harness::Codex {
        let meta = serde_json::json!({ "systemPrompt": { "append": super::launch::system_prompt(agent, cwd, roster) } });
        return meta.as_object().cloned();
    }
    if agent.harness != axel_store::Harness::Claude {
        return None;
    }
    let path = match super::launch::write_claude_guard_hooks() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("axel: {}", t!("could not write the guard hook settings: {error}", error = e));
            return None;
        }
    };
    let mut extra_args = serde_json::json!({ "settings": path.to_string_lossy() });
    match super::launch::write_axel_plugin() {
        Ok(dir) => extra_args["plugin-dir"] = serde_json::json!(dir.to_string_lossy()),
        Err(e) => eprintln!("axel: {}", t!("could not write the axel skill plugin: {error}", error = e)),
    }
    let meta = serde_json::json!({
        "systemPrompt": { "append": super::launch::system_prompt(agent, cwd, roster) },
        "claudeCode": { "options": { "extraArgs": extra_args } }
    });
    meta.as_object().cloned()
}

/// The most sessions of one agent on one thread looked at when resuming:
/// a thread resumed every day for years stays far below it.
const RESUME_SESSIONS_MAX: usize = 1000;

/// `axel session resume SESSION`: what Rex runs to bring an agent's session
/// back after it restarts.  The agent comes back in this pane, continuing
/// the newest conversation it had on the thread, with no prompt sent again.
/// Safe to run twice: when the agent already runs there, it changes nothing.
fn resume(session_id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let reported = ctx.store.get_session(session_id)?.with_context(|| t!("no session {id}", id = session_id))?;
    // Sessions whose pane is gone end first, so only live ones remain live.
    super::reconcile::run(&ctx).ok();
    let mine = sessions_of(&ctx, &reported)?;
    if let Some(live) = mine.iter().find(|s| still_running(&ctx, s)) {
        println!("{}", t!("already running as session {id}", id = live.id));
        return Ok(());
    }
    let latest = match mine.iter().find(|s| s.harness_session_id.is_some()) {
        Some(latest) => latest,
        None if reported.harness == axel_store::Harness::Hermes && reported.runtime == SessionRuntime::Pane => {
            eprintln!("axel: {}", t!("the last session has no harness session id yet; starting fresh on the same thread"));
            &reported
        }
        None => bail!("{}", t!("session {id} has no conversation to continue", id = session_id)),
    };
    for s in mine.iter().filter(|s| s.state != SessionState::Ended) {
        ctx.store.end_session(&ctx.owner()?, &s.id, Some("its terminal restarted"))?;
    }
    let thread = ctx.store.get_thread(&reported.thread_id)?.context(t!("the thread vanished"))?;
    let req = axel_tui::LaunchRequest {
        title: thread.title.clone(),
        projects: vec![],
        agent_pubkey: reported.agent_pubkey.clone(),
        workspace: axel_store::WorkspaceKind::InPlace,
        branch: None,
        thread_id: Some(thread.id.clone()),
        attachments: vec![],
    };
    let opts = super::launch::LaunchOptions {
        mode_cap: None,
        target: super::launch::Target::ThisPane,
        runtime: Some(latest.runtime),
        prompt: None,
        attachments: vec![],
        skills: vec![],
        work_dir: Some(std::env::current_dir()?),
        resume: latest.harness_session_id.clone(),
    };
    match super::launch::launch(&ctx, req, opts)? {
        super::launch::Launched::Managed { host_spec: Some(spec), .. } | super::launch::Launched::Inline { spec, .. } => {
            super::launch::exec_inline(spec)
        }
        // Without a spec, the session already runs elsewhere.
        _ => Ok(()),
    }
}

/// The agent's sessions on the reported session's thread, newest first.
fn sessions_of(ctx: &Ctx, reported: &axel_store::Session) -> Result<Vec<axel_store::Session>> {
    let filter = SessionFilter {
        thread_id: Some(reported.thread_id.clone()),
        agent_pubkey: Some(reported.agent_pubkey.clone()),
        limit: Some(RESUME_SESSIONS_MAX),
        ..Default::default()
    };
    let mut sessions = ctx.store.list_sessions(filter)?;
    sessions.sort_by(|a, b| b.started_at.cmp(&a.started_at).then_with(|| b.id.cmp(&a.id)));
    debug_assert!(sessions.iter().any(|s| s.id == reported.id), "the reported session is among its agent's");
    Ok(sessions)
}

/// Whether `s` still runs somewhere: a managed host that answers, or a pane
/// session in a pane that isn't this one (this pane is where it died).
fn still_running(ctx: &Ctx, s: &axel_store::Session) -> bool {
    if s.state == SessionState::Ended {
        return false;
    }
    if s.environment_id != ctx.store.local_environment().map(|e| e.id).unwrap_or_default() {
        // Another machine's session: it runs there.
        return true;
    }
    match s.runtime {
        SessionRuntime::Managed => s
            .socket_path
            .as_deref()
            .is_some_and(|sock| axel_acp::socket::send(sock, &axel_acp::socket::Command::Status).is_ok()),
        SessionRuntime::Pane => {
            let here = ctx.rex.as_ref().map(|r| r.env().block.clone());
            s.rex_block_id.is_some() && s.rex_block_id != here
        }
    }
}

fn host(session_id: &str, single_turn: bool, timeout_seconds: Option<u64>, handoff: Option<HostRestart>) -> Result<()> {
    let ctx = Ctx::open()?;
    let session = ctx.store.get_session(session_id)?.with_context(|| t!("no session {id}", id = session_id))?;
    if session.runtime != SessionRuntime::Managed {
        bail!("{}", t!("session {id} is a pane session, not managed", id = session_id));
    }
    let thread = ctx.store.get_thread(&session.thread_id)?.context(t!("the thread vanished"))?;
    let agent = ctx.store.agent_by_pubkey(&session.agent_pubkey)?.context(t!("the agent vanished"))?;
    let signer = ctx.agent_signer(&agent.pubkey, Some(&session.thread_id))?;

    let cwd = std::env::var("AXEL_CWD").map(PathBuf::from).ok().filter(|p| p.is_dir()).unwrap_or(std::env::current_dir()?);
    // If Rex restarts, this pane comes back as the session, its conversation
    // continued (OSC 7577).
    super::resume::come_back_as(&["session", "resume", &session.id], Some(&cwd));
    let initial_prompt = std::env::var("AXEL_PROMPT").ok().filter(|p| !p.trim().is_empty());
    let initial_attachments: Vec<PathBuf> = std::env::var("AXEL_ATTACHMENTS")
        .ok()
        .map(|v| v.lines().filter(|l| !l.trim().is_empty()).map(PathBuf::from).collect())
        .unwrap_or_default();
    let initial_skills = std::env::var("AXEL_PROMPT_SKILLS").ok().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    let initial_from = prompt_sender(&ctx);
    // Consumed: the adapter and harness inherit this process's environment,
    // and an agent's shell that kept these would hand them to every host it
    // starts (the caller's intent sent as another session's first prompt).
    for k in super::launch::LAUNCH_INPUTS {
        // SAFETY: single-threaded here, before the tokio runtime starts.
        unsafe { std::env::remove_var(k) };
    }
    let disallowed: Vec<String> = Vec::new();

    let profile = ClaudeProfile::load(&agent.pubkey)?;
    if let Some(profile) = &profile {
        profile.configure_host()?;
    }
    // Agents signed in to different Claude subscriptions keep separate limits.
    let plan_account = if agent.harness == axel_store::Harness::Claude { ClaudeProfile::plan_account(profile.as_ref()) } else { String::new() };
    let rex_env: Vec<_> = REX_HOST_ENV.iter().filter_map(|&key| std::env::var_os(key).map(|value| (key, value))).collect();
    // Its thread shows in Rex Rune's Activity, tab open or not (issue #21).
    // Before harness_env takes REX_* away; never a reason to fail the launch.
    if axel_rex::detect().is_some() {
        super::rex_activity::ensure_running(std::env::var("REX_SERVER").ok().filter(|s| !s.trim().is_empty()).as_deref());
    }
    // The provider and its key, read before `harness_env` scrubs the key's
    // variable from this process.  Unlike the inspector's switch, an
    // unreadable provider is an error: guessing would bill one account for
    // what the owner meant for another.
    let provider = ctx.store.harness_provider(&agent.harness)?;
    let nous_key = match provider {
        axel_store::Provider::Nous => super::provider::nous_key()?,
        axel_store::Provider::Native => None,
    };
    let mut env = harness_env(&thread.id, &session.id, &agent);
    // After harness_env, which edits our environment while single-threaded:
    // the proxy's runtime starts threads.
    let inspected = super::inspector::Session { session_id: &session.id, thread_id: &thread.id, agent_pubkey: &agent.pubkey, harness: &agent.harness };
    // Off unless the owner asked for it on this thread (`axel inspect on`, or
    // AXEL_INSPECT=1 for one session); an unreadable switch is off.
    let switched_on = ctx.store.thread_inspected(&thread.id).unwrap_or(false);
    let purpose = super::inspector::Purpose { inspected: super::inspector::wanted(switched_on), provider };
    let mut launch = super::inspector::AdapterLaunch::default();
    let inspection = super::inspector::start(&inspected, purpose, nous_key, &mut env, &mut launch)?;
    let (on_turn, notices) = match &inspection {
        super::inspector::Inspection::On(inspector) => (Some(inspector.turn_hook()), Vec::new()),
        super::inspector::Inspection::Failed { notice } => (None, vec![notice.clone()]),
        super::inspector::Inspection::Off => (None, Vec::new()),
    };

    let roster = super::team::roster(&ctx.store, &agent.profile_id)?;
    let meta = session_meta(&agent, &cwd, &roster);
    let mcp_servers = if single_turn { vec![] } else { vec![super::launch::axel_mcp_server(&env)] };
    let cfg = HostConfig {
        single_turn,
        restart: handoff,
        session_timeout: timeout_seconds.map(std::time::Duration::from_secs),
        session_id: session.id.clone(),
        thread_id: thread.id.clone(),
        agent_pubkey: agent.pubkey.clone(),
        cwd: cwd.clone(),
        harness: agent.harness.clone(),
        // The session's mode, not the agent's: a summoned session may run narrower.
        runtime_mode: session.runtime_mode,
        disallowed_tools: disallowed,
        log_path: log_path(&session.id),
        socket_path: socket_path(&session.id),
        env,
        initial_prompt,
        initial_attachments,
        initial_skills,
        initial_from,
        reply_with: axel_acp::self_exe().ok(),
        resume_native_id: session.harness_session_id.clone(),
        session_meta: meta,
        // The workspace profile's model wins over the agent's, as for pane sessions.
        model: agent.model.clone(),
        // Axel's own tools (send, set_status, read_inbox), acting as this agent.
        mcp_servers,
        // The agent's reasoning effort; the host applies it per harness and
        // warns where it cannot.
        effort: agent.effort,
        plan_account,
        // The inspector proxy stamps each model request with its turn.
        on_turn,
        notices,
        adapter_args: launch.args,
        reads_plan_limits: launch.reads_plan_limits,
        background_quiet: None,
    };
    std::fs::create_dir_all(cfg.socket_path.parent().expect("socket_path joins onto the run directory"))?;
    std::fs::create_dir_all(cfg.log_path.parent().expect("log_path joins onto the logs directory"))?;

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    let store = ctx.store;
    let mut descendants = None;
    let hosted = local.block_on(&rt, axel_acp::run_host(cfg, store, signer, std::io::stdout(), async |schema| {
        let executable = compatible_executable(schema).await?;
        match super::process_control::HostTree::children_of_current() {
            Ok(tree) => {
                descendants = Some(tree);
                Some(executable)
            }
            Err(error) => {
                eprintln!("axel: checking adapter processes before schema restart: {error:#}");
                None
            }
        }
    }));
    if let super::inspector::Inspection::On(inspector) = inspection {
        inspector.stop();
    }
    if let HostOutcome::Restart { executable, handoff } = hosted? {
        let tree = descendants.context("missing adapter process snapshot")?;
        let started = std::time::Instant::now();
        while tree.running()? {
            anyhow::ensure!(started.elapsed() < Duration::from_secs(RESTART_STOP_SECS_MAX), "adapter processes did not exit before schema restart");
            std::thread::sleep(Duration::from_millis(100));
        }
        let handoff = serde_json::to_string(&handoff)?;
        let mut replacement = std::process::Command::new(executable);
        replacement.envs(rex_env);
        if let Some(token) = axel_rex::resume::token() {
            replacement.env(axel_rex::resume::TOKEN_ENV, token);
        }
        let error = replacement
            .args(["session", "host", session_id, "--schema-handoff", &handoff])
            .current_dir(cwd)
            .exec();
        return Err(error).context("replacing the stale session host");
    }
    Ok(())
}

/// The probe uses no store or credentials. Older executables lack the
/// command. Opening the store in the replacement also checks its actual schema.
async fn compatible_executable(schema: i64) -> Option<PathBuf> {
    let executable = axel_acp::self_exe().ok()?;
    let executable = if executable.is_absolute() { executable } else { super::launch::which("axel")? };
    let executable = std::path::absolute(executable).ok()?;
    let mut probe = tokio::process::Command::new(&executable);
    probe.args(["session", "schema-version"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(3), probe.output()).await.ok()?.ok()?;
    let supported: i64 = std::str::from_utf8(&output.stdout).ok()?.trim().parse().ok()?;
    (output.status.success() && supported >= schema).then_some(executable)
}

const REX_HOST_ENV: &[&str] = &["REX_SESSION", "REX_BLOCK", "REX_SERVER", "REX_CLIENT", "REX_BIN_DIR", "REX_HOME", "REX_RUNTIME_DIR"];

/// The environment the adapter and harness run with: credentials, PATH and
/// Axel's own variables from ours, plus the session's identity.
fn harness_env(thread_id: &str, session_id: &str, agent: &axel_store::Agent) -> Vec<(String, String)> {
    // The adapter and the harness under it must not look like they run inside
    // Rex: user-level hooks (e.g. the Rex skill's SessionStart hook) would fire
    // and the agent would start renaming the user's Rex session. The host pane
    // keeps its own REX_* for Axel; the children lose them.
    for k in REX_HOST_ENV {
        // SAFETY: single-threaded here, before the tokio runtime starts.
        unsafe { std::env::remove_var(k) };
    }
    // `host` has already taken the launch inputs out of the environment.
    // The Nous key was read already; no child of this host may inherit it.
    // SAFETY: single-threaded here, before any runtime starts.
    unsafe { std::env::remove_var(super::provider::NOUS_KEY_ENV) };
    // A host started from inside another managed session (an agent summoning
    // one) inherits that session's inspector URLs: they name a proxy that is
    // not this session's and dies with the other one.  Only our own goes in.
    for k in ["AXEL_CODEX_BASE_URL", "ANTHROPIC_BASE_URL"] {
        if std::env::var(k).is_ok_and(|v| k == "AXEL_CODEX_BASE_URL" || super::inspector::is_proxy_url(&v)) {
            // SAFETY: single-threaded here, before any runtime starts.
            unsafe { std::env::remove_var(k) };
        }
    }
    let mut env: Vec<(String, String)> = std::env::vars().filter(|(k, _)| k == "PATH" || k == "HOME" || k.starts_with("ANTHROPIC_") || k.starts_with("OPENAI_") || k.starts_with("CODEX_") || k.starts_with("AXEL_")).collect();
    assert!(env.iter().all(|(k, _)| k != super::provider::NOUS_KEY_ENV), "the Nous key never reaches a harness");
    env.push(("AXEL_THREAD".into(), thread_id.to_string()));
    env.push(("AXEL_SESSION".into(), session_id.to_string()));
    env.push(("AXEL_AGENT".into(), agent.pubkey.clone()));
    env.push(("AXEL_AGENT_NAME".into(), agent.name.clone()));
    if agent.harness == axel_store::Harness::Claude {
        env.extend(claude_executable_env());
    }
    env
}

/// The agent that summoned this session, whose first message it is.  One
/// this machine doesn't know (or can't look up) sends as the owner.
fn prompt_sender(ctx: &Ctx) -> Option<axel_acp::socket::Sender> {
    let pk = std::env::var("AXEL_PROMPT_FROM").ok().filter(|pk| !pk.is_empty())?;
    let name = ctx.store.agent_by_pubkey(&pk).ok().flatten()?.name;
    Some(axel_acp::socket::Sender::new(pk, name))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// `bin/claude` in a fresh directory, linked to `target` (created empty).
    fn linked(target: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join(target);
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "").unwrap();
        let link = root.join("bin").join("claude");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&real, &link).unwrap();
        (dir, link, real)
    }

    #[test]
    fn session_ls_names_stale_and_unknown_hosts_only() {
        assert_eq!(host_schema_label(None), None);
        assert_eq!(host_schema_label(Some(HostSchema::Current)), None);
        assert_eq!(host_schema_label(Some(HostSchema::Stale { host: 18, database: 19 })).as_deref(), Some("stale host (schema 18 < 19)"));
        assert_eq!(host_schema_label(Some(HostSchema::Unknown)).as_deref(), Some("host schema unknown"));
    }

    #[test]
    fn a_link_to_a_javascript_entry_point_is_resolved() {
        let (_dir, link, real) = linked("lib/node_modules/claude-code/cli.js");
        assert_eq!(claude_executable(link), real);
    }

    #[test]
    fn a_version_manager_shim_keeps_its_own_name() {
        let (_dir, link, _real) = linked("usr/bin/mise");
        assert_eq!(claude_executable(link.clone()), link);
    }

    #[test]
    fn a_link_to_a_versioned_binary_is_kept() {
        let (_dir, link, _real) = linked("share/claude/versions/2.1.322");
        assert_eq!(claude_executable(link.clone()), link);
    }

    #[test]
    fn a_plain_file_is_returned_as_found() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().canonicalize().unwrap().join("claude");
        std::fs::write(&exe, "").unwrap();
        assert_eq!(claude_executable(exe.clone()), exe);
    }
}
