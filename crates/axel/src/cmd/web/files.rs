//! Workspace files for the web composer (issue #47), as the terminal
//! composer's Ctrl+G and Tab look them up (`axel_tui::files`).
//!
//! The recipient is the session `/api/send` would reach with the same text
//! and target, and only a live managed session on this machine is searched,
//! in the directory it was launched in (socket `Workspace`).  A remote
//! session's files are on another machine: they stay off until its host can
//! look them up.  A pick names a listed file relative to the root and the
//! session whose listing offered it; the recipient is resolved again, and a
//! pick for another session than the one now receiving the draft is refused.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use axel_i18n::t;
use axel_tui::files::{Listing, Lookup};
use axel_tui::model::ThreadData;
use axel_tui::thread::Dispatch;
use serde_json::{Value, json};

/// How long a listing is reused before it is read again: the terminal
/// composer's refresh, so a request per keystroke only re-ranks.
const REUSE: Duration = Duration::from_secs(5);
/// The longest word looked up (bytes).
const WORD_BYTES_MAX: usize = 4096;
/// The longest root-relative path a pick names (bytes).
const PICK_BYTES_MAX: usize = 4096;

/// The session a draft's files come from, or why there is none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recipient {
    Local(String),
    /// No live managed session on this machine receives the draft.
    Unavailable,
}

/// Where `dispatch` goes, as far as file search is concerned: the terminal
/// composer's `refresh_menus` rule.
pub fn recipient(dispatch: &Dispatch, data: &ThreadData) -> Recipient {
    match dispatch {
        Dispatch::Prompt { session_id, .. }
            if data.live_sessions.iter().any(|s| &s.id == session_id && s.managed && s.host.is_none()) =>
        {
            Recipient::Local(session_id.clone())
        }
        _ => Recipient::Unavailable,
    }
}

/// One cached listing: whose, and when it was read.
struct Cached {
    session_id: String,
    at: Instant,
    listing: Arc<Listing>,
}

/// The composer backend's listing, reused for [`REUSE`] and replaced when the
/// recipient changes.
#[derive(Default)]
pub struct Files {
    cached: Mutex<Option<Cached>>,
}

/// What a listing lookup found.
pub enum Found {
    Listed(Arc<Listing>),
    /// The host predates `Workspace`.
    NeedsRestart,
}

impl Files {
    /// The listing of `session_id`, read with `list` (from its socket, given)
    /// when there is none younger than [`REUSE`].  An unreachable host gives
    /// an empty listing that isn't kept, so the next request tries again.
    pub fn listing(&self, session_id: &str, socket: Option<PathBuf>, list: impl FnOnce(&Path) -> Lookup) -> Found {
        // Held while listing: concurrent requests wait for one read, not start their own.
        let mut cached = self.cached.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(c) = cached.as_ref()
            && c.session_id == session_id
            && c.at.elapsed() < REUSE
        {
            return Found::Listed(c.listing.clone());
        }
        let Some(socket) = socket else { return Found::Listed(Arc::default()) };
        match list(&socket) {
            Lookup::Listed(listing) => {
                let listing = Arc::new(listing);
                *cached = Some(Cached { session_id: session_id.to_string(), at: Instant::now(), listing: listing.clone() });
                Found::Listed(listing)
            }
            Lookup::Unreachable => Found::Listed(Arc::default()),
            Lookup::Unsupported => {
                *cached = None;
                Found::NeedsRestart
            }
        }
    }
}

/// The word a `/api/files` body looks up.
pub fn word(body: &Value) -> Result<&str> {
    let word = body["word"].as_str().unwrap_or_default();
    ensure!(word.len() <= WORD_BYTES_MAX, "that word is too long to look up");
    Ok(word)
}

/// The reply to `/api/files` for `recipient` and what was found.
pub fn reply(recipient: &Recipient, found: Option<Found>, word: &str) -> Value {
    match (recipient, found) {
        (Recipient::Local(id), Some(Found::Listed(listing))) => {
            let all = listing.matches(word);
            let more = all.len() >= axel_tui::files::MAX_SHOWN;
            json!({ "state": "ok", "session_id": id, "files": all, "more": more })
        }
        (Recipient::Local(id), Some(Found::NeedsRestart)) => {
            json!({ "state": "needs_restart", "session_id": id, "error": t!("this agent's host predates file search; restart its session") })
        }
        _ => json!({ "state": "unavailable", "session_id": null, "error": t!("file search needs a live agent session on this machine") }),
    }
}

