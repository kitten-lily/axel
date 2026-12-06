//! Remote hosts: machines that run agents for this one (`axel host`), and
//! replication with them (`axel sync`).
//!
//! The laptop drives everything over SSH: each call runs `axel host rpc` on
//! the host with one JSON request on stdin and one JSON reply on stdout,
//! sharing one SSH connection (ControlMaster).  The host keeps its own store;
//! the two exchange envelopes (signed, so a replica can't forge the other's)
//! and the conversation items of the sessions the host runs.
//!
//! Agents' private keys never leave home.  Starting a remote job, the host
//! makes a key for that job and the agent signs a delegation to it for that
//! one thread, for [`DELEGATION_SECS`]; the host signs the session's events
//! with the job key plus the delegation, and every replica attributes them
//! to the agent.
//!
//! Code travels by git over the same SSH connection: the laptop pushes a
//! snapshot commit of its working tree (uncommitted and untracked files
//! included, ignored ones not) into a bare repo on the host; the job works
//! in a worktree on `axel/<thread>-<agent>`; syncing fetches that branch,
//! and a snapshot of the host's uncommitted work, back.
//!
//! A Claude session can also move between this machine and a host
//! (`axel session move`): the session stops, its code and its Claude
//! conversation file travel, and a new session on the same thread resumes
//! that conversation where the other one stopped.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use axel_i18n::t;
use axel_acp::socket;
use axel_inbox::Envelope;
use axel_store::{OwnerRecords, Environment, ItemChange, SessionState, SyncStream};
use serde::{Deserialize, Serialize};

use super::{Ctx, launch};
use crate::paths;

/// How long a remote job may sign for its agent.
pub const DELEGATION_SECS: u64 = 7 * 24 * 3600;
/// Batch size for event and item transfers.
const BATCH: usize = 500;
/// `PATH` on the host: non-interactive SSH sessions get only the system dirs.
const REMOTE_PATH: &str = "/opt/homebrew/bin:/opt/homebrew/sbin:$HOME/.local/bin:$HOME/.local/share/mise/shims:$HOME/.asdf/shims:$HOME/.volta/bin:$HOME/.cargo/bin:/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
/// The Rex CLI inside the Rex app bundle, when `rex` isn't on `PATH`.
#[cfg(target_os = "macos")]
const REX_IN_APP: &str = "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex";
/// The Rex session remote jobs run in, on the host.
const REX_SESSION: &str = "axel";

// ===================================================================== ssh

fn ssh_opts() -> Vec<String> {
    // Unix socket paths are short (104 bytes on macOS); `%C` adds 40.
    let mut dir = paths::home().join("ssh");
    if dir.as_os_str().len() > 60 {
        // SAFETY: getuid can't fail.
        dir = PathBuf::from(format!("/tmp/axel-ssh-{}", unsafe { libc::getuid() }));
    }
    if std::fs::create_dir_all(&dir).is_ok() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-o".into(),
        "ServerAliveInterval=15".into(),
        "-o".into(),
        "ControlMaster=auto".into(),
        "-o".into(),
        format!("ControlPath={}/%C", dir.display()),
        "-o".into(),
        "ControlPersist=600".into(),
    ]
}

/// `ssh` as a single string, for `GIT_SSH_COMMAND`.
fn ssh_command_line() -> String {
    let mut s = ssh_program();
    for o in ssh_opts() {
        s.push(' ');
        s.push_str(&shell_quote(&o));
    }
    s
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_=./:%@,+".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The ssh program: `ssh`, or `$AXEL_SSH` when set.  The override lets the
/// tests stand a local directory in for another machine, and lets a user
/// put a wrapper of their own in front of ssh.
fn ssh_program() -> String {
    std::env::var("AXEL_SSH").ok().filter(|p| !p.trim().is_empty()).unwrap_or_else(|| "ssh".into())
}

/// Run `remote_cmd` (a shell command line) on `target`, feeding `stdin`.
fn ssh(target: &str, remote_cmd: &str, stdin: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new(ssh_program())
        .args(ssh_opts())
        .arg(target)
        .arg(remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(t!("running ssh"))?;
    child.stdin.take().expect("stdin is piped above").write_all(stdin)?;
    // stderr drains on its own thread so a chatty remote can't block stdout.
    let mut stderr = child.stderr.take().expect("stderr is piped above");
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        // An unreadable stderr only loses the error's detail.  Past the
        // limit it is drained unread, so the remote never blocks on it.
        let _ = (&mut stderr).take(SSH_STDERR_BYTES_MAX).read_to_end(&mut buf);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        buf
    });
    let mut stdout = Vec::new();
    child.stdout.take().expect("stdout is piped above").take(RPC_MESSAGE_BYTES_MAX + 1).read_to_end(&mut stdout)?;
    if u64::try_from(stdout.len()).unwrap_or(u64::MAX) > RPC_MESSAGE_BYTES_MAX {
        // Already failing; whether the kill lands changes nothing.
        let _ = child.kill();
        let _ = child.wait();
        bail!("{}", t!("ssh {target}: reply larger than {max} bytes", target = target, max = RPC_MESSAGE_BYTES_MAX));
    }
    let status = child.wait()?;
    let stderr = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        bail!("ssh {target}: {}", String::from_utf8_lossy(&stderr).trim());
    }
    Ok(stdout)
}

/// The most one RPC request or reply may be.  The largest carry a batch of
/// [`BATCH`] events, or a session's Claude transcript and attachments, which
/// run to tens of megabytes for long sessions; past this it is a broken peer.
const RPC_MESSAGE_BYTES_MAX: u64 = 256 * 1024 * 1024;
/// The most of ssh's stderr kept for an error message.
const SSH_STDERR_BYTES_MAX: u64 = 64 * 1024;

/// `axel …` on the host, with a usable PATH and the file keystore (the
/// macOS keychain can't be unlocked from an SSH session).
///
/// `$AXEL_REMOTE_HOME` points the host's Axel at another home directory
/// (for trying things out without touching the host's real one).
fn remote_axel(args: &str) -> String {
    let home = std::env::var("AXEL_REMOTE_HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| format!(" AXEL_HOME={}", shell_quote(&h)))
        .unwrap_or_default();
    format!("env PATH=\"{REMOTE_PATH}\" AXEL_KEYSTORE=file{home} \"$HOME/.local/bin/axel\" {args}")
}

// ===================================================================== rpc

/// One request to a host.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Hello,
    PushEvents { events: Vec<Envelope> },
    PullEvents {
        cursor: i64,
        /// The owner the caller speaks for.  When it is this machine's owner
        /// too, the reply carries every owner record (profiles, instances);
        /// otherwise only device links.  Absent from older builds.
        #[serde(default)]
        owner: Option<String>,
    },
    PullItems { cursor: i64 },
    PrepareRepo { repo: String },
    /// Make a key for a job (the agent delegates to it).
    JobKey,
    /// Sign this machine's consent to `owner` linking it (RFD 0004).  Whoever
    /// can run this over SSH can already act as this machine's user.
    ConsentLink { owner: String },
    StartJob { job: Box<Job> },
    SessionCommand {
        session_id: String,
        cmd: socket::Command,
        /// The prompt's attachments, carried along (their paths are ours).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<FileBlob>,
    },
    StopSession { session_id: String },
    PauseSession { session_id: String, paused: bool },
    Snapshot { thread_id: String },
    /// A session's harness conversation, to resume it elsewhere.
    Transcript { session_id: String },
}

/// A host's reply.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Hello { environment_id: String, label: String, host_pubkey: String, version: String, missing: Vec<String> },
    Pushed { applied: usize },
    Events { events: Vec<(i64, Envelope)> },
    Items { changes: Vec<ItemChange> },
    Repo { path: String },
    JobKey { pubkey: String },
    Consent { device: String, consent: String },
    Started { session_id: String },
    Reply { reply: socket::Reply },
    Branches { branches: Vec<RemoteBranch> },
    Transcript { transcript: Option<Transcript> },
    Error { message: String },
}

/// A file sent along with a prompt (an attachment).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileBlob {
    pub name: String,
    /// Base64.
    pub data: String,
}

/// A Claude conversation file, so another machine can resume it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcript {
    /// Claude's session id (the file is `<id>.jsonl`).
    pub native_id: String,
    pub jsonl: String,
}

/// The agent a job runs as, as the host needs to know it (no key).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobAgent {
    pub pubkey: String,
    pub name: String,
    pub harness: axel_store::Harness,
    pub model: Option<String>,
    /// Its reasoning effort.  Absent from a build that predates it, and
    /// anything that is not a level this build knows, whatever its JSON
    /// type, both read as none: a job is never refused over it.
    #[serde(default, deserialize_with = "known_effort")]
    pub effort: Option<axel_store::Effort>,
    pub skills: Vec<String>,
    pub prompt: Option<String>,
    pub color: Option<axel_store::AgentColor>,
    pub auth_tag: Option<Vec<String>>,
    /// The profile it instantiates, so two owners' agents of one name stay
    /// apart here.  Absent from a build that predates profiles.
    #[serde(default)]
    pub profile_id: Option<String>,
}

fn known_effort<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<axel_store::Effort>, D::Error> {
    Ok(serde_json::Value::deserialize(d)?.as_str().and_then(|level| level.parse().ok()))
}

impl JobAgent {
    fn of(a: &axel_store::Agent) -> JobAgent {
        JobAgent {
            pubkey: a.pubkey.clone(),
            name: a.name.clone(),
            harness: a.harness.clone(),
            model: a.model.clone(),
            effort: a.effort,
            skills: a.skills.clone(),
            prompt: a.prompt.clone(),
            color: a.color,
            auth_tag: a.auth_tag.clone(),
            profile_id: Some(a.profile_id.clone()),
        }
    }

    fn insert_if_missing(&self, ctx: &Ctx, mode: axel_store::RuntimeMode) -> Result<()> {
        if ctx.store.agent_by_pubkey(&self.pubkey)?.is_none() {
            ctx.store.insert_agent(&axel_store::NewAgent {
                pubkey: self.pubkey.clone(),
                name: self.name.clone(),
                harness: self.harness.clone(),
                model: self.model.clone(),
                effort: self.effort,
                skills: self.skills.clone(),
                prompt: self.prompt.clone(),
                color: self.color,
                runtime_mode: mode,
                auth_tag: self.auth_tag.clone(),
                profile_id: self.profile_id.clone(),
                device: None,
            })?;
        }
        Ok(())
    }
}

/// Where a job works: a branch in the host's copy of a repo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobWorkspace {
    /// Directory name of the bare repo under `~/.axel/repos`.
    pub repo: String,
    /// The commit the job starts from (the laptop's working state).
    pub start: String,
    /// The branch the job works on.
    pub branch: String,
    /// Put the branch at `start` even if the host already has it: a moved
    /// session's newest work is on the laptop.
    #[serde(default)]
    pub reset: bool,
}

/// Everything a host needs to start an agent on a thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub thread_id: String,
    pub title: String,
    pub agent: JobAgent,
    /// The job's key on the host (from [`Request::JobKey`]).
    pub job_key: String,
    /// The agent's delegation to the job key, for this thread.
    pub delegation: Vec<String>,
    pub prompt: String,
    /// The agent that asked for this job, if any.
    pub from: Option<socket::Sender>,
    pub workspace: Option<JobWorkspace>,
    #[serde(default)]
    pub attachments: Vec<FileBlob>,
    /// Skill identities selected in the composer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<socket::SkillRef>,
    /// Resume this conversation instead of starting one (a moved session).
    #[serde(default)]
    pub resume: Option<Transcript>,
    /// The agent's policy, enforced on the host too.
    #[serde(default)]
    pub reach: axel_store::Reach,
    #[serde(default)]
    pub budget: axel_store::Budget,
    /// The agents it may reach, so `@name` resolves on the host.
    #[serde(default)]
    pub peers: Vec<JobAgent>,
    /// The host is another device of the agent's owner: it runs its own
    /// instance of the agent's profile, signing as itself, and `job_key`
    /// and `delegation` are empty (RFD 0004).
    #[serde(default)]
    pub instance: bool,
}

/// A job branch on the host, and a snapshot of its uncommitted work.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteBranch {
    pub branch: String,
    pub head: String,
    /// A commit of the worktree's uncommitted state, if it has any.
    pub wip: Option<String>,
}

fn call(host: &Environment, req: &Request) -> Result<Response> {
    let target = host.ssh_target.as_deref().with_context(|| t!("host {host} has no ssh target", host = host.label))?;
    let out = ssh(target, &remote_axel("host rpc"), &serde_json::to_vec(req)?)?;
    let resp: Response = serde_json::from_slice(&out)
        .with_context(|| t!("bad reply from {host}: {reply}", host = host.label, reply = String::from_utf8_lossy(&out).chars().take(300).collect::<String>()))?;
    if let Response::Error { message } = resp {
        bail!("{}: {message}", host.label);
    }
    Ok(resp)
}

/// `axel host rpc` (on the host): one request on stdin, one reply on stdout.
pub fn rpc_serve() -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin().take(RPC_MESSAGE_BYTES_MAX + 1).read_to_end(&mut input)?;
    let resp = if u64::try_from(input.len()).unwrap_or(u64::MAX) > RPC_MESSAGE_BYTES_MAX {
        Response::Error { message: format!("request larger than {RPC_MESSAGE_BYTES_MAX} bytes") }
    } else {
        rpc_reply(&input)
    };
    println!("{}", serde_json::to_string(&resp)?);
    Ok(())
}

fn rpc_reply(input: &[u8]) -> Response {
    match serde_json::from_slice::<Request>(input) {
        Ok(req) => handle(req).unwrap_or_else(|e| Response::Error { message: format!("{e:#}") }),
        Err(e) => Response::Error { message: format!("bad request: {e}") },
    }
}

fn handle(req: Request) -> Result<Response> {
    let ctx = Ctx::open()?;
    Ok(match req {
        Request::Hello => hello(&ctx)?,
        Request::PushEvents { events } => {
            let applied = ingest(&ctx, &events)?.iter().filter(|(_, r)| r.projected).count();
            Response::Pushed { applied }
        }
        Request::ConsentLink { owner } => {
            let owner: axel_identity::PublicKey = owner.parse()?;
            let key = ctx.owner()?;
            Response::Consent { device: key.public().to_base58(), consent: axel_identity::consent_to_link(&key, &owner) }
        }
        Request::PullEvents { cursor, owner } => pull_events(&ctx, cursor, owner.as_deref())?,
        Request::PullItems { cursor } => {
            let env = ctx.store.local_environment()?;
            Response::Items { changes: ctx.store.item_changes_since(&env.id, cursor, BATCH)? }
        }
        Request::PrepareRepo { repo } => {
            let path = repo_dir(&repo)?;
            if !path.join("HEAD").exists() {
                std::fs::create_dir_all(&path)?;
                git(&path, &["init", "--bare", "--quiet"])?;
            }
            Response::Repo { path: path.to_string_lossy().into_owned() }
        }
        Request::JobKey => {
            let kp = axel_identity::Keypair::generate();
            ctx.keystore.put_agent(&kp)?;
            Response::JobKey { pubkey: kp.public().to_base58() }
        }
        Request::StartJob { job } => Response::Started { session_id: start_job(&ctx, &job)? },
        Request::SessionCommand { session_id, cmd, files } => session_command(&ctx, &session_id, cmd, &files)?,
        Request::PauseSession { session_id, paused } => {
            let session = ctx.store.get_session(&session_id)?.context("no such session")?;
            if paused { super::process_control::pause(&ctx, &session)?; }
            else { super::process_control::resume(&ctx, &session)?; }
            Response::Reply { reply: socket::Reply::Ok }
        }
        Request::StopSession { session_id } => {
            if let Some(session) = ctx.store.get_session(&session_id)?
                && session.state == axel_store::SessionState::Paused
            { super::process_control::resume(&ctx, &session)?; }
            // A host that doesn't answer has already stopped, which is what was asked.
            if let Some(sock) = ctx.store.get_session(&session_id)?.and_then(|s| s.socket_path) {
                let _ = socket::send(&sock, &socket::Command::Stop);
            }
            Response::Reply { reply: socket::Reply::Ok }
        }
        Request::Snapshot { thread_id } => Response::Branches { branches: snapshot_branches(&thread_id)? },
        Request::Transcript { session_id } => {
            let s = ctx.store.get_session(&session_id)?.with_context(|| format!("no session {session_id}"))?;
            let transcript = match &s.harness_session_id {
                Some(id) => read_transcript(id, s.transcript_path.as_deref())?,
                None => None,
            };
            Response::Transcript { transcript }
        }
    })
}

