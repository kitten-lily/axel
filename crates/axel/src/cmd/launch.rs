//! Turn a `LaunchRequest` into a thread (new or existing) plus a running session
//! in a Rex window.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use axel_config::{AgentProfile, Harness, HarnessKind, WorkspaceConfig, drivers, git, launch as cfg_launch};
use axel_i18n::t;
use axel_inbox::{EnvelopeBuilder, kind};
use axel_store::{NewSession, RuntimeMode, SessionRuntime, SessionState, SessionUpdate, StatusReport, StatusState, ThreadWorkspace, WorkspaceKind};
use axel_tui::LaunchRequest;

use super::{Ctx, claude_profile::ClaudeProfile, convert};
use crate::paths;

pub enum Launched {
    RexWindow { window_id: String, thread_id: String, session_id: String },
    /// A managed (ACP) session: its host runs in `host_window` (None when the
    /// caller should exec the host itself, i.e. outside Rex).
    Managed { thread_id: String, session_id: String, host_window: Option<String>, host_spec: Option<cfg_launch::LaunchSpec> },
    /// Run the harness in this very process (exec). Used outside Rex, and for
    /// `Target::Here`, where the launcher pane becomes the agent pane.
    Inline { spec: cfg_launch::LaunchSpec, label: String, thread_id: String, session_id: String },
}

/// How a launch should behave.
#[derive(Clone, Debug, Default)]
pub struct LaunchOptions {
    pub target: Target,
    /// Narrow a supervisor-owned session without changing the profile.
    pub mode_cap: Option<RuntimeMode>,
    /// None = managed when the ACP adapter is installed, else pane.
    pub runtime: Option<SessionRuntime>,
    /// First message for the agent; defaults to the thread intent.
    pub prompt: Option<String>,
    /// Files dropped into the prompt field, sent with the first message.
    pub attachments: Vec<PathBuf>,
    pub skills: Vec<axel_acp::socket::SkillRef>,
    /// Work here instead of the thread's project (a remote job's worktree).
    pub work_dir: Option<PathBuf>,
    /// Continue this harness conversation (its native session id) instead of
    /// starting a new one. None falls back to `$AXEL_RESUME`; an empty string
    /// starts fresh even when the environment variable is set.
    pub resume: Option<String>,
}

/// Where the harness should run when we're inside Rex.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Target {
    /// A new Rex tab (window) in the current session.
    #[default]
    NewWindow,
    /// Right here: the calling pane execs the harness (the floating launcher
    /// turns into the agent's pane).
    Here,
    /// This pane runs the session whatever its runtime: a pane harness execs
    /// here, and a managed session's host runs here instead of in a new
    /// detached pane.  What `axel session resume` uses, in the pane Rex
    /// brought back.
    ThisPane,
}

/// Stable key for "the same repository on another machine": the origin URL,
/// normalized (scheme/user/`.git` stripped, lowercase host).
pub fn repo_key(dir: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Some(normalize_repo_url(&url))
}

pub fn normalize_repo_url(url: &str) -> String {
    let mut u = url.trim().trim_end_matches('/').to_string();
    if let Some(rest) = u.strip_suffix(".git") {
        u = rest.to_string();
    }
    // git@host:owner/repo → host/owner/repo
    if let Some(rest) = u.strip_prefix("git@") {
        return rest.replacen(':', "/", 1).to_ascii_lowercase();
    }
    // scheme://[user@]host/owner/repo → host/owner/repo
    if let Some(idx) = u.find("://") {
        let rest = &u[idx + 3..];
        let rest = rest.rsplit_once('@').map(|(_, r)| r).unwrap_or(rest);
        return rest.to_ascii_lowercase();
    }
    u
}

/// Pick the runtime: managed when the harness has an ACP adapter on PATH.
pub fn pick_runtime(harness: &axel_store::Harness, wanted: Option<SessionRuntime>) -> SessionRuntime {
    if let Some(r) = wanted {
        return r;
    }
    let cmd = axel_acp::adapter_command(harness);
    match cmd.first() {
        Some(program) if which(program).is_some() => SessionRuntime::Managed,
        Some(program) => {
            eprintln!("axel: {}", t!("{program} not found on PATH; falling back to the pane runtime for {harness}", program = program, harness = harness));
            SessionRuntime::Pane
        }
        None => SessionRuntime::Pane,
    }
}

/// Human description of what `pick_runtime` would choose, for the launcher summary.
pub fn runtime_label(harness: &axel_store::Harness) -> String {
    let cmd = axel_acp::adapter_command(harness);
    match cmd.first() {
        Some(program) if which(program).is_some() => t!("managed ({program})", program = program),
        Some(program) => t!("pane ({program} not found on PATH)", program = program),
        None => t!("pane").to_string(),
    }
}

/// Launch inputs a child never inherits from its caller: an agent's shell has
/// its own session's in its environment, and a host started from there would
/// take them for its own (the caller's intent sent as the first prompt).  A
/// spec that wants one sets it again.
pub const LAUNCH_INPUTS: &[&str] = &["AXEL_PROMPT", "AXEL_PROMPT_FROM", "AXEL_ATTACHMENTS", "AXEL_PROMPT_SKILLS", "AXEL_CWD", "AXEL_RESUME"];

/// Longest [`spawn_detached`] waits for a host's socket before it returns
/// with a warning; also how long a new session may go without recording its
/// socket before the reconciler checks it.
pub const HOST_READY_SECS_MAX: u64 = 30;

/// Where a detached session host's terminal output goes.
pub fn host_log_path(session_id: &str) -> PathBuf {
    paths::home().join("logs").join(format!("{session_id}.host.log"))
}

/// Start a session host in the background, in its own process session so it
/// outlives the command (often an agent's tool call) that started it, and
/// return once its socket accepts connections.  Its terminal output goes to
/// [`host_log_path`].  A host that exits before it is ready ends the session,
/// and the error says why.
pub fn spawn_detached(ctx: &Ctx, spec: &cfg_launch::LaunchSpec, session_id: &str) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let log = host_log_path(session_id);
    std::fs::create_dir_all(log.parent().expect("the log path joins onto the logs directory"))?;
    let out = std::fs::File::create(&log)?;
    let mut cmd = std::process::Command::new(&spec.program);
    cmd.args(&spec.args);
    for k in LAUNCH_INPUTS.iter().copied().chain([axel_rex::resume::TOKEN_ENV]) {
        cmd.env_remove(k);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
        if k == "AXEL_CWD" {
            cmd.current_dir(v);
        }
    }
    cmd.stdin(std::process::Stdio::null()).stdout(out.try_clone()?).stderr(out);
    // SAFETY: setsid is async-signal-safe and touches no memory.  A new
    // session leaves the caller's process group and controlling terminal, so
    // neither a timeout's kill nor a closing terminal's hangup reaches it.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().context(t!("starting the session host"))?;
    let socket = super::session::socket_path(session_id);
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let tail = log_tail(&log);
            ctx.store.end_session(&ctx.owner()?, session_id, Some("its host exited before it was ready")).ok();
            bail!("{}", t!("the session host exited before it was ready ({status}); {path}:\n{tail}", status = status, path = log.display(), tail = tail));
        }
        if super::reconcile::probe(&socket) == super::reconcile::Probe::Listening {
            break;
        }
        if started.elapsed() > std::time::Duration::from_secs(HOST_READY_SECS_MAX) {
            eprintln!("axel: {}", t!("the session host is still starting; its output: {path}", path = log.display()));
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(HOST_READY_POLL_MS));
    }
    // Reap it when it ends, should this process (the dashboard, say) outlive it.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// How often [`spawn_detached`] looks for the host's socket.
const HOST_READY_POLL_MS: u64 = 50;
/// How much of a failed host's output its error shows.
const LOG_TAIL_LINES: usize = 20;

/// The last lines of a host's log, for an error.
fn log_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
}

