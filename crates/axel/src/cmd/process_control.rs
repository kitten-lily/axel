//! Suspend a session host and its descendants without discarding its memory.
//! The controlling dashboard stays outside that process tree, so it can resume
//! the session even when its socket server and adapter are stopped.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use axel_i18n::t;
use axel_store::{Session, SessionState, SessionUpdate};
use serde::{Deserialize, Serialize};

use super::Ctx;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Identity { pid: i32, started: String }

struct Process { identity: Identity, parent: i32, command: Vec<String>, zombie: bool }

#[derive(Serialize, Deserialize)]
struct Suspension { session_id: String, previous: SessionState, processes: Vec<Identity> }

fn processes() -> Result<HashMap<i32, Process>> {
    let output = Command::new("ps").args(["-axo", "pid=,ppid=,lstart=,state=,command="]).output().context(t!("listing session processes"))?;
    if !output.status.success() { bail!("{}", t!("could not list session processes")) }
    let mut out = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 9 { continue }
        let (Ok(pid), Ok(parent)) = (fields[0].parse(), fields[1].parse()) else { continue };
        out.insert(pid, Process { identity: Identity { pid, started: fields[2..7].join(" ") }, parent, zombie: fields[7].starts_with('Z'), command: fields[8..].iter().map(|s| s.to_string()).collect() });
    }
    Ok(out)
}

fn signal(identity: &Identity, signal: i32) -> Result<bool> {
    // Never signal a PID that has since been reused by an unrelated process.
    if !processes()?.get(&identity.pid).is_some_and(|p| p.identity.started == identity.started) { return Ok(false) }
    // SAFETY: this identity was freshly checked against the process table.
    if unsafe { libc::kill(identity.pid, signal) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) { return Ok(false) }
        return Err(error.into());
    }
    Ok(true)
}

fn continue_all(identities: &[Identity]) -> Result<()> {
    for identity in identities.iter().rev() { signal(identity, libc::SIGCONT)?; }
    Ok(())
}

/// The most generations of processes a pause freezes.  Each round freezes
/// the children of what is already frozen; a session host, its adapter,
/// harness and tools are a handful deep, so a tree past this is not one.
const SUSPEND_ROUNDS_MAX: u32 = 64;

fn suspend(roots: Vec<Identity>, mut record: impl FnMut(&[Identity]) -> Result<()>) -> Result<Vec<Identity>> {
    assert!(!roots.is_empty(), "a pause has at least one process to freeze");
    let mut stopped = Vec::new();
    let result = (|| -> Result<()> {
        for root in roots {
            stopped.push(root.clone());
            record(&stopped)?;
            if !signal(&root, libc::SIGSTOP)? { bail!("{}", t!("the session exited before it could be paused")) }
        }
        // Freeze parents before discovering children. Rescan after freezing so
        // a child spawned during the previous snapshot cannot escape the pause.
        for _ in 0..SUSPEND_ROUNDS_MAX {
            let current = processes()?;
            let known: HashSet<_> = stopped.iter().filter(|p| current.get(&p.pid).is_some_and(|live| live.identity.started == p.started)).map(|p| p.pid).collect();
            let children: Vec<_> = current.into_values().filter(|p| known.contains(&p.parent) && !known.contains(&p.identity.pid)).map(|p| p.identity).collect();
            if children.is_empty() { return Ok(()) }
            for child in children {
                stopped.push(child.clone());
                record(&stopped)?;
                signal(&child, libc::SIGSTOP)?;
            }
        }
        bail!("{}", t!("the session's process tree is more than {max} levels deep", max = SUSPEND_ROUNDS_MAX))
    })();
    if let Err(error) = result {
        // The pause failed: wake what it froze.  The pause's error is the one
        // worth reporting; a process that won't wake has exited.
        let _ = continue_all(&stopped);
        return Err(error);
    }
    Ok(stopped)
}

/// Whether `p` is `… session host SESSION`: by its arguments, whatever the
/// binary is called (a renamed or reinstalled axel, a path with spaces).  A
/// session id is a ULID, so nothing else carries those three words.
fn is_host_of(p: &Process, session_id: &str) -> bool {
    p.command.windows(3).any(|w| w[0] == "session" && w[1] == "host" && w[2] == session_id)
}

/// A session host's processes as they were when listed: the host, its
/// adapter, the harness under it and what those run.  The adapter has its
/// own process group and outlives the host by a moment (its harness may
/// still be writing the conversation), so a host is gone only once all of
/// these are.
pub(super) struct HostTree(Vec<Identity>);

