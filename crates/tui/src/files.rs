//! Workspace files for the composer, as a shell completes a path: Ctrl+G looks
//! files up by name, Tab on a path-shaped word (`./`, `../`, `~/`, or a `/`
//! after its first character) completes it. ↑/↓ pick, Tab or Enter attaches
//! the file as a chip (the typed word goes), Esc hides the list.
//!
//! Files come from the directory the recipient session was launched in, asked
//! of its host over the socket, so a thread with several projects searches the
//! one its agent works in. Remote recipients have no search here. Listing runs
//! on a worker thread: `git ls-files -co --exclude-standard`, so ignore rules
//! hold, or a capped walk outside a repository. Only regular files that stay
//! under the root once symlinks are resolved are offered; deleted tracked
//! paths are left out. A recipient change drops the list and anything in flight.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use axel_acp::socket::{self, Reply};
use axel_i18n::t;
use axel_store::{SessionRuntime, SessionState, Store};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;

use crate::completion::{self, Nav};
use crate::input::TextInput;
use crate::mention::MAX_ROWS;
use crate::util::fuzzy_score;

/// The most paths read from one listing.
pub(crate) const CAP: usize = 50_000;
/// How long a listing is reused before it is read again.
const REFRESH: Duration = Duration::from_secs(5);
/// The most matches kept for the list.
const MAX_SHOWN: usize = 200;

/// The files under one root, relative to it.
#[derive(Debug, Default)]
struct Listing {
    root: PathBuf,
    files: Vec<String>,
    lower: Vec<String>,
}

/// What a key did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileKey {
    /// Not the file list's key.
    Pass,
    /// The list took it (opened, moved, hid).
    Took,
    /// Ctrl+G with no local recipient to search.
    Unavailable,
    /// A file was picked: its word is gone from the input; attach this.
    Picked(PathBuf),
}

#[derive(Debug, Default)]
pub(crate) struct FileMenu {
    /// The recipient session whose launch directory is listed.
    session: Option<String>,
    listing: Option<Arc<Listing>>,
    pending: Option<Receiver<Option<Listing>>>,
    refresh_after: Option<Instant>,
    /// The start of the word whose list is open.
    opened: Option<usize>,
    selected: usize,
    /// Indexes into the listing that match the word, best first.
    shown: Vec<usize>,
    /// The word and listing `shown` was worked out for.
    shown_for: Option<(String, usize)>,
}

impl Clone for FileMenu {
    fn clone(&self) -> Self {
        Self {
            session: self.session.clone(),
            listing: self.listing.clone(),
            opened: self.opened,
            selected: self.selected,
            shown: self.shown.clone(),
            shown_for: self.shown_for.clone(),
            ..Self::default()
        }
    }
}