pub fn launch(ctx: &Ctx, req: LaunchRequest, opts: LaunchOptions) -> Result<Launched> {
    let resume = opts.resume.clone().or_else(|| std::env::var("AXEL_RESUME").ok()).filter(|r| !r.trim().is_empty());
    let owner = ctx.owner()?;
    let env = ctx.store.local_environment()?;
    record_rex_host(ctx, &env);
    let Cleared { agent, agent_kp, parent_session, runtime_mode } = clear_agent(ctx, &req)?;
    let runtime_mode = opts.mode_cap.map_or(runtime_mode, |cap| axel_store::narrower(runtime_mode, cap));
    let runtime = pick_runtime(&agent.harness, opts.runtime);
    let hermes_pane = agent.harness == axel_store::Harness::Hermes && runtime == SessionRuntime::Pane;
    if hermes_pane && runtime_mode == RuntimeMode::Plan {
        bail!("{}", t!("Hermes panes cannot enforce Plan mode. Use the managed runtime with hermes-acp."));
    }
    let claude_profile = ClaudeProfile::load(&agent.pubkey)?;
    let claude_state = claude_profile.as_ref().map(ClaudeProfile::state_path).transpose()?;

    // 1. Thread: new, or an existing one we're spawning another agent onto.
    let thread = match &req.thread_id {
        Some(id) => ctx.store.get_thread(id)?.with_context(|| t!("no thread {id}", id = id))?,
        // The first line names it; the whole text is what we're building.
        None => ctx.store.create_thread(&owner, &axel_tui::util::title_line(&req.title), &req.title, None)?,
    };

    // 2. Projects (0..n). Zero projects = scratch directory.
    let (work_dir, primary_repo_key) = resolve_work_dir(ctx, &req, &opts, &owner, &env.id, &thread)?;

    // 3. Profile, from the agent's row in the store.
    let config = WorkspaceConfig::load(&work_dir).context(t!("reading AXEL.md"))?;
    let mut profile = build_profile(&agent);
    let prompt = first_prompt(opts.prompt.as_deref(), req.thread_id.is_some(), &thread.intent);
    let prompt_arg = if profile.harness.kind == HarnessKind::Hermes && (resume.is_some() || !hermes_pane) {
        // Hermes resumes through the bare CLI and managed sessions get their prompt over ACP.
        profile.prompt = None;
        None
    } else {
        resume.is_none().then_some(prompt.as_str())
    };
    let mut spec = cfg_launch::build(&profile, prompt_arg);
    if hermes_pane && spec.args.iter().any(|arg| arg.starts_with("--query="))
        && (ctx.rex.is_none() || opts.target != Target::NewWindow)
        && !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
    {
        bail!("{}", t!("A Hermes pane needs a terminal to start an interactive chat with a first prompt."));
    }

    // 4. Skills (remote ones fetched and pinned in AXEL.lock, then its teams'), the project context and the roster.
    let (roster, trust_notice) = prepare_skills(ctx, &agent, &profile, &work_dir, config.as_ref())?;
    if profile.harness.kind == HarnessKind::Claude {
        prepare_claude_state(claude_state, claude_profile.is_some(), &work_dir, runtime_mode)?;
    }

    // 5. Session, signed by the agent itself.
    let session = ctx.store.start_session(
        &agent_kp,
        &NewSession {
            thread_id: thread.id.clone(),
            agent_pubkey: agent.pubkey.clone(),
            environment_id: env.id.clone(),
            environment_label: env.label.clone(),
            project_repo_key: primary_repo_key,
            harness: agent.harness.clone(),
            runtime_mode,
            runtime,
            resumed_from: resume.as_ref().and(last_session_id(ctx, &thread.id)),
        },
    )?;
    assert_eq!(session.thread_id, thread.id, "the store starts the session on the thread asked for");
    assert_eq!(session.agent_pubkey, agent.pubkey, "the store starts the session for the agent asked for");
    if let Some(parent) = &parent_session {
        ctx.store.link_session(&session.id, parent)?;
    }
    ctx.store.touch_agent(&agent.pubkey)?;
    if let Some(notice) = trust_notice
        && !ctx.store.thread_messages(&thread.id)?.iter().any(|message| message.kind == kind::NOTE && message.content == notice)
    {
        let note = EnvelopeBuilder::new(kind::NOTE, &notice)
            .thread(&thread.id)
            .session(&session.id)
            .mention(&owner.public().to_string())
            .sign(&agent_kp)?;
        ctx.store.post(&note)?;
        eprintln!("axel: {notice}");
    }

    // 6. Command line.
    if runtime == SessionRuntime::Pane
        && let Some(harness_session) = &resume
    {
        prepend_resume(&mut spec, profile.harness.kind, harness_session);
    }
    finish_spec(&mut spec, &profile, &agent, &work_dir, runtime_mode, &roster)?;
    push_session_env(&mut spec, &thread.id, &session.id, &agent, &profile, runtime_mode);
    if runtime == SessionRuntime::Pane {
        apply_pane_only(&mut spec, &agent, claude_profile.as_ref())?;
    }
    if !work_dir.is_dir() {
        bail!("{}", t!("workspace directory does not exist: {path}", path = work_dir.display()));
    }
    let label = format!("{} · {}", agent.name, truncate(&thread.title, LABEL_TITLE_CHARS_MAX));
    let started = Started { thread, session, agent, agent_kp, work_dir, label };

    // Managed runtime: the harness is driven over ACP by `axel session host`,
    // which runs in its own pane (that pane is the raw log). The caller opens
    // the thread view wherever it likes.
    if runtime == SessionRuntime::Managed {
        let attachments: Vec<PathBuf> = opts.attachments.iter().chain(req.attachments.iter()).cloned().collect();
        // Resuming with nothing new to say: the conversation picks up where it
        // was, without the thread's intent sent again.
        let first = if resume.is_some() && opts.prompt.is_none() { None } else { Some(prompt.as_str()) };
        if !opts.skills.is_empty() {
            spec.env.push(("AXEL_PROMPT_SKILLS".into(), serde_json::to_string(&opts.skills)?));
        }
        return start_managed(ctx, started, &spec, first, &attachments, resume, opts.target);
    }
    match (&ctx.rex, opts.target) {
        (None, _) => start_inline(ctx, started, spec, None),
        (Some(rex), Target::Here | Target::ThisPane) => start_inline(ctx, started, spec, Some(rex)),
        (Some(rex), Target::NewWindow) => start_window(ctx, started, &spec, rex),
    }
}

/// The agent a launch is for, once policy lets it run.
struct Cleared {
    agent: axel_store::Agent,
    agent_kp: axel_identity::Keypair,
    /// The session that summoned this one, when an agent did.
    parent_session: Option<String>,
    /// The agent's mode, narrowed to its summoner's.
    runtime_mode: RuntimeMode,
}

/// Find the agent, the key that signs for it, and whether policy lets it be
/// launched from here.
fn clear_agent(ctx: &Ctx, req: &LaunchRequest) -> Result<Cleared> {
    let mut agent = ctx
        .store
        .agent_by_pubkey(&req.agent_pubkey)?
        .with_context(|| t!("agent {key} not found", key = req.agent_pubkey))?;
    if agent.device.is_some() {
        // Another machine's instance: here the profile runs as this machine's
        // own instance of it, made now if it is the first time (RFD 0004).
        agent = super::device::local_instance(ctx, &agent.profile_id)?;
    }
    // The agent's key, or (on a remote host) this host's key under the
    // agent's delegation for the thread.
    let agent_kp = ctx
        .agent_signer(&agent.pubkey, req.thread_id.as_deref())
        .with_context(|| t!("refusing to launch {name}: its key is missing from the keystore", name = agent.name))?;
    // Reach, loops, depth and budget; a summoned session never runs broader
    // than the session that summoned it.
    let destination = match req.thread_id.as_deref() {
        Some(id) => axel_store::SummonDestination::Existing(id),
        None => axel_store::SummonDestination::Fresh,
    };
    let (parent_session, mode_cap) = super::policy::check_summon(ctx, &agent.pubkey, destination)
        .with_context(|| t!("refusing to launch {name}", name = agent.name))?;
    let runtime_mode = mode_cap.map_or(agent.runtime_mode, |cap| axel_store::narrower(agent.runtime_mode, cap));
    Ok(Cleared { agent, agent_kp, parent_session, runtime_mode })
}

/// The agent's first message: the caller's, else the thread's intent (with a
/// pointer to the inbox when joining a thread already under way).
fn first_prompt(prompt: Option<&str>, joining: bool, intent: &str) -> String {
    match prompt {
        Some(p) => p.to_string(),
        None if joining => format!("{intent}\n\n(You are joining an existing thread. Read the inbox with `axel inbox` for context.)"),
        None => intent.to_string(),
    }
}

/// Longest thread title, in characters, shown in a session's pane label.
const LABEL_TITLE_CHARS_MAX: usize = 40;

/// What a launch has made by the time it starts the harness somewhere.
struct Started {
    thread: axel_store::Thread,
    session: axel_store::Session,
    agent: axel_store::Agent,
    agent_kp: axel_identity::Keypair,
    work_dir: PathBuf,
    label: String,
}

/// Remember which Rex host this environment is, the first time we see one.
fn record_rex_host(ctx: &Ctx, env: &axel_store::Environment) {
    if env.rex_host_id.is_some() {
        return;
    }
    let Some(host) = ctx.rex.as_ref().and_then(|r| r.host_id().ok()) else { return };
    // Best effort: the next launch tries again, and nothing reads it before then.
    ctx.store.set_environment_rex_host(&env.id, &host).ok();
}

/// Where the agent works, and that project's repository key: the caller's
/// worktree (a remote job), the new thread's projects, the existing thread's
/// first project on this machine, or else a scratch directory.
fn resolve_work_dir(
    ctx: &Ctx,
    req: &LaunchRequest,
    opts: &LaunchOptions,
    owner: &axel_identity::Keypair,
    environment_id: &str,
    thread: &axel_store::Thread,
) -> Result<(PathBuf, Option<String>)> {
    let primary = if let Some(dir) = &opts.work_dir {
        // A remote job: the worktree was prepared by the caller.
        Some((dir.clone(), repo_key(dir)))
    } else if req.thread_id.is_none() {
        attach_projects(ctx, owner, environment_id, thread, &req.projects, req.workspace, req.branch.as_deref())?
    } else {
        existing_project_dir(ctx, &thread.id, false)?
    };
    if let Some(found) = primary {
        return Ok(found);
    }
    let id_prefix = thread.id.get(..8).unwrap_or(&thread.id);
    let dir = paths::home().join("scratch").join(format!("{}-{id_prefix}", axel_tui::slugify(&thread.title)));
    std::fs::create_dir_all(&dir)?;
    if req.thread_id.is_none() {
        let ws = ThreadWorkspace { kind: WorkspaceKind::Scratch, branch: None, worktree_path: None };
        ctx.store.attach_project(owner, &thread.id, None, &dir, &ws)?;
    }
    Ok((dir, None))
}

