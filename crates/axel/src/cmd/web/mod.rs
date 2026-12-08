//! Web panes (RFD 0007): a thread's view drawn as a web page in its Rex
//! pane by Ladybird's terminal mode (`--headless=terminal`: frames as Kitty
//! graphics, input from the terminal's mouse and key reports), instead of as
//! terminal text.
//!
//! `axel web pane THREAD` is the pane's whole program.  It serves the
//! thread on `127.0.0.1` from this process and runs Ladybird in the same
//! pane; when Ladybird closes, the server goes with it, so nothing outlives
//! the pane.  The page shows the model the terminal view
//! draws (`axel_tui::load_thread_data`) and sends what you type the way the
//! terminal composer does (`axel_tui::thread::dispatch`).  Where Ladybird
//! isn't installed, or can't draw, the pane is the terminal view; `axel
//! panes terminal` makes that the choice everywhere.

mod assets;
mod attachments;
mod controls;
mod files;
mod guard;
mod server;
mod terminal;
mod theme;
mod usage;
mod view;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axel_i18n::t;
use axel_tui::manage::Outcome;
use axel_tui::model::ThreadData;
use axel_tui::thread::{ComposerTarget, Dispatch, dispatch_mention, dispatch_pinned};
use axel_tui::{SendCommand, SendReply};
use serde_json::{Value, json};

use super::Ctx;
use super::display::{Display, Pane};
use server::Action;

/// Where Ladybird is looked for, after `$AXEL_LADYBIRD`: on PATH (Linux
/// packages), then the macOS app in `/Applications` and `~/Applications`.
const LADYBIRD_ON_PATH: [&str; 2] = ["ladybird", "Ladybird"];
const LADYBIRD_APP: &str = "Ladybird.app/Contents/MacOS/Ladybird";

/// Ladybird's executable, when it is installed.  `$AXEL_LADYBIRD`, when
/// set, is the only place looked at: a path, or anything that isn't one to
/// mean "none" (what the tests use).
pub fn ladybird() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("AXEL_LADYBIRD") {
        let path = PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }
    if let Some(found) = LADYBIRD_ON_PATH.iter().find_map(|name| super::launch::which(name)) {
        return Some(found);
    }
    let homes = [Some(PathBuf::from("/Applications")), dirs::home_dir().map(|h| h.join("Applications"))];
    homes.into_iter().flatten().map(|dir| dir.join(LADYBIRD_APP)).find(|p| p.is_file())
}

/// Ladybird that gives up within this long of starting couldn't draw in
/// this terminal: the pane falls back to the terminal view.  It comes up in
/// well under a second; a refusal comes well before three.
const FALLBACK_WINDOW_SECS: u64 = 3;

/// The most text one message may carry from the page (bytes): the body
/// limit of the server, which also holds the JSON around it.
const MESSAGE_BYTES_MAX: usize = server::BODY_BYTES_MAX;

/// Device pixels per CSS pixel for a pane of `size`: a Retina display, or a
/// phone, draws more pixels per cell, so without this the page is drawn
/// small.  `$AXEL_WEB_SCALE` overrides it.
fn device_pixel_ratio(size: &terminal::PaneSize) -> f64 {
    if let Some(scale) = std::env::var("AXEL_WEB_SCALE").ok().and_then(|v| v.parse::<f64>().ok()) {
        return scale.clamp(DEVICE_PIXEL_RATIO_MIN, DEVICE_PIXEL_RATIO_MAX);
    }
    size.cell_height_px().map_or(DEVICE_PIXEL_RATIO_MIN, ratio_for_cell_height)
}

/// The ratio a terminal cell `cell_height` device pixels tall implies.  A
/// terminal's 13–14 point font makes cells about 17 CSS pixels tall, so the
/// ratio is how many of those fit, to the nearest half.
fn ratio_for_cell_height(cell_height: f64) -> f64 {
    const CSS_CELL_HEIGHT: f64 = 17.0;
    ((cell_height / CSS_CELL_HEIGHT * 2.0).round() / 2.0).clamp(DEVICE_PIXEL_RATIO_MIN, DEVICE_PIXEL_RATIO_MAX)
}


