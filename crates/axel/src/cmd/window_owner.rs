//! Which thread Axel last named a Rex window after: one small file per
//! window, holding the thread's id, next to the database. Titles can't say
//! this (two threads may share one, and a tab name typed over a thread's
//! title becomes its title), so relabelling a tab and following a rename of
//! it both go by this record.

use std::path::{Path, PathBuf};

/// Where the records live: `windows/` beside the database.
pub fn dir() -> PathBuf {
    let db = axel_store::Store::default_path();
    db.parent().map(Path::to_path_buf).unwrap_or_default().join("windows")
}

fn file(dir: &Path, window_id: &str) -> PathBuf {
    dir.join(window_id.replace(['/', '\\'], "_"))
}

/// `thread_id` is now what `window_id` is named after.
pub fn record(dir: &Path, window_id: &str, thread_id: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(file(dir, window_id), thread_id)
}

/// The thread `window_id` was last named after, if Axel named it.
pub fn owner(dir: &Path, window_id: &str) -> Option<String> {
    let id = std::fs::read_to_string(file(dir, window_id)).ok()?;
    Some(id.trim().to_string()).filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_remembers_the_last_thread_named_on_it() {
        let dir = std::env::temp_dir().join(format!("axel-window-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // A leftover from a crashed run; absent is fine.
        let w = "window:01a1acec-19d4-704a-b377-cae3ed3ac66d";
        assert_eq!(owner(&dir, w), None);
        record(&dir, w, "thread-a").unwrap();
        record(&dir, w, "thread-b").unwrap();
        assert_eq!(owner(&dir, w).as_deref(), Some("thread-b"));
        assert_eq!(owner(&dir, "window:other"), None, "another window");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