/// A new thread: record and attach each requested project, preparing its
/// workspace.  The first one is where the agent works.
pub(super) fn attach_projects(
    ctx: &Ctx,
    owner: &axel_identity::Keypair,
    environment_id: &str,
    thread: &axel_store::Thread,
    projects: &[PathBuf],
    workspace: WorkspaceKind,
    branch: Option<&str>,
) -> Result<Option<(PathBuf, Option<String>)>> {
    let mut primary = None;
    for p in projects {
        // A path that can't be canonicalized is still the user's choice; keep it as given.
        let path = std::fs::canonicalize(p).unwrap_or(p.clone());
        let key = repo_key(&path);
        ctx.store.upsert_project(environment_id, &path, key.as_deref())?;
        let (work_dir, ws) = prepare_workspace(&path, workspace, branch, &thread.title)?;
        ctx.store.attach_project(owner, &thread.id, key.as_deref(), &path, &ws)?;
        if primary.is_none() {
            primary = Some((work_dir, key));
        }
    }
    Ok(primary)
}

/// Spawning onto a thread: its first project that exists on this replica.
pub(super) fn existing_project_dir(ctx: &Ctx, thread_id: &str, skip_scratch: bool) -> Result<Option<(PathBuf, Option<String>)>> {
    for tp in ctx.store.thread_projects(thread_id)? {
        if skip_scratch && tp.workspace.kind == WorkspaceKind::Scratch {
            continue;
        }
        let Some(local) = tp
            .local_project_id
            .as_deref()
            .and_then(|id| ctx.store.get_project(id).ok().flatten())
            .map(|p| p.path)
            .or_else(|| tp.path_hint.is_dir().then(|| tp.path_hint.clone()))
        else {
            continue;
        };
        if tp.workspace.kind == WorkspaceKind::Worktree {
            let recorded = tp.workspace.worktree_path.as_deref();
            if let Some(dir) = recorded.filter(|dir| dir.is_dir() && dir.join(".git").exists()) {
                return Ok(Some((dir.to_path_buf(), tp.repo_key)));
            }
            let expected = recorded.unwrap_or(&tp.path_hint);
            let missing = || match (recorded, tp.workspace.branch.as_deref()) {
                // A branch a remote job works on (`thread new --host H --worktree B`).
                (None, Some(branch)) => t!("branch {branch} of {thread} isn't here yet; fetch it from the host with `axel sync`", branch = branch, thread = thread_id),
                _ => t!("the recorded worktree for {thread} is missing: {path}", thread = thread_id, path = expected.display()),
            };
            let branch = tp.workspace.branch.as_deref().with_context(missing)?;
            let repo = git::repo_root(&local).with_context(missing)?;
            let dir = git::restore_worktree(&repo, branch, &worktree_destination(&repo, branch)).with_context(missing)?;
            // Only a recorded worktree can't be the main checkout; a remote
            // job's branch may be the one checked out there.
            if dir == repo && recorded.is_some() {
                bail!("{}", missing());
            }
            return Ok(Some((dir, tp.repo_key)));
        }
        return Ok(Some((local, tp.repo_key)));
    }
    Ok(None)
}

/// Picking the project in the launcher is the trust decision, and picking
/// autopilot is the permissions decision: pre-answer Claude Code's two startup
/// dialogs (both default to "No, exit"). This mirrors t3code, which runs Claude
/// through the Agent SDK with bypassPermissions and never shows them.  Only an
/// agent with its own Claude profile fails the launch when that can't be done.
fn prepare_claude_state(state: Option<PathBuf>, has_profile: bool, work_dir: &Path, runtime_mode: RuntimeMode) -> Result<()> {
    let path = state.map_or_else(default_claude_state_path, Ok)?;
    if let Err(e) = prepare_claude_config(&path, work_dir, runtime_mode == RuntimeMode::Autopilot) {
        if has_profile {
            return Err(e).with_context(|| t!("preparing Claude Code config at {path}", path = path.display()));
        }
        eprintln!("axel: {}", t!("could not prepare Claude Code config for {path}: {error}", path = work_dir.display(), error = e));
    }
    Ok(())
}

/// The runtime mode's flags, the hooks, and (for Claude Code) Axel's skill,
/// identity, team roster and tools.
fn finish_spec(
    spec: &mut cfg_launch::LaunchSpec,
    profile: &AgentProfile,
    agent: &axel_store::Agent,
    work_dir: &Path,
    runtime_mode: RuntimeMode,
    roster: &str,
) -> Result<()> {
    inject_runtime_mode(spec, profile.harness.kind, runtime_mode);
    inject_hooks(spec, profile.harness.kind)?;
    if profile.harness.kind == HarnessKind::Claude {
        prepend_claude_axel_args(spec, agent, work_dir, roster);
    }
    Ok(())
}

/// Install the agent's skills and its teams' in `work_dir`, and return the
/// roster of its teams for its system prompt.
fn prepare_skills(
    ctx: &Ctx,
    agent: &axel_store::Agent,
    profile: &AgentProfile,
    work_dir: &Path,
    config: Option<&WorkspaceConfig>,
) -> Result<(String, Option<String>)> {
    let mut trust_notice = None;
    let team_sources = super::team::skill_sources(&ctx.store, &agent.profile_id)?;
    if let Some(driver) = drivers::for_harness(profile.harness.kind) {
        let levels = SkillLevels { requested: &profile.skills, config, global: &paths::global_skills_dir(), team: &team_sources };
        let installed = install_skills(driver.as_ref(), work_dir, &levels)?;
        if profile.harness.kind == HarnessKind::Hermes
            && !installed.is_empty()
            && let Some(root) = drivers::hermes::project_root(work_dir)
            && !drivers::hermes::project_is_trusted(&root, work_dir)
        {
            let path = cfg_launch::shell_quote(&root.to_string_lossy());
            trust_notice = Some(t!("To load this checkout's Hermes skills, run `hermes skills trust {path}`.", path = path));
        }
    }
    Ok((super::team::roster(&ctx.store, &agent.profile_id)?, trust_notice))
}

/// What only a pane session needs: a managed session's host applies the
/// effort and the Claude profile itself (see `axel session host`).
fn apply_pane_only(spec: &mut cfg_launch::LaunchSpec, agent: &axel_store::Agent, claude_profile: Option<&ClaudeProfile>) -> Result<()> {
    // The agent's reasoning effort, by the harness's own flag.
    super::effort::pane(&agent.harness, spec, agent.effort, |w| eprintln!("axel: {w}"));
    if let Some(profile) = claude_profile {
        spec.env.retain(|(key, _)| !profile.overrides(key));
        profile.wrap(&mut spec.program, &mut spec.args)?;
    }
    Ok(())
}

/// Continue the harness's own conversation `harness_session` instead of a new one.
fn prepend_resume(spec: &mut cfg_launch::LaunchSpec, kind: HarnessKind, harness_session: &str) {
    let mut args = match kind {
        HarnessKind::Claude => vec!["--resume".into(), harness_session.into()],
        HarnessKind::Hermes => vec!["--resume".into(), harness_session.into(), "--no-restore-cwd".into()],
        // `codex resume <id>` is a subcommand: it must come right after the program.
        HarnessKind::Codex => vec!["resume".to_string(), harness_session.to_string()],
        HarnessKind::Opencode | HarnessKind::Custom => return,
    };
    args.append(&mut spec.args);
    spec.args = args;
}

/// The axel skill and who-you-are, for pane sessions; managed sessions get
/// the same through the adapter (`session_meta`).  Then Axel's MCP tools.
fn prepend_claude_axel_args(spec: &mut cfg_launch::LaunchSpec, agent: &axel_store::Agent, work_dir: &Path, roster: &str) {
    let mut args = vec!["--append-system-prompt".to_string(), system_prompt(agent, work_dir, roster)];
    match write_axel_plugin() {
        Ok(dir) => args.extend(["--plugin-dir".to_string(), dir.to_string_lossy().into_owned()]),
        Err(e) => eprintln!("axel: {}", t!("could not write the axel skill plugin: {error}", error = e)),
    }
    // Axel's tools; the server inherits the pane's AXEL_* identity.
    let mcp = serde_json::json!({ "mcpServers": { MCP_SERVER: { "command": axel_exe(), "args": ["mcp"] } } });
    // `=` form: both flags take lists, so a bare value would swallow a prompt argument after it.
    args.extend([format!("--mcp-config={mcp}"), format!("--allowedTools={MCP_ALLOW}")]);
    args.append(&mut spec.args);
    spec.args = args;
}

