//! End-to-end: `run_host` against the fake ACP agent (and, opt-in, real `goose acp`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axel_acp::socket::{self, Command, Reply};
use axel_acp::{HostConfig, run_host};
use axel_store::{
    Harness, ItemKind, ItemStatus, Keypair, NewAgent, NewSession, RuntimeMode, SessionRuntime,
    SessionState, Store,
};

/// A `Write` that appends into a shared buffer (what the host pane would show).
#[derive(Clone, Default)]
struct Pane(Arc<Mutex<Vec<u8>>>);

impl Write for Pane {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Pane {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: PathBuf,
    store: Store,
    owner: Keypair,
    thread_id: String,
    session_id: String,
    cfg: HostConfig,
    pane: Pane,
}

fn fixture(mode: RuntimeMode, harness: Harness, initial_prompt: Option<&str>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("axel.db");
    let store = Store::open(&db).unwrap();
    let owner = Keypair::generate();
    let agent = Keypair::generate();
    let thread = store
        .create_thread(&owner, "Ship it", "test", None)
        .unwrap();
    let session = store
        .start_session(
            &owner,
            &NewSession {
                thread_id: thread.id.clone(),
                agent_pubkey: agent.public().to_base58(),
                environment_id: "env-local".into(),
                environment_label: "local".into(),
                project_repo_key: None,
                harness: harness.clone(),
                runtime_mode: mode,
                resumed_from: None,
                runtime: SessionRuntime::Managed,
            },
        )
        .unwrap();
    let cwd = dir.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    let cfg = HostConfig {
        restart: None,
        single_turn: false,
        session_timeout: None,
        session_id: session.id.clone(),
        thread_id: thread.id.clone(),
        agent_pubkey: agent.public().to_base58(),
        cwd,
        harness,
        runtime_mode: mode,
        disallowed_tools: vec![],
        log_path: dir
            .path()
            .join("logs")
            .join(format!("{}.jsonl", session.id)),
        socket_path: dir.path().join("run").join(format!("{}.sock", session.id)),
        env: vec![],
        initial_prompt: initial_prompt.map(str::to_string),
        initial_attachments: vec![],
        initial_skills: vec![],
        resume_native_id: None,
        initial_from: None,
        reply_with: None,
        plan_account: String::new(),
        effort: None,
        on_turn: None,
        notices: Vec::new(),
        adapter_args: Vec::new(),
        reads_plan_limits: true,
        background_quiet: None,
        mcp_servers: Vec::new(),
        session_meta: None,
        model: None,
    };
    Fixture {
        _dir: dir,
        db,
        store,
        owner,
        thread_id: thread.id,
        session_id: session.id,
        cfg,
        pane: Pane::default(),
    }
}

fn fake_harness() -> Harness {
    Harness::Custom(env!("CARGO_BIN_EXE_fake_acp_agent").to_string())
}

/// Run the host on its own thread (current-thread runtime) and return its join handle.
fn spawn_host(f: &Fixture) -> std::thread::JoinHandle<anyhow::Result<()>> {
    let cfg = f.cfg.clone();
    let store = Store::open(&f.db).unwrap();
    let signer = Keypair::from_secret_bytes(&f.owner.secret_bytes());
    let pane = f.pane.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(run_host(cfg, store, signer, pane, async |_| None)).map(|_| ())
    })
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn send_ok(path: &Path, cmd: Command) {
    let reply = socket::send(path, &cmd).unwrap();
    assert_eq!(reply, Reply::Ok, "{cmd:?}");
}

fn kinds(f: &Fixture) -> Vec<(ItemKind, Option<ItemStatus>)> {
    f.store
        .items(&f.session_id, 0, 1000)
        .unwrap()
        .into_iter()
        .map(|i| (i.kind, i.status))
        .collect()
}

#[test]
fn supervised_session_asks_streams_and_records_turns() {
    let f = fixture(RuntimeMode::Supervised, fake_harness(), Some("hello"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();

    // Turn 1 runs from the initial prompt and parks on a permission.
    wait_until("pending permission", Duration::from_secs(20), || {
        !f.store
            .pending_items(Some(&f.thread_id))
            .unwrap()
            .is_empty()
    });
    let pending = f.store.pending_items(Some(&f.thread_id)).unwrap();
    assert_eq!(pending.len(), 1);
    let perm = &pending[0];
    assert_eq!(perm.kind, ItemKind::Permission);
    assert_eq!(perm.content["title"], "Bash");
    assert_eq!(perm.content["kind"], "execute");
    assert_eq!(perm.content["raw_input"]["command"], "cargo test");
    assert_eq!(perm.content["options"].as_array().unwrap().len(), 3);
    let status = socket::send(&sock, &Command::Status).unwrap();
    assert_eq!(
        status,
        Reply::Status {
            state: SessionState::Blocked,
            turn: 1,
            pending: 1,
            queued: 0,
        }
    );
    assert_eq!(
        socket::send(&sock, &Command::Workspace).unwrap(),
        Reply::Workspace { cwd: f.cfg.cwd.clone() },
        "the launch directory, even while blocked"
    );
    let live = f.store.status(&f.session_id).unwrap().unwrap();
    assert_eq!(live.state, axel_store::StatusState::Blocked);
    assert_eq!(live.kind, Some(axel_store::BlockedKind::Permission));

    // A bad answer is refused; the good one unblocks the agent.
    let bad = socket::send(
        &sock,
        &Command::Answer {
            item_id: perm.id.clone(),
            option_id: "nope".into(),
        },
    )
    .unwrap();
    assert!(matches!(bad, Reply::Error { .. }));
    send_ok(
        &sock,
        Command::Answer {
            item_id: perm.id.clone(),
            option_id: "allow".into(),
        },
    );

    wait_until("turn 1 recorded", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    wait_until("session idle", Duration::from_secs(5), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });

    let items = f.store.items(&f.session_id, 0, 1000).unwrap();
    let got = kinds(&f);
    assert_eq!(
        got,
        vec![
            (ItemKind::UserMessage, Some(ItemStatus::Completed)),
            (ItemKind::AssistantMessage, Some(ItemStatus::Completed)),
            (ItemKind::ToolCall, Some(ItemStatus::Completed)),
            (ItemKind::Permission, Some(ItemStatus::Allowed)),
            (ItemKind::AssistantMessage, Some(ItemStatus::Completed)),
            (ItemKind::TurnEnd, Some(ItemStatus::Completed)),
        ],
        "{items:#?}"
    );
    assert_eq!(items[0].content["text"], "hello");
    assert_eq!(items[1].content["text"], "Hello, world.");
    let tool = &items[2];
    assert_eq!(tool.ref_id.as_deref(), Some("call-1"));
    assert_eq!(tool.content["title"], "Bash");
    assert_eq!(tool.content["raw_output"], "test result: ok");
    assert_eq!(tool.content["locations"][0]["path"], "Cargo.toml");
    assert_eq!(items[3].content["answer"], "allow");
    assert_eq!(items[4].content["text"], "Tests pass.");
    assert_eq!(items[5].content["stop_reason"], "end_turn");
    assert_eq!(items[5].content["tool_calls"], 1);
    assert!(items.iter().all(|i| i.turn == 1));

    let turns = f.store.turns(&f.thread_id).unwrap();
    assert_eq!(turns[0].summary.ordinal, 1);
    assert_eq!(turns[0].summary.user_text, "hello");
    assert_eq!(turns[0].summary.assistant_text, "Hello, world.Tests pass.");
    assert_eq!(turns[0].summary.tool_calls, 1);
    assert_eq!(turns[0].summary.stop_reason, "end_turn");
    assert!(turns[0].summary.duration_ms >= 0);

    let session = f.store.get_session(&f.session_id).unwrap().unwrap();
    assert_eq!(
        session.harness_session_id.as_deref(),
        Some("fake-session-1")
    );
    assert_eq!(session.socket_path.as_deref(), Some(sock.as_path()));

    // Prompting while idle starts turn 2; it includes a thought.
    send_ok(
        &sock,
        Command::Prompt {
            text: "a thought".into(),
            attachments: vec![],
            steer: false,
            from: None,
            skills: vec![],
        },
    );
    wait_until("turn 2 permission", Duration::from_secs(20), || {
        !f.store
            .pending_items(Some(&f.thread_id))
            .unwrap()
            .is_empty()
    });
    let perm2 = f.store.pending_items(Some(&f.thread_id)).unwrap().remove(0);
    send_ok(
        &sock,
        Command::Answer {
            item_id: perm2.id.clone(),
            option_id: "reject".into(),
        },
    );
    wait_until("turn 2 recorded", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 2
    });
    let items2: Vec<_> = f
        .store
        .items(&f.session_id, 0, 1000)
        .unwrap()
        .into_iter()
        .filter(|i| i.turn == 2)
        .collect();
    assert_eq!(items2[1].kind, ItemKind::Thought);
    assert_eq!(items2[1].content["text"], "Let me think.");
    let perm2 = f
        .store
        .items(&f.session_id, 0, 1000)
        .unwrap()
        .into_iter()
        .find(|i| i.id == perm2.id)
        .unwrap();
    assert_eq!(perm2.status, Some(ItemStatus::Denied));
    let tool2 = items2
        .iter()
        .find(|i| i.kind == ItemKind::ToolCall)
        .unwrap();
    assert_eq!(tool2.status, Some(ItemStatus::Failed));

    // Stop: the session ends, the socket goes away, the host returns.
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
    let session = f.store.get_session(&f.session_id).unwrap().unwrap();
    assert_eq!(session.state, SessionState::Ended);
    assert_eq!(session.ended_reason.as_deref(), Some("stopped"));
    assert!(session.socket_path.is_none());
    assert!(!sock.exists());

    // Frames were logged both ways.
    let log = std::fs::read_to_string(&f.cfg.log_path).unwrap();
    let frames: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        frames
            .iter()
            .any(|fr| fr["dir"] == "out" && fr["frame"]["method"] == "initialize")
    );
    assert!(
        frames
            .iter()
            .any(|fr| fr["dir"] == "out" && fr["frame"]["method"] == "session/prompt")
    );
    assert!(
        frames
            .iter()
            .any(|fr| fr["dir"] == "in" && fr["frame"]["method"] == "session/update")
    );
    assert!(
        frames
            .iter()
            .any(|fr| fr["dir"] == "in" && fr["frame"]["method"] == "session/request_permission")
    );
    assert!(frames.iter().all(|fr| fr["ts"].as_i64().unwrap() > 0));
    let init = frames
        .iter()
        .find(|fr| fr["frame"]["method"] == "initialize")
        .unwrap();
    assert_eq!(init["frame"]["params"]["protocolVersion"], 1);
    assert_eq!(
        init["frame"]["params"]["clientCapabilities"]["fs"]["readTextFile"],
        true
    );
    assert_eq!(
        init["frame"]["params"]["clientCapabilities"]["fs"]["writeTextFile"],
        true
    );

    // The pane got one line per event.
    let pane = f.pane.text();
    assert!(pane.contains("prompt 1"), "{pane}");
    assert!(pane.contains("permission: Bash"), "{pane}");
    assert!(pane.contains("turn 1 done · 1 tools"), "{pane}");
    assert!(pane.contains("thinking"), "{pane}");
    assert!(pane.contains("session ended: stopped"), "{pane}");
}

