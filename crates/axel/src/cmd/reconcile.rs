//! Reconcile projections with reality: a live session whose Rex pane no longer
//! exists, or whose detached host's socket refuses, is ended. Cheap (one
//! `session.view`, one connect per detached host), called when the UI opens
//! and when threads or sessions are listed.

use std::path::Path;

use anyhow::Result;
use axel_store::{HostSchema, Session, SessionFilter, SessionRuntime, SessionState};

use super::Ctx;

pub fn run(ctx: &Ctx) -> Result<usize> {
    let live = ctx.store.list_sessions(SessionFilter {
        states: Some(vec![SessionState::Starting, SessionState::Running, SessionState::Blocked, SessionState::Idle, SessionState::Paused]),
        ..Default::default()
    })?;
    // Only this machine's sessions: a remote host's Rex ids and sockets mean nothing here.
    let local = ctx.store.local_environment()?.id;
    let ours: Vec<Session> = live.into_iter().filter(|s| s.environment_id == local).collect();
    let mut ended = 0;
    let database = ctx.store.schema_version()?;
    let gone_hosts: Vec<&Session> = ours.iter().filter(|s| {
        if !host_is_gone(s, now()) {
            return false;
        }
        // A stale host can be between closing its old socket and binding the
        // new one. It keeps the same process and session id across exec.
        if matches!(s.host_schema_state(database), Some(HostSchema::Stale { .. })) {
            return super::process_control::HostTree::of(&s.id)
                .is_ok_and(|tree| tree.is_empty()) && host_is_gone(s, now());
        }
        true
    }).collect();
    if !gone_hosts.is_empty() {
        let owner = ctx.owner()?;
        for s in gone_hosts {
            ctx.store.end_session(&owner, &s.id, Some("its host exited"))?;
            ended += 1;
        }
    }
    let Some(rex) = &ctx.rex else { return Ok(ended) };
    let in_panes: Vec<&Session> = ours
        .iter()
        .filter(|s| s.rex_session_id.as_deref() == Some(rex.env().session.as_str()) && s.rex_block_id.is_some())
        .collect();
    if in_panes.is_empty() {
        return Ok(ended);
    }
    // Every block Rex has, placed or detached: an agent's session pane is
    // detached (minimized) and still alive.
    let listed = rex.api_call("session.list_blocks", serde_json::json!({}))?;
    let blocks: std::collections::HashSet<String> = listed
        .get("blocks")
        .and_then(|b| b.as_array())
        .into_iter()
        .flatten()
        .filter_map(|b| b.get("block_id").and_then(|i| i.as_str()).map(String::from))
        .collect();
    let owner = ctx.owner()?;
    for s in in_panes {
        if !blocks.contains(s.rex_block_id.as_deref().unwrap_or("")) {
            ctx.store.end_session(&owner, &s.id, Some("pane closed"))?;
            ended += 1;
        }
    }
    Ok(ended)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Whether `s` is a managed session in no Rex pane (hosted detached, or in a
/// terminal outside Rex) whose host has exited.  Its socket is its own, so a
/// refused or missing one means the host is gone; a pid could have been
/// reused.  A session still starting may not have bound its socket yet: one
/// that hasn't recorded it is given [`HOST_READY_SECS_MAX`] first.
///
/// [`HOST_READY_SECS_MAX`]: super::launch::HOST_READY_SECS_MAX
fn host_is_gone(s: &Session, now: i64) -> bool {
    if s.runtime != SessionRuntime::Managed || s.rex_block_id.is_some() {
        return false;
    }
    let grace = i64::try_from(super::launch::HOST_READY_SECS_MAX).unwrap_or(i64::MAX);
    let socket = match &s.socket_path {
        Some(p) => p.clone(),
        None if now.saturating_sub(s.started_at) > grace => super::session::socket_path(&s.id),
        None => return false,
    };
    gone(probe(&socket), s.state == SessionState::Paused, REFUSES_FULL_QUEUES, || super::process_control::paused_host_alive(s))
}

/// Whether this system refuses a connection to a full accept queue, as it
/// does one with no listener (BSDs and macOS).  Linux says `EAGAIN` instead.
const REFUSES_FULL_QUEUES: bool = !cfg!(any(target_os = "linux", target_os = "android"));

/// Whether a probe's answer means the host is gone.  A paused host is
/// stopped, so its queue may be full: where that is refused too, the
/// identity its pause recorded decides, and without one it is kept.
fn gone(probe: Probe, paused: bool, refuses_full_queues: bool, paused_host_alive: impl FnOnce() -> Option<bool>) -> bool {
    match probe {
        Probe::Refused if paused && refuses_full_queues => paused_host_alive() == Some(false),
        Probe::Refused => true,
        Probe::Listening | Probe::Unknown => false,
    }
}

/// What a connection attempt to a host's socket says about its listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    /// It accepted, or its queue is full: a listener is there.
    Listening,
    /// Nothing listens there, or the socket is gone.
    Refused,
    /// Some other failure (too many open files, a path too long), which says
    /// nothing about the host.
    Unknown,
}

/// Try `socket` once, without blocking: a host that is stopped with a full
/// accept queue makes a blocking connect wait until it runs again.
pub(crate) fn probe(socket: &Path) -> Probe {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let path = socket.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is a valid (empty) address.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.len() >= addr.sun_path.len() {
        return Probe::Unknown;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in addr.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
    {
        addr.sun_len = len as u8;
    }
    // SAFETY: socket has no memory-safety preconditions.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Probe::Unknown;
    }
    // SAFETY: `raw` was just opened and is owned here alone.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: fcntl on an open descriptor; connect with an address and its length.
    let connected = unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Probe::Unknown;
        }
        libc::connect(fd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), len)
    };
    if connected == 0 {
        return Probe::Listening;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        // Linux: the queue is full (EAGAIN); in progress elsewhere.
        Some(libc::EAGAIN | libc::EINPROGRESS) => Probe::Listening,
        Some(libc::ECONNREFUSED | libc::ENOENT) => Probe::Refused,
        _ => Probe::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(socket: Option<&Path>, started_at: i64) -> Session {
        Session {
            id: "s1".into(),
            thread_id: "t1".into(),
            agent_pubkey: "pk".into(),
            environment_id: "env".into(),
            environment_label: "local".into(),
            project_repo_key: None,
            harness: axel_store::Harness::Claude,
            runtime_mode: axel_store::RuntimeMode::Autopilot,
            harness_session_id: None,
            transcript_path: None,
            transcript_offset: 0,
            resumed_from: None,
            runtime: SessionRuntime::Managed,
            socket_path: socket.map(Path::to_path_buf),
            rex_session_id: None,
            rex_window_id: None,
            rex_block_id: None,
            state: SessionState::Running,
            started_at,
            ended_at: None,
            ended_reason: None,
            host_schema: None,
        }
    }

    /// Wait out a dropped listener: a process another test forks at that
    /// moment holds a copy of it until it execs.
    fn until_refused(sock: &Path) {
        let started = std::time::Instant::now();
        while probe(sock) != Probe::Refused {
            assert!(started.elapsed() < std::time::Duration::from_secs(5), "the listener never went away");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn a_host_whose_socket_refuses_or_is_gone_has_exited() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s1.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(!host_is_gone(&session(Some(&sock), 0), 1000), "a listening host is alive");
        drop(listener);
        until_refused(&sock);
        assert!(host_is_gone(&session(Some(&sock), 0), 1000), "a socket nobody listens on is refused");
        std::fs::remove_file(&sock).unwrap();
        assert!(host_is_gone(&session(Some(&sock), 0), 1000), "a socket that is gone");
    }

    /// A host that is stopped (never accepts) fills its queue; probing it
    /// still returns at once, and still finds it there.  macOS refuses a
    /// connection to a full queue instead: see `gone`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_accept_queue_is_a_listener_and_never_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s1.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..FULL_QUEUE_PROBES {
            assert_eq!(probe(&sock), Probe::Listening);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "no probe waited");
    }

    /// More connections than any accept queue holds (Linux's default is 4096).
    #[cfg(target_os = "linux")]
    const FULL_QUEUE_PROBES: usize = 5000;

    /// Killed while paused: on Linux the refusal alone says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_paused_session_whose_host_died_has_exited() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s1.sock");
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        until_refused(&sock);
        let mut s = session(Some(&sock), 0);
        s.state = SessionState::Paused;
        assert!(host_is_gone(&s, 1000));
    }

    #[test]
    fn where_a_full_queue_is_refused_a_paused_host_goes_by_its_recorded_identity() {
        let refused = Probe::Refused;
        assert!(gone(refused, true, true, || Some(false)), "its process is gone");
        assert!(!gone(refused, true, true, || Some(true)), "stopped with a full queue");
        assert!(!gone(refused, true, true, || None), "no record to go by: kept");
        assert!(gone(refused, true, false, || panic!("not asked")), "Linux: refused is gone");
        assert!(gone(refused, false, true, || panic!("not asked")), "a running host has no full queue to blame");
        assert!(!gone(Probe::Listening, true, true, || Some(false)));
        assert!(!gone(Probe::Unknown, false, false, || Some(false)));
    }

    #[test]
    fn a_session_in_a_pane_or_still_starting_is_left_to_others() {
        let gone = Path::new("/nonexistent/s1.sock");
        let mut s = session(Some(gone), 0);
        s.rex_block_id = Some("b1".into());
        assert!(!host_is_gone(&s, 1000), "the pane check covers it");
        let mut s = session(Some(gone), 0);
        s.runtime = SessionRuntime::Pane;
        assert!(!host_is_gone(&s, 1000), "a pane session has no host");
        assert!(!host_is_gone(&session(None, 1000), 1001), "a new session may not have bound its socket yet");
    }
}