/// No display draws fewer device pixels than CSS pixels, and none we know
/// more than three.
const DEVICE_PIXEL_RATIO_MIN: f64 = 1.0;
const DEVICE_PIXEL_RATIO_MAX: f64 = 3.0;

/// `axel web pane THREAD --view PANE`: this pane shows one of the thread's
/// panes as a web page, or its terminal pane where Ladybird can't draw.
pub fn pane(thread_id: &str, view: Pane) -> Result<()> {
    let backend = ThreadBackend::open(thread_id, view)?;
    let Some(browser) = ladybird() else {
        return fall_back(thread_id, view, t!("Ladybird isn't installed"));
    };
    // After a Rex restart this pane comes back as the same web pane.
    super::resume::come_back_as(&["web", "pane", thread_id, "--view", view.as_str()], std::env::current_dir().ok().as_deref());
    // The composer closes the whole thread view, as the terminal one does.
    // Every view ends its Ladybird when the pane goes.
    let undock = (view == Pane::Composer).then(Undock::find).flatten();
    // A web composer is the thread's view as much as a terminal one: it
    // registers as axel:<window>, so activation finds it (issue #21).
    if view == Pane::Composer {
        super::rex_link::spawn(thread_id.to_string());
    }
    let on_close = undock.clone();
    super::ui::on_hangup(move || {
        terminal::end_running();
        if let Some(u) = on_close {
            u.run();
        }
    });
    let running = server::start(Arc::new(backend), server::Site::Thread(view), "")?;
    let started = Instant::now();
    // Terminal mode draws in this pane.  A temporary profile keeps each pane
    // apart from the owner's Ladybird (cookies, history) and from each other.
    // Before each start the page takes the pane's colours and text size, as
    // its frames can't be transparent and its text should be the terminal's.
    let mut dock_fitted = false;
    let fit = |size: &terminal::PaneSize, ratio: f64, colors: &terminal::Colors| {
        if !dock_fitted && size.rows > 0 {
            if let Some(dock) = &undock
                && let Some(stream) = &dock.stream
            {
                super::ui::fit_web_dock(&axel_rex::Rex::new(dock.rex.clone()), stream, dock.usage.as_deref(), size.rows);
            }
            dock_fitted = true;
        }
        running.set_theme(&theme::css(colors, theme::font_px(size, ratio)));
        running.url()
    };
    let painted = || running.painted();
    let outcome = terminal::run(&browser, &["--headless=terminal", "--temporary-profile"], device_pixel_ratio, fit, &painted);
    // Only a Ladybird that gave up at once, before loading the page, means
    // it can't draw here; a pane that went later just went.
    let early = started.elapsed() < Duration::from_secs(FALLBACK_WINDOW_SECS) && running.served() == 0;
    match &outcome {
        Ok(status) if early && !status.success() => {
            return fall_back(thread_id, view, &t!("Ladybird couldn't draw here ({status})", status = status));
        }
        Err(e) if early => return fall_back(thread_id, view, &t!("Ladybird couldn't draw here ({status})", status = format!("{e:#}"))),
        _ => {}
    }
    outcome?;
    if let Some(u) = undock {
        u.run();
    }
    Ok(())
}

/// What closing a web composer closes with it, found when it starts.
///
/// Rex's address for this pane is kept from then too: once the pane is
/// closing, Rex no longer says which session its block belongs to.
#[derive(Clone, Debug)]
struct Undock {
    rex: axel_rex::RexEnv,
    stream: Option<String>,
    usage: Option<String>,
    origin: Option<String>,
}

impl Undock {
    fn find() -> Option<Undock> {
        let env = axel_rex::detect()?;
        let (stream, usage) = super::ui::composer_neighbours(&axel_rex::Rex::new(env.clone()));
        let origin = std::env::var(super::ui::ORIGIN_BLOCK_ENV).ok().filter(|o| !o.is_empty());
        Some(Undock { rex: env, stream, usage, origin })
    }