impl FileMenu {
    /// Follow the recipient (`session`: a live managed session on this machine,
    /// else `None`), take in a finished listing, and start a new one when the
    /// list is open or a path is being typed and the last one is old.
    pub(crate) fn refresh(&mut self, store: &Store, session: Option<String>, input: &TextInput) {
        if self.session != session {
            *self = Self { session, ..Self::default() };
        }
        if let Some(pending) = &self.pending {
            let listing = match pending.try_recv() {
                Ok(listing) => Some(listing.unwrap_or_default()),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Listing::default()),
            };
            if let Some(listing) = listing {
                self.listing = Some(Arc::new(listing));
                self.pending = None;
            }
        }
        self.update(input);
        let Some(id) = &self.session else { return };
        let wanted = self.opened.is_some() || path_shaped(&input.word_at_cursor().2);
        let now = Instant::now();
        if !wanted || self.pending.is_some() || self.refresh_after.is_some_and(|at| now < at) {
            return;
        }
        self.refresh_after = Some(now + REFRESH);
        let Some(path) = store
            .get_session(id)
            .ok()
            .flatten()
            .filter(|s| s.ended_at.is_none() && s.runtime == SessionRuntime::Managed && s.state != SessionState::Paused)
            .and_then(|s| s.socket_path)
        else {
            self.listing = Some(Arc::default());
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let listing = match socket::send(&path, &socket::Command::Workspace) {
                Ok(Reply::Workspace { cwd }) => list(&cwd),
                _ => None,
            };
            let _ = tx.send(listing);
        });
    }

    /// Whether there is a recipient to search.
    pub(crate) fn available(&self) -> bool {
        self.session.is_some()
    }

    /// Work out the matches for the word at the cursor, closing the list when
    /// the cursor has left the word it was opened on.
    pub(crate) fn update(&mut self, input: &TextInput) {
        let (at, _, word) = input.word_at_cursor();
        if self.opened.is_some_and(|open| open != at) {
            self.opened = None;
        }
        if self.opened.is_none() {
            self.shown.clear();
            self.shown_for = None;
            return;
        }
        let Some(listing) = &self.listing else { return };
        let key = (word, Arc::as_ptr(listing) as usize);
        if self.shown_for.as_ref() == Some(&key) {
            return;
        }
        // A re-read that finds the same files keeps the pick where it was.
        let shown = matches(listing, &key.0);
        if shown != self.shown {
            self.shown = shown;
            self.selected = 0;
        }
        self.shown_for = Some(key);
    }

    /// Rows the list takes under the composer.
    pub(crate) fn row_count(&self) -> usize {
        if self.opened.is_none() {
            return 0;
        }
        self.shown.len().clamp(1, MAX_ROWS)
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent, input: &mut TextInput) -> FileKey {
        self.update(input);
        let (at, end, word) = input.word_at_cursor();
        if key.code == KeyCode::Char('g') && key.modifiers == KeyModifiers::CONTROL {
            if self.opened.take().is_some() {
                return FileKey::Took;
            }
            if word.starts_with(['@', '$']) || (word.starts_with('/') && !path_shaped(&word)) {
                return FileKey::Pass;
            }
            if self.session.is_none() {
                return FileKey::Unavailable;
            }
            self.open(at, input);
            return FileKey::Took;
        }
        if self.opened.is_none() {
            if key.code != KeyCode::Tab || !key.modifiers.is_empty() || self.session.is_none() || !path_shaped(&word) {
                return FileKey::Pass;
            }
            self.open(at, input);
            if let Some(listing) = self.listing.clone() {
                match self.shown.len() {
                    0 => {
                        self.opened = None;
                        return FileKey::Pass;
                    }
                    1 => {
                        let only = self.shown[0];
                        return self.pick(&listing, only, at, end, input);
                    }
                    _ => {}
                }
            }
            return FileKey::Took;
        }
        if self.shown.is_empty() {
            return match key.code {
                KeyCode::Esc => {
                    self.opened = None;
                    FileKey::Took
                }
                KeyCode::Tab => FileKey::Took,
                _ => FileKey::Pass,
            };
        }
        match completion::nav(key, &mut self.selected, self.shown.len()) {
            Nav::Moved => FileKey::Took,
            Nav::Dismiss => {
                self.opened = None;
                FileKey::Took
            }
            Nav::Accept(i) => match self.listing.clone() {
                Some(listing) => {
                    let file = self.shown[i];
                    self.pick(&listing, file, at, end, input)
                }
                None => FileKey::Took,
            },
            Nav::Pass => FileKey::Pass,
        }
    }

    fn open(&mut self, at: usize, input: &TextInput) {
        self.opened = Some(at);
        self.selected = 0;
        self.shown_for = None;
        // A list opened now wants files now, not after the last listing ages.
        if self.pending.is_none() && self.listing.is_none() {
            self.refresh_after = None;
        }
        self.update(input);
    }

    fn pick(&mut self, listing: &Listing, file: usize, at: usize, end: usize, input: &mut TextInput) -> FileKey {
        self.opened = None;
        self.shown.clear();
        self.shown_for = None;
        match resolve(&listing.root, &listing.files[file]) {
            Some(path) => {
                input.remove_word(at, end);
                FileKey::Picked(path)
            }
            None => FileKey::Took,
        }
    }

    pub(crate) fn lines(&self, indent: usize, width: usize, rows: usize) -> Vec<Line<'static>> {
        if self.opened.is_none() {
            return Vec::new();
        }
        let labels = match &self.listing {
            None => vec![t!("searching files…").to_string()],
            Some(_) if self.shown.is_empty() => vec![t!("no matching files").to_string()],
            Some(listing) => self.shown.iter().map(|&i| format!("▧ {}", listing.files[i])).collect(),
        };
        completion::lines(labels, self.selected, indent, width, rows)
    }
}

