use super::{Plan, journal, load_plan};
use anyhow::Result;
use axel_swarm::{AttemptPhase, Run, RunPhase};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    text::Line,
    widgets::{Block, Borders, Paragraph, Wrap},
};
use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

/// One-second redraws show progress without adding animation or database churn.
const REFRESH: Duration = Duration::from_secs(1);
/// A panel never polls forever if its controller vanishes.
const WATCH_MAX: Duration = Duration::from_secs(61 * 60);

pub(super) fn open(run: &str, rex: Option<&axel_rex::Rex>) -> Result<()> {
    if let Some(rex) = rex {
        let command = vec![
            std::env::current_exe()?.to_string_lossy().into_owned(),
            "swarm".into(),
            "watch".into(),
            run.into(),
        ];
        let env = vec![(
            "AXEL_HOME".into(),
            crate::paths::home().to_string_lossy().into_owned(),
        )];
        rex.new_floating_terminal_with_focus(
            "swarm",
            [0.10, 0.10, 0.80, 0.75],
            &command,
            None,
            &env,
            true,
        )?;
        Ok(())
    } else {
        watch(run)
    }
}

pub(super) fn summary(state: &Run, plan: &Plan) -> String {
    let accepted = state.tasks.values().filter(|task| task.is_accepted).count();
    let heading = if accepted == state.tasks.len() {
        "Complete"
    } else if matches!(state.phase, RunPhase::Cancelling | RunPhase::Cancelled) {
        "Cancelled / stopping"
    } else if state
        .attempts
        .values()
        .any(|attempt| attempt.phase == AttemptPhase::Unknown)
    {
        "Needs attention: unknown worker outcome"
    } else if state.active() == 0 && !state.attempts.is_empty() {
        "Stopped: inspect worker reports and controller.log"
    } else {
        "Researching"
    };
    let mut text = format!(
        "{heading}\nThread {}\nReports {accepted}/{} · active {}/{}\nAccounted estimate ${:.4} / ${:.2}\n\n",
        state.spec.root_thread,
        state.tasks.len(),
        state.active(),
        state.spec.limits.active_max,
        state.committed_microusd() as f64 / 1_000_000.0,
        state.spec.limits.spend_microusd_max as f64 / 1_000_000.0
    );
    for (id, task) in &state.tasks {
        let index = usize::try_from(id.0 - 1).expect("bounded task id");
        let name = plan
            .agents
            .get(index)
            .map_or("synthesis", |agent| agent.name.as_str());
        let phase = if task.is_accepted {
            "report ready"
        } else {
            match task
                .current_attempt
                .and_then(|id| state.attempts.get(&id))
                .map(|attempt| &attempt.phase)
            {
                None => "queued",
                Some(AttemptPhase::Reserved) => "reserved",
                Some(AttemptPhase::Launching) => "starting",
                Some(AttemptPhase::Running { .. }) => "working",
                Some(AttemptPhase::Unknown) => "unknown: resources retained",
                Some(AttemptPhase::Exited { .. }) => "ended without accepted report",
            }
        };
        text.push_str(&format!("{}  {:<16} {phase}\n", id.0, safe_text(name)));
    }
    if let Some((_, task)) = state.tasks.last_key_value()
        && task.is_accepted
        && let Some(id) = task.current_attempt
        && let Some(evidence) = &state.attempts[&id].evidence
    {
        text.push_str(&format!(
            "\nFinal synthesis\n{}\n",
            evidence
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .collect::<String>()
        ));
    }
    text.push_str("\nEstimates include full reservations when usage is unavailable.\nNative provider children are not independently controlled.\n");
    text
}

pub(super) fn watch(run: &str) -> Result<()> {
    let plan = load_plan(run)?;
    let mut store = journal()?;
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        println!("{}", summary(&store.state(run)?, &plan));
        return Ok(());
    }
    terminal::enable_raw_mode()?;
    let guard = Screen;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let expires = Instant::now() + WATCH_MAX;
    let mut notice = String::new();
    let mut previous_activity = String::new();
    while Instant::now() < expires {
        let state = store.state(run)?;
        let activity = activity_reports(&state, &plan);
        if activity != previous_activity {
            io::stdout().write_all(activity.as_bytes())?;
            io::stdout().flush()?;
            previous_activity = activity;
        }
        terminal.draw(|frame| render(frame, &summary(&state, &plan), &notice))?;
        if event::poll(REFRESH)?
            && let Event::Key(key) = event::read()?
        {
            if key.kind == KeyEventKind::Release {
                continue;
            }
            if key.code == KeyCode::Char('c')
                && key.modifiers.contains(event::KeyModifiers::CONTROL)
            {
                break;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char('c') => {
                    notice = match super::owner_only().and_then(|()| super::cancel(run)) {
                        Ok(()) => "Cancellation requested; waiting for confirmed exits".into(),
                        Err(error) => error.to_string(),
                    }
                }
                KeyCode::Char('t') if axel_rex::detect().is_some() => {
                    notice = match super::super::ui::open_split(run) {
                        Ok(()) => "Thread opened".into(),
                        Err(error) => error.to_string(),
                    }
                }
                KeyCode::Char('t') => {
                    notice = format!("Open another terminal: axel thread open {run}")
                }
                _ => {} // Other keys do not mutate a run.
            }
        }
    }
    drop(guard);
    Ok(())
}