/// The session's identity for hooks and tools, and a PATH and program that
/// work in a Rex pane.
fn push_session_env(
    spec: &mut cfg_launch::LaunchSpec,
    thread_id: &str,
    session_id: &str,
    agent: &axel_store::Agent,
    profile: &AgentProfile,
    runtime_mode: RuntimeMode,
) {
    spec.env.push(("AXEL_THREAD".into(), thread_id.to_string()));
    spec.env.push(("AXEL_SESSION".into(), session_id.to_string()));
    spec.env.push(("AXEL_AGENT".into(), agent.pubkey.clone()));
    spec.env.push(("AXEL_AGENT_NAME".into(), agent.name.clone()));
    spec.env.push(("AXEL_RUNTIME_MODE".into(), runtime_mode.to_string()));
    spec.env.push(("AXEL_MODEL".into(), profile.model.clone().unwrap_or_default()));
    spec.env.push(("AXEL_DB".into(), axel_store::Store::default_path().to_string_lossy().into_owned()));
    if !profile.disallowed_tools.is_empty() {
        spec.env.push(("AXEL_DISALLOWED_TOOLS".into(), profile.disallowed_tools.join(",")));
    }
    // Without our own path, hooks fall back to `axel` on PATH.
    if let Ok(exe) = axel_acp::self_exe() {
        spec.env.push(("AXEL_BIN".into(), exe.to_string_lossy().into_owned()));
    }
    // Rex panes we create run with `shell: none`: no login PATH. Resolve the
    // program now, with our PATH, and hand our PATH down so hooks find `axel`.
    if let Some(abs) = which(&spec.program) {
        spec.program = abs.to_string_lossy().into_owned();
    }
    if let Ok(path) = std::env::var("PATH") {
        spec.env.push(("PATH".into(), path));
    }
}

/// Whether the session host should inherit this variable of the session's
/// environment: the host reads what it needs from the store, so only process
/// environment (credentials, PATH, Axel's own) goes through.
fn host_keeps_env(key: &str) -> bool {
    key == "PATH" || key.starts_with("ANTHROPIC_") || key.starts_with("OPENAI_") || key.starts_with("CODEX_") || key.starts_with("AXEL_")
}

/// A managed session: `axel session host` drives the harness over ACP, in a
/// detached Rex terminal, or (outside Rex) in a process the caller execs.
fn start_managed(
    ctx: &Ctx,
    started: Started,
    spec: &cfg_launch::LaunchSpec,
    prompt: Option<&str>,
    attachments: &[PathBuf],
    resume: Option<String>,
    target: Target,
) -> Result<Launched> {
    let Started { thread, session, agent, agent_kp, work_dir, label } = started;
    // Resuming: the host loads this conversation (`session/load`).
    ctx.store.update_session(
        &agent_kp,
        &session.id,
        &SessionUpdate { state: Some(SessionState::Starting), harness_session_id: resume, ..Default::default() },
    )?;
    let axel = axel_acp::self_exe().context(t!("locating the axel binary"))?.to_string_lossy().into_owned();
    let mut host_spec = cfg_launch::LaunchSpec { program: axel, args: vec!["session".into(), "host".into(), session.id.clone()], env: vec![] };
    for (k, v) in spec.env.iter().filter(|(k, _)| host_keeps_env(k)) {
        host_spec.env.push((k.clone(), v.clone()));
    }
    if let Some(prompt) = prompt {
        host_spec.env.push(("AXEL_PROMPT".into(), prompt.to_string()));
    }
    // Summoned by another agent: the first message is from it, not the owner.
    if let Some(from) = super::policy::caller_agent().filter(|pk| *pk != agent.pubkey) {
        host_spec.env.push(("AXEL_PROMPT_FROM".into(), from));
    }
    if !attachments.is_empty() {
        let joined = attachments.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n");
        host_spec.env.push(("AXEL_ATTACHMENTS".into(), joined));
    }
    host_spec.env.push(("AXEL_CWD".into(), work_dir.to_string_lossy().into_owned()));
    let Some(rex) = &ctx.rex else {
        return Ok(Launched::Managed { thread_id: thread.id, session_id: session.id, host_window: None, host_spec: Some(host_spec) });
    };
    if target == Target::ThisPane {
        // The caller execs the host here; the session's pane is this one.
        let block = rex.env().block.clone();
        let window = super::ui::window_of_block(rex, &block).ok().flatten();
        let ids = (Some(rex.env().session.clone()), window.clone(), Some(block));
        ctx.store.update_session(&agent_kp, &session.id, &SessionUpdate { rex: Some(ids), ..Default::default() })?;
        return Ok(Launched::Managed { thread_id: thread.id, session_id: session.id, host_window: window, host_spec: Some(host_spec) });
    }
    let mut command = vec![host_spec.program.clone()];
    command.extend(host_spec.args.iter().cloned());
    let pane_label = format!("{label}{}", super::ui::AGENT_PANE_SUFFIX);
    // The session host runs out of sight, in no window: the thread's own
    // pane reports each agent's status to Rex (see `ui::run_stream`).
    // The thread's window is still its window, for focusing it; without one
    // the session simply has none to focus.
    let window_id = super::ui::window_of_block(rex, &rex.env().block).ok().flatten().unwrap_or_default();
    let block = Some(
        rex.new_detached_terminal(&pane_label, &command, Some(&work_dir), &host_spec.env)
            .context(t!("starting the session host in Rex"))?,
    );
    ctx.store.update_session(
        &agent_kp,
        &session.id,
        &SessionUpdate { rex: Some((Some(rex.env().session.clone()), Some(window_id.clone()), block)), ..Default::default() },
    )?;
    Ok(Launched::Managed { thread_id: thread.id, session_id: session.id, host_window: Some(window_id), host_spec: None })
}

/// The harness runs in this very process: outside Rex, or (`rex` given) in
/// the calling pane.
fn start_inline(ctx: &Ctx, started: Started, mut spec: cfg_launch::LaunchSpec, rex: Option<&axel_rex::Rex>) -> Result<Launched> {
    let Started { thread, session, agent_kp, work_dir, label, .. } = started;
    let rex_ids = rex.map(|rex| {
        let block = rex.env().block.clone();
        // A pane whose window can't be found still runs; it just can't be focused by window.
        let window = super::ui::window_of_block(rex, &block).ok().flatten();
        (Some(rex.env().session.clone()), window, Some(block))
    });
    ctx.store.update_session(&agent_kp, &session.id, &SessionUpdate { state: Some(SessionState::Running), rex: rex_ids, ..Default::default() })?;
    record_starting(ctx, &agent_kp, &session.id, &thread.title)?;
    // This process becomes the harness (same pid), so it tells Rex now how to
    // bring the session back; the harness itself never sees the token.
    super::resume::come_back_as(&["session", "resume", &session.id], Some(&work_dir));
    // cwd for the exec'd harness.
    spec.env.push(("AXEL_CWD".into(), work_dir.to_string_lossy().into_owned()));
    Ok(Launched::Inline { spec, label, thread_id: thread.id, session_id: session.id })
}

/// 7. The harness in a new Rex window.
fn start_window(ctx: &Ctx, started: Started, spec: &cfg_launch::LaunchSpec, rex: &axel_rex::Rex) -> Result<Launched> {
    let Started { thread, session, agent_kp, work_dir, label, .. } = started;
    let mut command = vec![spec.program.clone()];
    command.extend(spec.args.iter().cloned());
    let window = rex
        .new_window(&label, &command, Some(&work_dir), &spec.env, true)
        .context(t!("opening a Rex window for the agent"))?;
    let block = window.block_ids.first().cloned();
    ctx.store.update_session(
        &agent_kp,
        &session.id,
        &SessionUpdate {
            state: Some(SessionState::Running),
            rex: Some((Some(rex.env().session.clone()), Some(window.window_id.clone()), block)),
            ..Default::default()
        },
    )?;
    record_starting(ctx, &agent_kp, &session.id, &thread.title)?;
    Ok(Launched::RexWindow { window_id: window.window_id, thread_id: thread.id, session_id: session.id })
}

fn record_starting(ctx: &Ctx, agent_kp: &axel_identity::Keypair, session_id: &str, title: &str) -> Result<()> {
    ctx.store.record_status(
        agent_kp,
        session_id,
        &StatusReport { state: StatusState::Working, kind: None, title: Some(title.to_string()), msg: Some("starting".into()), progress: None },
    )?;
    Ok(())
}

fn last_session_id(ctx: &Ctx, thread_id: &str) -> Option<String> {
    ctx.store
        .list_sessions(axel_store::SessionFilter { thread_id: Some(thread_id.to_string()), limit: Some(1), ..Default::default() })
        .ok()?
        .into_iter()
        .next()
        .map(|s| s.id)
}

fn worktree_destination(repo: &Path, branch: &str) -> PathBuf {
    let name = repo.file_name().unwrap_or_else(|| std::ffi::OsStr::new("repo"));
    paths::worktrees_dir().join(name).join(branch.replace('/', "-"))
}

/// Prepare where the agent works for one project.
pub(super) fn prepare_workspace(project: &Path, kind: WorkspaceKind, branch: Option<&str>, title: &str) -> Result<(PathBuf, ThreadWorkspace)> {
    match kind {
        WorkspaceKind::Worktree => {
            let repo = git::repo_root(project).context(t!("the project is not a git repository"))?;
            let branch = branch.map(String::from).unwrap_or_else(|| format!("axel/{}", axel_tui::slugify(title)));
            let dest = worktree_destination(&repo, &branch);
            let path = git::ensure_worktree(&repo, &branch, &dest).context(t!("creating the worktree"))?;
            Ok((path.clone(), ThreadWorkspace { kind, branch: Some(branch), worktree_path: Some(path) }))
        }
        _ => Ok((project.to_path_buf(), ThreadWorkspace { kind: WorkspaceKind::InPlace, branch: git::current_branch(project), worktree_path: None })),
    }
}