#[cfg(test)]
impl FileMenu {
    /// A menu for `session` with these files under `root` already listed.
    pub(crate) fn loaded(session: &str, root: &Path, files: &[&str]) -> Self {
        let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        let lower = files.iter().map(|f| f.to_lowercase()).collect();
        Self {
            session: Some(session.into()),
            listing: Some(Arc::new(Listing { root: root.to_path_buf(), files, lower })),
            refresh_after: Some(Instant::now() + REFRESH),
            ..Self::default()
        }
    }
}

/// A word that looks like a path: `./`, `../` or `~/` first, or a `/` after
/// its first character (a leading `/` alone is a slash command).
fn path_shaped(word: &str) -> bool {
    word.starts_with("./") || word.starts_with("../") || word.starts_with("~/") || word.char_indices().any(|(i, c)| c == '/' && i > 0)
}

/// The root-relative prefix a path-shaped word stands for: its directory part
/// resolved (`~`, absolute, else from the root; symlinks and `..` followed),
/// then the partial name. `None` when that directory is not under the root.
fn relative_prefix(word: &str, root: &Path) -> Option<String> {
    let slash = word.rfind('/')?;
    let (dir, partial) = (&word[..=slash], &word[slash + 1..]);
    let dir = match dir.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()?.join(rest),
        None => root.join(dir),
    };
    let dir = dir.canonicalize().ok()?;
    let rel = dir.strip_prefix(root).ok()?.to_str()?;
    Some(if rel.is_empty() { partial.to_string() } else { format!("{rel}/{partial}") })
}

/// Files matching `word`, best first. A path-shaped word matches files under
/// the path it names; any other word looks files up by name: names starting
/// with it, then names containing it, then paths containing it, then fuzzy.
fn matches(listing: &Listing, word: &str) -> Vec<usize> {
    if path_shaped(word) {
        let Some(prefix) = relative_prefix(word, &listing.root) else { return Vec::new() };
        return listing.files.iter().enumerate().filter(|(_, f)| f.starts_with(&prefix)).map(|(i, _)| i).take(MAX_SHOWN).collect();
    }
    if word.is_empty() {
        return (0..listing.files.len().min(MAX_SHOWN)).collect();
    }
    let q = word.to_lowercase();
    let mut scored: Vec<(u8, u32, usize, usize)> = listing
        .lower
        .iter()
        .enumerate()
        .filter_map(|(i, path)| {
            let name = path.rsplit('/').next().unwrap_or(path);
            let tier = if name.starts_with(&q) {
                (0, 0)
            } else if name.contains(&q) {
                (1, 0)
            } else if path.contains(&q) {
                (2, 0)
            } else {
                (3, u32::MAX - fuzzy_score(&q, path)?)
            };
            Some((tier.0, tier.1, path.len(), i))
        })
        .collect();
    scored.sort_unstable();
    scored.into_iter().take(MAX_SHOWN).map(|(.., i)| i).collect()
}

/// The canonical absolute path of `rel`, when it is still a regular file
/// under `root`.
fn resolve(root: &Path, rel: &str) -> Option<PathBuf> {
    let real = root.join(rel).canonicalize().ok()?;
    (real.starts_with(root) && real.is_file()).then_some(real)
}