/// A bounded root plus one child per admitted task, never a percentage of model work.
fn activity_reports(run: &Run, plan: &Plan) -> String {
    use axel_rex::osc::{Report, State, encode};
    assert!(
        !run.tasks.is_empty(),
        "a displayed swarm has admitted tasks"
    );
    assert!(run.tasks.len() <= super::AGENTS_MAX + 1, "pilot task limit");
    let completed = run.tasks.values().filter(|task| task.is_accepted).count();
    let progress = u8::try_from(completed * 100 / run.tasks.len()).expect("percentage fits u8");
    let mut children = String::new();
    let mut has_error = false;
    let mut has_blocked = false;
    for (id, task) in &run.tasks {
        let phase = task
            .current_attempt
            .and_then(|attempt| run.attempts.get(&attempt))
            .map(|attempt| &attempt.phase);
        let (state, message) = task_activity(task.is_accepted, phase, run.phase);
        has_error |= state == State::Error;
        has_blocked |= state == State::Blocked;
        let index = usize::try_from(id.0 - 1).expect("bounded task id");
        let title = plan
            .agents
            .get(index)
            .map_or("Synthesis", |worker| worker.name.as_str());
        let record_id = format!("task/{}", id.0);
        children.push_str(&encode(&Report {
            state,
            id: Some(&record_id),
            app: Some("axel"),
            title: Some(title),
            msg: Some(message),
            ..Default::default()
        }));
    }
    let state = if completed == run.tasks.len() {
        State::Done
    } else if run.phase == RunPhase::Cancelled {
        State::Idle
    } else if has_error {
        State::Error
    } else if has_blocked || run.phase == RunPhase::Paused {
        State::Blocked
    } else {
        State::Working
    };
    let message = format!(
        "{completed}/{} tasks complete · {} active · ${:.2} / ${:.2} estimated{}",
        run.tasks.len(),
        run.active(),
        run.committed_microusd() as f64 / 1_000_000.0,
        run.spec.limits.spend_microusd_max as f64 / 1_000_000.0,
        if run.phase == RunPhase::Cancelling {
            " · stopping"
        } else {
            ""
        }
    );
    let title = activity_title(run);
    let mut reports = encode(&Report {
        state,
        app: Some("axel"),
        title: Some(&title),
        msg: Some(&message),
        progress: Some(progress),
        ..Default::default()
    });
    reports.push_str(&children);
    reports
}

fn activity_title(run: &Run) -> String {
    let (_, task) = run.tasks.first_key_value().expect("nonempty tasks");
    let brief = task.brief.split_once("\n\n").map_or(task.brief.as_str(), |(_, brief)| brief);
    format!("Swarm: {brief}")
}

fn task_activity(
    accepted: bool,
    phase: Option<&AttemptPhase>,
    run: RunPhase,
) -> (axel_rex::osc::State, &'static str) {
    use axel_rex::osc::State;
    if accepted {
        return (State::Done, "Report ready");
    }
    if run == RunPhase::Cancelled {
        return (State::Idle, "Cancelled");
    }
    match phase {
        None => (State::Idle, "Queued"),
        Some(AttemptPhase::Reserved) => (State::Working, "Reserved"),
        Some(AttemptPhase::Launching) => (State::Working, "Starting"),
        Some(AttemptPhase::Running { waiting: false }) => (State::Working, "Researching"),
        Some(AttemptPhase::Running { waiting: true }) => (State::Blocked, "Waiting for input"),
        Some(AttemptPhase::Unknown) => (State::Error, "Unknown outcome; inspect worker logs"),
        Some(AttemptPhase::Exited { .. }) => (State::Error, "Ended without an accepted report"),
    }
}