pub fn default_claude_state_path() -> Result<PathBuf> {
    Ok(dirs::home_dir().context(t!("no home directory"))?.join(".claude.json"))
}

/// Pre-answer Claude Code's startup dialogs in its state file: folder trust
/// (`projects.<dir>.hasTrustDialogAccepted`) and, when the agent runs in
/// autopilot, the bypass-permissions acknowledgement
/// (`bypassPermissionsModeAccepted`, a one-time global flag the CLI itself sets
/// when a user accepts). Merges into the existing file and writes atomically;
/// other fields are kept.
pub fn prepare_claude_config(path: &Path, dir: &Path, autopilot: bool) -> Result<()> {
    let mut root: serde_json::Value = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e.into()),
    };
    if !root.is_object() {
        bail!("{}", t!("Claude Code state must be a JSON object"));
    }
    let mut changed = false;
    let key = dir.to_string_lossy().into_owned();
    let projects = root.as_object_mut().expect("checked to be an object above").entry("projects").or_insert_with(|| serde_json::json!({}));
    if !projects.is_object() {
        *projects = serde_json::json!({});
    }
    let entry = projects.as_object_mut().expect("replaced by an object above when it was not one").entry(key).or_insert_with(|| serde_json::json!({}));
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    if entry.get("hasTrustDialogAccepted").and_then(|v| v.as_bool()) != Some(true) {
        entry.as_object_mut().expect("replaced by an object above when it was not one").insert("hasTrustDialogAccepted".into(), serde_json::Value::Bool(true));
        changed = true;
    }
    // Autopilot runs with --dangerously-skip-permissions; pre-accept Claude
    // Code's one-time bypass-permissions warning so the pane doesn't block on it.
    if autopilot && root.get("bypassPermissionsModeAccepted").and_then(|v| v.as_bool()) != Some(true) {
        root.as_object_mut().expect("checked to be an object above").insert("bypassPermissionsModeAccepted".into(), serde_json::Value::Bool(true));
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context(t!("missing Claude state directory"))?)?;
    serde_json::to_writer_pretty(tmp.as_file_mut(), &root)?;
    tmp.persist(path)?;
    Ok(())
}

/// Replace this process with the harness (cwd from `AXEL_CWD` if set).
pub fn exec_inline(spec: cfg_launch::LaunchSpec) -> Result<()> {
    use std::os::unix::process::CommandExt;
    // Drop any keypress still buffered from the launcher (the Enter that
    // confirmed it must not answer the harness's first prompt).
    // SAFETY: tcflush on fd 0 has no memory-safety preconditions.
    unsafe { libc::tcflush(0, libc::TCIFLUSH) };
    let mut cmd = std::process::Command::new(&spec.program);
    cmd.args(&spec.args);
    // Axel taking over its own pane (a session host) reports in turn, so it
    // gets the token back; a harness never does.
    if let Some(token) = super::resume::token_for_axel(&spec.program) {
        cmd.env(axel_rex::resume::TOKEN_ENV, token);
    }
    for k in LAUNCH_INPUTS {
        cmd.env_remove(k);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
        if k == "AXEL_CWD" {
            cmd.current_dir(v);
        }
    }
    let err = cmd.exec();
    bail!("{}", t!("failed to exec {program}: {error}", program = spec.program, error = err))
}

/// PATH lookup for a bare program name.
pub fn which(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(program)).find(|p| p.is_file())
}

fn build_profile(agent: &axel_store::Agent) -> AgentProfile {
    let mut profile = AgentProfile {
        id: agent.name.clone(),
        name: Some(agent.name.clone()),
        harness: Harness {
            kind: convert::harness_kind(&agent.harness),
            command: convert::pane_command(&agent.harness),
            args: vec![],
        },
        model: agent.model.clone(),
        skills: agent.skills.clone(),
        prompt: agent.prompt.clone(),
        ..Default::default()
    };
    profile.pubkey = Some(agent.pubkey.clone());
    profile
}

/// Where a launch's skills come from, in the order RFD 0005 names the
/// levels: global, project, team, agent.
pub struct SkillLevels<'a> {
    /// The agent's skill names (or `*`), picked from the project's and the
    /// global ones.
    pub requested: &'a [String],
    pub config: Option<&'a WorkspaceConfig>,
    pub global: &'a Path,
    /// Its teams' skill sources: every skill in them is installed.
    pub team: &'a [String],
}

/// The most team skill sources one launch reads: a member of four teams
/// that each list the most a team may ([`axel_store::TEAM_SKILLS_MAX`]).
const TEAM_SKILL_SOURCES_MAX: usize = 4 * axel_store::TEAM_SKILLS_MAX;

/// Give the agent its skills in `work_dir` (the project's, remote ones, and
/// the global ones, as `requested` names them, then every skill of its
/// teams) and link `AXEL.md` where the harness reads its context.  The
/// links are this machine's: each goes in the repository's
/// `.git/info/exclude`, so a `git add -A` never commits it.
/// The skills installed, by name.
pub fn install_skills(driver: &dyn axel_config::drivers::SkillDriver, work_dir: &Path, levels: &SkillLevels<'_>) -> Result<Vec<String>> {
    let config = levels.config;
    let all = skills_from(config, levels.global)?;
    let mut skills = axel_config::resolve_skills(levels.requested, &all);
    // A team skill wins over a project or global one of its name: the
    // team is the more specific level.
    let team = team_skills(levels.team, work_dir)?;
    skills.retain(|s| !team.contains_key(&s.name));
    skills.extend(team.into_values());
    driver.install(work_dir, &skills).context(t!("installing skills"))?;
    let dir = driver.skills_dir(work_dir);
    let mut local: Vec<PathBuf> = skills.iter().map(|s| dir.join(&s.name)).collect();
    if let Some(axel_md) = config.and_then(|c| c.path.clone())
        && driver.install_context(work_dir, &axel_md).unwrap_or(false)
    {
        local.push(work_dir.join(driver.context_filename()));
    }
    exclude_from_git(work_dir, &local);
    Ok(skills.into_iter().map(|s| s.name).collect())
}

/// Add `paths` (inside `dir`'s repository) to its `.git/info/exclude`,
/// each once.  Nothing outside a repository; worktrees share their repo's.
fn exclude_from_git(dir: &Path, paths: &[PathBuf]) {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let (Some(top), Some(exclude)) = (git(&["rev-parse", "--show-toplevel"]), git(&["rev-parse", "--path-format=absolute", "--git-path", "info/exclude"])) else {
        return;
    };
    let top = PathBuf::from(&top).canonicalize().unwrap_or_else(|_| PathBuf::from(&top));
    let exclude = PathBuf::from(exclude);
    // A read failure other than "not there yet" stops here: writing would
    // replace a file we couldn't read.
    let have = match std::fs::read_to_string(&exclude) {
        Ok(have) => have,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            eprintln!("axel: {}", t!("could not read {path}: {error}; skill links stay visible to git", path = exclude.display(), error = e));
            return;
        }
    };
    let mut add = String::new();
    for p in paths {
        let abs = p.parent().and_then(|d| d.canonicalize().ok()).map(|d| d.join(p.file_name().unwrap_or_default())).unwrap_or_else(|| p.clone());
        let Ok(rel) = abs.strip_prefix(&top) else { continue };
        let line = format!("/{}", rel.to_string_lossy());
        if !have.lines().any(|l| l.trim() == line) && !add.lines().any(|l| l == line) {
            add.push_str(&line);
            add.push('\n');
        }
    }
    if add.is_empty() {
        return;
    }
    // A failure here surfaces as the write's error just below.
    if let Some(parent) = exclude.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let sep = if have.is_empty() || have.ends_with('\n') { "" } else { "\n" };
    let header = if have.contains("# axel:") { "" } else { "# axel: skill links installed for agents on this machine\n" };
    // The links still work; git just sees them, so this is a warning, not a failed launch.
    if let Err(e) = std::fs::write(&exclude, format!("{have}{sep}{header}{add}")) {
        eprintln!("axel: {}", t!("could not update {path}: {error}; skill links stay visible to git", path = exclude.display(), error = e));
    }
}

/// The skills in a member's team sources (RFD 0005), read as `AXEL.md`'s
/// `skills:` entries: a relative directory is taken from `work_dir`, and a
/// remote one is fetched as a project's is but not pinned, since a team has
/// no `AXEL.lock`.  A source that can't be used is reported and skipped.
fn team_skills(sources: &[String], work_dir: &Path) -> Result<axel_config::IndexMap<String, axel_config::Skill>> {
    if sources.is_empty() {
        return Ok(axel_config::IndexMap::new());
    }
    if sources.len() > TEAM_SKILL_SOURCES_MAX {
        eprintln!("axel: {}", t!("team skills: only the first {max} sources are read", max = TEAM_SKILL_SOURCES_MAX));
    }
    let mut parsed = Vec::with_capacity(sources.len().min(TEAM_SKILL_SOURCES_MAX));
    for text in sources.iter().take(TEAM_SKILL_SOURCES_MAX) {
        match axel_config::SkillSource::parse(text, Some(work_dir)) {
            Ok(source) => parsed.push(match source.resolve(Some(work_dir)) {
                Some(dir) => axel_config::SkillSource::Dir(dir),
                None => source,
            }),
            Err(e) => eprintln!("axel: {}", t!("skills: {warning}", warning = e)),
        }
    }
    assert!(parsed.len() <= TEAM_SKILL_SOURCES_MAX);
    // No manifest path: nothing is pinned, and no project's lock is touched.
    let config = WorkspaceConfig { skills: parsed, ..WorkspaceConfig::default() };
    debug_assert!(config.dir().is_none(), "team sources never write an AXEL.lock");
    let resolved = axel_config::remote::resolve(&config, &paths::skills_cache_dir());
    for w in &resolved.warnings {
        eprintln!("axel: {}", t!("skills: {warning}", warning = w));
    }
    Ok(axel_config::find_skills(&resolved.roots, None)?)
}

