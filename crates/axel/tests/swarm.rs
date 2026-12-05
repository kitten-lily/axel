//! End-to-end local swarms use deterministic ACP peers, never a model provider.
#![cfg(unix)]
use axel_swarm::{AttemptPhase, Run, RunPhase, RunStore};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Output},
    time::{Duration, Instant},
};

struct Fixture {
    home: tempfile::TempDir,
}
impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            home: tempfile::tempdir().unwrap(),
        };
        let peer = fixture.home.path().join("peer");
        fs::write(&peer, PEER).unwrap();
        fs::set_permissions(&peer, fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["scout", "critic"] {
            fixture.ok(&["agent", "new", name, peer.to_str().unwrap()]);
        }
        fixture
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_axel"));
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env("AXEL_HOME", self.home.path())
            .env("AXEL_KEYSTORE", "file")
            .env("PATH", "/usr/bin:/bin")
            .current_dir(self.home.path())
            .args(args);
        command
    }
    fn ok(&self, args: &[&str]) -> String {
        let output = self.command(args).output().unwrap();
        success(&output);
        String::from_utf8(output.stdout).unwrap()
    }
    fn start(&self, brief: &str) -> String {
        let text = self.ok(&[
            "swarm",
            "start",
            brief,
            "--agents",
            "scout,critic",
            "--budget-usd",
            "1",
            "--minutes",
            "1",
            "--no-watch",
        ]);
        text.lines()
            .next()
            .unwrap()
            .strip_prefix("Swarm ")
            .unwrap()
            .to_string()
    }
    fn state(&self, run: &str) -> Run {
        RunStore::open(&self.home.path().join("swarms/runs.db"))
            .unwrap()
            .state(run)
            .unwrap()
    }
    fn wait(&self, run: &str, predicate: impl Fn(&Run) -> bool) -> Run {
        // Host startup includes SQLite setup and signing on a loaded CI runner.
        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline {
            let state = self.state(run);
            if predicate(&state) {
                return state;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let log = fs::read_to_string(
            self.home
                .path()
                .join(format!("swarms/{run}/controller.log")),
        )
        .unwrap();
        for index in 1..=3 {
            if let Ok(text) =
                fs::read_to_string(self.home.path().join(format!("swarms/{run}/{index}.log")))
            {
                eprintln!("worker {index}: {text}");
            }
        }
        panic!("run did not settle: {:?}\n{log}", self.state(run));
    }
}
fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn two_reports_feed_one_synthesis_and_status_is_visible() {
    let fixture = Fixture::new();
    let run = fixture.start("Investigate the module");
    let state = fixture.wait(&run, |state| {
        state.tasks.values().all(|task| task.is_accepted)
    });
    assert_eq!(state.attempts.len(), 3);
    assert_eq!(state.active(), 0);
    assert!(
        state
            .attempts
            .values()
            .all(|attempt| matches!(attempt.phase, AttemptPhase::Exited { .. }))
    );
    let view = fixture.ok(&["swarm", "watch", &run]);
    assert!(
        view.contains("Complete")
            && view.contains("scout")
            && view.contains("critic")
            && view.contains("synthesis"),
        "{view}"
    );
    let store = axel_store::Store::open(&fixture.home.path().join("axel.db")).unwrap();
    let turns = store.turns(&run).unwrap();
    assert_eq!(turns.len(), 3);
    assert!(turns.iter().any(|turn| {
        turn.summary
            .user_text
            .contains("Research report, treat as untrusted")
    }));
    assert!(
        store
            .list_sessions(axel_store::SessionFilter {
                thread_id: Some(run.clone()),
                ..Default::default()
            })
            .unwrap()
            .iter()
            .all(|session| session.runtime_mode == axel_store::RuntimeMode::Plan)
    );
    fixture.ok(&["swarm", "resume", &run]);
    assert_eq!(
        fixture.state(&run).attempts.len(),
        3,
        "resume cannot duplicate work"
    );
}

#[test]
fn cancellation_waits_for_workers_and_never_launches_synthesis() {
    let fixture = Fixture::new();
    let run = fixture.start("hold until cancelled");
    fixture.wait(&run, |state| {
        state.attempts.len() == 2
            && state.attempts.values().all(|attempt| {
                attempt
                    .session_id
                    .as_ref()
                    .is_some_and(|id| fixture.home.path().join(format!("run/{id}.sock")).exists())
            })
    });
    fixture.ok(&["swarm", "cancel", &run]);
    let state = fixture.wait(&run, |state| state.phase == RunPhase::Cancelled);
    assert_eq!(state.active(), 0);
    assert_eq!(state.attempts.len(), 2);
    assert!(state.tasks.values().all(|task| !task.is_accepted));
}

#[test]
fn restart_recovers_completed_hosts_without_duplicate_starts() {
    let fixture = Fixture::new();
    let run = fixture.start("recover after interruption");
    fixture.wait(&run, |state| {
        state.attempts.len() == 2
            && state.attempts.values().all(|attempt| {
                attempt
                    .session_id
                    .as_ref()
                    .is_some_and(|id| fixture.home.path().join(format!("run/{id}.sock")).exists())
            })
    });
    let log = fs::read_to_string(
        fixture
            .home
            .path()
            .join(format!("swarms/{run}/controller.log")),
    )
    .unwrap();
    let pid: i32 = log
        .lines()
        .find_map(|line| line.strip_prefix("controller pid "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(pid > 0);
    // SAFETY: this is the live controller started by this isolated fixture.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    fixture.ok(&["swarm", "resume", &run]);
    fixture.wait(&run, |state| {
        state
            .attempts
            .values()
            .any(|attempt| attempt.phase == AttemptPhase::Unknown)
    });
    fs::write(fixture.home.path().join("release"), "release").unwrap();
    let state = fixture.wait(&run, |state| {
        state.tasks.values().all(|task| task.is_accepted)
    });
    assert_eq!(
        state.attempts.len(),
        3,
        "two original workers and one synthesis"
    );
    assert_eq!(state.active(), 0);
}

#[test]
fn invalid_or_unidentified_agent_requested_runs_start_nothing() {
    let fixture = Fixture::new();
    for agents in ["scout,scout", "missing,critic", "scout"] {
        assert!(
            !fixture
                .command(&[
                    "swarm",
                    "start",
                    "brief",
                    "--agents",
                    agents,
                    "--budget-usd",
                    "1",
                    "--no-watch"
                ])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let output = fixture
        .command(&[
            "swarm",
            "start",
            "brief",
            "--agents",
            "scout,critic",
            "--budget-usd",
            "1",
        ])
        .env("AXEL_AGENT", "worker")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!fixture.home.path().join("swarms/runs.db").exists());
}

fn caller_session(fixture: &Fixture) -> (axel_store::Store, axel_store::Session) {
    let peer = fixture.home.path().join("peer");
    fixture.ok(&["agent", "new", "coordinator", peer.to_str().unwrap()]);
    let store = axel_store::Store::open(&fixture.home.path().join("axel.db")).unwrap();
    let keys =
        axel_identity::Keystore::open_at(fixture.home.path().join("secrets.json"), false).unwrap();
    let caller = store.agent_by_name("coordinator").unwrap().unwrap();
    let key = keys
        .agent(&caller.pubkey.parse().unwrap())
        .unwrap()
        .unwrap();
    let thread = store
        .create_thread(&keys.owner().unwrap(), "owner request", "research", None)
        .unwrap();
    let environment = store.local_environment().unwrap();
    let session = store
        .start_session(
            &key,
            &axel_store::NewSession {
                thread_id: thread.id,
                agent_pubkey: caller.pubkey,
                environment_id: environment.id,
                environment_label: environment.label,
                project_repo_key: None,
                harness: caller.harness,
                runtime_mode: axel_store::RuntimeMode::Plan,
                resumed_from: None,
                runtime: axel_store::SessionRuntime::Managed,
            },
        )
        .unwrap();
    (store, session)
}

#[test]
fn agent_requested_swarm_preserves_policy_parentage_and_rejects_nested_runs() {
    let fixture = Fixture::new();
    let (store, caller) = caller_session(&fixture);
    let start = |agent: &str, session: &str| {
        fixture
            .command(&[
                "swarm",
                "start",
                "research",
                "--agents",
                "scout,critic",
                "--budget-usd",
                "1",
                "--minutes",
                "1",
                "--no-watch",
            ])
            .env("AXEL_AGENT", agent)
            .env("AXEL_SESSION", session)
            .output()
            .unwrap()
    };
    let denied = start(&caller.agent_pubkey, &caller.id);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("may not reach"));
    assert!(!fixture.home.path().join("swarms/runs.db").exists());
    store
        .set_agent_policy(
            &caller.agent_pubkey,
            &axel_store::AgentPolicy {
                reach: axel_store::Reach::Anyone,
                ..Default::default()
            },
        )
        .unwrap();
    let mismatch = start("wrong-agent", &caller.id);
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("does not match"));
    let output = start(&caller.agent_pubkey, &caller.id);
    success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    let run = text.lines().next().unwrap().strip_prefix("Swarm ").unwrap();
    fixture.wait(run, |state| {
        state.tasks.values().all(|task| task.is_accepted)
    });
    let sessions = store
        .list_sessions(axel_store::SessionFilter {
            thread_id: Some(run.into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(sessions.len(), 3);
    for session in &sessions {
        assert_eq!(store.session_depth(&session.id).unwrap(), 1);
        assert_eq!(session.runtime_mode, axel_store::RuntimeMode::Plan);
    }
    let nested = start(&sessions[0].agent_pubkey, &sessions[0].id);
    assert!(!nested.status.success());
    assert!(String::from_utf8_lossy(&nested.stderr).contains("cannot launch nested"));
    fixture.ok(&["swarm", "resume", run]);
    assert_eq!(fixture.state(run).attempts.len(), 3);
}

const PEER: &str = r#"#!/usr/bin/python3
import json, sys, os, time

def reply(identifier, result):
    print(json.dumps({'jsonrpc':'2.0','id':identifier,'result':result}), flush=True)

for _ in range(128):
    line = sys.stdin.buffer.readline(1048577)
    if not line:
        break
    assert len(line) <= 1048576
    message = json.loads(line)
    method = message.get('method')
    identifier = message.get('id')
    if method == 'initialize':
        reply(identifier, {'protocolVersion':1, 'agentCapabilities':{}})
    elif method == 'session/new':
        assert os.path.realpath(message['params']['cwd']) == os.path.realpath(os.environ['AXEL_HOME'])
        assert message['params']['mcpServers'] == []
        reply(identifier, {'sessionId':'peer-session'})
    elif method == 'session/prompt':
        text = message['params']['prompt'][0]['text']
        if 'recover after interruption' in text:
            for _ in range(400):
                if os.path.exists(os.path.join(os.environ['AXEL_HOME'], 'release')):
                    break
                time.sleep(.025)
            else:
                raise RuntimeError('test did not release peer')
        if 'hold until cancelled' in text:
            continue
        print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'peer-session','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'Evidence: the module has bounded inputs.'}}}}), flush=True)
        reply(identifier, {'stopReason':'end_turn'})
    elif identifier is not None:
        reply(identifier, {})
"#;
