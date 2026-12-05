//! Thin git helpers (shelling out to `git`): repo root, current branch, worktrees.
//! Ported from Axel v1 `git.rs` without the isolated-worktree squash/cherry-pick flow.

use std::{
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::{Error, config::AXEL_MD};

fn run_git<I, S>(dir: &Path, args: I) -> Result<String, Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let output = Command::new("git")
        .args(&args)
        .current_dir(dir)
        .output()
        .map_err(|e| Error::Git(format!("failed to run git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let shown: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        return Err(Error::Git(if stderr.is_empty() {
            format!("`git {}` failed", shown.join(" "))
        } else {
            stderr
        }));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Whether a `git` executable is on `PATH`.
pub fn is_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Top-level directory of the repository (or worktree) containing `dir`.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    run_git(dir, ["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
}

/// Current branch name. `None` outside a repository or when `HEAD` is detached.
pub fn current_branch(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    run_git(dir, ["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|branch| !branch.is_empty() && branch != "HEAD")
}

/// Commit hash of `HEAD`.
pub fn head(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    run_git(dir, ["rev-parse", "HEAD"])
        .ok()
        .filter(|h| !h.is_empty())
}

/// Whether `branch` exists locally.
pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    run_git(
        repo,
        [
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
}

/// Find the configured upstream first, then origin, then the remaining remotes.
fn remote_branch(repo: &Path, branch: &str, on_fetch: FetchProgress<'_>) -> Option<String> {
    let remotes = run_git(repo, ["remote"]).ok()?;
    let upstream = run_git(repo, ["config", "--get", &format!("branch.{branch}.remote")])
        .ok()
        .filter(|remote| remotes.lines().any(|name| name == remote))
        .zip(run_git(repo, ["config", "--get", &format!("branch.{branch}.merge")]).ok());
    let mut candidates = Vec::new();
    if let Some((remote, merge)) = &upstream
        && let Some(upstream_branch) = merge.strip_prefix("refs/heads/")
    {
        candidates.push((remote.as_str(), upstream_branch));
    }
    if remotes.lines().any(|remote| remote == "origin") && !candidates.contains(&("origin", branch)) {
        candidates.push(("origin", branch));
    }
    for remote in remotes.lines() {
        if !candidates.contains(&(remote, branch)) {
            candidates.push((remote, branch));
        }
    }

    for &(remote, branch) in &candidates {
        let tracking = format!("refs/remotes/{remote}/{branch}");
        if run_git(repo, ["show-ref", "--verify", "--quiet", &tracking]).is_ok() {
            return Some(tracking);
        }
    }
    let on_fetch = on_fetch?;
    for (remote, branch) in candidates {
        let tracking = format!("refs/remotes/{remote}/{branch}");
        on_fetch(remote, branch);
        if fetch_branch(repo, remote, branch, &tracking) {
            return Some(tracking);
        }
    }
    None
}

/// All worktrees of the repository as `(path, branch)`. A detached worktree reports
/// `"HEAD"`; a bare entry reports `""`.
pub fn list_worktrees(repo: &Path) -> Result<Vec<(PathBuf, String)>, Error> {
    let out = run_git(repo, ["worktree", "list", "--porcelain"])?;
    let mut worktrees = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;

    let mut flush = |path: &mut Option<PathBuf>, branch: &mut Option<String>| {
        if let Some(p) = path.take() {
            worktrees.push((p, branch.take().unwrap_or_default()));
        }
    };

    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            flush(&mut path, &mut branch);
            path = Some(PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        } else if line == "detached" {
            branch = Some("HEAD".to_string());
        }
    }
    flush(&mut path, &mut branch);
    Ok(worktrees)
}

/// The longest branch [`suggest_branch`] makes, in characters: long enough to keep a
/// title's gist, short enough to read in a prompt and to keep worktree paths short.
const BRANCH_CHARS_MAX: usize = 60;

/// Turn a thread title into a branch name: `Fix the Login Bug!` -> `fix-the-login-bug`.
pub fn suggest_branch(title: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if c == '/' || c == '.' {
            if !last_dash {
                out.push(c);
                last_dash = false;
            }
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '/' || c == '.');
    if trimmed.is_empty() {
        "work".to_string()
    } else {
        trimmed
            .chars()
            .take(BRANCH_CHARS_MAX)
            .collect::<String>()
            .trim_end_matches('-')
            .to_string()
    }
}

/// Conventional worktree location: a sibling of the repo named `<repo>-<branch>` with
/// path separators in the branch replaced by `-`.
pub fn default_worktree_path(repo_root: &Path, branch: &str) -> PathBuf {
    let name = repo_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    let parent = repo_root.parent().unwrap_or(repo_root);
    parent.join(format!("{name}-{}", branch.replace(['/', '\\'], "-")))
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Make sure a worktree for `branch` exists and return its path.
///
/// - If a worktree is already checked out on `branch`, its path is returned (even if it
///   is not `dest`).
/// - Otherwise a worktree is added at `dest`: on the existing local branch, tracking a
///   remote branch of that name, or on a new branch forked from the repo's `HEAD`.
/// - `AXEL.md` from the repo root is symlinked into the worktree when the worktree has
///   none (e.g. it is untracked).
///
/// A relative `dest` is resolved against the current directory.
pub fn ensure_worktree(repo: &Path, branch: &str, dest: &Path) -> Result<PathBuf, Error> {
    ensure_worktree_inner(repo, branch, dest, None)
}

/// Restore a worktree from an existing branch, fetching it if needed.
pub fn restore_worktree(repo: &Path, branch: &str, dest: &Path) -> Result<PathBuf, Error> {
    restore_worktree_with_progress(repo, branch, dest, |_, _| {})
}

/// Restore a worktree and call `on_fetch(remote, branch)` before each fetch.
pub fn restore_worktree_with_progress(
    repo: &Path,
    branch: &str,
    dest: &Path,
    mut on_fetch: impl FnMut(&str, &str),
) -> Result<PathBuf, Error> {
    ensure_worktree_inner(repo, branch, dest, Some(&mut on_fetch))
}

type FetchProgress<'a> = Option<&'a mut dyn FnMut(&str, &str)>;

fn ensure_worktree_inner(repo: &Path, branch: &str, dest: &Path, on_fetch: FetchProgress<'_>) -> Result<PathBuf, Error> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err(Error::Invalid("branch name is empty".into()));
    }
    run_git(repo, ["check-ref-format", &format!("refs/heads/{branch}")])?;
    let root = repo_root(repo)
        .ok_or_else(|| Error::Git(format!("{} is not inside a git repository", repo.display())))?;
    let dest = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| Error::io(dest, e))?
            .join(dest)
    };

    let mut worktrees = list_worktrees(&root)?;
    if let Some((path, _)) = worktrees.iter().find(|(_, b)| b == branch) {
        if path.exists() {
            return Ok(path.clone());
        }
        run_git(&root, ["worktree", "prune"])?;
        worktrees = list_worktrees(&root)?;
    }

    check_dest_is_free(&worktrees, &dest)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    add_worktree(&root, branch, &dest, on_fetch)?;
    link_manifest(&root, &dest);
    Ok(dest)
}

/// Refuse a `dest` that is already a worktree, or a directory with something in it.
fn check_dest_is_free(worktrees: &[(PathBuf, String)], dest: &Path) -> Result<(), Error> {
    if let Some((path, b)) = worktrees.iter().find(|(p, _)| same_path(p, dest)) {
        return Err(Error::Git(format!(
            "{} is already a worktree on branch `{b}`",
            path.display()
        )));
    }
    if dest.exists() {
        // A directory that can't be listed counts as not empty: never build on top of
        // what we can't see.
        let empty = fs::read_dir(dest)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
        if !empty {
            return Err(Error::Git(format!(
                "{} already exists and is not empty",
                dest.display()
            )));
        }
    }
    Ok(())
}

/// `git worktree add` at `dest`: on the local `branch` when it exists, else tracking
/// a remote branch of that name, else on a new branch forked from `HEAD`.
fn add_worktree(root: &Path, branch: &str, dest: &Path, on_fetch: FetchProgress<'_>) -> Result<(), Error> {
    let create_branch = on_fetch.is_none();
    let dest_arg = dest.as_os_str();
    if branch_exists(root, branch) {
        run_git(
            root,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                dest_arg,
                OsStr::new(branch),
            ],
        )?;
    } else if let Some(remote) = remote_branch(root, branch, on_fetch) {
        run_git(
            root,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--track"),
                OsStr::new("-b"),
                OsStr::new(branch),
                dest_arg,
                OsStr::new(&remote),
            ],
        )?;
    } else if create_branch {
        run_git(
            root,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new(branch),
                dest_arg,
                OsStr::new("HEAD"),
            ],
        )?;
    } else {
        return Err(Error::Git(format!("branch `{branch}` is unavailable locally or from configured remotes")));
    }
    Ok(())
}

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const FETCH_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Fetch only the requested branch without changing the configured refspec.
fn fetch_branch(root: &Path, remote: &str, branch: &str, tracking: &str) -> bool {
    let refspec = format!("refs/heads/{branch}:{tracking}");
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "false")
        .args([
            "-c", "credential.interactive=false",
            "-c", "http.lowSpeedLimit=1",
            "-c", "http.lowSpeedTime=10",
            "fetch", "--no-tags", "--", remote, &refspec,
        ]);
    if std::env::var_os("GIT_SSH_COMMAND").is_none()
        && std::env::var_os("GIT_SSH").is_none()
        && run_git(root, ["config", "--get", "core.sshCommand"]).is_err()
    {
        command.env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=2",
        );
    }

    run_fetch(&mut command, FETCH_TIMEOUT)
}

