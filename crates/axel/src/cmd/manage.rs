//! `axel thread manage`: the thread controls pane.  Loads what the pane
//! shows (sessions, spend, context, the last hour) and carries out what it
//! asks: reset to a fresh context, move to a host, settle, reopen, archive,
//! stop, rename.  Opened from the composer with Ctrl+D, or from a shell.

use std::collections::HashMap;

use anyhow::{Context, Result};
use axel_i18n::t;
use axel_store::{SessionFilter, SessionState, StatusState};
use axel_tui::ThreadOp;
use axel_tui::manage::{DeclutterData, LevelSource, ManageData, Outcome, SessionRow, SessionStatus, run_manage_with};

use super::Ctx;

/// The `ended_reason` a hard reset leaves on a session: a summon that finds
/// it as the agent's last session on the thread starts fresh.
pub const HARD_RESET: &str = "hard reset";

pub fn run(thread: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let t = super::thread::resolve(&ctx, thread)?;
    let mut note: Option<String> = None;
    // A declutter change is carried out while the pane stays up: only the
    // step's own data is read again, not the sessions and their spend.
    let mut on_declutter = |outcome: &Outcome| -> (Option<DeclutterData>, String) {
        let note = match act(&ctx, &t.id, outcome) {
            Ok(note) => note.unwrap_or_default(),
            Err(e) => format!("{e:#}"),
        };
        (declutter(&ctx, &t.id).ok(), note)
    };
    loop {
        let mut data = load(&ctx.store, &t.id, note.take())?;
        // A view's setting: the pane opens without it when it can't be read.
        data.declutter = declutter(&ctx, &t.id).ok();
        let outcome = run_manage_with(data, &mut on_declutter)?;
        note = Some(match act(&ctx, &t.id, &outcome) {
            Ok(None) => break,
            Ok(Some(n)) => n,
            Err(e) => format!("{e:#}"),
        });
        if matches!(outcome, Outcome::Archive) {
            break;
        }
    }
    super::ui::close_own_layer(&ctx);
    Ok(())
}

/// What the declutter step shows for `thread_id` (RFD 0008).
fn declutter(ctx: &Ctx, thread_id: &str) -> Result<DeclutterData> {
    let owner = ctx.owner()?.public().to_base58();
    let thread = axel_tui::load_thread_data(&ctx.store, &owner, thread_id)?;
    let agents = ctx.store.list_agents()?;
    let source_of = |name: &str| -> LevelSource {
        let Some(a) = agents.iter().find(|a| a.name.eq_ignore_ascii_case(name)) else { return LevelSource::Default };
        // An unreadable row reads as unset: the level shown is still the one applied.
        if ctx.store.thread_agent_declutter(thread_id, &a.pubkey).ok().flatten().is_some() {
            LevelSource::Thread
        } else if ctx.store.agent_declutter(&a.pubkey).ok().flatten().is_some() {
            LevelSource::Agent
        } else {
            LevelSource::Default
        }
    };
    Ok(axel_tui::manage::declutter_data(&thread, source_of))
}

/// The agent named `name`, whatever its case.
fn agent_named(ctx: &Ctx, name: &str) -> Result<axel_store::Agent> {
    ctx.store.list_agents()?.into_iter().find(|a| a.name.eq_ignore_ascii_case(name)).with_context(|| t!("no agent named {name}", name = format!("{name:?}")))
}

