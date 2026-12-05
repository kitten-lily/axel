//! Reconcile projections with reality: a live session whose Rex pane no longer
//! exists, or whose detached host's socket refuses, is ended. Cheap (one
//! `session.view`, one connect per detached host), called when the UI opens
//! and when threads or sessions are listed.

use std::path::Path;

use anyhow::Result;
use axel_store::{Session, SessionFilter, SessionRuntime, SessionState};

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
    let gone_hosts: Vec<&Session> = ours.iter().filter(|s| host_is_gone(s, now())).collect();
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
    refuses(&socket)
}

/// Whether nothing listens on `socket`.  Any other failure (too many open
/// files, say) says nothing about the host, so it counts as alive.  A
/// paused (stopped) host still accepts: the kernel queues the connection.
fn refuses(socket: &Path) -> bool {
    match std::os::unix::net::UnixStream::connect(socket) {
        Ok(_) => false,
        Err(e) => matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound),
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
        }
    }

    #[test]
    fn a_host_whose_socket_refuses_or_is_gone_has_exited() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s1.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(!host_is_gone(&session(Some(&sock), 0), 1000), "a listening host is alive");
        drop(listener);
        assert!(host_is_gone(&session(Some(&sock), 0), 1000), "a socket nobody listens on is refused");
        std::fs::remove_file(&sock).unwrap();
        assert!(host_is_gone(&session(Some(&sock), 0), 1000), "a socket that is gone");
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