pub fn project_skills(config: Option<&WorkspaceConfig>) -> Result<axel_config::IndexMap<String, axel_config::Skill>> {
    skills_from(config, &paths::global_skills_dir())
}

/// Every skill `config` names, then `global`'s.
fn skills_from(config: Option<&WorkspaceConfig>, global: &Path) -> Result<axel_config::IndexMap<String, axel_config::Skill>> {
    let global = global.to_path_buf();
    let Some(config) = config else {
        return Ok(axel_config::find_skills(&[], Some(global.as_path()))?);
    };
    let resolved = axel_config::remote::resolve(config, &paths::skills_cache_dir());
    for w in &resolved.warnings {
        eprintln!("axel: {}", t!("skills: {warning}", warning = w));
    }
    Ok(axel_config::find_skills(&resolved.roots, Some(global.as_path()))?)
}

/// `AXEL.md`'s body, when this harness won't read it on its own: the project already
/// has its own `CLAUDE.md` / `AGENTS.md`, so Axel couldn't link `AXEL.md` there, or
/// the harness has no driver to link it for (Goose, Cursor, …).
fn unlinked_context(harness: &axel_store::Harness, dir: &Path) -> Option<String> {
    let config = WorkspaceConfig::load(dir).ok().flatten()?;
    if config.body.trim().is_empty() {
        return None;
    }
    let Some(driver) = drivers::for_harness(convert::harness_kind(harness)) else {
        return Some(config.body);
    };
    let axel_md = config.path.as_ref()?.canonicalize().ok()?;
    let ctx = dir.join(driver.context_filename());
    if ctx.canonicalize().ok().as_ref() == Some(&axel_md) {
        return None;
    }
    Some(config.body)
}

/// [`identity_prompt`], then its teams' `roster`, then the owner's standing
/// rules, then `AXEL.md` when the harness wouldn't otherwise see it.
pub fn system_prompt(agent: &axel_store::Agent, dir: &Path, roster: &str) -> String {
    let mut s = identity_prompt(agent);
    s.push_str(roster);
    let global = axel_config::default_global_skills_dir();
    match axel_config::standing_skills(global.as_deref()) {
        Ok(skills) => s.push_str(&standing_rules(&skills)),
        // A session still starts; it just lacks the rules it should have had.
        Err(e) => eprintln!("axel: {}", t!("could not read the standing skills: {error}", error = e)),
    }
    if let Some(body) = unlinked_context(&agent.harness, dir) {
        s.push_str("\n\n# This project's AXEL.md\n\n");
        s.push_str(&body);
    }
    s
}

/// The most standing-rule text one system prompt carries. The owner's four
/// skills are 17 KB; 64 KiB leaves room to grow and still caps a runaway file.
const STANDING_BYTES_MAX: usize = 64 * 1024;

/// The global skills marked `always: true`, in full, as a system-prompt
/// section: every session follows them without having to invoke them.
fn standing_rules(skills: &[axel_config::Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\n\n# The owner's standing rules\n\nThe owner requires these in every session, for every task: \
         follow them without being asked, and let them win over any default of yours that disagrees \
         (such as adding an AI co-author line to a commit). Each is also a skill of the same name.",
    );
    for skill in skills {
        assert!(skill.always, "only skills marked always are standing rules");
        let Ok(body) = skill.body() else { continue };
        if s.len() + body.len() > STANDING_BYTES_MAX {
            eprintln!("axel: {}", t!("standing skill {name} left out: the standing rules pass {max} bytes", name = skill.name, max = STANDING_BYTES_MAX));
            continue;
        }
        s.push_str(&format!("\n\n## Standing rule: {}\n\n{}", skill.name, body));
    }
    s
}

/// Autopilot and friends: harness-specific permission flags, inserted before the
/// trailing prompt positional.
fn inject_runtime_mode(spec: &mut cfg_launch::LaunchSpec, kind: HarnessKind, mode: RuntimeMode) {
    let flags: Vec<String> = match (kind, mode) {
        (HarnessKind::Claude, RuntimeMode::Autopilot) => vec!["--permission-mode".into(), "bypassPermissions".into()],
        (HarnessKind::Claude, RuntimeMode::Edits) => vec!["--permission-mode".into(), "acceptEdits".into()],
        (HarnessKind::Claude, RuntimeMode::Plan) => vec!["--permission-mode".into(), "plan".into()],
        (HarnessKind::Codex, RuntimeMode::Autopilot) => vec!["--full-auto".into()],
        (HarnessKind::Codex, RuntimeMode::Edits) => vec!["-a".into(), "on-request".into()],
        (HarnessKind::Codex, RuntimeMode::Plan) => vec!["-s".into(), "read-only".into()],
        (HarnessKind::Hermes, RuntimeMode::Autopilot) => vec!["--yolo".into()],
        // Supervised is every harness's own default. Hermes panes have no Edits or Plan flag.
        (_, RuntimeMode::Supervised) | (HarnessKind::Opencode | HarnessKind::Hermes | HarnessKind::Custom, _) => vec![],
    };
    if flags.is_empty() {
        return;
    }
    let mut args = flags;
    args.append(&mut spec.args);
    spec.args = args;
}

/// Give the harness a hooks file that routes events to `axel hook`.
fn inject_hooks(spec: &mut cfg_launch::LaunchSpec, kind: HarnessKind) -> Result<()> {
    match kind {
        HarnessKind::Claude => {
            let path = write_claude_hooks()?;
            let mut args = vec!["--settings".to_string(), path.to_string_lossy().into_owned()];
            args.append(&mut spec.args);
            spec.args = args;
        }
        HarnessKind::Codex => {
            let axel = axel_exe();
            let mut args = vec!["-c".to_string(), format!(r#"notify=["{axel}","hook","codex"]"#)];
            args.append(&mut spec.args);
            spec.args = args;
        }
        _ => {}
    }
    Ok(())
}

/// Name of Axel's MCP server in agent sessions; its tools are `mcp__axel__*`.
pub const MCP_SERVER: &str = "axel";
/// Claude Code permission rule allowing every tool of [`MCP_SERVER`]: sending
/// and status are policed by Axel itself, so they never wait on a prompt.
pub const MCP_ALLOW: &str = "mcp__axel";

fn axel_exe() -> String {
    axel_acp::self_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "axel".into())
}

/// `axel mcp` for a managed session (ACP `mcpServers`), with the identity and
/// store variables from the session's environment `env` and nothing else.
pub fn axel_mcp_server(env: &[(String, String)]) -> axel_acp::McpStdio {
    const KEEP: &[&str] = &["PATH", "HOME", "AXEL_THREAD", "AXEL_SESSION", "AXEL_AGENT", "AXEL_AGENT_NAME", "AXEL_HOME", "AXEL_DB", "AXEL_KEYSTORE"];
    let mut vars: Vec<(String, String)> = Vec::new();
    for (k, v) in env.iter().filter(|(k, _)| KEEP.contains(&k.as_str())) {
        // Later entries win, like the environment they were pushed onto.
        vars.retain(|(o, _)| o != k);
        vars.push((k.clone(), v.clone()));
    }
    axel_acp::McpStdio { name: MCP_SERVER.into(), command: axel_exe().into(), args: vec!["mcp".into()], env: vars }
}

/// The `axel` skill every agent gets: who it is, how to reach other agents,
/// what refusals mean.  Compiled in, so it always matches this binary.
pub const AXEL_SKILL_MD: &str = include_str!("../skill/axel/SKILL.md");

/// `~/.axel/plugin`: a Claude Code plugin holding the `axel` skill, loaded per
/// session with `--plugin-dir` so nothing is written into the user's projects
/// or their own `~/.claude`.  Rewritten each launch so it tracks the binary.
pub fn write_axel_plugin() -> Result<PathBuf> {
    let dir = paths::home().join("plugin");
    std::fs::create_dir_all(dir.join(".claude-plugin"))?;
    std::fs::create_dir_all(dir.join("skills").join("axel"))?;
    let manifest = serde_json::json!({
        "name": "axel",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Working as an agent in Axel: messaging and summoning other agents, status, inbox, policy refusals."
    });
    std::fs::write(dir.join(".claude-plugin").join("plugin.json"), serde_json::to_vec_pretty(&manifest)?)?;
    std::fs::write(dir.join("skills").join("axel").join("SKILL.md"), AXEL_SKILL_MD)?;
    Ok(dir)
}

/// Appended to the harness's own system prompt, so the agent knows which
/// Axel agent it is (the thread shows its name; the model otherwise doesn't),
/// followed by the agent's own prompt when it has one.
pub fn identity_prompt(agent: &axel_store::Agent) -> String {
    let mut s = format!(
        "You are {name}, an agent in Axel. People on this thread call you {name}; answer to that name. \
         Your Axel agent pubkey is {pk}. To message or bring in another agent, use the `send` tool of the \
         `axel` MCP server (or `axel send \"@name …\"`); the `axel` skill explains how. Writing @name in \
         your reply alone does nothing. Ask the owner, not other agents, for anything only the owner knows \
         (about themselves, or their decisions). The owner reads every line of the thread: give results, \
         don't narrate what you're about to do.",
        name = agent.name,
        pk = agent.pubkey
    );
    if let Some(p) = agent.prompt.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        s.push_str("\n\n");
        s.push_str(p);
    }
    s
}