    fn run(&self) {
        let rex = axel_rex::Rex::new(self.rex.clone());
        super::ui::undock(&rex, self.stream.as_deref(), self.usage.as_deref(), self.origin.as_deref());
    }
}

/// This pane's terminal counterpart instead, saying why.
fn fall_back(thread_id: &str, view: Pane, why: &str) -> Result<()> {
    eprintln!("axel: {}", t!("{why}; showing it as terminal text", why = why));
    Display::Terminal.panes().run(thread_id, view)
}

/// `axel web serve THREAD --view VIEW`: the pane's server alone, with its address on
/// stdout, until interrupted.  For a desktop browser, and for tests.
pub fn serve(thread_id: &str, view: Pane) -> Result<()> {
    let backend = ThreadBackend::open(thread_id, view)?;
    let running = server::start(Arc::new(backend), server::Site::Thread(view), "")?;
    println!("{}", running.url()?);
    // Flushing makes the address readable by whoever started us; if stdout
    // is gone there is no one to read it either.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    // Until interrupted: serving is all this command does.
    loop {
        std::thread::park();
    }
}

/// `axel web usage`: this pane shows the usage dashboard, drawn by
/// Ladybird; where it can't draw, the terminal usage screen.
pub fn usage_pane() -> Result<()> {
    let Some(browser) = ladybird() else {
        eprintln!("axel: {}", t!("{why}; showing it as terminal text", why = t!("Ladybird isn't installed")));
        return super::ui::run_usage_inline();
    };
    super::resume::come_back_as(&["web", "usage"], std::env::current_dir().ok().as_deref());
    super::ui::on_hangup(terminal::end_running);
    let running = server::start(Arc::new(UsageBackend::open()?), server::Site::Usage, "")?;
    let started = Instant::now();
    let fit = |size: &terminal::PaneSize, ratio: f64, colors: &terminal::Colors| {
        running.set_theme(&theme::css(colors, theme::font_px(size, ratio)));
        running.url()
    };
    let painted = || running.painted();
    let outcome = terminal::run(&browser, &["--headless=terminal", "--temporary-profile"], device_pixel_ratio, fit, &painted);
    let early = started.elapsed() < Duration::from_secs(FALLBACK_WINDOW_SECS) && running.served() == 0;
    match outcome {
        Ok(status) if early && !status.success() => {
            eprintln!("axel: {}", t!("{why}; showing it as terminal text", why = t!("Ladybird couldn't draw here ({status})", status = status)));
            super::ui::run_usage_inline()
        }
        Ok(_) => Ok(()),
        Err(e) if early => {
            eprintln!("axel: {}", t!("{why}; showing it as terminal text", why = t!("Ladybird couldn't draw here ({status})", status = format!("{e:#}"))));
            super::ui::run_usage_inline()
        }
        Err(e) => Err(e),
    }
}

/// `axel web header`: the launcher's header in this pane, the axolotl and
/// "Why not today?" centered; where Ladybird can't draw, the words alone.
pub fn header_pane() -> Result<()> {
    let Some(browser) = ladybird() else {
        return header_text();
    };
    super::ui::on_hangup(terminal::end_running);
    let running = server::start(Arc::new(StillBackend), server::Site::Header, "")?;
    let started = Instant::now();
    let fit = |size: &terminal::PaneSize, ratio: f64, colors: &terminal::Colors| {
        running.set_theme(&theme::css(colors, theme::font_px(size, ratio)));
        running.url()
    };
    let painted = || running.painted();
    let outcome = terminal::run(&browser, &["--headless=terminal", "--temporary-profile"], device_pixel_ratio, fit, &painted);
    let early = started.elapsed() < Duration::from_secs(FALLBACK_WINDOW_SECS) && running.served() == 0;
    match outcome {
        Ok(status) if early && !status.success() => header_text(),
        Err(_) if early => header_text(),
        other => other.map(|_| ()),
    }
}

