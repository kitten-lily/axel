//! `axel rex activity`: threads in Rex Rune's Activity list, with or without
//! a tab open (issue #21).
//!
//! One publisher per Axel state and local Rex server. It reads the store
//! every couple of seconds and puts a lease for each thread whose agents
//! work, wait for you or failed, or that finished in the last ten minutes,
//! to every Rex Rune that offers `client.activity.put`
//! (kitten-lily/rex-rune `docs/activity-providers.md`). A click comes back
//! as `client.activity.activate`; the publisher answers with the tab to show,
//! found or opened as `axel thread focus` does it.
//!
//! The connection that owns the entries only puts, withdraws and replies.
//! Clicks run on worker threads, and the composer lookup that finds each
//! thread's conversation pane runs on its own connection, so a slow Rex Rune
//! or composer can't hold up the leases or the answer to a click.
//!
//! Session hosts and the dashboard start it ([`ensure_running`]); it exits
//! after five minutes with nothing to publish.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use axel_i18n::t;
use axel_rex::control::{ActionSpec, ClientInfo, Control, Event, Incoming, PerformRequest};
use axel_rex::osc::State;
use axel_tui::ThreadActivity;
use serde_json::{Value, json};

use super::activate::{self, Located, RexViews};

/// The publisher's Rex client label. It shares composers' `axel:` prefix, so
/// composer lookups leave it out ([`activate::is_composer_label`]).
pub const LABEL: &str = "axel:activity";
/// Axel's name for itself in Rex Rune's Activity.
pub const PROVIDER: &str = "axel";
/// How long a finished thread stays listed, in seconds.
pub const DONE_FOR: i64 = 600;
/// Rex Rune holds at most this many entries per host.
pub const ENTRIES_MAX: usize = 64;
/// Each entry's lease; it is renewed every [`REFRESH`], well inside it.
pub const TTL_S: u64 = 180;
/// How often the store is read and what changed is put.
const TICK: Duration = Duration::from_secs(2);
/// How often every entry is put again, and Rex Runes are found again.
const REFRESH: Duration = Duration::from_secs(60);
/// How often composers are asked which conversation pane they serve.
const LOOKUP_EVERY: Duration = Duration::from_secs(5);
/// With nothing to publish this long, the publisher exits.
const IDLE_EXIT: Duration = Duration::from_secs(300);
/// How long one put or withdraw may take before the Rex Rune is skipped
/// until the next tick.
const PERFORM_TIMEOUT_MS: u64 = 2_000;
/// How long the publisher waits for Rex to answer one request: a perform's
/// timeout, and room for Rex to say so.
const REQUEST_WAIT: Duration = Duration::from_millis(PERFORM_TIMEOUT_MS + 3_000);
/// How long one wait for an event lasts before the loop goes round.
const EVENT_WAIT: Duration = Duration::from_millis(200);
/// Reconnects, as the composer's link does them.
const RECONNECT_WAIT_MAX: Duration = Duration::from_secs(30);
const STABLE_AFTER: Duration = Duration::from_secs(60);
const RECONNECTS_MAX: u32 = 20;
/// The action Rex Rune sends a click as.
const ACTIVATE: &str = "client.activity.activate";
/// Rex Rune's limits: a title keeps 80 characters, a detail 200.
const TITLE_CHARS_MAX: usize = 80;
const DETAIL_CHARS_MAX: usize = 200;

/// One thread's row in Activity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The thread id.
    pub id: String,
    pub title: String,
    pub state: State,
    pub detail: Option<String>,
    /// The thread's conversation pane: while it lists its own row, this one
    /// is hidden.
    pub block_id: Option<String>,
}

impl Entry {
    fn put_args(&self) -> Value {
        // Rex Rune needs a title; an untitled thread goes by its id.
        let title = Some(one_line(&self.title, TITLE_CHARS_MAX)).filter(|t| !t.is_empty()).unwrap_or_else(|| one_line(&self.id, 12));
        let mut args = json!({
            "provider": PROVIDER, "id": self.id, "title": title,
            "state": self.state.as_str(), "activatable": true, "ttl_s": TTL_S,
        });
        if let Some(detail) = self.detail.as_deref().map(|d| one_line(d, DETAIL_CHARS_MAX)).filter(|d| !d.is_empty()) {
            args["detail"] = json!(detail);
        }
        if let Some(block) = &self.block_id {
            args["block_id"] = json!(block);
        }
        args
    }
}

/// `text` on one line without control characters, at most `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

/// Rex Rune takes an id of 1–128 printable ASCII characters, no spaces.
fn is_entry_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

/// Whether a thread shows, and as what. Working, blocked and failed threads
/// show. A done thread shows for [`DONE_FOR`] after `done_at`, the time of its
/// newest `done` status, which the store keeps whether or not its sessions
/// ended: renewing or restarting the publisher can't make it new again. A
/// thread with live sessions shows done only when that is its state now.
pub fn qualify(activity: &ThreadActivity, has_live_sessions: bool, done_at: Option<i64>, now: i64) -> Option<State> {
    match activity.state {
        State::Working | State::Blocked | State::Error => Some(activity.state),
        State::Done | State::Idle | State::Clear => {
            let finished = activity.state == State::Done || !has_live_sessions;
            (finished && done_at.is_some_and(|at| now - at < DONE_FOR)).then_some(State::Done)
        }
    }
}

/// The entries a host can hold: the most urgent first (blocked, error,
/// working, done), then by thread id, so the same threads win each time.
pub fn select(mut entries: Vec<Entry>) -> Vec<Entry> {
    let rank = |s: State| match s {
        State::Blocked => 0,
        State::Error => 1,
        State::Working => 2,
        State::Done => 3,
        _ => 4,
    };
    entries.sort_by(|a, b| (rank(a.state), &a.id).cmp(&(rank(b.state), &b.id)));
    entries.truncate(ENTRIES_MAX);
    entries
}

/// Why a put or withdraw didn't take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PerformError {
    /// The Rex Rune is gone for good.
    NotFound,
    /// Activity from programs is off for this host.
    Refused,
    /// Anything else, a timeout included: try again next tick.
    Other(String),
}

impl PerformError {
    /// From Rex's `{code}: {message}`.
    fn of(error: &axel_rex::Error) -> PerformError {
        let text = error.to_string();
        let code = |c: &str| text.contains(&format!("{c}:"));
        if code("not_found") {
            PerformError::NotFound
        } else if code("refused") {
            PerformError::Refused
        } else {
            PerformError::Other(text)
        }
    }
}

/// The publisher's own Rex client, as [`Publisher`] uses it.
pub trait Transport {
    /// The id Rex gave this client.
    fn client_id(&self) -> Option<String>;
    /// The Rex Rune clients that offer `client.activity.put`.
    fn runes(&mut self) -> Result<Vec<String>>;
    /// `client.perform` of `action` on `rune`.
    fn perform(&mut self, rune: &str, action: &str, args: Value) -> Result<(), PerformError>;
}

