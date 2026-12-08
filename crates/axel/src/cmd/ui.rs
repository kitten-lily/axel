//! The launcher: a floating centered pane inside Rex, or inline elsewhere.
//!
//! Layout calls to Rex (focus, resize, label, close a pane) are best effort
//! throughout, and their errors are dropped on purpose: a pane left unfocused,
//! unlabelled or at Rex's own size still works, and the user can fix it by
//! hand.  Calls that open the panes a command exists for are errors.

use anyhow::{Context, Result};
use axel_acp::socket::SkillRef;
use axel_i18n::t;
use axel_tui::{Deps, Outcome, Screen, SendCommand, SendReply};
use axel_store::SessionRuntime;

use super::display::{Display, Pane};
use super::{Ctx, launch};
use crate::cli::ScreenArg;

/// Floating pane bounds as fractions of the window, centered.
/// The launcher is a short strip; the dashboard and inbox need room.
/// The prompt with the recent threads under it, in the upper part of the
/// window, not flush with the top.
const PROMPT_BOUNDS: [f64; 4] = [0.20, 0.07, 0.60, 0.69];
/// The header's share of the launcher as it opens, before its rows are known.
const HEADER_RATIO: f64 = 0.104;
/// The rows the header is fitted to once they are: the axolotl (3.6em) and
/// its question (1.45em) with the gap between come to about five rows of the
/// pane's text, plus one of air above and below.
const HEADER_ROWS: u16 = 7;
/// The header pane's label: one `axel_layers` knows, so `axel` again closes
/// the launcher with its header on top.
const HEADER_LABEL: &str = "axel";
/// Share of that layer the prompt keeps; the recent threads get the rest.
const PROMPT_RATIO: f64 = 0.15;
/// The prompt's share while it shows the full launch form.
const PROMPT_RATIO_EXPANDED: f64 = 0.88;
/// Where an agent pane grows to after launch, and the standalone dashboard size.
const DASHBOARD_BOUNDS: [f64; 4] = [0.10, 0.08, 0.80, 0.84];
/// A thread docked into the window: what's already there keeps this share of
/// the width, and the conversation gets this share of the dock's height (the
/// composer below it fits itself to its text).
const DOCK_KEEP: f64 = 0.4;
const DOCK_STREAM: f64 = 0.85;
/// The pane the launcher was opened from, handed to the floating panes.
pub(super) const ORIGIN_BLOCK_ENV: &str = "AXEL_ORIGIN_BLOCK";
/// Programs that sit at a prompt when nothing runs in them.
const SHELLS: &[&str] = &["zsh", "bash", "fish", "sh", "dash", "ksh", "tcsh", "csh", "nu", "elvish", "xonsh"];
/// The composer pane's label; a split with it below is a docked thread.
const COMPOSE_LABEL: &str = "compose";
/// The prompt pane's label, which Rex shows as its title.
pub const PROMPT_LABEL: &str = "why not today?";
/// The usage HUD older versions opened beside the launcher; still closed by the toggle.
const USAGE_LABEL: &str = "usage";
pub const THREADS_LABEL: &str = "threads";
/// The reference layout gives usage 27% of the bottom dock.
const DOCK_USAGE_SHARE: f64 = 0.27;
/// A narrow dock still needs room for the compact usage labels and figures.
const DOCK_USAGE_COLS_MIN: u16 = 24;
/// …and only when the composer keeps at least this many.
const DOCK_COMPOSE_MIN_COLS: u16 = 50;
/// The usage pane's label. Not one of the launcher's: `axel` leaves it open.
const TOKENS_LABEL: &str = "tokens";
/// The usage pane's size in cells: room for each agent's last hour, day,
/// all time and cost, and a few agents.
const TOKENS_CELLS: (f64, f64) = (48.0, 9.0);
/// Its bounds when our pane's size is unknown.
const TOKENS_FALLBACK: [f64; 4] = [0.66, 0.02, 0.32, 0.24];
/// The token inspector's label. Not one of the launcher's either.
const INSPECT_LABEL: &str = "inspector";
/// The token inspector: most of the window, centred, so the list, the
/// inspector and the sidebar all have room.
const INSPECT_BOUNDS: [f64; 4] = [0.05, 0.05, 0.90, 0.90];

/// Harness names the new-agent form cycles through: the builtins installed on
/// this machine, in order (all of them when none is, so the form still offers some).
pub fn harnesses() -> Vec<String> {
    let all = axel_store::Harness::BUILTIN;
    let installed: Vec<String> = all.iter().filter(|h| super::launch::which(h.program()).is_some()).map(|h| h.to_string()).collect();
    if installed.is_empty() { all.iter().map(|h| h.to_string()).collect() } else { installed }
}

/// `axel` with no arguments.
///
/// Inside Rex: create a floating layer running `axel ui`, then exit; the pane
/// carries on. Outside Rex: run the TUI right here.
pub fn open_launcher() -> Result<()> {
    let Some(env) = axel_rex::detect() else {
        return run_inline(None, None);
    };
    let rex = axel_rex::Rex::new(env);

    // Toggle: if Axel's panes are already open in this window, close them.
    let open = axel_layers(&rex)?;
    if !open.is_empty() {
        for layer in open {
            rex.close_layer(&layer).ok();
        }
        return Ok(());
    }

    // The palette runs the axel you last started: after an upgrade, point it
    // here. Best effort; Rex reads the file again when it next starts.
    if let Err(error) = ensure_rex_module(true) {
        eprintln!("axel: {error:#}");
    }
    let exe = axel_acp::self_exe().context(t!("locating the axel binary"))?;
    let exe = exe.to_string_lossy().into_owned();
    let cwd = std::env::current_dir().ok();
    // A window still called "Window 7ca9480b" takes the project's name.
    if let Some(name) = cwd.as_deref().and_then(project_label)
        && let Ok(Some(window)) = window_of_block(&rex, &rex.env().block)
        && let Some(label) = window_label(&rex, &window)
        && launcher_may_name_window(&window, &label, super::window_owner::owner(&super::window_owner::dir(), &window).is_some())
    {
        name_window(&rex, &window, &name, &|_| false);
    }
    let mut env: Vec<(String, String)> = passthrough_env();
    // The pane `axel` was typed in: a thread docked from the launcher takes its place.
    env.push((ORIGIN_BLOCK_ENV.into(), rex.env().block.clone()));

    // 1. The header: the axolotl and "Why not today?", on top.
    let header_cmd = vec![exe.clone(), "web".into(), "header".into()];
    let layer = rex
        .new_floating_terminal_with_focus(HEADER_LABEL, PROMPT_BOUNDS, &header_cmd, cwd.as_deref(), &env, false)
        .context(t!("opening the prompt pane in Rex"))?;
    let header = layer.block_ids.first().context(t!("opening the prompt pane in Rex"))?;
    // 2. `prompt`: what are we building. Focused, under the header.
    let prompt_cmd = vec![exe.clone(), "ui".into(), "--screen".into(), "launch".into()];
    let prompt = rex
        .split_below(header, PROMPT_LABEL, &prompt_cmd, HEADER_RATIO, cwd.as_deref(), &env, true)
        .context(t!("opening the prompt pane in Rex"))?;
    // 3. `threads`: recent threads, split in under the prompt, unfocused.
    let threads_cmd = vec![exe, "ui".into(), "--screen".into(), "threads".into()];
    let threads = rex.split_below(&prompt, THREADS_LABEL, &threads_cmd, PROMPT_RATIO, cwd.as_deref(), &env, false);
    match threads {
        Ok(threads) => fit_header(&rex, header, &prompt, &threads),
        Err(e) => eprintln!("axel: {}", t!("could not open the threads pane: {error}", error = e)),
    }
    Ok(())
}

/// Size the header to [`HEADER_ROWS`] whatever the window's height: a share
/// of the launcher gives a tall window a header of mostly empty rows.  Best
/// effort: a size Rex won't report or a resize it refuses leaves the share.
fn fit_header(rex: &axel_rex::Rex, header: &str, prompt: &str, threads: &str) {
    let sizes = [header, prompt, threads].map(|block| rex.terminal_size(block).ok().map(|s| f64::from(s.rows)));
    let [Some(header_rows), Some(prompt_rows), Some(thread_rows)] = sizes else { return };
    let total = header_rows + prompt_rows + thread_rows;
    if total <= f64::from(HEADER_ROWS) * 2.0 {
        return;
    }
    // Half a row past the goal, so Rex's rounding lands on it.
    let ratio = ((f64::from(HEADER_ROWS) + 0.5) / total).clamp(0.02, HEADER_RATIO * 2.0);
    // A pane Rex won't resize keeps its share; the launcher works either way.
    let _ = rex.api_call(
        "session.resize_pane",
        serde_json::json!({ "direction": "vertical", "before_block_id": header, "after_block_id": prompt, "ratio": ratio }),
    );
}

/// The split ratio that gives the prompt pane `want` rows, from both panes'
/// current rows (Rex sizes splits by ratio); the one-line default when the
/// sizes can't be read.  Half a row past `want`, so rounding lands on it.
fn prompt_ratio(rex: &axel_rex::Rex, prompt: &str, threads: &str, want: u16) -> f64 {
    let (Ok(p), Ok(t)) = (rex.terminal_size(prompt), rex.terminal_size(threads)) else { return PROMPT_RATIO };
    let total = f64::from(p.rows) + f64::from(t.rows);
    if total < 4.0 {
        return PROMPT_RATIO;
    }
    // Never smaller than the one-line size it opens at: growing only, so
    // typing the first line doesn't move it.
    ((f64::from(want) + 0.5) / total).clamp(PROMPT_RATIO, PROMPT_RATIO_EXPANDED)
}

/// `axel usage --pane`: the tokens pane in the top-right corner of this Rex window,
/// or, when it's open, closed. Outside Rex, the same screen right here.
pub fn toggle_usage() -> Result<()> {
    let Some(env) = axel_rex::detect() else {
        return run_inline(Some(ScreenArg::Usage), None);
    };
    let rex = axel_rex::Rex::new(env);
    let open = floating_layers(&rex, &[TOKENS_LABEL])?;
    if !open.is_empty() {
        for layer in open {
            rex.close_layer(&layer).ok();
        }
        return Ok(());
    }
    let bounds = rex
        .terminal_size(&rex.env().block)
        .ok()
        .filter(|s| s.columns > 0 && s.rows > 0)
        .map_or(TOKENS_FALLBACK, |s| corner_bounds(s.columns, s.rows));
    let exe = axel_acp::self_exe().context(t!("locating the axel binary"))?.to_string_lossy().into_owned();
    let cmd = vec![exe, "ui".into(), "--screen".into(), "usage".into()];
    let cwd = std::env::current_dir().ok();
    rex.new_floating_terminal_with_focus(TOKENS_LABEL, bounds, &cmd, cwd.as_deref(), &passthrough_env(), false)
        .context(t!("opening the usage pane in Rex"))?;
    Ok(())
}

/// `axel usage`: the usage dashboard in a large floating pane over
/// this Rex window (Ladybird draws it there, and on Rex's iPhone app), or,
/// when it's open, closed.  Outside Rex, in the browser.
pub fn toggle_usage_web() -> Result<()> {
    let Some(env) = axel_rex::detect() else {
        return super::web::usage_browser();
    };
    let rex = axel_rex::Rex::new(env);
    let open = floating_layers(&rex, &[USAGE_WEB_LABEL])?;
    if !open.is_empty() {
        for layer in open {
            rex.close_layer(&layer).ok();
        }
        return Ok(());
    }
    let exe = std::env::current_exe().context(t!("locating the axel binary"))?.to_string_lossy().into_owned();
    let cmd = vec![exe, "web".into(), "usage".into()];
    let cwd = std::env::current_dir().ok();
    rex.new_floating_terminal_with_focus(USAGE_WEB_LABEL, INSPECT_BOUNDS, &cmd, cwd.as_deref(), &passthrough_env(), true)
        .context(t!("opening the usage dashboard in Rex"))?;
    Ok(())
}

/// The terminal usage screen, here: where the dashboard can't be drawn.
pub(super) fn run_usage_inline() -> Result<()> {
    run_inline(Some(ScreenArg::Usage), None)
}

/// The usage dashboard's floating pane.
const USAGE_WEB_LABEL: &str = "usage dashboard";

/// `axel inspect`: the token inspector in a large floating pane over this
/// Rex window, or, when it's open, closed. Outside Rex, the same screen
/// right here. It starts on `thread`, else `$AXEL_THREAD`, else every thread.
pub fn toggle_inspect(thread: Option<String>) -> Result<()> {
    let thread = thread.or_else(|| std::env::var("AXEL_THREAD").ok()).filter(|t| !t.trim().is_empty());
    let Some(env) = axel_rex::detect() else {
        return run_inline(Some(ScreenArg::Inspect), thread);
    };
    let rex = axel_rex::Rex::new(env);
    let open = floating_layers(&rex, &[INSPECT_LABEL])?;
    if !open.is_empty() {
        for layer in open {
            rex.close_layer(&layer).ok();
        }
        return Ok(());
    }
    let exe = std::env::current_exe().context(t!("locating the axel binary"))?.to_string_lossy().into_owned();
    let mut cmd = vec![exe, "ui".into(), "--screen".into(), "inspect".into()];
    if let Some(thread) = thread {
        cmd.extend(["--thread".into(), thread]);
    }
    let cwd = std::env::current_dir().ok();
    rex.new_floating_terminal_with_focus(INSPECT_LABEL, INSPECT_BOUNDS, &cmd, cwd.as_deref(), &passthrough_env(), true)
        .context(t!("opening the token inspector in Rex"))?;
    Ok(())
}

/// [`TOKENS_CELLS`] as window fractions, in the top-right corner, from a
/// pane of `columns` × `rows` (ours: the window is at least that big, so the
/// pane comes out that size or a little larger). One more row for its title bar.
fn corner_bounds(columns: u16, rows: u16) -> [f64; 4] {
    const MARGIN: f64 = 0.01;
    let w = (TOKENS_CELLS.0 / f64::from(columns)).clamp(0.18, 0.6);
    let h = ((TOKENS_CELLS.1 + 1.0) / f64::from(rows)).clamp(0.12, 0.5);
    [(1.0 - w - MARGIN).max(0.0), MARGIN * 2.0, w, h]
}

/// Floating layers in the current window whose first block is one of ours.
fn axel_layers(rex: &axel_rex::Rex) -> Result<Vec<String>> {
    floating_layers(rex, &[PROMPT_LABEL, "prompt", USAGE_LABEL, "axel"])
}

