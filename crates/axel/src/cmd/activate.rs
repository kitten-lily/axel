//! `axel thread focus`: bring a thread's open view in this Rex session to the
//! front, or open one when there is none (issue #21).
//!
//! A view is found by its composer, a Rex client labelled `axel:<window>`
//! that answers `axel.describe` with the thread it writes to; that composer
//! focuses its own block. Otherwise the thread opens as `axel thread split`
//! does. Activations of one thread take turns on a lock file, and the one that
//! opened a tab keeps the lock until the new composer answers, so the next
//! finds that tab instead of opening a second one. It also records the tab's
//! window beside the lock: a composer slower than that wait still has its
//! window, which the next activation brings forward while it is open.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axel_i18n::t;
use serde_json::{Value, json};

use super::Ctx;
use super::rex_link::LABEL_PREFIX;

/// How long an activation that opened a tab waits for its composer to
/// answer before it lets the next activation of the thread look.
const REGISTER_WAIT: Duration = Duration::from_secs(10);
/// How often it looks while it waits.
const REGISTER_POLL: Duration = Duration::from_millis(100);

/// What activating a thread did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activation {
    /// A view was open here; its composer took focus.
    Focused,
    /// None was; a new tab opened.
    Opened,
}

/// What a composer says of itself (`axel.describe`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Described {
    pub thread_id: String,
    /// Its tab now.
    pub window_id: Option<String>,
    /// The composer's own block.
    pub block_id: Option<String>,
}

/// Where a thread's view is, as [`locate`] found or made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Located {
    /// A composer writes to the thread.
    View { client: String, described: Described },
    /// A tab an earlier activation opened, whose composer hasn't answered.
    Pending { window_id: String },
    /// None was there; this tab just opened.
    Opened { window_id: String },
}

/// The thread views of one Rex session, as [`focus_or_open`] needs them.
pub trait Views {
    /// The Rex server and session these views are in: activations take
    /// turns, and remember the tab they opened, per scope and thread.
    fn scope(&self) -> (String, String);
    /// The composer clients attached to this session.
    fn composers(&self) -> Result<Vec<String>>;
    /// What a composer writes to; `None` when it doesn't answer.
    fn describe(&self, client: &str) -> Option<Described>;
    /// Have the composer focus its own block.
    fn focus(&self, client: &str) -> Result<()>;
    /// Open the thread in a new tab; its window id.
    fn open(&self, thread_id: &str) -> Result<String>;
    /// Bring the window forward, its composer focused; false when this
    /// session has no such window (it closed).
    fn focus_window(&self, window_id: &str) -> Result<bool>;
    /// Whether this session has the window, focusing nothing.
    fn has_window(&self, window_id: &str) -> Result<bool>;
}

/// Where activations take turns: `activate/` beside the database.
pub fn lock_dir() -> PathBuf {
    let db = axel_store::Store::default_path();
    db.parent().map(Path::to_path_buf).unwrap_or_default().join("activate")
}

/// Focus the view of `thread_id` open in this session, else open one. Holds
/// the thread's lock in `lock_dir` throughout; after opening, until the new
/// composer answers or `wait` passes.
pub fn focus_or_open(views: &dyn Views, lock_dir: &Path, thread_id: &str, wait: Duration) -> Result<Activation> {
    let located = locate_then(views, lock_dir, thread_id, wait, &|views, located| match located {
        Located::View { client, .. } => views.focus(client),
        Located::Pending { window_id } => views.focus_window(window_id).map(drop),
        Located::Opened { .. } => Ok(()),
    })?;
    Ok(match located {
        Located::Opened { .. } => Activation::Opened,
        Located::View { .. } | Located::Pending { .. } => Activation::Focused,
    })
}

/// [`focus_or_open`] without the focusing, for a caller that shows the view
/// itself (Rex Rune's Activity, issue #21): the same lock and record, so it
/// and `axel thread focus` agree on one tab.
pub fn locate(views: &dyn Views, lock_dir: &Path, thread_id: &str, wait: Duration) -> Result<Located> {
    locate_then(views, lock_dir, thread_id, wait, &|_, _| Ok(()))
}

