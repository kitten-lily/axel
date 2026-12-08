//! The run loop: owns the terminal, polls events, routes them to the active
//! screen's state machine, applies the resulting actions through `glue` and
//! the `Deps` callbacks.

use std::io::stdout;
use std::time::{Duration, Instant};

use anyhow::Result;
use axel_i18n::t;
use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
    EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;

use crate::dashboard::{DashAction, Dashboard};
use crate::glue;
use crate::inbox::{Inbox, InboxAction};
use crate::inspect::{InspectAction, Inspector};
use crate::launcher::{Action, Launcher, Step, Workspace};
use crate::picker::{PickAction, ThreadPicker};
use crate::thread::{ThreadAction, ThreadView};
use crate::util::{now_ms, now_secs};
use crate::view;
use crate::{Deps, LaunchRequest, Outcome, Screen};

const POLL: Duration = Duration::from_millis(60);
const REFRESH: Duration = Duration::from_secs(1);
const THREAD_REFRESH_LIVE: Duration = Duration::from_millis(300);
const THREAD_REFRESH_IDLE: Duration = Duration::from_secs(2);

pub fn run(deps: Deps, initial: Screen) -> Result<Outcome> {
    // Resolve the owner key before taking over the terminal: the keychain may prompt.
    let owner_pk = glue::owner_pubkey(deps.keystore)?;

    let mut terminal = ratatui::init();
    // Mouse capture: without it the terminal turns the wheel into ↑/↓ on the
    // alternate screen, which the composer reads as prompt history.
    // Focus reports: the recent-threads pane only highlights its row while it has focus.
    // Each is a nicety (paste, wheel, focus); the TUI still works without them.
    let _ = execute!(stdout(), EnableBracketedPaste, EnableMouseCapture, EnableFocusChange);
    // Shift+Enter in the thread view's composer is a line break.
    let keys = crate::util::enhance_keys();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crate::util::restore_keys(keys);
        // Already panicking: restore what we can and let the hook report.
        let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, DisableFocusChange);
        ratatui::restore();
        previous_hook(info);
    }));

    let result = event_loop(&mut terminal, &deps, &owner_pk, initial);

    crate::util::restore_keys(keys);
    // Teardown: keep restoring the terminal even if this step fails.
    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, DisableFocusChange);
    ratatui::restore();
    // Drop our terminal-restoring hook (it owns the previous one); the default is back.
    let _ = std::panic::take_hook();
    result
}

/// A list for the launcher, or an empty one and the error to show in its
/// header: the launcher still works without its suggestions.
fn or_empty<T>(loaded: Result<Vec<T>>) -> (Vec<T>, Option<String>) {
    match loaded {
        Ok(list) => (list, None),
        Err(e) => (Vec::new(), Some(format!("couldn't read the store: {e}"))),
    }
}

struct App<'a> {
    deps: &'a Deps<'a>,
    owner_pk: &'a str,
    screen: Screen,
    dashboard: Dashboard,
    launcher: Launcher,
    inbox: Inbox,
    thread: Option<ThreadView>,
    picker: ThreadPicker,
    usage: crate::model::UsageData,
    /// The token inspector, once opened.
    inspect: Option<Inspector>,
    /// Whether this terminal has focus (from focus reports).  The picker
    /// starts without it: the prompt above is focused first.
    focused: bool,
    /// Opened straight onto the launcher (the floating prompt): leaving it closes Axel.
    prompt_first: bool,
    /// Last size asked of `Deps::fit_prompt`.
    prompt_size: Option<crate::PromptSize>,
    /// Settling the prompt pane on the rows it needs (see [`App::settle_prompt`]).
    prompt_fit: Option<PromptFit>,
    last_refresh: Instant,
    confirm_close: bool,
}