/// Carry out an outcome; the footer line to show, or `None` to close.
pub(super) fn act(ctx: &Ctx, thread_id: &str, outcome: &Outcome) -> Result<Option<String>> {
    Ok(Some(match outcome {
        Outcome::Close => return Ok(None),
        Outcome::Reset { agent } => return reset(ctx, thread_id, agent),
        Outcome::Move { agent, host } => move_agent(ctx, thread_id, agent, host)?,
        Outcome::Settle => {
            super::thread::set_state(ctx, thread_id, ThreadOp::Settle)?;
            t!("settled").into()
        }
        Outcome::Reopen => {
            super::thread::set_state(ctx, thread_id, ThreadOp::Reopen)?;
            t!("reopened").into()
        }
        Outcome::Archive => {
            super::thread::set_state(ctx, thread_id, ThreadOp::Archive)?;
            t!("archived").into()
        }
        Outcome::PauseAgent { agent } => {
            let n = pause_agent(ctx, thread_id, agent, true)?;
            t!("paused {agent}: {n} session(s)", agent = agent, n = n)
        }
        Outcome::ResumeAgent { agent } => {
            let n = pause_agent(ctx, thread_id, agent, false)?;
            t!("resumed {agent}: {n} session(s)", agent = agent, n = n)
        }
        Outcome::RemoveAgent { agent } => {
            let a = ctx.store.agent_by_name(agent)?.with_context(|| t!("no agent named {name}", name = format!("{agent:?}")))?;
            super::thread::stop_agent(ctx, thread_id, agent)?;
            ctx.store.remove_participant(&ctx.owner()?, thread_id, &a.pubkey)?;
            t!("removed {agent} from this thread; history kept", agent = agent)
        }
        Outcome::StopAgent { agent } => {
            let n = super::thread::stop_agent(ctx, thread_id, agent)?;
            if n == 1 { t!("stopped {agent}: 1 session", agent = agent) } else { t!("stopped {agent}: {n} sessions", agent = agent, n = n) }
        }
        Outcome::Stop => {
            let n = super::thread::stop_thread(ctx, thread_id)?;
            if n == 1 { t!("stopped 1 session").to_string() } else { t!("stopped {n} sessions", n = n) }
        }
        Outcome::Rename(title) => {
            ctx.store.update_thread(&ctx.owner()?, thread_id, Some(title), None)?;
            t!("renamed to {title}", title = title)
        }
        Outcome::Declutter(on) => {
            ctx.store.set_thread_declutter(thread_id, *on)?;
            if *on { t!("declutter on").into() } else { t!("declutter off").into() }
        }
        Outcome::Level { agent, level } => {
            let a = agent_named(ctx, agent)?;
            ctx.store.set_thread_agent_declutter(thread_id, &a.pubkey, *level)?;
            match level {
                Some(level) => t!("{agent}: {level} on this thread", agent = a.name, level = level),
                None => t!("{agent}: back to its own level", agent = a.name),
            }
        }
        Outcome::DefaultLevel { agent, level } => {
            let a = agent_named(ctx, agent)?;
            ctx.store.set_agent_declutter(&a.pubkey, Some(*level))?;
            // The thread no longer needs to say what the agent now says itself.
            ctx.store.set_thread_agent_declutter(thread_id, &a.pubkey, None)?;
            t!("{agent}: {level} on every thread", agent = a.name, level = level)
        }
        Outcome::ResetLevels => {
            ctx.store.clear_thread_declutter(thread_id)?;
            t!("every agent back to its own level on this thread").into()
        }
        Outcome::HardReset => {
            // Ended as a hard reset: the next summon of these agents starts a
            // new conversation instead of resuming this one.
            let stopped = super::thread::stop_thread_with(ctx, thread_id, HARD_RESET)?;
            if super::ui::relaunch_thread_panes(ctx, thread_id)? {
                return Ok(None);
            }
            if stopped == 1 {
                t!("hard reset: 1 session ended; the next message starts from scratch").to_string()
            } else {
                t!("hard reset: {n} sessions ended; the next message starts from scratch", n = stopped)
            }
        }
    }))
}

/// Characters of a session id the footer shows.
const SESSION_ID_SHORT_CHARS: usize = 8;

fn short_session(id: &str) -> &str {
    id.get(..SESSION_ID_SHORT_CHARS).unwrap_or(id)
}