/// Floating layers in the current window whose first block has one of `labels`.
fn floating_layers(rex: &axel_rex::Rex, labels: &[&str]) -> Result<Vec<String>> {
    let view = rex.view()?;
    let active = view.get("active_window_id").and_then(|w| w.as_str()).unwrap_or("");
    let mut out = Vec::new();
    for window in view.get("windows").and_then(|w| w.as_array()).into_iter().flatten() {
        if window.get("window_id").and_then(|w| w.as_str()) != Some(active) {
            continue;
        }
        for layer in window.get("layers").and_then(|l| l.as_array()).into_iter().flatten() {
            if layer.get("kind").and_then(|k| k.as_str()) != Some("floating") {
                continue;
            }
            let label = layer.pointer("/blocks/0/label").and_then(|l| l.as_str()).unwrap_or("");
            if labels.contains(&label)
                && let Some(id) = layer.get("layer_id").and_then(|i| i.as_str()) {
                    out.push(id.to_string());
                }
        }
    }
    Ok(out)
}

/// `axel ui`: run the TUI in this terminal. On a launch request, perform it and,
/// when running inside a Rex floating layer, close that layer last.
pub fn run_inline(screen: Option<ScreenArg>, thread: Option<String>) -> Result<()> {
    let ctx = Ctx::open()?;
    // The owner key is created on first use; have it before the TUI signs anything.
    ctx.owner()?;
    // Reconciling only freshens session states; the TUI still opens on stale ones.
    super::reconcile::run(&ctx).ok();
    // Remote hosts still working for us (e.g. after a reboot) resume syncing.
    super::host::resume_followers(&ctx);
    // Threads show in Rex Rune's Activity while this Rex runs (issue #21).
    if let Some(rex) = &ctx.rex {
        super::rex_activity::ensure_running(rex.env().server.as_deref());
    }

    let initial = resolve_initial(&ctx, screen, thread.clone())?;
    if matches!(initial, Screen::Usage(_)) {
        super::usage::start_reconciliation();
        // A thread's tokens pane comes back with the rest of its window; the
        // floating corner pane (`axel usage --pane`, no thread) is summoned, not kept.
        if let Some(t) = &thread {
            super::resume::come_back_as(&["ui", "--screen", "usage", "--thread", t], std::env::current_dir().ok().as_deref());
        }
    }

    let cwd = std::env::current_dir().context(t!("reading the current directory"))?;
    let send = |session_id: &str, cmd: SendCommand| -> Result<SendReply> { send_to_session(&ctx, session_id, cmd) };
    let summon = |thread_id: &str, agent: &str, text: &str, files: &[std::path::PathBuf], skills| -> Result<String> { summon(&ctx, thread_id, agent, text, files, skills) };
    let runtime_label = |h: &axel_store::Harness| launch::runtime_label(h);
    // From the floating launcher, a thread docks into the window under it:
    // the conversation above, the composer below, and the launcher closes.
    // Elsewhere it opens as its own tab.
    let open_thread = |tid: &str| -> Result<()> {
        let rex = ctx.rex.as_ref().context(t!("not inside Rex"))?;
        let block = &rex.env().block;
        if let Some((window, Some(_))) = locate_block(rex, block)? {
            return dock_thread(&ctx, rex, tid, Some(&window));
        }
        open_split_tab(&ctx, tid, Some(block)).map(drop)
    };
    let open_thread_ref: Option<&axel_tui::OpenThreadFn> = if ctx.rex.is_some() { Some(&open_thread) } else { None };
    // The prompt and the recent threads under it hand focus to each other.
    let peer = prompt_peer(&ctx);
    let focus_peer = || {
        if let (Some(rex), Some(peer)) = (&ctx.rex, &peer) {
            // Focus is a convenience: when Rex refuses, the user clicks.
            let _ = rex.api_call("session.focus_block", serde_json::json!({ "block_id": peer.other }));
        }
    };
    let fit_prompt = |size: axel_tui::PromptSize| {
        if let (Some(rex), Some(Peer { me, other: threads, i_am_prompt: true })) = (&ctx.rex, &peer) {
            let ratio = match size {
                axel_tui::PromptSize::Form => PROMPT_RATIO_EXPANDED,
                axel_tui::PromptSize::Rows(want) => prompt_ratio(rex, me, threads, want),
            };
            // A pane Rex won't resize keeps its size; the prompt still works in it.
            let _ = rex.api_call(
                "session.resize_pane",
                serde_json::json!({ "direction": "vertical", "before_block_id": me, "after_block_id": threads, "ratio": ratio }),
            );
        }
    };
    let manage_thread = |tid: &str, op: axel_tui::ThreadOp| -> Result<()> { super::thread::set_state(&ctx, tid, op) };
    let focus_peer_ref: Option<&dyn Fn()> = if peer.is_some() { Some(&focus_peer) } else { None };
    let is_prompt = peer.as_ref().is_some_and(|p| p.i_am_prompt);
    let fit_prompt_ref: Option<&dyn Fn(axel_tui::PromptSize)> = if is_prompt { Some(&fit_prompt) } else { None };
    let start_swarm = |thread: &str, command: &str| super::swarm::from_composer(&ctx, thread, command);
    let open_directory = |thread: &str| super::directory::open(&ctx, thread);
    // From the usage pane, `i` opens the inspector as its own large pane.
    let open_inspector = || toggle_inspect(None);
    let open_inspector_ref: Option<&dyn Fn() -> Result<()>> = if ctx.rex.is_some() { Some(&open_inspector) } else { None };
    let deps = Deps {
        store: &ctx.store,
        keystore: &ctx.keystore,
        cwd,
        harnesses: harnesses(),
        send: &send,
        summon: &summon,
        runtime_label: &runtime_label,
        open_thread: open_thread_ref,
        focus_peer: focus_peer_ref,
        fit_prompt: fit_prompt_ref,
        manage_thread: Some(&manage_thread),
        open_controls: None,
        start_swarm: Some(&start_swarm), open_terminal: None, open_directory: Some(&open_directory), open_inspector: open_inspector_ref,
    };
    let outcome = axel_tui::run(deps, initial)?;
    finish(&ctx, outcome, peer.as_ref())
}

/// The screen `axel ui` opens on; a thread's pane is labelled with it.
fn resolve_initial(ctx: &Ctx, screen: Option<ScreenArg>, thread: Option<String>) -> Result<Screen> {
    match (screen, thread) {
        (Some(ScreenArg::Thread), Some(id)) => {
            let id = resolve_thread_id(ctx, &id)?;
            if let Some(rex) = &ctx.rex {
                let block = rex.env().block.clone();
                label_block_with_thread(ctx, rex, &block, &id);
            }
            Ok(Screen::Thread(id))
        }
        (Some(ScreenArg::Thread), None) => anyhow::bail!("{}", t!("--screen thread needs --thread ID")),
        (Some(ScreenArg::Usage), Some(id)) => Ok(Screen::Usage(Some(resolve_thread_id(ctx, &id)?))),
        (Some(ScreenArg::Inspect), thread) => {
            let thread = thread.or_else(|| std::env::var("AXEL_THREAD").ok()).filter(|t| !t.trim().is_empty());
            Ok(Screen::Inspect(thread.map(|id| resolve_thread_id(ctx, &id)).transpose()?))
        }
        (other, _) => initial_screen(other),
    }
}

/// The launcher's other pane: the threads pane for the prompt, the prompt
/// for the threads pane.
struct Peer {
    me: String,
    other: String,
    /// This pane is the prompt (and `other` the threads under it).
    i_am_prompt: bool,
}

fn prompt_peer(ctx: &Ctx) -> Option<Peer> {
    let rex = ctx.rex.as_ref()?;
    let me = rex.env().block.clone();
    let label = match block_label(rex, &me).as_deref() {
        Some(PROMPT_LABEL) => THREADS_LABEL,
        Some(THREADS_LABEL) => PROMPT_LABEL,
        _ => return None,
    };
    let other = sibling_block(rex, &me, label)?;
    Some(Peer { me, other, i_am_prompt: label == THREADS_LABEL })
}

/// Act on how the TUI ended.
fn finish(ctx: &Ctx, outcome: Outcome, peer: Option<&Peer>) -> Result<()> {
    match outcome {
        Outcome::Quit => {
            close_own_layer(ctx);
            Ok(())
        }
        Outcome::FocusSession(session_id) => {
            if let (Some(rex), Some(session)) = (&ctx.rex, ctx.store.get_session(&session_id)?)
                && let Some(w) = session.rex_window_id.as_deref()
            {
                // A window closed meanwhile can't be focused; the launcher closes regardless.
                rex.focus_window(w).ok();
            }
            close_own_layer(ctx);
            Ok(())
        }
        Outcome::OpenLog(session_id) => {
            if let (Some(rex), Some(session)) = (&ctx.rex, ctx.store.get_session(&session_id)?)
                && let Some(w) = session.rex_window_id.as_deref()
            {
                // As above: a window closed meanwhile simply isn't focused.
                rex.focus_window(w).ok();
            } else {
                eprintln!("axel: {}", t!("log at {path}", path = super::session::log_path(&session_id).display()));
            }
            Ok(())
        }
        Outcome::Launch(req) => {
            // A launch turns the prompt into the agent or thread pane: the threads pane goes.
            if let (Some(rex), Some(Peer { other: threads, i_am_prompt: true, .. })) = (&ctx.rex, peer) {
                // Left open, it is only clutter the user closes by hand.
                let _ = rex.api_call("block.close", serde_json::json!({ "block_id": threads }));
            }
            launch_from_launcher(ctx, req)
        }
    }
}

/// Launch what the launcher asked for, turning this pane into its view.
fn launch_from_launcher(ctx: &Ctx, req: axel_tui::LaunchRequest) -> Result<()> {
    // An agent that runs on a host: the thread is recorded here, the
    // agent starts there, and this pane becomes the thread view.
    if let super::host::Placement::Host(h) = super::host::placement(ctx, &req.agent_pubkey, None)? {
        let agent = ctx.store.agent_by_pubkey(&req.agent_pubkey)?.context(t!("the agent vanished"))?;
        let worktree = (req.workspace == axel_store::WorkspaceKind::Worktree).then(|| req.branch.as_deref().unwrap_or(""));
        let (thread_id, _) = super::host::new_thread_remote(ctx, &h.label, &req.title, &req.projects, &agent.name, &req.attachments, worktree)?;
        return open_thread_here(ctx, &thread_id);
    }
    // Inside Rex the launcher pane becomes the agent pane (pane runtime)
    // or the thread view (managed runtime).
    let opts = launch::LaunchOptions { mode_cap: None, target: launch::Target::Here, ..Default::default() };
    match launch::launch(ctx, req, opts)? {
        launch::Launched::Managed { thread_id, host_spec: Some(spec), .. } => {
            // Outside Rex: this terminal becomes the host; the view is `axel thread open`.
            eprintln!("axel: {}", t!("hosting the managed session; open the thread with `axel thread open {thread}`", thread = thread_id));
            launch::exec_inline(spec)
        }
        launch::Launched::Managed { thread_id, .. } => open_thread_here(ctx, &thread_id),
        launch::Launched::RexWindow { window_id, .. } => {
            eprintln!("axel: {}", t!("launched in Rex window {window}", window = window_id));
            close_own_layer(ctx);
            Ok(())
        }
        launch::Launched::Inline { spec, label, thread_id, .. } => {
            if let Some(rex) = &ctx.rex {
                let block = rex.env().block.clone();
                // Growing and labelling the pane are cosmetic; the agent starts either way.
                if let Ok(Some(layer)) = layer_of_block(rex, &block) {
                    rex.resize_layer(&layer, DASHBOARD_BOUNDS).ok();
                }
                rex.set_block_label(&block, &label).ok();
                name_window_after_thread(ctx, rex, &thread_id, &[]);
            }
            launch::exec_inline(spec)
        }
    }
}

/// After a launch, `thread_id`'s view: from the floating launcher, docked into
/// the window under it; in a plain pane, the stream here with the composer
/// split in below; outside Rex, the thread screen.
fn open_thread_here(ctx: &Ctx, thread_id: &str) -> Result<()> {
    if let Some(rex) = &ctx.rex {
        let block = rex.env().block.clone();
        if let Ok(Some(_)) = layer_of_block(rex, &block) {
            return dock_thread(ctx, rex, thread_id, None);
        }
        label_block_with_thread(ctx, rex, &block, thread_id);
        name_window_after_thread(ctx, rex, thread_id, &[]);
        return split_here(rex, thread_id, Display::chosen());
    }
    let exe = axel_acp::self_exe()?;
    let spec = axel_config::launch::LaunchSpec {
        program: exe.to_string_lossy().into_owned(),
        args: vec!["ui".into(), "--screen".into(), "thread".into(), "--thread".into(), thread_id.to_string()],
        env: vec![],
    };
    launch::exec_inline(spec)
}

/// Explicit screen, else: inbox when something needs you, dashboard when there
/// are threads, launcher on a fresh install.
fn initial_screen(screen: Option<ScreenArg>) -> Result<Screen> {
    Ok(match screen {
        Some(ScreenArg::Launch) => Screen::Launcher,
        Some(ScreenArg::Inbox) => Screen::Inbox,
        Some(ScreenArg::Dashboard) => Screen::Dashboard,
        Some(ScreenArg::Thread) => Screen::Dashboard,
        Some(ScreenArg::Threads) => Screen::Threads,
        Some(ScreenArg::Usage) => Screen::Usage(None),
        Some(ScreenArg::Inspect) => Screen::Inspect(None),
        None => {
            let ctx = Ctx::open()?;
            let owner_pk = ctx.owner()?.public().to_string();
            let pending = ctx.store.pending_requests()?.len();
            let unread = ctx.store.unread_count(&owner_pk)?;
            let has_threads = !ctx.store.list_threads(axel_store::ThreadFilter { limit: Some(1), ..Default::default() })?.is_empty();
            if pending > 0 || unread > 0 { Screen::Inbox } else if has_threads { Screen::Dashboard } else { Screen::Launcher }
        }
    })
}