impl<'a> App<'a> {
    fn new(deps: &'a Deps<'a>, owner_pk: &'a str, initial: Screen) -> Self {
        let now = now_secs();
        // Start empty on a load error: opening the screen refreshes it, and
        // the refresh shows the error in the screen's flash line.
        let dashboard = Dashboard::new(glue::load_dashboard(deps.store, owner_pk, now).unwrap_or_default());
        let inbox = Inbox::new(glue::load_inbox(deps.store, owner_pk).unwrap_or_default());
        let launcher = Self::fresh_launcher(deps);
        let prompt_first = initial == Screen::Launcher;
        let focused = initial != Screen::Threads;
        let mut app = Self {
            deps,
            owner_pk,
            screen: Screen::Dashboard,
            dashboard,
            launcher,
            inbox,
            thread: None,
            picker: ThreadPicker { can_manage: deps.manage_thread.is_some(), ..Default::default() },
            usage: Default::default(),
            inspect: None,
            focused,
            prompt_first,
            prompt_size: None,
            prompt_fit: None,
            last_refresh: Instant::now(),
            confirm_close: false,
        };
        app.open(initial);
        app
    }

    fn fresh_launcher(deps: &Deps) -> Launcher {
        let (projects, projects_error) = or_empty(glue::load_projects(deps.store));
        let (agents, agents_error) = or_empty(glue::load_agents(deps.store));
        let harnesses = deps.harnesses.iter().map(|h| h.to_string()).collect();
        let mut l = Launcher::new(deps.cwd.clone(), projects, agents, harnesses);
        l.pane_grows = deps.fit_prompt.is_some();
        l.error = projects_error.or(agents_error);
        l
    }

    fn open(&mut self, screen: Screen) {
        match &screen {
            Screen::Launcher if !matches!(self.screen, Screen::Launcher) => {
                // Entering the launcher for a new thread: drop any spawn-mode launcher and
                // re-read projects/agents so the lists are fresh.
                if self.launcher.spawn.is_some() {
                    self.launcher = Self::fresh_launcher(self.deps);
                } else {
                    let (projects, projects_error) = or_empty(glue::load_projects(self.deps.store));
                    let (agents, agents_error) = or_empty(glue::load_agents(self.deps.store));
                    self.launcher.set_projects(projects);
                    self.launcher.set_agents(agents);
                    if let Some(error) = projects_error.or(agents_error) {
                        self.launcher.error = Some(error);
                    }
                }
            }
            Screen::Thread(tid) => {
                let same = self.thread.as_ref().is_some_and(|t| &t.thread_id == tid);
                if !same {
                    // Start empty on a load error: the refresh below shows it in the status line.
                    let data = glue::load_thread(self.deps.store, self.owner_pk, tid, now_secs()).unwrap_or_default();
                    self.thread = Some(ThreadView::new(tid, data));
                }
            }
            Screen::Inspect(home) => {
                let same = self.inspect.as_ref().is_some_and(|i| &i.home_thread == home);
                if !same {
                    self.inspect = Some(Inspector::new(home.clone(), Default::default()));
                }
            }
            _ => {}
        }
        self.screen = screen;
        self.refresh(true);
    }

    fn refresh_interval(&self) -> Duration {
        match (&self.screen, &self.thread) {
            (Screen::Thread(_), Some(t)) if t.is_live() => THREAD_REFRESH_LIVE,
            (Screen::Thread(_), _) => THREAD_REFRESH_IDLE,
            _ => REFRESH,
        }
    }

