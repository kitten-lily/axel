//! `axel thread focus`: bring a thread's open view in this Rex session to the
//! front, or open one when there is none (issue #21).
//!
//! A view is found by its composer, a Rex client labelled `axel:<window>`
//! that answers `axel.describe` with the thread it writes to; that composer
//! focuses its own block. Otherwise the thread opens as `axel thread split`
//! does. Activations of one thread take turns on a lock file, and the one that
//! opened a tab keeps the lock until the new composer answers, so the next
//! finds that tab instead of opening a second one.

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

/// The thread views of one Rex session, as [`focus_or_open`] needs them.
pub trait Views {
    /// The composer clients attached to this session.
    fn composers(&self) -> Result<Vec<String>>;
    /// The thread a composer writes to; `None` when it doesn't answer.
    fn thread_of(&self, client: &str) -> Option<String>;
    /// Have the composer focus its own block.
    fn focus(&self, client: &str) -> Result<()>;
    /// Open the thread in a new tab.
    fn open(&self, thread_id: &str) -> Result<()>;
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
    let _turn = take_turn(lock_dir, thread_id)?;
    if let Some(client) = find(views, thread_id)? {
        views.focus(&client)?;
        return Ok(Activation::Focused);
    }
    views.open(thread_id)?;
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline && find(views, thread_id)?.is_none() {
        std::thread::sleep(REGISTER_POLL);
    }
    Ok(Activation::Opened)
}

/// The first composer that writes to `thread_id`.
fn find(views: &dyn Views, thread_id: &str) -> Result<Option<String>> {
    Ok(views.composers()?.into_iter().find(|c| views.thread_of(c).as_deref() == Some(thread_id)))
}

/// Wait for, then hold, the exclusive lock on the thread's lock file; it is
/// let go when the file closes, so a crashed activation never leaves it held.
fn take_turn(dir: &Path, thread_id: &str) -> Result<File> {
    std::fs::create_dir_all(dir).with_context(|| t!("opening the activation lock {path}", path = dir.display()))?;
    let name: String = thread_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let path = dir.join(format!("{name}.lock"));
    let file = File::options().create(true).truncate(false).write(true).open(&path);
    let file = file.and_then(|f| f.lock().map(|()| f));
    let file = file.with_context(|| t!("opening the activation lock {path}", path = path.display()))?;
    Ok(file)
}

/// The composer clients `client.list` reports attached to `session`.
fn composers_in(listed: &Value, session: &str) -> Vec<String> {
    let clients = listed.get("clients").and_then(Value::as_array).into_iter().flatten();
    clients
        .filter(|c| c.pointer("/info/label").and_then(Value::as_str).is_some_and(|l| l.starts_with(LABEL_PREFIX)))
        .filter(|c| c.get("connection_state").and_then(Value::as_str).is_none_or(|s| s == "connected"))
        .filter(|c| c.get("session_ids").and_then(Value::as_array).is_some_and(|ids| ids.iter().any(|s| s.as_str() == Some(session))))
        .filter_map(|c| c.get("client_id").and_then(Value::as_str).map(String::from))
        .collect()
}

/// The thread a `client.perform` reply of `axel.describe` names.
fn described_thread(reply: &Value) -> Option<String> {
    reply.pointer("/result/thread_id").and_then(Value::as_str).map(String::from)
}

/// The views of the Rex session this process runs in.
struct RexViews<'a> {
    rex: &'a axel_rex::Rex,
}

impl Views for RexViews<'_> {
    fn composers(&self) -> Result<Vec<String>> {
        let listed = self.rex.api_call("client.list", json!({}))?;
        Ok(composers_in(&listed, &self.rex.env().session))
    }

    fn thread_of(&self, client: &str) -> Option<String> {
        // A composer that is going away may not answer: it is no view.
        let reply = self.rex.api_call("client.perform", json!({ "client_id": client, "action": "axel.describe" })).ok()?;
        described_thread(&reply)
    }

    fn focus(&self, client: &str) -> Result<()> {
        self.rex.api_call("client.perform", json!({ "client_id": client, "action": "axel.focus", "origin": "activate" }))?;
        Ok(())
    }

    fn open(&self, thread_id: &str) -> Result<()> {
        super::ui::open_split(thread_id)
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

    /// A Rex session in memory: composers by client id, each with its thread.
    /// A tab opens slowly, and its composer answers a while after.
    #[derive(Default)]
    struct FakeViews {
        composers: Mutex<Vec<(String, String)>>,
        opened: Mutex<Vec<String>>,
        focused: Mutex<Vec<String>>,
        register_after: Duration,
    }

    impl Views for Arc<FakeViews> {
        fn composers(&self) -> Result<Vec<String>> {
            Ok(self.composers.lock().unwrap().iter().map(|(c, _)| c.clone()).collect())
        }
        fn thread_of(&self, client: &str) -> Option<String> {
            self.composers.lock().unwrap().iter().find(|(c, _)| c == client).map(|(_, t)| t.clone())
        }
        fn focus(&self, client: &str) -> Result<()> {
            self.focused.lock().unwrap().push(client.to_string());
            Ok(())
        }
        fn open(&self, thread_id: &str) -> Result<()> {
            std::thread::sleep(Duration::from_millis(50));
            let n = {
                let mut opened = self.opened.lock().unwrap();
                opened.push(thread_id.to_string());
                opened.len()
            };
            let (me, thread, after) = (self.clone(), thread_id.to_string(), self.register_after);
            std::thread::spawn(move || {
                std::thread::sleep(after);
                me.composers.lock().unwrap().push((format!("client:new-{n}"), thread));
            });
            Ok(())
        }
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
        let start = Arc::new(Barrier::new(4));
        let runs: Vec<_> = (0..4)
            .map(|_| {
                let (views, dir, start) = (views.clone(), dir.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    focus_or_open(&views, &dir, "t1", Duration::from_secs(5)).unwrap()
                })
            })
            .collect();
        let mut done: Vec<Activation> = runs.into_iter().map(|r| r.join().unwrap()).collect();
        done.sort_by_key(|a| *a == Activation::Focused);
        assert_eq!(done, [Activation::Opened, Activation::Focused, Activation::Focused, Activation::Focused]);
        assert_eq!(*views.opened.lock().unwrap(), ["t1"], "one tab");
        assert_eq!(*views.focused.lock().unwrap(), ["client:new-1"; 3]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn other_threads_do_not_wait_on_this_one() {
        let dir = temp_dir("others");
        let _held = take_turn(&dir, "t1").unwrap();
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
        assert!(composers_in(&json!({}), "s1").is_empty());
    }

    #[test]
    fn describe_names_the_thread() {
        let reply = json!({ "result": { "thread_id": "t1", "title": "Ship it", "block_id": "block:c" } });
        assert_eq!(described_thread(&reply).as_deref(), Some("t1"));
        assert_eq!(described_thread(&json!({ "result": null })), None);
    }
}