/// Who this host is, and what it lacks to run agents.
/// Store envelopes from another machine.  Device links go first, so the
/// owner records after them are judged with them in place; then a profile,
/// team, instance or schedule is kept only from a key that speaks for this
/// machine's owner.  Another owner's records are never ours to keep: they
/// would put their agents in our lists, and our launcher.
///
/// One `append_all` for the whole batch, so the initial sync of a large home
/// replays every thread once, not once per agent it announces.
fn ingest(ctx: &Ctx, events: &[Envelope]) -> Result<Vec<(Envelope, axel_store::Appended)>> {
    let (links, rest): (Vec<Envelope>, Vec<Envelope>) = events.iter().cloned().partition(|e| e.kind == axel_store::kind::OWNER_DEVICE);
    let ordered: Vec<Envelope> = links.into_iter().chain(rest).collect();
    let my_key = ctx.owner()?.public().to_base58();
    // Asked right before each envelope is stored, so the links above it are
    // in place when an owner record's signer is resolved.
    let keep = |e: &Envelope| -> Result<bool, axel_store::Error> {
        if e.kind == axel_store::kind::OWNER_DEVICE || !axel_inbox::kind::is_owner_record(e.kind) {
            return Ok(true);
        }
        Ok(ctx.store.principal(&e.from)? == ctx.store.principal(&my_key)?)
    };
    let outcomes = ctx.store.append_all(&ordered, keep)?;
    assert_eq!(outcomes.len(), ordered.len(), "one outcome per envelope");
    let out: Vec<(Envelope, axel_store::Appended)> =
        ordered.into_iter().zip(outcomes).filter_map(|(e, outcome)| outcome.map(|o| (e, o))).collect();
    debug_assert!(out.len() <= events.len());
    Ok(out)
}

/// Every thread's envelopes after `cursor`, and the owner records the
/// caller may have.  What this machine changed is signed first, so it goes.
fn pull_events(ctx: &Ctx, cursor: i64, caller_owner: Option<&str>) -> Result<Response> {
    let me = ctx.store.principal(&ctx.owner()?.public().to_base58())?;
    let records = if caller_owner == Some(me.as_str()) {
        super::device::publish(ctx)?;
        OwnerRecords::All
    } else {
        OwnerRecords::Links
    };
    Ok(Response::Events { events: ctx.store.thread_events_since(cursor, None, records, BATCH)? })
}

fn hello(ctx: &Ctx) -> Result<Response> {
    let env = ctx.store.local_environment()?;
    // The Claude adapter is built into axel; node only matters to install Claude Code.
    let mut missing: Vec<String> = ["git", "claude"].into_iter().filter(|p| launch::which(p).is_none()).map(String::from).collect();
    if missing.iter().any(|m| m == "claude") && launch::which("node").is_none() {
        missing.push("node".into());
    }
    Ok(Response::Hello {
        environment_id: env.id,
        label: env.label,
        host_pubkey: ctx.owner()?.public().to_base58(),
        version: env!("CARGO_PKG_VERSION").into(),
        missing,
    })
}

/// Hand a composer command to a session running here, with its attachments
/// unpacked next to it.
fn session_command(ctx: &Ctx, session_id: &str, mut cmd: socket::Command, files: &[FileBlob]) -> Result<Response> {
    let s = ctx.store.get_session(session_id)?.with_context(|| format!("no session {session_id}"))?;
    if s.state == axel_store::SessionState::Paused {
        return Ok(Response::Reply { reply: socket::Reply::Error { message: "this agent is paused; resume it in thread controls".into() } });
    }
    if let socket::Command::Prompt { attachments, .. } = &mut cmd
        && !files.is_empty()
    {
        *attachments = unpack_files(&paths::home().join("attachments").join(session_id), files)?;
    }
    let sock = s.socket_path.context("its session host isn't running")?;
    Ok(Response::Reply { reply: socket::send(&sock, &cmd).context("its session host is unreachable")? })
}

// ================================================================== setup

/// `axel host add LABEL [--ssh TARGET]`: install Axel on the host, check
/// what it needs, and record it here.
pub fn add(label: &str, ssh_target: Option<&str>, install: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let reached = reach(label, ssh_target)?;
    adopt(&ctx, &reached, install)
}

/// A machine reached over SSH and running our version of Axel, which said
/// its key.  Nothing of ours is on it yet beyond that binary, and nothing
/// here records it: [`adopt`] does both, once the caller trusts it.
pub struct Reached {
    /// The machine as a host row would hold it, with the key it said it has.
    pub host: Environment,
    remote_label: String,
    remote_platform: String,
    missing: Vec<String>,
}

/// Reach `label` (over `ssh_target`, or the label itself), make sure it runs
/// this version of Axel, and ask its key.  The binary has to be there first:
/// it is what answers.  It is the same public build anyone can download, so
/// putting it on a machine we haven't verified yet gives nothing away.
pub fn reach(label: &str, ssh_target: Option<&str>) -> Result<Reached> {
    let target = ssh_target.unwrap_or(label);
    let remote_platform = place_binary(target)?;
    let mut host = Environment {
        id: String::new(),
        label: label.into(),
        rex_host_id: None,
        is_local: false,
        created_at: 0,
        ssh_target: Some(target.into()),
        host_pubkey: None,
    };
    let Response::Hello { environment_id, label: remote_label, host_pubkey, missing, .. } = call(&host, &Request::Hello)? else {
        bail!("{}", t!("unexpected reply to hello"));
    };
    assert!(!host_pubkey.is_empty(), "a host always says its key");
    host.id = environment_id;
    host.host_pubkey = Some(host_pubkey);
    Ok(Reached { host, remote_label, remote_platform, missing })
}

/// Give a reached machine what it needs to run our agents (our skills, and
/// with `install` its missing tools) and record it as a host.  Only once the
/// caller trusts it: the skills are ours, and a host row is trusted for sync.
pub fn adopt(ctx: &Ctx, reached: &Reached, install: bool) -> Result<()> {
    let host = &reached.host;
    let label = host.label.as_str();
    let target = host.ssh_target.as_deref().expect("a reached host has its ssh target");
    let host_pubkey = host.host_pubkey.as_deref().expect("a reached host said its key");
    let skills = paths::global_skills_dir();
    if skills.is_dir() {
        copy_dir(target, &skills)?;
        println!("{}", t!("copied your skills ({path})", path = skills.display()));
    }
    let mut missing = reached.missing.clone();
    if !missing.is_empty() && install {
        install_deps(target, &reached.remote_platform, &missing)?;
        if let Response::Hello { missing: m, .. } = call(host, &Request::Hello)? {
            missing = m;
        }
    }
    let rex_host = rex_host_label(label);
    ctx.store.put_host(&host.id, label, target, host_pubkey, rex_host.as_deref())?;
    println!("{}", t!("{label}: host key {key} ({remote})", label = label, key = host_pubkey, remote = reached.remote_label));
    if rex_host.is_some() {
        println!("{}", t!("Rex host {label}: remote jobs will run in its `{session}` session", label = label, session = REX_SESSION));
    }
    if missing.is_empty() {
        println!("{}", t!("ready. If Claude Code has never run on {target}, log in once: rex -S {label} run -- claude", target = target, label = label));
    } else {
        println!("{}", t!("missing on {target}: {missing}. Rerun with --install, or install them yourself.", target = target, missing = missing.join(", ")));
    }
    Ok(())
}

/// The release installer.  It checks each download's sha256, and its build
/// provenance when `gh` is logged in, before installing into `~/.local/bin`.
const INSTALLER_URL: &str = "https://axel.md/install";

/// Make `~/.local/bin/axel` on `target` an axel that can answer us: this
/// very binary on a machine of the same platform, else a release build.
/// Returns the remote `uname -sm` output.
fn place_binary(target: &str) -> Result<String> {
    let here = String::from_utf8(Command::new("uname").arg("-sm").output()?.stdout)?.trim().to_string();
    let there = String::from_utf8(ssh(target, "uname -sm", b"")?)?.trim().to_string();
    println!("{}", t!("{target}: {there}, reachable", target = target, there = there));
    if here == there {
        copy_binary(target)?;
    } else {
        place_release(target, &here, &there)?;
    }
    Ok(there)
}

/// Copy this binary to `~/.local/bin/axel` on `target`.
fn copy_binary(target: &str) -> Result<()> {
    let exe = std::fs::read(axel_acp::self_exe()?)?;
    ssh(
        target,
        "mkdir -p .local/bin && cat > .local/bin/axel.new && chmod +x .local/bin/axel.new && mv .local/bin/axel.new .local/bin/axel",
        &exe,
    )?;
    println!("{}", t!("installed axel {version} in ~/.local/bin", version = env!("CARGO_PKG_VERSION")));
    Ok(())
}

/// On a machine of another platform (Linux from a Mac, say) this binary
/// can't run.  Use the axel already there if it is our version; otherwise
/// install the release of our version.  When there is no such release (a
/// source build) and the machine already has an axel, use that one and say
/// the versions differ: the requests between versions only add fields.
fn place_release(target: &str, here: &str, there: &str) -> Result<()> {
    let ours = env!("CARGO_PKG_VERSION");
    let before = remote_version(target)?;
    if before.as_deref() == Some(ours) {
        println!("{}", t!("{target} already has axel {version}", target = target, version = ours));
        return Ok(());
    }
    let installer = install_release(target, ours);
    let after = remote_version(target)?;
    match (after, installer) {
        (Some(version), _) if version == ours => {
            println!("{}", t!("installed the axel {version} release in ~/.local/bin", version = ours));
            Ok(())
        }
        (Some(version), installer) => {
            let why = installer.err().map_or_else(|| t!("the installer put another version there").to_string(), |e| format!("{e:#}"));
            eprintln!(
                "{}",
                t!("{target}: using its axel {theirs}; this machine runs {ours}, which couldn't be installed there ({why})",
                    target = target, theirs = version, ours = ours, why = why)
            );
            Ok(())
        }
        (None, installer) => {
            let why = installer.err().map_or_else(|| t!("the installer left no axel that runs").to_string(), |e| format!("{e:#}"));
            bail!(
                "{}",
                t!("{target} is {there}, this machine is {here}: this binary won't run there, and installing axel {version} failed ({why}). Install axel there (curl -fsSL {url} | sh), then rerun.",
                    target = target, there = there, here = here, version = ours, why = why, url = INSTALLER_URL)
            )
        }
    }
}

/// Check that `version` is a 3-component release version (`MAJOR.MINOR.PATCH`)
/// safe to pass to the remote installer.  Pre-release, source-build, and
/// malformed versions return an error so [`place_release`] falls back to an
/// existing binary instead of panicking.
fn validate_release_version(version: &str) -> Result<()> {
    let mut parts = version.split('.');
    let is_digits = |seg: Option<&str>| seg.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    let valid = is_digits(parts.next()) && is_digits(parts.next()) && is_digits(parts.next()) && parts.next().is_none();
    if !valid {
        bail!("{}", t!("not a release version: {version}", version = version));
    }
    Ok(())
}

/// Run the release installer on `target` for `version`.  The script is
/// fetched whole before `sh` runs it, so a failed download fails here with
/// curl's error instead of piping nothing into `sh`, which exits 0.  The
/// caller still asks the installed binary its version afterwards.
fn install_release(target: &str, version: &str) -> Result<()> {
    validate_release_version(version)?;
    println!("{}", t!("{target}: installing the axel {version} release", target = target, version = version));
    ssh(
        target,
        &format!(
            "installer=$(curl -fsSL {INSTALLER_URL}) && printf '%s\\n' \"$installer\" | AXEL_INSTALL_DIR=\"$HOME/.local/bin\" sh -s -- {version}"
        ),
        b"",
    )?;
    Ok(())
}

/// The version `~/.local/bin/axel` on `target` reports, if one is there and
/// runs.  One of another platform doesn't run, and reads as none.
fn remote_version(target: &str) -> Result<Option<String>> {
    let out = ssh(target, "\"$HOME/.local/bin/axel\" --version 2>/dev/null || true", b"")?;
    let text = String::from_utf8_lossy(&out);
    let version = text.lines().next().and_then(|l| l.trim().strip_prefix("axel ")).map(str::trim);
    Ok(version.filter(|v| !v.is_empty()).map(String::from))
}

/// Commands to run on `target` to install `missing` tools.  Only macOS has a
/// predictable package manager (`brew`); other platforms bail with a hint
/// naming the host, platform, and missing tools.
fn install_plan(target: &str, remote_platform: &str, missing: &[String]) -> Result<Vec<&'static str>> {
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    if !remote_platform.starts_with("Darwin") {
        bail!(
            "{}",
            t!(
                "{target} ({platform}) is missing {missing}: install them with your system package manager or version manager, then rerun",
                target = target,
                platform = remote_platform,
                missing = missing.join(", ")
            )
        );
    }
    if missing.iter().any(|m| m == "git") {
        bail!("{}", t!("git is missing on {target}: install the Xcode command line tools there (xcode-select --install)", target = target));
    }
    let mut steps: Vec<&'static str> = Vec::new();
    if missing.iter().any(|m| m == "node") {
        steps.push("brew install node");
    }
    if missing.iter().any(|m| m == "claude") {
        steps.push("npm install -g @anthropic-ai/claude-code");
    }
    Ok(steps)
}

fn install_deps(target: &str, remote_platform: &str, missing: &[String]) -> Result<()> {
    for step in install_plan(target, remote_platform, missing)? {
        println!("{target}: {step}");
        ssh(target, &format!("env PATH=\"{REMOTE_PATH}\" {step}"), b"")?;
    }
    Ok(())
}

/// The Rex host whose label matches, if Rex knows one.
fn rex_host_label(label: &str) -> Option<String> {
    let out = Command::new("rex").args(["hosts", "list", "--json"]).output().ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let hosts = v.as_array().cloned().or_else(|| v.get("hosts").and_then(|h| h.as_array()).cloned())?;
    // `{"hosts": [{"host": {"label": …}}]}`; older builds put the label at the top.
    hosts
        .iter()
        .any(|h| h.pointer("/host/label").or_else(|| h.get("label")).and_then(|l| l.as_str()) == Some(label))
        .then(|| label.to_string())
}

/// Copy `dir` to the same path under the host's home.
///
/// Symlinks are followed: skills linked in from a home repo arrive as the
/// files they point at, not as links to paths that exist only here.  We
/// follow them ourselves rather than with `tar -h`, because GNU and BSD tar
/// treat a link to nothing differently; here it is skipped with a warning.
fn copy_dir(target: &str, dir: &Path) -> Result<()> {
    let home = dirs::home_dir().context(t!("no home directory"))?;
    let rel = dir.strip_prefix(&home).with_context(|| t!("{path} is outside your home", path = dir.display()))?;
    let staging = tempfile::tempdir().context(t!("making a temporary directory"))?;
    let mut copied = CopyTotals::default();
    let mut ancestors = vec![std::fs::canonicalize(dir).with_context(|| dir.display().to_string())?];
    stage_dir(dir, staging.path(), &mut ancestors, &mut copied)?;
    let archive = tar_dir(staging.path()).with_context(|| format!("tar {}", dir.display()))?;
    let rel = shell_quote(&rel.to_string_lossy());
    ssh(target, &format!("mkdir -p {rel} && tar -C {rel} -xf -"), &archive)?;
    Ok(())
}