    fn refresh(&mut self, force: bool) {
        if !force && self.last_refresh.elapsed() < self.refresh_interval() {
            return;
        }
        self.last_refresh = Instant::now();
        let now = now_secs();
        match &self.screen {
            Screen::Dashboard => {
                match glue::load_dashboard(self.deps.store, self.owner_pk, now) {
                    Ok(d) => self.dashboard.set_data(d),
                    Err(e) => self.dashboard.set_flash(format!("refresh failed: {e}"), now),
                }
                self.dashboard.tick(now);
            }
            Screen::Inbox => {
                match glue::load_inbox(self.deps.store, self.owner_pk) {
                    Ok(d) => self.inbox.set_data(d),
                    Err(e) => self.inbox.set_flash(format!("refresh failed: {e}"), now),
                }
                self.inbox.tick(now);
            }
            Screen::Thread(tid) => {
                if let Some(t) = self.thread.as_mut() {
                    match glue::load_thread(self.deps.store, self.owner_pk, tid, now) {
                        Ok(d) => t.set_data(d),
                        Err(e) => t.set_error(t!("error: refresh failed: {error}", error = e)),
                    }
                }
            }
            Screen::Threads => match glue::load_recent_threads(self.deps.store, self.owner_pk, now) {
                Ok(t) => self.picker.set_threads(t),
                Err(e) => eprintln!("axel: refresh failed: {e}"),
            },
            Screen::Usage(thread) => match glue::load_usage(self.deps.store, now, thread.as_deref()) {
                Ok(u) => self.usage = u,
                Err(e) => eprintln!("axel: refresh failed: {e}"),
            },
            Screen::Inspect(_) => {
                if let Some(i) = self.inspect.as_mut() {
                    let now = now_ms();
                    let scope_thread = match &i.scope {
                        crate::inspect::Scope::Thread(t) => Some(t.as_str()),
                        _ => None,
                    };
                    match glue::load_inspect(self.deps.store, &i.query(now), scope_thread, now) {
                        Ok(d) => i.set_data(d),
                        Err(e) => eprintln!("axel: refresh failed: {e}"),
                    }
                }
            }
            Screen::Launcher => {}
        }
    }

    /// The prompt pane grows with the prompt's lines (and for the full
    /// launch form), and shrinks back, so the recent threads below stay visible.
    fn fit_prompt(&mut self) {
        let Some(fit) = self.deps.fit_prompt else { return };
        let size = if matches!(self.screen, Screen::Launcher) && self.launcher.step != Step::Title {
            crate::PromptSize::Form
        } else {
            let width = crossterm::terminal::size().map_or(80, |(w, _)| w);
            crate::PromptSize::Rows(view::launcher_view::prompt_pane_rows(&self.launcher, width))
        };
        if self.prompt_size != Some(size) {
            self.prompt_size = Some(size);
            // What Rex's pane chrome cost last time (rows asked beyond those
            // needed) goes into every later ask, growing or shrinking, so the
            // pane lands on its size at once instead of overshooting.
            let extra = self.prompt_fit.map_or(0, |f| f.asked.saturating_sub(f.want));
            let (size, fit_next) = match size {
                crate::PromptSize::Rows(want) => {
                    let asked = want + extra;
                    (crate::PromptSize::Rows(asked), Some(PromptFit { want, asked, tries: 0, at: Instant::now() }))
                }
                crate::PromptSize::Form => (size, self.prompt_fit.map(|f| PromptFit { tries: 4, ..f })),
            };
            self.prompt_fit = fit_next;
            fit(size);
        }
    }

    /// The pane Rex gave the prompt can come out short of what was asked
    /// (splits are sized by ratio, and pane title bars take rows too): ask
    /// again for what's missing, a few times, so every line shows.
    fn settle_prompt(&mut self, height: u16) {
        let Some(fit) = self.deps.fit_prompt else { return };
        let Some(f) = self.prompt_fit.as_mut() else { return };
        let Some(ask) = f.correction(height) else { return };
        fit(crate::PromptSize::Rows(ask));
    }

    fn draw(&self, frame: &mut ratatui::Frame) {
        let now = now_secs();
        match &self.screen {
            Screen::Dashboard => view::dashboard_view::render(frame, &self.dashboard, now),
            Screen::Launcher => view::launcher_view::render(frame, &self.launcher, now),
            Screen::Inbox => view::inbox_view::render(frame, &self.inbox, now),
            Screen::Threads => view::picker_view::render(frame, &self.picker, self.focused, now),
            Screen::Usage(_) => view::usage_view::render(frame, &self.usage, frame.area()),
            Screen::Inspect(_) => {
                if let Some(i) = &self.inspect {
                    view::inspect_view::render(frame, i, frame.area());
                }
            }
            Screen::Thread(_) => {
                if let Some(t) = &self.thread {
                    view::thread_view::render(frame, t, now);
                }
            }
        }
        if self.confirm_close {
            let question = if matches!(self.screen, Screen::Thread(_)) {
                t!("Close thread view?")
            } else {
                t!("Close dashboard?")
            };
            crate::util::draw_close_confirmation(frame, question);
        }
    }