/// If this process runs in a Rex floating layer, close that layer (which ends us).
pub(crate) fn close_own_layer(ctx: &Ctx) {
    let Some(rex) = &ctx.rex else { return };
    let block = rex.env().block.clone();
    match layer_of_block(rex, &block) {
        Ok(Some(layer_id)) => {
            if let Err(e) = rex.close_layer(&layer_id) {
                eprintln!("axel: {}", t!("could not close the floating layer: {error}", error = e));
            }
        }
        Ok(None) => {}
        Err(e) => eprintln!("axel: {}", t!("could not inspect the session: {error}", error = e)),
    }
}

/// A block's label, from `session.view`.
fn block_label(rex: &axel_rex::Rex, block_id: &str) -> Option<String> {
    let view = rex.view().ok()?;
    blocks_in_view(&view).into_iter().find_map(|(_, b)| {
        (b.get("block_id").and_then(|i| i.as_str()) == Some(block_id)).then(|| b.get("label").and_then(|l| l.as_str()).map(String::from)).flatten()
    })
}

/// The block labelled `label` in the same layer as `block_id`.
fn sibling_block(rex: &axel_rex::Rex, block_id: &str, label: &str) -> Option<String> {
    let view = rex.view().ok()?;
    let blocks = blocks_in_view(&view);
    let (layer, _) = blocks.iter().find(|(_, b)| b.get("block_id").and_then(|i| i.as_str()) == Some(block_id))?;
    blocks.iter().find_map(|(l, b)| {
        let id = b.get("block_id")?.as_str()?;
        (l == layer && id != block_id && b.get("label").and_then(|x| x.as_str()) == Some(label)).then(|| id.to_string())
    })
}

/// Every block in the session view with its layer id.
fn blocks_in_view(view: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
    let mut out = Vec::new();
    for window in view.get("windows").and_then(|w| w.as_array()).into_iter().flatten() {
        for layer in window.get("layers").and_then(|l| l.as_array()).into_iter().flatten() {
            let id = layer.get("layer_id").and_then(|i| i.as_str()).unwrap_or("").to_string();
            for b in layer.get("blocks").and_then(|b| b.as_array()).into_iter().flatten() {
                out.push((id.clone(), b.clone()));
            }
        }
    }
    out
}

/// Find the floating layer that contains `block_id`, from `session.view`.
pub fn layer_of_block(rex: &axel_rex::Rex, block_id: &str) -> Result<Option<String>> {
    Ok(locate_block(rex, block_id)?.and_then(|(_, layer)| layer))
}

/// The window that contains `block_id`.
pub fn window_of_block(rex: &axel_rex::Rex, block_id: &str) -> Result<Option<String>> {
    Ok(locate_block(rex, block_id)?.map(|(w, _)| w))
}

/// Where this composer is: its tab, and the conversation pane it serves
/// when that is open in the same tab (the pane whose OSC 7501 records Rex
/// Rune lists). Read from the layout each time, so a closed or moved pane
/// isn't named.
pub(super) fn composer_whereabouts(rex: &axel_rex::Rex) -> (Option<String>, Option<String>) {
    let Ok(view) = rex.view() else { return (None, None) };
    let window = window_in_view(&view, &rex.env().block);
    let stream = window.as_ref().and_then(|w| stream_block(rex).filter(|s| window_in_view(&view, s).as_ref() == Some(w)));
    (window, stream)
}

/// The window of `block_id` in a `session.view`.
fn window_in_view(view: &serde_json::Value, block_id: &str) -> Option<String> {
    view.get("windows")?.as_array()?.iter().find_map(|window| {
        let layers = window.get("layers")?.as_array()?;
        let blocks = layers.iter().filter_map(|l| l.get("blocks")?.as_array()).flatten();
        blocks
            .into_iter()
            .any(|b| b.get("block_id").and_then(|i| i.as_str()) == Some(block_id))
            .then(|| window.get("window_id").and_then(|i| i.as_str()).map(String::from))
            .flatten()
    })
}

/// (window_id, floating layer_id if any) for a block.
fn locate_block(rex: &axel_rex::Rex, block_id: &str) -> Result<Option<(String, Option<String>)>> {
    let view = rex.view()?;
    let windows = view.get("windows").and_then(|w| w.as_array()).cloned().unwrap_or_default();
    for window in windows {
        let window_id = window.get("window_id").and_then(|i| i.as_str()).unwrap_or("").to_string();
        let layers = window.get("layers").and_then(|l| l.as_array()).cloned().unwrap_or_default();
        for layer in layers {
            let floating = layer.get("kind").and_then(|k| k.as_str()) == Some("floating");
            let blocks = layer.get("blocks").and_then(|b| b.as_array()).cloned().unwrap_or_default();
            if blocks.iter().any(|b| b.get("block_id").and_then(|i| i.as_str()) == Some(block_id)) {
                let layer_id = floating.then(|| layer.get("layer_id").and_then(|i| i.as_str()).map(String::from)).flatten();
                return Ok(Some((window_id, layer_id)));
            }
        }
    }
    Ok(None)
}

/// `axel thread split`: a Rex window with the stream above and the composer
/// below; the composer gets focus.  Outside Rex, fall back to the full view.
pub fn open_split(thread_id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    if ctx.rex.is_none() {
        drop(ctx);
        return run_inline(Some(ScreenArg::Thread), Some(thread_id.to_string()));
    }
    open_split_tab(&ctx, thread_id, None).map(drop)
}

/// Open `thread_id` in a new tab of `rex`'s session, which need not be the
/// one this process runs in (an Activity click names its own); the tab's
/// window id.
pub fn open_split_window_in(rex: &axel_rex::Rex, thread_id: &str) -> Result<String> {
    let store = axel_store::Store::open_default().context(t!("opening ~/.axel/axel.db"))?;
    open_split_tab_in(&store, rex, thread_id, None)
}

/// Whether `rex`'s session has `window_id` open.
pub fn has_window(rex: &axel_rex::Rex, window_id: &str) -> Result<bool> {
    let view = rex.view()?;
    Ok(view.get("windows").and_then(|w| w.as_array()).into_iter().flatten().any(|w| w.get("window_id").and_then(|i| i.as_str()) == Some(window_id)))
}

/// Bring `window_id` to the front with its composer focused; false when this
/// session has no such window.
pub fn focus_thread_window(rex: &axel_rex::Rex, window_id: &str) -> Result<bool> {
    let view = rex.view()?;
    let Some(window) = view.get("windows").and_then(|w| w.as_array()).into_iter().flatten().find(|w| w.get("window_id").and_then(|i| i.as_str()) == Some(window_id)) else {
        return Ok(false);
    };
    rex.focus_window(window_id)?;
    let blocks = window.get("layers").and_then(|l| l.as_array()).into_iter().flatten().filter_map(|l| l.get("blocks")?.as_array()).flatten();
    let compose = blocks.filter(|b| b.get("label").and_then(|l| l.as_str()) == Some(COMPOSE_LABEL)).find_map(|b| b.get("block_id")?.as_str());
    if let Some(block) = compose {
        rex.api_call("session.focus_block", serde_json::json!({ "block_id": block }))?;
    }
    Ok(true)
}

/// `axel thread open` inside Rex: this pane becomes the conversation, with
/// the composer and the activity pane split in below (web panes when they
/// are on, RFD 0007); outside Rex, the full in-TUI view.
pub fn open_here(thread_id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let Some(rex) = ctx.rex.as_ref() else {
        drop(ctx);
        return run_inline(Some(ScreenArg::Thread), Some(thread_id.to_string()));
    };
    let block = rex.env().block.clone();
    label_block_with_thread(&ctx, rex, &block, thread_id);
    split_here(rex, thread_id, Display::chosen())
}

/// The commands of a thread view's three panes in `display`.
fn thread_panes(display: Display, thread_id: &str, return_dashboard: Option<&str>) -> ThreadPaneCommands {
    let panes = display.panes();
    let mut compose = panes.command(thread_id, Pane::Composer);
    if let Some(target) = return_dashboard
        && display == Display::Terminal
    {
        compose.extend(["--return-dashboard".into(), target.into()]);
    }
    ThreadPaneCommands {
        stream: panes.command(thread_id, Pane::Conversation),
        compose,
        usage: panes.command(thread_id, Pane::Activity),
    }
}

struct ThreadPaneCommands {
    stream: Vec<String>,
    compose: Vec<String>,
    usage: Vec<String>,
}

/// Split this pane: the composer below (told which block streams), then
/// stream the conversation here until the composer closes this pane.
fn split_here(rex: &axel_rex::Rex, thread_id: &str, display: Display) -> Result<()> {
    let me = rex.env().block.clone();
    let panes = thread_panes(display, thread_id, None);
    let mut env = passthrough_env();
    env.push(("AXEL_STREAM_BLOCK".into(), me.clone()));
    let size = rex.terminal_size(&me).ok();
    let width = size.as_ref().map(|s| s.columns);
    let ids = rex.split_below_beside(&me, COMPOSE_LABEL, &panes.compose, usage_beside(&panes.usage, width).as_ref(), DOCK_STREAM, None, &env, true)?;
    if let Some(compose) = ids.first() {
        settle_thread_row(rex, &me, compose, ids.get(1).map(String::as_str), size.map(|s| s.rows), width, display.panes().composer_rows());
    }
    // This pane is the conversation.
    display.panes().run(thread_id, Pane::Conversation)
}

fn stream_with_input(ctx: &Ctx, thread_id: &str) -> Result<()> {
    let owner_pk = ctx.owner()?.public().to_string();
    let redirect = |input: axel_tui::StreamInput| -> Result<()> {
        let rex = ctx.rex.as_ref().context(t!("not inside Rex"))?;
        let text = match input {
            axel_tui::StreamInput::Text(text) => text,
            axel_tui::StreamInput::Controls => {
                open_controls(rex, thread_id);
                return Ok(());
            }
            axel_tui::StreamInput::Directory => {
                if let Err(error) = super::directory::open(ctx, thread_id) {
                    eprintln!("axel: {error:#}");
                }
                return Ok(());
            }
            axel_tui::StreamInput::Terminal => {
                // A failure here mustn't end the stream.
                if let Err(e) = open_thread_terminal(ctx, thread_id) {
                    eprintln!("axel: {e:#}");
                }
                return Ok(());
            }
        };
        // A changing layout can take the composer away while input is in flight.
        // Failing to forward a key should not close the conversation pane.
        if let Err(error) = forward_to_composer(rex, &text) {
            eprintln!("axel: {error:#}");
        }
        Ok(())
    };
    let redirect: Option<&axel_tui::RedirectInputFn<'_>> = ctx.rex.as_ref().map(|_| &redirect as _);
    axel_tui::run_stream(&ctx.store, &owner_pk, thread_id, redirect)
}

fn forward_to_composer(rex: &axel_rex::Rex, text: &str) -> Result<()> {
    let view = rex.view()?;
    let composer = composer_below(&view, &rex.env().block).context(t!("no composer below this message pane"))?;
    // Paste into the owner's composer so a digit can't answer a pending approval.
    rex.api_call("block.event", serde_json::json!({
        "block_id": composer, "event": { "type": "paste", "payload": { "text": text } }
    }))?;
    rex.api_call("session.focus_block", serde_json::json!({ "block_id": composer }))?;
    Ok(())
}

/// Resolve the composer in the stream's own layer, whether tiled or floating.
fn composer_below(view: &serde_json::Value, stream: &str) -> Option<String> {
    let layer = view.get("windows")?.as_array()?.iter()
        .filter_map(|window| window.get("layers")?.as_array())
        .flatten()
        .find(|layer| layer.get("blocks").and_then(|b| b.as_array()).is_some_and(|blocks| {
            blocks.iter().any(|b| b.get("block_id").and_then(|id| id.as_str()) == Some(stream))
        }))?;
    let layout = layer.get("layout")?;
    let blocks = layer.get("blocks")?.as_array()?;
    blocks.iter().find_map(|block| {
        let id = block.get("block_id")?.as_str()?;
        (block.get("label")?.as_str()? == COMPOSE_LABEL && block_above_in(layout, id).as_deref() == Some(stream)).then(|| id.to_string())
    })
}

/// Dock `thread_id` into the window this floating launcher sits over, the
/// conversation above and the composer below.  It goes where the shell `axel`
/// was typed in is, so nothing else moves: that shell is taken out of the
/// window, still running, and comes back when the composer closes.  When the
/// shell is busy (or unknown), the thread docks as a column on the right.
/// Then Axel's floating panes close, this one last (which ends this process).
fn dock_thread(ctx: &Ctx, rex: &axel_rex::Rex, thread_id: &str, return_dashboard: Option<&str>) -> Result<()> {
    let me = rex.env().block.clone();
    let thread = ctx.store.get_thread(thread_id)?.with_context(|| t!("no thread {id}", id = thread_id))?;
    let display = Display::chosen();
    let ThreadPaneCommands { stream, compose, usage } = thread_panes(display, &thread.id, return_dashboard);
    let title = axel_tui::util::ellipsize(&thread.title, 48);
    let cwd = std::env::current_dir().ok();
    let mut env = passthrough_env();
    let ids = if let Some(origin) = reusable_origin(rex, &me) {
        env.push((ORIGIN_BLOCK_ENV.into(), origin.clone()));
        // The shell leaves once the thread is in: the column takes its width.
        let size = rex.terminal_size(&origin).ok();
        let width = size.as_ref().map(|s| s.columns);
        let ids = rex.split_right_stacked(&origin, (&title, &stream), (COMPOSE_LABEL, &compose), usage_beside(&usage, width).as_ref(), 0.5, DOCK_STREAM, cwd.as_deref(), &env, true)?;
        let _ = rex.api_call("session.detach_block", serde_json::json!({ "block_id": origin }));
        settle_thread_row(rex, &ids[0], &ids[1], ids.get(2).map(String::as_str), size.map(|s| s.rows), width, display.panes().composer_rows());
        ids
    } else if let Some(anchor) = rex.view().ok().and_then(|v| tiled_root(&v, &me)) {
        let width = window_columns(rex, &me).map(|w| (f64::from(w) * (1.0 - DOCK_KEEP)) as u16);
        let ids = rex.split_right_stacked(&anchor, (&title, &stream), (COMPOSE_LABEL, &compose), usage_beside(&usage, width).as_ref(), DOCK_KEEP, DOCK_STREAM, cwd.as_deref(), &env, true)?;
        settle_thread_row(rex, &ids[0], &ids[1], ids.get(2).map(String::as_str), None, width, display.panes().composer_rows());
        ids
    } else {
        // A window with nothing tiled in it: open the thread in its own tab.
        open_split_tab(ctx, thread_id, return_dashboard)?;
        close_axel_layers(ctx, rex);
        return Ok(());
    };
    let _ = rex.api_call("session.focus_block", serde_json::json!({ "block_id": ids[1] }));
    // Rex Rune uses "Shell" for a default tab. Rex reports the same label
    // if the user typed it, so the docking path treats both as eligible.
    name_window_after_thread(ctx, rex, thread_id, &["Shell"]);
    close_axel_layers(ctx, rex);
    Ok(())
}

