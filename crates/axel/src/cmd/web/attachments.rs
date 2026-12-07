//! Attachments from terminal path pastes and browser image drops.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::Engine;
use serde_json::{Value, json};

/// Enough for a handful of screenshots, without an unbounded prompt payload.
pub const COUNT_MAX: usize = 8;
/// Screenshots and camera images fit; larger files need an explicit resize.
const FILE_BYTES_MAX: u64 = 10 * 1024 * 1024;
/// Eight long local paths fit without parsing arbitrary pasted documents.
const PATH_TEXT_BYTES_MAX: usize = 8192;

pub fn attach(body: &Value) -> Result<Value> {
    let paths = if let Some(text) = body["paths"].as_str() {
        ensure!(text.len() <= PATH_TEXT_BYTES_MAX, "too many file paths");
        let paths = axel_tui::attach::parse_dropped_paths(text).context("drop existing files to attach them")?;
        validate(paths)?
    } else {
        vec![upload(body)?]
    };
    Ok(reply(&paths))
}

/// Attach a file the server found itself (a workspace pick): checked as a
/// dropped path is.
pub fn attach_found(path: PathBuf) -> Result<Value> {
    Ok(reply(&validate(vec![path])?))
}

fn reply(paths: &[PathBuf]) -> Value {
    json!({ "attachments": paths.iter().map(|p| json!({
        "path": p, "name": p.file_name().map(|n| n.to_string_lossy()),
    })).collect::<Vec<_>>() })
}

pub fn from_message(body: &Value) -> Result<Vec<PathBuf>> {
    let Some(value) = body.get("attachments") else { return Ok(Vec::new()) };
    let array = value.as_array().context("attachments must be file paths")?;
    ensure!(array.len() <= COUNT_MAX, "at most {COUNT_MAX} attachments");
    let paths = array.iter().map(|v| {
        let text = v.as_str().context("an attachment must be a file path")?;
        ensure!(text.len() <= PATH_TEXT_BYTES_MAX, "file path is too long");
        Ok(PathBuf::from(text))
    }).collect::<Result<Vec<_>>>()?;
    validate(paths)
}

fn validate(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    ensure!(paths.len() <= COUNT_MAX, "at most {COUNT_MAX} attachments");
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        ensure!(path.is_absolute(), "attachment paths must be absolute");
        let path = path.canonicalize().context("attachment no longer exists")?;
        let metadata = path.metadata().context("reading attachment")?;
        ensure!(metadata.is_file(), "attach a file, not a directory");
        ensure!(metadata.len() <= FILE_BYTES_MAX, "attachments must be 10 MiB or smaller");
        if !out.contains(&path) { out.push(path); }
    }
    assert!(out.len() <= COUNT_MAX);
    Ok(out)
}

fn upload(body: &Value) -> Result<PathBuf> {
    upload_at(body, &staging_dir())
}

/// `~/.axel/attachments`: where browser uploads and clipboard pastes are staged.
pub fn staging_dir() -> PathBuf {
    crate::paths::home().join("attachments")
}

/// How often a draft's staged images get their lease refreshed; far below the week `axel gc` waits.
const HOLD_EVERY: Duration = Duration::from_secs(3600);
/// Attach replies the page has not reported back yet are kept up to this many;
/// a report replaces the list, and nothing held is ever evicted.
const HELD_MAX: usize = 4 * COUNT_MAX;

/// The staged images the page's draft holds: what the page last reported
/// (`/api/draft`, after every attach and chip removal), plus attach replies
/// since, less what a send delivered.  While the pane is open their mtime is
/// refreshed, so `axel gc` leaves them alone.
#[derive(Default)]
pub struct DraftHold {
    paths: Vec<PathBuf>,
    at: Option<Instant>,
    /// The generation given to the newest page load ([`DraftHold::new_page`]).
    generation: u64,
    /// The number of the newest report taken in from that page load.
    seq: Option<u64>,
}

