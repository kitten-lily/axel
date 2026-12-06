//! Outside Rex (an agent's shell), `axel thread new`, `spawn` and `resume`
//! start the session host detached: the command returns, the session
//! outlives it, and a host that dies leaves no `running` row behind.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use axel_store::{SessionFilter, SessionState, SessionUpdate, Store};

/// Longest a `thread` command may take to return: the host's startup, not
/// its whole session.
const RETURN_SECS_MAX: u64 = 15;
/// Longest the test waits for the host to get somewhere.
const WAIT_SECS_MAX: u64 = 20;

/// A stand-in ACP agent that stays up: it records the launch inputs it
/// inherited (none, it should be), every line it gets, and answers each
/// request, a prompt with an ended turn.  Its "harness", a child, takes a
/// second to write its conversation when stopped (`agent.flushed`); each
/// start notes whether an earlier one had finished that (`agent.starts`).
const ACP_AGENT: &str = r#"#!/bin/sh
{ echo started; env | grep -E '^AXEL_(PROMPT|PROMPT_FROM|PROMPT_SKILLS|ATTACHMENTS|CWD|RESUME)='; } >> "$HOME/agent.env"
if [ -f "$HOME/agent.flushed" ]; then echo flushed; else echo fresh; fi >> "$HOME/agent.starts"
sh -c 'trap "sleep 1; echo flushed >> \"$HOME/agent.flushed\"; exit 0" TERM; while kill -0 $PPID 2>/dev/null; do sleep 0.1; done' &
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$HOME/agent.received"
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\("[^"]*"\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"native-1","_meta":{"axel":{"availableCommands":[{"name":"test-notes","description":"Test notes","_meta":{"axel":{"kind":"skill","path":"/project/test-notes/SKILL.md"}}},{"name":"test-notes","description":"Test notes","_meta":{"axel":{"kind":"skill","path":"/personal/test-notes/SKILL.md"}}}]}}}}\n' "$id" ;;
    *'"method":"session/load"'*)
      if [ -f "$HOME/agent.reject-load" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"test rejected session/load"}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      fi ;;
    *'"method":"session/prompt"'*'hold for schema'*)
      while [ ! -f "$HOME/agent.release" ]; do sleep 0.05; done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
    *'"method":"session/prompt"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
    *'"method":'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

struct Home {
    dir: tempfile::TempDir,
    /// The `axel` the commands run (and their hosts: a host runs its caller's binary).
    exe: PathBuf,
}

impl Home {
    fn new() -> Home {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let agent = dir.path().join("bin").join("acp-agent");
        std::fs::write(&agent, ACP_AGENT).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = Home { dir, exe: PathBuf::from(env!("CARGO_BIN_EXE_axel")) };
        home.ok(&["agent", "new", "gus", agent.to_str().unwrap()], &[]);
        home
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// `axel` with no Rex in its environment, as in an agent's shell, plus
    /// `env`.
    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut c = Command::new(&self.exe);
        c.env_clear()
            .env("HOME", self.path())
            .env("AXEL_HOME", self.path().join(".axel"))
            .env("AXEL_KEYSTORE", "file")
            .env("PATH", format!("{}:/usr/bin:/bin", self.path().join("bin").display()))
            .envs(env.iter().copied())
            .current_dir(self.path())
            .stdin(Stdio::null())
            .args(args);
        c
    }

    /// Run `axel args`, check it returned in time and succeeded, then kill
    /// its process group.
    fn ok(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.ok_command(self.command(args, env))
    }