/// Archive `dir`'s contents as a tar stream, suppressing macOS AppleDouble
/// (`._*`) and extended-attribute headers so Linux `tar` unpacks it cleanly.
fn tar_dir(dir: &Path) -> Result<Vec<u8>> {
    let mut cmd = Command::new("tar");
    cmd.env("COPYFILE_DISABLE", "1");
    #[cfg(target_os = "macos")]
    cmd.arg("--no-xattrs");
    let tar = cmd.arg("-C").arg(dir).args(["-cf", "-", "."]).output()?;
    if !tar.status.success() {
        bail!("tar {}: {}", dir.display(), String::from_utf8_lossy(&tar.stderr));
    }
    Ok(tar.stdout)
}

/// The deepest directory [`stage_dir`] descends to.  Skills nest two or
/// three levels.  Symlink loops are caught before this, by their target.
const COPY_DEPTH_MAX: usize = 16;
/// The most files one copy carries.  A skills directory holds tens.
const COPY_FILES_MAX: u64 = 10_000;
/// The most bytes one copy carries.  Skills are text; this is far past any
/// real set, and well under what one SSH round trip should move.
const COPY_BYTES_MAX: u64 = 64 * 1024 * 1024;

/// What [`stage_dir`] has copied so far, checked against the limits.
#[derive(Debug, Default)]
struct CopyTotals {
    files: u64,
    bytes: u64,
}

/// Copy `from`'s contents into `to` (an existing directory), following
/// symlinks.  `ancestors` holds the resolved paths of `from` and the
/// directories above it.  A link to nothing, or back up to one of those (a
/// loop), is skipped with a warning; we check rather than wait for the OS's
/// own limit, which differs between macOS and Linux.  Anything but files
/// and directories (sockets, fifos) is skipped: skills never hold them.
fn stage_dir(from: &Path, to: &Path, ancestors: &mut Vec<PathBuf>, copied: &mut CopyTotals) -> Result<()> {
    assert!(!ancestors.is_empty(), "the resolved `from` is the last ancestor");
    if ancestors.len() > COPY_DEPTH_MAX {
        bail!("{}", t!("{path} is more than {max} directories deep", path = from.display(), max = COPY_DEPTH_MAX));
    }
    debug_assert!(to.is_dir(), "the destination exists before it is filled");
    for entry in std::fs::read_dir(from).with_context(|| from.display().to_string())? {
        let path = entry?.path();
        let name = path.file_name().expect("a directory entry has a name");
        let metadata = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("{}", t!("skipping {path}: {error}", path = path.display(), error = e));
                continue;
            }
        };
        let dest = to.join(name);
        if metadata.is_dir() {
            let resolved = std::fs::canonicalize(&path).with_context(|| path.display().to_string())?;
            if ancestors.contains(&resolved) {
                eprintln!("{}", t!("skipping {path}: it links back to a directory that holds it", path = path.display()));
                continue;
            }
            std::fs::create_dir(&dest)?;
            ancestors.push(resolved);
            let staged = stage_dir(&path, &dest, ancestors, copied);
            ancestors.pop();
            staged?;
        } else if metadata.is_file() {
            copied.files = copied.files.saturating_add(1);
            copied.bytes = copied.bytes.saturating_add(metadata.len());
            if copied.files > COPY_FILES_MAX || copied.bytes > COPY_BYTES_MAX {
                bail!("{}", t!("more than {files} files or {mib} MiB to copy (at {path})", path = from.display(), files = COPY_FILES_MAX, mib = COPY_BYTES_MAX / (1024 * 1024)));
            }
            std::fs::copy(&path, &dest).with_context(|| path.display().to_string())?;
        }
    }
    Ok(())
}

pub fn list() -> Result<()> {
    let ctx = Ctx::open()?;
    let hosts = ctx.store.hosts()?;
    if hosts.is_empty() {
        println!("{}", t!("no hosts; add one with `axel host add LABEL`"));
    }
    for h in hosts {
        let live = live_sessions_on(&ctx, &h)?.len();
        let live = if live == 1 { t!("1 live session").to_string() } else { t!("{n} live sessions", n = live) };
        println!(
            "{} ssh {} {:<4} {live}",
            super::text::pad(&h.label, 10),
            super::text::pad(h.ssh_target.as_deref().unwrap_or("-"), 14),
            if h.rex_host_id.is_some() { "rex" } else { "" },
        );
    }
    Ok(())
}

pub fn remove(label: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    if !ctx.store.remove_host(label)? {
        bail!("{}", t!("no host named {name}", name = format!("{label:?}")));
    }
    println!("{}", t!("removed {label}; its delegations expire on their own", label = label));
    Ok(())
}

// ================================================================== sync

/// What a sync moved, for people.
#[derive(Debug, Default)]
pub struct SyncReport {
    pub pushed: usize,
    pub pulled: usize,
    pub items: usize,
    pub branches: Vec<String>,
}

/// The most batches one sync moves in each direction: a million events or
/// items.  Each batch's cursor is saved as it lands, so a sync that stops
/// here (a host that never runs dry is a broken one) resumes from there.
const SYNC_BATCHES_MAX: usize = 2000;

/// Exchange envelopes and items with `host`; with `with_git`, also fetch the
/// job branches of shared threads.
pub fn sync_host(ctx: &Ctx, host: &Environment, with_git: bool) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    let shared = ctx.store.shared_threads(&host.id)?;
    // Another device of ours gets every thread and every owner record; a
    // host of another owner only the threads we share and our device links.
    let linked = super::device::is_linked(ctx, host)?;
    if linked {
        super::device::publish(ctx)?;
    }
    let (threads, records) = if linked { (None, OwnerRecords::All) } else { (Some(shared.as_slice()), OwnerRecords::Links) };
    let me = ctx.store.principal(&ctx.owner()?.public().to_base58())?;
    let mut cursor = ctx.store.peer_cursor(&host.id, SyncStream::EventsOut)?;
    for _ in 0..SYNC_BATCHES_MAX {
        let batch = ctx.store.thread_events_since(cursor, threads, records, BATCH)?;
        let Some((last, _)) = batch.last() else { break };
        let last = *last;
        let n = batch.len();
        let mut events = Vec::with_capacity(n);
        for (_, e) in batch {
            // A host of another owner gets our own device links only, not
            // the links of third parties we happen to hold.
            if linked || !axel_inbox::kind::is_owner_record(e.kind) || ctx.store.principal(&e.from)? == me {
                events.push(e);
            }
        }
        call(host, &Request::PushEvents { events })?;
        report.pushed += n;
        cursor = last;
        ctx.store.set_peer_cursor(&host.id, SyncStream::EventsOut, cursor)?;
        if n < BATCH {
            break;
        }
    }
    let mut cursor = ctx.store.peer_cursor(&host.id, SyncStream::EventsIn)?;
    let mut notes = Vec::new();
    for _ in 0..SYNC_BATCHES_MAX {
        let Response::Events { events } = call(host, &Request::PullEvents { cursor, owner: Some(me.clone()) })? else { bail!("{}", t!("unexpected reply")) };
        let n = events.len();
        let envelopes: Vec<Envelope> = events.iter().map(|(_, e)| e.clone()).collect();
        for (e, r) in ingest(ctx, &envelopes)? {
            if r.inserted {
                report.pulled += 1;
                if r.projected && e.kind == axel_inbox::kind::NOTE {
                    notes.push(e.clone());
                }
            }
        }
        if let Some((seq, _)) = events.last() {
            cursor = *seq;
        }
        ctx.store.set_peer_cursor(&host.id, SyncStream::EventsIn, cursor)?;
        if n < BATCH {
            break;
        }
    }
    let mut cursor = ctx.store.peer_cursor(&host.id, SyncStream::ItemsIn)?;
    for _ in 0..SYNC_BATCHES_MAX {
        let Response::Items { changes } = call(host, &Request::PullItems { cursor })? else { bail!("{}", t!("unexpected reply")) };
        let n = changes.len();
        for c in &changes {
            ctx.store.import_item_change(c)?;
            cursor = c.rev();
        }
        report.items += n;
        ctx.store.set_peer_cursor(&host.id, SyncStream::ItemsIn, cursor)?;
        if n < BATCH {
            break;
        }
    }
    // Messages agents there sent to agents that live here: the host could
    // only leave them in the inbox.
    for n in &notes {
        for line in super::inbox::deliver_from_host(ctx, host, n) {
            eprintln!("{line}");
        }
    }
    if with_git {
        for t in &shared {
            report.branches.extend(fetch_results(ctx, host, t)?);
        }
    }
    Ok(report)
}

/// `axel sync [HOST] [--follow]`.
pub fn sync_cmd(label: Option<&str>, follow: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let hosts: Vec<Environment> = match label {
        Some(l) => vec![ctx.store.host(l)?.with_context(|| t!("no host named {name}", name = format!("{l:?}")))?],
        None => ctx.store.hosts()?,
    };
    if follow {
        let host = hosts.into_iter().next().context(t!("no host to follow"))?;
        return follow_host(&ctx, &host);
    }
    for h in &hosts {
        let r = sync_host(&ctx, h, true)?;
        println!("{}", t!("{host}: sent {sent}, received {received} events and {items} item changes", host = h.label, sent = r.pushed, received = r.pulled, items = r.items));
        for b in r.branches {
            println!("  {b}");
        }
    }
    Ok(())
}

/// Keep syncing with `host` while it runs sessions for us: every couple of
/// seconds (so thread views stream), git every half minute and when a
/// session goes idle or ends.  Survives sleep: failed rounds back off and
/// retry.  Exits a minute after the last live session ends.
fn follow_host(ctx: &Ctx, host: &Environment) -> Result<()> {
    let _lock = match FollowLock::take(&host.id)? {
        Some(l) => l,
        None => return Ok(()), // another follower runs
    };
    let mut last_git = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    let mut idle_since: Option<std::time::Instant> = None;
    let mut backoff_secs = FOLLOW_INTERVAL_SECS;
    let mut states: std::collections::HashMap<String, SessionState> = Default::default();
    // Bounded by the host's sessions: it returns once none has been live for
    // FOLLOW_IDLE_EXIT_SECS.
    loop {
        let live = live_sessions_on(ctx, host)?;
        let changed = live.iter().any(|s| states.get(&s.id).is_some_and(|old| *old != s.state)) || live.len() < states.len();
        let git_due = changed || last_git.elapsed().as_secs() >= FOLLOW_GIT_INTERVAL_SECS;
        match sync_host(ctx, host, git_due) {
            Ok(_) => {
                backoff_secs = FOLLOW_INTERVAL_SECS;
                if git_due {
                    last_git = std::time::Instant::now();
                }
            }
            Err(e) => {
                // The follower's output is its log; the round is retried after a pause.
                backoff_secs = backoff_secs.saturating_mul(2).min(FOLLOW_BACKOFF_SECS_MAX);
                eprintln!("{}: sync failed ({e:#}); retrying in {backoff_secs}s", host.label);
            }
        }
        states = live_sessions_on(ctx, host)?.into_iter().map(|s| (s.id, s.state)).collect();
        if states.is_empty() {
            let since = *idle_since.get_or_insert_with(std::time::Instant::now);
            if since.elapsed().as_secs() >= FOLLOW_IDLE_EXIT_SECS {
                // The last round; what it misses, the next `axel sync` brings.
                let _ = sync_host(ctx, host, true);
                return Ok(());
            }
        } else {
            idle_since = None;
        }
        std::thread::sleep(std::time::Duration::from_secs(backoff_secs));
    }
}

/// Seconds between a follower's rounds: often enough that thread views stream.
const FOLLOW_INTERVAL_SECS: u64 = 2;
/// Seconds between a follower's git fetches when nothing changed.
const FOLLOW_GIT_INTERVAL_SECS: u64 = 30;
/// The longest pause between failed rounds: a laptop waking from sleep
/// catches up within a minute.
const FOLLOW_BACKOFF_SECS_MAX: u64 = 60;
/// A follower exits this long after the host's last live session ends.
const FOLLOW_IDLE_EXIT_SECS: u64 = 60;

/// One follower per host: a pid file under `~/.axel/run`.
struct FollowLock(PathBuf);

impl FollowLock {
    fn take(host_id: &str) -> Result<Option<FollowLock>> {
        let dir = paths::home().join("run");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("sync-{host_id}.pid"));
        if let Ok(pid) = std::fs::read_to_string(&path)
            && let Ok(pid) = pid.trim().parse::<i32>()
            && i32::try_from(std::process::id()) != Ok(pid)
            // SAFETY: signal 0 only checks that the process exists.
            && unsafe { libc::kill(pid, 0) } == 0
        {
            return Ok(None);
        }
        std::fs::write(&path, std::process::id().to_string())?;
        Ok(Some(FollowLock(path)))
    }
}