/// Find or open the view of `thread_id`, and run `act` on it while the
/// thread's lock is still held. After opening, the lock is held until the
/// new composer answers or `wait` passes.
fn locate_then(views: &dyn Views, lock_dir: &Path, thread_id: &str, wait: Duration, act: &dyn Fn(&dyn Views, &Located) -> Result<()>) -> Result<Located> {
    let (server, session) = views.scope();
    let (_turn, opened) = take_turn(lock_dir, &server, &session, thread_id)?;
    if let Some((client, described)) = find(views, thread_id)? {
        // Best effort: a stale record only costs one look at the view.
        let _ = std::fs::remove_file(&opened);
        let located = Located::View { client, described };
        act(views, &located)?;
        return Ok(located);
    }
    // A tab an earlier activation opened, whose composer hasn't answered yet.
    let pending = std::fs::read_to_string(&opened).ok().map(|w| w.trim().to_string()).filter(|w| !w.is_empty());
    if let Some(window_id) = pending
        && views.has_window(&window_id)?
    {
        let located = Located::Pending { window_id };
        act(views, &located)?;
        return Ok(located);
    }
    let window_id = views.open(thread_id)?;
    std::fs::write(&opened, &window_id).with_context(|| t!("opening the activation lock {path}", path = opened.display()))?;
    let located = Located::Opened { window_id };
    act(views, &located)?;
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline && find(views, thread_id)?.is_none() {
        std::thread::sleep(REGISTER_POLL);
    }
    Ok(located)
}

/// The first composer that writes to `thread_id`, and what it said.
fn find(views: &dyn Views, thread_id: &str) -> Result<Option<(String, Described)>> {
    Ok(views.composers()?.into_iter().find_map(|c| views.describe(&c).filter(|d| d.thread_id == thread_id).map(|d| (c, d))))
}

/// Wait for, then hold, the exclusive lock on the lock file of `thread_id`
/// in `session` of `server`; it is let go when the file closes, so a crashed
/// activation never leaves it held. Also the path of the record of the
/// window the last activation there opened.
fn take_turn(dir: &Path, server: &str, session: &str, thread_id: &str) -> Result<(File, PathBuf)> {
    std::fs::create_dir_all(dir).with_context(|| t!("opening the activation lock {path}", path = dir.display()))?;
    let name = scope_name(server, session, thread_id);
    let path = dir.join(format!("{name}.lock"));
    let file = File::options().create(true).truncate(false).write(true).open(&path);
    let file = file.and_then(|f| f.lock().map(|()| f));
    let file = file.with_context(|| t!("opening the activation lock {path}", path = path.display()))?;
    Ok((file, dir.join(format!("{name}.window"))))
}