/// Stop the thread's sessions and start `agent` fresh with a recap.
fn reset(ctx: &Ctx, thread_id: &str, agent: &str) -> Result<Option<String>> {
    let text = recap(ctx, thread_id)?;
    let stopped = super::thread::stop_thread(ctx, thread_id)?;
    let session = super::ui::summon_with(ctx, thread_id, agent, &text, &[], vec![], true)?;
    // The thread's own panes come back on the installed binary too;
    // docking closes this pane, so nothing is left to report in it.
    if super::ui::relaunch_thread_panes(ctx, thread_id)? {
        return Ok(None);
    }
    let session = short_session(&session);
    Ok(Some(if stopped == 1 {
        t!("reset: 1 session ended, {agent} starts fresh ({session})", agent = agent, session = session)
    } else {
        t!("reset: {n} sessions ended, {agent} starts fresh ({session})", n = stopped, agent = agent, session = session)
    }))
}

/// Run `agent` on `host` from here on.  A live Claude session travels with
/// its conversation; anything else starts over there with a recap.
fn move_agent(ctx: &Ctx, thread_id: &str, agent: &str, host: &str) -> Result<String> {
    let a = ctx.store.agent_by_name(agent)?.with_context(|| t!("no agent named {name}", name = format!("{agent:?}")))?;
    let live = ctx
        .store
        .list_sessions(SessionFilter { thread_id: Some(thread_id.to_string()), agent_pubkey: Some(a.pubkey.clone()), ..Default::default() })?
        .into_iter()
        .find(|s| s.ended_at.is_none());
    Ok(match live {
        Some(s) if s.harness == axel_store::Harness::Claude && super::host::host_of(ctx, &s)?.is_none() => {
            let (new_session, _) = super::host::move_session(ctx, &s.id, host)?;
            t!("moved {agent} to {host} with its conversation ({session})", agent = agent, host = host, session = short_session(&new_session))
        }
        _ => {
            let text = recap(ctx, thread_id)?;
            super::thread::stop_thread(ctx, thread_id)?;
            let session = super::host::launch_remote(ctx, host, thread_id, agent, &text, &[], vec![])?;
            t!("{agent} starts on {host} with a recap ({session})", agent = agent, host = host, session = short_session(&session))
        }
    })
}

fn pause_agent(ctx: &Ctx, thread_id: &str, name: &str, paused: bool) -> Result<usize> {
    let agent = ctx.store.agent_by_name(name)?.with_context(|| t!("no agent named {name}", name = format!("{name:?}")))?;
    let sessions = ctx.store.list_sessions(SessionFilter { thread_id: Some(thread_id.into()), agent_pubkey: Some(agent.pubkey), ..Default::default() })?;
    let mut changed = 0;
    for session in sessions.iter().filter(|s| s.ended_at.is_none() && (s.state == SessionState::Paused) != paused) {
        if let Some(host) = super::host::host_of(ctx, session)? {
            super::host::pause_remote(ctx, session, paused)?;
            super::host::sync_host(ctx, &host, true)?;
        } else if paused { super::process_control::pause(ctx, session)?; }
        else { super::process_control::resume(ctx, session)?; }
        changed += 1;
    }
    Ok(changed)
}

