//! The thread as a plain terminal stream (the top pane of a split thread).
//!
//! No alternate screen or mouse capture: finished rows are
//! printed once and become ordinary scrollback, so the terminal scrolls,
//! searches and selects them itself.  Only the **live tail** — rows still
//! streaming or running, a pending approval, the "working" line — is redrawn
//! in place at the bottom (cursor up + clear), the way inline CLIs do it.

use std::collections::HashSet;
use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use axel_i18n::t;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::glue;
use crate::model::{ItemBody, ItemKind, ItemStatus, ThreadItem};
use crate::theme;
use crate::thread::{Row, ThreadView};
use crate::util::now_secs;
use crate::view::thread_view::row_lines;

const TICK: Duration = Duration::from_millis(250);
const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];
/// The busy mark in the terminal's title: the braille spinner Codex animates
/// in its own, one frame a tick.
const TITLE_SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// What the read-only stream passes on: typing for its composer, or one of
/// the composer's pane shortcuts, so they work with the message pane focused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamInput {
    Text(String),
    /// Ctrl+D: the thread controls.
    Controls,
    /// Ctrl+T: a terminal at the thread's directory.
    Terminal,
    /// Ctrl+P: the system file manager at the thread directory.
    Directory,
}

/// Forward input from the read-only stream (see [`StreamInput`]).
pub type RedirectInputFn<'a> = dyn Fn(StreamInput) -> Result<()> + 'a;

/// Follow `thread_id` until the process is killed (the pane closes with its window).
pub fn run_stream(store: &axel_store::Store, owner_pk: &str, thread_id: &str, redirect_input: Option<&RedirectInputFn<'_>>) -> Result<()> {
    let _input = redirect_input.map(|_| RawInput::new()).transpose()?;
    let mut out = std::io::stdout();
    let data = glue::load_thread(store, owner_pk, thread_id, now_secs())?;
    let mut view = ThreadView::new(thread_id, data);
    // Inside Rex, each run of tool calls links to its details (see `ToolsLink`).
    let links = axel_rex::detect().map(|rex| crate::util::ToolsLink {
        thread: thread_id.to_string(),
        fold: String::new(),
        session: rex.session,
        server: rex.server,
    });
    let mut s = Stream { links, ..Default::default() };
    write!(out, "\x1b[?25l")?; // the cursor would blink under the live tail
    let mut width = WidthWatch::default();
    // Each agent's state, as OSC 7501 records of this pane: the agents' own
    // panes are minimized, so this is where Rex (and its Activity) sees them.
    let mut reports = Reported::default();
    loop {
        reports.write(&mut out, &view, s.tick)?;
        print_tick(&mut out, &mut s, &mut width, &view)?;
        out.flush()?;
        if let Some(redirect) = redirect_input {
            if forward_input(redirect)? == Forwarded::Quit {
                return Ok(());
            }
        } else {
            std::thread::sleep(TICK);
        }
        s.tick += 1;
        // A failed read keeps the thread as last read; the next tick reads it again.
        if let Ok(d) = glue::load_thread(store, owner_pk, thread_id, now_secs()) {
            view.set_data(d);
        }
    }
}

/// What this pane last reported to Rex: each agent's record, and the thread's.
#[derive(Default)]
struct Reported {
    agents: Vec<AgentRecord>,
    root: Option<String>,
    title: Option<String>,
}

impl Reported {
    /// Write the records that changed since the last tick.
    fn write(&mut self, out: &mut impl Write, view: &ThreadView, tick: usize) -> Result<()> {
        let now = agent_records(&view.data);
        let reports = status_reports(&self.agents, &now);
        if !reports.is_empty() {
            // An agent finished, or stopped to wait for you: the bell, as
            // Claude Code rings it (Rex plays its sound).
            if chime(&self.agents, &now) {
                out.write_all(b"\x07")?;
            }
            out.write_all(reports.as_bytes())?;
            self.agents = now;
        }
        // The thread as a whole, in the record with no id: what the tab shows.
        let root = root_report(&view.data.title, &self.agents);
        if self.root.as_ref() != Some(&root) {
            out.write_all(root.as_bytes())?;
            self.root = Some(root);
        }
        // The terminal's title, which a tab shows: it spins while an agent works.
        let title = terminal_title(&view.data.title, &self.agents, tick);
        if self.title.as_ref() != Some(&title) {
            out.write_all(title.as_bytes())?;
            self.title = Some(title);
        }
        Ok(())
    }
}

/// Print what changed this tick, at the pane's current size.
fn print_tick(out: &mut impl Write, s: &mut Stream, width: &mut WidthWatch, view: &ThreadView) -> Result<()> {
    // A terminal that can't say its size gets a common one.
    let (w, h) = crossterm::terminal::size().unwrap_or((100, 40));
    // Everything is wrapped to the pane's width once, when printed: print
    // only at a settled width, and when it settles on another, print it
    // all again (the old lines, and the tail redrawn over them, wouldn't fit).
    // A pane grown shorter (the composer took rows) than the live tail it
    // shows can't redraw that tail in place: the cursor can't climb past
    // the top. Print it all again, as for a new width.
    let tail_overflows = !s.tail_fits(h);
    // Declutter was switched, or an agent's level changed: other rows show
    // now, and the ones in scrollback can't be taken back. Print it all again.
    let view_changed = s.shows.as_ref().is_some_and(|shows| *shows != shows_of(view));
    let print = match width.on_tick(w) {
        Width::Same if tail_overflows || view_changed => {
            write!(out, "\x1b[H\x1b[2J\x1b[3J{}\r\n", to_ansi(&header_line(view)))?;
            s.forget();
            true
        }
        Width::Wait => false,
        Width::First => {
            // The pane starts with the login banner (`Last login: …`): clear it.
            write!(out, "\x1b[H\x1b[2J\x1b[3J{}\r\n", to_ansi(&header_line(view)))?;
            true
        }
        Width::Reprint => {
            write!(out, "\x1b[H\x1b[2J\x1b[3J{}\r\n", to_ansi(&header_line(view)))?;
            s.forget();
            true
        }
        Width::Same => true,
    };
    if print {
        s.shows = Some(shows_of(view));
        let frame = s.frame(view, w as usize, h as usize);
        if !frame.is_empty() {
            out.write_all(frame.as_bytes())?;
        }
    }
    Ok(())
}

/// Whether the stream goes on after its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Forwarded {
    Continue,
    /// ^C: close the stream.
    Quit,
}

/// Forward what is typed for one tick: runs of text together, shortcuts on their own.
fn forward_input(redirect: &RedirectInputFn<'_>) -> Result<Forwarded> {
    let deadline = std::time::Instant::now() + TICK;
    while let Some(wait) = deadline.checked_duration_since(std::time::Instant::now()) {
        if !event::poll(wait)? {
            break;
        }
        let mut text = String::new();
        // The first event, then any input already queued behind it.
        let mut first = true;
        while first || event::poll(Duration::ZERO)? {
            first = false;
            let ev = event::read()?;
            if is_ctrl(&ev, 'c') {
                return Ok(Forwarded::Quit);
            }
            match shortcut(&ev) {
                Some(sc) => {
                    // Text typed before the shortcut goes first.
                    if !text.is_empty() {
                        redirect(StreamInput::Text(std::mem::take(&mut text)))?;
                    }
                    redirect(sc)?;
                }
                None => text.extend(typed_text(ev)),
            }
        }
        if !text.is_empty() {
            redirect(StreamInput::Text(text))?;
        }
    }
    Ok(Forwarded::Continue)
}

/// Read text immediately without echo, leaving scrollback and selection alone.
struct RawInput;