impl Drop for FollowLock {
    fn drop(&mut self) {
        // A pid file left behind names a dead process, which `take` ignores.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Start a background follower for `host` (no-op when one runs).
pub fn ensure_follower(host: &Environment) {
    let Ok(exe) = axel_acp::self_exe() else { return };
    let log = paths::home().join("logs").join(format!("sync-{}.log", host.label));
    // Without a log file the follower still runs, its output dropped.
    let _ = std::fs::create_dir_all(log.parent().expect("joined onto the logs directory above"));
    let out = std::fs::File::create(&log).ok();
    let mut cmd = Command::new(exe);
    cmd.args(["sync", &host.label, "--follow"]).stdin(Stdio::null());
    match out.and_then(|f| f.try_clone().ok().map(|g| (f, g))) {
        Some((a, b)) => {
            cmd.stdout(a).stderr(b);
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    // Without a follower, the next `axel sync` or UI start syncs instead.
    let _ = cmd.spawn();
}

/// Followers for every host that still runs sessions for us (after a
/// reboot, say).  Called when the UI starts.
pub fn resume_followers(ctx: &Ctx) {
    for h in ctx.store.hosts().unwrap_or_default() {
        if live_sessions_on(ctx, &h).is_ok_and(|s| !s.is_empty()) {
            ensure_follower(&h);
        }
    }
}

/// Unended sessions that run on `host`.
pub fn live_sessions_on(ctx: &Ctx, host: &Environment) -> Result<Vec<axel_store::Session>> {
    let all = ctx.store.list_sessions(axel_store::SessionFilter::default())?;
    Ok(all.into_iter().filter(|s| s.environment_id == host.id && s.ended_at.is_none()).collect())
}

/// The host a session runs on, when it isn't this machine.
pub fn host_of(ctx: &Ctx, session: &axel_store::Session) -> Result<Option<Environment>> {
    Ok(ctx.store.environment(&session.environment_id)?.filter(|e| !e.is_local && e.ssh_target.is_some()))
}

/// Send a session command to a session running on its host.
pub fn relay(ctx: &Ctx, session: &axel_store::Session, cmd: &socket::Command) -> Result<socket::Reply> {
    let host = host_of(ctx, session)?.context(t!("not a remote session"))?;
    let mut cmd = cmd.clone();
    let files = match &mut cmd {
        socket::Command::Prompt { attachments, .. } => pack_files(&std::mem::take(attachments))?,
        _ => vec![],
    };
    let resp = call(&host, &Request::SessionCommand { session_id: session.id.clone(), cmd, files })?;
    ensure_follower(&host);
    match resp {
        Response::Reply { reply } => Ok(reply),
        _ => bail!("{}", t!("unexpected reply")),
    }
}

pub fn pause_remote(ctx: &Ctx, session: &axel_store::Session, paused: bool) -> Result<()> {
    let host = host_of(ctx, session)?.context(t!("not a remote session"))?;
    call(&host, &Request::PauseSession { session_id: session.id.clone(), paused })?;
    Ok(())
}

/// Stop a session on its host.
pub fn stop_remote(ctx: &Ctx, session: &axel_store::Session) -> Result<()> {
    let host = host_of(ctx, session)?.context(t!("not a remote session"))?;
    call(&host, &Request::StopSession { session_id: session.id.clone() })?;
    Ok(())
}

// ============================================================ remote jobs

/// Where an agent runs.
#[derive(Debug)]
pub enum Placement {
    Here,
    Host(Environment),
}

/// Where to run `agent`: the host asked for (`local` or this machine's
/// label means here), else the agent's default host, else here.
pub fn placement(ctx: &Ctx, agent: &str, asked: Option<&str>) -> Result<Placement> {
    if let Some(h) = asked.map(str::trim).filter(|h| !h.is_empty()) {
        if is_here(ctx, h)? {
            return Ok(Placement::Here);
        }
        let host = ctx.store.host(h)?.with_context(|| t!("no host named {quoted}; add it with `axel host add {label}`", quoted = format!("{h:?}"), label = h))?;
        return Ok(Placement::Host(host));
    }
    // A profile whose only instance runs on another device of ours runs there.
    if let Some(device) = ctx.store.agent_by_pubkey(agent)?.and_then(|a| a.device)
        && let Some(host) = ctx.store.hosts()?.into_iter().find(|h| h.host_pubkey.as_deref() == Some(device.as_str()))
    {
        return Ok(Placement::Host(host));
    }
    // Delegated work runs where it was sent; only the agent's home re-routes.
    let home = agent.parse().ok().and_then(|k| ctx.keystore.agent(&k).ok().flatten()).is_some();
    Ok(match ctx.store.agent_host(agent)? {
        Some(h) if home => Placement::Host(h),
        _ => Placement::Here,
    })
}

/// `local`, `here`, or this machine's own label.
pub fn is_here(ctx: &Ctx, label: &str) -> Result<bool> {
    Ok(label.eq_ignore_ascii_case("local") || label.eq_ignore_ascii_case("here") || ctx.store.local_environment()?.label == label)
}

/// Start `agent_name` on `thread_id` on host `host_label`, with `prompt`
/// and its selected skills and files. Called where a local summon would be: same policy
/// checks, then the thread, the agent's delegation and the code go to the
/// host.
pub fn launch_remote(ctx: &Ctx, host_label: &str, thread_id: &str, agent_name: &str, prompt: &str, files: &[PathBuf], skills: Vec<socket::SkillRef>) -> Result<String> {
    let host = ctx.store.host(host_label)?.with_context(|| t!("no host named {quoted}; add it with `axel host add {label}`", quoted = format!("{host_label:?}"), label = host_label))?;
    start_remote(ctx, &host, thread_id, agent_name, prompt, (files, skills), Start::Spawn)
}

/// The agents a job's agent may reach, and the reach to record on the host.
/// A host knows no teams, so when a team's rule takes part the reach goes
/// as the names it allows today.
fn job_reach(ctx: &Ctx, agent: &axel_store::Agent, own: axel_store::Reach) -> Result<(Vec<JobAgent>, axel_store::Reach)> {
    let effective = ctx.store.effective_reach(&agent.pubkey)?;
    let peers: Vec<JobAgent> = ctx
        .store
        .list_agents()?
        .iter()
        .filter(|a| a.pubkey != agent.pubkey && effective.allows(&a.pubkey, Some(&a.profile_id)))
        .map(JobAgent::of)
        .collect();
    if !effective.from_teams() {
        return Ok((peers, own));
    }
    let names: Vec<String> = peers.iter().map(|p| p.pubkey.clone()).collect();
    let reach = if names.is_empty() { axel_store::Reach::Nobody } else { axel_store::Reach::Only(names) };
    debug_assert!(!matches!(reach, axel_store::Reach::Team(_) | axel_store::Reach::Lead(_)), "a host gets names, not team rules");
    Ok((peers, reach))
}

/// A conversation to resume on the host, and the directory whose state
/// goes with it.
struct Carry {
    transcript: Transcript,
    work_dir: Option<PathBuf>,
}

/// How a remote job starts.
enum Start {
    /// Another agent on the thread, or the same one again: its branch on
    /// the host keeps any work already there.
    Spawn,
    /// The first job of a new thread on a branch the owner named
    /// (`--worktree BRANCH`): the branch starts at this machine's working
    /// state even if the host has an older branch of that name.
    NamedBranch,
    /// A moved session.
    Moved(Carry),
}

fn start_remote(ctx: &Ctx, host: &Environment, thread_id: &str, agent_name: &str, prompt: &str, (files, skills): (&[PathBuf], Vec<socket::SkillRef>), start: Start) -> Result<String> {
    let thread = ctx.store.get_thread(thread_id)?.with_context(|| t!("no thread {id}", id = thread_id))?;
    let agent = ctx.store.agent_by_name(agent_name)?.with_context(|| t!("no agent named {name}", name = format!("{agent_name:?}")))?;
    let (parent, _) = super::policy::check_summon(ctx, &agent.pubkey, axel_store::SummonDestination::Existing(thread_id))
        .with_context(|| t!("refusing to launch {name}", name = agent.name))?;
    // Remote jobs don't carry session links. Keep the existing re-entry
    // restriction for these jobs so relaunching on a host can't reset depth.
    if let Some(parent) = parent
        && ctx.store.summon_chain(&parent)?.contains(&agent.pubkey)
    {
        bail!("{}", t!("{name} already appears in the summon chain; launch locally to keep its ancestry", name = agent.name));
    }
    if super::claude_profile::ClaudeProfile::load(&agent.pubkey)?.is_some() {
        bail!("{}", t!("{name} has a machine-local Claude config directory and must run locally", name = agent.name));
    }
    let attachments = pack_files(files)?;
    // Another device of ours runs its own instance; any other host works
    // under a delegation from the agent's key here.
    let instance = super::device::is_linked(ctx, host)?;

    // The thread, in full (the host may have none of it).
    ctx.store.share_thread(&host.id, &thread.id)?;
    if instance {
        // Every thread and the agent's profile, which the host needs first.
        sync_host(ctx, host, false)?;
    } else {
        let events = ctx.store.thread_events(&thread.id)?;
        for chunk in events.chunks(BATCH) {
            call(host, &Request::PushEvents { events: chunk.to_vec() })?;
        }
    }

    let workspace = send_workspace(ctx, host, &thread, &agent.name, &start)?;
    let (job_key, delegation) = if instance { (String::new(), vec![]) } else { delegate_to_host(ctx, host, &agent, &thread.id)? };
    let from = super::policy::caller_agent()
        .filter(|pk| *pk != agent.pubkey)
        .map(|pk| socket::Sender::new(pk.clone(), super::policy::name_of(ctx, &pk)));
    let policy = ctx.store.agent_policy(&agent.pubkey)?;
    let (peers, reach) = job_reach(ctx, &agent, policy.reach)?;
    let job = Job {
        thread_id: thread.id.clone(),
        title: thread.title.clone(),
        agent: JobAgent::of(&agent),
        job_key,
        delegation,
        prompt: remote_prompt(prompt, workspace.as_ref(), &host.label),
        from,
        workspace,
        attachments,
        skills,
        resume: match start {
            Start::Moved(c) => Some(c.transcript),
            Start::Spawn | Start::NamedBranch => None,
        },
        reach,
        budget: policy.budget,
        peers,
        instance,
    };
    let Response::Started { session_id } = call(host, &Request::StartJob { job: Box::new(job) })? else {
        bail!("{}", t!("unexpected reply"));
    };
    // A first sync is a head start; the follower started next syncs anyway.
    let _ = sync_host(ctx, host, false);
    ensure_follower(host);
    Ok(session_id)
}

/// `host`'s consent to `owner` linking it, checked to be from the key the
/// host said it has.
pub fn ask_consent(host: &Environment, owner: &axel_identity::PublicKey) -> Result<String> {
    let Response::Consent { device, consent } = call(host, &Request::ConsentLink { owner: owner.to_base58() })? else {
        bail!("{}", t!("unexpected reply"));
    };
    if host.host_pubkey.as_deref() != Some(device.as_str()) {
        bail!("{}", t!("{host} answered with another key than the one it said it has", host = host.label));
    }
    axel_identity::verify_link_consent(owner, &device.parse()?, &consent)?;
    Ok(consent)
}

/// A key on `host` for the job, and `agent`'s delegation to it for `thread_id`.
fn delegate_to_host(ctx: &Ctx, host: &Environment, agent: &axel_store::Agent, thread_id: &str) -> Result<(String, Vec<String>)> {
    let agent_kp = ctx
        .keystore
        .agent(&agent.pubkey.parse()?)?
        .with_context(|| t!("{name}'s key isn't on this machine, so it can't delegate", name = agent.name))?;
    let Response::JobKey { pubkey: job_key } = call(host, &Request::JobKey)? else { bail!("{}", t!("unexpected reply")) };
    let now_secs = u64::try_from(axel_tui::util::now_secs()).context("the clock is before 1970")?;
    let delegation = axel_identity::delegate(
        &agent_kp,
        &job_key.parse()?,
        thread_id,
        now_secs.saturating_sub(DELEGATION_CLOCK_SKEW_SECS),
        now_secs.saturating_add(DELEGATION_SECS),
    )?;
    Ok((job_key, delegation.to_tag()))
}

/// How far back a delegation's validity starts, for a host whose clock runs
/// a little behind ours.
const DELEGATION_CLOCK_SKEW_SECS: u64 = 300;

/// Push the code a job works on to `host`: where a moved session worked,
/// else the thread's project.  None for a thread without a project.
fn send_workspace(ctx: &Ctx, host: &Environment, thread: &axel_store::Thread, agent_name: &str, start: &Start) -> Result<Option<JobWorkspace>> {
    let carry = match start {
        Start::Moved(c) => Some(c),
        Start::Spawn | Start::NamedBranch => None,
    };
    let moved_from = carry.and_then(|c| c.work_dir.clone()).filter(|d| d.join(".git").exists() || git(d, &["rev-parse", "--git-dir"]).is_ok());
    let dir = if let Some(dir) = moved_from {
        dir
    } else if let Some(dir) = remote_branch_project(ctx, &thread.id)? {
        // The branch lives on the host; the code goes from the project itself.
        dir
    } else if let Some((dir, _)) = launch::existing_project_dir(ctx, &thread.id, true)? {
        dir
    } else {
        return Ok(None);
    };
    if git(&dir, &["rev-parse", "--git-dir"]).is_err() {
        bail!("{}", t!("{path} isn't a git repository; remote agents need git to carry the code", path = dir.display()));
    }
    let mut ws = push_workspace(ctx, host, &dir, thread, agent_name)?;
    ws.reset = !matches!(start, Start::Spawn);
    if carry.is_some() && dir.starts_with(paths::worktrees_dir()) {
        // A worktree Axel made for a session that moved back: its
        // work now continues on the host, so it goes back to clean
        // (kept under refs/axel/sent/…) and can take the work again
        // when it returns.
        git(&dir, &["update-ref", &format!("refs/axel/sent/{}", ws.branch), &ws.start])?;
        git(&dir, &["reset", "--quiet", "--hard"])?;
        git(&dir, &["clean", "--quiet", "-fd"])?;
    }
    Ok(Some(ws))
}

/// Start a new thread whose first agent runs on `host`: the thread and its
/// projects are recorded here, then the job goes out.
///
/// `worktree` is `--worktree`: a remote job always works in its own
/// worktree on the host, so `Some("")` changes nothing and the job branch
/// is `axel/<thread>-<agent>`; `Some(BRANCH)` makes `BRANCH` that job's
/// branch instead (see [`job_branch`]).  Refused before anything is
/// recorded when it can't be honored.
pub fn new_thread_remote(ctx: &Ctx, host: &str, title: &str, projects: &[PathBuf], agent: &str, files: &[PathBuf], worktree: Option<&str>) -> Result<(String, String)> {
    let host = ctx.store.host(host)?.with_context(|| t!("no host named {quoted}; add it with `axel host add {label}`", quoted = format!("{host:?}"), label = host))?;
    let branch = worktree.map(str::trim).filter(|b| !b.is_empty());
    if let Some(branch) = branch {
        check_named_branch(projects, branch)?;
    }
    let thread = super::thread::record_remote_thread(ctx, title, projects, branch)?;
    let start = if branch.is_some() { Start::NamedBranch } else { Start::Spawn };
    let session = start_remote(ctx, &host, &thread.id, agent, &thread.intent, (files, vec![]), start)?;
    Ok((thread.id, session))
}

/// Whether a remote job can work on `branch`, named with `--worktree`:
/// there is a git project to carry, the name is a valid branch, and it
/// doesn't already name a branch here other than the one checked out (the
/// job starts from the working state checked out here, and syncing would
/// overwrite that other branch with its work).
fn check_named_branch(projects: &[PathBuf], branch: &str) -> Result<()> {
    let Some(project) = projects.first() else {
        bail!("{}", t!("--worktree {branch} needs a project: a scratch thread has no repository to branch", branch = branch));
    };
    let Some(root) = axel_config::git::repo_root(project) else {
        bail!("{}", t!("{path} isn't a git repository; remote agents need git to carry the code", path = project.display()));
    };
    // `--branch` rejects names like `-bad` but expands `@{-1}` to the
    // previous branch, and the host needs the literal name.  `@` is a legal
    // branch, but `git worktree add DIR @` on the host would read it as HEAD.
    let literal = git(&root, &["check-ref-format", "--branch", branch]).is_ok_and(|b| b == branch);
    if !literal || branch == "@" {
        bail!("{}", t!("{branch} isn't a valid branch name", branch = format!("{branch:?}")));
    }
    let current = axel_config::git::current_branch(&root);
    if axel_config::git::branch_exists(&root, branch) && current.as_deref() != Some(branch) {
        bail!(
            "{}",
            t!(
                "branch {branch} already exists in {path}; the remote job would start from what is checked out there and overwrite {branch} when it syncs. Check {branch} out first, or name a new branch",
                branch = branch,
                path = root.display()
            )
        );
    }
    Ok(())
}

/// The project of a thread whose first remote job works on a branch the
/// owner named: recorded as a worktree with no path here.
fn remote_branch_project(ctx: &Ctx, thread_id: &str) -> Result<Option<PathBuf>> {
    Ok(remote_branch_record(ctx, thread_id)?.map(|(dir, _)| dir))
}

/// That project's directory here and the branch named for it.
fn remote_branch_record(ctx: &Ctx, thread_id: &str) -> Result<Option<(PathBuf, String)>> {
    for tp in ctx.store.thread_projects(thread_id)? {
        if tp.workspace.kind == axel_store::WorkspaceKind::Scratch {
            continue;
        }
        let ws = &tp.workspace;
        let (axel_store::WorkspaceKind::Worktree, Some(branch), None) = (ws.kind, ws.branch.as_ref(), ws.worktree_path.as_ref()) else {
            return Ok(None);
        };
        let local = tp
            .local_project_id
            .as_deref()
            .and_then(|id| ctx.store.get_project(id).ok().flatten())
            .map(|p| p.path)
            .unwrap_or(tp.path_hint.clone());
        return Ok(Some((local, branch.clone())));
    }
    Ok(None)
}

/// The first prompt of a remote job: the request, then where the agent is
/// and how its work gets back.
fn remote_prompt(prompt: &str, ws: Option<&JobWorkspace>, host: &str) -> String {
    let mut s = prompt.to_string();
    s.push_str(&format!("\n\n---\nYou are running on the remote host \"{host}\" while the owner is away; nobody can answer permission prompts, so don't wait for one."));
    if let Some(ws) = ws {
        s.push_str(&format!(
            " You work in a copy of the repo on branch `{}`, which started from the owner's working state. \
             Commit your work there as you go: the owner gets the branch (and any uncommitted changes) when they sync. Don't push to other remotes.",
            ws.branch
        ));
    }
    s
}

// ========================================================== moving sessions

const MOVED_THERE: &str = "You were moved to another machine so you can keep working while the owner is away. \
Your conversation so far is above; the files are the same, including uncommitted changes. Continue the task where you left off.";

/// `axel session move SESSION --to HOST|local`: stop a Claude session and
/// resume its conversation, with its code, on the other machine.  Returns
/// the new session's id and where it runs.
pub fn move_session(ctx: &Ctx, session_id: &str, to: &str) -> Result<(String, String)> {
    let s = ctx.store.get_session(session_id)?.with_context(|| t!("no session {id}", id = session_id))?;
    if s.ended_at.is_some() {
        bail!("{}", t!("that session has ended; start a new one with `axel thread spawn` or `axel thread resume`"));
    }
    let agent = ctx.store.agent_by_pubkey(&s.agent_pubkey)?.context(t!("the agent vanished"))?;
    if agent.harness != axel_store::Harness::Claude {
        bail!("{}", t!("only Claude sessions can move: Axel carries their conversation file"));
    }
    let native = s.harness_session_id.clone().context(t!("this session hasn't started its conversation yet; there's nothing to carry"))?;
    match (host_of(ctx, &s)?, placement(ctx, &agent.pubkey, Some(to))?) {
        (None, Placement::Here) => bail!("{}", t!("{name} already runs here", name = agent.name)),
        (Some(h), Placement::Host(d)) if h.id == d.id => bail!("{}", t!("{name} already runs on {host}", name = agent.name, host = h.label)),
        (Some(h), Placement::Host(d)) => bail!("{}", t!("{name} runs on {from}; bring it here first (`--to local`), then send it to {to}", name = agent.name, from = h.label, to = d.label)),
        (None, Placement::Host(dest)) => move_to_host(ctx, &s, &agent, &native, dest),
        (Some(from), Placement::Here) => move_here(ctx, &s, &agent, from),
    }
}

/// How long a host is given to let go of a stopped session's conversation
/// file before we ask for it: Claude flushes it as it exits.
const MOVE_HERE_SETTLE_MS: u64 = 1500;

/// A session running here goes to `dest`, with its conversation and code.
fn move_to_host(ctx: &Ctx, s: &axel_store::Session, agent: &axel_store::Agent, native: &str, dest: Environment) -> Result<(String, String)> {
    if super::claude_profile::ClaudeProfile::load(&agent.pubkey)?.is_some() {
        bail!("{}", t!("{name} has a machine-local Claude config directory and must run locally", name = agent.name));
    }
    stop_local(ctx, s);
    ctx.store.end_session(&ctx.owner()?, &s.id, Some(&format!("moved to {}", dest.label)))?;
    let transcript = wait_for_transcript(native, s.transcript_path.as_deref())?;
    let work_dir = transcript_cwd(&transcript.jsonl);
    let id = start_remote(ctx, &dest, &s.thread_id, &agent.name, MOVED_THERE, (&[], vec![]), Start::Moved(Carry { transcript, work_dir }))?;
    Ok((id, dest.label))
}

/// A session running on `from` comes back here, with its conversation and
/// the work it did there.
fn move_here(ctx: &Ctx, s: &axel_store::Session, agent: &axel_store::Agent, from: Environment) -> Result<(String, String)> {
    let here = ctx.store.local_environment()?;
    call(&from, &Request::StopSession { session_id: s.id.clone() })?;
    ctx.store.end_session(&ctx.owner()?, &s.id, Some(&format!("moved to {}", here.label)))?;
    std::thread::sleep(std::time::Duration::from_millis(MOVE_HERE_SETTLE_MS));
    let Response::Transcript { transcript } = call(&from, &Request::Transcript { session_id: s.id.clone() })? else {
        bail!("{}", t!("unexpected reply"))
    };
    let transcript = transcript.with_context(|| t!("{host} has no conversation file for this session", host = from.label))?;
    sync_host(ctx, &from, true)?;
    let thread = ctx.store.get_thread(&s.thread_id)?.context(t!("the thread vanished"))?;
    let work_dir = match local_project_dir(ctx, &thread.id)? {
        Some(dir) if git(&dir, &["rev-parse", "--git-dir"]).is_ok() => checkout_returned(&dir, &from, &job_branch(ctx, &thread, &agent.name)?)?,
        Some(dir) => dir,
        None => scratch_dir(ctx, &thread.id)?,
    };
    write_transcript(&work_dir, &transcript)?;
    let prompt = format!(
        "You were moved back to the owner's machine. Your conversation so far is above. You now work in {}, with the work you did on {} \
         (committed and uncommitted). Continue the task where you left off.",
        work_dir.display(),
        from.label
    );
    let req = axel_tui::LaunchRequest {
        title: thread.title.clone(),
        projects: vec![],
        agent_pubkey: agent.pubkey.clone(),
        workspace: axel_store::WorkspaceKind::InPlace,
        branch: None,
        thread_id: Some(thread.id.clone()),
        attachments: vec![],
    };
    let opts = launch::LaunchOptions {
        mode_cap: None,        target: launch::Target::NewWindow,
        runtime: Some(axel_store::SessionRuntime::Managed),
        prompt: Some(prompt),
        attachments: vec![],
        skills: vec![],
        work_dir: Some(work_dir),
        resume: Some(transcript.native_id),
    };
    let id = match launch::launch(ctx, req, opts)? {
        launch::Launched::Managed { session_id, host_spec: Some(spec), .. } => {
            launch::spawn_detached(ctx, &spec, &session_id)?;
            session_id
        }
        launch::Launched::Managed { session_id, .. } => session_id,
        _ => bail!("{}", t!("{name} can't run as a managed session here (is its ACP adapter installed?)", name = agent.name)),
    };
    Ok((id, here.label))
}

/// Stop a session running on this machine, and close its Rex pane.  Each
/// step is best effort: the caller ends the session's row regardless, and a
/// host that doesn't answer or a pane already closed has nothing left to stop.
pub(super) fn stop_local(ctx: &Ctx, s: &axel_store::Session) {
    if s.state == axel_store::SessionState::Paused { let _ = super::process_control::resume(ctx, s); }
    if let Some(sock) = &s.socket_path {
        let _ = socket::send(sock, &socket::Command::Stop);
    }
    if let (Some(rex), Some(block)) = (&ctx.rex, s.rex_block_id.as_deref()) {
        rex.api_call("block.close", serde_json::json!({"block_id": block})).ok();
    }
}

/// How often, and how far apart, we look for a stopped session's
/// conversation file to stop changing: three seconds in all, longer than
/// Claude takes to flush it on exit.
const TRANSCRIPT_POLLS_MAX: u32 = 10;
const TRANSCRIPT_POLL_MS: u64 = 300;

/// The conversation file of a session that was just stopped, once Claude
/// has let go of it.
fn wait_for_transcript(native: &str, hint: Option<&str>) -> Result<Transcript> {
    let mut last = None;
    for _ in 0..TRANSCRIPT_POLLS_MAX {
        std::thread::sleep(std::time::Duration::from_millis(TRANSCRIPT_POLL_MS));
        match (read_transcript(native, hint)?, last.take()) {
            (Some(now), Some(before)) if same_transcript(&now, &before) => return Ok(now),
            (now, _) => last = now,
        }
    }
    last.with_context(|| t!("can't find Claude's conversation file {file}", file = format!("{native}.jsonl")))
}

fn same_transcript(a: &Transcript, b: &Transcript) -> bool {
    a.jsonl.len() == b.jsonl.len()
}

/// The thread's scratch directory here.
fn scratch_dir(ctx: &Ctx, thread_id: &str) -> Result<PathBuf> {
    ctx.store
        .thread_projects(thread_id)?
        .into_iter()
        .map(|tp| tp.path_hint)
        .find(|p| p.is_dir())
        .context(t!("this thread has no directory on this machine to work in"))
}

/// A worktree here on the job branch that came back from `host`, with the
/// host's uncommitted work applied (uncommitted here too).
fn checkout_returned(dir: &Path, host: &Environment, branch: &str) -> Result<PathBuf> {
    checkout_returned_in(dir, &host.label, branch, &paths::worktrees_dir())
}

fn checkout_returned_in(dir: &Path, host: &str, branch: &str, worktrees: &Path) -> Result<PathBuf> {
    let root = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?);
    git(&root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .with_context(|| t!("branch {branch} didn't come back from {host}", branch = branch, host = host))?;
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into());
    let dest = worktrees.join(name).join(branch.replace('/', "-"));
    let wt = axel_config::git::ensure_worktree(&root, branch, &dest)?;
    // Already checked out here (it moved back before): the host's branch
    // was fetched beside it; it descends from this one.
    let beside = format!("refs/axel/{host}/heads/{branch}");
    if let Ok(theirs) = git(&root, &["rev-parse", "--verify", "--quiet", &beside]) {
        git(&wt, &["merge", "--quiet", "--ff-only", &theirs])
            .with_context(|| t!("{path} has local changes that conflict with the work coming back", path = wt.display()))?;
        git(&root, &["update-ref", "-d", &beside])?;
    }
    let head = git(&wt, &["rev-parse", "HEAD"])?;
    let wip_ref = format!("refs/axel/{host}/{branch}");
    if let Ok(wip) = git(&root, &["rev-parse", "--verify", "--quiet", &wip_ref])
        && git(&root, &["rev-parse", &format!("{wip}^")]).ok().as_deref() == Some(head.as_str())
        && git(&wt, &["status", "--porcelain"])?.is_empty()
    {
        git(&wt, &["read-tree", "-u", "--reset", &wip])?;
        git(&wt, &["reset", "--quiet"])?;
    }
    Ok(wt)
}

// ========================================================== conversations

/// Claude's config directory (`$CLAUDE_CONFIG_DIR`, else `~/.claude`).
fn claude_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".claude"))
}