/// The first prompt of a fresh session: the intent, then the last turns in
/// a few lines each, so the agent knows where things stand without the
/// context that got there.
pub fn recap(ctx: &Ctx, thread_id: &str) -> Result<String> {
    let t = ctx.store.get_thread(thread_id)?.context("no such thread")?;
    let turns = ctx.store.turns(thread_id)?;
    let head = |s: &str, n: usize| -> String {
        let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if one.chars().count() > n { format!("{}…", one.chars().take(n).collect::<String>()) } else { one }
    };
    let mut out = format!(
        "Fresh start on this thread, with a new context. The thread: {}\n\nWhat was asked, and what you answered, over the last turns:\n",
        t.intent.trim()
    );
    let recent: Vec<_> = turns.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
    if recent.is_empty() {
        out.push_str("(no turns yet)\n");
    }
    for turn in recent {
        if !turn.summary.user_text.trim().is_empty() {
            out.push_str(&format!("> {}\n", head(&turn.summary.user_text, 240)));
        }
        if !turn.summary.assistant_text.trim().is_empty() {
            out.push_str(&format!("< {}\n", head(&turn.summary.assistant_text, 400)));
        }
        if let Some(c) = &turn.summary.changes
            && !c.files.is_empty()
        {
            let names: Vec<&str> = c.files.iter().take(6).map(|f| f.path.as_str()).collect();
            out.push_str(&format!("  changed: {}{}\n", names.join(", "), if c.files.len() > 6 { ", …" } else { "" }));
        }
    }
    out.push_str("\nThe working tree is as the last turn left it: read what you need before changing it. Carry on from here; ask the owner if the next step isn't clear.");
    Ok(out)
}

/// Minutes of usage the pane's sparkline covers, one bar each.
const SPARK_MINUTES: usize = 60;

/// What the pane shows, from the store.
pub(super) fn load(store: &axel_store::Store, thread_id: &str, note: Option<String>) -> Result<ManageData> {
    let now = chrono::Utc::now().timestamp();
    let summary = store.thread_summary(thread_id)?.context(t!("no such thread"))?;
    let t = &summary.thread;
    let known = Known::load(store, now)?;
    let roster = store.thread_agents(thread_id)?;
    let turns = store.turns(thread_id)?;
    let mut sessions = store.list_sessions(SessionFilter { thread_id: Some(thread_id.to_string()), ..Default::default() })?;
    sessions.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    let mut rows = Vec::new();
    let mut agent_names: Vec<String> = Vec::new();
    let (mut tokens, mut cache_read, mut cost, mut tool_calls, mut files) = (0i64, 0i64, 0f64, 0i64, 0i64);
    let mut spark = vec![0i64; SPARK_MINUTES];
    for s in &sessions {
        let agent = known.agents.get(&s.agent_pubkey);
        let (mut row, files_changed) = session_row(store, &known, &turns, s)?;
        row.spark = vec![0; SPARK_MINUTES];
        add_to_spark(store, &s.id, now, &mut row.spark)?;
        assert_eq!(row.spark.len(), spark.len(), "session and total cover the same hour");
        for (total, sample) in spark.iter_mut().zip(&row.spark) {
            *total = total.saturating_add(*sample);
        }
        (tokens, cache_read, cost, tool_calls, files) = (tokens + row.tokens, cache_read + row.cache_read, cost + row.cost_usd, tool_calls + row.tool_calls, files + files_changed);
        // Every session counts toward the totals; only the roster's are listed.
        if roster.contains(&s.agent_pubkey) {
            if !agent_names.contains(&row.agent) && !agent.is_some_and(|a| a.archived_at.is_some()) {
                agent_names.push(row.agent.clone());
            }
            rows.push(row);
        }
    }
    for pk in &roster {
        if let Some(agent) = known.agents.get(pk)
            && agent.archived_at.is_none() && !agent_names.contains(&agent.name)
        { agent_names.push(agent.name.clone()); }
    }
    debug_assert!(rows.len() <= sessions.len());
    Ok(ManageData {
        thread_id: thread_id.to_string(),
        title: t.title.clone(),
        state: t.state,
        age: axel_tui::manage::duration_label(now - t.created_at),
        projects: summary.projects.iter().map(|p| p.path_hint.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.path_hint.display().to_string())).collect(),
        sessions: rows,
        spark,
        tokens,
        cache_read,
        cost_usd: cost,
        turns: count(turns.len()),
        tool_calls,
        files_changed: files,
        agents: agent_names,
        hosts: store.hosts()?.into_iter().map(|h| h.label).collect(),
        note,
        declutter: None,
    })
}