/// Relaunch a thread's panes on the installed binary: hang up its composers
/// (each undocks: the shell comes back, its stream and tokens panes close),
/// then dock the thread again from this floating pane, into that shell when
/// it is known.  Returns what was done; `Ok(false)` when the thread has no
/// panes open here.  Docking closes Axel's floating panes, this one included.
pub(super) fn relaunch_thread_panes(ctx: &Ctx, thread_id: &str) -> Result<bool> {
    let out = std::process::Command::new("ps").args(["-eo", "pid,command"]).output().context(t!("listing processes"))?;
    let mut composers: Vec<i32> = Vec::new();
    let mut origin: Option<String> = None;
    let mut return_dashboard = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !is_composer_of(line, thread_id) {
            continue;
        }
        // Rex starts each pane through a login wrapper whose command line
        // carries the environment: that's where the origin shell is named.
        if line.contains("/usr/bin/login") {
            if let Some(o) = line.split_whitespace().find_map(|w| w.strip_prefix(&format!("{ORIGIN_BLOCK_ENV}="))) {
                origin = Some(o.to_string());
            }
            continue;
        }
        if let Some(pid) = line.split_whitespace().next().and_then(|p| p.parse::<i32>().ok()) {
            composers.push(pid);
            if let Some(target) = line.split_whitespace().skip_while(|word| *word != "--return-dashboard").nth(1) {
                return_dashboard = Some(target.to_string());
            }
        }
    }
    if composers.is_empty() {
        return Ok(false);
    }
    for pid in &composers {
        // SAFETY: SIGHUP to a pane of ours; its handler undocks and exits.
        unsafe { libc::kill(*pid, libc::SIGHUP) };
    }
    let start = std::time::Instant::now();
    // SAFETY: signal 0 only checks that the process exists.
    while composers.iter().any(|pid| unsafe { libc::kill(*pid, 0) } == 0) && start.elapsed() < std::time::Duration::from_secs(4) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let Some(rex) = &ctx.rex else { return Ok(true) };
    if let Some(o) = origin {
        // SAFETY: single-threaded here; `reusable_origin` reads it right after.
        unsafe { std::env::set_var(ORIGIN_BLOCK_ENV, o) };
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    dock_thread(ctx, rex, thread_id, return_dashboard.as_deref())?;
    Ok(true)
}

/// Whether a `ps` line is a composer of `thread_id`: the terminal one
/// (`axel thread compose`) or the web one (`axel web pane … --view composer`).
fn is_composer_of(line: &str, thread_id: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    words.windows(3).any(|w| w == ["thread", "compose", thread_id])
        || (words.windows(3).any(|w| w == ["web", "pane", thread_id]) && words.windows(2).any(|w| w == ["--view", "composer"]))
}

/// The pane `axel` was typed in, when the thread can take its place: in the
/// launcher's window, and a shell back at its prompt.
fn reusable_origin(rex: &axel_rex::Rex, me: &str) -> Option<String> {
    let origin = std::env::var(ORIGIN_BLOCK_ENV).ok().filter(|o| !o.is_empty() && o != me)?;
    let window = window_of_block(rex, me).ok().flatten()?;
    (window_of_block(rex, &origin).ok().flatten()? == window && rex.process(&origin).is_ok_and(|p| is_idle_shell(&p))).then_some(origin)
}

/// From `com.superlogical.terminal.process`: the terminal's foreground
/// program is a shell, so it's at its prompt with nothing running.
fn is_idle_shell(process: &serde_json::Value) -> bool {
    let Some(fg) = process.get("foreground") else { return false };
    let name = ["argv0", "name"].iter().find_map(|k| fg.get(*k).and_then(|v| v.as_str())).unwrap_or("");
    let name = name.trim_start_matches('-').rsplit('/').next().unwrap_or("");
    SHELLS.contains(&name)
}

/// Put the shell a docked thread replaced back in its place: beside the
/// stream (or the composer), so when those two close it fills their space.
fn restore_origin(rex: &axel_rex::Rex, origin: &str, stream: Option<&str>) {
    let anchor = stream.map(String::from).unwrap_or_else(|| rex.env().block.clone());
    let moved = rex.api_call(
        "session.move_block",
        serde_json::json!({ "block_id": origin, "anchor_block_id": anchor, "direction": "horizontal", "side": "before" }),
    );
    if moved.is_ok() {
        let _ = rex.api_call("session.focus_block", serde_json::json!({ "block_id": origin }));
    }
}

/// Close every Axel floating pane in this window, this process's own last.
fn close_axel_layers(ctx: &Ctx, rex: &axel_rex::Rex) {
    let own = layer_of_block(rex, &rex.env().block).ok().flatten();
    for layer in axel_layers(rex).unwrap_or_default() {
        if Some(&layer) != own.as_ref() {
            rex.close_layer(&layer).ok();
        }
    }
    close_own_layer(ctx);
}

/// An agent's session pane is labelled `<agent> · <thread> · log`.
pub const AGENT_PANE_SUFFIX: &str = " · log";
/// The window holding `block` and its tiled layer, from `session.view`.
fn tiled_layer_of<'a>(view: &'a serde_json::Value, block: &str) -> Option<&'a serde_json::Value> {
    let has = |l: &serde_json::Value| l.get("blocks").and_then(|b| b.as_array()).is_some_and(|bs| bs.iter().any(|b| b.get("block_id").and_then(|i| i.as_str()) == Some(block)));
    view.get("windows")?.as_array()?.iter().find_map(|w| {
        let layers = w.get("layers")?.as_array()?;
        layers.iter().any(has).then(|| layers.iter().find(|l| l.get("kind").and_then(|k| k.as_str()) == Some("tiled"))).flatten()
    })
}

/// The id at the root of the tiled layout of `block`'s window: its one block,
/// or the split that holds everything.
fn tiled_root(view: &serde_json::Value, block: &str) -> Option<String> {
    let root = tiled_layer_of(view, block)?.get("layout")?;
    root.get("block_id").or_else(|| root.pointer("/split/split_id")).and_then(|i| i.as_str()).map(String::from)
}

/// The block above `block` in a top/bottom split: the stream a composer serves.
fn block_above(view: &serde_json::Value, block: &str) -> Option<String> {
    let layout = tiled_layer_of(view, block)?.get("layout")?;
    block_above_in(layout, block)
}

fn block_above_in(layout: &serde_json::Value, block: &str) -> Option<String> {
    find_split(layout, &|_, after| after == block).map(|(before, _)| before).or_else(|| above_row(layout, block))
}

/// The block above a row whose left block is `block` (a composer with the
/// tokens pane beside it).
fn above_row(node: &serde_json::Value, block: &str) -> Option<String> {
    let split = node.get("split")?;
    let id = |n: &serde_json::Value| n.get("block_id").and_then(|i| i.as_str()).map(String::from);
    if split.get("direction").and_then(|d| d.as_str()) == Some("vertical")
        && let (Some(before), Some(row)) = (split.get("before").and_then(id), split.get("after").and_then(|a| a.get("split")))
        && row.get("direction").and_then(|d| d.as_str()) == Some("horizontal")
        && row.get("before").and_then(id).as_deref() == Some(block)
    {
        return Some(before);
    }
    above_row(split.get("before")?, block).or_else(|| above_row(split.get("after")?, block))
}

/// The first vertical split, depth first, whose halves are two blocks
/// `(before, after)` that `want` accepts.
fn find_split(node: &serde_json::Value, want: &dyn Fn(&str, &str) -> bool) -> Option<(String, String)> {
    let split = node.get("split")?;
    let id = |n: &serde_json::Value| n.get("block_id").and_then(|i| i.as_str()).map(String::from);
    if split.get("direction").and_then(|d| d.as_str()) == Some("vertical")
        && let (Some(before), Some(after)) = (split.get("before").and_then(id), split.get("after").and_then(id))
        && want(&before, &after)
    {
        return Some((before, after));
    }
    ["before", "after"].iter().find_map(|side| find_split(split.get(*side)?, want))
}

/// A new Rex tab with the stream above and the composer below; the composer gets focus.
fn open_split_tab(ctx: &Ctx, thread_id: &str, return_dashboard: Option<&str>) -> Result<String> {
    let rex = ctx.rex.as_ref().context(t!("not inside Rex"))?;
    open_split_tab_in(&ctx.store, rex, thread_id, return_dashboard)
}

fn open_split_tab_in(store: &axel_store::Store, rex: &axel_rex::Rex, thread_id: &str, return_dashboard: Option<&str>) -> Result<String> {
    let thread = store.get_thread(thread_id)?.with_context(|| t!("no thread {id}", id = thread_id))?;
    let display = Display::chosen();
    let ThreadPaneCommands { stream, compose, usage } = thread_panes(display, &thread.id, return_dashboard);
    let label = axel_tui::util::ellipsize(&thread.title, 40);
    let width = window_columns(rex, &rex.env().block);
    let w = rex.new_window_stacked(&label, ("thread", &stream), (COMPOSE_LABEL, &compose), usage_beside(&usage, width).as_ref(), 0.8, None, &passthrough_env(), true)?;
    // Best effort: without the record, a rename of this tab still follows the old rule.
    super::window_owner::record(&super::window_owner::dir(), &w.window_id, &thread.id).ok();
    if let [stream, compose, rest @ ..] = &w.block_ids[..] {
        settle_thread_row(rex, stream, compose, rest.first().map(String::as_str), None, width, display.panes().composer_rows());
    }
    if let Some(b) = w.block_ids.get(1) {
        let _ = rex.api_call("session.focus_block", serde_json::json!({ "block_id": b }));
    }
    Ok(w.window_id)
}

/// `axel thread stream`: the top pane.
pub fn run_stream(thread_id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    // After a Rex restart this pane streams the thread again.
    super::resume::come_back_as(&["thread", "stream", thread_id], std::env::current_dir().ok().as_deref());
    // Its runs of tool calls are `axel-links://` links: make sure something opens them.
    super::links::ensure_installed();
    if let Some(rex) = &ctx.rex {
        follow_window_label(&ctx, rex, thread_id);
    }
    stream_with_input(&ctx, thread_id)
}

/// Rename the thread when its window is renamed in Rex.  The window took the
/// thread's title when the thread docked; a name typed over it is a name for
/// the thread, so a watcher on `rex events` writes it back as the title (and
/// onto this pane's label).  Only the thread the window was last named after
/// follows (another thread's stream may still sit in the window), and Rex's
/// defaults, the title itself and the title as Axel shortens it for the tab
/// don't count, so Axel's own labelling never renames anything.  Best effort:
/// no Rex, no window, no watcher.
fn follow_window_label(ctx: &Ctx, rex: &axel_rex::Rex, thread_id: &str) {
    let Ok(Some(window)) = window_of_block(rex, &rex.env().block) else { return };
    let Ok(owner) = ctx.owner() else { return };
    let mut child = match rex.events_command().spawn() {
        Ok(c) => c,
        Err(_) => return,
    };
    let Some(stdout) = child.stdout.take() else { return };
    let (env, block, thread_id) = (rex.env().clone(), rex.env().block.clone(), thread_id.to_string());
    std::thread::spawn(move || {
        use std::io::BufRead;
        let rex = axel_rex::Rex::new(env);
        let Ok(store) = axel_store::Store::open_default() else { return };
        let owners = super::window_owner::dir();
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            let Some(label) = window_label_event(&line, &window) else { continue };
            let Ok(Some(t)) = store.get_thread(&thread_id) else { continue };
            let named_after = super::window_owner::owner(&owners, &window);
            if !label_renames_thread(&label, &window, &thread_id, &t.title, named_after.as_deref()) {
                continue;
            }
            if store.update_thread(&owner, &thread_id, Some(&label), None).is_ok() {
                rex.set_block_label(&block, &label).ok();
            }
        }
        // Its output ended, so it has most likely exited already; killing is a backstop.
        let _ = child.kill();
    });
}

/// The new label a `rex events --json` line gives `window_id`, if that is what
/// the line says.
pub(crate) fn window_label_event(line: &str, window_id: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("session_event") {
        return None;
    }
    let event = v.get("payload")?.get("event")?;
    if event.get("type").and_then(|t| t.as_str()) != Some("window_label_changed") {
        return None;
    }
    let payload = event.get("payload")?;
    if payload.get("window_id").and_then(|w| w.as_str()) != Some(window_id) {
        return None;
    }
    payload.get("label").and_then(|l| l.as_str()).map(str::to_string)
}

/// Whether `label`, just given to `window_id`, renames `thread_id` (titled
/// `title`): the window was last named after this thread (`owner`; a window
/// Axel has no record of counts as this thread's), and the label is one
/// someone gave it, rather than Rex's default or the thread's own title
/// (whole, or shortened for the tab as Axel sets it).
pub(crate) fn label_renames_thread(label: &str, window_id: &str, thread_id: &str, title: &str, owner: Option<&str>) -> bool {
    let label = label.trim();
    owner.is_none_or(|o| o == thread_id)
        && !label.is_empty()
        && !is_default_window_label(window_id, label)
        && label != title.trim()
        && label != axel_tui::util::ellipsize(title, 40)
}