    /// Returns `Some(outcome)` when the UI should exit.
    fn handle(&mut self, ev: Event) -> Option<Outcome> {
        crate::util::log_key(&ev);
        if self.confirm_close {
            if let Event::Key(key) = ev
                && let Some(confirmed) = crate::util::close_confirmation_key(key)
            {
                self.confirm_close = false;
                return confirmed.then_some(Outcome::Quit);
            }
            return None;
        }
        match ev {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.handle_key(key),
            Event::FocusGained => {
                self.focused = true;
                None
            }
            Event::FocusLost => {
                self.focused = false;
                None
            }
            Event::Mouse(m) => self.handle_mouse(m.kind),
            Event::Paste(text) => {
                self.handle_paste(&text);
                None
            }
            _ => None,
        }
    }

    /// A key, to the screen that has it.
    fn handle_key(&mut self, key: KeyEvent) -> Option<Outcome> {
        let outcome = match &self.screen {
            Screen::Dashboard => {
                let action = self.dashboard.handle_key(key, now_secs());
                self.on_dashboard(action)
            }
            Screen::Launcher => {
                let action = self.launcher.handle_key(key);
                let out = self.on_launcher(action);
                self.sync_runtime_label();
                self.fit_prompt();
                out
            }
            Screen::Inbox => {
                let action = self.inbox.handle_key(key);
                self.on_inbox(action)
            }
            Screen::Thread(_) => {
                let action = self.thread.as_mut().map(|thread| {
                    thread.refresh_menus(self.deps.store);
                    thread.handle_key(key)
                }).unwrap_or(ThreadAction::Back);
                self.on_thread(action)
            }
            Screen::Threads => {
                self.focused = true;
                let action = self.picker.handle_key(key);
                self.on_picker(action)
            }
            // Nothing to pick: Esc or q closes it; i opens the token inspector.
            Screen::Usage(_) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => Some(Outcome::Quit),
                KeyCode::Char('i') => {
                    let opened = self.deps.open_inspector.is_some_and(|f| f().is_ok());
                    if !opened {
                        self.open(Screen::Inspect(None));
                    }
                    None
                }
                _ => None,
            },
            Screen::Inspect(_) => {
                let action = self.inspect.as_mut().map_or(InspectAction::Quit, |i| i.handle_key(key));
                match action {
                    InspectAction::None => None,
                    InspectAction::Quit => Some(Outcome::Quit),
                    InspectAction::Reload => {
                        self.refresh(true);
                        None
                    }
                    InspectAction::SetInspected(thread, on) => {
                        if let Err(e) = self.deps.store.set_thread_inspected(&thread, on) {
                            eprintln!("axel: inspect: {e}");
                        }
                        self.refresh(true);
                        None
                    }
                }
            }
        };
        if matches!(outcome, Some(Outcome::Quit))
            && matches!(self.screen, Screen::Dashboard | Screen::Thread(_) | Screen::Threads)
        {
            self.confirm_close = key.kind == KeyEventKind::Press;
            return None;
        }
        outcome
    }

    /// The wheel: scrolls the thread, moves the selection in lists.
    fn handle_mouse(&mut self, kind: MouseEventKind) -> Option<Outcome> {
        let delta = match kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return None,
        };
        let code = if delta < 0 { KeyCode::Up } else { KeyCode::Down };
        match &self.screen {
            Screen::Thread(_) => {
                if let Some(t) = self.thread.as_mut() {
                    t.scroll(delta);
                }
                None
            }
            // The wheel only moves the cursor here; ↑ on the first row would leave the pane.
            Screen::Threads => {
                if !(code == KeyCode::Up && self.picker.sel == 0) {
                    self.picker.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
                }
                None
            }
            // Lists elsewhere: the wheel moves the selection, one row per notch.
            _ => self.handle(Event::Key(KeyEvent::new(code, KeyModifiers::NONE))),
        }
    }

    fn handle_paste(&mut self, text: &str) {
        match &self.screen {
            Screen::Launcher => {
                self.launcher.handle_paste(text);
                self.fit_prompt();
            }
            Screen::Thread(_) => {
                if let Some(t) = self.thread.as_mut() {
                    t.handle_paste(text);
                }
            }
            _ => {}
        }
    }

    fn on_dashboard(&mut self, action: DashAction) -> Option<Outcome> {
        match action {
            DashAction::None => None,
            DashAction::Quit => Some(Outcome::Quit),
            DashAction::OpenLauncher => {
                self.open(Screen::Launcher);
                None
            }
            DashAction::OpenInbox => {
                self.open(Screen::Inbox);
                None
            }
            DashAction::OpenThread(tid) => {
                // Showing it outside this TUI is a preference: on any error, open it here instead.
                let opened = self.deps.open_thread.is_some_and(|f| f(&tid).is_ok());
                if !opened {
                    self.open(Screen::Thread(tid));
                }
                None
            }
            DashAction::FocusSession(sid) => Some(Outcome::FocusSession(sid)),
            DashAction::Spawn { thread_id, title } => {
                let (agents, agents_error) = or_empty(glue::load_agents(self.deps.store));
                let harnesses = self.deps.harnesses.iter().map(|h| h.to_string()).collect();
                self.launcher = Launcher::for_spawn(self.deps.cwd.clone(), agents, harnesses, &thread_id, &title);
                self.launcher.error = agents_error;
                self.screen = Screen::Launcher;
                None
            }
            DashAction::Refresh => {
                self.refresh(true);
                None
            }
        }
    }

    /// Fill the launcher's "runtime: …" line from the chosen agent's harness.
    fn sync_runtime_label(&mut self) {
        if self.launcher.step == crate::launcher::Step::Summary {
            let label = self.launcher.chosen_agent_row().map(|a| (self.deps.runtime_label)(&a.harness));
            self.launcher.runtime_label = label;
        } else {
            self.launcher.runtime_label = None;
        }
    }

    fn on_launcher(&mut self, action: Action) -> Option<Outcome> {
        match action {
            Action::None => None,
            Action::Quit => Some(Outcome::Quit),
            Action::Back => {
                if self.launcher.spawn.is_some() {
                    self.launcher = Self::fresh_launcher(self.deps);
                } else if self.prompt_first {
                    return Some(Outcome::Quit);
                }
                self.open(Screen::Dashboard);
                None
            }
            Action::FocusThreads => {
                if let Some(focus) = self.deps.focus_peer {
                    focus();
                }
                None
            }
            Action::OpenInbox => {
                self.open(Screen::Inbox);
                None
            }
            Action::CreateAgent(spec) => {
                match glue::create_agent(self.deps.store, self.deps.keystore, &spec) {
                    Ok(row) => {
                        let agents = glue::load_agents(self.deps.store).unwrap_or_else(|_| vec![row.clone()]);
                        self.launcher.agent_created(agents, &row.pubkey);
                    }
                    Err(e) => self.launcher.agent_create_failed(format!("{e:#}")),
                }
                None
            }
            Action::Launch(plan) => Some(Outcome::Launch(LaunchRequest {
                title: plan.title,
                projects: plan.projects,
                agent_pubkey: plan.agent_pubkey,
                workspace: match plan.workspace {
                    Workspace::InPlace => axel_store::WorkspaceKind::InPlace,
                    Workspace::Worktree => axel_store::WorkspaceKind::Worktree,
                    Workspace::Scratch => axel_store::WorkspaceKind::Scratch,
                },
                branch: plan.branch,
                thread_id: plan.thread_id,
                attachments: plan.attachments,
            })),
        }
    }

    fn on_picker(&mut self, action: PickAction) -> Option<Outcome> {
        match action {
            PickAction::None => None,
            PickAction::Quit => Some(Outcome::Quit),
            PickAction::FocusPrompt => {
                if let Some(focus) = self.deps.focus_peer {
                    focus();
                    self.focused = false;
                }
                None
            }
            PickAction::ManageMany(ids, op) => {
                if let Some(manage) = self.deps.manage_thread {
                    let notice = manage_picked_threads(&mut self.picker, ids, op, manage);
                    self.refresh(true);
                    self.picker.notice = Some(notice);
                }
                None
            }
            PickAction::Manage(tid, op) => {
                let title = self.picker.threads.iter().find(|t| t.id == tid).map(|t| t.title.clone()).unwrap_or_default();
                if let Some(manage) = self.deps.manage_thread {
                    self.picker.notice = Some(match manage(&tid, op) {
                        Ok(()) => {
                            match op {
                                crate::ThreadOp::Settle => t!("Settled “{title}”", title = title),
                                crate::ThreadOp::Reopen => t!("Reopened “{title}”", title = title),
                                crate::ThreadOp::Archive => t!("Archived “{title}”", title = title),
                                crate::ThreadOp::Delete => t!("Deleted “{title}”", title = title),
                            }
                        }
                        Err(e) => format!("{e:#}"),
                    });
                }
                self.refresh(true);
                None
            }
            PickAction::Open(tid) => {
                // Showing it outside this TUI is a preference: on any error, open it here instead.
                let opened = self.deps.open_thread.is_some_and(|f| f(&tid).is_ok());
                if !opened {
                    self.open(Screen::Thread(tid));
                }
                None
            }
        }
    }

    fn on_inbox(&mut self, action: InboxAction) -> Option<Outcome> {
        let now = now_secs();
        let allow = matches!(action, InboxAction::Allow(_));
        match action {
            InboxAction::None => None,
            InboxAction::Quit => Some(Outcome::Quit),
            InboxAction::OpenLauncher => {
                self.open(Screen::Launcher);
                None
            }
            InboxAction::Refresh => {
                self.refresh(true);
                None
            }
            InboxAction::Allow(req) | InboxAction::Deny(req) => {
                match glue::reply_permission(self.deps.store, self.deps.keystore, &req, allow) {
                    Ok(()) => self.inbox.set_flash(
                        if allow {
                            t!("Allowed {agent}'s request", agent = req.agent_name)
                        } else {
                            t!("Denied {agent}'s request", agent = req.agent_name)
                        },
                        now,
                    ),
                    Err(e) => self.inbox.set_flash(t!("reply failed: {error}", error = format!("{e:#}")), now),
                }
                self.refresh(true);
                None
            }
            InboxAction::MarkRead => {
                match glue::mark_all_read(self.deps.store, self.owner_pk, &self.inbox.data) {
                    Ok(true) => self.inbox.set_flash(t!("Marked all read"), now),
                    Ok(false) => self.inbox.set_flash(t!("Nothing to mark"), now),
                    Err(e) => self.inbox.set_flash(t!("mark read failed: {error}", error = format!("{e:#}")), now),
                }
                self.refresh(true);
                None
            }
        }
    }

    fn on_thread(&mut self, action: ThreadAction) -> Option<Outcome> {
        match action {
            // The thread controls are a floating pane of the composer; inline, nothing opens.
            ThreadAction::StartSwarm { command } => {
                if let Some(view) = self.thread.as_mut() {
                    crate::compose::launch_swarm(self.deps, view, &command);
                }
                None
            }
            ThreadAction::OpenDirectory => {
                if let Some(view) = self.thread.as_mut()
                    && let Some(open) = self.deps.open_directory
                    && let Err(error) = open(&view.data.thread_id)
                { view.on_reply(Err(format!("{error:#}"))); }
                None
            }
            ThreadAction::Manage | ThreadAction::OpenTerminal => None,
            ThreadAction::None => None,
            ThreadAction::Quit => Some(Outcome::Quit),
            ThreadAction::Back => {
                self.open(Screen::Dashboard);
                None
            }
            ThreadAction::OpenLog(sid) => Some(Outcome::OpenLog(sid)),
            ThreadAction::Declutter(on) => {
                if let Some(t) = self.thread.as_mut()
                    && let Err(e) = glue::set_declutter(self.deps.store, &t.thread_id, on)
                {
                    t.set_error(t!("error: {message}", message = format!("{e:#}")));
                }
                None
            }
            ThreadAction::Send { session_id, cmd } => {
                if let (crate::thread::SendCommand::Prompt { text, .. }, Some(t)) = (&cmd, self.thread.as_ref()) {
                    // A view setting: failing to save it must not hold the message.
                    let _ = glue::expand_mentioned(self.deps.store, &t.thread_id, text);
                }
                let reply = (self.deps.send)(&session_id, cmd).map_err(|e| format!("{e:#}"));
                if let Some(t) = self.thread.as_mut() {
                    t.on_reply(reply);
                }
                self.refresh(true);
                None
            }
            ThreadAction::Summon { thread_id, agent, text, attachments, skills } => {
                let mention = if text.is_empty() { format!("@{agent}") } else { text.clone() };
                let _ = glue::expand_mentioned(self.deps.store, &thread_id, &mention);
                let reply = (self.deps.summon)(&thread_id, &agent, &text, &attachments, skills).map_err(|e| format!("{e:#}"));
                if let Some(t) = self.thread.as_mut() {
                    match reply {
                        Ok(_session_id) => t.on_reply(Ok(crate::thread::SendReply::Ok)),
                        Err(e) => t.on_reply(Err(e)),
                    }
                }
                self.refresh(true);
                None
            }
        }
    }
}