/// What every session row looks up, read once for the pane.
struct Known {
    agents: HashMap<String, axel_store::Agent>,
    statuses: HashMap<String, axel_store::Status>,
    contexts: HashMap<String, (i64, i64)>,
    local_env: String,
    /// The database's schema, which hosts' builds are compared with.
    database: i64,
    now: i64,
}

impl Known {
    fn load(store: &axel_store::Store, now: i64) -> Result<Known> {
        Ok(Known {
            agents: store.list_agents()?.into_iter().map(|a| (a.pubkey.clone(), a)).collect(),
            statuses: store.statuses()?.into_iter().map(|s| (s.session_id.clone(), s)).collect(),
            contexts: store.session_contexts()?.into_iter().map(|c| (c.session_id, (c.used, c.size))).collect(),
            local_env: store.local_environment()?.id,
            database: store.schema_version()?,
            now,
        })
    }
}

/// One session as the pane lists it, and the files its turns changed.
fn session_row(store: &axel_store::Store, known: &Known, turns: &[axel_store::Turn], s: &axel_store::Session) -> Result<(SessionRow, i64)> {
    let agent = known.agents.get(&s.agent_pubkey);
    let name = agent.map(|a| a.name.clone()).unwrap_or_else(|| s.agent_pubkey.chars().take(8).collect());
    let usage = store.usage(&s.id)?;
    let (tokens, cache_read, cost_usd) = usage.map(|u| (u.tokens(), u.cache_read(), u.cost_usd_est)).unwrap_or((0, 0, 0.0));
    let mine: Vec<_> = turns.iter().filter(|x| x.session_id == s.id).collect();
    let files = mine.iter().filter_map(|x| x.summary.changes.as_ref()).map(|c| count(c.files.len())).sum::<i64>();
    let host = (s.environment_id != known.local_env)
        .then(|| store.environment(&s.environment_id).ok().flatten().map_or_else(|| s.environment_label.clone(), |e| e.label));
    let runs = match agent.and_then(|a| a.model.clone()) {
        Some(m) => format!("{}/{m}", s.harness.as_str()),
        None => s.harness.as_str().to_string(),
    };
    let row = SessionRow {
        agent: name,
        color: agent.and_then(|a| a.color),
        runs,
        state: session_status(s, known.statuses.get(&s.id)),
        live: s.ended_at.is_none(),
        // Recorded on this machine only.
        host_schema: if host.is_none() { s.host_schema_state(known.database) } else { None },
        host,
        turns: count(mine.len()),
        tool_calls: mine.iter().map(|x| x.summary.tool_calls).sum(),
        tokens,
        cache_read,
        cost_usd,
        context: known.contexts.get(&s.id).copied(),
        duration_secs: s.ended_at.unwrap_or(known.now) - s.started_at,
        spark: Vec::new(),
    };
    Ok((row, files))
}

/// A count as the pane's integers hold it.
fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Add the session's tokens of the last hour to `spark`, a bar a minute.
fn add_to_spark(store: &axel_store::Store, session_id: &str, now: i64, spark: &mut [i64]) -> Result<()> {
    assert_eq!(spark.len(), SPARK_MINUTES);
    // The headline's own series, cache writes included, so the chart adds up to the tokens.
    for (slot, tokens) in spark.iter_mut().zip(store.session_usage_series(session_id, now, 60, SPARK_MINUTES)?) {
        *slot = slot.saturating_add(tokens);
    }
    Ok(())
}