#[test]
fn turns_reach_the_turn_hook_and_notices_reach_the_thread() {
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("go"));
    let turns: Arc<Mutex<Vec<u32>>> = Arc::default();
    let seen = turns.clone();
    f.cfg.on_turn = Some(axel_acp::TurnHook(Arc::new(move |turn| seen.lock().unwrap().push(turn))));
    f.cfg.notices = vec!["the inspector proxy could not start".into()];
    let host = spawn_host(&f);
    wait_until("turn recorded", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    assert_eq!(*turns.lock().unwrap(), [1]);
    let items = f.store.items(&f.session_id, 0, 100).unwrap();
    let notice = items.iter().find(|i| i.kind == ItemKind::Error).expect("the notice is on the thread");
    assert_eq!(notice.content["message"], "the inspector proxy could not start");
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn autopilot_allows_and_plan_denies_by_policy() {
    // Autopilot: the permission is answered by policy, no Permission item appears.
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("go"));
    let host = spawn_host(&f);
    wait_until("turn recorded", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    let items = f.store.items(&f.session_id, 0, 100).unwrap();
    assert!(
        items.iter().all(|i| i.kind != ItemKind::Permission),
        "{items:#?}"
    );
    let tool = items.iter().find(|i| i.kind == ItemKind::ToolCall).unwrap();
    assert_eq!(tool.status, Some(ItemStatus::Completed));
    assert!(f.pane.text().contains("allow: Bash"), "{}", f.pane.text());
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();

    // Plan: execute is denied; the agent's tool call fails and a Denied Permission item records why.
    let f = fixture(RuntimeMode::Plan, fake_harness(), Some("go"));
    let host = spawn_host(&f);
    wait_until("turn recorded", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    let items = f.store.items(&f.session_id, 0, 100).unwrap();
    let perm = items
        .iter()
        .find(|i| i.kind == ItemKind::Permission)
        .unwrap();
    assert_eq!(perm.status, Some(ItemStatus::Denied));
    assert!(
        perm.content["reason"]
            .as_str()
            .unwrap()
            .contains("plan mode")
    );
    let tool = items.iter().find(|i| i.kind == ItemKind::ToolCall).unwrap();
    assert_eq!(tool.status, Some(ItemStatus::Failed));
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn fs_methods_serve_the_workspace() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    std::fs::write(f.cfg.cwd.join("notes.txt"), "line one\nline two\n").unwrap();
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("socket", Duration::from_secs(10), || sock.exists());
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });

    send_ok(
        &sock,
        Command::Prompt {
            text: "readfile:notes.txt".into(),
            attachments: vec![],
            steer: false,
            from: None,
            skills: vec![],
        },
    );
    wait_until("turn 1", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    let turns = f.store.turns(&f.thread_id).unwrap();
    assert_eq!(
        turns[0].summary.assistant_text,
        "file says: line one\nline two\n"
    );

    send_ok(
        &sock,
        Command::Prompt {
            text: "writefile:out/hello.txt:hi there".into(),
            attachments: vec![],
            steer: false,
            from: None,
            skills: vec![],
        },
    );
    wait_until("turn 2", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 2
    });
    assert_eq!(
        std::fs::read_to_string(f.cfg.cwd.join("out/hello.txt")).unwrap(),
        "hi there"
    );

    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();

    // Plan mode refuses writes.
    let f = fixture(
        RuntimeMode::Plan,
        fake_harness(),
        Some("writefile:nope.txt:x"),
    );
    let host = spawn_host(&f);
    wait_until("turn", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    assert_eq!(
        f.store.turns(&f.thread_id).unwrap()[0]
            .summary
            .assistant_text,
        "write denied"
    );
    assert!(!f.cfg.cwd.join("nope.txt").exists());
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn attachments_become_prompt_blocks_and_land_on_the_item() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    let png = f.cfg.cwd.join("shot.png");
    std::fs::write(&png, b"\x89PNGdata").unwrap();
    let md = f.cfg.cwd.join("notes.md");
    std::fs::write(&md, "# notes").unwrap();
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    send_ok(
        &sock,
        Command::Prompt {
            text: "see these".into(),
            attachments: vec![png.clone(), md.clone()],
            steer: false,
            from: None,
            skills: vec![],
        },
    );
    wait_until("turn", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();

    let user = f
        .store
        .items(&f.session_id, 0, 100)
        .unwrap()
        .into_iter()
        .find(|i| i.kind == ItemKind::UserMessage)
        .unwrap();
    assert_eq!(user.content["text"], "see these");
    assert_eq!(
        user.content["attachments"],
        serde_json::json!([png.display().to_string(), md.display().to_string()])
    );

    let log = std::fs::read_to_string(&f.cfg.log_path).unwrap();
    let prompt = log
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|fr| fr["frame"]["method"] == "session/prompt")
        .unwrap();
    let blocks = prompt["frame"]["params"]["prompt"]
        .as_array()
        .unwrap()
        .clone();
    // The fake agent advertises image support, so the png is inlined.
    assert_eq!(blocks.len(), 4, "{blocks:#?}");
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "see these");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["mimeType"], "image/png");
    assert_eq!(blocks[1]["data"], "iVBOR2RhdGE=");
    assert_eq!(blocks[2]["type"], "resource_link");
    assert_eq!(blocks[2]["uri"], format!("file://{}", md.display()));
    assert_eq!(blocks[2]["name"], "notes.md");
    assert_eq!(blocks[2]["mimeType"], "text/markdown");
    assert_eq!(blocks[3]["type"], "text");
    assert_eq!(
        blocks[3]["text"],
        format!("Attached files:\n- {}\n- {}", png.display(), md.display())
    );
}