/// The header as text, centered in the pane, until the pane closes.
fn header_text() -> Result<()> {
    let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 6));
    let title = t!("Why not today?");
    let pad = usize::from(columns).saturating_sub(title.chars().count()) / 2;
    let above = usize::from(rows.saturating_sub(1) / 2);
    print!("\x1b[?25l{}\x1b[1m{}{}\x1b[0m", "\n".repeat(above), " ".repeat(pad), title);
    // Nothing to flush to is no one to show the words to.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    // Until the pane closes: the words are all this pane shows.
    loop {
        std::thread::park();
    }
}

/// A page with nothing to load: the launcher's header.
struct StillBackend;

impl server::Backend for StillBackend {
    fn load(&self) -> Result<Value> {
        Ok(json!({}))
    }

    fn marker(&self) -> Option<(i64, i64)> {
        // Never changes: the poller never reloads it.
        Some((0, 0))
    }

    fn act(&self, _action: Action, _body: &Value) -> Result<Value> {
        bail!("{}", t!("the header only shows"))
    }
}

/// `axel web usage --browser`: serve the dashboard, open it in the default
/// browser, and print its address, until interrupted.
pub fn usage_browser() -> Result<()> {
    let running = server::start(Arc::new(UsageBackend::open()?), server::Site::Usage, "")?;
    let url = running.url()?;
    println!("{}", t!("usage dashboard: {url} (Ctrl-C to stop)", url = url));
    // Flushing makes the address readable by whoever started us; if stdout
    // is gone there is no one to read it either.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    // Without an opener the printed address is the way in.
    if let Err(e) = std::process::Command::new(opener).arg(&url).status() {
        eprintln!("axel: {}", t!("could not open a browser ({error}); open the address above", error = e));
    }
    // Until interrupted: serving is all this command does.
    loop {
        std::thread::park();
    }
}

/// The usage dashboard's data: every agent's usage, read-only.
struct UsageBackend {
    reader: Mutex<axel_store::Store>,
}

impl UsageBackend {
    fn open() -> Result<UsageBackend> {
        let reader = axel_store::Store::open_default().context(t!("opening ~/.axel/axel.db"))?;
        Ok(UsageBackend { reader: Mutex::new(reader) })
    }
}

impl server::Backend for UsageBackend {
    fn load(&self) -> Result<Value> {
        let store = self.reader.lock().map_err(|_| anyhow::anyhow!("the usage reader is poisoned"))?;
        usage::load(&store, chrono::Local::now())
    }

    fn marker(&self) -> Option<(i64, i64)> {
        self.reader.lock().ok()?.usage_marker().ok()
    }

    fn act(&self, _action: Action, _body: &Value) -> Result<Value> {
        bail!("{}", t!("the usage dashboard only reads"))
    }
}

/// The thread a pane shows, and what the page may do to it.
struct ThreadBackend {
    thread_id: String,
    view: Pane,
    owner_pk: String,
    /// For loading, which polls.  Actions open a context of their own on
    /// the connection's thread (a `Ctx` holds Rex's runner, which stays on
    /// one thread), so they never wait behind a poll.
    reader: Mutex<axel_store::Store>,
    updates: Option<Mutex<UpdateState>>,
    /// The staged images the page's draft may hold, kept alive for `axel gc`.
    held: Mutex<attachments::DraftHold>,
    /// The draft recipient's workspace listing, reused for a few seconds.
    files: files::Files,
}

struct UpdateState {
    receiver: std::sync::mpsc::Receiver<Option<String>>,
    hint: Option<String>,
}

impl UpdateState {
    fn current(&mut self) -> Option<String> {
        match self.receiver.try_recv() {
            Ok(hint) => self.hint = hint,
            // Optional background checks may not have answered, or may have stopped.
            Err(std::sync::mpsc::TryRecvError::Empty | std::sync::mpsc::TryRecvError::Disconnected) => {}
        }
        self.hint.clone()
    }
}