/// Where Claude keeps the conversations of sessions run in `cwd`.
fn claude_project_dir(cwd: &Path) -> PathBuf {
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    claude_dir().join("projects").join(claude_project_name(&cwd))
}

/// Claude names a project's directory after its path, every character but
/// letters and digits turned into `-`.
fn claude_project_name(cwd: &Path) -> String {
    cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// A Claude conversation by id: at `hint`, else wherever Claude filed it.
fn read_transcript(native: &str, hint: Option<&str>) -> Result<Option<Transcript>> {
    if native.contains('/') || native.contains("..") {
        bail!("bad session id {native:?}");
    }
    let file = format!("{native}.jsonl");
    let found = hint.map(PathBuf::from).filter(|p| p.is_file() && p.file_name().is_some_and(|n| n == file.as_str())).or_else(|| {
        std::fs::read_dir(claude_dir().join("projects")).ok()?.flatten().map(|e| e.path().join(&file)).find(|p| p.is_file())
    });
    Ok(match found {
        Some(p) => Some(Transcript { native_id: native.to_string(), jsonl: std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))? }),
        None => None,
    })
}

/// File a conversation where Claude looks for it when resuming in `cwd`.
fn write_transcript(cwd: &Path, t: &Transcript) -> Result<()> {
    if t.native_id.contains('/') || t.native_id.contains("..") || t.native_id.is_empty() {
        bail!("bad session id {:?}", t.native_id);
    }
    let dir = claude_project_dir(cwd);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{}.jsonl", t.native_id)), &t.jsonl)?;
    Ok(())
}

/// The directory a conversation last ran in (Claude records `cwd` per entry).
fn transcript_cwd(jsonl: &str) -> Option<PathBuf> {
    jsonl
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()?.get("cwd")?.as_str().map(PathBuf::from))
        .filter(|p| p.is_dir())
}

// ============================================================ attachments

/// Attachments may total this much per prompt.
const MAX_FILES_BYTES: usize = 32 << 20;

fn pack_files(files: &[PathBuf]) -> Result<Vec<FileBlob>> {
    use base64::Engine;
    let mut total = 0;
    files
        .iter()
        .map(|p| {
            let data = std::fs::read(p).with_context(|| t!("reading attachment {path}", path = p.display()))?;
            total += data.len();
            if total > MAX_FILES_BYTES {
                bail!("{}", t!("attachments for a remote agent are limited to {n} MB", n = MAX_FILES_BYTES >> 20));
            }
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
            Ok(FileBlob { name, data: base64::engine::general_purpose::STANDARD.encode(data) })
        })
        .collect()
}

/// Write attachments into `dir`, returning their paths here.
fn unpack_files(dir: &Path, files: &[FileBlob]) -> Result<Vec<PathBuf>> {
    use base64::Engine;
    if files.is_empty() {
        return Ok(vec![]);
    }
    std::fs::create_dir_all(dir)?;
    files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let name: String = f.name.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c }).collect();
            let name = name.trim_start_matches('.');
            let path = dir.join(format!("{}-{i}-{}", axel_store::new_id(), if name.is_empty() { "file" } else { name }));
            let data = base64::engine::general_purpose::STANDARD.decode(&f.data).with_context(|| format!("attachment {}", f.name))?;
            std::fs::write(&path, data)?;
            Ok(path)
        })
        .collect()
}

/// The thread's first project that exists on this machine.
fn local_project_dir(ctx: &Ctx, thread_id: &str) -> Result<Option<PathBuf>> {
    for tp in ctx.store.thread_projects(thread_id)? {
        if tp.workspace.kind == axel_store::WorkspaceKind::Scratch {
            continue;
        }
        let local = tp
            .local_project_id
            .as_deref()
            .and_then(|id| ctx.store.get_project(id).ok().flatten())
            .map(|p| p.path)
            .or_else(|| tp.path_hint.is_dir().then(|| tp.path_hint.clone()));
        if let Some(path) = local {
            return Ok(Some(tp.workspace.worktree_path.clone().filter(|w| w.is_dir()).unwrap_or(path)));
        }
    }
    Ok(None)
}

/// The host's directory name for a repo: its repo key, else the folder name
/// and a hash of its path.
fn repo_name(dir: &Path) -> String {
    match launch::repo_key(dir) {
        Some(k) => k.replace('/', "__"),
        None => {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            dir.hash(&mut h);
            format!("local__{}-{:08x}", dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), h.finish() & u64::from(u32::MAX))
        }
    }
}

/// The branch `agent`'s job on `thread` works on, on a host: the branch the
/// owner named with `--worktree` for the thread's first agent (the one its
/// first session ran, or the one starting now when it has none), else
/// `axel/<thread>-<agent>`.  Other agents get their own branch: two
/// worktrees can't share one.
fn job_branch(ctx: &Ctx, thread: &axel_store::Thread, agent: &str) -> Result<String> {
    if let Some((_, named)) = remote_branch_record(ctx, &thread.id)? {
        let sessions = ctx.store.list_sessions(axel_store::SessionFilter { thread_id: Some(thread.id.clone()), ..Default::default() })?;
        let first = match sessions.last() {
            Some(s) => ctx.store.agent_by_pubkey(&s.agent_pubkey)?.map(|a| a.name),
            None => Some(agent.to_string()),
        };
        if first.as_deref() == Some(agent) {
            return Ok(named);
        }
    }
    Ok(format!("axel/{}-{}", axel_tui::slugify(&thread.title).chars().take(40).collect::<String>(), agent))
}