/// A workspace pick in an `/api/attach` body: the root-relative file and
/// the session whose listing offered it.  `None` for the other attach forms;
/// a body mixing a pick with them is refused.
pub fn pick(body: &Value) -> Result<Option<(&str, &str)>> {
    let Some(file) = body.get("file") else { return Ok(None) };
    ensure!(body.get("paths").is_none() && body.get("data").is_none(), "attach a workspace file, dropped paths or an image, one at a time");
    let file = file.as_str().filter(|f| !f.is_empty()).context("which file?")?;
    ensure!(file.len() <= PICK_BYTES_MAX, "file path is too long");
    let session = body["session_id"].as_str().filter(|s| !s.is_empty()).context("which session's files?")?;
    Ok(Some((file, session)))
}

/// The file a pick names, once the recipient now (`now`) is still the
/// session whose listing offered it (`offered_by`).
pub fn resolve_pick(now: &Recipient, offered_by: &str, listing: &Listing, file: &str) -> Result<PathBuf> {
    match now {
        Recipient::Local(id) if id == offered_by => {}
        Recipient::Local(_) => bail!("{}", t!("the draft goes to another agent now; look the file up again")),
        Recipient::Unavailable => bail!("{}", t!("file search needs a live agent session on this machine")),
    }
    listing.resolve(file).with_context(|| t!("{file} is no longer a file in the workspace", file = file))
}