/// What one Rex Rune holds of ours: only puts it acknowledged.
#[derive(Clone, Debug, Default)]
struct Rune {
    held: BTreeMap<String, Entry>,
    /// Entries a refresh renews and this Rex Rune hasn't acknowledged since:
    /// put again each tick until it does, changed or not.
    renew: BTreeSet<String>,
    /// Activity from programs is off there; tried again at the next refresh.
    refused: bool,
}

/// What each Rex Rune holds, and how to bring it to what should show.
#[derive(Debug, Default)]
pub struct Publisher {
    client_id: Option<String>,
    runes: BTreeMap<String, Rune>,
}

impl Publisher {
    /// Bring every Rex Rune to `wanted`: withdraw what shouldn't show (first,
    /// so a displaced row makes room), then put what changed. A failed put
    /// isn't recorded, so the next tick tries it again. On `refresh`, find
    /// Rex Runes again and put everything to each, renewing the leases.
    pub fn tick(&mut self, t: &mut dyn Transport, wanted: &[Entry], mut refresh: bool) {
        let client_id = t.client_id();
        if client_id != self.client_id {
            // A new identity: Rex Rune holds nothing of it yet. The old one's
            // entries stay until their lease ends.
            self.runes.clear();
            self.client_id = client_id;
            refresh = true;
        }
        if refresh {
            // Keep what we had if the list can't be read; the next refresh looks again.
            if let Ok(found) = t.runes() {
                self.runes.retain(|id, _| found.contains(id));
                for id in found {
                    self.runes.entry(id).or_default();
                }
            }
        }
        let ids: Vec<String> = self.runes.keys().cloned().collect();
        for id in ids {
            let rune = self.runes.get_mut(&id).expect("a listed rune");
            if refresh {
                rune.refused = false;
                rune.renew = wanted.iter().map(|e| e.id.clone()).collect();
            }
            if rune.refused {
                continue;
            }
            if let Err(PerformError::NotFound) = sync(t, &id, rune, wanted) {
                self.runes.remove(&id);
            }
        }
    }

    /// Withdraw everything of ours from every Rex Rune: a clean exit.
    pub fn withdraw_all(&mut self, t: &mut dyn Transport) {
        for id in self.runes.keys() {
            // Best effort: what isn't withdrawn ends with its lease.
            let _ = t.perform(id, "client.activity.withdraw", json!({ "provider": PROVIDER }));
        }
        self.runes.clear();
    }

    /// Every Rex Rune the publisher puts to, and the ids each holds.
    #[cfg(test)]
    fn held(&self) -> Vec<(String, Vec<String>)> {
        self.runes.iter().map(|(id, r)| (id.clone(), r.held.keys().cloned().collect())).collect()
    }
}

/// One Rex Rune brought to `wanted`. Stops at the first failure: a slow one
/// costs one timeout a tick, not one per entry. What it didn't get to stays
/// changed or due for renewal, so the next tick carries on.
fn sync(t: &mut dyn Transport, id: &str, rune: &mut Rune, wanted: &[Entry]) -> Result<(), PerformError> {
    rune.renew.retain(|due| wanted.iter().any(|e| &e.id == due));
    let gone: Vec<String> = rune.held.keys().filter(|held| !wanted.iter().any(|e| &e.id == *held)).cloned().collect();
    for entry_id in gone {
        outcome(rune, t.perform(id, "client.activity.withdraw", json!({ "provider": PROVIDER, "id": entry_id })))?;
        rune.held.remove(&entry_id);
    }
    for entry in wanted {
        if !rune.renew.contains(&entry.id) && rune.held.get(&entry.id) == Some(entry) {
            continue;
        }
        outcome(rune, t.perform(id, "client.activity.put", entry.put_args()))?;
        rune.held.insert(entry.id.clone(), entry.clone());
        rune.renew.remove(&entry.id);
    }
    Ok(())
}

fn outcome(rune: &mut Rune, result: Result<(), PerformError>) -> Result<(), PerformError> {
    if let Err(PerformError::Refused) = &result {
        // Turning the switch off dropped this host's entries.
        rune.held.clear();
        rune.renew.clear();
        rune.refused = true;
    }
    result
}

/// What should show now: every qualifying thread, its conversation pane
/// from `blocks`, the first [`ENTRIES_MAX`] by urgency.
fn wanted(store: &axel_store::Store, owner_pk: &str, panes: &HashMap<String, Pane>, now: i64) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for id in store.activity_candidates(now - DONE_FOR)? {
        if !is_entry_id(&id) {
            continue;
        }
        let block_id = match panes.get(&id) {
            // An old view's own row stands for the thread while it is open.
            Some(Pane::Legacy) => continue,
            Some(Pane::Stream(block)) => Some(block.clone()),
            None => None,
        };
        let data = axel_tui::load_thread_data(store, owner_pk, &id)?;
        let activity = axel_tui::thread_activity(&axel_tui::agent_records(&data));
        let done_at = store.thread_done_at(&id)?;
        if let Some(state) = qualify(&activity, !data.live_sessions.is_empty(), done_at, now) {
            entries.push(Entry { block_id, id, title: data.title, state, detail: activity.detail });
        }
    }
    Ok(select(entries))
}

/// The publisher's connection, message by message: requests go out without
/// waiting, and their answers come back between events.
pub trait Wire {
    fn client_id(&self) -> Option<String>;
    fn send_request(&mut self, method: &str, payload: Value) -> Result<String, axel_rex::Error>;
    fn next_message(&mut self, wait: Duration) -> Result<Option<Incoming>, axel_rex::Error>;
    /// Stop awaiting a request's answer.
    fn abandon(&mut self, id: &str);
}

impl Wire for Control {
    fn client_id(&self) -> Option<String> {
        Control::client_id(self).map(String::from)
    }
    fn send_request(&mut self, method: &str, payload: Value) -> Result<String, axel_rex::Error> {
        Control::send_request(self, method, payload)
    }
    fn next_message(&mut self, wait: Duration) -> Result<Option<Incoming>, axel_rex::Error> {
        Control::next_message(self, wait)
    }
    fn abandon(&mut self, id: &str) {
        Control::abandon(self, id);
    }
}

/// Answers a click with the tab to show: (Rex Rune's session, thread).
type Activator = Arc<dyn Fn(Option<String>, String) -> Value + Send + Sync>;

/// Clicks, taken as they arrive whatever else the connection waits on: each
/// runs on a worker thread, and its answer goes out as soon as it is ready.
struct Clicks {
    /// The threads shown now: clicks on anything else are answered `null`.
    shown: Vec<String>,
    /// Conversation panes that closed, for the main loop.
    closed: Vec<String>,
    answers_out: mpsc::Sender<(String, Value)>,
    answers_in: mpsc::Receiver<(String, Value)>,
    activate: Activator,
}