/// The file name of one (server, session, thread): an FNV-1a hash, stable
/// across builds, since every axel that activates must agree on it.
fn scope_name(server: &str, session: &str, thread_id: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [server, session, thread_id] {
        for byte in part.bytes().chain([0]) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// The composer clients `client.list` reports attached to `session`.
fn composers_in(listed: &Value, session: &str) -> Vec<String> {
    composer_clients(listed, Some(session))
}

/// The connected composer clients `client.list` reports: those attached to
/// `session`, or anywhere on the server.
pub fn composer_clients(listed: &Value, session: Option<&str>) -> Vec<String> {
    let clients = listed.get("clients").and_then(Value::as_array).into_iter().flatten();
    clients
        .filter(|c| c.pointer("/info/label").and_then(Value::as_str).is_some_and(is_composer_label))
        .filter(|c| c.get("connection_state").and_then(Value::as_str).is_none_or(|s| s == "connected"))
        .filter(|c| session.is_none_or(|session| c.get("session_ids").and_then(Value::as_array).is_some_and(|ids| ids.iter().any(|s| s.as_str() == Some(session)))))
        .filter_map(|c| c.get("client_id").and_then(Value::as_str).map(String::from))
        .collect()
}

/// Whether a client label is a composer's (`axel:<window>`), not the
/// Activity publisher's, which shares the prefix.
pub fn is_composer_label(label: &str) -> bool {
    label.starts_with(LABEL_PREFIX) && label != super::rex_activity::LABEL
}

/// What a `client.perform` reply of `axel.describe` says.
pub fn described(reply: &Value) -> Option<Described> {
    let text = |key: &str| reply.pointer(&format!("/result/{key}")).and_then(Value::as_str).filter(|v| !v.is_empty()).map(String::from);
    Some(Described { thread_id: text("thread_id")?, window_id: text("window_id"), block_id: text("block_id") })
}

/// How long a composer gets to answer `axel.describe`: one going away may not.
pub const DESCRIBE_TIMEOUT_MS: u64 = 2_000;

/// The views of one Rex session: the one this process runs in, or the one
/// Rex Rune shows where an Activity entry was clicked.
pub struct RexViews<'a> {
    pub rex: &'a axel_rex::Rex,
}

impl Views for RexViews<'_> {
    fn scope(&self) -> (String, String) {
        let env = self.rex.env();
        (env.server.clone().unwrap_or_default(), env.session.clone())
    }

    fn composers(&self) -> Result<Vec<String>> {
        let listed = self.rex.api_call("client.list", json!({}))?;
        Ok(composers_in(&listed, &self.rex.env().session))
    }

    fn describe(&self, client: &str) -> Option<Described> {
        // A composer that is going away may not answer: it is no view.
        let reply = self.rex.api_call("client.perform", json!({ "client_id": client, "action": "axel.describe", "timeout_ms": DESCRIBE_TIMEOUT_MS })).ok()?;
        described(&reply)
    }

    fn focus(&self, client: &str) -> Result<()> {
        self.rex.api_call("client.perform", json!({ "client_id": client, "action": "axel.focus", "origin": "activate" }))?;
        Ok(())
    }

    fn open(&self, thread_id: &str) -> Result<String> {
        super::ui::open_split_window_in(self.rex, thread_id)
    }

    fn focus_window(&self, window_id: &str) -> Result<bool> {
        super::ui::focus_thread_window(self.rex, window_id)
    }

    fn has_window(&self, window_id: &str) -> Result<bool> {
        super::ui::has_window(self.rex, window_id)
    }
}