/// `axel thread compose`: the bottom pane.  Leaving it closes its window, so
/// the stream above goes with it.
pub fn run_compose(thread_id: &str, return_dashboard: Option<&str>) -> Result<()> {
    let ctx = Ctx::open()?;
    // After a Rex restart this pane is the thread's composer again; it finds
    // its stream as the pane above, as it does without `$AXEL_STREAM_BLOCK`.
    let mut args = vec!["thread", "compose", thread_id];
    if let Some(target) = return_dashboard {
        args.extend(["--return-dashboard", target]);
    }
    super::resume::come_back_as(&args, std::env::current_dir().ok().as_deref());
    // Rex's palette reaches this thread through the composer's own connection.
    super::rex_link::spawn(thread_id.to_string());
    let cwd = std::env::current_dir().context(t!("reading the current directory"))?;
    let send = |session_id: &str, cmd: SendCommand| -> Result<SendReply> { send_to_session(&ctx, session_id, cmd) };
    let summon = |thread_id: &str, agent: &str, text: &str, files: &[std::path::PathBuf], skills| -> Result<String> { summon(&ctx, thread_id, agent, text, files, skills) };
    let runtime_label = |h: &axel_store::Harness| launch::runtime_label(h);
    let open_controls = |thread_id: &str| {
        if let Some(rex) = &ctx.rex {
            open_controls(rex, thread_id);
        }
    };
    let open_terminal = |thread_id: &str| open_thread_terminal(&ctx, thread_id);
    let start_swarm = |thread: &str, command: &str| super::swarm::from_composer(&ctx, thread, command);
    let open_directory = |thread: &str| super::directory::open(&ctx, thread);
    let deps = Deps { store: &ctx.store, keystore: &ctx.keystore, cwd, harnesses: harnesses(), send: &send, summon: &summon, runtime_label: &runtime_label, open_thread: None, focus_peer: None, fit_prompt: None, manage_thread: None, open_controls: Some(&open_controls), start_swarm: Some(&start_swarm), open_terminal: Some(&open_terminal), open_directory: Some(&open_directory), open_inspector: None };
    let (stream, usage) = ctx.rex.as_ref().map(composer_neighbours).unwrap_or_default();
    if let (Some(rex), Some(stream), Some(usage)) = (&ctx.rex, &stream, &usage) {
        fit_usage_pane(rex, usage, stream);
    }
    let usage_fit = usage.clone();
    let fit = |want: u16, now: u16| {
        if let (Some(rex), Some(stream)) = (&ctx.rex, &stream) {
            fit_compose_pane(rex, stream, want, now);
            if let Some(usage) = &usage_fit {
                fit_usage_pane(rex, usage, stream);
            }
        }
    };
    let origin = std::env::var(ORIGIN_BLOCK_ENV).ok().filter(|o| !o.is_empty());
    // Closing the pane (its × in Rex) hangs us up, about a second before we're
    // killed: leave right away, from a thread of our own.
    // Rex's address for this pane is taken now: once the pane is closing,
    // Rex no longer says which session its block belongs to.
    if let Some(env) = ctx.rex.as_ref().map(|r| r.env().clone()) {
        let (stream, usage, origin) = (stream.clone(), usage.clone(), origin.clone());
        on_hangup(move || undock(&axel_rex::Rex::new(env), stream.as_deref(), usage.as_deref(), origin.as_deref()));
    }
    // A question an agent asks you floats in front of the thread, centered.
    let ask = |item_id: &str| {
        if let Some(rex) = &ctx.rex {
            open_question(rex, thread_id, item_id);
        }
    };
    // ^L: the agent's session log, minimized (detached) until asked for.
    let toggle_log = |session_id: &str| {
        if let (Some(rex), Ok(Some(session))) = (&ctx.rex, ctx.store.get_session(session_id))
            && let Some(block) = session.rex_block_id.as_deref()
        {
            let beside = stream.clone().unwrap_or_else(|| rex.env().block.clone());
            toggle_agent_pane(rex, block, &beside);
        }
    };
    let res = axel_tui::run_compose(deps, thread_id, &fit, &ask, &toggle_log);
    // Leaving the composer is the user ending the thread view: it doesn't
    // come back.
    super::resume::forget();
    if let Some(rex) = &ctx.rex {
        undock(rex, stream.as_deref(), usage.as_deref(), origin.as_deref());
        if matches!(res, Ok(axel_tui::ComposeExit::Back))
            && let Some(target) = return_dashboard
            && let Err(err) = reopen_dashboard(rex, target, origin.as_deref())
        {
            eprintln!("axel: {err:#}");
        }
    }
    res.map(|_| ())
}

fn reopen_dashboard(rex: &axel_rex::Rex, target: &str, origin: Option<&str>) -> Result<()> {
    if target.starts_with("block:") {
        if let Some(window) = window_of_block(rex, target)? {
            rex.focus_window(&window)?;
            rex.api_call("session.focus_block", serde_json::json!({ "block_id": target }))?;
        }
        return Ok(());
    }

    let exe = axel_acp::self_exe().context(t!("locating the axel binary"))?;
    let command = vec![exe.to_string_lossy().into_owned(), "ui".into(), "--screen".into(), "dashboard".into()];
    let cwd = std::env::current_dir().ok();
    let mut env = passthrough_env();
    if let Some(origin) = origin {
        env.push((ORIGIN_BLOCK_ENV.into(), origin.into()));
    }
    let mut args = axel_rex::payload::new_layer_with_focus("axel", DASHBOARD_BOUNDS, &command, cwd.as_deref(), &env, true)?;
    args["window_id"] = serde_json::json!(target);
    rex.api_call("session.new_layer", args)?;
    Ok(())
}

/// The panes a composer (text or web) belongs with: the conversation above
/// it and the tokens pane beside it, when they are there.
pub(super) fn composer_neighbours(rex: &axel_rex::Rex) -> (Option<String>, Option<String>) {
    let stream = stream_block(rex);
    let usage = rex.view().ok().and_then(|v| block_beside(&v, &rex.env().block, TOKENS_LABEL));
    (stream, usage)
}

/// Close a thread view from its composer: the tokens pane, then the
/// conversation, bringing back the shell the thread stood in for.  Only
/// those blocks: the window may hold the user's other panes.  The composer
/// pane itself closes as its program exits.
pub(super) fn undock(rex: &axel_rex::Rex, stream: Option<&str>, usage: Option<&str>, origin: Option<&str>) {
    // Each close is best effort: a block the user already closed is gone either way.
    if let Some(usage) = usage {
        let _ = rex.api_call("block.close", serde_json::json!({ "block_id": usage }));
    }
    if let Some(origin) = origin {
        restore_origin(rex, origin, stream);
    }
    if let Some(stream) = stream {
        let _ = rex.api_call("block.close", serde_json::json!({ "block_id": stream }));
    }
}

/// What the tokens pane beside `thread_id`'s composer runs: that thread's spend.
/// The tokens pane for a composer row `columns` wide, if it has room:
/// created with the composer, in the same layout call, so they appear together.
fn usage_beside(command: &[String], columns: Option<u16>) -> Option<axel_rex::Beside<'_>> {
    Some(axel_rex::Beside { label: TOKENS_LABEL, command, keep: usage_keep(columns?)? })
}

/// The share of a composer row `columns` wide that the composer keeps
/// beside a tokens pane taking [`DOCK_USAGE_SHARE`] of the row, at least
/// [`DOCK_USAGE_COLS_MIN`] columns; `None` when the composer would be left
/// under [`DOCK_COMPOSE_MIN_COLS`].
fn usage_keep(columns: u16) -> Option<f64> {
    let total = f64::from(columns);
    let usage = (total * DOCK_USAGE_SHARE).max(f64::from(DOCK_USAGE_COLS_MIN));
    (total - usage >= f64::from(DOCK_COMPOSE_MIN_COLS)).then(|| (total - usage) / total)
}

/// How many columns the window holding `block` is wide, from a tiled
/// block's columns and its share of the window's width.
fn window_columns(rex: &axel_rex::Rex, block: &str) -> Option<u16> {
    let view = rex.view().ok()?;
    let layout = tiled_layer_of(&view, block)?.get("layout")?;
    fn first(node: &serde_json::Value) -> Option<(String, f64)> {
        if let Some(id) = node.get("block_id").and_then(|b| b.as_str()) {
            let w = node.get("rect")?.as_array()?.get(2)?.as_f64()?;
            return Some((id.to_string(), w));
        }
        let split = node.get("split")?;
        first(split.get("before")?).or_else(|| first(split.get("after")?))
    }
    let (id, share) = first(layout)?;
    let cols = rex.terminal_size(&id).ok()?.columns;
    (share > 0.0 && cols > 0).then(|| (f64::from(cols) / share).round() as u16)
}

/// The block labelled `label` right beside `block` in a row of two.
fn block_beside(view: &serde_json::Value, block: &str, label: &str) -> Option<String> {
    fn walk(node: &serde_json::Value, block: &str) -> Option<String> {
        let split = node.get("split")?;
        let id = |n: &serde_json::Value| n.get("block_id").and_then(|i| i.as_str()).map(String::from);
        if split.get("direction").and_then(|d| d.as_str()) == Some("horizontal")
            && split.get("before").and_then(id).as_deref() == Some(block)
            && let Some(after) = split.get("after").and_then(id)
        {
            return Some(after);
        }
        walk(split.get("before")?, block).or_else(|| walk(split.get("after")?, block))
    }
    let layer = tiled_layer_of(view, block)?;
    let found = walk(layer.get("layout")?, block)?;
    let labelled = layer.get("blocks")?.as_array()?.iter().any(|b| {
        b.get("block_id").and_then(|i| i.as_str()) == Some(found.as_str()) && b.get("label").and_then(|l| l.as_str()) == Some(label)
    });
    labelled.then_some(found)
}

/// Show an agent's session pane right of `beside` when it's minimized
/// (detached), or minimize it again when it's showing.
pub(super) fn toggle_agent_pane(rex: &axel_rex::Rex, block: &str, beside: &str) {
    let placed = rex
        .api_call("session.describe_block", serde_json::json!({ "block_id": block }))
        .ok()
        .and_then(|d| d.pointer("/block/placement").and_then(|p| p.as_str()).map(|p| p == "placed"))
        .unwrap_or(false);
    let _ = if placed {
        rex.api_call("session.detach_block", serde_json::json!({ "block_id": block }))
    } else {
        rex.api_call(
            "session.move_block",
            serde_json::json!({ "block_id": block, "anchor_block_id": beside, "direction": "horizontal", "side": "after", "ratio": 0.6 }),
        )
    };
}

/// Where a question floats: centered, a third of the window tall.
const QUESTION_BOUNDS: [f64; 4] = [0.2, 0.3, 0.6, 0.36];
/// The floating question pane's label.
const QUESTION_LABEL: &str = "question";

/// Where an agent's question reaches you. `AXEL_QUESTIONS=pane` keeps the
/// floating pane; anything else asks through Rex, in every connected app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuestionSurface {
    Rex,
    Pane,
}

fn question_surface() -> QuestionSurface {
    match std::env::var("AXEL_QUESTIONS").as_deref() {
        Ok("pane") => QuestionSurface::Pane,
        _ => QuestionSurface::Rex,
    }
}

/// Put a question an agent asked in front of you: through Rex, on every
/// device, or in a floating pane over this window.
fn open_question(rex: &axel_rex::Rex, thread_id: &str, item_id: &str) {
    if question_surface() == QuestionSurface::Pane {
        return open_question_pane(rex, thread_id, item_id);
    }
    // A process of its own: the question stays open on your devices after
    // this composer closes, and waiting never holds the composer up.
    let exe = axel_acp::self_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "axel".into());
    let spawned = std::process::Command::new(exe)
        .args(["thread", "ask", thread_id, item_id])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            // Reap it when it ends; it outlives us if the composer closes first.
            std::thread::spawn(move || child.wait());
        }
        Err(_) => open_question_pane(rex, thread_id, item_id),
    }
}

/// `axel thread ask`: put one question to you through Rex and send your
/// answer to the agent; open the answer pane when Rex can't reach anyone.
pub fn run_ask(thread_id: &str, item_id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let rex = ctx.rex.as_ref().context(t!("questions through Rex need Rex"))?;
    if let Err(error) = ensure_rex_module(false) {
        eprintln!("axel: {error:#}");
        open_question_pane(rex, thread_id, item_id);
        return Ok(());
    }
    let cwd = std::env::current_dir().context(t!("reading the current directory"))?;
    let send = |session_id: &str, cmd: SendCommand| -> Result<SendReply> { send_to_session(&ctx, session_id, cmd) };
    let summon = |_: &str, _: &str, _: &str, _: &[std::path::PathBuf], _: Vec<SkillRef>| -> Result<String> { anyhow::bail!("not from here") };
    let runtime_label = |h: &axel_store::Harness| launch::runtime_label(h);
    let start_swarm = |thread: &str, command: &str| super::swarm::from_composer(&ctx, thread, command);
    let open_directory = |thread: &str| super::directory::open(&ctx, thread);
    let deps = Deps { store: &ctx.store, keystore: &ctx.keystore, cwd, harnesses: harnesses(), send: &send, summon: &summon, runtime_label: &runtime_label, open_thread: None, focus_peer: None, fit_prompt: None, manage_thread: None, open_controls: None, start_swarm: Some(&start_swarm), open_terminal: None, open_directory: Some(&open_directory), open_inspector: None };
    let ask = |pick: &axel_rex::prompt::Pick, stop: &dyn Fn() -> bool| rex.ask(pick, stop).map_err(anyhow::Error::from);
    match axel_tui::run_rex_question(&deps, thread_id, item_id, &ask)? {
        axel_tui::RexQuestion::Answered | axel_tui::RexQuestion::Left => Ok(()),
        axel_tui::RexQuestion::Unreachable(why) => {
            eprintln!("axel: {}", t!("Rex couldn't ask ({why}); opening the answer pane", why = why));
            open_question_pane(rex, thread_id, item_id);
            Ok(())
        }
    }
}

/// Install or update `axel.lua` in Rex's configuration, reloading Rex when
/// it changed. Cheap when it is current: two file reads.  `select_this_axel`
/// also points the palette at this binary (you started it: after an
/// upgrade, this is the axel you want); background callers leave that alone,
/// as they may be an older axel still running.
pub(super) fn ensure_rex_module(select_this_axel: bool) -> Result<()> {
    let dir = axel_rex::prompt::config_dir().context(t!("no Rex configuration directory: HOME is not set"))?;
    let program = select_this_axel.then(rex_module_program);
    if axel_rex::prompt::is_current(&dir, program.as_deref()) {
        return Ok(());
    }
    let installed = axel_rex::prompt::install(&dir, &rex_module_source())
        .with_context(|| t!("installing axel.lua in {dir}", dir = dir.display()))?;
    if installed.needs_reload() {
        axel_rex::prompt::reload()?;
    }
    Ok(())
}

/// The module for this `axel` ([`rex_module_program`]) and this PATH.
fn rex_module_source() -> String {
    let program = rex_module_program();
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into());
    axel_rex::prompt::module_source(&program, &path)
}

/// The `axel` the palette runs: this binary, by its name on PATH when that
/// resolves to it (a reinstall that relinks it keeps working).
fn rex_module_program() -> String {
    let exe = axel_acp::self_exe().ok();
    let same = |p: &std::path::Path| exe.as_ref().is_some_and(|e| std::fs::canonicalize(p).ok() == std::fs::canonicalize(e).ok());
    launch::which("axel")
        .filter(|p| same(p))
        .or(exe)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "axel".into())
}