fn message_dispatch(store: &axel_store::Store, data: &ThreadData, text: &str, target: Option<&Value>) -> Result<Dispatch> {
    if let Some(dispatch) = dispatch_mention(text, data) {
        return Ok(dispatch);
    }
    let Some(target) = target.filter(|value| !value.is_null()) else { return Ok(dispatch_pinned(text, data, None)) };
    let target = target.as_object().context("composer target must be an object")?;
    let field = |key| match target.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_str().filter(|s| !s.is_empty()).map(Some).with_context(|| format!("invalid composer target {key}")),
    };
    let agent = field("agent")?;
    let session_id = field("session_id")?;
    let on_thread = |agent: &str| data.agents.iter().any(|(name, _, _)| name.eq_ignore_ascii_case(agent));
    let agent = if let Some(id) = session_id {
        let session = store.get_session(id)?.with_context(|| t!("no session {id}", id = id))?;
        if session.thread_id != data.thread_id {
            bail!("{}", t!("that session is on another thread"));
        }
        let name = match data.live_sessions.iter().find(|s| s.id == id) {
            Some(live) => live.agent_name.clone(),
            None => store.agent_by_pubkey(&session.agent_pubkey)?.map(|agent| agent.name)
                .or_else(|| agent.filter(|agent| on_thread(agent)).map(str::to_string))
                .context("the target agent is unavailable")?,
        };
        if agent.is_some_and(|agent| !name.eq_ignore_ascii_case(agent)) {
            bail!("composer target agent does not match the session");
        }
        name
    } else {
        let agent = agent.context("composer target needs an agent or session ID")?;
        if !on_thread(agent)
            && !data.last_agent_name.as_ref().is_some_and(|name| name.eq_ignore_ascii_case(agent))
        {
            bail!("the target agent is not on this thread");
        }
        agent.to_string()
    };
    let pin = ComposerTarget { agent, session_id: session_id.map(str::to_string) };
    Ok(dispatch_pinned(text, data, Some(&pin)))
}

impl ThreadBackend {
    fn open(thread_id: &str, view: Pane) -> Result<ThreadBackend> {
        let ctx = Ctx::open()?;
        let thread = ctx.store.get_thread(thread_id)?.with_context(|| t!("no thread {id}", id = thread_id))?;
        let owner_pk = ctx.owner()?.public().to_base58();
        let reader = axel_store::Store::open_default().context(t!("opening ~/.axel/axel.db"))?;
        let updates = (view == Pane::Composer).then(|| Mutex::new(UpdateState { receiver: axel_tui::start_update_check(), hint: None }));
        Ok(ThreadBackend { thread_id: thread.id, view, owner_pk, reader: Mutex::new(reader), updates, held: Mutex::default(), files: files::Files::default() })
    }

    fn send(&self, ctx: &Ctx, body: &Value) -> Result<Value> {
        let text = body["text"].as_str().map(str::trim).unwrap_or_default();
        let files = attachments::from_message(body)?;
        if text.is_empty() && files.is_empty() {
            bail!("{}", t!("nothing to send"));
        }
        let text = if text.is_empty() { "Please look at the attached files." } else { text };
        if text.len() > MESSAGE_BYTES_MAX {
            bail!("{}", t!("that message is longer than {max} bytes", max = MESSAGE_BYTES_MAX));
        }
        let steer = body["steer"].as_bool().unwrap_or(false);
        attachments::deliver(&self.held, &files, || self.dispatch(ctx, text, &files, steer, body.get("target")))
    }

    fn dispatch(&self, ctx: &Ctx, text: &str, files: &[PathBuf], steer: bool, target: Option<&Value>) -> Result<Value> {
        let files = files.to_vec();
        let data = axel_tui::load_thread_data(&ctx.store, &self.owner_pk, &self.thread_id)?;
        match message_dispatch(&ctx.store, &data, text, target)? {
            Dispatch::Prompt { session_id, text } => {
                let reply = super::ui::send_to_session(ctx, &session_id, SendCommand::Prompt { text, attachments: files, steer, skills: vec![] })?;
                reply_json(reply)
            }
            Dispatch::Summon { agent, text } => {
                super::ui::summon(ctx, &self.thread_id, &agent, &text, &files, vec![])?;
                Ok(json!({ "note": t!("summoning @{agent}…", agent = agent) }))
            }
            Dispatch::NoTarget => {
                bail!("{}", t!("no agent is on this thread yet: start with @name and what you want done"))
            }
        }
    }