/// Whether `rel` belongs in the list: a regular file, or a symlink to one
/// under `root`. Git does not descend into symlinked directories, so only the
/// last component can be a link.
fn keep(root: &Path, rel: &str) -> bool {
    match root.join(rel).symlink_metadata() {
        Ok(meta) if meta.is_file() => true,
        Ok(meta) if meta.is_symlink() => resolve(root, rel).is_some(),
        // Deleted tracked paths, directories (submodules), sockets.
        _ => false,
    }
}

/// The files under `dir`, after resolving it.
fn list(dir: &Path) -> Option<Listing> {
    let root = dir.canonicalize().ok()?;
    let files = git_files(&root, CAP).unwrap_or_else(|| walk(&root));
    let lower = files.iter().map(|f| f.to_lowercase()).collect();
    Some(Listing { root, files, lower })
}

/// Tracked and untracked, not ignored, files from git: `None` outside a
/// repository or without git. Stops reading at `cap` paths.
fn git_files(root: &Path, cap: usize) -> Option<Vec<String>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut reader = BufReader::new(child.stdout.take()?);
    let (mut files, mut buf, mut read) = (Vec::new(), Vec::new(), 0);
    while read < cap {
        buf.clear();
        match reader.read_until(0, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => read += 1,
        }
        if buf.last() == Some(&0) {
            buf.pop();
        }
        let Ok(rel) = std::str::from_utf8(&buf) else { continue };
        // An unmerged path is listed once per stage.
        if files.last().is_some_and(|last: &String| last == rel) {
            continue;
        }
        if keep(root, rel) {
            files.push(rel.to_string());
        }
    }
    let capped = read >= cap;
    if capped {
        let _ = child.kill();
    }
    drop(reader);
    let status = child.wait().ok()?;
    (capped || status.success()).then_some(files)
}