impl HostTree {
    /// `axel session host SESSION` and its descendants, now.
    pub(super) fn of(session_id: &str) -> Result<HostTree> {
        let all = processes()?;
        let roots = all.values().filter(|p| is_host_of(p, session_id)).map(|p| p.identity.clone()).collect();
        Ok(Self::with_descendants(&all, roots))
    }

    pub(super) fn children_of_current() -> Result<Self> {
        let all = processes()?;
        let pid = i32::try_from(std::process::id())?;
        let root = all.get(&pid).context("current host is missing from the process table")?;
        let mut tree = Self::with_descendants(&all, vec![root.identity.clone()]);
        tree.0.remove(0);
        Ok(tree)
    }

    fn with_descendants(all: &HashMap<i32, Process>, mut tree: Vec<Identity>) -> Self {
        let mut known: HashSet<i32> = tree.iter().map(|i| i.pid).collect();
        for _ in 0..SUSPEND_ROUNDS_MAX {
            let children: Vec<&Process> = all.values().filter(|p| known.contains(&p.parent) && !known.contains(&p.identity.pid)).collect();
            if children.is_empty() { break }
            for child in children {
                known.insert(child.identity.pid);
                tree.push(child.identity.clone());
            }
        }
        HostTree(tree)
    }

    /// Whether the host was found at all.
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether any of them still runs (a reused pid doesn't count).
    pub(super) fn running(&self) -> Result<bool> {
        let now = processes()?;
        Ok(self.0.iter().any(|i| now.get(&i.pid).is_some_and(|p| !p.zombie && p.identity.started == i.started)))
    }
}

fn path(session: &Session) -> PathBuf {
    crate::paths::home().join("run").join(format!("{}.paused.json", session.id))
}

pub(super) fn pause(ctx: &Ctx, session: &Session) -> Result<()> {
    if session.state == SessionState::Paused { return Ok(()) }
    if session.ended_at.is_some() { bail!("{}", t!("this session has ended")) }
    let mut roots: Vec<_> = processes()?.into_values().filter(|p| is_host_of(p, &session.id)).map(|p| p.identity).collect();
    if roots.is_empty() && session.runtime == axel_store::SessionRuntime::Pane
        && let (Some(rex), Some(block)) = (&ctx.rex, &session.rex_block_id)
    {
        let info = rex.process(block)?;
        if let Some(pid) = info.pointer("/child/pid").and_then(|v| v.as_i64())
            && let Ok(pid) = i32::try_from(pid)
            && let Some(process) = processes()?.remove(&pid)
        { roots.push(process.identity); }
    }
    if roots.is_empty() { bail!("{}", t!("this session's process is not running here")) }
    let signer = ctx.agent_signer(&session.agent_pubkey, Some(&session.thread_id)).or_else(|_| ctx.owner())?;
    let file = path(session);
    std::fs::create_dir_all(file.parent().expect("path() joins onto the run directory"))?;
    let record = |identities: &[Identity]| -> Result<()> {
        let snapshot = Suspension { session_id: session.id.clone(), previous: session.state, processes: identities.to_vec() };
        let pending = file.with_extension("tmp");
        std::fs::write(&pending, serde_json::to_vec(&snapshot)?)?;
        std::fs::rename(pending, &file)?;
        Ok(())
    };
    // Persist recovery information before freezing anything. A dashboard exit
    // during pause still leaves Resume available with valid process identities.
    record(&roots)?;
    ctx.store.update_session(&signer, &session.id, &SessionUpdate { state: Some(SessionState::Paused), ..Default::default() })?;
    let result = suspend(roots, record);
    // On failure, undo as much as we can and report the first error: the
    // rollback steps are best effort, and the record left behind (if any)
    // still lets Resume wake the processes.
    match result {
        Ok(stopped) => {
            if let Err(error) = ctx.store.update_session(&signer, &session.id, &SessionUpdate { state: Some(SessionState::Paused), ..Default::default() }) {
                let _ = continue_all(&stopped);
                let _ = ctx.store.update_session(&signer, &session.id, &SessionUpdate { state: Some(session.state), ..Default::default() });
                let _ = std::fs::remove_file(&file);
                return Err(error.into());
            }
        }
        Err(error) => {
            let _ = ctx.store.update_session(&signer, &session.id, &SessionUpdate { state: Some(session.state), ..Default::default() });
            let _ = std::fs::remove_file(&file);
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn resume(ctx: &Ctx, session: &Session) -> Result<()> {
    if session.state != SessionState::Paused { return Ok(()) }
    let snapshot: Suspension = serde_json::from_slice(&std::fs::read(path(session)).context(t!("reading the paused session's process record"))?)?;
    if snapshot.session_id != session.id { bail!("{}", t!("the paused process record belongs to another session")) }
    // Restore the store before waking old hosts, which may use an older enum
    // and will then keep reporting their original in-memory lifecycle state.
    let signer = ctx.agent_signer(&session.agent_pubkey, Some(&session.thread_id)).or_else(|_| ctx.owner())?;
    ctx.store.update_session(&signer, &session.id, &SessionUpdate { state: Some(snapshot.previous), ..Default::default() })?;
    if let Err(error) = continue_all(&snapshot.processes) {
        // Back to paused so Resume can be tried again; the waking error is the one reported.
        let _ = ctx.store.update_session(&signer, &session.id, &SessionUpdate { state: Some(SessionState::Paused), ..Default::default() });
        return Err(error);
    }
    std::fs::remove_file(path(session))?;
    Ok(())
}

/// Whether a paused session's host still runs, by the process identity its
/// pause recorded (pid and start time, so a reused pid doesn't count).
/// `None` when there is no record to go by or the process table can't be read.
pub(super) fn paused_host_alive(session: &Session) -> Option<bool> {
    recorded_host_alive(&path(session))
}

fn recorded_host_alive(record: &std::path::Path) -> Option<bool> {
    let snapshot: Suspension = serde_json::from_slice(&std::fs::read(record).ok()?).ok()?;
    // The host is recorded first, before anything is frozen.
    let host = snapshot.processes.first()?;
    Some(processes().ok()?.get(&host.pid).is_some_and(|p| p.identity.started == host.started))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn a_host_is_known_by_its_arguments_whatever_its_binary_is_called() {
        let p = |command: &[&str]| Process { identity: Identity { pid: 1, started: String::new() }, parent: 0, zombie: false, command: command.iter().map(|s| s.to_string()).collect() };
        let id = "01JABCDEFGHJKMNPQRSTVWXYZ0";
        assert!(is_host_of(&p(&["/usr/bin/axel", "session", "host", id]), id));
        assert!(is_host_of(&p(&["/opt/axel-next", "session", "host", id, "--single-turn"]), id));
        assert!(is_host_of(&p(&["/home/me/My", "Tools/axel", "session", "host", id]), id), "a path with a space splits");
        assert!(!is_host_of(&p(&["/usr/bin/axel", "session", "host", "01OTHER"]), id));
        assert!(!is_host_of(&p(&["/usr/bin/axel", "session", "resume", id]), id));
    }

    #[test]
    fn suspends_and_resumes_an_isolated_process_tree() {
        let mut child = Command::new("/bin/sh").args(["-c", "sleep 30 & wait"]).process_group(0).spawn().unwrap();
        struct Cleanup(i32);
        impl Drop for Cleanup { fn drop(&mut self) { if self.0 > 0 { unsafe { libc::kill(-self.0, libc::SIGKILL); } } } }
        let mut cleanup = Cleanup(child.id() as i32);
        std::thread::sleep(std::time::Duration::from_millis(100));
        let root = processes().unwrap().remove(&(child.id() as i32)).unwrap().identity;
        let mut writes = 0;
        assert!(suspend(vec![root.clone()], |_| { writes += 1; if writes > 1 { bail!("simulated recovery-record failure") } Ok(()) }).is_err());
        let root_state = String::from_utf8(Command::new("ps").args(["-o", "stat=", "-p", &root.pid.to_string()]).output().unwrap().stdout).unwrap();
        assert!(!root_state.contains('T'), "a failed pause must wake the processes it already stopped");
        let stopped = suspend(vec![root], |_| Ok(())).unwrap();
        assert!(stopped.len() >= 2, "the tool process is suspended with its parent");
        let state = |pid: i32| String::from_utf8(Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap().stdout).unwrap();
        assert!(stopped.iter().all(|p| state(p.pid).contains('T')));
        continue_all(&stopped).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(stopped.iter().all(|p| !state(p.pid).contains('T')));
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL); }
        child.wait().unwrap();
        cleanup.0 = 0;
    }
    #[test]
    fn a_paused_host_is_alive_only_while_its_recorded_identity_is() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("s1.paused.json");
        assert_eq!(recorded_host_alive(&record), None, "no record");
        let me = processes().unwrap().remove(&i32::try_from(std::process::id()).unwrap()).unwrap().identity;
        let write = |host: &Identity| {
            let snapshot = Suspension { session_id: "s1".into(), previous: SessionState::Idle, processes: vec![host.clone()] };
            std::fs::write(&record, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        };
        write(&me);
        assert_eq!(recorded_host_alive(&record), Some(true));
        // The same pid, started at another time: reused, not the host.
        write(&Identity { pid: me.pid, started: "Thu Jan  1 00:00:00 1970".into() });
        assert_eq!(recorded_host_alive(&record), Some(false));
    }
}
