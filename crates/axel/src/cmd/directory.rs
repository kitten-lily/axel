//! Open the thread's current workspace with the host's desktop file manager.
use std::{path::Path, process::{Command, Stdio}, time::{Duration, Instant}};
use anyhow::{Context, Result, bail};
use axel_i18n::t;

// Desktop dispatch should finish promptly; a broken handler must not freeze the TUI.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn open(ctx: &super::Ctx, thread: &str) -> Result<()> {
    let directory = super::links::thread_dir(ctx, thread)
        .map(Ok).unwrap_or_else(std::env::current_dir)
        .context(t!("reading the thread's working directory"))?;
    let directory = directory.canonicalize().context(t!("reading the thread's working directory"))?;
    if !directory.is_dir() { bail!("{}", t!("The thread directory is unavailable.")); }
    let mut command = command(&directory);
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().context(t!("opening the thread directory"))?;
    let deadline = Instant::now() + OPEN_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().context(t!("opening the thread directory"))? {
            if status.success() { return Ok(()); }
            bail!("{}", t!("The file manager could not open the thread directory."));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    child.kill().context(t!("stopping the file manager launcher"))?;
    child.wait().context(t!("stopping the file manager launcher"))?;
    bail!("{}", t!("The file manager launcher timed out."))
}

fn command(directory: &Path) -> Command {
    assert!(directory.is_absolute(), "native opener receives an absolute directory");
    let program = if cfg!(target_os = "macos") { "/usr/bin/open" }
        else if cfg!(target_os = "windows") { "explorer.exe" }
        else { "xdg-open" };
    let mut command = Command::new(program);
    command.arg(directory);
    debug_assert_eq!(command.get_args().count(), 1);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_is_one_literal_argument() {
        let path = std::env::temp_dir().join("work tree; $(touch nope)");
        let command = command(&path);
        assert_eq!(command.get_args().collect::<Vec<_>>(), vec![path.as_os_str()]);
    }
    #[test]
    fn directory_follows_worktree_and_falls_back_when_removed() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let worktree = temp.path().join("worktree");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        let ctx = super::super::Ctx {
            store: axel_store::Store::open_memory().unwrap(),
            keystore: axel_identity::Keystore::open_at(temp.path().join("keys.json"), false).unwrap(),
            rex: None,
        };
        let owner = ctx.owner().unwrap();
        let thread = ctx.store.create_thread(&owner, "directory", "test", None).unwrap();
        let workspace = axel_store::ThreadWorkspace {
            kind: axel_store::WorkspaceKind::Worktree,
            branch: Some("feature".into()), worktree_path: Some(worktree.clone()),
        };
        ctx.store.attach_project(&owner, &thread.id, None, &project, &workspace).unwrap();
        assert_eq!(super::super::links::thread_dir(&ctx, &thread.id), Some(worktree.clone()));
        std::fs::remove_dir(&worktree).unwrap();
        assert_eq!(super::super::links::thread_dir(&ctx, &thread.id), Some(project));
    }

}