/// Asking Rex for prompt rows until the pane has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PromptFit {
    /// Rows the prompt needs.
    want: u16,
    /// Rows last asked of Rex.
    asked: u16,
    tries: u8,
    at: Instant,
}

/// Wait this long after a resize before checking it took.
const PROMPT_SETTLE: Duration = Duration::from_millis(250);

impl PromptFit {
    /// What to ask next when the pane is `height` rows: the rows still
    /// missing on top of the last ask; `None` once it fits (or after a few tries).
    fn correction(&mut self, height: u16) -> Option<u16> {
        if height >= self.want || self.tries >= 4 || self.at.elapsed() < PROMPT_SETTLE {
            return None;
        }
        self.asked += self.want - height;
        self.tries += 1;
        self.at = Instant::now();
        Some(self.asked)
    }
}

fn event_loop(terminal: &mut ratatui::DefaultTerminal, deps: &Deps, owner_pk: &str, initial: Screen) -> Result<Outcome> {
    let mut app = App::new(deps, owner_pk, initial);
    loop {
        let size = terminal.size()?;
        app.launcher.prompt_width = view::launcher_view::prompt_width(size.width);
        if let Some(thread) = app.thread.as_mut() {
            thread.set_composer_width(size.width);
            thread.refresh_menus(app.deps.store);
            thread.before_draw();
        }
        app.dashboard.compact =
            view::dashboard_view::mode_for(ratatui::layout::Rect::new(0, 0, size.width, size.height))
                == view::dashboard_view::Mode::Compact;
        app.settle_prompt(size.height);
        terminal.draw(|f| app.draw(f))?;
        if event::poll(POLL)? {
            let ev = event::read()?;
            if let Some(outcome) = app.handle(ev) {
                return Ok(outcome);
            }
            // Drain any further queued events before redrawing (fast typing / paste).
            while event::poll(Duration::ZERO)? {
                let ev = event::read()?;
                if let Some(outcome) = app.handle(ev) {
                    return Ok(outcome);
                }
            }
        }
        app.refresh(false);
    }
}
/// Apply the snapshot once. Failed rows remain marked so the owner can retry them.
fn manage_picked_threads(picker: &mut ThreadPicker, ids: Vec<String>, op: crate::ThreadOp, manage: &crate::ManageThreadFn<'_>) -> String {
    assert!(!ids.is_empty() && ids.len() <= crate::picker::PICK_SELECTION_MAX);
    let total = ids.len();
    let mut completed = 0_u32;
    let mut failed = 0_u32;
    let mut first_error = None;
    for id in ids {
        match manage(&id, op) {
            Ok(()) => { completed += 1; picker.marked.remove(&id); }
            Err(error) => {
                failed += 1;
                if first_error.is_none() { first_error = Some(format!("{error:#}")); }
            }
        }
    }
    assert_eq!(completed as usize + failed as usize, total);
    let mut notice = t!("{completed} updated · {failed} failed", completed = completed, failed = failed);
    if let Some(error) = first_error { notice.push_str(&format!(": {error}")); }
    notice
}