impl DraftHold {
    /// Take in the paths of an `/api/attach` reply.
    pub fn attached(&mut self, reply: &Value) {
        let paths = reply["attachments"].as_array().into_iter().flatten().filter_map(|a| a["path"].as_str());
        for path in paths.map(PathBuf::from) {
            if !self.paths.contains(&path) && self.paths.len() < HELD_MAX {
                self.paths.push(path);
            }
        }
        self.at = None;
        assert!(self.paths.len() <= HELD_MAX);
    }

    /// A page load starts: its generation, which supersedes every earlier
    /// one, so a report still on its way from an older page is ignored.
    pub fn new_page(&mut self) -> u64 {
        self.generation += 1;
        self.seq = None;
        self.generation
    }

    /// What the page's draft holds now (at most [`COUNT_MAX`], validated), as
    /// report `seq` of page load `generation`.  The page does not wait for
    /// one report before the next, so a report from a superseded (or never
    /// given) generation, or not newer than the last taken in, is ignored.
    pub fn draft(&mut self, generation: u64, seq: u64, paths: Vec<PathBuf>) {
        assert!(paths.len() <= COUNT_MAX);
        if generation != self.generation || self.seq.is_some_and(|last| last >= seq) {
            return;
        }
        self.seq = Some(seq);
        let added = paths.iter().any(|p| !self.paths.contains(p));
        self.paths = paths;
        if added {
            self.at = None;
        }
    }

    /// After a successful send only: the store's reference holds them now.
    pub fn sent(&mut self, paths: &[PathBuf]) {
        self.paths.retain(|p| !paths.contains(p));
    }

    /// Refresh the lease when it is due.
    pub fn refresh(&mut self, directory: &Path) {
        if self.paths.is_empty() || self.at.is_some_and(|at| at.elapsed() < HOLD_EVERY) {
            return;
        }
        axel_acp::attach::hold_staged(&self.paths, directory);
        self.at = Some(Instant::now());
    }
}

/// Send `files` with `send`; only once it succeeded does the store's
/// reference hold them, so only then does the draft release their lease.
/// A failed send keeps its chips in the page, and so their lease.
pub fn deliver(held: &std::sync::Mutex<DraftHold>, files: &[PathBuf], send: impl FnOnce() -> Result<Value>) -> Result<Value> {
    let reply = send()?;
    if let Ok(mut held) = held.lock() {
        held.sent(files);
    }
    Ok(reply)
}