#[test]
fn cancel_ends_the_turn_as_cancelled() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("sleep"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("running", Duration::from_secs(10), || {
        matches!(
            socket::send(&sock, &Command::Status),
            Ok(Reply::Status {
                state: SessionState::Running,
                turn: 1,
                ..
            })
        )
    });
    send_ok(&sock, Command::Cancel);
    wait_until("turn recorded", Duration::from_secs(20), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    assert_eq!(
        f.store.turns(&f.thread_id).unwrap()[0].summary.stop_reason,
        "cancelled"
    );
    let end = f
        .store
        .items(&f.session_id, 0, 100)
        .unwrap()
        .into_iter()
        .find(|i| i.kind == ItemKind::TurnEnd)
        .unwrap();
    assert_eq!(end.status, Some(ItemStatus::Cancelled));
    // Recording the turn precedes writing its pane line. Wait for both
    // observable effects; a busy runner can read the store between them.
    wait_until("cancelled pane line", Duration::from_secs(10), || {
        f.pane.text().contains("turn 1 cancelled")
    });
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn adapter_exit_ends_the_session() {
    // `true` exits immediately without speaking ACP: initialize fails, the session ends.
    let f = fixture(RuntimeMode::Autopilot, Harness::Custom("true".into()), None);
    let host = spawn_host(&f);
    host.join().unwrap().unwrap();
    let session = f.store.get_session(&f.session_id).unwrap().unwrap();
    assert_eq!(session.state, SessionState::Ended);
    let reason = session.ended_reason.clone().unwrap_or_default();
    assert!(
        reason.contains("setup failed")
            || reason.contains("adapter exited")
            || reason.contains("connection error"),
        "{session:?}"
    );
    assert!(!f.cfg.socket_path.exists());
}

#[test]
fn missing_adapter_is_an_error() {
    let f = fixture(
        RuntimeMode::Autopilot,
        Harness::Custom("definitely-not-a-real-adapter-xyz".into()),
        None,
    );
    let host = spawn_host(&f);
    let err = host.join().unwrap().unwrap_err();
    assert!(err.to_string().contains("failed to spawn adapter"), "{err}");
}

/// `AXEL_ACP_REAL=1 cargo test -p axel-acp real_goose -- --ignored --nocapture` with `goose` on PATH.
#[test]
#[ignore = "needs goose on PATH and AXEL_ACP_REAL=1"]
fn real_goose_smoke() {
    if std::env::var("AXEL_ACP_REAL").as_deref() != Ok("1") {
        eprintln!("AXEL_ACP_REAL != 1; skipping");
        return;
    }
    if std::process::Command::new("goose")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("goose not on PATH; skipping");
        return;
    }
    let f = fixture(
        RuntimeMode::Plan,
        Harness::Goose,
        Some("Reply with exactly the word pong and nothing else."),
    );
    let host = spawn_host(&f);
    wait_until("a turn", Duration::from_secs(180), || {
        f.store.turns(&f.thread_id).unwrap().len() == 1
    });
    let turns = f.store.turns(&f.thread_id).unwrap();
    eprintln!(
        "goose said: {:?} ({})",
        turns[0].summary.assistant_text, turns[0].summary.stop_reason
    );
    assert!(
        f.store
            .items(&f.session_id, 0, 100)
            .unwrap()
            .iter()
            .any(|i| i.kind == ItemKind::AssistantMessage)
    );
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
    eprintln!("{}", f.pane.text());
}

fn queued_texts(f: &Fixture) -> Vec<String> {
    f.store
        .items(&f.session_id, 0, 1000)
        .unwrap()
        .into_iter()
        .filter(|i| i.kind == ItemKind::UserMessage && i.status == Some(ItemStatus::Pending))
        .map(|i| i.content["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn user_texts(f: &Fixture) -> Vec<(String, Option<ItemStatus>)> {
    f.store
        .items(&f.session_id, 0, 1000)
        .unwrap()
        .into_iter()
        .filter(|i| i.kind == ItemKind::UserMessage)
        .map(|i| (i.content["text"].as_str().unwrap_or_default().to_string(), i.status))
        .collect()
}

#[test]
fn prompts_sent_mid_turn_queue_and_steer_interrupts() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("sleep"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("running", Duration::from_secs(10), || {
        matches!(
            socket::send(&sock, &Command::Status),
            Ok(Reply::Status { state: SessionState::Running, turn: 1, .. })
        )
    });
    let prompt = |text: &str, steer: bool| {
        socket::send(&sock, &Command::Prompt { text: text.into(), attachments: vec![], steer, from: None, skills: vec![] }).unwrap()
    };
    // Two prompts mid-turn are queued as pending user messages, in order.
    let Reply::Queued { .. } = prompt("sleep", false) else { panic!("expected queued") };
    let Reply::Queued { item_id: second } = prompt("hello later", false) else { panic!("expected queued") };
    let Reply::Queued { item_id: dropped } = prompt("never mind", false) else { panic!("expected queued") };
    assert_eq!(queued_texts(&f), vec!["sleep", "hello later", "never mind"]);
    assert!(matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { queued: 3, .. })));

    // Dequeue removes one; unknown ids are refused.
    send_ok(&sock, Command::Dequeue { item_id: dropped.clone() });
    assert_eq!(queued_texts(&f), vec!["sleep", "hello later"]);
    assert!(matches!(socket::send(&sock, &Command::Dequeue { item_id: dropped }), Ok(Reply::Error { .. })));

    // Steering the second one cancels turn 1 and runs it next, ahead of the first.
    send_ok(&sock, Command::Steer { item_id: second });
    wait_until("steered turn", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
    let turns = f.store.turns(&f.thread_id).unwrap();
    assert_eq!(turns[0].summary.stop_reason, "cancelled");
    assert_eq!(turns[1].summary.user_text, "hello later");
    assert_eq!(turns[1].summary.stop_reason, "end_turn");

    // The remaining queued prompt starts by itself once the steered turn ends.
    wait_until("queued turn running", Duration::from_secs(20), || {
        matches!(
            socket::send(&sock, &Command::Status),
            Ok(Reply::Status { state: SessionState::Running, turn: 3, queued: 0, .. })
        )
    });
    assert!(queued_texts(&f).is_empty());
    // Placeholders are replaced by the real message at turn start, so the order is the run order.
    assert_eq!(
        user_texts(&f),
        vec![
            ("sleep".into(), Some(ItemStatus::Completed)),
            ("hello later".into(), Some(ItemStatus::Completed)),
            ("sleep".into(), Some(ItemStatus::Completed)),
        ]
    );

    // A steer prompt from the composer jumps the queue and interrupts; a queued
    // prompt left behind at stop is kept as cancelled.
    let Reply::Queued { .. } = prompt("left behind", false) else { panic!("expected queued") };
    let Reply::Queued { .. } = prompt("sleep", true) else { panic!("expected queued") };
    wait_until("turn 4 running", Duration::from_secs(20), || {
        matches!(
            socket::send(&sock, &Command::Status),
            Ok(Reply::Status { state: SessionState::Running, turn: 4, queued: 1, .. })
        )
    });
    assert_eq!(f.store.turns(&f.thread_id).unwrap()[2].summary.stop_reason, "cancelled");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
    assert!(user_texts(&f).contains(&("left behind".into(), Some(ItemStatus::Cancelled))), "{:?}", user_texts(&f));
    assert!(queued_texts(&f).is_empty(), "nothing stays pending after the host stops");
}

#[test]
fn managed_runtime_modes_use_the_adapters_advertised_ids() {
    const CHILD_FLAG: &str = "AXEL_TEST_RUNTIME_MODES_CHILD";
    // Isolate adapter overrides from the other host tests.
    if std::env::var_os(CHILD_FLAG).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "managed_runtime_modes_use_the_adapters_advertised_ids", "--nocapture"])
            .env(CHILD_FLAG, "1")
            .env("AXEL_ACP_HERMES", env!("CARGO_BIN_EXE_fake_acp_agent"))
            .env("AXEL_ACP_CLAUDE", env!("CARGO_BIN_EXE_fake_acp_agent"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }

    use RuntimeMode::{Autopilot, Edits, Plan};
    for (harness, mode, advertised, expected) in [
        (Harness::Hermes, Autopilot, "snake", &["dont_ask", "default"][..]),
        (Harness::Hermes, Edits, "snake", &["accept_edits"]),
        (Harness::Hermes, Plan, "snake", &[]),
        (Harness::Claude, Autopilot, "claude-root", &[]),
        (Harness::Claude, Edits, "collision", &["acceptEdits"]),
    ] {
        let mut f = fixture(mode, harness.clone(), None);
        f.cfg.env.push(("FAKE_AGENT_MODES".into(), advertised.into()));
        if harness == Harness::Hermes && mode == Autopilot {
            let host = spawn_host(&f);
            wait_until("session idle", Duration::from_secs(10), || {
                f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
            });
            send_ok(&f.cfg.socket_path, Command::SetMode { mode: Plan });
            wait_until("adapter back in default", Duration::from_secs(10), || {
                f.pane.text().contains("mode default (plan)")
            });
            send_ok(&f.cfg.socket_path, Command::Stop);
            host.join().unwrap().unwrap();
        } else {
            host_until_idle(&f);
        }
        let requests = logged_requests(&f, "session/set_mode");
        let ids: Vec<_> = requests.iter().map(|params| params["modeId"].as_str().unwrap()).collect();
        assert_eq!(ids, expected, "{harness} {mode}");
        if harness == Harness::Hermes && matches!(mode, Autopilot | Plan) {
            assert!(f.pane.text().contains("agent has no plan mode; staying in default"), "{}", f.pane.text());
        }
    }
}

#[test]
fn set_mode_mid_session_reaches_policy_writes_and_the_session_row() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    send_ok(&sock, Command::SetMode { mode: RuntimeMode::Plan });
    wait_until("mode recorded", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().runtime_mode == RuntimeMode::Plan
    });
    send_ok(
        &sock,
        Command::Prompt { text: "writefile:nope.txt:x".into(), attachments: vec![], steer: false, from: None, skills: vec![] },
    );
    wait_until("turn", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    assert_eq!(f.store.turns(&f.thread_id).unwrap()[0].summary.assistant_text, "write denied");
    assert!(!f.cfg.cwd.join("nope.txt").exists());
    // And back: writes work again.
    send_ok(&sock, Command::SetMode { mode: RuntimeMode::Autopilot });
    send_ok(
        &sock,
        Command::Prompt { text: "writefile:yes.txt:ok".into(), attachments: vec![], steer: false, from: None, skills: vec![] },
    );
    wait_until("turn 2", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
    assert_eq!(std::fs::read_to_string(f.cfg.cwd.join("yes.txt")).unwrap(), "ok");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn agent_models_resolve_against_the_adapters_list() {
    use axel_acp::resolve_model;
    let listed: Vec<serde_json::Value> = serde_json::from_str(
        r#"[{"modelId":"default","name":"Default (recommended)"},{"modelId":"opus","name":"Opus 5.5"},
            {"modelId":"claude-opus-5","name":"Opus 5"},{"modelId":"fable","name":"Fable 5.1"},
            {"modelId":"haiku","name":"Haiku 5.5"}]"#,
    )
    .unwrap();
    assert_eq!(resolve_model("fable", &listed).as_deref(), Some("fable"));
    assert_eq!(resolve_model("Fable", &listed).as_deref(), Some("fable"), "any case");
    assert_eq!(resolve_model("opus 5", &listed).as_deref(), Some("claude-opus-5"), "by display name");
    assert_eq!(resolve_model("opus", &listed).as_deref(), Some("opus"), "exact id before a substring");
    assert_eq!(resolve_model("Fable 5.1", &listed).as_deref(), Some("fable"));
    assert_eq!(resolve_model("claude-fable-5-1", &listed), None, "unlisted ids go through unchanged");
}

#[test]
fn prompts_from_another_agent_are_framed_for_the_agent_and_tagged_on_the_item() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    let from = axel_acp::socket::Sender::new("PKnova", "nova");
    send_ok(
        &sock,
        Command::Prompt { text: "can you check auth.rs?".into(), attachments: vec![], steer: false, from: Some(from), skills: vec![] },
    );
    wait_until("turn", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    // The thread shows the message as written, tagged with its sender.
    let item = f
        .store
        .thread_items(&f.thread_id, 100)
        .unwrap()
        .into_iter()
        .find(|it| it.kind == ItemKind::UserMessage)
        .unwrap();
    assert_eq!(item.content["text"], "can you check auth.rs?");
    assert_eq!(item.content["from"], "PKnova");
    // The agent reads who wrote it and how to answer.
    let log = std::fs::read_to_string(&f.cfg.log_path).unwrap();
    assert!(log.contains("Message from nova, another Axel agent"), "{log}");
    assert!(log.contains("your answer goes back to nova by itself"), "{log}");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn each_turn_starts_with_what_the_agent_missed_and_notes_wait_for_it() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    // Another agent, nova, already worked on the thread: the owner asked it
    // something and it answered. Only the owner saw that.
    let nova = Keypair::generate();
    f.store
        .insert_agent(&axel_store::NewAgent {
            pubkey: nova.public().to_base58(),
            name: "nova".into(),
            harness: Harness::Claude,
            model: None,
            effort: None,
            skills: vec![],
            prompt: None,
            color: None,
            runtime_mode: RuntimeMode::default(),
            auth_tag: None,
            profile_id: None,
            device: None,
        })
        .unwrap();
    let nova_session = f
        .store
        .start_session(
            &f.owner,
            &NewSession {
                thread_id: f.thread_id.clone(),
                agent_pubkey: nova.public().to_base58(),
                environment_id: "env-local".into(),
                environment_label: "local".into(),
                project_repo_key: None,
                harness: Harness::Claude,
                runtime_mode: RuntimeMode::Autopilot,
                resumed_from: None,
                runtime: SessionRuntime::Managed,
            },
        )
        .unwrap();
    let said = |kind: ItemKind, text: &str| {
        f.store
            .push_item(&axel_store::NewItem {
                session_id: nova_session.id.clone(),
                thread_id: f.thread_id.clone(),
                turn: 1,
                kind,
                status: Some(ItemStatus::Completed),
                ref_id: None,
                content: serde_json::json!({ "text": text }),
            })
            .unwrap();
    };
    said(ItemKind::UserMessage, "compare the two reports");
    said(ItemKind::AssistantMessage, "Harmonic is ahead on A1.6 to A1.8.");

    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    send_ok(&sock, Command::Prompt { text: "@atlas what do you think?".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn 1", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);

    // The agent read nova's answer and who else is here before the question.
    let log = std::fs::read_to_string(&f.cfg.log_path).unwrap();
    assert!(log.contains("You're joining a thread that's already under way"), "{log}");
    assert!(log.contains(r"[The owner, to nova]\ncompare the two reports"), "{log}");
    assert!(log.contains(r"[nova replied]\nHarmonic is ahead on A1.6 to A1.8."), "{log}");
    assert!(log.contains("Also on this thread: nova (idle)"), "{log}");
    assert!(log.contains(r"---\n\n@atlas what do you think?"), "the question comes last: {log}");
    // The thread shows the question as typed.
    assert!(user_texts(&f).iter().any(|(t, _)| t == "@atlas what do you think?"), "{:?}", user_texts(&f));

    // A note from nova starts no turn; it shows on the thread.
    let from = axel_acp::socket::Sender::new(nova.public().to_base58(), "nova");
    send_ok(&sock, Command::Note { text: "FYI: the QEDIT build passes now.".into(), from });
    wait_until("the note on the thread", Duration::from_secs(5), || {
        user_texts(&f).iter().any(|(t, _)| t == "FYI: the QEDIT build passes now.")
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.store.turns(&f.thread_id).unwrap().len(), 1, "a note doesn't start a turn");
    said(ItemKind::AssistantMessage, "Second finding: A2 needs the two-run form.");

    // The next turn carries only what's new: the note and nova's new reply.
    send_ok(&sock, Command::Prompt { text: "and now?".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn 2", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
    let log = std::fs::read_to_string(&f.cfg.log_path).unwrap();
    assert!(log.contains("Since your last turn on this thread"), "{log}");
    assert!(log.contains(r"[nova left you a note (no reply needed)]\nFYI: the QEDIT build passes now."), "{log}");
    assert!(log.contains(r"[nova replied]\nSecond finding: A2 needs the two-run form."), "{log}");
    assert_eq!(log.matches("Harmonic is ahead").count(), 1, "what it already saw isn't repeated: {log}");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn work_after_the_turn_shows_as_working_until_it_is_over() {
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("background"));
    f.cfg.background_quiet = Some(Duration::from_millis(400));
    let host = spawn_host(&f);
    let status = || f.store.status(&f.session_id).unwrap();
    wait_until("the turn ended", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    wait_until("working in the background", Duration::from_secs(10), || {
        status().is_some_and(|st| st.state == axel_store::StatusState::Working && st.msg.as_deref() == Some("working in the background"))
    });
    // The sub-agent's tool call runs for 900 ms: the session isn't done meanwhile.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(status().unwrap().state, axel_store::StatusState::Working, "its tool call still runs");
    wait_until("done once it is over", Duration::from_secs(10), || status().is_some_and(|st| st.state == axel_store::StatusState::Done));
    assert_eq!(status().unwrap().msg.as_deref(), Some("The logs show two stuck channels."), "what it found, not the turn's first words");
    assert!(f.pane.text().contains("state=working") && f.pane.text().matches("state=done").count() >= 2, "Rex heard done, working, then done");
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn a_failed_turn_tells_rex_and_the_status_why() {
    use base64::Engine;
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("spend-cap"));
    let host = spawn_host(&f);
    wait_until("the failed turn", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    wait_until("error status", Duration::from_secs(10), || {
        f.store.status(&f.session_id).unwrap().is_some_and(|st| st.state == axel_store::StatusState::Error)
    });
    let st = f.store.status(&f.session_id).unwrap().unwrap();
    assert_eq!(st.title.as_deref(), Some("turn 1 error"));
    assert_eq!(st.msg.as_deref(), Some("You hit your spend cap set by the owner of your workspace."), "the provider's reason, not just \"error\"");
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
    let reason = base64::prelude::BASE64_STANDARD.encode("You hit your spend cap set by the owner of your workspace.");
    assert!(f.pane.text().contains("state=error:app=axel:title=") && f.pane.text().contains(&format!(":msg={reason}")), "Rex hears the reason too");
}

#[test]
fn the_host_reports_program_status_to_its_pane_as_osc_7501() {
    use base64::Engine;
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    // The title is the stored agent's name, whatever `$AXEL_AGENT_NAME` the
    // test process inherited (it is the caller's name inside an Axel session).
    f.store
        .insert_agent(&NewAgent { pubkey: f.cfg.agent_pubkey.clone(), name: "scout".into(), ..Default::default() })
        .unwrap();
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    send_ok(&sock, Command::Prompt { text: "fix the login bug".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    // Finished: done, a result the owner hasn't seen, with the reply's first line.
    // (Recorded just after the turn: wait for it.)
    wait_until("done", Duration::from_secs(10), || {
        f.store.status(&f.session_id).unwrap().is_some_and(|st| st.state == axel_store::StatusState::Done)
    });
    let st = f.store.status(&f.session_id).unwrap().unwrap();
    assert_eq!(st.state, axel_store::StatusState::Done);
    assert_eq!(st.msg.as_deref(), Some("Hello, world.Tests pass."));
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();

    let b64 = |s: &str| base64::prelude::BASE64_STANDARD.encode(s);
    let pane = f.pane.text();
    let reports: Vec<&str> = pane.split("\x1b]7501;").skip(1).map(|r| r.split("\x1b\\").next().unwrap()).collect();
    let states: Vec<&str> = reports.iter().map(|r| r.split(':').next().unwrap()).collect();
    // working while the turn runs, done when its result is ready, cleared when the session ends.
    let working = states.iter().position(|s| *s == "state=working").expect("working");
    let done = states.iter().position(|s| *s == "state=done").expect("done");
    assert!(working < done && states.last() == Some(&"state=clear"), "{states:?}");
    // Every report is whole: app and the agent's name as title, every time.
    for r in &reports {
        assert!(r.contains(":app=axel") && r.contains(&format!(":title={}", b64("scout"))), "{r}");
    }
    assert!(reports[working].contains(&format!(":msg={}", b64("fix the login bug"))), "{}", reports[working]);
}

#[test]
fn a_question_waits_for_the_owner_even_in_autopilot() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    send_ok(&sock, Command::Prompt { text: "ask".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    // Autopilot would allow a permission at once; a question waits for the owner.
    let question = || f.store.items(&f.session_id, 0, 1000).unwrap().into_iter().find(|i| i.kind == ItemKind::Question);
    // The question item is published before the host marks the session blocked.
    wait_until("the pane to report a blocked question", Duration::from_secs(10), || {
        f.pane.text().contains("state=blocked:kind=question")
    });
    let q = question().unwrap();
    assert_eq!(q.status, Some(ItemStatus::Pending), "nobody answered for the owner");
    assert_eq!(q.content["title"], "Database: Which one?");
    assert_eq!(f.store.get_session(&f.session_id).unwrap().unwrap().state, SessionState::Blocked);

    send_ok(&sock, Command::Answer { item_id: q.id.clone(), option_id: "answer:1".into() });
    wait_until("turn", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    assert_eq!(question().unwrap().status, Some(ItemStatus::Answered));
    let said = f.store.items(&f.session_id, 0, 1000).unwrap().into_iter().filter(|i| i.kind == ItemKind::AssistantMessage).map(|i| i.content["text"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
    assert!(said.iter().any(|t| t.contains("picked answer:1")), "the agent got the pick: {said:?}");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

/// A stand-in `axel` that records how `send --reply` was called.
fn reply_recorder(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("reply.log");
    let exe = dir.join("axel-stub");
    std::fs::write(&exe, format!("#!/bin/sh\nprintf '%s|' \"$@\" >> '{}'\necho \" thread=$AXEL_THREAD agent=$AXEL_AGENT\" >> '{}'\n", log.display(), log.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    (exe, log)
}

#[test]
fn a_turn_another_agent_started_returns_its_answer_to_that_agent() {
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    let (exe, log) = reply_recorder(f._dir.path());
    f.cfg.reply_with = Some(exe);
    f.cfg.env = vec![("AXEL_THREAD".into(), f.thread_id.clone()), ("AXEL_AGENT".into(), "PKatlas".into())];
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    // The owner's prompt: nothing to return.
    send_ok(&sock, Command::Prompt { text: "hi".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn 1", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    assert!(!log.exists(), "the owner reads the answer on the thread");
    // nova's message: the answer goes back to nova, as this agent, on this thread.
    let nova = axel_acp::socket::Sender::new("PKnova", "nova");
    send_ok(&sock, Command::Prompt { text: "can you check?".into(), attachments: vec![], steer: false, from: Some(nova.clone()), skills: vec![] });
    wait_until("the answer returned", Duration::from_secs(20), || log.exists());
    let called = std::fs::read_to_string(&log).unwrap();
    // The turn's last message, not the working-out-loud before its tool call.
    assert!(called.starts_with("send|--reply|--to|nova|--|Tests pass.|"), "{called}");
    assert!(called.contains(&format!("thread={}", f.thread_id)) && called.contains("agent=PKatlas"), "{called}");
    // nova's answer starts a turn: nothing goes back, or they'd answer each other forever.
    std::fs::remove_file(&log).unwrap();
    let answer = axel_acp::socket::Sender { reply: true, ..nova };
    send_ok(&sock, Command::Prompt { text: "here you go".into(), attachments: vec![], steer: false, from: Some(answer), skills: vec![] });
    wait_until("turn 3", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 3);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!log.exists(), "an answer isn't answered");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

/// The host on Axel's own Claude adapter, with `fake_claude` as Claude Code.
fn claude_fixture(initial_prompt: Option<&str>) -> (Fixture, PathBuf) {
    let mut f = fixture(RuntimeMode::Autopilot, Harness::Custom(env!("CARGO_BIN_EXE_claude_acp").to_string()), initial_prompt);
    let home = f._dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let log = home.join("claude.log");
    f.cfg.env = vec![
        ("CLAUDE_CODE_EXECUTABLE".into(), env!("CARGO_BIN_EXE_fake_claude").into()),
        ("FAKE_CLAUDE_LOG".into(), log.display().to_string()),
        ("HOME".into(), home.display().to_string()),
        ("CLAUDE_CONFIG_DIR".into(), home.join(".claude").display().to_string()),
    ];
    (f, log)
}

fn item_of(f: &Fixture, id: &str) -> Option<axel_store::ConversationItem> {
    f.store.item(id).unwrap()
}

fn running_turn(sock: &Path, turn: i64) {
    wait_until(&format!("turn {turn} running"), Duration::from_secs(20), || {
        matches!(socket::send(sock, &Command::Status), Ok(Reply::Status { state: SessionState::Running, turn: t, .. }) if t == turn)
    });
}

fn wait_for_claude_work(f: &Fixture, turn: i64) {
    wait_until("Claude to start its work tool", Duration::from_secs(20), || {
        f.store.items(&f.session_id, 0, 1000).unwrap().iter().any(|item| {
            item.turn == turn && item.kind == ItemKind::ToolCall
                && item.ref_id.as_deref() == Some("toolu_w")
        })
    });
}

fn wait_for_codex_turn_id(f: &Fixture) {
    // The adapter relays this delta only after it has installed the Codex turn ID.
    wait_until("Codex turn ID", Duration::from_secs(5), || {
        std::fs::read_to_string(&f.cfg.log_path).is_ok_and(|log| log.contains("Fake Codex is ready to steer."))
    });
}

#[test]
fn a_message_sent_mid_turn_goes_into_it_and_can_be_edited_until_read() {
    let (f, claude_log) = claude_fixture(Some("work"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    // The host can report Running before Claude has received the prompt.
    // Wait for the fake's tool call, which it sends from inside that turn.
    wait_for_claude_work(&f, 1);
    let prompt = |text: &str| socket::send(&sock, &Command::Prompt { text: text.into(), attachments: vec![], steer: false, from: None, skills: vec![] }).unwrap();

    // Into the running turn, not after it: pending until the agent reads it.
    let Reply::Steering { item_id: first } = prompt("also this") else { panic!("expected steering") };
    let it = item_of(&f, &first).unwrap();
    assert_eq!((it.status, it.content["steering"].clone()), (Some(ItemStatus::Pending), serde_json::json!(true)));
    assert!(matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { turn: 1, queued: 1, .. })), "no new turn");

    // Not read yet: it can be edited, in place.
    send_ok(&sock, Command::Edit { item_id: first.clone(), text: "also this, edited".into(), skills: vec![] });
    assert_eq!(item_of(&f, &first).unwrap().content["text"], "also this, edited");
    wait_until("withdrawn from Claude's queue", Duration::from_secs(5), || {
        std::fs::read_to_string(&claude_log).unwrap().contains("cancel_async_message")
    });

    // The agent reads both at its next step; one turn for all of it.
    let Reply::Steering { item_id: second } = prompt("fold") else { panic!("expected steering") };
    wait_until("turn 1 ended", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    let turns = f.store.turns(&f.thread_id).unwrap();
    assert_eq!(turns[0].summary.stop_reason, "end_turn");
    assert!(turns[0].summary.assistant_text.contains("read: also this, edited, fold"), "{:?}", turns[0].summary.assistant_text);
    for id in [&first, &second] {
        let it = item_of(&f, id).unwrap();
        assert_eq!(it.status, Some(ItemStatus::Completed), "read: {:?}", it.content);
        assert_eq!(it.content.get("steering"), None);
        assert_eq!(it.content.get("queued"), None);
    }
    // Read: too late to edit.
    assert!(matches!(socket::send(&sock, &Command::Edit { item_id: first, text: "x".into(), skills: vec![] }), Ok(Reply::Error { .. })));

    // Withdrawn before it's read: gone.
    let Reply::Ok = prompt("work") else { panic!("a new turn") };
    wait_for_claude_work(&f, 2);
    let Reply::Steering { item_id: oops } = prompt("oops") else { panic!("expected steering") };
    send_ok(&sock, Command::Dequeue { item_id: oops.clone() });
    assert!(item_of(&f, &oops).is_none());

    // Cancelled with one not read yet: it runs next, as a turn of its own.
    let Reply::Steering { item_id: next } = prompt("next please") else { panic!("expected steering") };
    send_ok(&sock, Command::Cancel);
    wait_until("turn 3 ended", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 3);
    let turns = f.store.turns(&f.thread_id).unwrap();
    assert_eq!(turns[1].summary.stop_reason, "cancelled");
    assert_eq!(turns[2].summary.user_text, "next please");
    assert!(item_of(&f, &next).is_none(), "its placeholder gave way to the turn's own message");

    // Another agent's message mid-turn still waits for its own turn, so its answer goes back to it.
    let Reply::Ok = prompt("work") else { panic!("a new turn") };
    wait_for_claude_work(&f, 4);
    let from = axel_acp::socket::Sender::new("PKnova", "nova");
    let reply = socket::send(&sock, &Command::Prompt { text: "from nova".into(), attachments: vec![], steer: false, from: Some(from), skills: vec![] }).unwrap();
    assert!(matches!(reply, Reply::Queued { .. }), "{reply:?}");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn a_turns_spend_and_context_fill_land_in_the_store() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("spend"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("turn 1", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    let u = f.store.usage(&f.session_id).unwrap().expect("usage recorded");
    assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens, u.turns), (10, 50, 100, 1));
    assert!((u.cost_usd_est - 0.5).abs() < 1e-9, "the reported cost, not an estimate");
    let ctx = f.store.session_contexts().unwrap();
    assert_eq!((ctx[0].used, ctx[0].size), (1234, 200_000));
    let limits = f.store.plan_limits().unwrap();
    assert_eq!((limits[0].window, limits[0].used_pct, limits[0].resets_at), (axel_store::LimitWindow::FiveHour, 30.0, Some(1000)));
    assert_eq!(limits[0].harness, fake_harness(), "kept under the harness that said it");
    assert_eq!((limits[0].account.as_str(), limits[0].agents.as_slice()), ("", std::slice::from_ref(&f.cfg.agent_pubkey)), "under the session's account, its agent reporting");

    // Usage not in Axel's terms isn't summed.
    send_ok(&sock, Command::Prompt { text: "spend-unmarked".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn 2", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
    assert_eq!(f.store.usage(&f.session_id).unwrap().unwrap().turns, 1);
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn custom_agents_select_models_with_config_options_and_keep_legacy_support() {
    for api in ["config", "legacy"] {
        let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("hello"));
        f.cfg.env.push(("FAKE_AGENT_MODELS".into(), api.into()));
        f.cfg.model = Some("Flash".into());
        let host = spawn_host(&f);
        wait_until("configured turn", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
        assert!(f.pane.text().contains("model provider/flash"), "{api}: {}", f.pane.text());
        assert!(!f.store.items(&f.session_id, 0, 1000).unwrap().iter().any(|i| i.kind == ItemKind::Error), "{api}: {}", f.pane.text());
        send_ok(&f.cfg.socket_path, Command::Stop);
        host.join().unwrap().unwrap();
    }
}

#[test]
fn standard_usage_records_cumulative_usd_cost_once_without_billing_context_tokens() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("spend-standard:0.125"));
    let host = spawn_host(&f);
    wait_until("first cost", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    send_ok(&f.cfg.socket_path, Command::Prompt { text: "spend-standard:0.2".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("second cost", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
    let usage = f.store.usage(&f.session_id).unwrap().unwrap();
    assert!((usage.cost_usd_est - 0.2).abs() < 1e-9);
    assert_eq!((usage.input_tokens, usage.output_tokens, usage.turns), (0, 0, 2));
    let context = f.store.session_contexts().unwrap();
    assert_eq!((context[0].used, context[0].size), (4763, 1000000));
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn standard_cost_is_not_added_again_from_extensions_or_prompt_replies() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("spend-mixed"));
    let host = spawn_host(&f);
    wait_until("mixed usage", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    let usage = f.store.usage(&f.session_id).unwrap().unwrap();
    assert!((usage.cost_usd_est - 0.5).abs() < 1e-9);
    assert_eq!((usage.input_tokens, usage.output_tokens, usage.turns), (10, 50, 1));
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn restarting_a_host_does_not_charge_its_existing_cumulative_cost_again() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("spend-standard:0.2"));
    f.store.add_usage(&f.owner, &f.session_id, &axel_store::UsageDelta {
        cost_usd_est: 0.125,
        ..Default::default()
    }, None).unwrap();
    let host = spawn_host(&f);
    wait_until("continued usage", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    assert!((f.store.usage(&f.session_id).unwrap().unwrap().cost_usd_est - 0.2).abs() < 1e-9);
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn a_turn_in_a_git_workspace_leaves_checkpoints_and_what_it_changed() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").arg("-C").arg(&f.cfg.cwd).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "t@t"],
        &["config", "user.name", "t"],
        &["config", "commit.gpgsign", "false"],
    ] {
        git(args);
    }
    std::fs::write(f.cfg.cwd.join("notes.md"), "one\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "base"]);
    let head = git(&["rev-parse", "HEAD"]);

    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("idle after setup", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    // Turn 1: the agent rewrites notes.md through the client's fs (no edit tool call).
    send_ok(&sock, Command::Prompt { text: "writefile:notes.md:one\ntwo\n".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn 1", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    // The owner adds a file between turns; turn 2 changes nothing itself.
    std::fs::write(f.cfg.cwd.join("between.txt"), "owner\n").unwrap();
    send_ok(&sock, Command::Prompt { text: "fix the login bug".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn 2", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();

    let turns = f.store.turns(&f.thread_id).unwrap();
    let c1 = turns[0].summary.changes.as_ref().expect("turn 1 left checkpoints");
    assert_eq!(c1.before, head, "a clean tree before the turn is HEAD itself");
    assert_ne!(c1.after, head);
    assert_eq!(c1.files.len(), 1, "{:?}", c1.files);
    let f1 = &c1.files[0];
    assert_eq!((f1.path.as_str(), f1.added, f1.removed, f1.authored), ("notes.md", Some(1), Some(0), false));
    assert!(!c1.between_turns && !c1.truncated);
    let c2 = turns[1].summary.changes.as_ref().expect("turn 2 left checkpoints");
    assert_ne!(c2.before, c1.after, "the owner's file makes the tree at the start of turn 2 another one…");
    assert!(c2.between_turns, "…which the turn says");
    // The owner's file is already in turn 2's `before`, so the turn's own diff is empty.
    assert!(c2.files.is_empty(), "{:?}", c2.files);
    assert_eq!(c2.before, c2.after);

    // Both ends of both turns are kept as refs; HEAD, the index and the branches are untouched.
    let refs = git(&["for-each-ref", "--format=%(refname)", "refs/axel/checkpoints"]);
    let prefix = format!("refs/axel/checkpoints/{}/{}", f.thread_id, f.session_id);
    assert_eq!(
        refs.lines().collect::<Vec<_>>(),
        vec![format!("{prefix}/1/after"), format!("{prefix}/1/before"), format!("{prefix}/2/after"), format!("{prefix}/2/before")]
    );
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    assert!(git(&["diff", "--cached", "--name-only"]).is_empty());
    assert_eq!(git(&["branch", "--list"]).lines().count(), 1);
    // The local TurnEnd item carries the same, for the thread view.
    let ends: Vec<_> = f.store.items(&f.session_id, 0, 500).unwrap().into_iter().filter(|i| i.kind == ItemKind::TurnEnd).collect();
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].content["changes"]["files"][0]["path"], "notes.md");
    assert_eq!(ends[1].content["changes"]["between_turns"], true);
}

#[test]
fn the_owner_message_is_visible_while_the_before_checkpoint_is_still_running() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("publish before repository work"));
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").arg("-C").arg(&f.cfg.cwd).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "--quiet"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(f.cfg.cwd.join(".gitattributes"), "*.slow filter=axel-test\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "base"]);
    std::fs::write(f.cfg.cwd.join(".git/slow-filter"), "touch .git/filter-started\nwhile [ ! -e .git/filter-release ]; do sleep 0.02; done\ncat\n").unwrap();
    git(&["config", "filter.axel-test.clean", "sh .git/slow-filter"]);
    std::fs::write(f.cfg.cwd.join("new.slow"), "content\n").unwrap();
    struct Release(PathBuf);
    impl Drop for Release { fn drop(&mut self) { let _ = std::fs::write(&self.0, "release"); } }
    let release = Release(f.cfg.cwd.join(".git/filter-release"));
    let host = spawn_host(&f);
    wait_until("checkpoint filter started", Duration::from_secs(5), || f.cfg.cwd.join(".git/filter-started").exists());
    let messages = f.store.items(&f.session_id, 0, 100).unwrap();
    assert!(messages.iter().any(|i| i.kind == ItemKind::UserMessage && i.content["text"] == "publish before repository work"));
    let log = std::fs::read_to_string(&f.cfg.log_path).unwrap();
    assert!(!log.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|v| v["dir"] == "out" && v["frame"]["method"] == "session/prompt"), "the agent must still wait for the before snapshot");
    drop(release);
    wait_until("turn completed", Duration::from_secs(5), || !f.store.turns(&f.thread_id).unwrap().is_empty());
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn multiple_choice_questions_validate_and_deliver_the_complete_set() {
    let f=fixture(RuntimeMode::Autopilot,fake_harness(),Some("ask-many"));
    let host=spawn_host(&f);
    let question=|| f.store.items(&f.session_id,0,1000).unwrap().into_iter().find(|i|i.kind==ItemKind::Question);
    wait_until("multi-select question",Duration::from_secs(10),||question().is_some());
    let q=question().unwrap();
    assert_eq!(q.content["multi_select"],serde_json::json!({"min":1,"max":2}));
    let bad=socket::send(&f.cfg.socket_path,&Command::Answer {item_id:q.id.clone(),option_id:r#"answer:multi:["answer:0","answer:0"]"#.into()}).unwrap();
    assert!(matches!(bad,Reply::Error {..}));
    assert_eq!(question().unwrap().status,Some(ItemStatus::Pending),"bad answers cannot consume the pending question");
    let encoded=r#"answer:multi:["answer:0","answer:1"]"#;
    send_ok(&f.cfg.socket_path,Command::Answer {item_id:q.id,option_id:encoded.into()});
    wait_until("answered multi-select turn",Duration::from_secs(20),||f.store.turns(&f.thread_id).unwrap().len()==1);
    assert_eq!(question().unwrap().content["answer"],encoded);
    assert_eq!(question().unwrap().status,Some(ItemStatus::Answered));
    let said=f.store.items(&f.session_id,0,1000).unwrap().into_iter().filter(|i|i.kind==ItemKind::AssistantMessage).map(|i|i.content["text"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
    assert!(said.iter().any(|t|t.contains(encoded)),"the adapter must receive every selected option: {said:?}");
    send_ok(&f.cfg.socket_path,Command::Stop);
    host.join().unwrap().unwrap();
}

// --- reasoning effort ---------------------------------------------------------

/// The `session/set_config_option` requests the host sent, from its frame log.
fn config_options_set(f: &Fixture) -> Vec<serde_json::Value> {
    logged_requests(f, "session/set_config_option")
}

fn logged_requests(f: &Fixture, method: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(&f.cfg.log_path)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["dir"] == "out" && v["frame"]["method"] == method)
        .map(|v| v["frame"]["params"].clone())
        .collect()
}

/// Host a session of the fake agent to idle and stop it.
fn host_until_idle(f: &Fixture) {
    let host = spawn_host(f);
    wait_until("session idle", Duration::from_secs(10), || f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle);
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}

fn errors(f: &Fixture) -> Vec<String> {
    f.store.items(&f.session_id, 0, 1000).unwrap().iter().filter(|i| i.kind == ItemKind::Error).map(|i| i.content["message"].as_str().unwrap_or_default().to_string()).collect()
}

#[test]
fn a_harness_with_an_effort_selector_is_set_to_the_agents_effort_on_new_and_load() {
    for (advertised, resume, config_id) in [("category", false, "thinking-budget"), ("category", true, "thinking-budget"), ("named", false, "depth")] {
        let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
        f.cfg.env.push(("FAKE_AGENT_EFFORT".into(), advertised.into()));
        f.cfg.effort = Some(axel_store::Effort::High);
        if resume {
            f.cfg.env.push(("FAKE_AGENT_LOAD".into(), "1".into()));
            f.cfg.resume_native_id = Some("saved-session".into());
        }
        host_until_idle(&f);
        let sid = if resume { "saved-session" } else { "fake-session-1" };
        assert_eq!(config_options_set(&f), [serde_json::json!({ "sessionId": sid, "configId": config_id, "value": "high" })], "{advertised} resume={resume}");
        assert!(errors(&f).is_empty(), "{:?}", errors(&f));
        assert!(f.pane.text().contains("effort high"), "{}", f.pane.text());
    }
}

#[test]
fn a_summary_selector_listed_first_is_not_taken_for_the_effort_selector() {
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    f.cfg.env.push(("FAKE_AGENT_EFFORT".into(), "after-summary".into()));
    f.cfg.effort = Some(axel_store::Effort::High);
    host_until_idle(&f);
    assert_eq!(config_options_set(&f), [serde_json::json!({ "sessionId": "fake-session-1", "configId": "reasoning_effort", "value": "high" })]);
    assert!(errors(&f).is_empty(), "{:?}", errors(&f));
}

#[test]
fn the_model_and_the_effort_are_each_set_on_their_own_selector() {
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    f.cfg.env.push(("FAKE_AGENT_MODELS".into(), "config".into()));
    f.cfg.env.push(("FAKE_AGENT_EFFORT".into(), "category".into()));
    f.cfg.model = Some("Flash".into());
    f.cfg.effort = Some(axel_store::Effort::Low);
    host_until_idle(&f);
    let set: Vec<(String, String)> = config_options_set(&f).iter().map(|p| (p["configId"].as_str().unwrap().to_string(), p["value"].as_str().unwrap().to_string())).collect();
    assert_eq!(set, [("model-picker".to_string(), "provider/flash".to_string()), ("thinking-budget".to_string(), "low".to_string())]);
    assert!(errors(&f).is_empty(), "{:?}", errors(&f));
}

#[test]
fn an_effort_the_harness_cannot_take_warns_and_the_session_goes_on() {
    // (what the agent advertises, the effort wanted, requests sent, what the warning says, the level it reports the session left at)
    // The fake's selector reports `currentValue` medium, which is not asked of it here.
    for (advertised, effort, sent, says, left) in [
        (Some("category"), axel_store::Effort::Max, 0, "offers low, medium, high", "; it stays at medium"),
        (Some("no-current"), axel_store::Effort::Max, 0, "offers low, medium, high", "; its effort is unchanged"),
        (None, axel_store::Effort::High, 0, "offers no effort option", "; its effort is unchanged"),
        (Some("refuse"), axel_store::Effort::High, 1, "effort is locked", "; it stays at medium"),
    ] {
        let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
        if let Some(a) = advertised {
            f.cfg.env.push(("FAKE_AGENT_EFFORT".into(), a.into()));
        }
        f.cfg.effort = Some(effort);
        // Reaching idle is the session going on.
        host_until_idle(&f);
        assert_eq!(config_options_set(&f).len(), sent, "{advertised:?}");
        let warnings = errors(&f);
        assert_eq!(warnings.len(), 1, "{advertised:?}: {warnings:?}");
        assert!(warnings[0].contains(&format!("effort {effort}")) && warnings[0].contains(says), "{advertised:?}: {warnings:?}");
        // Axel changed nothing, so the level is whatever the harness has, not its default.
        assert!(warnings[0].ends_with(left) && !warnings[0].contains("default"), "{advertised:?}: {warnings:?}");
        assert!(f.pane.text().contains(says), "{}", f.pane.text());
    }
}

#[test]
fn levels_nested_deeper_than_acp_groups_them_are_not_read_and_the_rest_still_are() {
    // The fake lists low and medium in one group, as ACP groups a select's
    // options, and high forty groups further down.
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    f.cfg.env.push(("FAKE_AGENT_EFFORT".into(), "nested".into()));
    f.cfg.effort = Some(axel_store::Effort::Low);
    host_until_idle(&f);
    assert_eq!(config_options_set(&f), [serde_json::json!({ "sessionId": "fake-session-1", "configId": "thinking-budget", "value": "low" })]);
    assert!(errors(&f).is_empty(), "{:?}", errors(&f));

    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    f.cfg.env.push(("FAKE_AGENT_EFFORT".into(), "nested".into()));
    f.cfg.effort = Some(axel_store::Effort::High);
    host_until_idle(&f);
    assert!(config_options_set(&f).is_empty(), "{:?}", config_options_set(&f));
    let warnings = errors(&f);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].ends_with("offers low, medium; it stays at medium"), "{warnings:?}");
}

#[test]
fn an_agent_without_an_effort_sets_no_option_and_is_told_nothing() {
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    f.cfg.env.push(("FAKE_AGENT_EFFORT".into(), "category".into()));
    host_until_idle(&f);
    assert!(config_options_set(&f).is_empty());
    assert!(errors(&f).is_empty());
}

/// Antigravity: the fake agent, linked as `agy` (the program name Axel goes
/// by), so it also answers `agy --print /usage`; and where it logs each
/// read (its working directory and how many entries it held).
struct Agy {
    _dir: tempfile::TempDir,
    harness: Harness,
    log: PathBuf,
}

fn agy() -> Agy {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("agy");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake_acp_agent"), &program).unwrap();
    let log = dir.path().join("usage-reads.log");
    Agy { harness: Harness::Custom(format!("{} acp", program.display())), log, _dir: dir }
}

fn plan_rows(f: &Fixture) -> Vec<(String, axel_store::LimitWindow, f64, Option<i64>)> {
    f.store.plan_limits().unwrap().into_iter().map(|l| (l.harness.to_string(), l.window, l.used_pct, l.resets_at)).collect()
}

fn usage_reads(agy: &Agy) -> Vec<(PathBuf, usize)> {
    std::fs::read_to_string(&agy.log)
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let (cwd, entries) = l.split_once('\t').unwrap();
            (PathBuf::from(cwd), entries.parse().unwrap())
        })
        .collect()
}

#[test]
fn antigravitys_buckets_are_read_when_its_session_starts_and_kept_beside_claudes() {
    use axel_store::LimitWindow::{FiveHour, Week};
    let agy = agy();
    let mut f = fixture(RuntimeMode::Autopilot, agy.harness.clone(), Some("hello"));
    f.cfg.env.push(("FAKE_AGY_LOG".into(), agy.log.display().to_string()));
    let gemini = Harness::Custom("agy gemini".into());
    // The five-hour window was on before; `agy` now says it is disabled.
    f.store.set_plan_limit(&gemini, "", FiveHour, 40.0, Some(1_500)).unwrap();
    f.store.set_plan_limit(&Harness::Claude, "", FiveHour, 13.0, Some(1_000)).unwrap();
    let host = spawn_host(&f);
    let expected = vec![
        ("agy claude/gpt".into(), FiveHour, 1.0, Some(1794557401)),
        ("agy claude/gpt".into(), Week, 1.0, Some(1795144201)),
        ("agy gemini".into(), Week, 100.0, Some(1794618628)),
        ("claude".into(), FiveHour, 13.0, Some(1_000)),
    ];
    wait_until("the limits for all buckets, with the disabled window removed", Duration::from_secs(20), || {
        plan_rows(&f) == expected
    });

    // A turn ending within five minutes of the last read does not read again.
    wait_until("turn 1", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    send_ok(&f.cfg.socket_path, Command::Prompt { text: "again".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    wait_until("turn 2", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
    let reads = usage_reads(&agy);
    assert_eq!(reads.len(), 1, "{reads:?}");
    let (cwd, entries) = &reads[0];
    assert_eq!(*entries, 0, "an empty directory");
    assert!(cwd.canonicalize().is_err() && !cwd.starts_with(&f.cfg.cwd), "a temporary one, not the workspace, gone afterwards: {cwd:?}");
}

#[test]
fn a_failed_antigravity_read_leaves_the_limits_as_they_were_and_the_session_goes_on() {
    use axel_store::LimitWindow::Week;
    let agy = agy();
    let mut f = fixture(RuntimeMode::Autopilot, agy.harness.clone(), Some("hello"));
    f.cfg.env.push(("FAKE_AGY_LOG".into(), agy.log.display().to_string()));
    // It prints its usage and still fails: nothing it printed is taken.
    f.cfg.env.push(("FAKE_AGY_EXIT".into(), "3".into()));
    let gemini = Harness::Custom("agy gemini".into());
    f.store.set_plan_limit(&gemini, "", Week, 50.0, Some(2_000)).unwrap();
    let host = spawn_host(&f);
    wait_until("the failed read", Duration::from_secs(20), || f.pane.text().contains("plan limits:"));
    wait_until("turn 1", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    assert_eq!(f.store.turns(&f.thread_id).unwrap()[0].summary.stop_reason, "end_turn");
    assert_eq!(plan_rows(&f), vec![("agy gemini".into(), Week, 50.0, Some(2_000))]);
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
    assert_eq!(usage_reads(&agy).len(), 1);
}

#[test]
fn a_harness_that_is_not_antigravity_is_never_asked_for_its_usage() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("usage-reads.log");
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("hello"));
    f.cfg.env.push(("FAKE_AGY_LOG".into(), log.display().to_string()));
    let host = spawn_host(&f);
    wait_until("turn 1", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
    assert!(!log.exists());
    assert!(f.store.plan_limits().unwrap().iter().all(|l| !l.harness.as_str().starts_with("agy ")));
}

/// Run the fake agent's plain turn ("Hello, " then "world.") with `triggers`
/// installed, and return the turn's first assistant message and the pane.
fn first_reply_with_store_triggers(triggers: &str) -> (axel_store::ConversationItem, String) {
    let mut f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("hello"));
    f.cfg.env.push(("FAKE_AGENT_PERMISSION".into(), "0".into()));
    f.store.connection().execute_batch(triggers).unwrap();
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("turn 1 recorded", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
    let reply = f
        .store
        .items(&f.session_id, 0, 1000)
        .unwrap()
        .into_iter()
        .find(|i| i.kind == ItemKind::AssistantMessage)
        .expect("an assistant message");
    (reply, f.pane.text())
}

#[test]
fn a_failed_write_of_the_last_chunk_is_repaired_when_the_message_closes() {
    // The text-only write after the last chunk fails; nothing else streams
    // into the message, so only the closing write can store its tail.
    // (`rev` unchanged: not the schema's own trigger that bumps it.)
    let (reply, pane) = first_reply_with_store_triggers(
        "CREATE TRIGGER lose_tail BEFORE UPDATE ON conversation_items
           WHEN NEW.rev = OLD.rev AND NEW.status IS OLD.status AND json_extract(NEW.content_json, '$.text') = 'Hello, world.'
         BEGIN SELECT RAISE(ABORT, 'write rejected'); END;",
    );
    assert!(pane.contains("write rejected"), "{pane}");
    assert_eq!(reply.status, Some(ItemStatus::Completed), "{reply:?}\n{pane}");
    assert_eq!(reply.content["text"], "Hello, world.");
}

#[test]
fn a_failed_insert_of_the_first_chunk_is_repaired_by_the_next() {
    let (reply, pane) = first_reply_with_store_triggers(
        "CREATE TRIGGER lose_head BEFORE INSERT ON conversation_items
           WHEN NEW.kind = 'assistant_message' AND json_extract(NEW.content_json, '$.text') = 'Hello, '
         BEGIN SELECT RAISE(ABORT, 'write rejected'); END;",
    );
    assert!(pane.contains("write rejected"), "{pane}");
    assert_eq!(reply.status, Some(ItemStatus::Completed), "{reply:?}\n{pane}");
    assert_eq!(reply.content["text"], "Hello, world.");
}

#[test]
fn a_message_whose_every_insert_failed_is_inserted_when_it_closes() {
    let (reply, pane) = first_reply_with_store_triggers(
        "CREATE TRIGGER lose_running BEFORE INSERT ON conversation_items
           WHEN NEW.kind = 'assistant_message' AND NEW.status = 'running'
         BEGIN SELECT RAISE(ABORT, 'write rejected'); END;",
    );
    assert!(pane.contains("write rejected"), "{pane}");
    assert_eq!(reply.status, Some(ItemStatus::Completed), "{reply:?}\n{pane}");
    assert_eq!(reply.content["text"], "Hello, world.");
}

#[test]
fn slash_commands_wait_and_keep_unseen_context_for_the_next_prompt() {
    const CHILD_FLAG: &str = "AXEL_TEST_SLASH_CHILD";
    // Isolate adapter overrides from other host tests running in parallel.
    if std::env::var_os(CHILD_FLAG).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "slash_commands_wait_and_keep_unseen_context_for_the_next_prompt", "--nocapture"])
            .env(CHILD_FLAG, "1")
            .env("AXEL_ACP_CLAUDE", env!("CARGO_BIN_EXE_claude_acp"))
            .env("AXEL_ACP_CODEX", env!("CARGO_BIN_EXE_codex_acp"))
            .output().unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }

    for harness in [Harness::Claude, Harness::Codex] {
        let is_codex = harness == Harness::Codex;
        let (f, adapter_log) = if is_codex {
            let mut f = fixture(RuntimeMode::Autopilot, harness.clone(), Some("sleep-ready"));
            let log = f._dir.path().join("codex.jsonl");
            f.cfg.env = vec![
                ("CODEX_EXECUTABLE".into(), env!("CARGO_BIN_EXE_fake_codex").into()),
                ("FAKE_CODEX_LOG".into(), log.display().to_string()),
            ];
            (f, log)
        } else {
            let (mut f, log) = claude_fixture(Some("work"));
            f.cfg.harness = harness.clone();
            (f, log)
        };
        f.store.insert_agent(&axel_store::NewAgent {
            pubkey: f.cfg.agent_pubkey.clone(),
            name: "atlas".into(),
            harness,
            ..Default::default()
        }).unwrap();
        let host = spawn_host(&f);
        let sock = &f.cfg.socket_path;
        running_turn(sock, 1);
        // Running is published before the adapter starts the native turn.
        if is_codex {
            wait_for_codex_turn_id(&f);
        } else {
            wait_for_claude_work(&f, 1);
        }
        let (name, command) = if is_codex {
            ("review", "@Atlas /review focus on parsing")
        } else {
            ("compact", "@Atlas /compact keep the conclusion")
        };
        wait_until("slash command catalog", Duration::from_secs(5), || {
            matches!(socket::send(sock, &Command::Commands), Ok(Reply::Commands { commands })
                if commands.iter().any(|entry| entry.name == name && entry.hint.is_some()))
        });
        let prompt = |text: &str, attachments| Command::Prompt { text: text.into(), attachments, steer: false, from: None, skills: vec![] };
        if is_codex {
            assert!(matches!(socket::send(sock, &prompt(command, vec!["notes.txt".into()])),
                Ok(Reply::Error { message }) if message.contains("attachments")));
        }
        let Reply::Queued { item_id } = socket::send(sock, &prompt(command, vec![])).unwrap() else {
            panic!("command must wait for its own turn");
        };
        assert!(matches!(socket::send(sock, &Command::Steer { item_id }), Ok(Reply::Error { .. })));
        send_ok(sock, Command::Note {
            text: "Unseen context for the next ordinary prompt. /check-notes $check-notes. echo $HOME; $(pwd); $5".into(),
            from: socket::Sender::new("PKnova", "nova"),
        });
        if is_codex {
            send_ok(sock, Command::Cancel);
        } else {
            assert!(matches!(socket::send(sock, &prompt("fold", vec![])), Ok(Reply::Steering { .. })));
        }
        wait_until("command turn finished", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 2);
        assert!(user_texts(&f).iter().any(|(text, _)| text == command));
        let log = std::fs::read_to_string(&f.cfg.log_path).unwrap();
        let wire_body = if is_codex { "/review focus on parsing" } else { "/compact keep the conclusion" };
        assert!(log.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok()).any(|frame| {
            frame["dir"] == "out" && frame["frame"]["method"] == "session/prompt"
                && frame["frame"]["params"]["prompt"][0]["text"] == wire_body
        }), "{log}");
        assert!(!log.contains("Unseen context for the next ordinary prompt."), "{log}");
        if is_codex {
            let adapter_log = std::fs::read_to_string(&adapter_log).unwrap();
            assert!(adapter_log.contains(r#""method":"review/start""#), "{adapter_log}");
            assert!(adapter_log.contains(r#""instructions":"focus on parsing""#), "{adapter_log}");
        } else {
            let adapter_log = std::fs::read_to_string(&adapter_log).unwrap();
            assert!(adapter_log.contains(r#""text":"/compact keep the conclusion""#), "{adapter_log}");
        }
        send_ok(sock, prompt("continue normally", vec![]));
        wait_until("ordinary turn finished", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 3);
        assert!(std::fs::read_to_string(&f.cfg.log_path).unwrap().contains("Unseen context for the next ordinary prompt."));
        if is_codex {
            let log = std::fs::read_to_string(&adapter_log).unwrap();
            let turn = log.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .rfind(|request| request["method"] == "turn/start").unwrap();
            assert!(turn["params"]["input"][0]["text"].as_str().unwrap().contains("/check-notes &#36;check-notes. echo $HOME; $(pwd); $5"));
            assert_eq!(turn["params"]["input"].as_array().unwrap().len(), 1);
        }
        send_ok(sock, Command::Stop);
        host.join().unwrap().unwrap();
    }
}

#[test]
fn codex_queue_edits_and_steering_keep_the_selected_skill_path() {
    const CHILD: &str = "AXEL_TEST_CODEX_SKILL_QUEUE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "codex_queue_edits_and_steering_keep_the_selected_skill_path", "--nocapture"])
            .env(CHILD, "1")
            .env("AXEL_ACP_CODEX", env!("CARGO_BIN_EXE_codex_acp"))
            .output().unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let mut f = fixture(RuntimeMode::Autopilot, Harness::Codex, Some("sleep-ready"));
    let log = f._dir.path().join("codex.jsonl");
    f.cfg.env = vec![
        ("CODEX_EXECUTABLE".into(), env!("CARGO_BIN_EXE_fake_codex").into()),
        ("FAKE_CODEX_LOG".into(), log.display().to_string()),
    ];
    let host = spawn_host(&f);
    let sock = &f.cfg.socket_path;
    running_turn(sock, 1);
    wait_for_codex_turn_id(&f);
    let project_skill = socket::SkillRef {
        name: "format-notes".into(),
        path: "/project/format-notes/SKILL.md".into(),
    };
    let Reply::Steering { item_id } = socket::send(sock, &Command::Prompt {
        text: "queue $format-notes".into(), attachments: vec![], steer: false, from: None,
        skills: vec![project_skill.clone()],
    }).unwrap() else { panic!("expected steering") };
    wait_until("prompt falls back to queue", Duration::from_secs(5), || {
        matches!(socket::send(sock, &Command::Status), Ok(Reply::Status { queued: 1, .. }))
            && item_of(&f, &item_id).is_some_and(|it| it.content.get("steering").is_none())
    });
    let wire = || {
        std::fs::read_to_string(&log).unwrap().lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|frame| frame["method"] == "turn/steer")
            .collect::<Vec<_>>()
    };
    assert_eq!(wire()[0]["params"]["input"][1]["path"], "/project/format-notes/SKILL.md");

    std::fs::write(f.cfg.cwd.join(".fake-codex-skills-changed"), "").unwrap();
    wait_until("disabled skill leaves catalog", Duration::from_secs(5), || {
        matches!(socket::send(sock, &Command::Commands), Ok(Reply::Commands { commands })
            if commands.iter().filter(|c| c.name == "format-notes").count() == 1)
    });
    send_ok(sock, Command::Edit { item_id: item_id.clone(), text: "Use $format-notes here.".into(), skills: vec![] });
    assert_eq!(item_of(&f, &item_id).unwrap().content["skills"], serde_json::json!([project_skill]));
    assert!(matches!(socket::send(sock, &Command::Steer { item_id: item_id.clone() }), Ok(Reply::Steering { .. })));
    wait_until("steered edit is read", Duration::from_secs(5), || {
        item_of(&f, &item_id).is_some_and(|it| it.status == Some(ItemStatus::Completed))
    });
    assert_eq!(wire()[1]["params"]["input"], serde_json::json!([
        { "type": "text", "text": "Use /format-notes here.", "text_elements": [] }
    ]));
    send_ok(sock, Command::Cancel);
    send_ok(sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn a_permission_stays_answerable_when_its_status_cannot_be_recorded() {
    // The host can write the pending item, but not the session's status (as
    // when a newer axel migrated the database under it). The agent must
    // still wait for the owner's answer, and get it.
    let f = fixture(RuntimeMode::Supervised, fake_harness(), Some("hello"));
    f.store
        .connection()
        .execute_batch(
            "CREATE TRIGGER no_status_insert BEFORE INSERT ON status BEGIN SELECT RAISE(ABORT, 'status unavailable'); END;
             CREATE TRIGGER no_status_update BEFORE UPDATE ON status BEGIN SELECT RAISE(ABORT, 'status unavailable'); END;",
        )
        .unwrap();
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("pending permission", Duration::from_secs(20), || !f.store.pending_items(Some(&f.thread_id)).unwrap().is_empty());
    let perm = f.store.pending_items(Some(&f.thread_id)).unwrap().remove(0);
    assert!(f.pane.text().contains("status unavailable"), "{}", f.pane.text());
    send_ok(&sock, Command::Answer { item_id: perm.id.clone(), option_id: "allow".into() });
    wait_until("turn 1 recorded", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    assert_eq!(f.store.turns(&f.thread_id).unwrap()[0].summary.stop_reason, "end_turn");
    assert_eq!(item_of(&f, &perm.id).unwrap().status, Some(ItemStatus::Allowed));
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn a_host_refuses_new_turns_once_a_newer_axel_upgraded_the_database() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("go"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("turn 1 recorded", Duration::from_secs(20), || f.store.turns(&f.thread_id).unwrap().len() == 1);
    f.store.connection().pragma_update(None, "user_version", axel_store::SCHEMA_VERSION + 1).unwrap();
    let reply = socket::send(&sock, &Command::Prompt { text: "again".into(), attachments: vec![], steer: false, from: None, skills: vec![] }).unwrap();
    let Reply::Error { message } = reply else { panic!("expected an error, got {reply:?}") };
    assert!(message.contains(&format!("axel session restart {}", f.session_id)), "{message}");
    assert_eq!(f.store.turns(&f.thread_id).unwrap().len(), 1, "no second turn started");
    f.store.connection().pragma_update(None, "user_version", axel_store::SCHEMA_VERSION).unwrap();
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn a_host_older_than_the_database_stops_writing_mid_turn_and_says_so_once() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("sleep-then-spend"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("running", Duration::from_secs(10), || {
        matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { state: SessionState::Running, turn: 1, .. }))
    });
    assert_eq!(f.store.get_session(&f.session_id).unwrap().unwrap().host_schema, Some(axel_store::SCHEMA_VERSION), "recorded with the socket");
    let Reply::Queued { item_id: queued } =
        socket::send(&sock, &Command::Prompt { text: "hello later".into(), attachments: vec![], steer: false, from: None, skills: vec![] }).unwrap()
    else {
        panic!("expected queued")
    };
    // A newer axel migrates the database mid-turn; the turn then reports
    // limits and usage, ends, and would start the queued prompt.
    f.store.connection().pragma_update(None, "user_version", axel_store::SCHEMA_VERSION + 1).unwrap();
    send_ok(&sock, Command::Cancel);
    wait_until("the turn to end", Duration::from_secs(20), || {
        matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { state: SessionState::Running | SessionState::Idle, queued: 1, .. }))
            && f.pane.text().contains("axel session restart")
            && f.pane.text().contains("cancelled")
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(f.store.plan_limits().unwrap().is_empty(), "no limits written with stale SQL");
    assert!(f.store.usage(&f.session_id).unwrap().is_none_or(|u| u.cost_usd_est == 0.0), "no usage written");
    assert!(f.store.turns(&f.thread_id).unwrap().is_empty(), "no turn recorded");
    // The queued prompt didn't start; it waits, pending on the thread, for the restarted host.
    assert!(matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { turn: 1, queued: 1, .. })));
    assert!(f.store.items(&f.session_id, 0, 100).unwrap().iter().any(|i| i.id == queued), "still pending");
    let pane = f.pane.text();
    assert_eq!(pane.matches("axel session restart").count(), 1, "said once:\n{pane}");
    assert!(!pane.contains("store:"), "no stream of failed writes:\n{pane}");
    let reports: Vec<&str> = pane.split("\x1b]7501;").skip(1).map(|r| r.split("\x1b\\").next().unwrap()).collect();
    // The turn ending (done, idle) doesn't hide it: the record stays the
    // restart notice while the host is up.
    let last = reports.last().expect("program status reports");
    assert!(last.starts_with("state=error") && !last.contains(":kind="), "the terminal keeps hearing it: {reports:?}");
    let first_error = reports.iter().position(|r| r.starts_with("state=error")).unwrap();
    assert!(reports[first_error..].iter().all(|r| r.starts_with("state=error")), "{reports:?}");
    // A prompt or a send-now is refused the same way, and the queue keeps it.
    let Reply::Error { message } =
        socket::send(&sock, &Command::Steer { item_id: queued.clone() }).unwrap()
    else {
        panic!("a stale host takes no prompt")
    };
    assert!(message.contains("axel session restart"), "{message}");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn a_queued_prompt_whose_admission_fails_stays_queued_and_unsent() {
    let f = fixture(RuntimeMode::Autopilot, fake_harness(), Some("sleep"));
    let host = spawn_host(&f);
    let sock = f.cfg.socket_path.clone();
    wait_until("running", Duration::from_secs(10), || {
        matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { state: SessionState::Running, turn: 1, .. }))
    });
    let Reply::Queued { item_id: queued } =
        socket::send(&sock, &Command::Prompt { text: "hello later".into(), attachments: vec![], steer: false, from: None, skills: vec![] }).unwrap()
    else {
        panic!("expected queued")
    };
    // An ordinary store failure (not a newer schema) as the turn ends and
    // the queued prompt would start.
    f.store
        .connection()
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_admission BEFORE DELETE ON conversation_items WHEN OLD.id = '{queued}'
             BEGIN SELECT RAISE(ABORT, 'write rejected'); END;"
        ))
        .unwrap();
    send_ok(&sock, Command::Cancel);
    wait_until("the turn to end", Duration::from_secs(20), || f.pane.text().contains("write rejected"));
    let prompts = || std::fs::read_to_string(&f.cfg.log_path).unwrap_or_default().matches(r#""method":"session/prompt""#).count();
    std::thread::sleep(Duration::from_millis(300));
    assert!(matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { turn: 1, queued: 1, .. })), "still queued, no new turn");
    assert_eq!(prompts(), 1, "only the first turn's prompt reached the agent");
    let it = f.store.item(&queued).unwrap().expect("the pending item is kept");
    assert_eq!(it.status, Some(ItemStatus::Pending));
    assert_eq!(f.store.items(&f.session_id, 0, 100).unwrap().iter().filter(|i| i.content["text"] == "hello later").count(), 1, "no second copy");

    // Once the store takes it, the next event starts it.
    f.store.connection().execute_batch("DROP TRIGGER refuse_admission;").unwrap();
    wait_until("the queued turn", Duration::from_secs(20), || {
        matches!(socket::send(&sock, &Command::Status), Ok(Reply::Status { turn: 2, queued: 0, .. }))
    });
    assert!(f.store.item(&queued).unwrap().is_none(), "replaced by the turn's message");
    send_ok(&sock, Command::Stop);
    host.join().unwrap().unwrap();
}

#[test]
fn supervised_host_finishes_one_turn_without_a_stop_command() {
    let mut fixture = fixture(RuntimeMode::Autopilot, fake_harness(), Some("hello"));
    fixture.cfg.single_turn = true;
    fixture.cfg.session_timeout = Some(Duration::from_secs(10));
    let host = spawn_host(&fixture);
    wait_until("single-turn host exits", Duration::from_secs(15), || host.is_finished());
    host.join().unwrap().unwrap();
    assert_eq!(fixture.store.turns(&fixture.thread_id).unwrap().len(), 1);
    assert!(!fixture.cfg.socket_path.exists());
}

#[test]
fn supervised_host_deadline_does_not_need_the_controller() {
    let mut fixture = fixture(RuntimeMode::Autopilot, fake_harness(), None);
    fixture.cfg.single_turn = true;
    fixture.cfg.session_timeout = Some(Duration::from_millis(100));
    let host = spawn_host(&fixture);
    wait_until("independent deadline", Duration::from_secs(10), || host.is_finished());
    host.join().unwrap().unwrap();
    assert!(!fixture.cfg.socket_path.exists());
    assert!(fixture.pane.text().contains("session deadline reached"));
}

#[test]
fn codex_question_blocks_autopilot_and_emits_osc_until_the_owner_answers() {
    let harness = Harness::Custom(env!("CARGO_BIN_EXE_codex_acp").into());
    let mut f = fixture(RuntimeMode::Autopilot, harness, None);
    f.cfg.env.push(("CODEX_EXECUTABLE".into(), env!("CARGO_BIN_EXE_fake_codex").into()));
    let host = spawn_host(&f);
    wait_until("codex idle", Duration::from_secs(10), || {
        f.store.get_session(&f.session_id).unwrap().unwrap().state == SessionState::Idle
    });
    send_ok(&f.cfg.socket_path, Command::Prompt { text: "ask".into(), attachments: vec![], steer: false, from: None, skills: vec![] });
    let question = || f.store.items(&f.session_id, 0, 100).unwrap().into_iter().find(|item| item.kind == ItemKind::Question);
    wait_until("codex question and OSC", Duration::from_secs(10), || {
        question().is_some_and(|item| item.status == Some(ItemStatus::Pending))
            && f.pane.text().contains("state=blocked:kind=question")
    });
    let item = question().unwrap();
    assert_eq!(item.content["title"], "Swarm: How did you launch it?");
    assert_eq!(f.store.get_session(&f.session_id).unwrap().unwrap().state, SessionState::Blocked);
    send_ok(&f.cfg.socket_path, Command::Answer { item_id: item.id, option_id: "answer:0".into() });
    // The turn row is saved before the final OSC record, so it is not a completion barrier.
    wait_until("codex done OSC", Duration::from_secs(10), || f.pane.text().contains("state=done"));
    assert_eq!(question().unwrap().status, Some(ItemStatus::Answered));
    assert!(f.pane.text().contains("Plain language"));
    let text = f.pane.text();
    let after = text.split("state=blocked:kind=question").last().unwrap();
    assert!(after.contains("state=working") && after.contains("state=done"));
    send_ok(&f.cfg.socket_path, Command::Stop);
    host.join().unwrap().unwrap();
}