/// `axel rex setup [--remove]`.
pub fn rex_setup(remove: bool) -> Result<()> {
    let dir = axel_rex::prompt::config_dir().context(t!("no Rex configuration directory: HOME is not set"))?;
    let changed = if remove {
        axel_rex::prompt::remove(&dir).with_context(|| t!("removing axel.lua from {dir}", dir = dir.display()))?
    } else {
        let installed = axel_rex::prompt::install(&dir, &rex_module_source())
            .with_context(|| t!("installing axel.lua in {dir}", dir = dir.display()))?;
        installed.needs_reload()
    };
    if changed {
        axel_rex::prompt::reload()?;
    }
    let file = dir.join(axel_rex::prompt::MODULE_FILE);
    match (remove, changed) {
        (true, true) => println!("{}", t!("removed {file}; Rex reloaded its configuration", file = file.display())),
        (true, false) => println!("{}", t!("nothing to remove in {dir}", dir = dir.display())),
        (false, true) => println!("{}", t!("installed {file}; agents' questions now reach every Rex app", file = file.display())),
        (false, false) => println!("{}", t!("{file} is up to date", file = file.display())),
    }
    if !remove {
        println!("{}", t!("To list threads in Rex Rune's Activity, turn on Settings → Remote Hosts → Activity from programs for this machine."));
    }
    Ok(())
}

/// Open `axel thread answer` for `item_id` in a floating pane over this
/// window, focused, so you can answer it right away.
fn open_question_pane(rex: &axel_rex::Rex, thread_id: &str, item_id: &str) {
    let exe = axel_acp::self_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "axel".into());
    let cmd = vec![exe, "thread".into(), "answer".into(), thread_id.to_string(), item_id.to_string()];
    if let Err(e) = rex.new_floating_terminal_with_focus(QUESTION_LABEL, QUESTION_BOUNDS, &cmd, None, &passthrough_env(), true) {
        eprintln!("axel: {}", t!("could not open the question: {error}", error = e));
    }
}

/// The thread controls, floating over the thread (Ctrl+D in the composer).
const CONTROLS_BOUNDS: [f64; 4] = [0.22, 0.14, 0.56, 0.52];
const CONTROLS_LABEL: &str = "thread";

pub(super) fn open_controls(rex: &axel_rex::Rex, thread_id: &str) {
    let cmd = Display::chosen().panes().command(thread_id, Pane::Controls);
    if let Err(e) = rex.new_floating_terminal_with_focus(CONTROLS_LABEL, CONTROLS_BOUNDS, &cmd, None, &passthrough_env(), true) {
        eprintln!("axel: {}", t!("could not open the thread controls: {error}", error = e));
    }
}

/// The owner's shell, at the same project or worktree the thread works in.
fn open_thread_terminal(ctx: &Ctx, thread_id: &str) -> Result<()> {
    let rex = ctx.rex.as_ref().context(t!("floating terminals need Rex"))?;
    let cwd = super::links::thread_dir(ctx, thread_id)
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
        .context(t!("reading the thread's working directory"))?;
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
    let command = vec![shell, "-i".into()];
    rex.new_floating_terminal_with_focus("terminal", DASHBOARD_BOUNDS, &command, Some(&cwd), &passthrough_env(), true)
        .context(t!("opening the thread's terminal"))?;
    Ok(())
}

/// `axel thread answer`: one question, alone; the floating layer closes with it.
pub fn run_answer(thread_id: &str, item_id: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let cwd = std::env::current_dir().context(t!("reading the current directory"))?;
    let send = |session_id: &str, cmd: SendCommand| -> Result<SendReply> { send_to_session(&ctx, session_id, cmd) };
    let summon = |_: &str, _: &str, _: &str, _: &[std::path::PathBuf], _: Vec<SkillRef>| -> Result<String> { anyhow::bail!("not from here") };
    let runtime_label = |h: &axel_store::Harness| launch::runtime_label(h);
    let start_swarm = |thread: &str, command: &str| super::swarm::from_composer(&ctx, thread, command);
    let open_directory = |thread: &str| super::directory::open(&ctx, thread);
    let deps = Deps { store: &ctx.store, keystore: &ctx.keystore, cwd, harnesses: harnesses(), send: &send, summon: &summon, runtime_label: &runtime_label, open_thread: None, focus_peer: None, fit_prompt: None, manage_thread: None, open_controls: None, start_swarm: Some(&start_swarm), open_terminal: None, open_directory: Some(&open_directory), open_inspector: None };
    let res = axel_tui::run_answer(deps, thread_id, item_id);
    close_own_layer(&ctx);
    res
}

/// Run `f` and exit when this process is hung up (SIGHUP).  The handler only
/// writes a byte to a pipe, whichever thread the signal lands on; a thread of
/// our own reads it and does the work.
pub(super) fn on_hangup(f: impl FnOnce() + Send + 'static) {
    static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    extern "C" fn wake(_: libc::c_int) {
        let fd = WAKE.load(std::sync::atomic::Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: write(2) is async-signal-safe; one byte from a static buffer.
            unsafe { libc::write(fd, b"h".as_ptr().cast(), 1) };
        }
    }
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe(2) fills two descriptors we own from here on.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    WAKE.store(fds[1], std::sync::atomic::Ordering::Relaxed);
    // SAFETY: installs a handler that only calls write(2).
    unsafe { libc::signal(libc::SIGHUP, wake as *const () as libc::sighandler_t) };
    let read_fd = fds[0];
    std::thread::spawn(move || {
        let mut byte = 0u8;
        // SAFETY: a blocking one-byte read from our own pipe.
        if unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast(), 1) } == 1 {
            // The hangup reaches the `rex` calls `f` makes too: they inherit
            // an ignored SIGHUP and live to finish.
            // SAFETY: setting a signal's disposition to SIG_IGN.
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
            f();
            std::process::exit(129);
        }
    });
}

/// The stream pane paired with this composer: `$AXEL_STREAM_BLOCK` when the
/// composer was split off it, else the pane right above it, else the block
/// labelled `thread` in this window.
fn stream_block(rex: &axel_rex::Rex) -> Option<String> {
    if let Ok(b) = std::env::var("AXEL_STREAM_BLOCK")
        && !b.trim().is_empty()
    {
        return Some(b);
    }
    let me = rex.env().block.clone();
    // Docked or in its own tab, the stream is the pane right above.
    if let Some(above) = rex.view().ok().and_then(|v| block_above(&v, &me)) {
        return Some(above);
    }
    let d = rex.api_call("session.describe_block", serde_json::json!({ "block_id": me })).ok()?;
    let window = d.pointer("/block/window_id").and_then(|w| w.as_str())?.to_string();
    let list = rex.api_call("session.list_blocks", serde_json::json!({})).ok()?;
    list.get("blocks")?.as_array()?.iter().find_map(|b| {
        let id = b.get("block_id")?.as_str()?;
        (b.get("window_id").and_then(|w| w.as_str()) == Some(window.as_str())
            && b.get("label").and_then(|l| l.as_str()) == Some("thread")
            && id != me)
            .then(|| id.to_string())
    })
}

/// Move the border between the stream pane and this composer pane so the
/// composer gets `want` rows.  Rex sizes splits by ratio, and each pane's
/// title bar takes rows the terminal doesn't have, so the ratio comes from
/// both panes' rows and their rectangles in the window (see [`split_ratio_for`]).
fn fit_compose_pane(rex: &axel_rex::Rex, stream_id: &str, want: u16, now: u16) {
    let me = rex.env().block.clone();
    let Ok(sz) = rex.terminal_size(stream_id) else { return };
    // This pane's rows as Rex has them, read with the layout, so both come
    // from the same moment (the composer's own size can lag a resize).
    let now = rex.terminal_size(&me).map(|s| s.rows).unwrap_or(now);
    // Rex won't go below its least: asking for less only moves the border.
    let want = want.max(PANE_MIN_ROWS);
    if want == now {
        return;
    }
    let rects = rex.view().ok().and_then(|v| Some((block_rect(&v, stream_id)?, block_rect(&v, &me)?)));
    let ratio = match rects {
        Some((above, below)) => split_ratio_for((above[3], sz.rows), (below[3], now), want),
        None => None,
    }
    .unwrap_or_else(|| {
        // No geometry: rows alone, aiming a quarter row past `want`.
        let total = f64::from(sz.rows) + f64::from(now);
        ((total - f64::from(want) - 0.25) / total).clamp(0.2, 0.95)
    });
    let sent = rex.api_call(
        "session.resize_pane",
        serde_json::json!({ "direction": "vertical", "before_block_id": stream_id, "after_block_id": me, "ratio": ratio }),
    );
    // What each fit asked and got, to see why a pane lands off its size.
    let got = rex.terminal_size(&me).map(|s| s.rows).ok();
    fit_log(&format!(
        "fit want={want} now={now} stream_rows={} rects={rects:?} ratio={ratio:.4} sent={} rows_after={got:?}",
        sz.rows,
        if sent.is_ok() { "ok".to_string() } else { format!("{sent:?}") }
    ));
}

/// Rows Rex gives a pane at the least: the composer can't be shorter.
pub(super) const PANE_MIN_ROWS: u16 = 5;

/// Put a new thread's borders where they belong right away, from sizes we
/// already know (the pane it replaces: `rows` tall, `width` wide), instead
/// of the half-and-half Rex's app first lays a new split out at.  The
/// composer then only fine-tunes.
fn settle_thread_row(rex: &axel_rex::Rex, stream: &str, compose: &str, usage: Option<&str>, rows: Option<u16>, width: Option<u16>, composer_rows: u16) {
    if let (Some(usage), Some(keep)) = (usage, width.and_then(usage_keep)) {
        let _ = rex.api_call(
            "session.resize_pane",
            serde_json::json!({ "direction": "horizontal", "before_block_id": compose, "after_block_id": usage, "ratio": keep }),
        );
    }
    if let Some(rows) = rows.filter(|r| *r > composer_rows * 2) {
        let ratio = ((f64::from(rows) - f64::from(composer_rows) - 0.25) / f64::from(rows)).clamp(0.5, 0.95);
        let _ = rex.api_call(
            "session.resize_pane",
            serde_json::json!({ "direction": "vertical", "before_block_id": stream, "after_block_id": compose, "ratio": ratio }),
        );
    }
}

/// Fit the web dock once its terminal has real dimensions, including after
/// restoring a session whose initial split had no size to measure.
pub(super) fn fit_web_dock(rex: &axel_rex::Rex, stream: &str, usage: Option<&str>, rows: u16) {
    assert!(rows > 0, "the web composer has a measured terminal");
    fit_compose_pane(rex, stream, PANE_MIN_ROWS, rows);
    if let Some(usage) = usage {
        fit_usage_pane(rex, usage, stream);
    }
}

/// The tokens pane beside this composer at its width: Rex's app lays a new
/// row out on its own, so the border is put where it belongs once we're up
/// (and again on each fit).
fn fit_usage_pane(rex: &axel_rex::Rex, usage: &str, stream: &str) {
    let me = rex.env().block.clone();
    // 80×24 is a pane Rex hasn't laid out yet: its width says nothing.
    let size = rex.terminal_size(stream).ok().filter(|s| (s.columns, s.rows) != (80, 24));
    let Some(keep) = size.and_then(|s| usage_keep(s.columns)) else { return };
    let sent = rex.api_call(
        "session.resize_pane",
        serde_json::json!({ "direction": "horizontal", "before_block_id": me, "after_block_id": usage, "ratio": keep }),
    );
    fit_log(&format!("usage keep={keep:.4} sent={}", if sent.is_ok() { "ok".to_string() } else { format!("{sent:?}") }));
}

/// A line in `~/.axel/logs/compose-fit.log`.
fn fit_log(line: &str) {
    use std::io::Write;
    let path = crate::paths::home().join("logs").join("compose-fit.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        // A diagnostic log: a line lost to a full disk changes nothing.
        let _ = writeln!(f, "{} {line}", chrono::Local::now().format("%H:%M:%S%.3f"));
    }
}

/// The split ratio (share of the pair's height for the pane above) that gives
/// the pane below `want` rows, from each pane's height as a fraction of the
/// window and its rows now.  Both panes lose the same rows to chrome, so two
/// panes give the window's rows per fraction (`k`) and that chrome (`c`):
/// `rows = k · height - c`.  `None` when the two can't tell them apart.
fn split_ratio_for(above: (f64, u16), below: (f64, u16), want: u16) -> Option<f64> {
    let ((ha, ra), (hb, rb)) = ((above.0, f64::from(above.1)), (below.0, f64::from(below.1)));
    if (ha - hb).abs() < 1e-6 || ha <= 0.0 || hb <= 0.0 {
        return None;
    }
    let k = (ra - rb) / (ha - hb);
    let c = k * hb - rb;
    // Readings taken mid-resize don't fit a window: a few rows of chrome per
    // pane, at least a screenful of rows. Fall back rather than trust them.
    if !(k.is_finite() && k >= 10.0 && (0.0..=8.0).contains(&c)) {
        return None;
    }
    // A quarter row past `want`: Rex rounding the split, down or to the
    // nearest row, lands on it. (Half a row rounded up to a spare row.)
    let below_h = (f64::from(want) + c + 0.25) / k;
    Some((1.0 - below_h / (ha + hb)).clamp(0.2, 0.95))
}

/// A block's rectangle `[x, y, w, h]` (fractions of its window), from `session.view`.
fn block_rect(view: &serde_json::Value, block: &str) -> Option<[f64; 4]> {
    fn walk(node: &serde_json::Value, block: &str) -> Option<[f64; 4]> {
        if node.get("block_id").and_then(|b| b.as_str()) == Some(block) {
            let r = node.get("rect")?.as_array()?;
            let n = |i: usize| r.get(i).and_then(|v| v.as_f64());
            return Some([n(0)?, n(1)?, n(2)?, n(3)?]);
        }
        let split = node.get("split")?;
        walk(split.get("before")?, block).or_else(|| walk(split.get("after")?, block))
    }
    walk(tiled_layer_of(view, block)?.get("layout")?, block)
}