fn run_fetch(command: &mut Command, timeout: Duration) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let Ok(mut child) = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(FETCH_POLL_INTERVAL),
            _ => {
                stop_fetch(&mut child);
                return false;
            }
        }
    }
}

fn stop_fetch(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: this live, unreaped child leads the group created by run_fetch.
        if unsafe { libc::killpg(pid, libc::SIGKILL) } == 0 {
            let _ = child.wait();
            return;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Symlink the repo's `AXEL.md` into the worktree at `dest` when it has none (the
/// manifest is often untracked).
fn link_manifest(root: &Path, dest: &Path) {
    let main_manifest = root.join(AXEL_MD);
    let worktree_manifest = dest.join(AXEL_MD);
    if main_manifest.is_file()
        && !worktree_manifest.exists()
        && !crate::drivers::is_symlink(&worktree_manifest)
    {
        // Best effort: the worktree works without it, agents just don't get the
        // project context until someone adds one.
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&main_manifest, &worktree_manifest);
    }
}

/// Remove a worktree. With `force`, discard uncommitted changes in it.
pub fn remove_worktree(repo: &Path, worktree: &Path, force: bool) -> Result<(), Error> {
    let mut args = vec![OsString::from("worktree"), OsString::from("remove")];
    if force {
        args.push(OsString::from("--force"));
    }
    args.push(worktree.as_os_str().to_os_string());
    run_git(repo, args)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp repo with one commit on `main`, or `None` when git is unavailable.
    fn temp_repo() -> Option<(tempfile::TempDir, PathBuf)> {
        if !is_available() {
            eprintln!("git not available; skipping");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args([
                    "-c",
                    "init.defaultBranch=main",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                ])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        };
        git(&["init", "-q"]);
        fs::write(repo.join("README.md"), "hi\n").unwrap();
        fs::write(repo.join(AXEL_MD), "---\nworkspace: t\n---\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "init"]);
        Some((dir, repo))
    }

    #[test]
    fn root_and_branch() {
        let Some((dir, repo)) = temp_repo() else {
            return;
        };
        let root = repo_root(&repo).unwrap();
        assert!(same_path(&root, &repo));
        assert_eq!(current_branch(&repo).as_deref(), Some("main"));
        assert!(head(&repo).is_some_and(|h| h.len() == 40));
        assert!(branch_exists(&repo, "main"));
        assert!(!branch_exists(&repo, "nope"));

        let not_repo = dir.path().join("plain");
        fs::create_dir(&not_repo).unwrap();
        // The temp dir itself may live inside another repo on a dev machine, so only
        // assert on a path that does not exist.
        assert!(repo_root(&dir.path().join("missing")).is_none());
        assert!(current_branch(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn restoration_prefers_upstream_then_origin_over_a_cached_fork() {
        let Some((_dir, repo)) = temp_repo() else { return };
        for remote in ["fork", "origin"] {
            run_git(&repo, ["remote", "add", remote, "."]).unwrap();
            run_git(&repo, ["update-ref", &format!("refs/remotes/{remote}/feat"), "HEAD"]).unwrap();
        }
        assert_eq!(remote_branch(&repo, "feat", Some(&mut |_, _| panic!("unexpected fetch"))).as_deref(), Some("refs/remotes/origin/feat"));

        run_git(&repo, ["config", "branch.feat.remote", "fork"]).unwrap();
        run_git(&repo, ["config", "branch.feat.merge", "refs/heads/review"]).unwrap();
        run_git(&repo, ["update-ref", "refs/remotes/fork/review", "HEAD"]).unwrap();
        assert_eq!(remote_branch(&repo, "feat", Some(&mut |_, _| panic!("unexpected fetch"))).as_deref(), Some("refs/remotes/fork/review"));
    }

    #[test]
    fn restoration_uses_a_cached_fork_without_contacting_origin() {
        let Some((dir, repo)) = temp_repo() else { return };
        fs::write(repo.join("record-ssh"), "echo attempt >> fetch-attempts\nexit 1\n").unwrap();
        run_git(&repo, ["config", "core.sshCommand", "sh ./record-ssh"]).unwrap();
        run_git(&repo, ["remote", "add", "origin", "ssh://offline.invalid/repo"]).unwrap();
        run_git(&repo, ["remote", "add", "fork", "./missing-repo"]).unwrap();
        run_git(&repo, ["update-ref", "refs/remotes/fork/feat", "HEAD"]).unwrap();
        let dest = dir.path().join("restored");
        let mut attempts = Vec::new();

        let restored = restore_worktree_with_progress(&repo, "feat", &dest, |remote, branch| {
            attempts.push((remote.to_owned(), branch.to_owned()));
        }).unwrap();

        assert_eq!(restored, dest);
        assert_eq!(current_branch(&restored).as_deref(), Some("feat"));
        assert!(!repo.join("fetch-attempts").exists());
        assert!(attempts.is_empty());
        assert_eq!(run_git(&restored, ["config", "branch.feat.remote"]).unwrap(), "fork");
    }

    #[cfg(unix)]
    #[test]
    fn recovery_fetch_stops_at_its_deadline() {
        let start = Instant::now();
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & wait"]);
        assert!(!run_fetch(&mut command, Duration::from_millis(100)));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn restoration_does_not_create_a_branch_after_fetch_failure() {
        let Some((dir, repo)) = temp_repo() else { return };
        run_git(&repo, ["remote", "add", "origin", "./missing-repo"]).unwrap();
        let dest = dir.path().join("worktree");
        let mut attempts = Vec::new();
        assert!(restore_worktree_with_progress(&repo, "missing", &dest, |remote, branch| {
            attempts.push((remote.to_owned(), branch.to_owned()));
        }).is_err());
        assert_eq!(attempts, [("origin".into(), "missing".into())]);
        assert!(!branch_exists(&repo, "missing"));
        assert!(!dest.exists());
    }

    #[test]
    fn worktrees_round_trip() {
        let Some((dir, repo)) = temp_repo() else {
            return;
        };
        let dest = dir.path().join("repo-feat-x");

        let path = ensure_worktree(&repo, "feat/x", &dest).unwrap();
        assert!(same_path(&path, &dest));
        assert_eq!(current_branch(&dest).as_deref(), Some("feat/x"));
        assert!(dest.join("README.md").is_file());
        // AXEL.md was untracked in the main repo, so it is linked in.
        assert!(crate::drivers::is_symlink(&dest.join(AXEL_MD)));

        let list = list_worktrees(&repo).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|(p, b)| b == "main" && same_path(p, &repo)));
        assert!(
            list.iter()
                .any(|(p, b)| b == "feat/x" && same_path(p, &dest))
        );

        // Idempotent: same branch again returns the existing worktree even with another dest.
        let again = ensure_worktree(&repo, "feat/x", &dir.path().join("elsewhere")).unwrap();
        assert!(same_path(&again, &dest));

        // Existing local branch, new worktree.
        Command::new("git")
            .args(["branch", "feat/y"])
            .current_dir(&repo)
            .output()
            .unwrap();
        let dest_y = dir.path().join("repo-feat-y");
        ensure_worktree(&repo, "feat/y", &dest_y).unwrap();
        assert_eq!(current_branch(&dest_y).as_deref(), Some("feat/y"));

        // A dest that is already a worktree on another branch is refused.
        let err = ensure_worktree(&repo, "feat/z", &dest).unwrap_err();
        assert!(matches!(err, Error::Git(_)), "{err}");
        assert!(ensure_worktree(&repo, "  ", &dest).is_err());

        remove_worktree(&repo, &dest_y, true).unwrap();
        assert_eq!(list_worktrees(&repo).unwrap().len(), 2);
    }

    #[test]
    fn branch_suggestions() {
        assert_eq!(suggest_branch("Fix the Login Bug!"), "fix-the-login-bug");
        assert_eq!(suggest_branch("  Add   OAuth2 / PKCE  "), "add-oauth2-pkce");
        assert_eq!(suggest_branch("feat/auth.v2"), "feat/auth.v2");
        assert_eq!(suggest_branch("???"), "work");
        assert_eq!(
            default_worktree_path(Path::new("/code/app"), "feat/x"),
            PathBuf::from("/code/app-feat-x")
        );
    }
}