/// Files under `root` outside git: hidden entries skipped, symlinked
/// directories not followed, at most [`CAP`] entries looked at.
fn walk(root: &Path) -> Vec<String> {
    let (mut files, mut dirs, mut seen) = (Vec::new(), vec![root.to_path_buf()], 0);
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > CAP {
                files.sort();
                return files;
            }
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Some(rel) = path.strip_prefix(root).ok().and_then(Path::to_str) else { continue };
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(path.clone()),
                Ok(_) if keep(root, rel) => files.push(rel.to_string()),
                _ => {}
            }
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_g() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)
    }

    fn git(dir: &Path, args: &[&str]) -> bool {
        Command::new("git").arg("-C").arg(dir).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    fn write(root: &Path, rel: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, rel).unwrap();
    }

    fn loaded(root: &Path, files: &[&str]) -> FileMenu {
        FileMenu::loaded("S1", root, files)
    }

    fn shown(menu: &FileMenu) -> Vec<String> {
        let listing = menu.listing.as_ref().unwrap();
        menu.shown.iter().map(|&i| listing.files[i].clone()).collect()
    }

    #[test]
    fn git_listing_respects_ignores_and_drops_deleted_and_escaping_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir(&root).unwrap();
        if !git(&root, &["init", "-q"]) {
            eprintln!("no git here; skipping");
            return;
        }
        write(&root, ".gitignore");
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        for f in ["src/main.rs", "notes/meeting notes.md", "target/out.bin", "debug.log", "gone.txt"] {
            write(&root, f);
        }
        write(tmp.path(), "secret.txt");
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), root.join("outside")).unwrap();
        std::os::unix::fs::symlink(root.join("src/main.rs"), root.join("inside")).unwrap();
        assert!(git(&root, &["add", "-A"]));
        fs::remove_file(root.join("gone.txt")).unwrap();

        let listing = list(&root).unwrap();
        assert_eq!(listing.root, root.canonicalize().unwrap());
        assert_eq!(listing.files, [".gitignore", "inside", "notes/meeting notes.md", "src/main.rs"]);
    }

    #[test]
    fn outside_git_a_walk_skips_hidden_entries() {
        let tmp = tempfile::tempdir().unwrap();
        for f in ["a.txt", "dir/b c.txt", ".hidden/x", ".env"] {
            write(tmp.path(), f);
        }
        assert_eq!(walk(&tmp.path().canonicalize().unwrap()), ["a.txt", "dir/b c.txt"]);
    }

    #[test]
    fn names_starting_with_the_word_rank_first() {
        let tmp = tempfile::tempdir().unwrap();
        let mut menu = loaded(tmp.path(), &["docs/DESIGN.md", "crates/tui/src/main_view.rs", "src/main.rs", "README.md", "a/mxaxixn.rs"]);
        let mut input = TextInput::with_text("see main");
        assert_eq!(menu.handle_key(ctrl_g(), &mut input), FileKey::Took);
        assert_eq!(shown(&menu), ["src/main.rs", "crates/tui/src/main_view.rs", "a/mxaxixn.rs"]);
        assert_eq!(menu.row_count(), 3);
        assert_eq!(menu.lines(2, 40, 5).len(), 3);
        input.insert_char('_');
        menu.update(&input);
        assert_eq!(shown(&menu), ["crates/tui/src/main_view.rs"]);
        assert_eq!(menu.handle_key(ctrl_g(), &mut input), FileKey::Took, "^G again hides it");
        assert_eq!(menu.row_count(), 0);
    }

    #[test]
    fn picking_removes_the_word_and_gives_the_canonical_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root, "notes/meeting notes.md");
        write(&root, "notes/todo.md");
        let mut menu = loaded(&root, &["notes/meeting notes.md", "notes/todo.md"]);
        let mut input = TextInput::with_text("read meet please");
        for _ in " please".chars() {
            input.left();
        }
        assert_eq!(menu.handle_key(ctrl_g(), &mut input), FileKey::Took);
        assert_eq!(menu.handle_key(key(KeyCode::Enter), &mut input), FileKey::Picked(root.join("notes/meeting notes.md")));
        assert_eq!(input.text(), "read please");
        assert_eq!(menu.row_count(), 0);
        input.undo();
        assert_eq!(input.text(), "read meet please", "the removal is one undo step");
    }

    #[test]
    fn tab_completes_a_path_like_a_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for f in ["src/main.rs", "src/lib.rs", "docs/a.md"] {
            write(&root, f);
        }
        let mut menu = loaded(&root, &["docs/a.md", "src/lib.rs", "src/main.rs"]);
        let mut input = TextInput::with_text("fix ./src/ma");
        assert_eq!(menu.handle_key(key(KeyCode::Tab), &mut input), FileKey::Picked(root.join("src/main.rs")), "one match: no list");
        assert_eq!(input.text(), "fix ");

        let mut input = TextInput::with_text("fix src/");
        assert_eq!(menu.handle_key(key(KeyCode::Tab), &mut input), FileKey::Took);
        assert_eq!(shown(&menu), ["src/lib.rs", "src/main.rs"]);
        assert_eq!(menu.handle_key(key(KeyCode::Down), &mut input), FileKey::Took);
        assert_eq!(menu.handle_key(key(KeyCode::Tab), &mut input), FileKey::Picked(root.join("src/main.rs")));

        let mut input = TextInput::with_text("docs/../src/l");
        assert_eq!(menu.handle_key(key(KeyCode::Tab), &mut input), FileKey::Picked(root.join("src/lib.rs")), "`..` is followed");
    }

    #[test]
    fn paths_outside_the_root_and_other_words_are_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        write(&root, "src/main.rs");
        let root = root.canonicalize().unwrap();
        write(tmp.path(), "other/file.rs");
        let mut menu = loaded(&root, &["src/main.rs"]);
        for text in ["../other/f", "/etc/pass", "plain", "@nova", "/review"] {
            let mut input = TextInput::with_text(text);
            assert_eq!(menu.handle_key(key(KeyCode::Tab), &mut input), FileKey::Pass, "{text}");
            assert_eq!(input.text(), text);
        }
        for text in ["@nova", "$skill", "/review"] {
            let mut input = TextInput::with_text(text);
            assert_eq!(menu.handle_key(ctrl_g(), &mut input), FileKey::Pass, "{text}");
        }
        let abs = format!("{}/sr", root.display());
        let mut input = TextInput::with_text(&abs);
        assert_eq!(menu.handle_key(key(KeyCode::Tab), &mut input), FileKey::Picked(root.join("src/main.rs")), "an absolute path inside the root");
    }

    #[test]
    fn a_file_gone_since_listing_is_not_attached() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut menu = loaded(&root, &["gone.md"]);
        let mut input = TextInput::with_text("gone");
        menu.handle_key(ctrl_g(), &mut input);
        assert_eq!(menu.handle_key(key(KeyCode::Enter), &mut input), FileKey::Took);
        assert_eq!(input.text(), "gone");
    }

    #[test]
    fn no_recipient_means_no_search() {
        let mut menu = FileMenu::default();
        let mut input = TextInput::with_text("src/ma");
        assert_eq!(menu.handle_key(ctrl_g(), &mut input), FileKey::Unavailable);
        assert_eq!(menu.handle_key(key(KeyCode::Tab), &mut input), FileKey::Pass);
        assert!(!menu.available());
    }

    #[test]
    fn a_list_opened_before_files_arrive_says_so_and_fills_in() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut menu = FileMenu { session: Some("S1".into()), pending: Some(rx), refresh_after: Some(Instant::now() + REFRESH), ..FileMenu::default() };
        let mut input = TextInput::with_text("ma");
        assert_eq!(menu.handle_key(ctrl_g(), &mut input), FileKey::Took);
        assert_eq!(menu.row_count(), 1);
        assert!(menu.lines(0, 40, 5)[0].spans[1].content.contains("searching"));
        assert_eq!(menu.handle_key(key(KeyCode::Enter), &mut input), FileKey::Pass, "Enter still sends");
        tx.send(Some(Listing { root: tmp.path().into(), files: vec!["main.rs".into()], lower: vec!["main.rs".into()] })).unwrap();
        let store = Store::open_memory().unwrap();
        menu.refresh(&store, Some("S1".into()), &input);
        assert_eq!(shown(&menu), ["main.rs"]);
        assert!(menu.pending.is_none());
    }

    #[test]
    fn a_recipient_switch_drops_the_list_and_the_search_in_flight() {
        let (tx, rx) = mpsc::channel();
        let mut menu = FileMenu { session: Some("claude".into()), pending: Some(rx), refresh_after: Some(Instant::now() + REFRESH), ..FileMenu::default() };
        let mut input = TextInput::with_text("ma");
        assert_eq!(menu.handle_key(ctrl_g(), &mut input), FileKey::Took);
        let store = Store::open_memory().unwrap();
        menu.refresh(&store, Some("codex".into()), &input);
        assert!(tx.send(Some(Listing::default())).is_err(), "the old search's answer has nowhere to go");
        assert_eq!(menu.row_count(), 0);
        assert!(menu.listing.is_none());
        assert_eq!(menu.session.as_deref(), Some("codex"));
        // A remote recipient (no local session) turns it off.
        menu.refresh(&store, None, &input);
        assert!(!menu.available());
    }

    #[test]
    fn the_listing_stops_at_the_cap_while_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        if !git(&root, &["init", "-q"]) {
            return;
        }
        for i in 0..20 {
            write(&root, &format!("f{i:02}"));
        }
        assert_eq!(git_files(&root, 5).unwrap(), ["f00", "f01", "f02", "f03", "f04"]);
        assert_eq!(git_files(&root, CAP).unwrap().len(), 20);
    }

    #[test]
    fn the_cursor_leaving_the_word_closes_the_list() {
        let tmp = tempfile::tempdir().unwrap();
        let mut menu = loaded(tmp.path(), &["main.rs"]);
        let mut input = TextInput::with_text("ma");
        menu.handle_key(ctrl_g(), &mut input);
        assert_eq!(menu.row_count(), 1);
        input.insert_char(' ');
        menu.update(&input);
        assert_eq!(menu.row_count(), 0);
    }
}