fn upload_at(body: &Value, directory: &Path) -> Result<PathBuf> {
    let data = body["data"].as_str().context("which image?")?;
    ensure!(data.len() <= FILE_BYTES_MAX as usize * 4 / 3 + 4, "image must be 10 MiB or smaller");
    let bytes = base64::engine::general_purpose::STANDARD.decode(data).context("invalid image encoding")?;
    ensure!(bytes.len() as u64 <= FILE_BYTES_MAX, "image must be 10 MiB or smaller");
    axel_acp::attach::stage_image(&bytes, directory, FILE_BYTES_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_drops_are_canonicalized_and_bad_attachments_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("image with spaces.png");
        std::fs::write(&path, b"image").unwrap();
        let result = attach(&json!({ "paths": format!("'{}'", path.display()) })).unwrap();
        assert_eq!(result["attachments"][0]["path"], json!(path.canonicalize().unwrap()));
        assert_eq!(from_message(&json!({ "attachments": [path, path] })).unwrap().len(), 1);
        assert!(from_message(&json!({ "attachments": [directory.path()] })).is_err());
        assert!(from_message(&json!({ "attachments": ["/a/missing/file"] })).is_err());
        assert!(from_message(&json!({ "attachments": vec!["/x"; COUNT_MAX + 1] })).is_err());
        assert!(from_message(&json!({ "attachments": "not an array" })).is_err());
        assert!(attach(&json!({ "paths": "ordinary text" })).is_err());
    }

    #[test]
    fn image_uploads_use_generated_names_and_reject_bad_or_oversized_data() {
        let directory = tempfile::tempdir().unwrap();
        let bytes = b"\x89PNG\r\n\x1a\n";
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let body = json!({ "name": "../../outside.png", "data": encoded });
        let path = upload_at(&body, directory.path()).unwrap();
        assert_eq!(path.parent(), Some(directory.path()));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(upload_at(&json!({ "data": "!" }), directory.path()).is_err());
        assert!(upload_at(&json!({ "data": "aGVsbG8=" }), directory.path()).is_err());
        let large = directory.path().join("too-large.png");
        std::fs::File::create(&large).unwrap().set_len(FILE_BYTES_MAX + 1).unwrap();
        assert!(from_message(&json!({ "attachments": [large] })).is_err());
    }

    #[test]
    fn a_draft_holds_what_it_attached_until_it_is_sent() {
        let directory = tempfile::tempdir().unwrap();
        let staged = axel_acp::attach::stage_image(b"GIF89a", directory.path(), 100).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let age = || std::fs::File::options().append(true).open(&staged).unwrap().set_modified(old).unwrap();
        let mtime = || std::fs::metadata(&staged).unwrap().modified().unwrap();
        let mut held = DraftHold::default();
        held.attached(&json!({ "attachments": [{ "path": staged, "name": "image.gif" }] }));
        age();
        held.refresh(directory.path());
        assert!(mtime() > old, "the lease was refreshed");
        age();
        held.refresh(directory.path());
        assert_eq!(mtime(), old, "at most once an hour");
        held.sent(std::slice::from_ref(&staged));
        held.at = None;
        held.refresh(directory.path());
        assert_eq!(mtime(), old, "a sent image is the store's to hold");
        // A failed send keeps the lease; a successful one releases it.
        let lease = std::sync::Mutex::new(DraftHold::default());
        let g = lease.lock().unwrap().new_page();
        lease.lock().unwrap().draft(g, 1, vec![staged.clone()]);
        assert!(deliver(&lease, std::slice::from_ref(&staged), || anyhow::bail!("no agent")).is_err());
        assert_eq!(lease.lock().unwrap().paths, std::slice::from_ref(&staged));
        assert_eq!(deliver(&lease, std::slice::from_ref(&staged), || Ok(json!({ "ok": true }))).unwrap(), json!({ "ok": true }));
        assert!(lease.lock().unwrap().paths.is_empty());
        // A chip added and removed over and over never pushes out the one kept.
        let kept = PathBuf::from("/x/image-kept.png");
        let p = held.new_page();
        held.draft(p, 2, vec![kept.clone()]);
        for i in 0..HELD_MAX * 3 {
            let other = format!("/x/image-{i}.png");
            held.attached(&json!({ "attachments": [{ "path": other }] }));
            let seq = 3 + 2 * i as u64;
            held.draft(p, seq, vec![kept.clone(), PathBuf::from(&other)]);
            held.draft(p, seq + 1, vec![kept.clone()]);
        }
        assert_eq!(held.paths, std::slice::from_ref(&kept));
        // Reports that arrive out of order: the older one is ignored.
        let b = PathBuf::from("/x/image-b.png");
        let mut held = DraftHold::default();
        let p = held.new_page();
        held.draft(p, 2, vec![b.clone()]);
        held.draft(p, 1, vec![]);
        assert_eq!(held.paths, std::slice::from_ref(&b), "a stale empty report keeps B held");
        held.draft(p, 2, vec![]);
        assert_eq!(held.paths, std::slice::from_ref(&b), "a repeated number is stale too");
        // p:1, then a reload q:1 [B], then p's delayed p:2 []: the old page's report is ignored.
        let mut held = DraftHold::default();
        let p = held.new_page();
        held.draft(p, 1, vec![kept.clone()]);
        let q = held.new_page();
        held.draft(q, 1, vec![b.clone()]);
        held.draft(p, 2, vec![]);
        assert_eq!(held.paths, std::slice::from_ref(&b), "a superseded page cannot drop B");
        held.draft(q + 1, 1, vec![]);
        assert_eq!(held.paths, std::slice::from_ref(&b), "nor a generation never given");
        held.draft(q, 2, vec![kept.clone()]);
        // Unreported attach replies stop at the cap without evicting anything.
        for i in 0..HELD_MAX * 2 {
            held.attached(&json!({ "attachments": [{ "path": format!("/y/image-{i}.png") }] }));
        }
        assert_eq!(held.paths.len(), HELD_MAX);
        assert_eq!(held.paths[0], kept);
    }
}