#[cfg(test)]
mod prompt_fit_tests {
    use super::*;

    #[test]
    fn dashboard_close_requires_confirmation_and_ctrl_c_can_cancel() {
        let store = axel_store::Store::open_memory().unwrap();
        let keystore = axel_identity::Keystore::open_at(Default::default(), false).unwrap();
        let deps = Deps {
            store: &store, keystore: &keystore, cwd: Default::default(), harnesses: vec![],
            send: &|_, _| unreachable!(), summon: &|_, _, _, _, _| unreachable!(),
            runtime_label: &|_| unreachable!(), open_thread: None, focus_peer: None,
            fit_prompt: None, manage_thread: None, open_controls: None, open_terminal: None,
            start_swarm: None, open_directory: None, open_inspector: None,
        };
        let mut app = App::new(&deps, "owner", Screen::Dashboard);
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let yes = Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(app.handle(esc.clone()).is_none());
        assert!(app.confirm_close);
        assert!(app.handle(ctrl_c).is_none());
        assert!(!app.confirm_close);
        assert!(app.handle(esc).is_none());
        assert!(matches!(app.handle(yes), Some(Outcome::Quit)));
    }

    #[test]
    fn bulk_management_preserves_failed_selection_and_continues() {
        let mut picker = ThreadPicker::default();
        picker.marked.extend(["a".into(), "b".into(), "c".into()]);
        let calls = std::cell::RefCell::new(Vec::new());
        let manage = |id: &str, _: crate::ThreadOp| {
            calls.borrow_mut().push(id.to_owned());
            if id == "b" { anyhow::bail!("cannot stop session"); }
            Ok(())
        };
        let ids = picker.marked.iter().cloned().collect();
        let notice = manage_picked_threads(&mut picker, ids, crate::ThreadOp::Delete, &manage);
        assert_eq!(*calls.borrow(), vec!["a", "b", "c"]);
        assert_eq!(picker.marked, std::collections::BTreeSet::from(["b".into()]));
        assert!(notice.contains("cannot stop session"));
    }