impl Clicks {
    fn new(activate: Activator) -> Clicks {
        let (answers_out, answers_in) = mpsc::channel();
        Clicks { shown: Vec::new(), closed: Vec::new(), answers_out, answers_in, activate }
    }

    /// Act on one event: start a click's worker, or note a closed block.
    fn on_event(&mut self, wire: &mut dyn Wire, event: Event) -> Result<(), axel_rex::Error> {
        match event {
            Event::PerformRequested(request) => match click_target(&request, &self.shown) {
                Some(thread_id) => {
                    let (activate, answers) = (self.activate.clone(), self.answers_out.clone());
                    std::thread::spawn(move || {
                        let result = activate(request.session_id, thread_id);
                        // The loop has gone only when the process is exiting.
                        let _ = answers.send((request.call_id, result));
                    });
                }
                // Gone or never ours: nothing to show, and the next tick
                // withdraws it if it is still held.
                None => reply(wire, &request.call_id, Value::Null)?,
            },
            Event::BlockClosed { block_id, .. } => self.closed.push(block_id),
            Event::Other(_) => {}
        }
        Ok(())
    }

    /// Send the answers that are ready.
    fn answer_ready(&mut self, wire: &mut dyn Wire) -> Result<(), axel_rex::Error> {
        while let Ok((call_id, result)) = self.answers_in.try_recv() {
            reply(wire, &call_id, result)?;
        }
        Ok(())
    }
}

/// Answer a click. Rex's acknowledgement isn't waited for, so nothing stays
/// awaited for it.
fn reply(wire: &mut dyn Wire, call_id: &str, result: Value) -> Result<(), axel_rex::Error> {
    let id = wire.send_request("client.reply", json!({ "call_id": call_id, "result": result }))?;
    wire.abandon(&id);
    Ok(())
}

/// [`Transport`] over the publisher's connection. While a request waits for
/// its answer, clicks that arrive start at once and ready answers go out, so
/// a slow Rex Rune never holds a click up.
struct WireTransport<'a> {
    wire: &'a mut dyn Wire,
    clicks: &'a mut Clicks,
    /// How long a request may wait for its answer.
    wait: Duration,
}

impl WireTransport<'_> {
    fn request(&mut self, method: &str, payload: Value) -> Result<Value, axel_rex::Error> {
        let id = self.wire.send_request(method, payload)?;
        let answer = self.await_answer(&id);
        if answer.is_err() {
            // Given up on, or the connection failed: a late answer is dropped.
            // (One answered with an error is no longer awaited anyway.)
            self.wire.abandon(&id);
        }
        answer
    }

    fn await_answer(&mut self, id: &str) -> Result<Value, axel_rex::Error> {
        let deadline = Instant::now() + self.wait;
        loop {
            self.clicks.answer_ready(self.wire)?;
            match self.wire.next_message(EVENT_WAIT.min(self.wait))? {
                Some(Incoming::Response { id: answered, outcome }) if answered == id => return outcome,
                Some(Incoming::Event(event)) => self.clicks.on_event(self.wire, event)?,
                Some(Incoming::Response { .. }) | None => {}
            }
            if Instant::now() >= deadline {
                return Err(axel_rex::Error::Timeout);
            }
        }
    }
}

impl Transport for WireTransport<'_> {
    fn client_id(&self) -> Option<String> {
        self.wire.client_id()
    }

    fn runes(&mut self) -> Result<Vec<String>> {
        let me = self.client_id();
        let listed = self.request("client.list", json!({}))?;
        let mut found = Vec::new();
        for client in listed.get("clients").and_then(Value::as_array).into_iter().flatten() {
            let Some(id) = client.get("client_id").and_then(Value::as_str) else { continue };
            if Some(id) == me.as_deref() {
                continue;
            }
            // One that can't be inspected now is looked at next refresh.
            let Ok(inspect) = self.request("client.inspect", json!({ "client_id": id })) else { continue };
            let actions = inspect.get("actions").and_then(Value::as_array).into_iter().flatten();
            if actions.into_iter().any(|a| a.get("name").and_then(Value::as_str) == Some("client.activity.put")) {
                found.push(id.to_string());
            }
        }
        Ok(found)
    }

    fn perform(&mut self, rune: &str, action: &str, args: Value) -> Result<(), PerformError> {
        let payload = json!({ "client_id": rune, "action": action, "args": args, "timeout_ms": PERFORM_TIMEOUT_MS });
        self.request("client.perform", payload).map(drop).map_err(|e| PerformError::of(&e))
    }
}

/// The schema Rex checks a click's arguments against.
fn activate_spec() -> ActionSpec {
    ActionSpec {
        name: ACTIVATE,
        title: t!("Axel: Open a thread from Activity").to_string(),
        description: t!("Show the thread's tab, opening one when none is open.").to_string(),
        args: Some(json!({
            "type": "object",
            "properties": { "provider": { "type": "string" }, "id": { "type": "string" } },
            "required": ["provider", "id"],
            "additionalProperties": false,
        })),
    }
}

/// The answer to a click, from where [`activate::locate`] found the view.
fn target(session_id: &str, located: &Located, rex: &axel_rex::Rex) -> Value {
    let (window, block) = match located {
        Located::View { described, .. } => {
            // An older composer doesn't say its tab: find it from its block.
            let window = described.window_id.clone().or_else(|| {
                described.block_id.as_deref().and_then(|b| super::ui::window_of_block(rex, b).ok().flatten())
            });
            (window, described.block_id.clone())
        }
        Located::Pending { window_id } | Located::Opened { window_id } => (Some(window_id.clone()), None),
    };
    let Some(window) = window else { return Value::Null };
    let mut target = json!({ "session_id": session_id, "window_id": window });
    if let Some(block) = block {
        target["block_id"] = json!(block);
    }
    json!({ "target": target })
}

/// Answer a click: show the thread's view in the session Rex Rune shows,
/// opening a tab when it has none. The window comes back as soon as it
/// exists; the lock and its record keep later clicks on that tab.
fn activation(server: Option<String>, session: Option<String>, thread_id: String) -> Value {
    let Some(session) = session else { return Value::Null };
    let rex = axel_rex::Rex::new(axel_rex::RexEnv { server, session: session.clone(), block: String::new() });
    match activate::locate(&RexViews { rex: &rex }, &activate::lock_dir(), &thread_id, Duration::ZERO) {
        Ok(located) => target(&session, &located, &rex),
        Err(error) => {
            eprintln!("axel rex activity: opening {thread_id}: {error:#}");
            Value::Null
        }
    }
}

/// What the open views of a thread say about its conversation pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pane {
    /// A view's conversation pane, verified in its tab: the entry names it,
    /// and hides while it lists its own row.
    Stream(String),
    /// Only views from an Axel too old to name their pane: one may well list
    /// its own row, so the entry is withdrawn while they are open, and put
    /// again once they close.
    Legacy,
}