impl RawInput {
    fn new() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let guard = Self;
        crossterm::execute!(std::io::stdout(), event::EnableBracketedPaste)?;
        Ok(guard)
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        // Teardown can't report: a terminal that refuses these is already gone.
        let _ = crossterm::execute!(std::io::stdout(), event::DisableBracketedPaste, crossterm::cursor::Show);
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn is_ctrl(ev: &Event, c: char) -> bool {
    matches!(ev, Event::Key(k) if k.kind != KeyEventKind::Release && k.code == KeyCode::Char(c) && k.modifiers.contains(KeyModifiers::CONTROL))
}

/// The composer's pane shortcuts, honoured here too: ^D controls, ^T terminal.
fn shortcut(ev: &Event) -> Option<StreamInput> {
    if is_ctrl(ev, 'd') {
        Some(StreamInput::Controls)
    } else if is_ctrl(ev, 'p') {
        Some(StreamInput::Directory)
    } else if is_ctrl(ev, 't') {
        Some(StreamInput::Terminal)
    } else {
        None
    }
}

fn typed_text(ev: Event) -> Option<String> {
    match ev {
        Event::Paste(text) => Some(text),
        Event::Key(key) if key.kind != KeyEventKind::Release && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META) => {
            match key.code {
                KeyCode::Char(c) => Some(c.to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;
    use crossterm::event::KeyEvent;

    #[test]
    fn typing_and_paste_are_preserved_but_navigation_and_shortcuts_are_not_text() {
        for c in ['a', '1', ' ', 'é', '🦀'] {
            assert_eq!(typed_text(Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))), Some(c.to_string()));
        }
        assert_eq!(typed_text(Event::Key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT))), Some("A".into()));
        let pasted = "first\nsecond\r\nthird 🦀";
        assert_eq!(typed_text(Event::Paste(pasted.into())), Some(pasted.into()));
        for code in [KeyCode::Up, KeyCode::Down, KeyCode::PageUp, KeyCode::Enter, KeyCode::Tab, KeyCode::Esc] {
            assert_eq!(typed_text(Event::Key(KeyEvent::new(code, KeyModifiers::NONE))), None);
        }
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SUPER] {
            assert_eq!(typed_text(Event::Key(KeyEvent::new(KeyCode::Char('c'), modifiers))), None);
        }
        let mut released = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        released.kind = KeyEventKind::Release;
        assert_eq!(typed_text(Event::Key(released)), None);
    }

    #[test]
    fn ctrl_d_and_ctrl_t_are_the_composer_shortcuts() {
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        assert_eq!(shortcut(&ctrl('d')), Some(StreamInput::Controls));
        assert_eq!(shortcut(&ctrl('t')), Some(StreamInput::Terminal));
        assert_eq!(shortcut(&ctrl('p')), Some(StreamInput::Directory));
        assert_eq!(shortcut(&ctrl('x')), None);
        assert_eq!(shortcut(&Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))), None, "a plain d is text");
    }
}

/// One agent's OSC 7501 record in the thread's pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRecord {
    /// The record id: the agent's name, lowercased.
    pub id: String,
    pub state: axel_rex::osc::State,
    pub kind: Option<axel_rex::osc::Kind>,
    pub message: Option<String>,
    pub progress: Option<u8>,
    /// An error another agent has moved past: it reported since, so the
    /// thread is no longer stuck on it.  It stays this agent's own state; it
    /// no longer makes the thread's.
    pub superseded: bool,
}

/// A record per agent with a live session on the thread, from its status,
/// blocked records saying on what (a question or a permission).
pub fn agent_records(d: &crate::model::ThreadData) -> Vec<AgentRecord> {
    use crate::model::{ItemKind, ItemStatus, StatusState};
    use axel_rex::osc::{Kind, State};
    // Each record with when its status was last reported (0 when never).
    let mut out: Vec<(AgentRecord, i64)> = Vec::new();
    for s in &d.live_sessions {
        let id = s.agent_name.to_lowercase();
        if out.iter().any(|(r, _)| r.id == id) {
            continue;
        }
        let status = d.agents.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(&s.agent_name)).map(|(_, _, st)| *st).unwrap_or(StatusState::Idle);
        let state = match status {
            StatusState::Working => State::Working,
            StatusState::Blocked => State::Blocked,
            StatusState::Done => State::Done,
            StatusState::Error => State::Error,
            StatusState::Idle => State::Idle,
        };
        let kind = (state == State::Blocked).then(|| {
            let pending = d.items.iter().find(|it| {
                it.status == Some(ItemStatus::Pending)
                    && matches!(it.kind, ItemKind::Question | ItemKind::Permission)
                    && it.agent.as_ref().is_some_and(|(n, _)| n.eq_ignore_ascii_case(&s.agent_name))
            });
            match pending.map(|it| it.kind) {
                Some(ItemKind::Question) => Kind::Question,
                _ => Kind::Permission,
            }
        });
        let stored = d.session_statuses.iter().filter(|status_row| {
            status_row.state == status && d.live_sessions.iter().any(|session| {
                session.id == status_row.session_id && session.agent_name.eq_ignore_ascii_case(&s.agent_name)
            })
        }).max_by_key(|status_row| status_row.updated_at);
        let session = stored.map_or(s.id.as_str(), |row| row.session_id.as_str());
        let message = activity_message(d, session, state).or_else(|| stored.and_then(|row| {
            row.msg.as_ref().filter(|msg| !msg.trim().is_empty()).or(row.title.as_ref()).cloned()
        }));
        let kind = stored.and_then(|row| row.kind).map(|kind| match kind {
            axel_store::BlockedKind::Question => Kind::Question,
            axel_store::BlockedKind::Permission => Kind::Permission,
            axel_store::BlockedKind::Auth => Kind::Auth,
        }).or(kind);
        let updated_at = stored.map_or(0, |row| row.updated_at);
        out.push((AgentRecord { id, state, kind, message, progress: stored.and_then(|row| row.progress), superseded: false }, updated_at));
    }
    mark_superseded(out)
}

/// Mark each error that another agent reported after: the owner has moved on
/// from it (another agent took over the work), so it no longer makes the
/// thread's state.
fn mark_superseded(records: Vec<(AgentRecord, i64)>) -> Vec<AgentRecord> {
    use axel_rex::osc::State;
    let latest_other = |id: &str| records.iter().filter(|(r, _)| r.id != id && r.state != State::Error).map(|(_, at)| *at).max();
    let marked: Vec<AgentRecord> = records
        .iter()
        .map(|(record, at)| {
            let superseded = record.state == State::Error && latest_other(&record.id).is_some_and(|other| other > *at);
            AgentRecord { superseded, ..record.clone() }
        })
        .collect();
    debug_assert!(marked.iter().all(|r| !r.superseded || r.state == State::Error), "only an error is superseded");
    marked
}

/// Prefer the actionable question or current tool over a generic turn label.
fn activity_message(data: &crate::model::ThreadData, session: &str, state: axel_rex::osc::State) -> Option<String> {
    use crate::model::{ItemBody, ItemStatus};
    use axel_rex::osc::State;
    data.items.iter().rev().filter(|item| item.session_id == session).find_map(|item| {
        match (&item.body, item.status, state) {
            (ItemBody::Choice { prompt, .. }, Some(ItemStatus::Pending), State::Blocked) => Some(prompt.clone()),
            (ItemBody::Tool { summary, .. }, Some(ItemStatus::Running | ItemStatus::Pending), State::Working) => Some(summary.clone()),
            _ => None,
        }
    })
}

/// The reports that bring Rex from `before` to `now`: changed records in
/// full (each report replaces its record), and `clear` for agents that left.
pub fn status_reports(before: &[AgentRecord], now: &[AgentRecord]) -> String {
    use axel_rex::osc::{Report, State, encode};
    let mut out = String::new();
    for r in now.iter().filter(|r| !before.contains(r)) {
        out.push_str(&encode(&Report { state: r.state, id: Some(&r.id), kind: r.kind, progress: r.progress, app: Some("axel"), title: Some(&r.id), msg: r.message.as_deref() }));
    }
    for r in before.iter().filter(|r| !now.iter().any(|n| n.id == r.id)) {
        out.push_str(&encode(&Report { state: State::Clear, id: Some(&r.id), kind: None, progress: None, app: None, title: None, msg: None }));
    }
    out
}

/// An agent went from something else to done (finished) or blocked (waiting
/// for you). Agents already there when the pane opened don't count.
pub fn chime(before: &[AgentRecord], now: &[AgentRecord]) -> bool {
    use axel_rex::osc::State;
    now.iter().any(|r| {
        matches!(r.state, State::Done | State::Blocked) && before.iter().any(|b| b.id == r.id && b.state != r.state)
    })
}