    fn ok_command(&self, mut command: Command) -> Output {
        let args: Vec<_> = command.get_args().map(|arg| arg.to_os_string()).collect();
        let started = Instant::now();
        let mut child = command.process_group(0).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(RETURN_SECS_MAX) {
                // SAFETY: kill has no memory-safety preconditions.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                panic!("axel {args:?} did not return within {RETURN_SECS_MAX}s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let out = child.wait_with_output().unwrap();
        // SAFETY: as above; a group that is already empty is fine.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        assert!(out.status.success(), "axel {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out
    }

    fn store(&self) -> Store {
        Store::open(&self.path().join(".axel").join("axel.db")).unwrap()
    }

    fn received(&self) -> String {
        std::fs::read_to_string(self.path().join("agent.received")).unwrap_or_default()
    }

    /// What every adapter started so far inherited of the launch inputs,
    /// once each has started.
    fn adapter_env(&self, adapters: usize) -> String {
        let read = || std::fs::read_to_string(self.path().join("agent.env")).unwrap_or_default();
        wait_until("the adapters to start", || read().matches("started").count() >= adapters);
        read().replace("started\n", "")
    }

    fn socket(&self, session: &str) -> PathBuf {
        self.path().join(".axel").join("run").join(format!("{session}.sock"))
    }

    fn sessions(&self) -> Vec<axel_store::Session> {
        let mut all = self.store().list_sessions(SessionFilter::default()).unwrap();
        all.sort_by_key(|s| s.started_at);
        all
    }

    fn session(&self, id: &str) -> axel_store::Session {
        self.store().get_session(id).unwrap().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // No host outlives its test.
        for s in self.sessions() {
            Command::new("pkill").args(["-KILL", "-f", &format!("session host {}", s.id)]).status().ok();
        }
    }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ok() {
        assert!(started.elapsed() < Duration::from_secs(WAIT_SECS_MAX), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn answers(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

#[test]
fn a_thread_started_outside_rex_returns_and_its_host_outlives_the_command() {
    let home = Home::new();
    let out = home.ok(&["thread", "new", "fix it", "--agent", "gus", "--scratch", "--runtime", "managed"], &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = home.sessions().pop().expect("a session");
    assert!(stdout.contains("host detached"), "{stdout}");
    assert!(home.path().join(".axel").join("logs").join(format!("{}.host.log", first.id)).is_file(), "its output has a log");
    // Its process group is gone (killed in `ok`), and the host still runs.
    assert!(answers(&home.socket(&first.id)), "the host outlived the command");
    wait_until("the first prompt", || home.received().contains(r#""method":"session/prompt""#));
    assert!(home.received().contains("fix it"), "{}", home.received());

    // Another agent's session on the thread, from the same shell.
    let thread = first.thread_id.clone();
    home.ok(&["thread", "spawn", &thread, "--agent", "gus", "--prompt", "and the tests"], &[]);
    let second = home.sessions().pop().unwrap();
    assert_ne!(second.id, first.id);
    assert!(answers(&home.socket(&second.id)), "the spawned host outlived the command");
    wait_until("the spawned prompt", || home.received().contains("and the tests"));
    // The hosts were started with a prompt and a directory; their adapters
    // (and the harness's shell under them) see neither.
    assert_eq!(home.adapter_env(2), "", "launch inputs reached an adapter");
}

#[test]
fn a_resume_from_another_sessions_shell_sends_no_prompt() {
    let home = Home::new();
    home.ok(&["thread", "new", "fix it", "--agent", "gus", "--scratch", "--runtime", "managed"], &[]);
    let first = home.sessions().pop().unwrap();
    wait_until("the first prompt", || home.received().contains(r#""method":"session/prompt""#));
    home.ok(&["session", "stop", &first.id], &[]);
    wait_until("the first host to stop", || !answers(&home.socket(&first.id)));
    // Its conversation, as its harness would have recorded it.
    let keys = axel_identity::Keystore::open_at(home.path().join(".axel").join("secrets.json"), false).unwrap();
    let key = keys.agent(&first.agent_pubkey.parse().unwrap()).unwrap().unwrap();
    home.store().update_session(&key, &first.id, &SessionUpdate { harness_session_id: Some("native-1".into()), ..Default::default() }).unwrap();
    std::fs::remove_file(home.path().join("agent.received")).unwrap();

    // The calling agent's own launch inputs are in its shell's environment.
    let attachment = home.path().join("caller.png");
    std::fs::write(&attachment, b"png").unwrap();
    let stale = [
        ("AXEL_PROMPT", "the caller's intent"),
        ("AXEL_ATTACHMENTS", attachment.to_str().unwrap()),
        ("AXEL_THREAD", "01CALLERTHREAD0000000000000"),
    ];
    home.ok(&["thread", "resume", &first.thread_id], &stale);
    let second = home.sessions().pop().unwrap();
    assert_ne!(second.id, first.id);
    wait_until("the conversation to load", || home.received().contains(r#""method":"session/load""#));
    wait_until("the resumed session to settle", || home.session(&second.id).state == SessionState::Idle);
    std::thread::sleep(Duration::from_millis(500));
    let received = home.received();
    assert!(received.contains("native-1"), "{received}");
    assert!(!received.contains(r#""method":"session/prompt""#), "nothing is said on a silent resume: {received}");
    assert!(!received.contains("caller"), "none of the caller's inputs: {received}");
    assert_eq!(home.adapter_env(2), "", "launch inputs reached an adapter");
}

#[test]
fn switching_from_hermes_explains_why_resume_starts_fresh() {
    let home = Home::new();
    home.ok(&["agent", "new", "hermes-test", "hermes"], &[]);
    let adapter = home.path().join("bin/acp-agent");
    home.ok(
        &["thread", "new", "fix it", "--agent", "hermes-test", "--scratch"],
        &[("AXEL_ACP_HERMES", adapter.to_str().unwrap())],
    );
    let first = home.sessions().pop().unwrap();
    wait_until("the Hermes session id", || home.session(&first.id).harness_session_id.as_deref() == Some("native-1"));

    let out = home.ok(
        &["thread", "resume", &first.thread_id, "--agent", "gus"],
        &[("AXEL_RESUME", "unrelated-native-id")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Hermes session history can only be resumed with the same agent and harness"), "{stderr}");
    let fresh = home.sessions().pop().unwrap();
    assert_ne!(fresh.id, first.id);
    assert!(fresh.resumed_from.is_none());
}

#[test]
fn a_session_whose_host_died_is_ended_when_sessions_are_listed() {
    let home = Home::new();
    home.ok(&["thread", "new", "fix it", "--agent", "gus", "--scratch", "--runtime", "managed"], &[]);
    let s = home.sessions().pop().unwrap();
    wait_until("the host to record its socket", || home.session(&s.id).socket_path.is_some());
    let listed = String::from_utf8_lossy(&home.ok(&["session", "ls"], &[]).stdout).into_owned();
    assert!(listed.contains(&s.id), "a live host lists: {listed}");
    assert_ne!(home.session(&s.id).state, SessionState::Ended);

    // Killed outright: no chance to end its own row.
    let killed = Command::new("pkill").args(["-KILL", "-f", &format!("session host {}", s.id)]).status().unwrap();
    assert!(killed.success(), "the host was running");
    wait_until("the socket to refuse", || !answers(&home.socket(&s.id)));
    let listed = String::from_utf8_lossy(&home.ok(&["session", "ls"], &[]).stdout).into_owned();
    assert!(!listed.contains(&s.id), "no stale running row: {listed}");
    let ended = home.session(&s.id);
    assert_eq!(ended.state, SessionState::Ended);
    assert_eq!(ended.ended_reason.as_deref(), Some("its host exited"));
}

#[test]
fn an_agent_can_start_itself_on_another_thread() {
    let home = Home::new();
    home.ok(&["thread", "new", "parent", "--agent", "gus", "--scratch"], &[]);
    let parent = home.sessions().pop().unwrap();
    let caller = [("AXEL_SESSION", parent.id.as_str()), ("AXEL_AGENT", parent.agent_pubkey.as_str())];

    home.ok(&["thread", "new", "child", "--agent", "gus", "--scratch"], &caller);
    let child = home.sessions().into_iter().find(|s| s.thread_id != parent.thread_id).unwrap();
    assert_eq!(home.store().session_depth(&child.id).unwrap(), 1);
    assert_eq!(child.runtime_mode, parent.runtime_mode);

    let out = home.command(&["thread", "spawn", &parent.thread_id, "--agent", "gus"], &caller).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("refusing a loop"));
    home.ok(&["thread", "spawn", &child.thread_id, "--agent", "gus"], &caller);
    let sessions = home.store().list_sessions(SessionFilter { thread_id: Some(child.thread_id), ..Default::default() }).unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|s| home.store().session_depth(&s.id).unwrap() == 1));
}

fn git(home: &Home, repo: &Path, args: &[&str]) {
    let out = Command::new("git").env("HOME", home.path()).current_dir(repo).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn init_repo(home: &Home, repo: &Path) {
    std::fs::create_dir(repo).unwrap();
    git(home, repo, &["init", "--quiet"]);
    git(home, repo, &[
        "-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false",
        "commit", "--quiet", "--allow-empty", "-m", "initial",
    ]);
}

#[test]
fn a_deferred_worktree_is_used_when_spawning_from_elsewhere() {
    let home = Home::new();
    let repo = home.path().join("repo");
    init_repo(&home, &repo);
    let out = home.ok(&["thread", "new", "deferred", "--project", repo.to_str().unwrap(), "--no-launch", "--worktree", "feat/x"], &[]);
    let id = String::from_utf8(out.stdout).unwrap();
    let id = id.trim();
    assert!(home.sessions().is_empty());
    let projects = home.store().thread_projects(id).unwrap();
    let workspace = &projects[0].workspace;
    assert_eq!(workspace.kind, axel_store::WorkspaceKind::Worktree);
    assert_eq!(workspace.branch.as_deref(), Some("feat/x"));
    let worktree = workspace.worktree_path.as_ref().unwrap();
    assert!(worktree.join(".git").is_file());

    git(&home, &repo, &["worktree", "remove", worktree.to_str().unwrap()]);
    git(&home, &repo, &["branch", "-d", "feat/x"]);
    let out = home.command(&["thread", "spawn", id, "--agent", "gus"], &[]).output().unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("recorded worktree") && error.contains(worktree.to_str().unwrap()), "{error}");
    assert!(home.sessions().is_empty());
    git(&home, &repo, &["branch", "feat/x"]);

    let elsewhere = home.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let mut spawn = home.command(&["thread", "spawn", id, "--agent", "gus"], &[]);
    spawn.current_dir(elsewhere);
    home.ok_command(spawn);
    let session_cwd = || {
        home.received().lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|message| message["method"] == "session/new")
            .and_then(|message| message["params"]["cwd"].as_str().map(PathBuf::from))
    };
    wait_until("the worktree session to start", || session_cwd().is_some());
    assert_eq!(session_cwd().as_deref(), Some(worktree.as_path()));
    let session = home.sessions().pop().unwrap();
    wait_until("the worktree session to settle", || home.session(&session.id).state == SessionState::Idle);
    home.ok(&["session", "stop", &session.id], &[]);
    wait_until("the worktree session to stop", || !answers(&home.socket(&session.id)));
    git(&home, &repo, &["worktree", "remove", worktree.to_str().unwrap()]);
    git(&home, &repo, &["branch", "-d", "feat/x"]);

    let out = home.command(&["thread", "resume", id], &[]).output().unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("recorded worktree") && error.contains(worktree.to_str().unwrap()), "{error}");
    assert_eq!(home.sessions().len(), 1);
}

#[test]
fn a_synced_thread_skips_a_foreign_worktree_for_a_local_project() {
    let source = Store::open_memory().unwrap();
    let home = Home::new();
    let owner = axel_identity::Keystore::open_at(home.path().join(".axel").join("secrets.json"), false).unwrap().owner().unwrap();
    let thread = source.create_thread(&owner, "synced", "synced", None).unwrap();
    let foreign = home.path().join("other-machine");
    let local = home.path().join("local-project");
    std::fs::create_dir(&local).unwrap();
    source.attach_project(&owner, &thread.id, Some("a/foreign"), &foreign,
        &axel_store::ThreadWorkspace {
            kind: axel_store::WorkspaceKind::Worktree,
            branch: Some("feat/foreign".into()),
            worktree_path: Some(foreign.join("worktree")),
        }).unwrap();
    source.attach_project(&owner, &thread.id, Some("b/local"), &local,
        &axel_store::ThreadWorkspace { kind: axel_store::WorkspaceKind::InPlace, branch: None, worktree_path: None },
    ).unwrap();
    let replica = home.store();
    for event in source.thread_events(&thread.id).unwrap() {
        replica.append(&event).unwrap();
    }
    let projects = replica.thread_projects(&thread.id).unwrap();
    assert_eq!(projects[0].workspace.kind, axel_store::WorkspaceKind::Worktree);
    assert!(projects[0].local_project_id.is_none());
    home.ok(&["thread", "spawn", &thread.id, "--agent", "gus"], &[]);
    wait_until("the local project session to start", || home.received().lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|message| message["method"] == "session/new" && message["params"]["cwd"] == local.to_str().unwrap()));
}

#[test]
fn a_synced_thread_restores_its_worktree_from_the_matching_repos_remote() {
    let home = Home::new();
    let (thread, restored, remote) = synced_thread_with_unfetched_worktree(&home);
    home.ok(&["thread", "spawn", &thread, "--agent", "gus"], &[]);
    assert_eq!(axel_config::git::current_branch(&restored).as_deref(), Some("feat/synced"));
    assert_eq!(axel_config::git::head(&restored), axel_config::git::head(&remote));
    wait_for_restored_session(&home, &restored);
}

#[test]
fn the_terminal_composer_restores_a_worktree_without_writing_to_stderr() {
    let home = Home::new();
    let (thread, restored, remote) = synced_thread_with_unfetched_worktree(&home);
    let command = home.command(&["thread", "compose", &thread], &[("TERM", "xterm")]);
    let stderr = home.path().join("composer.stderr");
    let (mut child, mut terminal) = open_composer(command, &stderr);

    terminal.write_all(b"@gus hello\r").unwrap();
    wait_for_restored_session(&home, &restored);

    let _ = child.kill();
    child.wait().unwrap();
    let session = home.sessions().pop().unwrap();
    home.ok(&["session", "stop", &session.id], &[]);
    assert_eq!(axel_config::git::head(&restored), axel_config::git::head(&remote));
    assert_eq!(std::fs::read_to_string(stderr).unwrap(), "");
}

#[test]
fn the_terminal_composer_summons_with_the_selected_skill_path() {
    let home = Home::new();
    home.ok(&["agent", "new", "atlas", "codex"], &[]);
    home.ok(&["agent", "new", "nova", "codex"], &[]);
    let adapter = home.path().join("bin/acp-agent");
    let env = [("TERM", "xterm"), ("AXEL_ACP_CODEX", adapter.to_str().unwrap())];
    home.ok(&["thread", "new", "start here", "--agent", "atlas", "--scratch", "--runtime", "managed"], &env);
    let first = home.sessions().pop().unwrap();
    let catalog = || axel_acp::socket::send(&home.socket(&first.id), &axel_acp::socket::Command::Commands);
    wait_until("both skills in the live session's catalog", || {
        matches!(catalog(), Ok(axel_acp::socket::Reply::Commands { commands }) if commands.len() == 2)
    });
    let command = home.command(&["thread", "compose", &first.thread_id], &env);
    let (mut child, mut terminal) = open_composer(command, &home.path().join("composer.stderr"));

    // Select the second of two skills with the same name, then change the recipient.
    terminal.write_all(b"\x1b[200~Use /test-notes\x1b[201~\t").unwrap();
    wait_for_composer_text(&mut terminal, "/personal/test-notes/SKILL.md");
    terminal.write_all(b"\x1b[B\t\x01@nova \r").unwrap();

    let mut prompt = None;
    wait_until("the summoned session's first prompt", || {
        prompt = home.received().lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|message| message["method"] == "session/prompt")
            .nth(1);
        prompt.is_some()
    });
    let _ = child.kill();
    child.wait().unwrap();

    let sessions = home.sessions();
    assert_eq!(sessions.len(), 2);
    let nova = home.store().agent_by_name("nova").unwrap().unwrap();
    assert!(sessions.iter().any(|session| session.agent_pubkey == nova.pubkey));
    let prompt = prompt.unwrap();
    assert!(prompt.to_string().contains("Use $test-notes"), "{prompt}");
    assert_eq!(prompt["params"]["_meta"]["axel"]["skills"], serde_json::json!([
        {"name": "test-notes", "path": "/personal/test-notes/SKILL.md"}
    ]));
    assert_eq!(home.adapter_env(2), "", "launch inputs reached an adapter");
}

fn open_composer(mut command: Command, stderr: &Path) -> (Child, std::fs::File) {
    let mut master = 0;
    let mut slave = 0;
    let mut size = libc::winsize { ws_row: 24, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: openpty fills our descriptors and reads the terminal size.
    assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size) }, 0);
    // SAFETY: these descriptors were just opened and are owned here.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // SAFETY: the composer must not inherit the master.
    assert_eq!(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
    let mut terminal = std::fs::File::from(master);
    command.stdin(slave.try_clone().unwrap())
        .stdout(slave)
        .stderr(std::fs::File::create(stderr).unwrap());
    // SAFETY: these calls establish the composer's controlling terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    drop(command);
    wait_for_composer_text(&mut terminal, "message the thread");
    (child, terminal)
}

fn wait_for_composer_text(terminal: &mut std::fs::File, text: &str) {
    let mut drawn = Vec::new();
    wait_until(text, || {
        let mut poll = libc::pollfd { fd: terminal.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: poll reads and writes this one live descriptor entry.
        if unsafe { libc::poll(&mut poll, 1, 0) } > 0 {
            let mut chunk = [0; 4096];
            if let Ok(n) = terminal.read(&mut chunk) {
                drawn.extend_from_slice(&chunk[..n]);
            }
        }
        String::from_utf8_lossy(&drawn).contains(text)
    });
}

fn synced_thread_with_unfetched_worktree(home: &Home) -> (String, PathBuf, PathBuf) {
    let source = Store::open_memory().unwrap();
    let owner = axel_identity::Keystore::open_at(home.path().join(".axel").join("secrets.json"), false).unwrap().owner().unwrap();
    let thread = source.create_thread(&owner, "synced", "synced", None).unwrap();
    let foreign = home.path().join("other-machine");
    let remote = home.path().join("remote");
    init_repo(home, &remote);
    git(home, &remote, &["branch", "feat/synced"]);
    let local = home.path().join("local-project");
    init_repo(home, &local);
    git(home, &local, &["remote", "add", "origin", remote.to_str().unwrap()]);
    let repo_key = "example.test/shared";
    source.attach_project(&owner, &thread.id, Some(repo_key), &foreign, &axel_store::ThreadWorkspace {
        kind: axel_store::WorkspaceKind::Worktree,
        branch: Some("feat/synced".into()),
        worktree_path: Some(foreign.join("worktree")),
    }).unwrap();

    let replica = home.store();
    let environment = replica.local_environment().unwrap();
    let project = replica.upsert_project(&environment.id, &local, Some(repo_key)).unwrap();
    for event in source.thread_events(&thread.id).unwrap() {
        replica.append(&event).unwrap();
    }
    assert_eq!(replica.thread_projects(&thread.id).unwrap()[0].local_project_id.as_deref(), Some(project.id.as_str()));

    let restored = home.path().join(".axel/worktrees/local-project/feat-synced");
    (thread.id, restored, remote)
}

fn wait_for_restored_session(home: &Home, restored: &Path) {
    wait_until("the restored worktree session to start", || home.received().lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|message| message["method"] == "session/new" && message["params"]["cwd"] == restored.to_str().unwrap()));
}

#[test]
fn a_stale_host_is_listed_and_restarted_on_this_axel_with_its_conversation() {
    let mut home = Home::new();
    // An axel by another name: its hosts are found by their arguments.  A
    // hard link beside the build, not a copy of a binary this size.
    let renamed_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let renamed = renamed_dir.path().join("axel-next");
    std::fs::hard_link(&home.exe, &renamed).unwrap();
    home.exe = renamed;
    home.ok(&["thread", "new", "fix it", "--agent", "gus", "--scratch", "--runtime", "managed"], &[]);
    let first = home.sessions().pop().unwrap();
    wait_until("the host to record its conversation", || {
        let s = home.session(&first.id);
        s.socket_path.is_some() && s.harness_session_id.as_deref() == Some("native-1")
    });
    wait_until("the first turn", || home.session(&first.id).state == SessionState::Idle);
    assert_eq!(home.session(&first.id).host_schema, Some(axel_store::SCHEMA_VERSION), "a host records its build");
    let ls = || {
        let out = home.ok(&["session", "ls"], &[]);
        (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (listed, _) = ls();
    assert!(listed.contains(&first.id) && !listed.contains("stale host") && !listed.contains("host schema"), "a current host is not flagged: {listed}");

    // A host from before hosts reported their build.
    let set_host_schema = |v: Option<i64>| {
        let v = v.map_or_else(|| "NULL".to_string(), |v| v.to_string());
        home.store().connection().execute(&format!("UPDATE sessions SET host_schema = {v} WHERE id = '{}'", first.id), []).unwrap();
    };
    set_host_schema(None);
    assert!(ls().0.contains("host schema unknown"), "{}", ls().0);
    // As if a newer axel had migrated the database since this host started.
    set_host_schema(Some(axel_store::SCHEMA_VERSION - 1));
    let (listed, hint) = ls();
    let line = listed.lines().find(|l| l.contains(&first.id)).unwrap();
    assert!(line.contains(&format!("stale host (schema {} < {})", axel_store::SCHEMA_VERSION - 1, axel_store::SCHEMA_VERSION)), "{line}");
    assert!(hint.contains("axel session restart"), "{hint}");

    std::fs::remove_file(home.path().join("agent.received")).unwrap();
    assert!(!home.path().join("agent.flushed").exists());
    let out = home.ok(&["session", "restart", &first.id], &[]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("host detached"), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(!answers(&home.socket(&first.id)), "the old host stopped");
    let old = home.session(&first.id);
    assert_eq!((old.state, old.ended_reason.as_deref()), (SessionState::Ended, Some("restarted")));
    let second = home.sessions().pop().unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!((second.thread_id.as_str(), second.agent_pubkey.as_str()), (first.thread_id.as_str(), first.agent_pubkey.as_str()));
    // The same conversation, loaded, and nothing said to it.
    wait_until("the conversation to load", || home.received().contains(r#""method":"session/load""#));
    wait_until("the restarted host to settle", || home.session(&second.id).state == SessionState::Idle);
    let received = home.received();
    assert!(received.contains("native-1"), "{received}");
    assert!(!received.contains(r#""method":"session/prompt""#), "{received}");
    assert_eq!(home.session(&second.id).host_schema, Some(axel_store::SCHEMA_VERSION));
    // The old harness finished writing the conversation before the new one started.
    let starts = std::fs::read_to_string(home.path().join("agent.starts")).unwrap();
    assert_eq!(starts.lines().collect::<Vec<_>>(), ["fresh", "flushed"], "the new adapter started before the old harness exited");
    let (listed, hint) = ls();
    assert!(!listed.contains("stale host") && !hint.contains("restart"), "{listed}{hint}");
}

#[test]
fn a_restart_that_cannot_find_the_host_starts_nothing() {
    let home = Home::new();
    home.ok(&["thread", "new", "fix it", "--agent", "gus", "--scratch", "--runtime", "managed"], &[]);
    let first = home.sessions().pop().unwrap();
    wait_until("the host to record its conversation", || home.session(&first.id).harness_session_id.is_some());
    // Gone without ending its row, and not yet reconciled.
    let killed = Command::new("pkill").args(["-KILL", "-f", &format!("session host {}", first.id)]).status().unwrap();
    assert!(killed.success(), "the host was running");
    wait_until("the socket to refuse", || !answers(&home.socket(&first.id)));
    let out = home.command(&["session", "restart", &first.id], &[]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("can't find the host process"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(home.sessions().len(), 1, "nothing was started");
    assert_ne!(home.session(&first.id).state, SessionState::Ended, "nor ended");
}

#[cfg(target_os = "linux")]
#[test]
fn schema_restart_keeps_the_pending_queue_and_loads_the_exact_conversation() {
    schema_restart(false);
}

#[cfg(target_os = "linux")]
#[test]
fn schema_restart_records_failed_load_and_cancels_the_pending_queue() {
    schema_restart(true);
}

#[cfg(target_os = "linux")]
fn schema_restart(reject_load: bool) {
    use axel_acp::socket::{self, Command as SocketCommand, Reply};

    let mut home = Home::new();
    let build = home.exe.clone();
    let install = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    home.exe = install.path().join("axel");
    std::fs::hard_link(&build, &home.exe).unwrap();

    // Simulate installing the next build. The launcher implements its schema
    // probe and holds the handoff so the test can inspect the database before
    // resetting the synthetic user_version bump for the real replacement.
    let next = install.path().join("axel-next");
    std::fs::write(&next, r#"#!/bin/sh
if [ "$2" = schema-version ]; then
    printf '%s\n' "$NEXT_SCHEMA"
    exit 0
fi
printf '%s\n' "$5" > "$HOME/host.handoff.tmp"
mv "$HOME/host.handoff.tmp" "$HOME/host.handoff"
while [ ! -f "$HOME/host.ready" ]; do sleep 0.05; done
exec "$TEST_AXEL_BUILD" "$@"
"#).unwrap();
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o755)).unwrap();
    let current_schema = axel_store::SCHEMA_VERSION;
    let next_schema = (current_schema + 1).to_string();
    home.ok(&["thread", "new", "hold for schema", "--agent", "gus", "--scratch", "--runtime", "managed"], &[
        ("TEST_AXEL_BUILD", build.to_str().unwrap()),
        ("NEXT_SCHEMA", &next_schema),
    ]);
    let first = home.sessions().pop().unwrap();
    let sock = home.socket(&first.id);
    wait_until("the first native turn", || home.received().contains("hold for schema"));
    let store = home.store();
    let keys = axel_identity::Keystore::open_at(home.path().join(".axel/secrets.json"), false).unwrap();
    let key = keys.agent(&first.agent_pubkey.parse().unwrap()).unwrap().unwrap();
    let newer = store.start_session(&key, &axel_store::NewSession {
        thread_id: first.thread_id.clone(),
        agent_pubkey: first.agent_pubkey.clone(),
        environment_id: first.environment_id.clone(),
        environment_label: first.environment_label.clone(),
        project_repo_key: None,
        harness: first.harness.clone(),
        runtime_mode: first.runtime_mode,
        resumed_from: None,
        runtime: first.runtime,
    }).unwrap();
    store.update_session(&key, &newer.id, &SessionUpdate {
        harness_session_id: Some("different-native".into()),
        ..Default::default()
    }).unwrap();

    let mut pending = Vec::new();
    for text in ["first waiting prompt", "second waiting prompt"] {
        let reply = socket::send(&sock, &SocketCommand::Prompt {
            text: text.into(), attachments: vec![], steer: false, from: None, skills: vec![],
        }).unwrap();
        let Reply::Queued { item_id } = reply else { panic!("expected queued, got {reply:?}") };
        pending.push(item_id);
    }
    std::fs::rename(next, &home.exe).unwrap();
    store.connection().pragma_update(None, "user_version", current_schema + 1).unwrap();
    assert!(matches!(socket::send(&sock, &SocketCommand::Status), Ok(Reply::Status { queued: 2, turn: 1, .. })));
    std::fs::write(home.path().join("agent.release"), "").unwrap();

    let handoff_path = home.path().join("host.handoff");
    wait_until("the replacement handoff", || handoff_path.exists());
    let handoff: axel_acp::HostRestart = serde_json::from_slice(&std::fs::read(handoff_path).unwrap()).unwrap();
    assert_eq!(handoff.native_id, "native-1");
    assert_eq!(handoff.pending, pending);
    for id in &pending {
        assert_eq!(store.item(id).unwrap().unwrap().status, Some(axel_store::ItemStatus::Pending));
    }
    assert!(!home.received().contains("waiting prompt"));
    assert!(home.path().join("agent.flushed").exists(), "old harness flushed before handoff");

    let output = std::fs::read_to_string(home.path().join(".axel/logs").join(format!("{}.host.log", first.id))).unwrap();
    assert!(output.contains("restarting host after schema migration"), "{output}");
    assert!(!output.contains("axel session restart") && !output.contains("state=error"), "{output}");

    store.connection().pragma_update(None, "user_version", current_schema).unwrap();
    if reject_load {
        std::fs::write(home.path().join("agent.reject-load"), "").unwrap();
    }
    std::fs::write(home.path().join("host.ready"), "").unwrap();
    if reject_load {
        // Read the store directly so reconciliation cannot end the session for us.
        wait_until("the replacement to end the session", || home.session(&first.id).state == SessionState::Ended);
        for id in &pending {
            assert_eq!(store.item(id).unwrap().unwrap().status, Some(axel_store::ItemStatus::Cancelled));
        }
        let items = store.items(&first.id, 0, 100).unwrap();
        assert!(items.iter().any(|item| item.kind == axel_store::ItemKind::Error
            && item.status == Some(axel_store::ItemStatus::Failed)
            && item.content["message"].as_str().is_some_and(|msg| msg.contains("test rejected session/load"))), "{items:?}");
        assert!(!home.received().contains("waiting prompt"));
        assert_ne!(home.session(&newer.id).state, SessionState::Ended);
        return;
    }
    wait_until("the queued prompts to complete", || {
        matches!(socket::send(&sock, &SocketCommand::Status), Ok(Reply::Status { queued: 0, turn: 3, state: SessionState::Idle, .. }))
    });
    let requests: Vec<serde_json::Value> = home.received().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let names: Vec<_> = requests.iter().filter(|v| v["method"] == "session/load").collect();
    assert_eq!(names.len(), 1);
    assert_eq!(names[0]["params"]["sessionId"], "native-1");
    let prompts: Vec<_> = requests.iter().filter(|v| v["method"] == "session/prompt").collect();
    assert_eq!(prompts.len(), 3);
    assert!(prompts[1].to_string().contains("first waiting prompt"));
    assert!(prompts[2].to_string().contains("second waiting prompt"));
    assert_eq!(home.session(&first.id).harness_session_id.as_deref(), Some("native-1"));
    assert_eq!(home.sessions().len(), 2);
    for id in &pending {
        assert!(store.item(id).unwrap().is_none(), "pending prompt was admitted exactly once");
    }
}