/// A note for a picked image the agent gets as a link, not inline.
pub fn inline_note(path: &Path) -> Option<String> {
    let len = path.metadata().ok()?.len();
    (axel_acp::attach::is_image(path) && len > axel_acp::attach::MAX_INLINE_IMAGE_BYTES).then(|| {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        t!("{name} is over 5 MiB: it goes as a link, not inline", name = name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axel_store::RuntimeMode;
    use axel_tui::model::LiveSession;

    fn live(id: &str, host: Option<&str>, managed: bool) -> LiveSession {
        LiveSession {
            id: id.into(), agent_name: id.into(), managed, started_at: 1, mode: RuntimeMode::default(),
            host: host.map(str::to_string), last_reply_at: None, host_schema: None,
        }
    }

    fn prompt(id: &str) -> Dispatch {
        Dispatch::Prompt { session_id: id.into(), text: "hi".into() }
    }

    #[test]
    fn only_a_local_managed_recipient_is_searched() {
        let data = ThreadData {
            live_sessions: vec![live("here", None, true), live("far", Some("mini"), true), live("pane", None, false)],
            ..Default::default()
        };
        assert_eq!(recipient(&prompt("here"), &data), Recipient::Local("here".into()));
        assert_eq!(recipient(&prompt("far"), &data), Recipient::Unavailable, "a remote host's files are on another machine");
        assert_eq!(recipient(&prompt("pane"), &data), Recipient::Unavailable, "no socket to ask");
        assert_eq!(recipient(&prompt("gone"), &data), Recipient::Unavailable);
        let summon = Dispatch::Summon { agent: "nova".into(), text: "hi".into() };
        assert_eq!(recipient(&summon, &data), Recipient::Unavailable);
        assert_eq!(recipient(&Dispatch::NoTarget, &data), Recipient::Unavailable);
    }

    fn listed(root: &Path) -> Lookup {
        Lookup::Listed(Listing::of(root))
    }

    #[test]
    fn a_listing_is_reused_for_its_session_and_replaced_for_another() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("main.rs"), "").unwrap();
        let files = Files::default();
        let socket = Some(PathBuf::from("/s"));
        let mut reads = 0;
        for _ in 0..3 {
            let Found::Listed(l) = files.listing("A", socket.clone(), |_| { reads += 1; listed(tmp.path()) }) else { panic!() };
            assert_eq!(l.matches("ma"), ["main.rs"]);
        }
        assert_eq!(reads, 1, "reused within REUSE");
        files.listing("B", socket.clone(), |_| { reads += 1; listed(tmp.path()) });
        assert_eq!(reads, 2, "another recipient reads its own");
        let Found::Listed(empty) = files.listing("C", socket.clone(), |_| Lookup::Unreachable) else { panic!() };
        assert!(empty.is_empty());
        assert!(matches!(files.listing("C", socket.clone(), |_| Lookup::Unsupported), Found::NeedsRestart));
        let Found::Listed(none) = files.listing("D", None, |_| unreachable!("no socket, nothing to ask")) else { panic!() };
        assert!(none.is_empty());
    }

    #[test]
    fn replies_say_why_there_is_nothing_to_search() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("main.rs"), "").unwrap();
        let here = Recipient::Local("A".into());
        let ok = reply(&here, Some(Found::Listed(Arc::new(Listing::of(tmp.path())))), "main");
        assert_eq!(ok, json!({ "state": "ok", "session_id": "A", "files": ["main.rs"], "more": false }));
        assert_eq!(reply(&here, Some(Found::NeedsRestart), "")["state"], "needs_restart");
        let off = reply(&Recipient::Unavailable, None, "");
        assert_eq!((off["state"].as_str(), off["session_id"].is_null()), (Some("unavailable"), true));
        assert!(word(&json!({ "word": "x".repeat(WORD_BYTES_MAX + 1) })).is_err());
    }

    #[test]
    fn a_pick_is_bound_to_the_session_that_offered_it_and_stays_in_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("swapped.rs"), "").unwrap();
        std::fs::write(outside.path().join("secret"), "").unwrap();
        let listing = Listing::of(&root);
        let a = Recipient::Local("A".into());
        assert_eq!(resolve_pick(&a, "A", &listing, "src/main.rs").unwrap(), root.join("src/main.rs"));
        assert!(resolve_pick(&Recipient::Local("B".into()), "A", &listing, "src/main.rs").is_err(), "the same path in another session's workspace");
        assert!(resolve_pick(&Recipient::Unavailable, "A", &listing, "src/main.rs").is_err());
        for escape in ["../secret", "src/../../secret", "/etc/passwd", "missing.rs"] {
            assert!(resolve_pick(&a, "A", &listing, escape).is_err(), "{escape}");
        }
        // Offered, then replaced by a symlink out of the workspace before the pick.
        std::fs::remove_file(root.join("swapped.rs")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.join("swapped.rs")).unwrap();
        assert!(resolve_pick(&a, "A", &listing, "swapped.rs").is_err(), "a symlink out of the root");
    }

    #[test]
    fn a_pick_is_its_own_kind_of_attach() {
        assert_eq!(pick(&json!({ "paths": "/x" })).unwrap(), None);
        assert_eq!(pick(&json!({ "file": "a.rs", "session_id": "S" })).unwrap(), Some(("a.rs", "S")));
        assert!(pick(&json!({ "file": "a.rs", "session_id": "S", "paths": "/x" })).is_err(), "both forms at once");
        assert!(pick(&json!({ "file": "a.rs", "session_id": "S", "data": "AAAA" })).is_err());
        assert!(pick(&json!({ "file": "a.rs" })).is_err(), "whose listing?");
        assert!(pick(&json!({ "file": "", "session_id": "S" })).is_err());
    }

    #[test]
    fn a_large_image_is_noted_as_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let big = tmp.path().join("shot.PNG");
        std::fs::File::create(&big).unwrap().set_len(axel_acp::attach::MAX_INLINE_IMAGE_BYTES + 1).unwrap();
        assert!(inline_note(&big).is_some_and(|n| n.contains("shot.PNG")));
        let small = tmp.path().join("small.png");
        std::fs::File::create(&small).unwrap().set_len(axel_acp::attach::MAX_INLINE_IMAGE_BYTES).unwrap();
        assert_eq!(inline_note(&small), None, "exactly the limit goes inline");
        let text = tmp.path().join("big.log");
        std::fs::File::create(&text).unwrap().set_len(axel_acp::attach::MAX_INLINE_IMAGE_BYTES + 1).unwrap();
        assert_eq!(inline_note(&text), None, "not an image: always a link");
    }
}