/// Each thread's conversation pane, from the composers attached anywhere on
/// the server. A known pane wins over a legacy view; of several, the first
/// by (window, client): an entry takes one block, so the other views' pane
/// rows list beside it. A current view with no pane in its tab (closed, or
/// a web pane, which writes no OSC 7501) hides nothing.
fn conversation_panes(described: Vec<(String, Value)>) -> HashMap<String, Pane> {
    let mut views: Vec<(String, String, String, Option<Pane>)> = described
        .into_iter()
        .filter_map(|(client, reply)| {
            let result = reply.get("result")?;
            let text = |key: &str| result.get(key).and_then(Value::as_str).filter(|v| !v.is_empty()).map(String::from);
            // Current composers always send the key, null when there is no pane.
            let pane = match result.get("stream_block_id") {
                None => Some(Pane::Legacy),
                Some(_) => text("stream_block_id").map(Pane::Stream),
            };
            Some((text("thread_id")?, text("window_id").unwrap_or_default(), client, pane))
        })
        .collect();
    views.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    let mut panes: HashMap<String, Pane> = HashMap::new();
    for (thread, _, _, pane) in views {
        match (panes.get(&thread), pane) {
            (Some(Pane::Stream(_)), _) | (_, None) => {}
            (Some(Pane::Legacy), Some(Pane::Legacy)) => {}
            (_, Some(pane)) => {
                panes.insert(thread, pane);
            }
        }
    }
    panes
}

/// Look up every [`LOOKUP_EVERY`] on a connection of its own, sending each
/// result to the publisher.
fn spawn_lookup(server: Option<String>, panes: mpsc::Sender<HashMap<String, Pane>>) {
    std::thread::spawn(move || {
        let info = ClientInfo { label: "axel-activity-lookup".into(), name: "axel".into(), version: env!("CARGO_PKG_VERSION").into() };
        let mut control: Option<Control> = None;
        loop {
            if control.is_none() {
                control = Control::connect(server.as_deref(), &info, None).ok();
            }
            if let Some(c) = control.as_mut() {
                match look_up(c) {
                    Ok(found) => {
                        if panes.send(found).is_err() {
                            return;
                        }
                    }
                    // Connect again next round.
                    Err(_) => control = None,
                }
            }
            std::thread::sleep(LOOKUP_EVERY);
        }
    });
}

fn look_up(control: &mut Control) -> Result<HashMap<String, Pane>, axel_rex::Error> {
    let listed = control.call("client.list", json!({}))?;
    let mut described = Vec::new();
    for client in activate::composer_clients(&listed, None) {
        let payload = json!({ "client_id": client, "action": "axel.describe", "timeout_ms": activate::DESCRIBE_TIMEOUT_MS });
        // A composer that doesn't answer is no view.
        if let Ok(reply) = control.call("client.perform", payload) {
            described.push((client, json!({ "result": reply.get("result").cloned().unwrap_or(reply) })));
        }
    }
    Ok(conversation_panes(described))
}