/// `axel thread focus THREAD`. Outside Rex there is nothing to focus: the
/// thread opens as `split` opens it there.
pub fn run(thread_id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let Some(rex) = ctx.rex.as_ref() else {
        drop(ctx);
        return super::ui::open_split(thread_id);
    };
    focus_or_open(&RexViews { rex }, &lock_dir(), thread_id, REGISTER_WAIT)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};

    /// A Rex session in memory: composers by client id, each with its thread,
    /// and open windows. A tab opens slowly, and its composer answers a while
    /// after.
    #[derive(Default)]
    struct FakeViews {
        /// The session activations run in now; windows are (session, id).
        session: Mutex<String>,
        composers: Mutex<Vec<(String, String)>>,
        windows: Mutex<Vec<(String, String)>>,
        opened: Mutex<Vec<String>>,
        focused: Mutex<Vec<String>>,
        register_after: Duration,
    }

    impl Views for Arc<FakeViews> {
        fn scope(&self) -> (String, String) {
            (String::new(), self.session.lock().unwrap().clone())
        }
        fn composers(&self) -> Result<Vec<String>> {
            Ok(self.composers.lock().unwrap().iter().map(|(c, _)| c.clone()).collect())
        }
        fn describe(&self, client: &str) -> Option<Described> {
            let composers = self.composers.lock().unwrap();
            let (_, thread_id) = composers.iter().find(|(c, _)| c == client)?;
            let n = client.rsplit('-').next().unwrap_or_default();
            Some(Described { thread_id: thread_id.clone(), window_id: Some(format!("window:{n}")), block_id: Some(format!("block:{client}")) })
        }
        fn focus(&self, client: &str) -> Result<()> {
            self.focused.lock().unwrap().push(client.to_string());
            Ok(())
        }
        fn open(&self, thread_id: &str) -> Result<String> {
            std::thread::sleep(Duration::from_millis(50));
            let n = {
                let mut opened = self.opened.lock().unwrap();
                opened.push(thread_id.to_string());
                opened.len()
            };
            let window = format!("window:{n}");
            let session = self.session.lock().unwrap().clone();
            self.windows.lock().unwrap().push((session, window.clone()));
            let (me, thread, after) = (self.clone(), thread_id.to_string(), self.register_after);
            std::thread::spawn(move || {
                std::thread::sleep(after);
                me.composers.lock().unwrap().push((format!("client:new-{n}"), thread));
            });
            Ok(window)
        }
        fn focus_window(&self, window_id: &str) -> Result<bool> {
            let open = self.has_window(window_id)?;
            if open {
                self.focused.lock().unwrap().push(window_id.to_string());
            }
            Ok(open)
        }
        fn has_window(&self, window_id: &str) -> Result<bool> {
            let session = self.session.lock().unwrap().clone();
            Ok(self.windows.lock().unwrap().iter().any(|(s, w)| *s == session && w == window_id))
        }
    }

    /// Activate `t1` from `n` threads at once.
    fn race(views: &Arc<FakeViews>, dir: &Path, n: usize, wait: Duration) -> Vec<Activation> {
        let start = Arc::new(Barrier::new(n));
        let runs: Vec<_> = (0..n)
            .map(|_| {
                let (views, dir, start) = (views.clone(), dir.to_path_buf(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    focus_or_open(&views, &dir, "t1", wait).unwrap()
                })
            })
            .collect();
        let mut done: Vec<Activation> = runs.into_iter().map(|r| r.join().unwrap()).collect();
        done.sort_by_key(|a| *a == Activation::Focused);
        done
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("axel-activate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // A leftover from a crashed run; absent is fine.
        dir
    }

    #[test]
    fn an_open_view_takes_focus_and_no_tab_opens() {
        let dir = temp_dir("focus");
        let views = Arc::new(FakeViews::default());
        views.composers.lock().unwrap().extend([("client:a".into(), "other".into()), ("client:b".into(), "t1".into())]);
        let done = focus_or_open(&views, &dir, "t1", Duration::from_secs(1)).unwrap();
        assert_eq!(done, Activation::Focused);
        assert_eq!(*views.focused.lock().unwrap(), ["client:b"]);
        assert!(views.opened.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_view_opens_a_tab() {
        let dir = temp_dir("open");
        let views = Arc::new(FakeViews { register_after: Duration::from_millis(10), ..Default::default() });
        views.composers.lock().unwrap().push(("client:a".into(), "other".into()));
        assert_eq!(focus_or_open(&views, &dir, "t1", Duration::from_secs(5)).unwrap(), Activation::Opened);
        assert_eq!(*views.opened.lock().unwrap(), ["t1"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_activations_open_one_tab() {
        let dir = temp_dir("race");
        // The composer answers well after its tab opened, as a real one does.
        let views = Arc::new(FakeViews { register_after: Duration::from_millis(300), ..Default::default() });
        let done = race(&views, &dir, 4, Duration::from_secs(5));
        assert_eq!(done, [Activation::Opened, Activation::Focused, Activation::Focused, Activation::Focused]);
        assert_eq!(*views.opened.lock().unwrap(), ["t1"], "one tab");
        assert_eq!(*views.focused.lock().unwrap(), ["client:new-1"; 3]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_composer_slower_than_the_wait_still_gets_one_tab() {
        let dir = temp_dir("slow");
        // The composer doesn't answer within this test at all.
        let views = Arc::new(FakeViews { register_after: Duration::from_secs(60), ..Default::default() });
        let done = race(&views, &dir, 3, Duration::from_millis(100));
        assert_eq!(done, [Activation::Opened, Activation::Focused, Activation::Focused]);
        assert_eq!(*views.opened.lock().unwrap(), ["t1"], "one tab");
        assert_eq!(*views.focused.lock().unwrap(), ["window:1"; 2], "the pending tab came forward");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_session_remembers_its_own_pending_tab() {
        let dir = temp_dir("sessions");
        let views = Arc::new(FakeViews { register_after: Duration::from_secs(60), ..Default::default() });
        let activate_in = |session: &str| {
            *views.session.lock().unwrap() = session.to_string();
            focus_or_open(&views, &dir, "t1", Duration::from_millis(50)).unwrap()
        };
        // Neither composer answers during the test: both tabs stay pending.
        assert_eq!(activate_in("session:a"), Activation::Opened);
        assert_eq!(activate_in("session:b"), Activation::Opened);
        assert_eq!(activate_in("session:a"), Activation::Focused, "A's tab, not a duplicate");
        assert_eq!(activate_in("session:b"), Activation::Focused);
        assert_eq!(views.opened.lock().unwrap().len(), 2, "one tab per session");
        assert_eq!(*views.focused.lock().unwrap(), ["window:1", "window:2"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scopes_name_distinct_stable_files() {
        let name = scope_name("", "session:a", "t1");
        assert_eq!(name, scope_name("", "session:a", "t1"));
        assert_eq!(name.len(), 16);
        assert_ne!(name, scope_name("", "session:b", "t1"));
        assert_ne!(name, scope_name("unix:///other.sock", "session:a", "t1"));
        assert_ne!(name, scope_name("", "session:a", "t2"));
        // The parts can't run into each other.
        assert_ne!(scope_name("", "ab", "c"), scope_name("", "a", "bc"));
    }

    #[test]
    fn a_closed_pending_tab_opens_a_new_one() {
        let dir = temp_dir("closed");
        let views = Arc::new(FakeViews { register_after: Duration::from_secs(60), ..Default::default() });
        assert_eq!(focus_or_open(&views, &dir, "t1", Duration::from_millis(50)).unwrap(), Activation::Opened);
        views.windows.lock().unwrap().clear(); // The owner closed it before its composer answered.
        assert_eq!(focus_or_open(&views, &dir, "t1", Duration::from_millis(50)).unwrap(), Activation::Opened);
        assert_eq!(*views.opened.lock().unwrap(), ["t1", "t1"]);
        assert!(views.focused.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_composer_that_answers_clears_the_pending_tab() {
        let dir = temp_dir("answered");
        let views = Arc::new(FakeViews { register_after: Duration::from_millis(10), ..Default::default() });
        assert_eq!(focus_or_open(&views, &dir, "t1", Duration::from_secs(5)).unwrap(), Activation::Opened);
        assert_eq!(focus_or_open(&views, &dir, "t1", Duration::from_secs(5)).unwrap(), Activation::Focused);
        assert!(!dir.join(format!("{}.window", scope_name("", "", "t1"))).exists());
        assert_eq!(*views.focused.lock().unwrap(), ["client:new-1"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn other_threads_do_not_wait_on_this_one() {
        let dir = temp_dir("others");
        let _held = take_turn(&dir, "", "", "t1").unwrap();
        let views = Arc::new(FakeViews::default());
        views.composers.lock().unwrap().push(("client:b".into(), "t2".into()));
        assert_eq!(focus_or_open(&views, &dir, "t2", Duration::from_secs(1)).unwrap(), Activation::Focused);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_connected_composers_of_this_session_count() {
        let listed = json!({ "clients": [
            { "client_id": "client:here", "info": { "label": "axel:window:1" }, "connection_state": "connected", "session_ids": ["s1"] },
            { "client_id": "client:there", "info": { "label": "axel:window:2" }, "connection_state": "connected", "session_ids": ["s2"] },
            { "client_id": "client:gone", "info": { "label": "axel:window:3" }, "connection_state": "disconnected", "session_ids": ["s1"] },
            { "client_id": "client:app", "info": { "label": "melog" }, "connection_state": "connected", "session_ids": ["s1"] },
            { "client_id": "client:cli", "info": {}, "session_ids": ["s1"] }
        ]});
        assert_eq!(composers_in(&listed, "s1"), ["client:here"]);
        assert_eq!(composer_clients(&listed, None), ["client:here", "client:there"]);
        assert!(composers_in(&json!({}), "s1").is_empty());
    }

    #[test]
    fn describe_names_the_thread_and_where_its_composer_is() {
        let reply = json!({ "result": { "thread_id": "t1", "title": "Ship it", "block_id": "block:c", "window_id": "window:w" } });
        let d = described(&reply).unwrap();
        assert_eq!((d.thread_id.as_str(), d.window_id.as_deref(), d.block_id.as_deref()), ("t1", Some("window:w"), Some("block:c")));
        // An older composer names only the thread and its block.
        assert_eq!(described(&json!({ "result": { "thread_id": "t1" } })).unwrap().window_id, None);
        assert_eq!(described(&json!({ "result": null })), None);
    }

    #[test]
    fn the_publisher_is_no_composer() {
        assert!(is_composer_label("axel:window:1"));
        assert!(!is_composer_label(super::super::rex_activity::LABEL));
        assert!(!is_composer_label("melog"));
    }

    #[test]
    fn locating_an_open_view_returns_it_and_focuses_nothing() {
        let dir = temp_dir("locate-view");
        let views = Arc::new(FakeViews::default());
        views.composers.lock().unwrap().push(("client:new-7".into(), "t1".into()));
        let found = locate(&views, &dir, "t1", Duration::ZERO).unwrap();
        let Located::View { client, described } = found else { panic!("not the open view: {found:?}") };
        assert_eq!(client, "client:new-7");
        assert_eq!((described.window_id.as_deref(), described.block_id.as_deref()), (Some("window:7"), Some("block:client:new-7")));
        assert!(views.opened.lock().unwrap().is_empty(), "no tab opened");
        assert!(views.focused.lock().unwrap().is_empty(), "the caller shows it");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn locating_with_no_view_opens_one_tab_and_answers_at_once() {
        let dir = temp_dir("locate-open");
        // The composer never answers during the test: the window is still the answer.
        let views = Arc::new(FakeViews { register_after: Duration::from_secs(60), ..Default::default() });
        let started = Instant::now();
        assert_eq!(locate(&views, &dir, "t1", Duration::ZERO).unwrap(), Located::Opened { window_id: "window:1".into() });
        assert!(started.elapsed() < Duration::from_secs(2), "no wait for the composer");
        // The next click, and a CLI focus, find that tab rather than opening another.
        assert_eq!(locate(&views, &dir, "t1", Duration::ZERO).unwrap(), Located::Pending { window_id: "window:1".into() });
        assert_eq!(focus_or_open(&views, &dir, "t1", Duration::from_millis(50)).unwrap(), Activation::Focused);
        assert_eq!(*views.opened.lock().unwrap(), ["t1"], "one tab");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_clicks_and_a_cli_focus_open_one_tab() {
        let dir = temp_dir("locate-race");
        let views = Arc::new(FakeViews { register_after: Duration::from_millis(300), ..Default::default() });
        let start = Arc::new(Barrier::new(4));
        let runs: Vec<_> = (0..4)
            .map(|i| {
                let (views, dir, start) = (views.clone(), dir.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    if i == 0 {
                        focus_or_open(&views, &dir, "t1", Duration::from_secs(5)).map(drop).unwrap();
                    } else {
                        locate(&views, &dir, "t1", Duration::ZERO).map(drop).unwrap();
                    }
                })
            })
            .collect();
        runs.into_iter().for_each(|r| r.join().unwrap());
        assert_eq!(*views.opened.lock().unwrap(), ["t1"], "one tab");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