    /// What the controls page picked: asked about first (`confirmed` false),
    /// as the terminal pane asks, then carried out.  Closing, or an action
    /// after which the pane has nothing left to show, closes its layer.
    fn control(&self, ctx: &Ctx, body: &Value) -> Result<Value> {
        let data = super::manage::load(&ctx.store, &self.thread_id, None)?;
        let outcome = controls::parse_outcome(&body["outcome"], &data).context(t!("that isn't something the controls offer"))?;
        let ask = !body["confirmed"].as_bool().unwrap_or(false) && !matches!(outcome, Outcome::Close | Outcome::Rename(_));
        if ask {
            return Ok(json!({ "confirm": axel_tui::manage::confirm_question(&outcome), "danger": matches!(outcome, Outcome::HardReset) }));
        }
        let note = super::manage::act(ctx, &self.thread_id, &outcome)?;
        match note {
            Some(note) if !matches!(outcome, Outcome::Archive) => Ok(json!({ "note": note })),
            _ => {
                super::ui::close_own_layer(ctx);
                Ok(json!({ "close": true }))
            }
        }
    }

    fn cycle_mode(&self, ctx: &Ctx, body: &Value) -> Result<Value> {
        use axel_store::RuntimeMode;
        let session_id = self.own_session(ctx, body)?;
        let data = axel_tui::load_thread_data(&ctx.store, &self.owner_pk, &self.thread_id)?;
        let session = data.live_sessions.iter().find(|s| s.id == session_id && s.managed)
            .context("no managed session to switch modes on")?;
        let mode = match session.mode {
            RuntimeMode::Supervised => RuntimeMode::Edits,
            RuntimeMode::Edits => RuntimeMode::Plan,
            RuntimeMode::Plan => RuntimeMode::Autopilot,
            RuntimeMode::Autopilot => RuntimeMode::Supervised,
        };
        reply_json(super::ui::send_to_session(ctx, &session_id, SendCommand::SetMode { mode })?)?;
        Ok(json!({ "mode": mode.as_str() }))
    }

    /// Whose workspace the draft in `body` (`text`, `target`, as `/api/send`
    /// gets them) searches: the session a send would reach, when it is a live
    /// managed one on this machine.
    fn file_recipient(&self, ctx: &Ctx, body: &Value) -> Result<files::Recipient> {
        let data = axel_tui::load_thread_data(&ctx.store, &self.owner_pk, &self.thread_id)?;
        let text = body["text"].as_str().map(str::trim).unwrap_or_default();
        let dispatch = message_dispatch(&ctx.store, &data, text, body.get("target"))?;
        Ok(files::recipient(&dispatch, &data))
    }

    fn listing(&self, ctx: &Ctx, recipient: &files::Recipient) -> Option<files::Found> {
        let files::Recipient::Local(id) = recipient else { return None };
        let socket = axel_tui::files::workspace_socket(&ctx.store, id);
        Some(self.files.listing(id, socket, axel_tui::files::list_workspace))
    }

    /// `/api/files`: the recipient's files matching the word at the cursor.
    fn find_files(&self, ctx: &Ctx, body: &Value) -> Result<Value> {
        let word = files::word(body)?;
        let recipient = self.file_recipient(ctx, body)?;
        let found = self.listing(ctx, &recipient);
        Ok(files::reply(&recipient, found, word))
    }

    /// `/api/attach {file, session_id, text, target}`: a picked workspace
    /// file, while the session whose listing offered it still receives the draft.
    fn attach_pick(&self, ctx: &Ctx, body: &Value, file: &str, offered_by: &str) -> Result<Value> {
        let recipient = self.file_recipient(ctx, body)?;
        let listing = match self.listing(ctx, &recipient) {
            Some(files::Found::Listed(listing)) => listing,
            Some(files::Found::NeedsRestart) => bail!("{}", t!("this agent's host predates file search; restart its session")),
            None => Arc::default(),
        };
        let path = files::resolve_pick(&recipient, offered_by, &listing, file)?;
        let note = files::inline_note(&path);
        let mut reply = attachments::attach_found(path)?;
        if let Some(note) = note {
            reply["note"] = json!(note);
        }
        Ok(reply)
    }