/// Environment the floating pane should inherit from the invoking shell.
/// Panes Axel opens run with no login shell, so PATH must come from here or
/// adapters installed by nvm/homebrew are invisible to them.
pub(super) fn passthrough_env() -> Vec<(String, String)> {
    ["PATH", "HOME", "AXEL_DB", "AXEL_HOME", "AXEL_HOOK_WAIT_SECS", "AXEL_KEYSTORE"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect()
}

/// Deliver a composer command to a managed session over its socket.
pub(super) fn send_to_session(ctx: &Ctx, session_id: &str, cmd: SendCommand) -> Result<SendReply> {
    let session = ctx.store.get_session(session_id)?.with_context(|| t!("no session {id}", id = session_id))?;
    if session.state == axel_store::SessionState::Paused {
        return Ok(SendReply::Error { message: t!("this agent is paused; resume it in Ctrl+D → Agents").into() });
    }
    if session.runtime != SessionRuntime::Managed {
        return Ok(SendReply::Error { message: t!("this agent runs in its own pane; press o to open it").into() });
    }
    let remote = super::host::host_of(ctx, &session)?.is_some();
    let sock = session.socket_path.clone();
    if !remote && sock.is_none() {
        // A host that never came up would hold every message for good: end
        // its session, so the next message starts a fresh one.
        let local = ctx.store.local_environment()?.id;
        if super::reconcile::never_started(&session, &local, chrono::Utc::now().timestamp()) {
            ctx.store.end_session(&ctx.owner()?, &session.id, Some(super::reconcile::NEVER_STARTED))?;
            return Ok(SendReply::Error { message: t!("this agent's session never started, so it was ended; send again to start a new one").into() });
        }
        return Ok(SendReply::Error { message: t!("the session host is not ready yet").into() });
    }
    let cmd = match cmd {
        SendCommand::Prompt { text, attachments, steer, skills } => axel_acp::socket::Command::Prompt { text, attachments, steer, from: None, skills },
        SendCommand::Steer { item_id } => axel_acp::socket::Command::Steer { item_id },
        SendCommand::Dequeue { item_id } => axel_acp::socket::Command::Dequeue { item_id },
        SendCommand::Edit { item_id, text, skills } => axel_acp::socket::Command::Edit { item_id, text, skills },
        SendCommand::SetMode { mode } => axel_acp::socket::Command::SetMode { mode },
        SendCommand::Cancel => axel_acp::socket::Command::Cancel,
        SendCommand::Answer { item_id, option_id } => axel_acp::socket::Command::Answer { item_id, option_id },
    };
    let reply = if remote {
        super::host::relay(ctx, &session, &cmd)
    } else {
        let sock = sock.as_deref().expect("a local session without a socket returned early above");
        match axel_acp::socket::send(sock, &cmd) {
            // Its host is gone (its pane closed, a crash): the session is over.
            // A message brings the agent back, resuming its conversation.
            Err(e) if host_gone(&e) => {
                return match cmd {
                    axel_acp::socket::Command::Prompt { text, attachments, skills, .. } => revive(ctx, &session, &text, &attachments, skills),
                    _ => {
                        end_dead_session(ctx, &session);
                        Ok(SendReply::Error { message: t!("its session had stopped; send a message to resume it").into() })
                    }
                };
            }
            r => r.map_err(anyhow::Error::from),
        }
    };
    Ok(match reply {
        Ok(axel_acp::socket::Reply::Ok) => SendReply::Ok,
        Ok(axel_acp::socket::Reply::Queued { item_id }) => SendReply::Queued { item_id },
        Ok(axel_acp::socket::Reply::Steering { item_id }) => SendReply::Steering { item_id },
        Ok(axel_acp::socket::Reply::Status { .. } | axel_acp::socket::Reply::Commands { .. } | axel_acp::socket::Reply::Workspace { .. }) => SendReply::Ok,
        Ok(axel_acp::socket::Reply::Error { message }) => SendReply::Error { message },
        Err(e) => SendReply::Error { message: t!("host unreachable: {error}", error = e) },
    })
}

/// The socket's host process is gone: nothing listens (refused), or the
/// socket file is gone with it.
fn host_gone(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)
}

/// Mark a session whose host has died as ended.
fn end_dead_session(ctx: &Ctx, session: &axel_store::Session) {
    if let Ok(owner) = ctx.owner() {
        // Left unended, the next reconcile ends it: its host is gone either way.
        let _ = ctx.store.end_session(&owner, &session.id, Some("its session host had stopped"));
    }
}

/// A message for a session whose host has died: end that session, and
/// resume the agent on the thread (its harness conversation, when it has
/// one) with the message as the first prompt.
fn revive(ctx: &Ctx, session: &axel_store::Session, text: &str, attachments: &[std::path::PathBuf], skills: Vec<axel_acp::socket::SkillRef>) -> Result<SendReply> {
    end_dead_session(ctx, session);
    let thread = ctx.store.get_thread(&session.thread_id)?.with_context(|| t!("no thread {id}", id = session.thread_id))?;
    let req = axel_tui::LaunchRequest {
        title: thread.title.clone(),
        projects: vec![],
        agent_pubkey: session.agent_pubkey.clone(),
        workspace: axel_store::WorkspaceKind::InPlace,
        branch: None,
        thread_id: Some(thread.id),
        attachments: vec![],
    };
    let opts = launch::LaunchOptions {
        mode_cap: None,        target: launch::Target::NewWindow,
        runtime: Some(SessionRuntime::Managed),
        prompt: Some(text.to_string()),
        attachments: attachments.to_vec(),
        skills,
        work_dir: None,
        resume: session.harness_session_id.clone(),
    };
    match launch::launch(ctx, req, opts) {
        Ok(launch::Launched::Managed { host_spec: Some(spec), session_id, .. }) => launch::spawn_detached(ctx, &spec, &session_id)?,
        Ok(_) => {}
        Err(e) => return Ok(SendReply::Error { message: t!("its session had stopped, and resuming it failed: {error}", error = format!("{e:#}")) }),
    }
    Ok(SendReply::Ok)
}

/// Start another agent on a thread with `text` as its first message.
pub(crate) fn summon(ctx: &Ctx, thread_id: &str, agent_name: &str, text: &str, files: &[std::path::PathBuf], skills: Vec<SkillRef>) -> Result<String> {
    summon_with(ctx, thread_id, agent_name, text, files, skills, false)
}

/// [`summon`], with `fresh` starting a new harness conversation instead of
/// resuming the agent's last one on the thread (a reset).
pub(crate) fn summon_with(ctx: &Ctx, thread_id: &str, agent_name: &str, text: &str, files: &[std::path::PathBuf], skills: Vec<SkillRef>, fresh: bool) -> Result<String> {
    // `atlas@mini` runs it on that host, `atlas@local` here; plain `atlas`
    // wherever it runs by default.
    let (name, asked) = match agent_name.split_once('@') {
        Some((a, h)) => (a, Some(h)),
        None => (agent_name, None),
    };
    let agent = ctx.store.agent_by_name(name)?.with_context(|| t!("no agent named {name}", name = format!("{name:?}")))?;
    if let super::host::Placement::Host(h) = super::host::placement(ctx, &agent.pubkey, asked)? {
        return super::host::launch_remote(ctx, &h.label, thread_id, &agent.name, text, files, skills);
    }
    let thread = ctx.store.get_thread(thread_id)?.with_context(|| t!("no thread {id}", id = thread_id))?;
    // Back on a thread it worked on: it picks up its own conversation there,
    // unless a reset asked for a fresh one.
    let resume = if fresh { None } else { previous_conversation(ctx, &thread.id, &agent.pubkey) };
    let req = axel_tui::LaunchRequest {
        title: thread.title.clone(),
        projects: vec![],
        agent_pubkey: agent.pubkey,
        workspace: axel_store::WorkspaceKind::InPlace,
        branch: None,
        thread_id: Some(thread.id),
        attachments: vec![],
    };
    let opts = launch::LaunchOptions { mode_cap: None, target: launch::Target::NewWindow, runtime: Some(SessionRuntime::Managed), prompt: Some(text.to_string()), attachments: files.to_vec(), skills, work_dir: None, resume };
    match launch::launch(ctx, req, opts)? {
        // No Rex to host it in (e.g. summoned from an agent's process): run detached.
        launch::Launched::Managed { session_id, host_spec: Some(spec), .. } => {
            launch::spawn_detached(ctx, &spec, &session_id)?;
            Ok(session_id)
        }
        launch::Launched::Managed { session_id, .. } => Ok(session_id),
        launch::Launched::RexWindow { session_id, .. } => Ok(session_id),
        launch::Launched::Inline { session_id, .. } => Ok(session_id),
    }
}

/// The harness conversation of the agent's last session on the thread, to
/// resume when it comes back to the thread.
fn previous_conversation(ctx: &Ctx, thread_id: &str, agent: &str) -> Option<String> {
    let sessions = ctx
        .store
        .list_sessions(axel_store::SessionFilter { thread_id: Some(thread_id.to_string()), agent_pubkey: Some(agent.to_string()), ..Default::default() })
        .ok()?;
    // After a hard reset the thread starts from scratch: nothing to resume.
    if sessions.first().is_some_and(|s| s.ended_reason.as_deref() == Some(super::manage::HARD_RESET)) {
        return None;
    }
    sessions.into_iter().find_map(|s| s.harness_session_id)
}

/// Full id, unique id prefix, or case-insensitive title substring.
pub fn resolve_thread_id(ctx: &Ctx, id_or_prefix: &str) -> Result<String> {
    if let Some(t) = ctx.store.get_thread(id_or_prefix)? {
        return Ok(t.id);
    }
    let all = ctx.store.list_threads(axel_store::ThreadFilter::default())?;
    let hits: Vec<_> = all.into_iter().filter(|t| t.id.starts_with(id_or_prefix) || t.title.to_lowercase().contains(&id_or_prefix.to_lowercase())).collect();
    match hits.len() {
        0 => anyhow::bail!("{}", t!("no thread matches {query}", query = id_or_prefix)),
        1 => Ok(hits.into_iter().next().expect("one hit, checked by the arm").id),
        n => anyhow::bail!("{}", t!("{n} threads match {query}; be more specific", n = n, query = id_or_prefix)),
    }
}

/// The last path component of `dir`: what a window opened there is called.
fn project_label(dir: &std::path::Path) -> Option<String> {
    dir.file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty())
}

/// A label nobody chose: Rex's placeholder (`Window` and the id's last 8
/// characters), or `Shell`, Rex Rune's name for a new shell tab, which it
/// replaces on screen with the focused terminal's title.
fn is_default_window_label(window_id: &str, label: &str) -> bool {
    let tail: String = window_id.chars().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
    let label = label.trim();
    label.is_empty() || label == "Shell" || label == format!("Window {tail}")
}

/// Whether the launcher may give the window labelled `label` the project's
/// name: only Rex's placeholder, and only when no thread was named on it.  A
/// `Shell` tab or a recorded one may hold a thread whose stream watches the
/// label, and would take the project's name for a rename of the thread.
fn launcher_may_name_window(window_id: &str, label: &str, has_owner: bool) -> bool {
    !has_owner && label.trim() != "Shell" && is_default_window_label(window_id, label)
}

/// Whether a window labelled `label` should be renamed `name`: only when
/// nobody chose its label (Rex's default) or Axel gave it (`ours`).
fn should_rename_window(window_id: &str, label: &str, name: &str, ours: &dyn Fn(&str) -> bool) -> bool {
    label != name && (is_default_window_label(window_id, label) || ours(label))
}

/// `window_id`'s label in Rex's view, `""` when it has none.
fn window_label(rex: &axel_rex::Rex, window_id: &str) -> Option<String> {
    let view = rex.view().ok()?;
    let label = view
        .get("windows")
        .and_then(|w| w.as_array())
        .into_iter()
        .flatten()
        .find(|w| w.get("window_id").and_then(|i| i.as_str()) == Some(window_id))
        .and_then(|w| w.get("label").and_then(|l| l.as_str()))
        .unwrap_or("")
        .to_string();
    Some(label)
}

/// Name `window_id` `name`, unless someone named it (see [`should_rename_window`]).
fn name_window(rex: &axel_rex::Rex, window_id: &str, name: &str, ours: &dyn Fn(&str) -> bool) {
    let Some(label) = window_label(rex, window_id) else { return };
    if should_rename_window(window_id, &label, name, ours) {
        rex.set_window_label(window_id, name).ok();
    }
}

/// Once a thread runs in this window, the window takes its title, replacing
/// the project name the launcher gave it, a default label such as Rex Rune's
/// "Shell", or the title of the thread it was named after before (a tab
/// switched to another thread).  The window is recorded as this thread's
/// first, so the other thread's stream, still watching the window, doesn't
/// take the new label for a rename.
fn name_window_after_thread(ctx: &Ctx, rex: &axel_rex::Rex, thread_id: &str, additional_defaults: &[&str]) {
    let Ok(Some(t)) = ctx.store.get_thread(thread_id) else { return };
    let Ok(Some(window)) = window_of_block(rex, &rex.env().block) else { return };
    let title = axel_tui::util::ellipsize(&t.title, 40);
    let project = std::env::current_dir().ok().as_deref().and_then(project_label);
    let dir = super::window_owner::dir();
    let before = super::window_owner::owner(&dir, &window)
        .filter(|o| o != thread_id)
        .and_then(|o| ctx.store.get_thread(&o).ok().flatten())
        .map(|o| o.title);
    let ours = |l: &str| {
        Some(l) == project.as_deref() || additional_defaults.contains(&l) || before.as_deref().is_some_and(|b| l == b.trim() || l == axel_tui::util::ellipsize(b, 40))
    };
    if super::window_owner::record(&dir, &window, thread_id).is_err() {
        return;
    }
    name_window(rex, &window, &title, &ours);
}

/// A pane showing a thread view is labelled with the thread's title.
fn label_block_with_thread(ctx: &Ctx, rex: &axel_rex::Rex, block: &str, thread_id: &str) {
    if let Ok(Some(t)) = ctx.store.get_thread(thread_id) {
        let title: String = if t.title.chars().count() > 48 { format!("{}…", t.title.chars().take(47).collect::<String>()) } else { t.title.clone() };
        rex.set_block_label(block, &title).ok();
    }
}