/// What a session is doing, as the pane shows it.
fn session_status(s: &axel_store::Session, status: Option<&axel_store::Status>) -> SessionStatus {
    if s.ended_at.is_some() {
        return SessionStatus::Ended;
    }
    if s.state == SessionState::Paused {
        return SessionStatus::Paused;
    }
    match status {
        Some(st) => match st.state {
            StatusState::Working => SessionStatus::Working,
            StatusState::Blocked => SessionStatus::Blocked,
            StatusState::Done => SessionStatus::Done,
            StatusState::Error => SessionStatus::Error,
            StatusState::Idle => SessionStatus::Idle,
        },
        None => match s.state {
            SessionState::Running => SessionStatus::Working,
            SessionState::Blocked => SessionStatus::Blocked,
            SessionState::Starting | SessionState::Idle | SessionState::Paused | SessionState::Ended => SessionStatus::Idle,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axel_identity::{Keypair, Keystore, attest};
    use axel_store::{Harness, NewAgent, NewSession, RuntimeMode, SessionRuntime, Store};

    #[test]
    fn session_sparklines_stay_separate_and_sum_to_the_thread_chart() {
        let store = Store::open_memory().unwrap();
        let owner = Keypair::generate();
        let agent = Keypair::generate();
        store.insert_agent(&NewAgent {
            pubkey: agent.public().to_base58(), name: "atlas".into(), harness: Harness::Claude,
            model: None, effort: None, skills: vec![], prompt: None, color: None, runtime_mode: RuntimeMode::default(),
            auth_tag: Some(attest(&owner, &agent.public(), "").unwrap().to_tag()),
            profile_id: None, device: None,
        }).unwrap();
        let thread = store.create_thread(&owner, "usage", "usage", None).unwrap();
        let environment = store.local_environment().unwrap();
        for tokens in [17, 43] {
            let session = store.start_session(&agent, &NewSession {
                thread_id: thread.id.clone(), agent_pubkey: agent.public().to_base58(),
                environment_id: environment.id.clone(), environment_label: environment.label.clone(),
                project_repo_key: None, harness: Harness::Claude, runtime_mode: RuntimeMode::default(),
                resumed_from: None, runtime: SessionRuntime::Managed,
            }).unwrap();
            store.add_usage(&agent, &session.id, &axel_store::UsageDelta { input_tokens: tokens, ..Default::default() }, None).unwrap();
        }
        let data = load(&store, &thread.id, None).unwrap();
        let mut sums: Vec<i64> = data.sessions.iter().map(|s| {
            assert_eq!(s.spark.len(), SPARK_MINUTES);
            s.spark.iter().sum()
        }).collect();
        sums.sort();
        assert_eq!(sums, [17, 43]);
        assert_eq!(data.spark.iter().sum::<i64>(), 60);
    }

    #[test]
    fn cache_reads_ride_beside_the_tokens_to_the_totals() {
        let store = Store::open_memory().unwrap();
        let owner = Keypair::generate();
        let agent = Keypair::generate();
        store.insert_agent(&NewAgent {
            pubkey: agent.public().to_base58(), name: "atlas".into(), harness: Harness::Claude,
            model: None, effort: None, skills: vec![], prompt: None, color: None, runtime_mode: RuntimeMode::default(),
            auth_tag: Some(attest(&owner, &agent.public(), "").unwrap().to_tag()),
            profile_id: None, device: None,
        }).unwrap();
        let thread = store.create_thread(&owner, "usage", "usage", None).unwrap();
        let environment = store.local_environment().unwrap();
        let deltas = [
            axel_store::UsageDelta { input_tokens: 5, cache_write_tokens: 150_000, output_tokens: 30_000, cache_read_tokens: 4_000_000, ..Default::default() },
            // Only read from the cache.
            axel_store::UsageDelta { cache_read_tokens: 900_000, ..Default::default() },
            // Only wrote to it: a headline, and a chart to match.
            axel_store::UsageDelta { cache_write_tokens: 2_000, ..Default::default() },
        ];
        for delta in &deltas {
            let session = store.start_session(&agent, &NewSession {
                thread_id: thread.id.clone(), agent_pubkey: agent.public().to_base58(),
                environment_id: environment.id.clone(), environment_label: environment.label.clone(),
                project_repo_key: None, harness: Harness::Claude, runtime_mode: RuntimeMode::default(),
                resumed_from: None, runtime: SessionRuntime::Managed,
            }).unwrap();
            store.add_usage(&agent, &session.id, delta, None).unwrap();
        }
        let data = load(&store, &thread.id, None).unwrap();
        let mut rows: Vec<(i64, i64, i64)> = data.sessions.iter().map(|s| (s.tokens, s.cache_read, s.spark.iter().sum())).collect();
        rows.sort();
        assert_eq!(rows, [(0, 900_000, 0), (2_000, 0, 2_000), (180_005, 4_000_000, 180_005)], "each chart adds up to its headline");
        assert_eq!((data.tokens, data.cache_read), (182_005, 4_900_000));
        assert_eq!(data.spark.iter().sum::<i64>(), 182_005);
    }

    #[test]
    fn stopping_one_agent_preserves_other_agents_and_other_threads() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = Ctx { store: Store::open_memory().unwrap(), keystore: Keystore::open_at(temp.path().join("keys.json"), false).unwrap(), rex: None };
        let owner = ctx.owner().unwrap();
        let register = |name: &str| {
            let key = Keypair::generate();
            ctx.store.insert_agent(&NewAgent {
                pubkey: key.public().to_base58(), name: name.into(), harness: Harness::Claude,
                model: None, effort: None, skills: vec![], prompt: None, color: None, runtime_mode: RuntimeMode::default(),
                auth_tag: Some(attest(&owner, &key.public(), "").unwrap().to_tag()),
                profile_id: None, device: None,
            }).unwrap();
            key
        };
        let chosen = register("chosen");
        let peer = register("peer");
        let thread = ctx.store.create_thread(&owner, "here", "here", None).unwrap();
        let other = ctx.store.create_thread(&owner, "elsewhere", "elsewhere", None).unwrap();
        let environment = ctx.store.local_environment().unwrap();
        let start = |thread: &str, agent: &Keypair| ctx.store.start_session(agent, &NewSession {
            thread_id: thread.into(), agent_pubkey: agent.public().to_base58(),
            environment_id: environment.id.clone(), environment_label: environment.label.clone(),
            project_repo_key: None, harness: Harness::Claude, runtime_mode: RuntimeMode::default(),
            resumed_from: None, runtime: SessionRuntime::Managed,
        }).unwrap();
        let a = start(&thread.id, &chosen);
        let b = start(&thread.id, &chosen);
        let untouched_peer = start(&thread.id, &peer);
        let untouched_thread = start(&other.id, &chosen);
        let outcome = Outcome::StopAgent { agent: "chosen".into() };
        assert_eq!(act(&ctx, &thread.id, &outcome).unwrap(), Some("stopped chosen: 2 sessions".into()));
        for id in [&a.id, &b.id] {
            let session = ctx.store.get_session(id).unwrap().unwrap();
            assert!(session.ended_at.is_some());
            assert_eq!(session.ended_reason.as_deref(), Some("stopped by owner"));
        }
        for id in [&untouched_peer.id, &untouched_thread.id] {
            assert!(ctx.store.get_session(id).unwrap().unwrap().ended_at.is_none());
        }
        assert!(ctx.store.agent_by_name("chosen").unwrap().is_some());
        assert_eq!(act(&ctx, &thread.id, &outcome).unwrap(), Some("stopped chosen: 0 sessions".into()));
        act(&ctx, &thread.id, &Outcome::RemoveAgent { agent: "chosen".into() }).unwrap();
        assert!(!load(&ctx.store, &thread.id, None).unwrap().agents.contains(&"chosen".into()));
        assert!(ctx.store.agent_by_name("chosen").unwrap().is_some());
        assert!(ctx.store.get_session(&a.id).unwrap().is_some());
        assert!(ctx.store.thread_agents(&other.id).unwrap().contains(&chosen.public().to_base58()));
        assert!(ctx.store.get_session(&untouched_peer.id).unwrap().unwrap().ended_at.is_none());
    }
}