/// The thread as a whole: what the pane's root record shows, and what the
/// Activity publisher puts for a thread with no pane open (issue #21).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadActivity {
    pub state: axel_rex::osc::State,
    pub kind: Option<axel_rex::osc::Kind>,
    /// The most urgent agent's message, else each agent's state.
    pub detail: Option<String>,
}

/// The most urgent agent state (blocked, error, working, done, then idle),
/// with that agent's kind and message.
pub fn thread_activity(agents: &[AgentRecord]) -> ThreadActivity {
    use axel_rex::osc::State;
    let rank = |s: State| match s {
        State::Blocked => 4,
        State::Error => 3,
        State::Working => 2,
        State::Done => 1,
        _ => 0,
    };
    // An error another agent has moved past doesn't make the thread failed.
    let top = agents.iter().filter(|r| !r.superseded).max_by_key(|r| rank(r.state));
    let state = top.map_or(State::Idle, |r| r.state);
    let kind = top.and_then(|r| r.kind);
    let detail = top.and_then(|record| record.message.as_ref().map(|message| format!("{}: {message}", record.id)))
        .unwrap_or_else(|| agents.iter().map(|r| format!("{} {}", r.id, r.state.as_str())).collect::<Vec<_>>().join(" · "));
    ThreadActivity { state, kind, detail: (!detail.is_empty()).then_some(detail) }
}

/// The pane's root record: [`thread_activity`] under the thread's title.
pub fn root_report(title: &str, agents: &[AgentRecord]) -> String {
    use axel_rex::osc::{Report, encode};
    let activity = thread_activity(agents);
    encode(&Report { state: activity.state, id: None, kind: activity.kind, progress: None, app: Some("axel"), title: Some(title), msg: activity.detail.as_deref() })
}

/// The pane's terminal title (OSC 2): the thread's title, behind a spinner
/// frame while an agent works. OSC 7501 has no animation of its own, so this
/// is how a tab shows work going on, as Codex's does. A thread that is
/// blocked or idle gets the bare title: it would be wrong to look busy then.
pub fn terminal_title(title: &str, agents: &[AgentRecord], tick: usize) -> String {
    use axel_rex::osc::{State, TITLE_MAX_BYTES, sanitize};
    // Sanitised: a control character in the thread's title would end the sequence early.
    let title = sanitize(title, TITLE_MAX_BYTES);
    let is_blocked = agents.iter().any(|r| r.state == State::Blocked);
    let is_working = agents.iter().any(|r| r.state == State::Working);
    if is_working && !is_blocked {
        let frame = TITLE_SPINNER[tick % TITLE_SPINNER.len()];
        return format!("\x1b]2;{frame} {title}\x1b\\");
    }
    format!("\x1b]2;{title}\x1b\\")
}

/// What the pane's width says to do this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    /// Not settled yet: print nothing.
    Wait,
    /// Settled for the first time: print the thread.
    First,
    /// Unchanged: carry on.
    Same,
    /// Settled on a new width: clear the pane and print it all again.
    Reprint,
}

/// A width counts once it has held for this many ticks.
const SETTLE_TICKS: u8 = 2;

/// Tracks the pane's width across ticks (see [`Width`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct WidthWatch {
    /// The width everything on screen was wrapped to.
    drawn: Option<u16>,
    /// A width seen, and for how many ticks in a row.
    seen: Option<(u16, u8)>,
}

impl WidthWatch {
    pub fn on_tick(&mut self, w: u16) -> Width {
        if self.drawn == Some(w) {
            self.seen = None;
            return Width::Same;
        }
        let ticks = match self.seen {
            Some((sw, n)) if sw == w => n + 1,
            _ => 1,
        };
        self.seen = Some((w, ticks));
        if ticks < SETTLE_TICKS {
            return Width::Wait;
        }
        self.seen = None;
        let first = self.drawn.is_none();
        self.drawn = Some(w);
        if first { Width::First } else { Width::Reprint }
    }
}

#[derive(Default)]
struct Stream {
    /// Row keys already printed to scrollback.
    committed: HashSet<String>,
    /// Rows the live tail occupies right now (to erase before redrawing): a
    /// line wider than the pane wraps onto more than one.
    live_lines: usize,
    /// The live tail as last drawn, to skip identical redraws.
    last_live: Vec<String>,
    tick: usize,
    /// Where fold lines link to (the fold filled in per row); `None` outside Rex.
    links: Option<crate::util::ToolsLink>,
    /// What decided the rows on screen (see [`shows_of`]); `None` before the first tick.
    shows: Option<Shows>,
}

/// What decides which rows a thread shows, beyond its items: the declutter
/// switch and each agent's level.
type Shows = (bool, Vec<(String, crate::model::Declutter)>);

fn shows_of(v: &ThreadView) -> Shows {
    (v.data.declutter, v.data.declutter_levels.clone())
}

/// Each attachment chip under a message links to its file, shown in Finder
/// on a click (see `RevealLink`).
fn link_chips(lines: &mut [String], it: &ThreadItem, width: usize) {
    if it.attachments.is_empty() {
        return;
    }
    let indent = crate::view::thread_view::chips_indent(it);
    let (parts, _) = crate::attach::chip_parts(&it.attachments, width.saturating_sub(indent), None);
    let Some(line) = lines.iter_mut().rev().find(|l| l.contains('📎')) else { return };
    let mut out = String::new();
    let mut rest = line.as_str();
    for p in &parts {
        let Some(at) = rest.find(&p.text) else { return };
        let url = crate::util::RevealLink { path: it.attachments[p.index].to_string_lossy().into_owned() }.url();
        out.push_str(&rest[..at]);
        out.push_str(&crate::util::hyperlink(&url, &p.text));
        rest = &rest[at + p.text.len()..];
    }
    out.push_str(rest);
    *line = out;
}

impl Stream {
    /// The live tail on screen still fits a pane `height` rows tall (with the
    /// row the cursor sits on).
    fn tail_fits(&self, height: u16) -> bool {
        self.live_lines + 2 <= usize::from(height)
    }

    /// Nothing is on screen any more (it was cleared): print it all next frame.
    fn forget(&mut self) {
        self.committed.clear();
        self.live_lines = 0;
        self.last_live.clear();
    }

    /// A row as terminal output; a run of tool calls links to its details.
    fn row_ansi(&self, v: &ThreadView, row: &Row, width: usize) -> Vec<String> {
        let mut lines: Vec<String> = render_row(v, row, width).iter().map(to_ansi).collect();
        if let (Row::Fold(idx), Some(base), Some(first)) = (row, &self.links, lines.first_mut()) {
            let link = crate::util::ToolsLink { fold: v.data.items[idx[0]].id.clone(), ..base.clone() };
            *first = crate::util::hyperlink(&link.url(), first);
        }
        // The change line under a turn opens that turn's diff.
        if let (Row::Changes(i), Some(base), Some(first)) = (row, &self.links, lines.first_mut()) {
            let it = &v.data.items[*i];
            let link = crate::util::DiffLink {
                thread: base.thread.clone(),
                session_id: it.session_id.clone(),
                turn: it.turn,
                rex_session: base.session.clone(),
                server: base.server.clone(),
            };
            *first = crate::util::hyperlink(&link.url(), first);
        }
        if let Row::Prose(i) = row {
            link_chips(&mut lines, &v.data.items[*i], width);
        }
        // Each agent's activity line opens what it did in that stretch.
        if let (Row::Quiet { after, idxs }, Some(base)) = (row, &self.links) {
            let items = &v.data.items;
            let quiet = crate::declutter::quiet(&v.data, idxs);
            for (line, agent) in lines.iter_mut().zip(&quiet.agents) {
                let link = crate::util::ActivityLink {
                    thread: base.thread.clone(),
                    after: crate::thread::quiet_anchor(items, *after).to_string(),
                    agent: agent.name.clone(),
                    session: base.session.clone(),
                    server: base.server.clone(),
                };
                *line = crate::util::hyperlink(&link.url(), line);
            }
        }
        lines
    }