/// Where one publisher's lock and its wake-up mark live, for the Axel state
/// in use and the Rex server's socket.
fn lock_paths(server: Option<&str>) -> Result<(PathBuf, PathBuf)> {
    let socket = axel_rex::control::socket_path(server)?;
    let db = axel_store::Store::default_path();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [db.as_os_str().as_encoded_bytes(), socket.as_os_str().as_encoded_bytes()] {
        for byte in part.iter().copied().chain([0]) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    let dir = crate::paths::home().join("rex-activity");
    Ok((dir.join(format!("{hash:016x}.lock")), dir.join(format!("{hash:016x}.wanted"))))
}

/// The lock, when no other publisher holds it.
fn try_lock(path: &Path) -> Result<Option<File>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = File::options().create(true).truncate(false).write(true).open(path).with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Start the publisher for `server` (`None`: this account's default Rex
/// server) unless one runs. Best effort: Activity is never worth failing
/// the caller over. Marks `.wanted` first, so a publisher on its way out
/// stays.
pub fn ensure_running(server: Option<&str>) {
    if let Err(error) = start(server) {
        eprintln!("axel: Rex Activity: {error:#}");
    }
}

fn start(server: Option<&str>) -> Result<()> {
    if server.is_some_and(|s| !s.starts_with("unix://")) {
        return Ok(()); // Only this machine's servers.
    }
    let (lock, wanted) = lock_paths(server)?;
    if let Some(dir) = wanted.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&wanted, format!("{}\n", std::process::id()))?;
    if try_lock(&lock)?.is_none() {
        return Ok(()); // Running; the mark keeps it.
    }
    let exe = axel_acp::self_exe()?;
    let log = crate::paths::home().join("logs").join("rex-activity.log");
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let stderr = File::options().create(true).append(true).open(&log)?;
    let mut command = std::process::Command::new(exe);
    command.args(["rex", "activity"]);
    if let Some(server) = server {
        command.args(["--server", server]);
    }
    // Not a pane: no Rex block or session of its own.
    for key in ["REX_BLOCK", "REX_SESSION", "REX_CLIENT"] {
        command.env_remove(key);
    }
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(stderr).spawn()?;
    // Reaped when it exits, so it never lingers as a zombie of the caller.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Why a connection ended.
enum Ended {
    /// Nothing to publish for [`IDLE_EXIT`]: withdrawn, time to go.
    Idle,
    /// The connection failed; reconnect.
    Dropped(anyhow::Error),
}

/// What outlives a connection.
struct Run {
    server: Option<String>,
    owner_pk: String,
    store: axel_store::Store,
    publisher: Publisher,
    panes: HashMap<String, Pane>,
    panes_in: mpsc::Receiver<HashMap<String, Pane>>,
    clicks: Clicks,
    wanted_mark: PathBuf,
    /// When there was last something to publish, or a starter asked for us.
    busy_at: Instant,
    mark_seen: Option<SystemTime>,
}

/// `axel rex activity [--server unix://…]`.
pub fn run(server: Option<String>) -> Result<()> {
    let (lock_path, wanted_mark) = lock_paths(server.as_deref())?;
    let Some(mut lock) = try_lock(&lock_path)? else {
        return Ok(()); // Another publisher has this server.
    };
    let ctx = super::Ctx::open()?;
    let owner_pk = ctx.owner()?.public().to_string();
    let (panes_out, panes_in) = mpsc::channel();
    spawn_lookup(server.clone(), panes_out);
    let clicks = {
        let server = server.clone();
        Clicks::new(Arc::new(move |session, thread| activation(server.clone(), session, thread)))
    };
    let mut run = Run {
        server,
        owner_pk,
        store: ctx.store,
        publisher: Publisher::default(),
        panes: HashMap::new(),
        panes_in,
        clicks,
        mark_seen: modified(&wanted_mark),
        wanted_mark,
        busy_at: Instant::now(),
    };
    let info = ClientInfo { label: LABEL.into(), name: "axel".into(), version: env!("CARGO_PKG_VERSION").into() };
    let mut token: Option<String> = None;
    let mut failures = 0u32;
    while failures < RECONNECTS_MAX {
        let started = Instant::now();
        match serve(&mut run, &info, &mut token) {
            Ended::Idle => {
                let decided = run.mark_seen;
                drop(lock);
                // A starter that came after we last looked finds the lock free,
                // or we see its mark here and carry on.
                let asked = modified(&run.wanted_mark).is_some_and(|m| decided.is_none_or(|d| m > d));
                match asked.then(|| try_lock(&lock_path)).transpose()?.flatten() {
                    Some(again) => {
                        lock = again;
                        run.busy_at = Instant::now();
                        run.mark_seen = modified(&run.wanted_mark);
                        continue;
                    }
                    None => return Ok(()),
                }
            }
            Ended::Dropped(error) => eprintln!("axel rex activity: {error:#}"),
        }
        failures = if started.elapsed() >= STABLE_AFTER { 1 } else { failures + 1 };
        std::thread::sleep(Duration::from_secs(1u64 << failures.min(5)).min(RECONNECT_WAIT_MAX));
    }
    Ok(())
}

/// One connection's life.
fn serve(run: &mut Run, info: &ClientInfo, token: &mut Option<String>) -> Ended {
    match serve_connected(run, info, token) {
        Ok(ended) => ended,
        Err(error) => Ended::Dropped(error),
    }
}

fn serve_connected(run: &mut Run, info: &ClientInfo, token: &mut Option<String>) -> Result<Ended> {
    let mut control = Control::connect(run.server.as_deref(), info, token.as_deref())?;
    *token = control.reconnect_token().map(String::from);
    // Attached, a dropped connection resumes as the same client with its entries.
    control.call("session.attach_all", json!({ "event_scope": "session" }))?;
    control.declare_actions(&[activate_spec()])?;
    let mut wanted_now: Vec<Entry> = Vec::new();
    let mut next_tick = Instant::now();
    let mut next_refresh = Instant::now();
    loop {
        if let Some(Incoming::Event(event)) = control.next_message(EVENT_WAIT)? {
            run.clicks.on_event(&mut control, event)?;
        }
        run.clicks.answer_ready(&mut control)?;
        let before = run.panes.len();
        for block_id in run.clicks.closed.drain(..) {
            run.panes.retain(|_, pane| *pane != Pane::Stream(block_id.clone()));
        }
        if run.panes.len() != before {
            next_tick = Instant::now();
        }
        while let Ok(panes) = run.panes_in.try_recv() {
            run.panes = panes;
        }
        if Instant::now() < next_tick {
            continue;
        }
        next_tick = Instant::now() + TICK;
        let now = chrono::Utc::now().timestamp();
        // A failed read keeps what is published; the next tick reads again.
        if let Ok(found) = wanted(&run.store, &run.owner_pk, &run.panes, now) {
            wanted_now = found;
            run.clicks.shown = wanted_now.iter().map(|e| e.id.clone()).collect();
        }
        let refresh = Instant::now() >= next_refresh;
        if refresh {
            next_refresh = Instant::now() + REFRESH;
        }
        let mut transport = WireTransport { wire: &mut control, clicks: &mut run.clicks, wait: REQUEST_WAIT };
        run.publisher.tick(&mut transport, &wanted_now, refresh);
        let mark = modified(&run.wanted_mark);
        if !wanted_now.is_empty() || mark != run.mark_seen {
            run.busy_at = Instant::now();
            run.mark_seen = mark;
        }
        if run.busy_at.elapsed() >= IDLE_EXIT {
            run.publisher.withdraw_all(&mut transport);
            return Ok(Ended::Idle);
        }
    }
}

/// The thread a click asks for, when it is one this publisher shows now.
fn click_target(request: &PerformRequest, shown: &[String]) -> Option<String> {
    if request.action != ACTIVATE || request.args.get("provider").and_then(Value::as_str) != Some(PROVIDER) {
        return None;
    }
    let id = request.args.get("id").and_then(Value::as_str)?;
    shown.iter().any(|e| e == id).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axel_rex::osc::Kind;

    fn activity(state: State) -> ThreadActivity {
        ThreadActivity { state, kind: None, detail: None }
    }

    fn entry(id: &str, state: State) -> Entry {
        Entry { id: id.into(), title: format!("Thread {id}"), state, detail: None, block_id: None }
    }

    #[test]
    fn working_waiting_and_failed_threads_show_and_idle_ones_dont() {
        for state in [State::Working, State::Blocked, State::Error] {
            assert_eq!(qualify(&activity(state), true, None, 1_000), Some(state));
        }
        assert_eq!(qualify(&activity(State::Idle), true, None, 1_000), None);
        // An idle agent beside an old finish isn't a finished thread.
        assert_eq!(qualify(&activity(State::Idle), true, Some(990), 1_000), None);
    }

    #[test]
    fn a_finished_thread_shows_for_ten_minutes_from_its_done_status() {
        let done = activity(State::Done);
        assert_eq!(qualify(&done, true, Some(1_000), 1_000), Some(State::Done));
        assert_eq!(qualify(&done, true, Some(1_000), 1_000 + DONE_FOR - 1), Some(State::Done));
        assert_eq!(qualify(&done, true, Some(1_000), 1_000 + DONE_FOR), None, "expired");
        // Its sessions ended: still listed, on the same clock.
        assert_eq!(qualify(&activity(State::Idle), false, Some(1_000), 1_100), Some(State::Done));
        assert_eq!(qualify(&activity(State::Idle), false, Some(1_000), 1_000 + DONE_FOR), None);
        // Done with no done status (newer work superseded it) doesn't show.
        assert_eq!(qualify(&done, true, None, 1_000), None);
    }

    #[test]
    fn working_then_blocked_then_done_then_gone() {
        let mut states = Vec::new();
        for (act, live, done_at, now) in [
            (activity(State::Working), true, None, 0),
            (ThreadActivity { state: State::Blocked, kind: Some(Kind::Question), detail: Some("atlas: Which branch?".into()) }, true, None, 10),
            (activity(State::Done), true, Some(20), 20),
            (activity(State::Done), false, Some(20), 20 + DONE_FOR),
        ] {
            states.push(qualify(&act, live, done_at, now));
        }
        assert_eq!(states, [Some(State::Working), Some(State::Blocked), Some(State::Done), None]);
    }

    #[test]
    fn the_host_cap_keeps_the_most_urgent_in_a_stable_order() {
        let mut many: Vec<Entry> = (0..70).map(|i| entry(&format!("w{i:02}"), State::Working)).collect();
        many.push(entry("zz-blocked", State::Blocked));
        many.push(entry("done", State::Done));
        many.reverse();
        let kept = select(many.clone());
        assert_eq!(kept.len(), ENTRIES_MAX);
        assert_eq!(kept[0].id, "zz-blocked");
        assert!(!kept.iter().any(|e| e.id == "done"), "done goes first");
        assert_eq!(kept[1].id, "w00");
        many.rotate_left(13);
        assert_eq!(select(many), kept, "the same set whatever the input order");
    }

    #[test]
    fn titles_and_details_fit_rex_runes_limits() {
        let mut e = entry("t1", State::Blocked);
        e.title = format!("line one\nline\ttwo {}", "x".repeat(200));
        e.detail = Some("d".repeat(500));
        e.block_id = Some("block:9".into());
        let args = e.put_args();
        let title = args["title"].as_str().unwrap();
        assert!(title.starts_with("line one line two"));
        assert_eq!(title.chars().count(), TITLE_CHARS_MAX);
        assert_eq!(args["detail"].as_str().unwrap().chars().count(), DETAIL_CHARS_MAX);
        assert_eq!((args["provider"].as_str(), args["state"].as_str(), args["block_id"].as_str()), (Some("axel"), Some("blocked"), Some("block:9")));
        assert_eq!((args["activatable"].as_bool(), args["ttl_s"].as_u64()), (Some(true), Some(TTL_S)));
        assert!(entry("t2", State::Working).put_args().get("detail").is_none());
        let untitled = Entry { title: " \n".into(), ..entry("0123456789abcdef", State::Working) };
        assert_eq!(untitled.put_args()["title"], "0123456789a…");
        assert!(is_entry_id(&"a".repeat(128)) && !is_entry_id(&"a".repeat(129)) && !is_entry_id("a b") && !is_entry_id(""));
    }

    /// Rex in memory: the Rex Runes there are, and how each answers.
    #[derive(Default)]
    struct Fake {
        client_id: Option<String>,
        runes: Vec<String>,
        refused: Vec<String>,
        failing: Vec<String>,
        calls: Vec<(String, String, Option<String>)>,
    }

    impl Transport for Fake {
        fn client_id(&self) -> Option<String> {
            self.client_id.clone()
        }
        fn runes(&mut self) -> Result<Vec<String>> {
            Ok(self.runes.clone())
        }
        fn perform(&mut self, rune: &str, action: &str, args: Value) -> Result<(), PerformError> {
            let action = action.trim_start_matches("client.activity.").to_string();
            self.calls.push((rune.into(), action, args.get("id").and_then(Value::as_str).map(String::from)));
            if !self.runes.iter().any(|r| r == rune) {
                return Err(PerformError::NotFound);
            }
            if self.refused.iter().any(|r| r == rune) {
                return Err(PerformError::Refused);
            }
            if self.failing.iter().any(|r| r == rune) {
                return Err(PerformError::Other("timeout: no answer".into()));
            }
            Ok(())
        }
    }

    impl Fake {
        fn new(runes: &[&str]) -> Fake {
            Fake { client_id: Some("client:me".into()), runes: runes.iter().map(|r| r.to_string()).collect(), ..Default::default() }
        }
        fn take(&mut self) -> Vec<(String, String, Option<String>)> {
            std::mem::take(&mut self.calls)
        }
    }

    fn call(rune: &str, action: &str, id: Option<&str>) -> (String, String, Option<String>) {
        (rune.into(), action.into(), id.map(String::from))
    }

    #[test]
    fn a_change_puts_once_and_nothing_else_is_sent() {
        let mut fake = Fake::new(&["rune:a"]);
        let mut p = Publisher::default();
        let mut wanted = vec![entry("t1", State::Working)];
        p.tick(&mut fake, &wanted, false);
        assert_eq!(fake.take(), [call("rune:a", "put", Some("t1"))], "a new client is found and filled at once");
        p.tick(&mut fake, &wanted, false);
        assert!(fake.take().is_empty(), "nothing changed");
        wanted[0].state = State::Blocked;
        p.tick(&mut fake, &wanted, false);
        assert_eq!(fake.take(), [call("rune:a", "put", Some("t1"))]);
        p.tick(&mut fake, &[], false);
        assert_eq!(fake.take(), [call("rune:a", "withdraw", Some("t1"))]);
    }

    #[test]
    fn refresh_puts_everything_again_and_finds_new_rex_runes() {
        let mut fake = Fake::new(&["rune:a"]);
        let mut p = Publisher::default();
        let wanted = vec![entry("t1", State::Working), entry("t2", State::Done)];
        p.tick(&mut fake, &wanted, true);
        fake.take();
        fake.runes.push("rune:b".into());
        p.tick(&mut fake, &wanted, false);
        assert!(fake.take().is_empty(), "between refreshes nobody new is looked for");
        p.tick(&mut fake, &wanted, true);
        let calls = fake.take();
        assert_eq!(calls.len(), 4, "both entries to both: {calls:?}");
        assert_eq!(p.held(), [("rune:a".into(), vec!["t1".into(), "t2".into()]), ("rune:b".into(), vec!["t1".into(), "t2".into()])]);
    }

    #[test]
    fn a_gone_rex_rune_is_dropped_and_a_refused_one_kept_for_the_next_refresh() {
        let mut fake = Fake::new(&["rune:gone", "rune:off"]);
        fake.refused.push("rune:off".into());
        let mut p = Publisher::default();
        let wanted = vec![entry("t1", State::Working)];
        p.tick(&mut fake, &wanted, true);
        fake.runes.retain(|r| r != "rune:gone"); // Closed between list and put.
        fake.take();
        p.tick(&mut fake, &[entry("t1", State::Blocked)], false);
        assert_eq!(fake.take(), [call("rune:gone", "put", Some("t1"))], "the refused one waits");
        assert_eq!(p.held(), [("rune:off".into(), vec![])]);
        // The owner turns Activity from programs on: the next refresh fills it.
        fake.refused.clear();
        p.tick(&mut fake, &wanted, true);
        assert_eq!(fake.take(), [call("rune:off", "put", Some("t1"))]);
        assert_eq!(p.held(), [("rune:off".into(), vec!["t1".into()])]);
    }

    #[test]
    fn a_failed_put_is_tried_again_though_nothing_changed() {
        let mut fake = Fake::new(&["rune:a"]);
        fake.failing.push("rune:a".into());
        let mut p = Publisher::default();
        let wanted = vec![entry("t1", State::Working), entry("t2", State::Working)];
        p.tick(&mut fake, &wanted, true);
        assert_eq!(fake.take(), [call("rune:a", "put", Some("t1"))], "one timeout, then on to the next tick");
        fake.failing.clear();
        p.tick(&mut fake, &wanted, false);
        assert_eq!(fake.take(), [call("rune:a", "put", Some("t1")), call("rune:a", "put", Some("t2"))]);
        p.tick(&mut fake, &wanted, false);
        assert!(fake.take().is_empty());
    }

    #[test]
    fn a_failed_renewal_is_retried_next_tick_with_the_entries_after_it() {
        let mut fake = Fake::new(&["rune:a"]);
        let mut p = Publisher::default();
        let wanted = vec![entry("t1", State::Working), entry("t2", State::Working), entry("t3", State::Working)];
        p.tick(&mut fake, &wanted, true);
        fake.take();
        // The renewal times out on its first entry; nothing changed since.
        fake.failing.push("rune:a".into());
        p.tick(&mut fake, &wanted, true);
        assert_eq!(fake.take(), [call("rune:a", "put", Some("t1"))]);
        fake.failing.clear();
        p.tick(&mut fake, &wanted, false);
        assert_eq!(fake.take(), [call("rune:a", "put", Some("t1")), call("rune:a", "put", Some("t2")), call("rune:a", "put", Some("t3"))], "renewed before the next refresh");
        p.tick(&mut fake, &wanted, false);
        assert!(fake.take().is_empty(), "renewed once");
    }

    #[test]
    fn displaced_rows_are_withdrawn_before_new_ones_are_put() {
        let mut fake = Fake::new(&["rune:a"]);
        let mut p = Publisher::default();
        p.tick(&mut fake, &[entry("old", State::Working)], true);
        fake.take();
        p.tick(&mut fake, &[entry("new", State::Blocked)], false);
        assert_eq!(fake.take(), [call("rune:a", "withdraw", Some("old")), call("rune:a", "put", Some("new"))]);
    }

    #[test]
    fn a_reconnect_keeps_its_entries_only_with_the_same_identity() {
        let mut fake = Fake::new(&["rune:a"]);
        let mut p = Publisher::default();
        let wanted = vec![entry("t1", State::Working)];
        p.tick(&mut fake, &wanted, true);
        fake.take();
        // Resumed with the reconnect token: the same client, nothing to send.
        p.tick(&mut fake, &wanted, false);
        assert!(fake.take().is_empty());
        // A new client: Rex Rune holds nothing of it, so everything goes again.
        fake.client_id = Some("client:new".into());
        p.tick(&mut fake, &wanted, false);
        assert_eq!(fake.take(), [call("rune:a", "put", Some("t1"))]);
    }

    #[test]
    fn a_clean_exit_withdraws_everything() {
        let mut fake = Fake::new(&["rune:a", "rune:b"]);
        let mut p = Publisher::default();
        p.tick(&mut fake, &[entry("t1", State::Working)], true);
        fake.take();
        p.withdraw_all(&mut fake);
        assert_eq!(fake.take(), [call("rune:a", "withdraw", None), call("rune:b", "withdraw", None)]);
        assert!(p.held().is_empty());
    }

    #[test]
    fn errors_are_read_by_their_rex_code() {
        let rex = |code: &str| axel_rex::Error::Rex { method: "client.perform".into(), stderr: format!("{code}: no") };
        assert_eq!(PerformError::of(&rex("not_found")), PerformError::NotFound);
        assert_eq!(PerformError::of(&rex("refused")), PerformError::Refused);
        assert!(matches!(PerformError::of(&rex("timeout")), PerformError::Other(_)));
    }

    #[test]
    fn clicks_on_threads_not_shown_now_are_answered_without_opening() {
        let click = |provider: &str, id: &str| PerformRequest {
            call_id: "1".into(),
            action: ACTIVATE.into(),
            args: json!({ "provider": provider, "id": id }),
            session_id: Some("session:1".into()),
            block_id: None,
            requester: String::new(),
        };
        let shown = ["t1".to_string()];
        assert_eq!(click_target(&click("axel", "t1"), &shown).as_deref(), Some("t1"));
        assert_eq!(click_target(&click("axel", "t2"), &shown), None, "expired or deleted");
        assert_eq!(click_target(&click("demo", "t1"), &shown), None, "another provider");
    }

    #[test]
    fn a_click_answers_with_the_tab_to_show() {
        let rex = axel_rex::Rex::new(axel_rex::RexEnv { server: None, session: "session:1".into(), block: String::new() });
        let view = Located::View {
            client: "client:c".into(),
            described: activate::Described { thread_id: "t1".into(), window_id: Some("window:w".into()), block_id: Some("block:c".into()) },
        };
        assert_eq!(target("session:1", &view, &rex), json!({ "target": { "session_id": "session:1", "window_id": "window:w", "block_id": "block:c" } }));
        let opened = Located::Opened { window_id: "window:n".into() };
        assert_eq!(target("session:1", &opened, &rex), json!({ "target": { "session_id": "session:1", "window_id": "window:n" } }));
    }

    /// A connection whose Rex Runes never answer a perform, and on which a
    /// click arrives as soon as the first put goes out.
    #[derive(Default)]
    struct StalledWire {
        sent: Vec<(String, Value)>,
        incoming: std::collections::VecDeque<Incoming>,
        clicked: bool,
        abandoned: Vec<String>,
    }

    impl Wire for StalledWire {
        fn client_id(&self) -> Option<String> {
            Some("client:me".into())
        }
        fn send_request(&mut self, method: &str, payload: Value) -> Result<String, axel_rex::Error> {
            self.sent.push((method.to_string(), payload));
            let id = self.sent.len().to_string();
            match method {
                "client.list" => {
                    let clients: Vec<Value> = (0..5).map(|i| json!({ "client_id": format!("rune:{i}") })).collect();
                    self.incoming.push_back(Incoming::Response { id: id.clone(), outcome: Ok(json!({ "clients": clients })) });
                }
                "client.inspect" => {
                    self.incoming.push_back(Incoming::Response { id: id.clone(), outcome: Ok(json!({ "actions": [{ "name": "client.activity.put" }] })) });
                }
                "client.perform" if !self.clicked => {
                    self.clicked = true;
                    for (call, thread) in [("c1", "t1"), ("c2", "gone")] {
                        self.incoming.push_back(Incoming::Event(Event::PerformRequested(PerformRequest {
                            call_id: call.into(),
                            action: ACTIVATE.into(),
                            args: json!({ "provider": PROVIDER, "id": thread }),
                            session_id: Some("session:1".into()),
                            block_id: None,
                            requester: String::new(),
                        })));
                    }
                }
                _ => {}
            }
            Ok(id)
        }
        fn next_message(&mut self, wait: Duration) -> Result<Option<Incoming>, axel_rex::Error> {
            if let Some(next) = self.incoming.pop_front() {
                return Ok(Some(next));
            }
            std::thread::sleep(wait);
            Ok(None)
        }
        fn abandon(&mut self, id: &str) {
            self.abandoned.push(id.to_string());
        }
    }

    #[test]
    fn a_click_is_answered_while_every_rex_rune_stalls() {
        let mut wire = StalledWire::default();
        let target = json!({ "target": { "session_id": "session:1", "window_id": "window:t1" } });
        let answer = target.clone();
        let mut clicks = Clicks::new(Arc::new(move |session, thread| {
            assert_eq!((session.as_deref(), thread.as_str()), (Some("session:1"), "t1"));
            answer.clone()
        }));
        clicks.shown = vec!["t1".into()];
        let mut p = Publisher::default();
        let started = Instant::now();
        let mut transport = WireTransport { wire: &mut wire, clicks: &mut clicks, wait: Duration::from_millis(600) };
        p.tick(&mut transport, &[entry("t1", State::Working)], true);
        assert!(started.elapsed() >= Duration::from_millis(5 * 600), "every Rex Rune timed out");
        let order: Vec<String> = wire.sent.iter().map(|(method, payload)| match payload.get("call_id") {
            Some(call) => format!("reply {}", call.as_str().unwrap_or_default()),
            None => method.clone(),
        }).collect();
        let replies: Vec<&(String, Value)> = wire.sent.iter().filter(|(m, _)| m == "client.reply").collect();
        assert_eq!(replies.len(), 2, "{order:?}");
        assert_eq!(replies.iter().find(|(_, p)| p["call_id"] == "c1").unwrap().1["result"], target);
        assert_eq!(replies.iter().find(|(_, p)| p["call_id"] == "c2").unwrap().1["result"], Value::Null, "not shown");
        // Every stalled put and both replies were given up on, so no answer stays awaited.
        let unanswered: Vec<String> = wire.sent.iter().enumerate().filter(|(_, (m, _))| m == "client.perform" || m == "client.reply").map(|(i, _)| (i + 1).to_string()).collect();
        let mut abandoned = wire.abandoned.clone();
        abandoned.sort_by_key(|id| id.parse::<usize>().unwrap());
        assert_eq!(abandoned, unanswered);
        assert_eq!(unanswered.len(), 5 + 2);
        // Both answered during the first stalled put, before the second Rex Rune's.
        let second_put = order.iter().enumerate().filter(|(_, m)| *m == "client.perform").nth(1).unwrap().0;
        assert!(order.iter().position(|m| m == "reply c1").unwrap() < second_put, "{order:?}");
    }

    #[test]
    fn of_several_views_the_first_by_window_and_client_suppresses() {
        let reply = |thread: &str, window: &str, stream: Option<&str>| json!({ "result": { "thread_id": thread, "window_id": window, "stream_block_id": stream } });
        let panes = conversation_panes(vec![
            ("client:2".into(), reply("t1", "window:b", Some("block:b"))),
            ("client:1".into(), reply("t1", "window:a", Some("block:a"))),
            ("client:3".into(), reply("t2", "window:c", None)),
        ]);
        assert_eq!(panes.get("t1"), Some(&Pane::Stream("block:a".into())));
        assert!(!panes.contains_key("t2"), "a view without its conversation pane suppresses nothing");
    }

    #[test]
    fn a_legacy_view_withdraws_the_entry_and_a_known_pane_wins_over_it() {
        let legacy = |thread: &str| json!({ "result": { "thread_id": thread, "title": "T", "block_id": "block:c" } });
        let modern = |thread: &str, window: &str, stream: Option<&str>| json!({ "result": { "thread_id": thread, "window_id": window, "stream_block_id": stream } });
        let panes = conversation_panes(vec![
            ("client:1".into(), legacy("old")),
            ("client:0".into(), legacy("mixed")),
            ("client:9".into(), modern("mixed", "window:z", Some("block:z"))),
            ("client:2".into(), legacy("legacy-and-paneless")),
            ("client:3".into(), modern("legacy-and-paneless", "window:a", None)),
        ]);
        assert_eq!(panes.get("old"), Some(&Pane::Legacy), "an old view is a view, not no view");
        assert_eq!(panes.get("mixed"), Some(&Pane::Stream("block:z".into())), "a known pane is preferred");
        assert_eq!(panes.get("legacy-and-paneless"), Some(&Pane::Legacy));
        assert!(conversation_panes(vec![("client:4".into(), json!({ "result": null }))]).is_empty());
    }

    #[test]
    fn a_thread_open_in_a_legacy_view_is_withdrawn_and_put_back_when_it_closes() {
        let store = axel_store::Store::open_memory().unwrap();
        let owner = axel_identity::Keypair::generate();
        let atlas = axel_identity::Keypair::generate();
        store.insert_agent(&axel_store::NewAgent { pubkey: atlas.public().to_base58(), name: "atlas".into(), auth_tag: None, ..Default::default() }).unwrap();
        let thread = store.create_thread(&owner, "Ship it", "i", None).unwrap();
        let session = store
            .start_session(&atlas, &axel_store::NewSession { thread_id: thread.id.clone(), agent_pubkey: atlas.public().to_base58(), environment_id: "env-here".into(), environment_label: "here".into(), ..Default::default() })
            .unwrap();
        store.record_status(&atlas, &session.id, &axel_store::StatusReport { state: axel_store::StatusState::Working, ..Default::default() }).unwrap();
        let owner_pk = owner.public().to_string();
        let now = chrono::Utc::now().timestamp();
        let ids = |panes: &HashMap<String, Pane>| wanted(&store, &owner_pk, panes, now).unwrap().into_iter().map(|e| (e.id, e.block_id)).collect::<Vec<_>>();
        assert_eq!(ids(&HashMap::new()), [(thread.id.clone(), None)]);
        let open = HashMap::from([(thread.id.clone(), Pane::Legacy)]);
        assert!(ids(&open).is_empty(), "withdrawn while the old view is open");
        let modern = HashMap::from([(thread.id.clone(), Pane::Stream("block:s".into()))]);
        assert_eq!(ids(&modern), [(thread.id.clone(), Some("block:s".into()))]);
        assert_eq!(ids(&HashMap::new()), [(thread.id.clone(), None)], "put back once it closes");
    }

    #[test]
    fn a_second_publisher_exits_at_once() {
        let dir = std::env::temp_dir().join(format!("axel-rex-activity-{}", std::process::id()));
        let path = dir.join("x.lock");
        let first = try_lock(&path).unwrap();
        assert!(first.is_some());
        assert!(try_lock(&path).unwrap().is_none(), "held");
        drop(first);
        assert!(try_lock(&path).unwrap().is_some(), "free once the first has gone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_state_and_server_has_its_own_publisher() {
        let (a, wanted) = lock_paths(Some("unix:///run/user/1000/rex/server.sock")).unwrap();
        let (b, _) = lock_paths(Some("unix:///tmp/other/server.sock")).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.with_extension("wanted"), wanted);
        assert_eq!(a, lock_paths(Some("unix:///run/user/1000/rex/server.sock")).unwrap().0, "stable");
    }
}