    /// A session of this thread named by the page, which may not reach others.
    fn own_session(&self, ctx: &Ctx, body: &Value) -> Result<String> {
        let id = body["session_id"].as_str().context(t!("which session?"))?;
        let session = ctx.store.get_session(id)?.with_context(|| t!("no session {id}", id = id))?;
        if session.thread_id != self.thread_id {
            bail!("{}", t!("that session is on another thread"));
        }
        Ok(session.id)
    }
}

fn reply_json(reply: SendReply) -> Result<Value> {
    Ok(match reply {
        SendReply::Ok | SendReply::Status { .. } => json!({ "ok": true }),
        SendReply::Queued { .. } => json!({ "note": t!("queued: it goes in when the running turn ends") }),
        SendReply::Steering { .. } => json!({ "note": t!("sent into the running turn: read at its next step") }),
        SendReply::Error { message } => bail!("{message}"),
    })
}

impl server::Backend for ThreadBackend {
    fn load(&self) -> Result<Value> {
        let store = self.reader.lock().map_err(|_| anyhow::anyhow!("the reader was poisoned"))?;
        if self.view == Pane::Controls {
            return Ok(controls::controls(&super::manage::load(&store, &self.thread_id, None)?));
        }
        let data = axel_tui::load_thread_data(&store, &self.owner_pk, &self.thread_id)?;
        let usage = axel_tui::load_usage_data(&store, &self.thread_id)?;
        let mut value = view::thread(&data, &usage);
        value["version"] = json!(env!("CARGO_PKG_VERSION"));
        value["update_hint"] = match &self.updates {
            Some(updates) => json!(updates.lock().map_err(|_| anyhow::anyhow!("update state lock poisoned"))?.current()),
            None => Value::Null,
        };
        Ok(value)
    }

    fn marker(&self) -> Option<(i64, i64)> {
        // Can't tell: the poll then loads in full, which is correct, only slower.
        self.reader.lock().ok().and_then(|store| store.change_marker().ok())
    }

    fn tick(&self) {
        if let Ok(mut held) = self.held.lock() {
            held.refresh(&attachments::staging_dir());
        }
    }