/// Push a snapshot of `dir`'s working state to the host's copy of the repo.
fn push_workspace(ctx: &Ctx, host: &Environment, dir: &Path, thread: &axel_store::Thread, agent: &str) -> Result<JobWorkspace> {
    let repo = repo_name(dir);
    let Response::Repo { path } = call(host, &Request::PrepareRepo { repo: repo.clone() })? else { bail!("{}", t!("unexpected reply")) };
    let start = snapshot_commit(dir, "axel: working state handed to a remote agent")?;
    let target = host.ssh_target.as_deref().unwrap_or(&host.label);
    let start_ref = format!("refs/axel/start/{}-{agent}", id_prefix(&thread.id));
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_SSH_COMMAND", ssh_command_line())
        .args(["push", "--quiet", "--force", &format!("{target}:{path}"), &format!("{start}:{start_ref}")])
        .output()?;
    if !out.status.success() {
        bail!("{}", t!("pushing the code to {host}: {error}", host = host.label, error = String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(JobWorkspace { repo, start, branch: job_branch(ctx, thread, agent)?, reset: false })
}

/// Fetch the turn checkpoints of `thread_id` from the host's copy of the
/// repository into `dir`'s, under the same ref names, so a turn that ran
/// there can be read and undone here.
pub fn fetch_checkpoints(host: &Environment, dir: &Path, thread_id: &str) -> Result<()> {
    let target = host.ssh_target.as_deref().with_context(|| t!("host {host} has no ssh target", host = host.label))?;
    let Response::Repo { path } = call(host, &Request::PrepareRepo { repo: repo_name(dir) })? else { bail!("{}", t!("unexpected reply")) };
    let spec = format!("+{refs}/{thread_id}/*:{refs}/{thread_id}/*", refs = axel_acp::checkpoint::REFS);
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_SSH_COMMAND", ssh_command_line())
        .args(["fetch", "--quiet", &format!("{target}:{path}"), &spec])
        .output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Fetch the job branches of `thread_id` from the host into the local repo:
/// `axel/<…>` itself, and `refs/axel/<host>/<branch>` for uncommitted work.
fn fetch_results(ctx: &Ctx, host: &Environment, thread_id: &str) -> Result<Vec<String>> {
    let Some(dir) = local_project_dir(ctx, thread_id)? else { return Ok(vec![]) };
    if !dir.join(".git").exists() {
        return Ok(vec![]);
    }
    let Response::Branches { branches } = call(host, &Request::Snapshot { thread_id: thread_id.to_string() })? else {
        bail!("{}", t!("unexpected reply"))
    };
    let target = host.ssh_target.as_deref().unwrap_or(&host.label);
    let checked_out = git(&dir, &["worktree", "list", "--porcelain"]).unwrap_or_default();
    let mut out = Vec::new();
    for b in branches {
        // A branch checked out here (a session that moved back) can't be
        // overwritten; its host copy goes beside it.
        let busy = checked_out.lines().any(|l| l.strip_prefix("branch refs/heads/") == Some(b.branch.as_str()));
        let head_ref = if busy { format!("refs/axel/{}/heads/{}", host.label, b.branch) } else { format!("refs/heads/{}", b.branch) };
        let local_head = git(&dir, &["rev-parse", "--verify", "--quiet", &head_ref]).ok();
        let wip_ref = format!("refs/axel/{}/{}", host.label, b.branch);
        let local_wip = git(&dir, &["rev-parse", "--verify", "--quiet", &wip_ref]).ok();
        let mut specs = Vec::new();
        if local_head.as_deref() != Some(b.head.as_str()) {
            specs.push(format!("+refs/heads/{}:{head_ref}", b.branch));
        }
        if let Some(w) = &b.wip
            && local_wip.as_deref() != Some(w.as_str())
        {
            specs.push(format!("+refs/axel/result/{}:{wip_ref}", b.branch));
        }
        if specs.is_empty() {
            continue;
        }
        let Response::Repo { path } = call(host, &Request::PrepareRepo { repo: repo_name(&dir) })? else { bail!("{}", t!("unexpected reply")) };
        let repo = format!("{target}:{path}");
        let fetched = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .env("GIT_SSH_COMMAND", ssh_command_line())
            .args(["fetch", "--quiet", &repo])
            .args(&specs)
            .output()?;
        if fetched.status.success() {
            let name = if busy { head_ref.clone() } else { b.branch.clone() };
            out.push(match &b.wip {
                Some(_) => format!("{name} (uncommitted work in {wip_ref})"),
                None => name,
            });
        } else {
            out.push(format!("{}: fetch failed: {}", b.branch, String::from_utf8_lossy(&fetched.stderr).trim()));
        }
    }
    Ok(out)
}

// ================================================================ on the host

fn repo_dir(repo: &str) -> Result<PathBuf> {
    if repo.is_empty() || repo.contains("..") || repo.contains('/') {
        bail!("bad repo name {repo:?}");
    }
    Ok(paths::home().join("repos").join(format!("{repo}.git")))
}

fn job_worktree(thread_id: &str, agent: &str) -> PathBuf {
    paths::home().join("worktrees").join(format!("{}-{agent}", id_prefix(thread_id)))
}

/// Characters of a thread id that name its directories and refs on a host.
const ID_PREFIX_CHARS: usize = 12;

/// The first [`ID_PREFIX_CHARS`] of an id (all of it when shorter).
fn id_prefix(id: &str) -> &str {
    id.get(..ID_PREFIX_CHARS).unwrap_or(id)
}

/// Record a job's agent, its peers, and its effort and policy on this host.
fn record_job_agent(ctx: &Ctx, job: &Job) -> Result<()> {
    // The agent as this host knows it: no key; it always runs on autopilot
    // here, since nobody is around to answer prompts (the guard still runs).
    // Its effort and policy come along, and the agents it may reach, so `@name` works.
    job.agent.insert_if_missing(ctx, axel_store::RuntimeMode::Autopilot)?;
    for p in &job.peers {
        p.insert_if_missing(ctx, axel_store::RuntimeMode::Autopilot)?;
    }
    ctx.store.set_agent_effort(&job.agent.pubkey, job.agent.effort)?;
    ctx.store.set_agent_policy(&job.agent.pubkey, &axel_store::AgentPolicy { reach: job.reach.clone(), budget: job.budget })?;
    Ok(())
}

/// Run a job on this host: learn the agent, hold its delegation, check out
/// its branch, and start a managed session in the `axel` Rex session.
fn start_job(ctx: &Ctx, job: &Job) -> Result<String> {
    let agent_pubkey = if job.instance {
        job_instance(ctx, job)?
    } else {
        accept_delegation(ctx, job)?;
        record_job_agent(ctx, job)?;
        job.agent.pubkey.clone()
    };
    let work_dir = job_work_dir(job)?;

    let attachments = unpack_files(&paths::home().join("attachments").join(id_prefix(&job.thread_id)), &job.attachments)?;
    let resume = match &job.resume {
        Some(t) => {
            write_transcript(&work_dir, t)?;
            Some(t.native_id.clone())
        }
        None => None,
    };
    let req = axel_tui::LaunchRequest {
        title: job.title.clone(),
        projects: vec![],
        agent_pubkey,
        workspace: axel_store::WorkspaceKind::InPlace,
        branch: None,
        thread_id: Some(job.thread_id.clone()),
        attachments: vec![],
    };
    let opts = launch::LaunchOptions {
        mode_cap: None,        target: launch::Target::NewWindow,
        runtime: Some(axel_store::SessionRuntime::Managed),
        prompt: Some(job.prompt.clone()),
        attachments,
        skills: job.skills.clone(),
        work_dir: Some(work_dir.clone()),
        resume,
    };
    let (session_id, mut spec) = match launch::launch(ctx, req, opts)? {
        launch::Launched::Managed { session_id, host_spec: Some(spec), .. } => (session_id, spec),
        launch::Launched::Managed { session_id, .. } => return Ok(session_id),
        _ => bail!("{} can't run as a managed session here (is its ACP adapter installed?)", job.agent.name),
    };
    spec.env.push(("PATH".into(), std::env::var("PATH").unwrap_or_default()));
    spec.env.push(("AXEL_KEYSTORE".into(), "file".into()));
    spec.env.push(("AXEL_NOTIFY".into(), "1".into()));
    if let Ok(h) = std::env::var("AXEL_HOME") {
        spec.env.push(("AXEL_HOME".into(), h));
    }
    if let Some(f) = &job.from {
        spec.env.push(("AXEL_PROMPT_FROM".into(), f.pubkey.clone()));
    }
    let label = format!("{} · {}", job.agent.name, axel_tui::util::ellipsize(&job.title, 30));
    // Without Rex (or when it refuses) the session host runs detached:
    // out of sight on the host, but working and syncing all the same.
    if run_in_rex(&spec, &work_dir, &label).is_err() {
        launch::spawn_detached(ctx, &spec, &session_id)?;
    }
    Ok(session_id)
}

/// A job from another device of our owner: this machine's own instance of
/// the agent's profile runs it, made now if it is the first time, under the
/// policy the job carries.  Returns the instance's key.
fn job_instance(ctx: &Ctx, job: &Job) -> Result<String> {
    ctx.store.get_thread(&job.thread_id)?.context("the thread hasn't arrived here yet")?;
    let profile_id = job.agent.profile_id.as_deref().context("a job for an instance names its profile")?;
    let profile = ctx.store.profile(profile_id)?.context("the agent's profile hasn't arrived here yet")?;
    let me = ctx.store.principal(&ctx.owner()?.public().to_base58())?;
    let owner = profile.owner.as_deref().context("the agent's profile has no owner")?;
    if ctx.store.principal(owner)? != me {
        bail!("{} belongs to another owner: its jobs need a delegation", profile.name);
    }
    let agent = super::device::local_instance(ctx, profile_id)?;
    for p in &job.peers {
        p.insert_if_missing(ctx, axel_store::RuntimeMode::Autopilot)?;
    }
    ctx.store.set_agent_policy(&agent.pubkey, &axel_store::AgentPolicy { reach: job.reach.clone(), budget: job.budget })?;
    debug_assert_eq!(agent.profile_id, profile_id);
    Ok(agent.pubkey)
}

/// Check a job's delegation (made here, for this thread, from its agent,
/// valid now) and hold it, so the job key can sign for the agent.
fn accept_delegation(ctx: &Ctx, job: &Job) -> Result<()> {
    ctx.store.get_thread(&job.thread_id)?.context("the thread hasn't arrived here yet")?;
    let key: axel_identity::PublicKey = job.job_key.parse()?;
    ctx.keystore.agent(&key)?.context("that job key wasn't made here")?;
    let deleg = axel_identity::Delegation::from_tag(&job.delegation)?;
    let now_secs = u64::try_from(axel_tui::util::now_secs()).context("the clock is before 1970")?;
    deleg.verify_for(&key, &job.thread_id, axel_store::kind::SESSION_START, now_secs)?;
    if deleg.delegator.to_base58() != job.agent.pubkey {
        bail!("the delegation is from another agent");
    }
    ctx.store.put_delegation(&job.job_key, &job.delegation, job.agent.auth_tag.as_deref())?;
    Ok(())
}

/// Where a job works: its branch checked out in a worktree of the host's
/// copy of the repo, or a scratch directory.
fn job_work_dir(job: &Job) -> Result<PathBuf> {
    let Some(ws) = &job.workspace else {
        let d = paths::home().join("scratch").join(id_prefix(&job.thread_id));
        std::fs::create_dir_all(&d)?;
        return Ok(d);
    };
    let repo = repo_dir(&ws.repo)?;
    let wt = job_worktree(&job.thread_id, &job.agent.name);
    if !wt.exists() {
        std::fs::create_dir_all(wt.parent().expect("joined onto the worktrees directory"))?;
        let exists = git(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", ws.branch)]).is_ok();
        let wt_s = wt.to_string_lossy().into_owned();
        if exists {
            git(&repo, &["worktree", "add", "--quiet", &wt_s, &ws.branch])?;
        } else {
            git(&repo, &["worktree", "add", "--quiet", "-b", &ws.branch, &wt_s, &ws.start])?;
        }
    }
    if ws.reset {
        // A moved session (the laptop has its newest work) or a branch the
        // owner named for a new thread.
        if let Some(kept) = reset_to_start(&wt, &ws.branch, &ws.start)? {
            eprintln!("axel: {} had work that never came back; kept at {kept}", ws.branch);
        }
    }
    Ok(wt)
}

/// Put `wt`'s `branch` at `start`, committed and uncommitted work alike.
/// Work there that `start` doesn't already contain (commits that never
/// came back, or uncommitted changes) is kept first under
/// `refs/axel/replaced/<branch>/<commit>`, which is returned.
fn reset_to_start(wt: &Path, branch: &str, start: &str) -> Result<Option<String>> {
    git(wt, &["checkout", "--quiet", branch])?;
    let current = snapshot_commit(wt, "axel: work replaced by a new start")?;
    let contained = git(wt, &["merge-base", "--is-ancestor", &current, start]).is_ok();
    let kept = if contained {
        None
    } else {
        let name = format!("refs/axel/replaced/{branch}/{current}");
        git(wt, &["update-ref", &name, &current])?;
        Some(name)
    };
    git(wt, &["reset", "--quiet", "--hard", start])?;
    git(wt, &["clean", "--quiet", "-fd"])?;
    Ok(kept)
}

/// The host's Rex CLI, if Rex is installed.
fn rex_cli() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        launch::which("rex").or_else(|| dirs::home_dir().map(|h| h.join(REX_IN_APP)).filter(|p| p.exists()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        launch::which("rex")
    }
}

/// Run the session host in a new window of the `axel` Rex session, so it
/// survives this SSH call, shows on any Rex client, and its notifications
/// reach them.
fn run_in_rex(spec: &axel_config::launch::LaunchSpec, cwd: &Path, label: &str) -> Result<()> {
    let rex = rex_cli().context("no rex here")?;
    let mut command: Vec<String> = vec!["/usr/bin/env".into()];
    command.extend(spec.env.iter().map(|(k, v)| format!("{k}={v}")));
    command.push(spec.program.clone());
    command.extend(spec.args.iter().cloned());
    let has_session = Command::new(&rex)
        .args(["session", "ls"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.split_whitespace().next() == Some(REX_SESSION)))
        .unwrap_or(false);
    let mut cmd = Command::new(&rex);
    if has_session {
        cmd.args(["run", "-s", REX_SESSION, "--focus=false", "--shell=none", "--label", label]);
    } else {
        cmd.args(["new", REX_SESSION, "--window", label, "--shell=none"]);
    }
    let out = cmd.arg("-c").arg(cwd).arg("--").args(&command).output()?;
    if !out.status.success() {
        bail!("rex: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Each job worktree of `thread_id`: its branch head, and a snapshot of its
/// uncommitted work under `refs/axel/result/<branch>`.
fn snapshot_branches(thread_id: &str) -> Result<Vec<RemoteBranch>> {
    let prefix = format!("{}-", id_prefix(thread_id));
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(paths::home().join("worktrees")) else { return Ok(out) };
    for e in entries.flatten() {
        if !e.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let wt = e.path();
        let Ok(branch) = git(&wt, &["symbolic-ref", "--short", "HEAD"]) else { continue };
        let head = git(&wt, &["rev-parse", "HEAD"])?;
        let snap = snapshot_commit(&wt, "axel: uncommitted work of a remote agent")?;
        let wip = if snap != head {
            git(&wt, &["update-ref", &format!("refs/axel/result/{branch}"), &snap])?;
            Some(snap)
        } else {
            None
        };
        out.push(RemoteBranch { branch, head, wip });
    }
    Ok(out)
}

// ===================================================================== git

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().context("running git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A commit of `dir`'s working tree on top of HEAD (tracked and untracked
/// files, not ignored ones), or HEAD itself when nothing changed.  The
/// user's index and branches are untouched.  (Turn checkpoints use the same
/// snapshots: `axel_acp::checkpoint`.)
pub fn snapshot_commit(dir: &Path, message: &str) -> Result<String> {
    axel_acp::checkpoint::snapshot_commit(dir, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_job_refuses_self_reentry_on_an_empty_thread() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            store: axel_store::Store::open_memory().unwrap(),
            keystore: axel_identity::Keystore::open_at(temp.path().join("keys.json"), false).unwrap(),
            rex: None,
        };
        let owner = ctx.owner().unwrap();
        let key = axel_identity::Keypair::generate();
        let pubkey = key.public().to_base58();
        let agent = ctx.store.insert_agent(&axel_store::NewAgent {
            pubkey: pubkey.clone(), name: "atlas".into(), ..Default::default()
        }).unwrap();
        let origin = ctx.store.create_thread(&owner, "origin", "origin", None).unwrap();
        let destination = ctx.store.create_thread(&owner, "destination", "destination", None).unwrap();
        let environment = ctx.store.local_environment().unwrap();
        let parent = ctx.store.start_session(&key, &axel_store::NewSession {
            thread_id: origin.id,
            agent_pubkey: pubkey.clone(),
            environment_id: environment.id.clone(),
            environment_label: environment.label.clone(),
            project_repo_key: None,
            harness: agent.harness,
            runtime_mode: agent.runtime_mode,
            runtime: axel_store::SessionRuntime::Managed,
            resumed_from: None,
        }).unwrap();
        let _caller = super::super::policy::act_as(&pubkey, Some(&parent.id));
        let error = start_remote(&ctx, &environment, &destination.id, &agent.name, "new task", (&[], vec![]), Start::Spawn).unwrap_err();
        assert!(error.to_string().contains("launch locally to keep its ancestry"), "{error:#}");
    }

    fn test_ctx(temp: &Path) -> Ctx {
        Ctx {
            store: axel_store::Store::open_memory().unwrap(),
            keystore: axel_identity::Keystore::open_at(temp.join("keys.json"), false).unwrap(),
            rex: None,
        }
    }

    /// A repo with one commit on `main`.
    fn test_repo(dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&repo).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "--quiet", "-b", "main"]);
        std::fs::write(repo.join("README"), "hi").unwrap();
        run(&["add", "README"]);
        run(&["commit", "--quiet", "-m", "first"]);
        repo.canonicalize().unwrap()
    }

    fn add_agent(ctx: &Ctx, name: &str) -> axel_store::Agent {
        let pubkey = axel_identity::Keypair::generate().public().to_base58();
        ctx.store.insert_agent(&axel_store::NewAgent { pubkey, name: name.into(), ..Default::default() }).unwrap()
    }

    fn start_session(ctx: &Ctx, thread: &str, agent: &axel_store::Agent) {
        let environment = ctx.store.local_environment().unwrap();
        ctx.store.start_session(&ctx.owner().unwrap(), &axel_store::NewSession {
            thread_id: thread.into(),
            agent_pubkey: agent.pubkey.clone(),
            environment_id: environment.id.clone(),
            environment_label: environment.label.clone(),
            project_repo_key: None,
            harness: agent.harness.clone(),
            runtime_mode: agent.runtime_mode,
            runtime: axel_store::SessionRuntime::Managed,
            resumed_from: None,
        }).unwrap();
    }

    #[test]
    fn a_remote_thread_with_a_named_worktree_gives_that_branch_to_its_first_job() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(temp.path());
        let repo = test_repo(temp.path());
        let atlas = add_agent(&ctx, "atlas");
        let orion = add_agent(&ctx, "orion");

        check_named_branch(std::slice::from_ref(&repo), "feat/remote").unwrap();
        let thread = super::super::thread::record_remote_thread(&ctx, "Remote work", std::slice::from_ref(&repo), Some("feat/remote")).unwrap();
        let projects = ctx.store.thread_projects(&thread.id).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            projects[0].workspace,
            axel_store::ThreadWorkspace { kind: axel_store::WorkspaceKind::Worktree, branch: Some("feat/remote".into()), worktree_path: None },
            "nothing is checked out here; the branch lives on the host"
        );
        assert_eq!(remote_branch_project(&ctx, &thread.id).unwrap().as_deref(), Some(repo.as_path()), "the code goes from the project itself");
        assert!(!axel_config::git::branch_exists(&repo, "feat/remote"), "no local branch until it comes back");

        // Before any session: the agent starting now is the first.
        assert_eq!(job_branch(&ctx, &thread, "atlas").unwrap(), "feat/remote");
        start_session(&ctx, &thread.id, &atlas);
        assert_eq!(job_branch(&ctx, &thread, "atlas").unwrap(), "feat/remote", "the first agent keeps it, e.g. moving home");
        assert_eq!(job_branch(&ctx, &thread, "orion").unwrap(), "axel/remote-work-orion", "two worktrees can't share a branch");
        start_session(&ctx, &thread.id, &orion);
        assert_eq!(job_branch(&ctx, &thread, "atlas").unwrap(), "feat/remote");
    }

    #[test]
    fn a_remote_thread_without_a_named_worktree_keeps_per_job_branches() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(temp.path());
        let repo = test_repo(temp.path());
        let thread = super::super::thread::record_remote_thread(&ctx, "Remote work", std::slice::from_ref(&repo), None).unwrap();
        let projects = ctx.store.thread_projects(&thread.id).unwrap();
        assert_eq!(projects[0].workspace.kind, axel_store::WorkspaceKind::InPlace);
        assert_eq!(remote_branch_project(&ctx, &thread.id).unwrap(), None);
        assert_eq!(job_branch(&ctx, &thread, "atlas").unwrap(), "axel/remote-work-atlas");
    }

    #[test]
    fn a_remote_thread_refuses_a_worktree_it_cannot_honor_before_recording_anything() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(temp.path());
        let repo = test_repo(temp.path());
        add_agent(&ctx, "atlas");
        // Never reached over SSH: every case is refused first.
        ctx.store.put_host("host-1", "mini", "mini.invalid", "pk", None).unwrap();
        let plain = temp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        git(&repo, &["branch", "taken"]).unwrap();
        // A previous branch, so `@{-1}` expands to something.
        git(&repo, &["checkout", "--quiet", "taken"]).unwrap();
        git(&repo, &["checkout", "--quiet", "main"]).unwrap();

        let refused = |host: &str, projects: &[PathBuf], worktree: &str| {
            new_thread_remote(&ctx, host, "Remote work", projects, "atlas", &[], Some(worktree)).unwrap_err().to_string()
        };
        assert!(refused("nowhere", std::slice::from_ref(&repo), "feat/x").contains("no host named"));
        assert!(refused("mini", &[], "feat/x").contains("needs a project"));
        assert!(refused("mini", std::slice::from_ref(&plain), "feat/x").contains("isn't a git repository"));
        assert!(refused("mini", std::slice::from_ref(&repo), "bad..name").contains("isn't a valid branch name"));
        assert!(refused("mini", std::slice::from_ref(&repo), "-bad").contains("isn't a valid branch name"));
        assert!(refused("mini", std::slice::from_ref(&repo), "HEAD").contains("isn't a valid branch name"));
        for bad in ["@{-1}", "@", "feat@{1}"] {
            assert!(refused("mini", std::slice::from_ref(&repo), bad).contains("isn't a valid branch name"), "{bad}");
        }
        assert!(refused("mini", std::slice::from_ref(&repo), "taken").contains("already exists"));
        assert!(ctx.store.list_threads(axel_store::ThreadFilter::default()).unwrap().is_empty(), "a refused thread isn't recorded");

        // The branch checked out here can go: the job starts from it.
        check_named_branch(std::slice::from_ref(&repo), "main").unwrap();
    }

    #[test]
    fn a_new_start_keeps_work_the_branch_had_that_never_came_back() {
        let temp = tempfile::tempdir().unwrap();
        let repo = test_repo(temp.path());
        let commit = |msg: &str| {
            std::fs::write(repo.join("work"), msg).unwrap();
            git(&repo, &["add", "work"]).unwrap();
            git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "--quiet", "-m", msg]).unwrap();
            git(&repo, &["rev-parse", "HEAD"]).unwrap()
        };
        let start = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        git(&repo, &["checkout", "--quiet", "-b", "feat/remote"]).unwrap();
        let unsynced = commit("never came back");

        // Committed work start doesn't contain is kept, then replaced.
        let kept = reset_to_start(&repo, "feat/remote", &start).unwrap().expect("kept");
        assert_eq!(kept, format!("refs/axel/replaced/feat/remote/{unsynced}"));
        assert_eq!(git(&repo, &["rev-parse", &kept]).unwrap(), unsynced);
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), start);

        // Uncommitted work is kept too.
        std::fs::write(repo.join("README"), "changed").unwrap();
        let kept = reset_to_start(&repo, "feat/remote", &start).unwrap().expect("kept");
        assert_eq!(git(&repo, &["show", &format!("{kept}:README")]).unwrap(), "changed");
        assert_eq!(std::fs::read_to_string(repo.join("README")).unwrap(), "hi");

        // Nothing new: nothing kept.
        let ahead = commit("ahead");
        git(&repo, &["reset", "--quiet", "--hard", &start]).unwrap();
        assert_eq!(reset_to_start(&repo, "feat/remote", &ahead).unwrap(), None);
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), ahead);
    }

    #[test]
    fn a_local_session_on_a_remote_branch_thread_waits_for_the_branch() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(temp.path());
        let repo = test_repo(temp.path());
        let thread = super::super::thread::record_remote_thread(&ctx, "Remote work", std::slice::from_ref(&repo), Some("feat/remote")).unwrap();
        let error = launch::existing_project_dir(&ctx, &thread.id, false).unwrap_err();
        assert!(error.to_string().contains("axel sync"), "{error:#}");

        // Named after the branch checked out here: that checkout is the place.
        let current = super::super::thread::record_remote_thread(&ctx, "On main", std::slice::from_ref(&repo), Some("main")).unwrap();
        let (dir, _) = launch::existing_project_dir(&ctx, &current.id, false).unwrap().unwrap();
        assert_eq!(dir, repo);
    }

    #[test]
    fn skills_linked_in_from_a_home_repo_copy_as_their_files() {
        let root = tempfile::tempdir().unwrap();
        let home_repo = root.path().join("home-repo").join("review");
        std::fs::create_dir_all(&home_repo).unwrap();
        std::fs::write(home_repo.join("SKILL.md"), "review rules").unwrap();
        let skills = root.path().join("skills");
        std::fs::create_dir_all(skills.join("local")).unwrap();
        std::fs::write(skills.join("local").join("SKILL.md"), "local rules").unwrap();
        std::os::unix::fs::symlink(&home_repo, skills.join("review")).unwrap();
        std::os::unix::fs::symlink(home_repo.join("SKILL.md"), skills.join("one-file.md")).unwrap();
        std::os::unix::fs::symlink(root.path().join("nowhere"), skills.join("dangling")).unwrap();

        let staged = tempfile::tempdir().unwrap();
        let mut copied = CopyTotals::default();
        stage(&skills, staged.path(), &mut copied).unwrap();

        let review = staged.path().join("review");
        assert!(std::fs::symlink_metadata(&review).unwrap().is_dir(), "a linked skill is a real directory");
        assert_eq!(std::fs::read_to_string(review.join("SKILL.md")).unwrap(), "review rules");
        assert!(std::fs::symlink_metadata(staged.path().join("one-file.md")).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(staged.path().join("local").join("SKILL.md")).unwrap(), "local rules");
        assert!(std::fs::symlink_metadata(staged.path().join("dangling")).is_err(), "a link to nothing is skipped");
        assert_eq!(copied.files, 3);
    }

    /// Stage `dir` the way [`copy_dir`] does.
    fn stage(dir: &Path, staged: &Path, copied: &mut CopyTotals) -> Result<()> {
        stage_dir(dir, staged, &mut vec![std::fs::canonicalize(dir).unwrap()], copied)
    }

    #[test]
    fn a_symlink_loop_in_the_skills_is_skipped() {
        let root = tempfile::tempdir().unwrap();
        let skills = root.path().join("skills");
        std::fs::create_dir_all(skills.join("review")).unwrap();
        std::fs::write(skills.join("review").join("SKILL.md"), "rules").unwrap();
        std::os::unix::fs::symlink(&skills, skills.join("review").join("up")).unwrap();
        let staged = tempfile::tempdir().unwrap();
        let mut copied = CopyTotals::default();
        stage(&skills, staged.path(), &mut copied).unwrap();
        assert!(staged.path().join("review").join("SKILL.md").is_file());
        assert!(std::fs::symlink_metadata(staged.path().join("review").join("up")).is_err(), "the loop is not followed");
        assert_eq!(copied.files, 1);
    }

    #[test]
    fn skills_nested_past_the_depth_limit_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let deep = (0..=COPY_DEPTH_MAX).fold(root.path().to_path_buf(), |p, i| p.join(format!("d{i}")));
        std::fs::create_dir_all(&deep).unwrap();
        let staged = tempfile::tempdir().unwrap();
        let error = stage(root.path(), staged.path(), &mut CopyTotals::default()).unwrap_err();
        assert!(format!("{error:#}").contains("directories deep"), "{error:#}");
    }

    #[test]
    fn skills_past_the_file_limit_are_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("SKILL.md"), "x").unwrap();
        let staged = tempfile::tempdir().unwrap();
        let mut copied = CopyTotals { files: COPY_FILES_MAX, bytes: 0 };
        let error = stage(root.path(), staged.path(), &mut copied).unwrap_err();
        assert!(format!("{error:#}").contains("to copy"), "{error:#}");
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "--quiet"],
            vec!["config", "user.email", "t@t"],
            vec!["config", "user.name", "t"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["commit", "--quiet", "--allow-empty", "-m", "root"],
        ] {
            git(d.path(), &args).unwrap();
        }
        d
    }

    #[test]
    fn claude_files_conversations_under_the_mangled_path() {
        assert_eq!(
            claude_project_name(Path::new("/Users/ludo/.axel/worktrees/3c13d6a04d4e-orion")),
            "-Users-ludo--axel-worktrees-3c13d6a04d4e-orion"
        );
        let d = tempfile::tempdir().unwrap();
        let jsonl = format!(
            "{{\"type\":\"user\",\"cwd\":\"/nowhere\"}}\n{{\"type\":\"assistant\",\"cwd\":{:?}}}\n{{\"type\":\"summary\"}}\n",
            d.path().to_string_lossy()
        );
        assert_eq!(transcript_cwd(&jsonl).as_deref(), Some(d.path()), "the last cwd that exists");
        assert!(write_transcript(d.path(), &Transcript { native_id: "../x".into(), jsonl: String::new() }).is_err());
    }

    #[test]
    fn attachments_travel_with_safe_names() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("shot.png");
        std::fs::write(&a, [0u8, 159, 146, 150]).unwrap();
        let blobs = pack_files(std::slice::from_ref(&a)).unwrap();
        assert_eq!(blobs[0].name, "shot.png");
        let evil = FileBlob { name: "../../.ssh/authorized_keys".into(), data: blobs[0].data.clone() };
        let out = d.path().join("in");
        let paths = unpack_files(&out, &[blobs[0].clone(), evil]).unwrap();
        assert_eq!(std::fs::read(&paths[0]).unwrap(), [0u8, 159, 146, 150]);
        for p in &paths {
            assert_eq!(p.parent(), Some(out.as_path()), "{} stays in the folder", p.display());
        }
        assert!(paths[0].to_string_lossy().ends_with("-0-shot.png"));
    }

    #[test]
    fn work_coming_back_lands_in_a_worktree_with_the_uncommitted_part_uncommitted() {
        let d = repo();
        let root = d.path();
        git(root, &["checkout", "--quiet", "-b", "axel/fix-orion"]).unwrap();
        std::fs::write(root.join("done.rs"), "// committed on the host").unwrap();
        git(root, &["add", "."]).unwrap();
        git(root, &["commit", "--quiet", "-m", "host commit"]).unwrap();
        std::fs::write(root.join("wip.rs"), "// not committed yet").unwrap();
        let wip = snapshot_commit(root, "wip").unwrap();
        git(root, &["update-ref", "refs/axel/mini/axel/fix-orion", &wip]).unwrap();
        std::fs::remove_file(root.join("wip.rs")).unwrap();
        git(root, &["checkout", "--quiet", "-"]).unwrap();

        let trees = tempfile::tempdir().unwrap();
        let wt = checkout_returned_in(root, "mini", "axel/fix-orion", trees.path()).unwrap();
        assert!(wt.join("done.rs").exists() && wt.join("wip.rs").exists());
        let status = git(&wt, &["status", "--porcelain"]).unwrap();
        assert_eq!(status, "?? wip.rs", "the host's uncommitted work is uncommitted here");
        // Again, with local changes: nothing is clobbered.
        std::fs::write(wt.join("wip.rs"), "// edited here").unwrap();
        let again = checkout_returned_in(root, "mini", "axel/fix-orion", trees.path()).unwrap();
        assert_eq!(std::fs::canonicalize(again).unwrap(), std::fs::canonicalize(&wt).unwrap());
        assert_eq!(std::fs::read_to_string(wt.join("wip.rs")).unwrap(), "// edited here");
    }

    #[test]
    fn an_agents_effort_travels_to_the_host_in_the_job_like_its_model() {
        use axel_store::{Effort, Harness};
        let temp = tempfile::tempdir().unwrap();
        let ctx = Ctx { store: axel_store::Store::open_memory().unwrap(), keystore: axel_identity::Keystore::open_at(temp.path().join("keys.json"), false).unwrap(), rex: None };
        let atlas = ctx
            .store
            .insert_agent(&axel_store::NewAgent { pubkey: "pk-atlas".into(), name: "atlas".into(), harness: Harness::Codex, model: Some("gpt-5.5".into()), effort: Some(Effort::Xhigh), ..Default::default() })
            .unwrap();

        // From here: the job's agent profile carries both.
        let wire = serde_json::to_value(JobAgent::of(&atlas)).unwrap();
        assert_eq!((&wire["model"], &wire["effort"]), (&serde_json::json!("gpt-5.5"), &serde_json::json!("xhigh")));

        // On a host that has not met the agent: its record there has both, which is what its session reads.
        let host = Ctx { store: axel_store::Store::open_memory().unwrap(), keystore: axel_identity::Keystore::open_at(temp.path().join("host-keys.json"), false).unwrap(), rex: None };
        let arrived: JobAgent = serde_json::from_value(wire.clone()).unwrap();
        arrived.insert_if_missing(&host, axel_store::RuntimeMode::Autopilot).unwrap();
        let there = host.store.agent_by_pubkey("pk-atlas").unwrap().unwrap();
        assert_eq!((there.model.as_deref(), there.effort), (Some("gpt-5.5"), Some(Effort::Xhigh)));

        // A job from a build without the field is an agent with no effort.
        let mut older = wire.clone();
        older.as_object_mut().unwrap().remove("effort");
        assert_eq!(serde_json::from_value::<JobAgent>(older).unwrap().effort, None);
        // A level this build does not know is no effort either, not a refused job.
        let mut newer = wire.clone();
        newer["effort"] = serde_json::json!("ludicrous");
        assert_eq!(serde_json::from_value::<JobAgent>(newer).unwrap().effort, None);
        // Nor is the job refused when the effort is not a string at all.
        for not_a_level in [serde_json::json!(3), serde_json::json!(true), serde_json::json!(["high"]), serde_json::json!({ "level": "high" })] {
            let mut odd = wire.clone();
            odd["effort"] = not_a_level.clone();
            let agent = serde_json::from_str::<JobAgent>(&odd.to_string()).unwrap_or_else(|e| panic!("effort {not_a_level}: {e}"));
            assert_eq!((agent.effort, agent.model.as_deref()), (None, Some("gpt-5.5")), "effort {not_a_level}");
        }
        // And a field this build does not know is passed over, which is what a host
        // that predates `effort` does with it.
        let mut unknown = wire;
        unknown["a_later_field"] = serde_json::json!({ "x": 1 });
        assert_eq!(serde_json::from_value::<JobAgent>(unknown).unwrap().name, "atlas");
    }

    /// A host whose key `home` linked, holding `home`'s profile `reviewer`.
    fn linked_host(temp: &Path, home: &axel_identity::Keypair, profile_owner: &axel_identity::Keypair) -> (Ctx, String, String) {
        use axel_inbox::EnvelopeBuilder;
        let host = Ctx { store: axel_store::Store::open_memory().unwrap(), keystore: axel_identity::Keystore::open_at(temp.join("host-keys.json"), false).unwrap(), rex: None };
        let host_kp = host.owner().unwrap();
        let consent = Some(axel_identity::consent_to_link(&host_kp, &home.public()));
        let link = axel_store::DeviceRecord { op: axel_store::DeviceOp::Link, device: host_kp.public().to_base58(), label: "linux".into(), route: Some(axel_store::PairingRoute::Ssh), consent };
        host.store.post(&EnvelopeBuilder::new(axel_store::kind::OWNER_DEVICE, serde_json::to_string(&link).unwrap()).sign(home).unwrap()).unwrap();
        let profile = axel_store::ProfileWire {
            profile_id: "p-reviewer".into(),
            owner: profile_owner.public().to_base58(),
            name: "reviewer".into(),
            harness: axel_store::Harness::Claude,
            model: None,
            effort: None,
            skills: vec![],
            prompt: None,
            color: None,
            runtime_mode: axel_store::RuntimeMode::Autopilot,
            archived: false,
            merged_into: None,
        };
        let env = EnvelopeBuilder::new(axel_store::kind::AGENT_PROFILE, serde_json::to_string(&profile).unwrap()).sign(profile_owner).unwrap();
        // A stranger's profile is refused by the store; a test of the job check
        // then needs it in place anyway, as a host that ran its jobs would have it.
        if host.store.append(&env).unwrap().rejected_reason.is_some() {
            host.store.insert_agent(&axel_store::NewAgent {
                pubkey: axel_identity::Keypair::generate().public().to_base58(),
                name: "reviewer".into(),
                profile_id: Some("p-reviewer".into()),
                auth_tag: Some(axel_identity::attest(profile_owner, &axel_identity::Keypair::generate().public(), "").unwrap().to_tag()),
                ..Default::default()
            }).unwrap();
        }
        let thread = host.store.create_thread(home, "t", "intent", None).unwrap();
        (host, thread.id, "p-reviewer".into())
    }

    fn instance_job(thread_id: &str, profile_id: &str) -> Job {
        Job {
            thread_id: thread_id.into(),
            title: "t".into(),
            agent: JobAgent { pubkey: "pk-home-instance".into(), name: "reviewer".into(), harness: axel_store::Harness::Claude, model: None, effort: None, skills: vec![], prompt: None, color: None, auth_tag: None, profile_id: Some(profile_id.into()) },
            job_key: String::new(),
            delegation: vec![],
            prompt: "review".into(),
            from: None,
            workspace: None,
            attachments: vec![],
            skills: vec![],
            resume: None,
            reach: axel_store::Reach::default(),
            budget: axel_store::Budget::default(),
            peers: vec![],
            instance: true,
        }
    }

    #[test]
    fn a_job_from_another_device_of_ours_runs_this_devices_own_instance() {
        let temp = tempfile::tempdir().unwrap();
        let home = axel_identity::Keypair::generate();
        let (host, thread_id, profile_id) = linked_host(temp.path(), &home, &home);
        let first = job_instance(&host, &instance_job(&thread_id, &profile_id)).unwrap();
        assert_ne!(first, "pk-home-instance", "it signs as itself, not as the home's instance");
        let agent = host.store.agent_by_pubkey(&first).unwrap().unwrap();
        assert_eq!((agent.profile_id.as_str(), agent.device.as_deref()), ("p-reviewer", None));
        assert!(host.keystore.agent(&first.parse().unwrap()).unwrap().is_some(), "its key is here");
        assert!(host.store.unannounced_instances().unwrap().is_empty(), "and it was announced");
        let again = job_instance(&host, &instance_job(&thread_id, &profile_id)).unwrap();
        assert_eq!(again, first, "the next job reuses it");
    }

    #[test]
    fn a_job_for_another_owners_profile_needs_a_delegation() {
        let temp = tempfile::tempdir().unwrap();
        let (home, stranger) = (axel_identity::Keypair::generate(), axel_identity::Keypair::generate());
        let (host, thread_id, profile_id) = linked_host(temp.path(), &home, &stranger);
        let refused = job_instance(&host, &instance_job(&thread_id, &profile_id)).unwrap_err();
        assert!(format!("{refused:#}").contains("another owner"), "{refused:#}");
        let missing = job_instance(&host, &instance_job(&thread_id, "p-unknown")).unwrap_err();
        assert!(format!("{missing:#}").contains("hasn't arrived"), "{missing:#}");
    }

    #[test]
    fn a_job_sets_effort_for_an_agent_the_host_already_knows() {
        use axel_store::{Effort, Harness};
        let temp = tempfile::tempdir().unwrap();
        let host = Ctx { store: axel_store::Store::open_memory().unwrap(), keystore: axel_identity::Keystore::open_at(temp.path().join("host-keys.json"), false).unwrap(), rex: None };
        host.store
            .insert_agent(&axel_store::NewAgent { pubkey: "pk-atlas".into(), name: "atlas".into(), harness: Harness::Codex, model: Some("older-model".into()), effort: None, ..Default::default() })
            .unwrap();
        let peer_before = host
            .store
            .insert_agent(&axel_store::NewAgent { pubkey: "pk-orion".into(), name: "orion".into(), harness: Harness::Claude, model: Some("peer-model".into()), effort: Some(Effort::Low), ..Default::default() })
            .unwrap();

        let laptop = axel_store::Store::open_memory().unwrap();
        let local_atlas = laptop
            .insert_agent(&axel_store::NewAgent { pubkey: "pk-atlas".into(), name: "atlas".into(), harness: Harness::Codex, model: Some("newer-model".into()), effort: Some(Effort::High), ..Default::default() })
            .unwrap();
        let local_orion = laptop
            .insert_agent(&axel_store::NewAgent { pubkey: "pk-orion".into(), name: "orion".into(), harness: Harness::Claude, model: Some("other-peer-model".into()), effort: Some(Effort::Max), ..Default::default() })
            .unwrap();
        let job: Job = serde_json::from_value(
            serde_json::to_value(Job {
                thread_id: "t1".into(),
                title: "fix it".into(),
                agent: JobAgent::of(&local_atlas),
                job_key: "jk".into(),
                delegation: vec![],
                prompt: "fix it".into(),
                from: None,
                workspace: None,
                attachments: vec![],
                skills: vec![],
                resume: None,
                reach: axel_store::Reach::default(),
                budget: axel_store::Budget::default(),
                peers: vec![JobAgent::of(&local_orion)],
                instance: false,
            })
            .unwrap(),
        )
        .unwrap();

        record_job_agent(&host, &job).unwrap();
        let there = host.store.agent_by_pubkey("pk-atlas").unwrap().unwrap();
        assert_eq!((there.model.as_deref(), there.effort), (Some("older-model"), Some(Effort::High)));
        assert_eq!(host.store.agent_by_pubkey("pk-orion").unwrap().unwrap(), peer_before);
    }

    #[test]
    fn a_job_with_no_effort_clears_it_for_an_agent_the_host_already_knows() {
        use axel_store::{Effort, Harness};
        let temp = tempfile::tempdir().unwrap();
        let host = Ctx { store: axel_store::Store::open_memory().unwrap(), keystore: axel_identity::Keystore::open_at(temp.path().join("host-keys.json"), false).unwrap(), rex: None };
        host.store
            .insert_agent(&axel_store::NewAgent { pubkey: "pk-atlas".into(), name: "atlas".into(), harness: Harness::Codex, model: Some("older-model".into()), effort: Some(Effort::High), ..Default::default() })
            .unwrap();

        let laptop = axel_store::Store::open_memory().unwrap();
        let local_atlas = laptop
            .insert_agent(&axel_store::NewAgent { pubkey: "pk-atlas".into(), name: "atlas".into(), harness: Harness::Codex, model: Some("newer-model".into()), effort: None, ..Default::default() })
            .unwrap();
        let job: Job = serde_json::from_value(
            serde_json::to_value(Job {
                thread_id: "t1".into(),
                title: "fix it".into(),
                agent: JobAgent::of(&local_atlas),
                job_key: "jk".into(),
                delegation: vec![],
                prompt: "fix it".into(),
                from: None,
                workspace: None,
                attachments: vec![],
                skills: vec![],
                resume: None,
                reach: axel_store::Reach::default(),
                budget: axel_store::Budget::default(),
                peers: vec![],
                instance: false,
            })
            .unwrap(),
        )
        .unwrap();

        record_job_agent(&host, &job).unwrap();
        let there = host.store.agent_by_pubkey("pk-atlas").unwrap().unwrap();
        assert_eq!((there.model.as_deref(), there.effort), (Some("older-model"), None));
    }

    #[test]
    fn requests_round_trip_as_json() {
        let r: Request = serde_json::from_str(&serde_json::to_string(&Request::PullItems { cursor: 7 }).unwrap()).unwrap();
        assert!(matches!(r, Request::PullItems { cursor: 7 }));
        assert!(repo_dir("../x").is_err() && repo_dir("a/b").is_err() && repo_dir("github.com__a__b").is_ok());
        assert_eq!(shell_quote("ControlPath=/a b/%C"), "'ControlPath=/a b/%C'");
    }

    #[test]
    fn remote_path_places_version_manager_shims_and_linux_toolchains_before_system_dirs() {
        let entries: Vec<&str> = REMOTE_PATH.split(':').collect();
        let expected_order = [
            "$HOME/.local/bin",
            "$HOME/.local/share/mise/shims",
            "$HOME/.asdf/shims",
            "$HOME/.volta/bin",
            "$HOME/.cargo/bin",
            "/home/linuxbrew/.linuxbrew/bin",
            "/home/linuxbrew/.linuxbrew/sbin",
            "/usr/local/bin",
            "/usr/bin",
        ];
        let positions: Vec<usize> = expected_order
            .iter()
            .map(|dir| entries.iter().position(|e| e == dir).unwrap_or_else(|| panic!("REMOTE_PATH missing {dir}: {REMOTE_PATH}")))
            .collect();
        for pair in positions.windows(2) {
            assert!(pair[0] < pair[1], "REMOTE_PATH out of order: {REMOTE_PATH}");
        }
    }

    #[test]
    fn tar_dir_omits_appledouble_and_xattr_headers() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("SKILL.md");
        std::fs::write(&file, "rules").unwrap();
        #[cfg(target_os = "macos")]
        {
            let status = Command::new("xattr").args(["-w", "com.example.axel_test", "1"]).arg(&file).status().unwrap();
            assert!(status.success(), "setting an xattr on the temp file");
        }

        let archive = tar_dir(root.path()).unwrap();
        let mut child = Command::new("tar").args(["-tf", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(&archive).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "tar -tf -: {}", String::from_utf8_lossy(&out.stderr));
        let members: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
        assert!(members.iter().any(|m| m.ends_with("SKILL.md")), "missing SKILL.md in {members:?}");
        assert!(
            members.iter().all(|m| !m.starts_with("._") && !m.contains("/._")),
            "unexpected AppleDouble member in {members:?}"
        );
        assert!(
            !archive.windows(b"LIBARCHIVE.xattr".len()).any(|w| w == b"LIBARCHIVE.xattr"),
            "archive carried macOS LIBARCHIVE.xattr header"
        );
    }

    #[test]
    fn install_plan_uses_homebrew_on_darwin_and_package_manager_hint_on_linux() {
        let missing = |items: &[&str]| items.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        assert_eq!(
            install_plan("mini", "Darwin arm64", &missing(&["node", "claude"])).unwrap(),
            vec!["brew install node", "npm install -g @anthropic-ai/claude-code"]
        );
        let darwin_git = install_plan("mini", "Darwin arm64", &missing(&["git"])).unwrap_err();
        assert!(format!("{darwin_git:#}").contains("xcode-select --install"), "{darwin_git:#}");

        assert_eq!(install_plan("linux-box", "Linux x86_64", &missing(&[])).unwrap(), Vec::<&str>::new());

        let linux_git = install_plan("linux-box", "Linux x86_64", &missing(&["git"])).unwrap_err();
        let linux_git_msg = format!("{linux_git:#}");
        assert!(linux_git_msg.contains("linux-box"), "{linux_git_msg}");
        assert!(linux_git_msg.contains("Linux x86_64"), "{linux_git_msg}");
        assert!(linux_git_msg.contains("git"), "{linux_git_msg}");
        assert!(!linux_git_msg.contains("xcode-select"), "{linux_git_msg}");

        let linux_tools = install_plan("linux-box", "Linux aarch64", &missing(&["node", "claude"])).unwrap_err();
        let linux_tools_msg = format!("{linux_tools:#}");
        assert!(linux_tools_msg.contains("linux-box"), "{linux_tools_msg}");
        assert!(linux_tools_msg.contains("Linux aarch64"), "{linux_tools_msg}");
        assert!(linux_tools_msg.contains("node, claude"), "{linux_tools_msg}");
        assert!(!linux_tools_msg.contains("brew"), "{linux_tools_msg}");
    }

    #[test]
    fn validate_release_version_accepts_only_three_part_release_versions() {
        for valid in ["0.3.168", "1.0.0"] {
            assert!(validate_release_version(valid).is_ok(), "expected valid: {valid:?}");
        }
        for invalid in [
            "",
            ".",
            ".1",
            "1.",
            "1..2",
            "42",
            "0.3",
            "1.2.3.4",
            "0.3.168-rc.1",
            "0.3.168+local.abc",
            "0.3.1; id",
        ] {
            assert!(validate_release_version(invalid).is_err(), "expected error: {invalid:?}");
        }
    }
}