fn render(frame: &mut ratatui::Frame, text: &str, notice: &str) {
    let [body, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).areas(frame.area());
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(Block::default().title(" Swarm ").borders(Borders::ALL)),
        body,
    );
    let lines = vec![
        Line::styled(
            "q detach · c cancel · t open thread",
            axel_tui::theme::accent_bold(),
        ),
        Line::raw(safe_text(notice)),
    ];
    frame.render_widget(Paragraph::new(lines), footer);
}

fn safe_text(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .collect()
}

struct Screen;
impl Drop for Screen {
    fn drop(&mut self) {
        // Detaching the view must not leave orphaned worker records in its terminal.
        let clear = axel_rex::osc::encode(&axel_rex::osc::Report::new(axel_rex::osc::State::Clear));
        if let Err(error) = io::stdout()
            .write_all(clear.as_bytes())
            .and_then(|()| io::stdout().flush())
        {
            eprintln!("clearing swarm activity: {error}");
        }
        if let Err(error) = terminal::disable_raw_mode() {
            eprintln!("restoring terminal input: {error}");
        }
        if let Err(error) = execute!(io::stdout(), LeaveAlternateScreen) {
            eprintln!("restoring terminal screen: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activity_counts_tasks_and_distinguishes_done_cancelled_and_unknown() {
        use axel_swarm::{Attempt, AttemptId, Limits, RunSpec, RunStore, Task, TaskId};
        let dir = tempfile::tempdir().unwrap();
        let mut journal = RunStore::open(&dir.path().join("runs.db")).unwrap();
        journal
            .create(&RunSpec {
                run_id: "run".into(),
                root_thread: "thread".into(),
                controller_environment: "local".into(),
                limits: Limits {
                    active_max: 2,
                    starts_max: 3,
                    tasks_max: 3,
                    depth_max: 1,
                    commands_max: 128,
                    spend_microusd_max: 5_000_000,
                    lease_ms: 1000,
                    deadline_ms: 2000,
                },
            })
            .unwrap();
        let mut run = journal.state("run").unwrap();
        for id in 1..=3 {
            run.tasks.insert(
                TaskId(id),
                Task {
                    brief: "Instructions\n\nCompare Rust options".into(),
                    dependencies: vec![],
                    current_attempt: None,
                    is_accepted: id == 1,
                },
            );
        }
        let plan = Plan {
            version: 1,
            run_id: "run".into(),
            cwd: dir.path().into(),
            agents: vec![
                super::super::Worker {
                    name: "scout".into(),
                    pubkey: "one".into(),
                },
                super::super::Worker {
                    name: "critic".into(),
                    pubkey: "two".into(),
                },
            ],
            reservation_microusd: 1_000_000,
            caller: None,
        };
        let report = activity_reports(&run, &plan);
        assert!(report.starts_with("\x1b]7501;state=working:progress=33:app=axel"));
        assert!(report.contains("state=done:id=task/1"));
        assert!(report.contains("state=idle:id=task/3"));
        run.tasks.get_mut(&TaskId(2)).unwrap().current_attempt = Some(AttemptId(1));
        run.attempts.insert(
            AttemptId(1),
            Attempt {
                task: TaskId(2),
                parent: None,
                depth: 1,
                lease_until_ms: 1000,
                reservation_microusd: 1_000_000,
                evidence: None,
                session_id: None,
                phase: AttemptPhase::Unknown,
            },
        );
        assert!(activity_reports(&run, &plan).starts_with("\x1b]7501;state=error:"));
        run.phase = RunPhase::Cancelled;
        assert!(activity_reports(&run, &plan).starts_with("\x1b]7501;state=idle:"));
        for task in run.tasks.values_mut() {
            task.is_accepted = true;
        }
        let done = activity_reports(&run, &plan);
        assert!(done.starts_with("\x1b]7501;state=done:"));
        assert!(
            !done.contains("progress="),
            "terminal states carry no percentage"
        );
    }

    #[test]
    fn panel_keeps_progress_and_controls_visible_in_a_small_terminal() {
        for (width, height) in [(40, 12), (80, 24)] {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            let frame = terminal.draw(|frame| render(frame, "Researching\nReports 1/3 · active 1/2\nscout  report ready\ncritic working", "Cancellation requested")).unwrap();
            let text: String = frame
                .buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            for expected in [
                "Swarm",
                "Reports 1/3",
                "scout",
                "critic",
                "q detach",
                "c cancel",
                "Cancellation requested",
            ] {
                assert!(
                    text.contains(expected),
                    "missing {expected} at {width}x{height}: {text}"
                );
            }
        }
    }
}