    #[test]
    fn what_the_chrome_costs_carries_over_to_the_next_ask() {
        let past = Instant::now() - Duration::from_secs(1);
        // Growing to 8 rows needed an ask of 9.
        let grown = PromptFit { want: 8, asked: 9, tries: 1, at: past };
        let extra = grown.asked.saturating_sub(grown.want);
        // Deleting a line: 7 needed, so 8 asked straight away; the pane never
        // comes out short, so there is nothing to correct.
        let mut shrunk = PromptFit { want: 7, asked: 7 + extra, tries: 0, at: past };
        assert_eq!(shrunk.asked, 8);
        assert_eq!(shrunk.correction(7), None, "it fits at once");
    }

    #[test]
    fn a_short_pane_is_asked_again_for_the_missing_rows() {
        let past = Instant::now() - Duration::from_secs(1);
        let mut f = PromptFit { want: 8, asked: 8, tries: 0, at: past };
        assert_eq!(f.correction(7), Some(9), "a row short: ask for one more");
        f.at = past;
        assert_eq!(f.correction(7), Some(10), "still short: one more again");
        f.at = past;
        assert_eq!(f.correction(8), None, "it fits");
        assert_eq!(f.correction(12), None, "taller is fine (the pane never shrinks below its first size)");
        let mut f = PromptFit { want: 8, asked: 8, tries: 0, at: Instant::now() };
        assert_eq!(f.correction(5), None, "the resize may not have landed yet");
        let mut f = PromptFit { want: 8, asked: 8, tries: 4, at: past };
        assert_eq!(f.correction(5), None, "gives up after a few tries");
    }
}