    /// The bytes to write this tick: erase the old tail, print newly finished
    /// rows, draw the new tail.  Empty when nothing changed.
    fn frame(&mut self, v: &ThreadView, width: usize, height: usize) -> String {
        let cols = width.max(1);
        let width = width.saturating_sub(1).max(20);
        let rows = v.rows();
        let items = &v.data.items;
        let working = v.is_working();
        let mut commit: Vec<String> = Vec::new();
        let mut live_rows: Vec<&Row> = Vec::new();
        let mut blocked = false;
        for (i, row) in rows.iter().enumerate() {
            let key = row.key(items);
            if self.committed.contains(&key) {
                continue;
            }
            // Commit in order: once one row is still moving, the rest wait.
            if !blocked && is_settled(row, items, i + 1 == rows.len(), working) {
                commit.extend(self.row_ansi(v, row, width));
                self.committed.insert(key);
            } else {
                blocked = true;
                live_rows.push(row);
            }
        }
        let mut live: Vec<String> = live_rows.iter().flat_map(|r| self.row_ansi(v, r, width)).collect();
        if working {
            let who = v.data.agents.iter().find(|a| a.2 == crate::model::StatusState::Working).map(|a| a.0.clone()).unwrap_or_else(|| t!("agent").into());
            let frame = SPINNER[self.tick % SPINNER.len()];
            live.push(to_ansi(&Line::from(vec![
                Span::styled(format!("{frame} "), theme::accent()),
                Span::styled(t!("{who} is working…", who = who), theme::dim()),
            ])));
        }
        // Never draw a tail taller than the pane: cursor-up can't go past the
        // top, and what it can't reach stays on screen, a copy per redraw.
        // Counted in rows, as the terminal shows them: a line wider than the
        // pane (a wide character, a tab) takes more than one.
        let cap = height.saturating_sub(2).max(1);
        let rows_of = |lines: &[String]| -> usize { lines.iter().map(|l| screen_rows(l, cols)).sum() };
        if rows_of(&live) > cap {
            let mut hidden = 0;
            // Keep the newest lines that fit, with a row for the note.
            while hidden < live.len() && rows_of(&live[hidden..]) + usize::from(cap > 1) > cap {
                hidden += 1;
            }
            live.drain(..hidden);
            if cap > 1 {
                live.insert(0, to_ansi(&Line::from(Span::styled(format!("  … {hidden} more lines above"), theme::dim()))));
            }
        }
        if commit.is_empty() && live == self.last_live {
            return String::new();
        }
        let mut buf = String::new();
        if self.live_lines > 0 {
            // To the first line of the old tail, then clear to the end of the screen.
            buf.push_str(&format!("\x1b[{}F\x1b[J", self.live_lines));
        }
        for l in commit.iter().chain(live.iter()) {
            buf.push_str(l);
            buf.push_str("\r\n");
        }
        self.live_lines = rows_of(&live);
        self.last_live = live;
        buf
    }
}

/// What declutter holds back of `agent` in the stretch named `anchor`, as
/// the conversation would print it with declutter off: terminal output,
/// lines ended `\r\n`.  `None` when the stretch has left the window.
pub fn activity_text(data: &crate::model::ThreadData, anchor: &str, agent: &str, width: usize) -> Option<String> {
    let items = ThreadView::held_back(data, anchor, agent);
    if items.is_empty() {
        return None;
    }
    let mut stretch = data.clone();
    stretch.items = items;
    stretch.declutter = false;
    let view = ThreadView::new(&data.thread_id, stretch);
    let stream = Stream::default();
    let width = width.saturating_sub(1).max(20);
    let mut out = String::new();
    for row in view.rows() {
        for line in stream.row_ansi(&view, &row, width) {
            out.push_str(&line);
            out.push_str("\r\n");
        }
    }
    Some(out)
}

/// How many rows a printed line takes in a pane `cols` wide: its width as
/// the terminal shows it (escape sequences take none, a tab runs to the next
/// stop), wrapped. An empty line still takes its row.
fn screen_rows(line: &str, cols: usize) -> usize {
    use unicode_width::UnicodeWidthChar;
    let mut width: usize = 0;
    let mut breaks: usize = 0;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                // OSC (a link), up to its `ESC \\` or BEL.
                Some(']') => {
                    while let Some(d) = chars.next() {
                        if d == '\x07' || (d == '\x1b' && chars.peek() == Some(&'\\')) {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                // CSI and the rest, up to the final letter.
                _ => {
                    for d in chars.by_ref() {
                        if d.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            },
            '\t' => width += 8 - width % 8,
            // A row of its own (to_ansi never prints one; this is the safety net).
            '\n' => {
                breaks += width.div_ceil(cols.max(1)).max(1);
                width = 0;
            }
            c => width += c.width().unwrap_or(0),
        }
    }
    width.div_ceil(cols.max(1)).max(1) + breaks
}

/// A row can go to scrollback once nothing in it will change: not the last row
/// while an agent works, no running tool or streaming text, no open approval.
fn is_settled(row: &Row, items: &[ThreadItem], last: bool, working: bool) -> bool {
    if last && working {
        return false;
    }
    // Running, unless the thread has moved on past it: then nothing the
    // stream could still show of it is coming, and holding it would hold
    // every row after it in the tail (hidden once the tail outgrows the
    // pane) until something else finally settled it.
    let moving = |i: usize| matches!(items[i].status, Some(ItemStatus::Running | ItemStatus::Pending)) && !moved_on(items, i);
    match row {
        Row::Prose(i) | Row::Thought(i) | Row::Choice(i) => !moving(*i),
        Row::Tool { idx, .. } => !moving(*idx),
        Row::Fold(v) => !v.iter().any(|i| moving(*i)),
        // It only grows while it is the last row, which waits above.
        Row::Changes(_) | Row::Quiet { .. } => true,
    }
}

/// The thread has moved on past item `i`, so the stream prints it as it
/// stands, whatever its status still says.  Its own agent went on: a later
/// turn, its turn's end, text or a thought after it, or, for a tool call,
/// anything after it but another call of the same run (calls run in
/// parallel, so a sibling call proves nothing).  Or another agent's work
/// arrived after it, which the stream can't print before it.  A call that
/// keeps running in the background, or whose last update was lost, is then
/// frozen in scrollback as `running`; its details pane still shows it live.
/// A prompt the owner typed or queued, and an approval the agent waits for,
/// are not progress.
fn moved_on(items: &[ThreadItem], i: usize) -> bool {
    use crate::model::ItemKind as K;
    let it = &items[i];
    items[i + 1..].iter().any(|later| {
        let progress = matches!(later.kind, K::AssistantMessage | K::Thought | K::ToolCall | K::Error | K::TurnEnd);
        if !progress {
            return false;
        }
        if later.session_id != it.session_id {
            return true;
        }
        later.turn > it.turn || it.kind != K::ToolCall || later.kind != K::ToolCall
    })
}

/// Lines for one row.  A pending approval gets a stream-specific card (it is
/// answered in the composer pane below).
fn render_row(v: &ThreadView, row: &Row, width: usize) -> Vec<Line<'static>> {
    if let Row::Choice(i) = row {
        let it = &v.data.items[*i];
        if it.status == Some(ItemStatus::Pending)
            && let ItemBody::Choice { prompt, options, .. } = &it.body
        {
            let who = it.agent.as_ref().map(|(n, _)| n.clone()).unwrap_or_else(|| t!("agent").into());
            let (glyph, color) = match it.kind {
                ItemKind::Permission => ("!", theme::DANGER),
                _ => ("?", Color::Yellow),
            };
            let opts: Vec<String> = options.iter().enumerate().map(|(n, o)| format!("{} {}", n + 1, o.label)).collect();
            let mut lines = crate::view::thread_view::question_header(glyph, color, it.kind, &who, prompt, width);
            lines.push(Line::from(Span::styled(format!("    {}", t!("{options} · answer below", options = opts.join("  "))), theme::dim())));
            return lines;
        }
    }
    let mut lines = row_lines(v, row, width.saturating_sub(1), false);
    // Same left margin as the TUI's cursor column.
    for l in &mut lines {
        l.spans.insert(0, Span::raw(" "));
    }
    lines
}

fn header_line(v: &ThreadView) -> Line<'static> {
    let mut spans = vec![Span::styled(v.data.title.clone(), theme::accent_bold())];
    for (name, color, _) in &v.data.agents {
        spans.push(Span::styled("  ·  ", theme::dim()));
        spans.push(Span::styled(name.clone(), Style::default().fg(theme::agent_color(*color)).bold()));
    }
    Line::from(spans)
}

