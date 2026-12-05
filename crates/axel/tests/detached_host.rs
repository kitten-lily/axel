//! Outside Rex (an agent's shell), `axel thread new`, `spawn` and `resume`
//! start the session host detached: the command returns, the session
//! outlives it, and a host that dies leaves no `running` row behind.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
{ echo started; env | grep -E '^AXEL_(PROMPT|PROMPT_FROM|ATTACHMENTS|CWD|RESUME)='; } >> "$HOME/agent.env"
if [ -f "$HOME/agent.flushed" ]; then echo flushed; else echo fresh; fi >> "$HOME/agent.starts"
sh -c 'trap "sleep 1; echo flushed >> \"$HOME/agent.flushed\"; exit 0" TERM; while kill -0 $PPID 2>/dev/null; do sleep 0.1; done' &
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$HOME/agent.received"
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\("[^"]*"\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}\n' "$id" ;;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"native-1"}}\n' "$id" ;;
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
    /// `env`.  It leads its own process group, so the test can kill whatever
    /// stayed in it, as a tool's timeout does.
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
            .process_group(0)
            .args(args);
        c
    }

    /// Run `axel args`, check it returned in time and succeeded, then kill
    /// its process group.
    fn ok(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let started = Instant::now();
        let mut child = self.command(args, env).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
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