    fn act(&self, action: Action, body: &Value) -> Result<Value> {
        let ctx = Ctx::open()?;
        match action {
            Action::Send => self.send(&ctx, body),
            Action::Files => self.find_files(&ctx, body),
            Action::Attach => {
                let reply = match files::pick(body)? {
                    Some((file, session_id)) => self.attach_pick(&ctx, body, file, session_id)?,
                    None => attachments::attach(body)?,
                };
                if let Ok(mut held) = self.held.lock() {
                    held.attached(&reply);
                }
                Ok(reply)
            }
            Action::Draft => {
                let mut held = self.held.lock().map_err(|_| anyhow::anyhow!("the draft lease is poisoned"))?;
                // Without a generation: a page load asking for its own.
                let Some(generation) = body.get("generation") else {
                    return Ok(json!({ "generation": held.new_page() }));
                };
                let generation = generation.as_u64().context("which page load?")?;
                let seq = body["seq"].as_u64().context("which report?")?;
                held.draft(generation, seq, attachments::from_message(body)?);
                Ok(json!({}))
            }
            Action::CycleMode => self.cycle_mode(&ctx, body),
            Action::Answer => {
                let session_id = self.own_session(&ctx, body)?;
                let item_id = body["item_id"].as_str().context(t!("which question?"))?.to_string();
                let option_id = body["option_id"].as_str().context(t!("which answer?"))?.to_string();
                reply_json(super::ui::send_to_session(&ctx, &session_id, SendCommand::Answer { item_id, option_id })?)
            }
            Action::Cancel => {
                let session_id = self.own_session(&ctx, body)?;
                reply_json(super::ui::send_to_session(&ctx, &session_id, SendCommand::Cancel)?)
            }
            Action::Control => self.control(&ctx, body),
            Action::OpenControls => {
                let rex = ctx.rex.as_ref().context(t!("the thread controls need Rex"))?;
                super::ui::open_controls(rex, &self.thread_id);
                Ok(json!({ "ok": true }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_dispatch_validates_the_pinned_session_and_keeps_legacy_routing() {
        use axel_store::{Harness, NewSession, RuntimeMode, SessionRuntime, Store};
        use axel_tui::model::LiveSession;
        let store = Store::open_memory().unwrap();
        let owner = axel_identity::Keypair::generate();
        let thread = store.create_thread(&owner, "here", "here", None).unwrap();
        let other = store.create_thread(&owner, "elsewhere", "elsewhere", None).unwrap();
        let environment = store.local_environment().unwrap();
        let start = |thread_id: &str| store.start_session(&owner, &NewSession {
            thread_id: thread_id.into(), agent_pubkey: owner.public().to_base58(),
            environment_id: environment.id.clone(), environment_label: environment.label.clone(),
            project_repo_key: None, harness: Harness::Claude, runtime_mode: RuntimeMode::default(),
            resumed_from: None, runtime: SessionRuntime::Managed,
        }).unwrap().id;
        let pinned = start(&thread.id);
        let foreign = start(&other.id);
        let live = |id: &str, agent_name: &str, reply| LiveSession {
            id: id.into(), agent_name: agent_name.into(), managed: true, started_at: 1,
            mode: RuntimeMode::default(), host: None, last_reply_at: Some(reply), host_schema: None,
        };
        let data = ThreadData {
            thread_id: thread.id,
            live_sessions: vec![live("newest", "Nova", 2), live(&pinned, "Atlas", 1)],
            ..Default::default()
        };
        let prompt = |session_id: &str| Dispatch::Prompt { session_id: session_id.into(), text: "hi".into() };
        assert_eq!(message_dispatch(&store, &data, "hi", Some(&json!({"session_id": pinned}))).unwrap(), prompt(&pinned));
        assert_eq!(message_dispatch(&store, &data, "hi", None).unwrap(), prompt("newest"));
        assert!(message_dispatch(&store, &data, "hi", Some(&json!({"session_id": foreign}))).is_err());
        assert!(message_dispatch(&store, &data, "hi", Some(&json!({"session_id": pinned, "agent": "Nova"}))).is_err());
        assert_eq!(message_dispatch(&store, &data, "hi", Some(&Value::Null)).unwrap(), prompt("newest"));
        assert!(message_dispatch(&store, &data, "hi", Some(&json!({"agent": "unrelated"}))).is_err());

        store.end_session(&owner, &pinned, None).unwrap();
        let mut data = data;
        data.agents.push(("Atlas".into(), None, axel_store::StatusState::Idle));
        data.live_sessions.pop();
        let stale = json!({"session_id": pinned, "agent": "Atlas"});
        assert_eq!(
            message_dispatch(&store, &data, "hi", Some(&stale)).unwrap(),
            Dispatch::Summon { agent: "Atlas".into(), text: "hi".into() }
        );
        let invalid = json!({"session_id": "missing", "agent": "unavailable"});
        assert_eq!(
            message_dispatch(&store, &data, "@nova hi", Some(&invalid)).unwrap(),
            Dispatch::Prompt { session_id: "newest".into(), text: "@nova hi".into() }
        );
        data.live_sessions.push(live("replacement", "Atlas", 1));
        assert_eq!(message_dispatch(&store, &data, "hi", Some(&stale)).unwrap(), prompt("replacement"));
    }

    #[test]
    fn a_retina_pane_draws_at_twice_the_pixels() {
        assert_eq!(ratio_for_cell_height(17.0), 1.0, "a 1x display, a 13-point font");
        assert_eq!(ratio_for_cell_height(34.0), 2.0, "the same on Retina");
        assert_eq!(ratio_for_cell_height(26.0), 1.5, "a 1.5x display");
        assert_eq!(ratio_for_cell_height(3.0), DEVICE_PIXEL_RATIO_MIN, "a terminal reporting nonsense");
        assert_eq!(ratio_for_cell_height(400.0), DEVICE_PIXEL_RATIO_MAX);
    }
}