#[cfg(test)]
mod dock_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_thread_view_is_relaunched_whether_its_composer_is_text_or_web() {
        let t = "abc123";
        assert!(is_composer_of("4242 /Users/me/.local/bin/axel thread compose abc123", t));
        assert!(is_composer_of("4243 /Users/me/.local/bin/axel web pane abc123 --view composer", t));
        assert!(!is_composer_of("4244 /Users/me/.local/bin/axel web pane abc123 --view messages", t), "only the composer undocks the view");
        assert!(!is_composer_of("4245 /Users/me/.local/bin/axel web pane abc1234 --view composer", t), "another thread");
        assert!(!is_composer_of("4246 /Users/me/.local/bin/axel thread compose other", t));
        assert!(!is_composer_of("4247 /Users/me/.local/bin/axel thread compose abc1234", t), "a longer id isn't this one");
    }

    /// A window: the user's shell on the left, a docked thread on the right.
    fn view() -> serde_json::Value {
        json!({"windows": [
            {"window_id": "window:other", "layers": [{"kind": "tiled", "layout": {"block_id": "block:x"}, "blocks": [{"block_id": "block:x", "label": "compose"}]}]},
            {"window_id": "window:1", "layers": [
                {"kind": "tiled", "layer_id": "layer:t",
                 "layout": {"split": {"split_id": "split:root", "direction": "horizontal", "ratio": 0.4,
                    "before": {"block_id": "block:shell"},
                    "after": {"split": {"split_id": "split:dock", "direction": "vertical", "ratio": 0.85,
                        "before": {"block_id": "block:stream"}, "after": {"block_id": "block:compose"}}}}},
                 "blocks": [{"block_id": "block:shell", "label": "shell"}, {"block_id": "block:stream", "label": "Ship it"}, {"block_id": "block:compose", "label": "compose"}]},
                {"kind": "floating", "layer_id": "layer:f", "blocks": [{"block_id": "block:launcher", "label": "why not today?"}]}
            ]}
        ]})
    }

    #[test]
    fn the_dock_anchors_on_the_root_of_the_launchers_window() {
        assert_eq!(tiled_root(&view(), "block:launcher").as_deref(), Some("split:root"));
        assert_eq!(tiled_root(&view(), "block:x").as_deref(), Some("block:x"), "a window with one pane anchors on it");
        assert_eq!(tiled_root(&view(), "block:nowhere"), None);
    }

    #[test]
    fn the_split_ratio_accounts_for_each_panes_title_bar() {
        // A 40-row window, title bars of a row per pane: the conversation has
        // 0.8 of it (32 → 31 rows), the composer 0.2 (8 → 7 rows).
        let r = split_ratio_for((0.8, 31), (0.2, 7), 9).unwrap();
        // 9 rows + its title bar + a quarter row is 10.25 of 40.
        assert!((r - (1.0 - 10.25 / 40.0)).abs() < 1e-9, "{r}");
        // Shrinking back: 7 rows asks for the 0.2 it has, give or take the quarter row.
        let back = split_ratio_for((0.75, 29), (0.25, 9), 7).unwrap();
        assert!((back - (1.0 - 8.25 / 40.0)).abs() < 1e-9, "{back}");
        // Rounded to the nearest row, or down, that is exactly 9 rows, not a spare 10th.
        let rows = |ratio: f64| (1.0 - ratio) * 40.0 - 1.0;
        assert_eq!((rows(r).round(), rows(r).floor()), (9.0, 9.0));
        assert_eq!(split_ratio_for((0.5, 19), (0.5, 19), 5), None, "equal panes: can't tell rows from chrome");
        assert_eq!(split_ratio_for((0.85, 54), (0.15, 54), 4), None, "a reading from mid-resize: not trusted");
    }

    #[test]
    fn the_tokens_pane_keeps_the_reference_proportions_and_minimum_width() {
        for columns in [120, 180, 200, 400] {
            assert!((usage_keep(columns).unwrap() - 0.73).abs() < 1e-9);
        }
        assert!((usage_keep(80).unwrap() - 0.7).abs() < 1e-9);
        assert_eq!(usage_keep(74), Some(50.0 / 74.0), "both panes fit at the boundary");
        assert_eq!(usage_keep(73), None, "a narrow composer keeps its width");
        assert_eq!(usage_keep(0), None);
    }

    #[test]
    fn the_composer_finds_its_stream_and_tokens_pane_in_a_row() {
        let view = serde_json::json!({ "windows": [{ "layers": [{ "kind": "tiled",
            "blocks": [{ "block_id": "S", "label": "thread" }, { "block_id": "C", "label": "compose" }, { "block_id": "U", "label": "tokens" }],
            "layout": { "split": { "direction": "vertical", "before": { "block_id": "S" },
                "after": { "split": { "direction": "horizontal", "before": { "block_id": "C" }, "after": { "block_id": "U" } } } } } }] }] });
        assert_eq!(block_above(&view, "C").as_deref(), Some("S"));
        assert_eq!(block_beside(&view, "C", "tokens").as_deref(), Some("U"));
        assert_eq!(block_beside(&view, "C", "other"), None, "only the tokens pane");
    }

    #[test]
    fn the_usage_pane_sits_in_the_top_right_corner() {
        let [x, y, w, h] = corner_bounds(200, 50);
        assert!((w - 48.0 / 200.0).abs() < 1e-9 && (h - 10.0 / 50.0).abs() < 1e-9, "48×9 cells and a title bar");
        assert!((x + w - 0.99).abs() < 1e-9 && y < 0.05, "against the right edge, at the top");
        let [x, _, w, h] = corner_bounds(60, 12);
        assert!(w <= 0.6 && h <= 0.5 && x >= 0.0, "a small window keeps room for the rest: {w} {h}");
    }

    #[test]
    fn a_blocks_rect_comes_from_the_layout_tree() {
        let v = json!({"windows": [{"window_id": "w", "layers": [{"kind": "tiled",
            "layout": {"rect": [0, 0, 1, 1], "split": {"split_id": "s", "direction": "vertical", "ratio": 0.8,
                "before": {"rect": [0, 0, 1, 0.8], "block_id": "block:stream"},
                "after": {"rect": [0, 0.8, 1, 0.2], "block_id": "block:compose"}}},
            "blocks": [{"block_id": "block:stream"}, {"block_id": "block:compose"}]}]}]});
        assert_eq!(block_rect(&v, "block:compose"), Some([0.0, 0.8, 1.0, 0.2]));
        assert_eq!(block_rect(&v, "block:stream"), Some([0.0, 0.0, 1.0, 0.8]));
        assert_eq!(block_rect(&v, "block:nowhere"), None);
    }

    #[test]
    fn a_host_is_gone_when_nothing_listens_or_its_socket_is_gone() {
        use std::io::{Error, ErrorKind};
        assert!(host_gone(&Error::from(ErrorKind::ConnectionRefused)), "os error 61");
        assert!(host_gone(&Error::from(ErrorKind::NotFound)));
        assert!(!host_gone(&Error::from(ErrorKind::TimedOut)), "busy, not gone: don't start a second one");
        // A real socket path nobody serves.
        let path = std::env::temp_dir().join(format!("axel-gone-{}.sock", std::process::id()));
        let err = axel_acp::socket::send(&path, &axel_acp::socket::Command::Status).unwrap_err();
        assert!(host_gone(&err), "{err}");
    }

    #[test]
    fn only_a_shell_at_its_prompt_is_idle() {
        let fg = |argv0: &str, name: &str| json!({"foreground": {"argv0": argv0, "name": name}});
        assert!(is_idle_shell(&fg("-zsh", "zsh")), "a login shell at its prompt");
        assert!(is_idle_shell(&fg("/bin/bash", "bash")));
        assert!(!is_idle_shell(&fg("vim", "vim")), "something running");
        assert!(!is_idle_shell(&fg("claude", "claude")));
        assert!(!is_idle_shell(&json!({"foreground": null})));
    }

    #[test]
    fn a_docked_composer_finds_its_stream() {
        assert_eq!(block_above(&view(), "block:compose").as_deref(), Some("block:stream"));
        assert_eq!(block_above(&view(), "block:shell"), None, "side by side is not above");
    }

    #[test]
    fn typing_in_a_stream_targets_only_the_composer_below_it() {
        assert_eq!(composer_below(&view(), "block:stream").as_deref(), Some("block:compose"));
        assert_eq!(composer_below(&view(), "block:shell"), None);
        assert_eq!(composer_below(&view(), "block:x"), None);
        let row = json!({"windows": [{"layers": [{"kind": "tiled",
            "blocks": [{"block_id": "S", "label": "thread"}, {"block_id": "C", "label": "compose"}, {"block_id": "U", "label": "tokens"}],
            "layout": {"split": {"direction": "vertical", "before": {"block_id": "S"},
                "after": {"split": {"direction": "horizontal", "before": {"block_id": "C"}, "after": {"block_id": "U"}}}}}
        }]}]});
        assert_eq!(composer_below(&row, "S").as_deref(), Some("C"));
        assert_eq!(composer_below(&row, "U"), None);
    }

    #[test]
    fn a_floating_stream_routes_input_to_its_own_composer() {
        let mut view = view();
        view["windows"][1]["layers"].as_array_mut().unwrap().push(json!({
            "kind": "floating",
            "blocks": [
                {"block_id": "float-stream", "label": "Floating thread"},
                {"block_id": "float-compose", "label": "compose"},
                {"block_id": "float-tokens", "label": "tokens"}
            ],
            "layout": {"split": {
                "direction": "vertical", "before": {"block_id": "float-stream"},
                "after": {"split": {
                    "direction": "horizontal",
                    "before": {"block_id": "float-compose"}, "after": {"block_id": "float-tokens"}
                }}
            }}
        }));
        assert_eq!(composer_below(&view, "float-stream").as_deref(), Some("float-compose"));
        assert_eq!(composer_below(&view, "block:stream").as_deref(), Some("block:compose"));
        assert_eq!(composer_below(&view, "block:launcher"), None);
    }
}

#[cfg(test)]
mod window_name_tests {
    use super::*;

    #[test]
    fn only_rex_placeholder_names_count_as_unnamed() {
        let id = "window:01a192a4-39aa-7971-9146-3a8b7ca9480b";
        assert!(is_default_window_label(id, "Window 7ca9480b"));
        assert!(is_default_window_label(id, ""));
        assert!(!is_default_window_label(id, "Window 1b574bf3"), "another window's placeholder is a name");
        assert!(!is_default_window_label(id, "api work"));
        assert_eq!(project_label(std::path::Path::new("/Users/ludo/Coding/axel")).as_deref(), Some("axel"));
    }

    #[test]
    fn shell_is_a_default_window_label() {
        let id = "window:01a192a4-39aa-7971-9146-3a8b7ca9480b";
        assert!(is_default_window_label(id, "Shell"));
        assert!(!is_default_window_label(id, "Shell work"), "only the exact default");
    }

    #[test]
    fn a_tab_showing_one_thread_takes_the_next_threads_title() {
        let id = "window:01a192a4-39aa-7971-9146-3a8b7ca9480b";
        let a = "add retries to the webhook sender, then ask @opus for a review";
        let a_tab = axel_tui::util::ellipsize(a, 40);
        let owners = |l: &str| l == a_tab || l == a; // the recorded owner is A
        assert!(should_rename_window(id, &a_tab, "fix flaky login", &owners));
        assert!(should_rename_window(id, "Shell", "fix flaky login", &owners));
        assert!(!should_rename_window(id, "fix flaky login", "fix flaky login", &owners), "already named");
    }

    #[test]
    fn the_launcher_names_only_windows_no_thread_may_be_watching() {
        let id = "window:01a192a4-39aa-7971-9146-3a8b7ca9480b";
        assert!(launcher_may_name_window(id, "Window 7ca9480b", false));
        assert!(!launcher_may_name_window(id, "Shell", false), "a Shell tab may hold a thread docked before");
        assert!(!launcher_may_name_window(id, "Window 7ca9480b", true), "a thread was named on it");
    }

    #[test]
    fn a_typed_window_name_is_kept() {
        let id = "window:01a192a4-39aa-7971-9146-3a8b7ca9480b";
        // `api work` may be some other thread's title, but not this window's owner's.
        assert!(!should_rename_window(id, "api work", "fix flaky login", &|l| l == "first thread"));
    }

    #[test]
    fn a_window_renamed_in_rex_renames_its_thread() {
        // A real line from `rex events --json`.
        let w = "window:01a1acec-19d4-704a-b377-cae3ed3ac66d";
        let line = format!(
            r#"{{"type":"session_event","payload":{{"session_id":"session:x","event":{{"type":"window_label_changed","payload":{{"window_id":"{w}","label":"renamed by hand"}}}}}}}}"#
        );
        assert_eq!(window_label_event(&line, w).as_deref(), Some("renamed by hand"));
        assert_eq!(window_label_event(&line, "window:other"), None, "another window's rename");
        let other = r#"{"type":"session_event","payload":{"session_id":"session:x","event":{"type":"session_view_changed","payload":{}}}}"#;
        assert_eq!(window_label_event(other, w), None);
        assert_eq!(window_label_event("not json", w), None);

    }

    #[test]
    fn default_labels_never_rename_a_thread() {
        let w = "window:01a1acec-19d4-704a-b377-cae3ed3ac66d";
        let title = "add retries to the webhook sender, then ask @opus for a review";
        let me = Some("thread-a");
        assert!(label_renames_thread("webhook retries", w, "thread-a", title, me));
        assert!(!label_renames_thread(title, w, "thread-a", title, me), "the title itself");
        assert!(!label_renames_thread(&axel_tui::util::ellipsize(title, 40), w, "thread-a", title, me), "the title as Axel puts it on the tab");
        assert!(!label_renames_thread("Window ed3ac66d", w, "thread-a", title, me), "Rex's placeholder");
        assert!(!label_renames_thread("Shell", w, "thread-a", title, me));
        assert!(!label_renames_thread("  ", w, "thread-a", title, me));
    }

    #[test]
    fn only_the_windows_owner_follows_a_rename() {
        let w = "window:01a1acec-19d4-704a-b377-cae3ed3ac66d";
        // B docked over A (even with the same title): A's watcher sees B's name, then a typed one.
        assert!(!label_renames_thread("same title", w, "thread-a", "same title", Some("thread-b")));
        assert!(!label_renames_thread("renamed", w, "thread-a", "same title", Some("thread-b")));
        assert!(label_renames_thread("renamed", w, "thread-b", "same title", Some("thread-b")));
    }

    #[test]
    fn an_unrecorded_window_keeps_todays_rule() {
        let w = "window:01a1acec-19d4-704a-b377-cae3ed3ac66d";
        assert!(label_renames_thread("renamed", w, "thread-a", "old title", None));
    }
}