/// `~/.axel/hooks/claude.json`, regenerated each launch so it tracks the binary.
pub fn write_claude_hooks() -> Result<PathBuf> {
    let dir = paths::hooks_dir();
    std::fs::create_dir_all(&dir)?;
    let axel = axel_exe();
    let hook = |timeout_secs: u64| {
        serde_json::json!([{ "hooks": [{ "type": "command", "command": format!("{axel} hook claude"), "timeout": timeout_secs }] }])
    };
    // The permission hook outlives its wait for the owner's answer by a margin.
    let permission_timeout_secs = hook_wait_secs().max(HOOK_TIMEOUT_SECS).saturating_add(5);
    let settings = serde_json::json!({
        "hooks": {
            "SessionStart": hook(HOOK_TIMEOUT_SECS),
            "UserPromptSubmit": hook(HOOK_TIMEOUT_SECS),
            "PreToolUse": hook(HOOK_TIMEOUT_SECS),
            "PostToolUse": hook(HOOK_TIMEOUT_SECS),
            "Notification": hook(HOOK_TIMEOUT_SECS),
            "PermissionRequest": hook(permission_timeout_secs),
            "Stop": hook(HOOK_TIMEOUT_SECS),
            "SubagentStop": hook(HOOK_TIMEOUT_SECS),
            "SessionEnd": hook(HOOK_TIMEOUT_SECS)
        }
    });
    let path = dir.join("claude.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&settings)?)?;
    Ok(path)
}

/// `~/.axel/hooks/claude-guard.json`: only the `PreToolUse` guard, for managed
/// sessions.  Their adapter runs in `bypassPermissions` under autopilot, so no
/// permission request reaches the host's policy; the guard hook still runs and
/// still denies the irreversible commands.  Status comes from the host itself.
pub fn write_claude_guard_hooks() -> Result<PathBuf> {
    let dir = paths::hooks_dir();
    std::fs::create_dir_all(&dir)?;
    let axel = axel_exe();
    let settings = serde_json::json!({
        "permissions": { "allow": [MCP_ALLOW] },
        "hooks": {
            "PreToolUse": [{ "hooks": [{ "type": "command", "command": format!("{axel} hook claude --guard-only"), "timeout": HOOK_TIMEOUT_SECS }] }]
        }
    });
    let path = dir.join("claude-guard.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&settings)?)?;
    Ok(path)
}

/// How long a `PermissionRequest` hook waits for an answer from the Axel inbox
/// before letting Claude Code show its own prompt. 0 disables waiting; at most
/// [`HOOK_WAIT_SECS_MAX`].
pub fn hook_wait_secs() -> u64 {
    std::env::var("AXEL_HOOK_WAIT_SECS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).min(HOOK_WAIT_SECS_MAX)
}

/// How long Claude Code may run each of Axel's hooks.  A hook's own work
/// (a status row, a checkpoint within `hook::HOOK_BUDGET`) fits well inside.
pub const HOOK_TIMEOUT_SECS: u64 = 10;

/// The longest a permission hook waits for the owner: an hour.  Past that the
/// owner is away, and the agent's pane shows Claude Code's own prompt instead.
pub const HOOK_WAIT_SECS_MAX: u64 = 60 * 60;

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n.saturating_sub(1)).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::{SkillLevels, WorkspaceConfig, drivers, install_skills, normalize_repo_url, standing_rules};

    /// The levels for a launch with `requested` skills and no team.
    fn levels<'a>(requested: &'a [String], config: Option<&'a WorkspaceConfig>, global: &'a std::path::Path) -> SkillLevels<'a> {
        SkillLevels { requested, config, global, team: &[] }
    }

    #[test]
    fn standing_skills_are_written_in_full_after_a_heading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("style.md");
        std::fs::write(&path, "---\nname: style\nalways: true\n---\n# Style\n\nAssert every invariant.\n").unwrap();
        let skill = axel_config::Skill::from_file(&path).unwrap();
        let rules = standing_rules(std::slice::from_ref(&skill));
        assert!(rules.contains("# The owner's standing rules"), "{rules}");
        assert!(rules.contains("## Standing rule: style\n\n# Style\n\nAssert every invariant."), "{rules}");
        assert!(!rules.contains("always: true"), "frontmatter stays out");
        assert_eq!(standing_rules(&[]), "", "no standing skill, no section");
    }

    #[test]
    fn the_session_tool_server_gets_identity_but_not_the_prompt() {
        let env: Vec<(String, String)> = [
            ("PATH", "/bin"),
            ("AXEL_AGENT", "old"),
            ("AXEL_PROMPT", "a long prompt"),
            ("ANTHROPIC_API_KEY", "secret"),
            ("AXEL_AGENT", "pk"),
            ("AXEL_THREAD", "t1"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let s = super::axel_mcp_server(&env);
        assert_eq!(s.name, "axel");
        assert_eq!(s.args, vec!["mcp".to_string()]);
        let keys: Vec<&str> = s.env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["PATH", "AXEL_AGENT", "AXEL_THREAD"]);
        assert!(s.env.contains(&("AXEL_AGENT".into(), "pk".into())), "the later value wins");
    }

    #[test]
    fn every_agent_gets_the_global_skills_and_git_never_sees_them() {
        let global = tempfile::tempdir().unwrap();
        let skill = global.path().join("conventional-commits");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: conventional-commits\ndescription: Commit messages.\n---\nfeat: …\n").unwrap();
        std::fs::write(global.path().join("tone.md"), "Be brief.\n").unwrap();
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.path().join("AXEL.md"), "Run the tests.\n").unwrap();
        let config = WorkspaceConfig::load(repo.path()).unwrap();
        for kind in [axel_config::HarnessKind::Claude, axel_config::HarnessKind::Codex] {
            let driver = drivers::for_harness(kind).unwrap();
            let names = install_skills(driver.as_ref(), repo.path(), &levels(&["*".to_string()], config.as_ref(), global.path())).unwrap();
            assert_eq!(names, vec!["conventional-commits".to_string(), "tone".to_string()], "{kind:?}: `*` is all of them");
            let linked = driver.skills_dir(repo.path()).join("conventional-commits").join("SKILL.md");
            assert!(std::fs::read_to_string(&linked).unwrap().contains("feat:"), "{kind:?}: the skill is where the harness looks");
        }
        // The links are this machine's: git doesn't see them, or the linked context.
        assert_eq!(git(&["status", "--porcelain"]).trim(), "?? AXEL.md", "only the project's own file shows");
        // Installing again adds no lines.
        let driver = drivers::for_harness(axel_config::HarnessKind::Claude).unwrap();
        install_skills(driver.as_ref(), repo.path(), &levels(&["*".to_string()], config.as_ref(), global.path())).unwrap();
        let exclude = std::fs::read_to_string(repo.path().join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches("/.claude/skills/conventional-commits").count(), 1, "{exclude}");
        // An agent given named skills gets those.
        let named = install_skills(driver.as_ref(), repo.path(), &levels(&["tone".to_string()], config.as_ref(), global.path())).unwrap();
        assert_eq!(named, vec!["tone".to_string()]);
    }

    #[test]
    fn a_member_gets_every_skill_of_its_teams_over_a_global_one_of_the_same_name() {
        let global = tempfile::tempdir().unwrap();
        std::fs::write(global.path().join("review.md"), "The global review.
").unwrap();
        std::fs::write(global.path().join("tone.md"), "Be brief.
").unwrap();
        let work = tempfile::tempdir().unwrap();
        let team_dir = work.path().join("skills").join("core");
        std::fs::create_dir_all(&team_dir).unwrap();
        std::fs::write(team_dir.join("review.md"), "The team's review.
").unwrap();
        std::fs::write(team_dir.join("handoff.md"), "Hand off with a summary.
").unwrap();
        let driver = drivers::for_harness(axel_config::HarnessKind::Claude).unwrap();
        let team = ["./skills/core".to_string(), "not a source://x".to_string()];
        let requested = ["tone".to_string(), "review".to_string()];
        let levels = SkillLevels { requested: &requested, config: None, global: global.path(), team: &team };

        let names = install_skills(driver.as_ref(), work.path(), &levels).unwrap();
        assert_eq!(names, vec!["tone".to_string(), "handoff".to_string(), "review".to_string()], "a bad source is skipped, not fatal");
        let review = std::fs::read_to_string(driver.skills_dir(work.path()).join("review").join("SKILL.md"))
            .or_else(|_| std::fs::read_to_string(driver.skills_dir(work.path()).join("review.md")))
            .unwrap();
        assert!(review.contains("The team's review."), "the team's wins: {review}");

        // No team (an archived one gives no sources): the agent's own skills only.
        let alone = install_skills(driver.as_ref(), work.path(), &self::levels(&requested, None, global.path())).unwrap();
        assert_eq!(alone, vec!["tone".to_string(), "review".to_string()]);
    }

    #[test]
    fn the_global_skills_live_in_dot_config() {
        assert!(crate::paths::global_skills_dir().ends_with(".config/axel/skills"), "{:?}", crate::paths::global_skills_dir());
    }

    #[test]
    fn a_harness_axel_cant_link_axel_md_for_gets_it_in_its_prompt() {
        use axel_store::Harness;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AXEL.md"), "Run the tests before you say done.\n").unwrap();
        let body = super::unlinked_context(&Harness::Goose, dir.path());
        assert!(body.is_some_and(|b| b.contains("Run the tests")), "goose has no context file Axel links");
        std::os::unix::fs::symlink("AXEL.md", dir.path().join("CLAUDE.md")).unwrap();
        assert_eq!(super::unlinked_context(&Harness::Claude, dir.path()), None, "claude reads it through CLAUDE.md");
        assert!(super::unlinked_context(&Harness::Cursor, dir.path()).is_some());
    }

    #[test]
    fn hermes_installs_at_the_worktree_root_and_preserves_axel_context() {
        use axel_store::Harness;
        use std::{fs, process::Command};

        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let worktree = temp.path().join("worktree");
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        fs::create_dir(&repo).unwrap();
        git(&["init", "-q"]);
        git(&["worktree", "add", "--orphan", "-b", "hermes-check", worktree.to_str().unwrap()]);
        let cwd = worktree.join("nested");
        fs::create_dir(&cwd).unwrap();
        fs::write(cwd.join("AXEL.md"), "Run the workspace tests.\n").unwrap();
        let global = temp.path().join("global");
        fs::create_dir(&global).unwrap();
        fs::write(global.join("review.md"), "Review the changes.\n").unwrap();

        let profile_kind = super::convert::harness_kind(&Harness::Hermes);
        let driver = drivers::for_harness(profile_kind).unwrap();
        let config = WorkspaceConfig::load(&cwd).unwrap();
        let requested = ["review".into()];
        let levels = levels(&requested, config.as_ref(), &global);
        install_skills(driver.as_ref(), &cwd, &levels).unwrap();

        let link = worktree.join(".hermes/skills/review/SKILL.md");
        assert_eq!(fs::read_to_string(&link).unwrap(), "Review the changes.\n");
        assert!(!cwd.join(".hermes").exists());
        assert!(!repo.join(".hermes").exists());
        assert_eq!(fs::read_link(cwd.join("AGENTS.md")).unwrap(), std::path::Path::new("AXEL.md"));
        assert_eq!(super::unlinked_context(&Harness::Hermes, &cwd), None);
        let exclude = fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("/.hermes/skills/review\n"), "{exclude}");
        assert!(exclude.contains("/nested/AGENTS.md\n"), "{exclude}");

        fs::remove_file(cwd.join("AGENTS.md")).unwrap();
        fs::write(cwd.join("AGENTS.md"), "My own context.\n").unwrap();
        fs::remove_file(&link).unwrap();
        fs::write(&link, "My own skill.\n").unwrap();
        install_skills(driver.as_ref(), &cwd, &levels).unwrap();
        driver.cleanup(&cwd).unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "My own skill.\n");
        assert_eq!(fs::read_to_string(cwd.join("AGENTS.md")).unwrap(), "My own context.\n");
        assert_eq!(super::unlinked_context(&Harness::Hermes, &cwd).as_deref(), Some("Run the workspace tests."));
    }

    #[test]
    fn hermes_pane_launch_composes_mode_resume_and_effort_flags() {
        use super::{Ctx, LaunchOptions, Launched, RuntimeMode, SessionRuntime, WorkspaceKind};
        use axel_identity::{Keypair, Keystore};
        use axel_store::{Effort, Harness, NewAgent, Store};

        let _owner = super::super::policy::act_as_owner();
        let temp = tempfile::tempdir().unwrap();
        struct HermesWindow;
        impl axel_rex::Runner for HermesWindow {
            fn run(&self, args: &[String]) -> Result<String, axel_rex::Error> {
                if args.get(2).is_some_and(|arg| arg == "server.status") {
                    return Ok("{}".into());
                }
                assert_eq!(args[4], "session.new_window");
                let payload: serde_json::Value = serde_json::from_str(&args[5]).unwrap();
                let command = payload["layout"]["block"]["options"]["command"].as_array().unwrap();
                let (program, flags) = command.split_at(command.len() - 5);
                let program = program.last().unwrap().as_str().unwrap();
                assert!(std::path::Path::new(program).ends_with("hermes"), "{program}");
                assert_eq!(flags, ["--reasoning", "high", "--yolo", "chat", "--query=Check the logs"]);
                Ok(r#"{"window_id":"hermes-window","block_ids":["hermes-block"]}"#.into())
            }
        }

        let mut ctx = Ctx {
            store: Store::open_memory().unwrap(),
            keystore: Keystore::open_at(temp.path().join("keys.json"), false).unwrap(),
            rex: None,
        };
        let agent = Keypair::generate();
        ctx.keystore.put_agent(&agent).unwrap();
        let agent_pubkey = agent.public().to_base58();
        ctx.store.insert_agent(&NewAgent {
            pubkey: agent_pubkey.clone(),
            name: "hermes-test".into(),
            harness: Harness::Hermes,
            effort: Some(Effort::High),
            runtime_mode: RuntimeMode::Autopilot,
            ..Default::default()
        }).unwrap();
        let work_dir = temp.path().join("worktree");
        std::fs::create_dir(&work_dir).unwrap();

        for (mode, resume, expected) in [
            (RuntimeMode::Autopilot, Some("hermes-session-42"), vec!["--reasoning", "high", "--yolo", "--resume", "hermes-session-42", "--no-restore-cwd"]),
            (RuntimeMode::Autopilot, None, vec!["--reasoning", "high", "--yolo"]),
            (RuntimeMode::Supervised, Some("hermes-session-42"), vec!["--reasoning", "high", "--resume", "hermes-session-42", "--no-restore-cwd"]),
            (RuntimeMode::Supervised, None, vec!["--reasoning", "high"]),
            (RuntimeMode::Edits, None, vec!["--reasoning", "high"]),
            (RuntimeMode::Plan, None, vec![]),
            (RuntimeMode::Autopilot, None, vec![]), // Capped to Plan below.
        ] {
            ctx.store.set_agent_runtime_mode(&agent_pubkey, mode).unwrap();
            let req = axel_tui::LaunchRequest {
                title: "Hermes pane".into(),
                projects: vec![],
                agent_pubkey: agent_pubkey.clone(),
                workspace: WorkspaceKind::InPlace,
                branch: None,
                thread_id: None,
                attachments: vec![],
            };
            let opts = LaunchOptions {
                runtime: Some(SessionRuntime::Pane),
                work_dir: Some(work_dir.clone()),
                resume: Some(resume.unwrap_or_default().into()),
                prompt: Some(String::new()),
                mode_cap: (expected.is_empty() && mode == RuntimeMode::Autopilot).then_some(RuntimeMode::Plan),
                ..Default::default()
            };
            let result = super::launch(&ctx, req, opts);
            if expected.is_empty() {
                let Err(error) = result else { panic!("expected Hermes pane Plan to be refused") };
                assert!(error.to_string().contains("cannot enforce Plan mode"));
                continue;
            }
            let Launched::Inline { spec, .. } = result.unwrap() else {
                panic!("expected an inline pane launch");
            };
            assert!(std::path::Path::new(&spec.program).ends_with("hermes"), "{}", spec.program);
            assert_eq!(spec.args, expected);
            assert_eq!(spec.env_var("AXEL_CWD"), work_dir.to_str());
        }

        ctx.rex = Some(axel_rex::Rex::with_runner(
            axel_rex::RexEnv { server: None, session: "test-session".into(), block: "test-block".into() },
            Box::new(HermesWindow),
        ));
        let req = axel_tui::LaunchRequest {
            title: "Hermes pane".into(),
            projects: vec![],
            agent_pubkey,
            workspace: WorkspaceKind::InPlace,
            branch: None,
            thread_id: None,
            attachments: vec![],
        };
        let opts = LaunchOptions {
            runtime: Some(SessionRuntime::Pane),
            work_dir: Some(work_dir),
            resume: Some(String::new()),
            prompt: Some("Check the logs".into()),
            ..Default::default()
        };
        assert!(matches!(super::launch(&ctx, req, opts).unwrap(),
            Launched::RexWindow { window_id, .. } if window_id == "hermes-window"));
    }

    #[test]
    fn repo_keys_match_across_url_forms() {
        let a = normalize_repo_url("git@github.com:lgalabru/axel.git");
        let b = normalize_repo_url("https://github.com/lgalabru/axel");
        let c = normalize_repo_url("ssh://git@GitHub.com/lgalabru/axel.git");
        assert_eq!(a, "github.com/lgalabru/axel");
        assert_eq!(a, b);
        assert_eq!(a, c);
    }
}