/// A styled line as ANSI text (SGR per span, reset at the end).
pub fn to_ansi(line: &Line) -> String {
    let mut s = String::new();
    for span in &line.spans {
        let st = line.style.patch(span.style);
        let sgr = sgr(st);
        // A line is one row: a line break inside one (a multi-line command in
        // a title) would print a row the live tail doesn't count.
        let content: std::borrow::Cow<str> =
            if span.content.contains(['\n', '\r']) { span.content.replace(['\n', '\r'], " ").into() } else { span.content.as_ref().into() };
        if sgr.is_empty() {
            s.push_str(&content);
        } else {
            s.push_str(&format!("\x1b[{sgr}m{content}\x1b[0m"));
        }
    }
    s
}

fn sgr(st: Style) -> String {
    let mut codes: Vec<String> = Vec::new();
    let m = st.add_modifier;
    for (flag, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if m.contains(flag) {
            codes.push(code.into());
        }
    }
    if let Some(c) = st.fg.and_then(|c| color(c, false)) {
        codes.push(c);
    }
    if let Some(c) = st.bg.and_then(|c| color(c, true)) {
        codes.push(c);
    }
    codes.join(";")
}

fn color(c: Color, bg: bool) -> Option<String> {
    let base = |n: u8| Some((if bg { n + 10 } else { n }).to_string());
    match c {
        Color::Reset => Some(if bg { "49" } else { "39" }.into()),
        Color::Black => base(30),
        Color::Red => base(31),
        Color::Green => base(32),
        Color::Yellow => base(33),
        Color::Blue => base(34),
        Color::Magenta => base(35),
        Color::Cyan => base(36),
        Color::Gray => base(37),
        Color::DarkGray => base(90),
        Color::LightRed => base(91),
        Color::LightGreen => base(92),
        Color::LightYellow => base(93),
        Color::LightBlue => base(94),
        Color::LightMagenta => base(95),
        Color::LightCyan => base(96),
        Color::White => base(97),
        Color::Indexed(n) => Some(format!("{};5;{n}", if bg { 48 } else { 38 })),
        Color::Rgb(r, g, b) => Some(format!("{};2;{r};{g};{b}", if bg { 48 } else { 38 })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::fixtures;

    fn plain(s: &str) -> String {
        // Strip SGR sequences for assertions.
        let mut out = String::new();
        let mut it = s.chars().peekable();
        while let Some(c) = it.next() {
            if c == '\x1b' {
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn activity_retains_details_and_reports_message_changes() {
        use base64::Engine;
        let b64 = |text: &str| base64::prelude::BASE64_STANDARD.encode(text);
        let mut data = fixtures::data();
        data.agents[0].2 = crate::model::StatusState::Working;
        data.items.clear();
        data.session_statuses.push(axel_store::Status {
            session_id: data.live_sessions[0].id.clone(), thread_id: data.thread_id.clone(),
            state: crate::model::StatusState::Working, kind: None, title: Some("turn 1".into()),
            msg: Some("Reading admission logic".into()), progress: Some(40), updated_at: 1,
        });
        let before = agent_records(&data);
        assert_eq!(before[0].progress, Some(40));
        let reports = status_reports(&[], &before);
        assert!(reports.contains("progress=40"));
        assert!(reports.contains(&b64("Reading admission logic")));
        assert!(root_report("Research Rust", &before).contains(&b64("atlas: Reading admission logic")));
        data.session_statuses[0].msg = Some("Checking failure paths".into());
        let after = agent_records(&data);
        assert!(!status_reports(&before, &after).is_empty());
        assert!(!chime(&before, &after), "detail updates do not ring again");
        data.session_statuses[0].session_id = "ended-session".into();
        let current = agent_records(&data);
        assert_eq!(current[0].message, None);
        assert_eq!(current[0].progress, None, "do not borrow old-session progress");
    }

    #[test]
    fn each_agent_is_a_record_of_this_pane_and_only_changes_are_sent() {
        use crate::model::{ItemKind, ItemStatus, StatusState};
        let mut d = fixtures::data();
        // The fixture: atlas, live, blocked on a pending permission.
        let recs = agent_records(&d);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].state, axel_rex::osc::State::Blocked);
        assert!(recs[0].message.is_some());
        let first = status_reports(&[], &recs);
        assert!(first.contains("state=blocked:id=atlas:kind=permission:app=axel"), "{first}");
        assert_eq!(status_reports(&recs, &recs), "", "nothing changed, nothing sent");
        // It asks a question instead.
        for it in &mut d.items {
            if it.kind == ItemKind::Permission {
                it.kind = ItemKind::Question;
            }
        }
        assert_eq!(agent_records(&d)[0].kind, Some(axel_rex::osc::Kind::Question));
        // Working, then gone from the thread.
        d.agents[0].2 = StatusState::Working;
        d.items.iter_mut().for_each(|it| it.status = Some(ItemStatus::Completed));
        let working = agent_records(&d);
        assert!(status_reports(&recs, &working).starts_with("\x1b]7501;state=working:id=atlas"));
        d.live_sessions.clear();
        assert!(status_reports(&working, &agent_records(&d)).contains("state=clear:id=atlas"));
    }

    #[test]
    fn the_pane_prints_at_a_settled_width_and_reprints_when_it_changes() {
        let mut w = WidthWatch::default();
        // Opening at Rex's default width, then resized: nothing printed until it holds.
        assert_eq!(w.on_tick(80), Width::Wait);
        assert_eq!(w.on_tick(200), Width::Wait, "it moved: start over");
        assert_eq!(w.on_tick(200), Width::First, "held: print the thread");
        assert_eq!(w.on_tick(200), Width::Same);
        // Widened later (the dock settling, a window resize): reprint at the new width.
        assert_eq!(w.on_tick(240), Width::Wait);
        assert_eq!(w.on_tick(240), Width::Reprint);
        assert_eq!(w.on_tick(240), Width::Same);
        // A blip that comes back changes nothing.
        assert_eq!(w.on_tick(230), Width::Wait);
        assert_eq!(w.on_tick(240), Width::Same);
    }

    #[test]
    fn a_tail_taller_than_the_pane_doesnt_fit() {
        let s = Stream { live_lines: 10, ..Default::default() };
        assert!(s.tail_fits(40));
        assert!(s.tail_fits(12));
        assert!(!s.tail_fits(11), "the pane shrank under its tail");
    }

    #[test]
    fn forgetting_the_screen_prints_every_row_again() {
        let v = ThreadView::new("T1", fixtures::data());
        let mut s = Stream::default();
        let first = s.frame(&v, 80, 40);
        assert!(!first.is_empty());
        assert_eq!(s.frame(&v, 80, 40), "", "nothing new");
        s.forget();
        let again = s.frame(&v, 120, 40);
        assert!(again.contains("Fix the login bug"), "everything again, at the new width: {again}");
    }

    #[test]
    fn a_run_of_tool_calls_links_to_its_details() {
        let v = ThreadView::new("T1", fixtures::data());
        let mut s = Stream { links: Some(crate::util::ToolsLink { thread: "T1".into(), fold: String::new(), session: "session:s".into(), server: None }), ..Default::default() };
        let fold = v.rows().into_iter().find(|r| matches!(r, Row::Fold(_))).expect("the fixture has a fold");
        let first_tool = match &fold { Row::Fold(idx) => v.data.items[idx[0]].id.clone(), _ => unreachable!() };
        let lines = s.row_ansi(&v, &fold, 80);
        let want = format!("\x1b]8;;axel-links://tools?thread=T1&fold={first_tool}&session=session%3As\x1b\\");
        assert!(lines[0].starts_with(&want) && lines[0].ends_with("\x1b]8;;\x1b\\"), "{:?}", lines[0]);
        // Outside Rex: plain.
        s.links = None;
        assert!(!s.row_ansi(&v, &fold, 80)[0].contains("\x1b]8"));
    }

    #[test]
    fn attachment_chips_link_to_their_files() {
        let mut d = fixtures::data();
        let i = d.items.iter().position(|it| it.kind == ItemKind::UserMessage).expect("the fixture has your message");
        d.items[i].attachments = vec!["/tmp/shots/a b.png".into(), "/tmp/notes.txt".into()];
        let v = ThreadView::new("T1", d);
        let lines = Stream::default().row_ansi(&v, &Row::Prose(i), 80);
        let chips = lines.iter().find(|l| l.contains('📎')).expect("a chips line");
        assert!(chips.contains("\x1b]8;;axel-links://reveal?path=%2Ftmp%2Fshots%2Fa%20b.png\x1b\\📎 a b.png\x1b]8;;\x1b\\"), "{chips:?}");
        assert!(chips.contains("reveal?path=%2Ftmp%2Fnotes.txt"), "{chips:?}");
    }

    #[test]
    fn the_bell_rings_when_an_agent_finishes_or_waits_for_you() {
        use axel_rex::osc::State;
        let rec = |id: &str, state| AgentRecord { id: id.into(), state, kind: None, message: None, progress: None, superseded: false };
        let working = [rec("atlas", State::Working), rec("orion", State::Idle)];
        assert!(chime(&working, &[rec("atlas", State::Done), rec("orion", State::Idle)]), "atlas finished");
        assert!(chime(&working, &[rec("atlas", State::Blocked), rec("orion", State::Idle)]), "atlas waits for you");
        assert!(!chime(&working, &[rec("atlas", State::Working), rec("orion", State::Working)]), "orion started: no bell");
        assert!(!chime(&[], &[rec("atlas", State::Done)]), "already done when the pane opened");
        assert!(!chime(&[rec("atlas", State::Done)], &[rec("atlas", State::Done)]), "once");
    }

    #[test]
    fn the_root_record_is_the_threads_most_urgent_state() {
        use axel_rex::osc::{Kind, State};
        use base64::Engine;
        let b64 = |s: &str| base64::prelude::BASE64_STANDARD.encode(s);
        let rec = |id: &str, state, kind| AgentRecord { id: id.into(), state, kind, message: None, progress: None, superseded: false };
        let root = root_report("Fix the install", &[rec("atlas", State::Idle, None), rec("orion", State::Working, None)]);
        assert!(root.starts_with("\x1b]7501;state=working:app=axel"), "no id: the root record: {root}");
        assert!(root.contains(&format!(":title={}", b64("Fix the install"))) && root.contains(&format!(":msg={}", b64("atlas idle · orion working"))), "{root}");
        let blocked = root_report("t", &[rec("atlas", State::Working, None), rec("orion", State::Blocked, Some(Kind::Question))]);
        assert!(blocked.starts_with("\x1b]7501;state=blocked:kind=question"), "{blocked}");
        assert!(root_report("t", &[]).starts_with("\x1b]7501;state=idle:app=axel"));
    }

    #[test]
    fn an_error_another_agent_moved_past_no_longer_fails_the_thread() {
        use axel_rex::osc::State;
        let rec = |id: &str, state| AgentRecord { id: id.into(), state, kind: None, message: None, progress: None, superseded: false };
        // astra failed at 100; opus took over and finished at 200.
        let moved_on = mark_superseded(vec![(rec("astra", State::Error), 100), (rec("opus", State::Done), 200)]);
        assert!(moved_on[0].superseded && !moved_on[1].superseded);
        assert_eq!(moved_on[0].state, State::Error, "astra's own record still says it failed");
        assert!(root_report("t", &moved_on).starts_with("\x1b]7501;state=done:app=axel"), "the thread is done, not failed");
        // An error after the others' last word is still the thread's.
        let latest = mark_superseded(vec![(rec("astra", State::Error), 300), (rec("opus", State::Done), 200)]);
        assert!(!latest[0].superseded);
        assert!(root_report("t", &latest).starts_with("\x1b]7501;state=error"));
        // Alone, an error is the thread's whatever its age.
        assert!(!mark_superseded(vec![(rec("astra", State::Error), 100)])[0].superseded);
        // Two errors don't supersede each other.
        let both = mark_superseded(vec![(rec("astra", State::Error), 100), (rec("opus", State::Error), 200)]);
        assert!(both.iter().all(|r| !r.superseded));
    }

    #[test]
    fn the_terminal_title_spins_only_while_an_agent_works() {
        use axel_rex::osc::{Kind, State};
        let rec = |id: &str, state, kind| AgentRecord { id: id.into(), state, kind, message: None, progress: None, superseded: false };
        let working = [rec("atlas", State::Idle, None), rec("orion", State::Working, None)];
        assert_eq!(terminal_title("Fix the install", &working, 0), "\x1b]2;⠋ Fix the install\x1b\\");
        assert_eq!(terminal_title("Fix the install", &working, 1), "\x1b]2;⠙ Fix the install\x1b\\", "a frame a tick");
        assert_eq!(terminal_title("t", &working, TITLE_SPINNER.len()), terminal_title("t", &working, 0), "the frames come round");
        // Idle, done and blocked threads are not busy: the bare title.
        assert_eq!(terminal_title("t", &[], 3), "\x1b]2;t\x1b\\");
        assert_eq!(terminal_title("t", &[rec("atlas", State::Done, None)], 3), "\x1b]2;t\x1b\\");
        let blocked = [rec("atlas", State::Working, None), rec("orion", State::Blocked, Some(Kind::Question))];
        assert_eq!(terminal_title("t", &blocked, 3), "\x1b]2;t\x1b\\", "waiting on the owner is not working");
        // A title can't end the sequence early or run past the terminal's limit.
        assert_eq!(terminal_title("a\x1b\\b\x07\nc", &[], 0), "\x1b]2;a\\b c\x1b\\");
        let long = terminal_title(&"é".repeat(500), &working, 0);
        assert!(long.len() <= axel_rex::osc::TITLE_MAX_BYTES + 16 && long.ends_with("\x1b\\"), "{}", long.len());
    }

    #[test]
    fn ansi_styles_spans() {
        let l = Line::from(vec![Span::raw("a "), Span::styled("b", Style::default().fg(Color::Indexed(179)).bold())]);
        assert_eq!(to_ansi(&l), "a \x1b[1;38;5;179mb\x1b[0m");
    }

    #[test]
    fn code_resets_inherited_backgrounds_in_light_and_dark_terminals() {
        use crate::view::markdown::md_lines;
        for background in [Color::Black, Color::White] {
            let lines = md_lines("Read `/docs` then `llms.txt`", 80, Style::default().bg(background));
            let code: Vec<_> = lines[0].spans.iter().filter(|s| s.style.fg == Some(Color::Blue)).collect();
            assert_eq!(code.len(), 2);
            for span in code {
                assert_eq!(span.style.bg, Some(Color::Reset));
                let encoded = to_ansi(&Line::from(span.clone()));
                assert!(encoded.contains("34;49m"), "{encoded:?}");
            }
        }
        assert_eq!(to_ansi(&Line::styled("plain", Style::default().fg(Color::Reset).bg(Color::Reset))), "\x1b[39;49mplain\x1b[0m");
    }

    #[test]
    fn settled_rows_commit_once_and_the_tail_redraws() {
        // Fixture: user, assistant, fold, pending permission (agent blocked, not working).
        let mut v = ThreadView::new("T1", fixtures::data());
        let mut s = Stream::default();
        let f1 = plain(&s.frame(&v, 80, 40));
        assert!(f1.contains("Fix the login bug") && f1.contains("5 calls"), "{f1}");
        assert!(f1.contains("Atlas asks permission: Run cargo test"), "pending card in the tail: {f1}");
        assert!(f1.contains("1 Allow once  2 Always allow  3 Reject · answer below"), "{f1}");
        assert_eq!(s.committed.len(), 3, "user, assistant, fold are settled");
        assert_eq!(s.live_lines, 2);
        // Nothing changed: nothing written.
        assert_eq!(s.frame(&v, 80, 40), "");
        // Answered: the old tail is erased and the card is committed in its resolved form.
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        v.set_data(d.clone());
        let raw = s.frame(&v, 80, 40);
        assert!(raw.starts_with("\x1b[2F\x1b[J"), "erases the 2-line tail first: {raw:?}");
        assert!(plain(&raw).contains("allowed"), "{raw}");
        assert!(!plain(&raw).contains("Fix the login bug"), "settled rows are never printed twice");
        assert_eq!(s.live_lines, 0);
        // While the agent works, the last row and a spinner stay live.
        d.agents[0].2 = crate::model::StatusState::Working;
        let mut it = fixtures::item("a2", ItemKind::AssistantMessage, ItemBody::Text("Running the".into()), 9_000);
        it.status = Some(ItemStatus::Running);
        d.items.push(it);
        v.set_data(d);
        let f3 = plain(&s.frame(&v, 80, 40));
        assert!(f3.contains("Running the") && f3.contains("Atlas is working…"), "{f3}");
        assert_eq!(s.live_lines, 4, "a blank line, header, text, spinner");
        // A tail taller than the pane is cut from the top, keeping the newest line.
        let f4 = plain(&s.frame(&v, 80, 3));
        assert_eq!(s.live_lines, 1);
        assert!(f4.contains("Atlas is working…"), "{f4}");
    }

    #[test]
    fn a_tool_call_its_turn_ended_without_doesnt_hold_the_tail() {
        // A call cancelled mid-turn stays `running` in the store: once its turn
        // is over it can't change, so it and everything after it settle.
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        let mut stuck = fixtures::tool("t9", "Write", "edit", 8_000);
        stuck.status = Some(ItemStatus::Running);
        d.items.push(stuck);
        d.items.push(fixtures::item("e1", ItemKind::TurnEnd, ItemBody::Empty, 8_100));
        let mut next = fixtures::item("u2", ItemKind::UserMessage, ItemBody::Text("and now?".into()), 8_200);
        next.agent = None;
        next.turn = 2;
        d.items.push(next);
        d.items.push(fixtures::item("a3", ItemKind::AssistantMessage, ItemBody::Text("Done.".into()), 8_300));
        let v = ThreadView::new("T1", d.clone());
        let mut s = Stream::default();
        let out = plain(&s.frame(&v, 80, 40));
        assert!(out.contains("and now?") && out.contains("Done."), "{out}");
        assert_eq!(s.live_lines, 0, "nothing held live: {out}");
        // Still in its turn (no turn end yet), it's live.
        let mut d2 = fixtures::data();
        d2.items[7].status = Some(ItemStatus::Allowed);
        let mut running = fixtures::tool("t9", "Write", "edit", 8_000);
        running.status = Some(ItemStatus::Running);
        d2.items.push(running);
        let mut s2 = Stream::default();
        let _ = s2.frame(&ThreadView::new("T1", d2), 80, 40);
        assert!(s2.live_lines > 0, "a call still in its turn stays live");
    }

    #[test]
    fn a_call_still_running_after_its_agent_moved_on_doesnt_hold_the_tail() {
        // The "unblock" bug: a fetch whose completion never arrived (or a
        // command left running in the background) kept every later row in
        // the live tail, hidden past the pane, until the owner's next message
        // started a new turn and everything appeared at once.
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        d.agents[0].2 = crate::model::StatusState::Working;
        let mut stuck = fixtures::tool("t9", "Fetch https://example.com", "fetch", 8_000);
        stuck.status = Some(ItemStatus::Running);
        d.items.push(stuck);
        d.items.push(fixtures::item("a3", ItemKind::AssistantMessage, ItemBody::Text("It deployed.".into()), 8_300));
        d.items.push(fixtures::tool("t10", "Read nav.mjs", "read", 8_400));
        d.items.push(fixtures::item("a4", ItemKind::AssistantMessage, ItemBody::Text("The benchmark is live.".into()), 8_500));
        let v = ThreadView::new("T1", d);
        let mut s = Stream::default();
        let out = plain(&s.frame(&v, 80, 40));
        assert!(s.committed.contains("fold:t9"), "the stuck call is printed as it stands: {:?}", s.committed);
        assert!(s.committed.contains("a3") && s.committed.contains("fold:t10"), "and the rows after it settle: {:?}", s.committed);
        assert!(out.contains("It deployed.") && out.contains("The benchmark is live."), "{out}");
        assert_eq!(s.live_lines, 4, "only the newest row and the spinner stay live while the agent works: {out}");
    }

    #[test]
    fn parallel_calls_and_queued_prompts_arent_progress() {
        // Two calls of one run in flight: a sibling proves nothing finished.
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        d.agents[0].2 = crate::model::StatusState::Working;
        for (id, at) in [("t9", 8_000), ("t10", 8_100)] {
            let mut c = fixtures::tool(id, "Read x.rs", "read", at);
            c.status = Some(ItemStatus::Running);
            d.items.push(c);
        }
        // Nor a prompt the owner sent into the turn, not read yet.
        let mut queued = fixtures::item("u2", ItemKind::UserMessage, ItemBody::Text("also do y".into()), 8_200);
        queued.agent = None;
        queued.status = Some(ItemStatus::Pending);
        queued.steering = true;
        d.items.push(queued);
        let v = ThreadView::new("T1", d);
        let mut s = Stream::default();
        let _ = s.frame(&v, 80, 40);
        assert!(!s.committed.contains("fold:t9"), "the run is still live: {:?}", s.committed);
    }

    #[test]
    fn another_agents_work_after_a_running_call_frees_the_stream() {
        // A long call of one agent must not hide what another agent says after it.
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        let mut long = fixtures::tool("t9", "cargo test", "execute", 8_000);
        long.status = Some(ItemStatus::Running);
        d.items.push(long);
        let mut other = fixtures::item("b1", ItemKind::AssistantMessage, ItemBody::Text("Reviewed: two nits.".into()), 8_300);
        other.session_id = "S2".into();
        other.agent = Some(("Nova".into(), None));
        d.items.push(other);
        let v = ThreadView::new("T1", d);
        let mut s = Stream::default();
        let out = plain(&s.frame(&v, 80, 40));
        assert!(out.contains("Reviewed: two nits."), "{out}");
        assert_eq!(s.live_lines, 0, "nothing held: {out}");
    }

    #[test]
    fn a_running_command_with_a_heredoc_redraws_in_place() {
        // The repeat bug, again: the fold line of a running `python3 - <<'PY'`
        // carried the command's line breaks, printing rows the tail didn't count.
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        d.agents[0].2 = crate::model::StatusState::Working;
        let mut cmd = fixtures::tool("t9", "cd ~/w && python3 - <<'PY'\np=\"main.rs\"; s=open(p).read()\nPY", "execute", 8_000);
        cmd.status = Some(ItemStatus::Running);
        d.items.push(cmd);
        let v = ThreadView::new("T1", d);
        let mut s = Stream::default();
        let first = s.frame(&v, 120, 40);
        let tail_start = first.rfind("Read main.rs").expect("the fold line is in the tail");
        let line = &first[first[..tail_start].rfind("\r\n").map_or(0, |i| i + 2)..];
        assert_eq!(line.matches('\n').count(), s.live_lines, "one row per counted row: {line:?}");
        assert!(!plain(line).contains("<<'PY'"), "what it does, not the command: {line:?}");
        s.tick += 1;
        let again = s.frame(&v, 120, 40);
        assert!(again.starts_with(&format!("\x1b[{}F\x1b[J", s.live_lines)), "{again:?}");
    }

    #[test]
    fn a_line_wider_than_the_pane_is_counted_in_rows() {
        assert_eq!(screen_rows("", 80), 1, "an empty line still takes its row");
        assert_eq!(screen_rows("abc", 80), 1);
        assert_eq!(screen_rows(&"x".repeat(80), 80), 1);
        assert_eq!(screen_rows(&"x".repeat(81), 80), 2);
        assert_eq!(screen_rows(&format!("\x1b[1;31m{}\x1b[0m", "x".repeat(80)), 80), 1, "colours take no room");
        assert_eq!(screen_rows(&crate::util::hyperlink("axel-links://tools?x=1", &"x".repeat(80)), 80), 1, "nor do links");
        assert_eq!(screen_rows("\t\tx", 10), 2, "a tab runs to the next stop");
        assert_eq!(screen_rows(&"字".repeat(41), 80), 2, "wide characters take two columns");
        assert_eq!(screen_rows("a\nb", 80), 2, "a line break inside a line is a row");
        let multi = to_ansi(&Line::from(vec![Span::raw("▸ "), Span::styled("cd x && python3 - <<'PY'\np=1", Style::default().bold())]));
        assert!(!multi.contains('\n'), "a line prints as one row: {multi:?}");
        assert_eq!(crate::view::thread_view::one_line("cd x && python3 - <<'PY'\np=1\nPY"), "cd x && python3 - <<'PY' …");
        assert_eq!(crate::view::thread_view::one_line("ls -la"), "ls -la");
    }

    #[test]
    fn a_wrapped_tail_is_erased_whole_before_its_redraw() {
        // The repeat bug: a tail line the terminal wraps takes two rows, and a
        // redraw that climbs one per line leaves the top of the old tail behind.
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        d.agents[0].2 = crate::model::StatusState::Working;
        let mut it = fixtures::item("a2", ItemKind::AssistantMessage, ItemBody::Text(format!("start\t{}", "\tcol".repeat(30))), 9_000);
        it.status = Some(ItemStatus::Running);
        d.items.push(it);
        let v = ThreadView::new("T1", d);
        let mut s = Stream::default();
        let _ = s.frame(&v, 80, 40);
        let drawn: usize = s.last_live.iter().map(|l| screen_rows(l, 80)).sum();
        assert!(drawn > s.last_live.len(), "the fixture's tab-wide line wraps: {drawn} rows, {} lines", s.last_live.len());
        assert_eq!(s.live_lines, drawn, "the tail is remembered in rows");
        s.tick += 1; // the spinner moves: a redraw
        let raw = s.frame(&v, 80, 40);
        assert!(raw.starts_with(&format!("\x1b[{drawn}F\x1b[J")), "climbs every row of the old tail: {raw:?}");
        // And a tail capped to the pane is capped in rows.
        let _ = s.frame(&v, 80, 6);
        assert!(s.live_lines <= 4, "at most the pane's height less two rows: {}", s.live_lines);
    }

    #[test]
    fn declutter_prints_one_line_for_the_work_and_off_prints_the_thread_as_before() {
        let mut d = fixtures::data();
        d.items[7].status = Some(ItemStatus::Allowed);
        d.items.push(fixtures::item("a2", ItemKind::AssistantMessage, ItemBody::Text("Fixed the refresh.".into()), 9_000));
        d.items.push(fixtures::item("e1", ItemKind::TurnEnd, ItemBody::Empty, 9_100));
        let fresh = |d: &crate::model::ThreadData| Stream::default().frame(&ThreadView::new("T1", d.clone()), 80, 40);
        let off = fresh(&d);
        assert!(plain(&off).contains("Looking at the auth module first."), "{off}");

        d.declutter = true;
        let on = plain(&fresh(&d));
        assert!(on.contains("Fix the login bug") && on.contains("Fixed the refresh."), "{on}");
        // The interim message and its five calls are one activity line.
        assert!(on.contains("⋯ atlas  Looking at the auth module first. · 1 update · 5 tool calls"), "{on}");
        assert!(on.lines().count() < plain(&off).lines().count(), "{on}");

        d.declutter = false;
        assert_eq!(fresh(&d), off, "off again prints the same bytes");
    }

    #[test]
    fn a_quiet_line_stays_live_while_its_agent_works_and_settles_when_a_row_follows() {
        let mut d = fixtures::data();
        d.declutter = true;
        d.items.truncate(7); // the owner's message, interim prose, five tool calls
        d.agents[0].2 = crate::model::StatusState::Working;
        let mut v = ThreadView::new("T1", d.clone());
        let mut s = Stream::default();
        let f1 = plain(&s.frame(&v, 80, 40));
        assert!(f1.contains("5 tool calls"), "{f1}");
        assert!(!s.committed.contains("quiet:u1"), "it can still grow");
        // The turn ends with a reply: the line settles above it.
        d.items.push(fixtures::item("a2", ItemKind::AssistantMessage, ItemBody::Text("Done.".into()), 9_000));
        d.items.push(fixtures::item("e1", ItemKind::TurnEnd, ItemBody::Empty, 9_100));
        d.agents[0].2 = crate::model::StatusState::Done;
        v.set_data(d);
        let f2 = plain(&s.frame(&v, 80, 40));
        assert!(f2.contains("5 tool calls") && f2.contains("Done."), "{f2}");
        assert!(s.committed.contains("quiet:u1") && s.committed.contains("a2"));
    }

    #[test]
    fn a_message_after_an_activity_line_gets_its_speakers_badge_again() {
        // Atlas says two things in a row; the first is an update, hidden.
        let mut d = fixtures::data();
        d.items.truncate(2); // the owner's message, then atlas's first message
        d.items.push(fixtures::item("a2", ItemKind::AssistantMessage, ItemBody::Text("Done: the token is refreshed.".into()), 9_000));
        d.items.push(fixtures::item("e1", ItemKind::TurnEnd, ItemBody::Empty, 9_100));
        // A badge line: the agent's name on a row of its own (the time follows it).
        let badges = |out: &str| out.lines().filter(|l| l.trim_start().to_lowercase().starts_with("atlas ") && !l.contains('⋯')).count();
        let frame = |d: &crate::model::ThreadData| plain(&Stream::default().frame(&ThreadView::new("T1", d.clone()), 80, 40));
        assert_eq!(badges(&frame(&d)), 1, "one badge covers both while everything shows: {}", frame(&d));
        d.declutter = true;
        let out = frame(&d);
        let (line, reply) = (out.find("⋯ atlas").unwrap(), out.find("Done: the token").unwrap());
        assert_eq!(badges(&out[line..reply]), 1, "the badge sits between the activity line and the reply: {out}");
    }

    #[test]
    fn an_activity_line_with_nothing_to_quote_goes_straight_to_its_counts() {
        // Atlas only sent another agent a message here: no prose, no tool call.
        let mut d = fixtures::data();
        d.declutter = true;
        d.items.truncate(1);
        let mut sent = fixtures::item("r1", ItemKind::UserMessage, ItemBody::Text("From atlas. Take a look.".into()), 2_000);
        sent.relay_to = Some("Nova".into());
        d.items.push(sent);
        let out = plain(&Stream::default().frame(&ThreadView::new("T1", d), 80, 40));
        assert!(out.contains("⋯ atlas  1 agent message"), "{out}");
    }

    #[test]
    fn an_activity_line_links_to_its_agents_work_in_that_stretch() {
        let mut d = fixtures::data();
        d.declutter = true;
        d.items[7].status = Some(ItemStatus::Allowed);
        let v = ThreadView::new("T1", d.clone());
        let mut s = Stream { links: Some(crate::util::ToolsLink { thread: "T1".into(), fold: String::new(), session: "main".into(), server: None }), ..Default::default() };
        let raw = s.frame(&v, 80, 40);
        let link = crate::util::ActivityLink { thread: "T1".into(), after: "u1".into(), agent: "Atlas".into(), session: "main".into(), server: None };
        assert!(raw.contains(&link.url()), "{raw:?}");
        assert_eq!(crate::util::ActivityLink::parse(&link.url()), Some(link));
        // What the link opens: the work, as the thread prints it with declutter off.
        let text = plain(&activity_text(&d, "u1", "Atlas", 80).unwrap());
        assert!(text.contains("Looking at the auth module first."), "{text}");
        assert!(!text.contains("Fix the login bug"), "only what was held back: {text}");
        assert_eq!(activity_text(&d, "nowhere", "Atlas", 80), None);
    }
}
