//! Thread view state machine. Pure: holds a [`ThreadData`] snapshot plus the
//! timeline cursor, fold state and composer; consumes [`KeyEvent`]s and
//! produces [`ThreadAction`]s. Rendering lives in `view::thread_view`.

use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use std::path::PathBuf;

use axel_acp::socket::SkillRef;
use axel_i18n::t;

use crate::attach::parse_dropped_paths;
use crate::clipboard::{Clip, Clipboard};
use crate::input::TextInput;
use crate::model::{ItemBody, ItemKind, ItemStatus, RuntimeMode, ThreadData, ThreadItem};

/// Prompts sent from this view kept for ↑ history: the store holds the rest,
/// and the thread view reads its newest 500 items anyway.
const SENT_HISTORY_MAX: usize = 500;

/// Command sent to a managed session's host (mirrors `axel_acp::socket::Command`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendCommand {
    /// While a turn runs the host sends the prompt into it (the agent reads it
    /// at its next step) or, when the harness can't take it, queues it;
    /// `steer` instead interrupts the running turn and starts this one.
    Prompt { text: String, attachments: Vec<PathBuf>, steer: bool, skills: Vec<SkillRef> },
    /// Send a queued prompt now (into the running turn, or interrupting it).
    Steer { item_id: String },
    /// Withdraw a prompt the agent hasn't read yet.
    Dequeue { item_id: String },
    /// Change the text of a prompt the agent hasn't read yet.
    Edit { item_id: String, text: String, skills: Vec<SkillRef> },
    /// Switch the session's runtime mode.
    SetMode { mode: RuntimeMode },
    Cancel,
    Answer { item_id: String, option_id: String },
}

/// The option id that answers a multi-select question with `ids`, as the
/// host decodes it (`answer:multi:<JSON array>`, `docs/CONTRACTS.md`).
pub(crate) fn multi_answer_id(ids: &[&str]) -> String {
    format!("answer:multi:{}", serde_json::to_string(ids).expect("a list of strings serializes"))
}

/// Reply from a managed session's host (mirrors `axel_acp::socket::Reply`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendReply {
    Ok,
    /// The prompt waits behind the running turn as this pending item.
    Queued { item_id: String },
    /// The prompt went into the running turn as this pending item, read at
    /// the agent's next step.
    Steering { item_id: String },
    Status { state: String, turn: i64, pending: usize },
    Error { message: String },
}

/// A grouped timeline entry: one item, or a run of consecutive tool calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Item(usize),
    /// Indices into the items vec, in order.
    Fold(Vec<usize>),
}

/// Group items into timeline entries: `TurnEnd` is dropped (unless it
/// carries the turn's change line) and every run of consecutive `ToolCall`
/// items becomes one [`Entry::Fold`].
impl Entry {
    /// The same entry of a slice that starts `by` items into the whole.
    fn offset(self, by: usize) -> Entry {
        match self {
            Entry::Item(i) => Entry::Item(i + by),
            Entry::Fold(v) => Entry::Fold(v.into_iter().map(|i| i + by).collect()),
        }
    }
}

pub fn group_items(items: &[ThreadItem]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut run: Vec<usize> = Vec::new();
    for (i, it) in items.iter().enumerate() {
        if it.kind == ItemKind::ToolCall {
            run.push(i);
            continue;
        }
        if !run.is_empty() {
            out.push(Entry::Fold(std::mem::take(&mut run)));
        }
        if it.kind != ItemKind::TurnEnd || matches!(it.body, ItemBody::Changes { .. }) {
            out.push(Entry::Item(i));
        }
    }
    if !run.is_empty() {
        out.push(Entry::Fold(run));
    }
    out
}

/// What a visible timeline row is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// User/assistant/error/answer prose.
    Prose(usize),
    /// Permission/question card (pending or resolved).
    Choice(usize),
    /// Folded or expanded thought.
    Thought(usize),
    /// Collapsed run of tool calls.
    Fold(Vec<usize>),
    /// One tool call inside an expanded fold; `expanded` shows its output head.
    Tool { idx: usize, fold_first: usize },
    /// The change line under a turn: files, lines added and removed.
    Changes(usize),
    /// What a decluttered thread holds back between two rows it shows
    /// (RFD 0008): hidden messages and tool calls, as one line.  `after` is
    /// the last item shown before them, `None` at the top of the window.
    Quiet { after: Option<usize>, idxs: Vec<usize> },
}

impl Row {
    /// Stable identity used to keep the cursor across refreshes.
    pub fn key(&self, items: &[ThreadItem]) -> String {
        match self {
            Row::Prose(i) | Row::Choice(i) | Row::Thought(i) | Row::Tool { idx: i, .. } | Row::Changes(i) => items[*i].id.clone(),
            Row::Fold(v) => format!("fold:{}", items[v[0]].id),
            Row::Quiet { after, .. } => quiet_key(items, *after),
        }
    }
}

/// The key of the held-back stretch after item `after`.  By what it follows,
/// not what it holds: it grows while agents work, and its first item leaves
/// the window sooner or later.
fn quiet_key(items: &[ThreadItem], after: Option<usize>) -> String {
    format!("quiet:{}", quiet_anchor(items, after))
}

/// What names a held-back stretch outside this process (a link, a command):
/// the id of the item it follows, or `top`.
pub fn quiet_anchor(items: &[ThreadItem], after: Option<usize>) -> &str {
    after.map_or("top", |i| items[i].id.as_str())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Timeline,
    Composer,
    /// Chip selection in the composer (only while attachments exist).
    Attachments,
    /// Selection in the queued-messages strip (only while messages are queued).
    Queue,
}

/// What the last [`ThreadAction::Send`] was, so its reply can be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InFlight {
    Prompt { session_id: String, text: String, composer_text: String, attachments: Vec<PathBuf>, pin: Option<ComposerTarget>, skills: Vec<SkillRef> },
    Dequeue { text: String },
    /// An edit of a not-yet-read prompt.
    Edit { item_id: String, text: String, skills: Vec<SkillRef> },
    Other,
}

/// A prompt whose send reported a failure, so its text went back to the
/// composer.  The report can be wrong: a host that answers late, or after an
/// error of its own, has the message all the same.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Returned {
    text: String,
    composer_text: String,
    attachments: Vec<PathBuf>,
    /// The owner's messages on the thread when the send failed.
    known: HashSet<String>,
}

/// Whether `it` is a message the owner wrote.
fn is_own_message(it: &ThreadItem) -> bool {
    it.kind == ItemKind::UserMessage && it.agent.is_none() && it.author.is_none()
}

/// Whether `it` is a prompt waiting behind a running turn.
pub fn is_queued(it: &ThreadItem) -> bool {
    it.kind == ItemKind::UserMessage && it.status == Some(ItemStatus::Pending)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadAction {
    None,
    Quit,
    /// Esc with an empty composer: back to the dashboard.
    Back,
    OpenLog(String),
    Send { session_id: String, cmd: SendCommand },
    Summon { thread_id: String, agent: String, text: String, attachments: Vec<PathBuf>, skills: Vec<SkillRef> },
    /// Ctrl+D: the thread controls (reset, move, settle, archive, stop, rename).
    Manage,
    /// Ctrl+T: a floating shell in the thread's workspace.
    OpenTerminal,
    /// Ctrl+P: the system file manager at the current worktree or project.
    OpenDirectory,
    /// An owner command, never forwarded to the selected agent.
    StartSwarm { command: String },
    /// Ctrl+O: switch declutter on or off for the thread (RFD 0008).
    Declutter(bool),
}

/// Where composer text goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dispatch {
    Prompt { session_id: String, text: String },
    Summon { agent: String, text: String },
    /// Nothing live and no agent has ever been on the thread.
    NoTarget,
}

/// The implicit recipient captured when a draft starts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ComposerTarget {
    pub agent: String,
    pub session_id: Option<String>,
}

impl ComposerTarget {
    pub fn implicit(data: &ThreadData) -> Option<Self> {
        if let Some(session) = reply_target(data) {
            return Some(Self { agent: session.agent_name.clone(), session_id: Some(session.id.clone()) });
        }
        data.last_agent_name.clone().map(|agent| Self { agent, session_id: None })
    }

    fn session<'a>(&self, data: &'a ThreadData) -> Option<&'a crate::model::LiveSession> {
        let mut matches = data.live_sessions.iter().filter(|s| s.managed && s.agent_name.eq_ignore_ascii_case(&self.agent));
        let first = matches.next()?;
        match self.session_id.as_deref() {
            Some(id) if first.id != id => matches.find(|s| s.id == id).or(Some(first)),
            _ => Some(first),
        }
    }
}

/// Decide what `text` typed in the composer should do.
///
/// `@name …` goes to that agent's live **managed** session on this thread as a
/// prompt; when the agent has no such session it is summoned with it.  Either
/// way the text goes as typed, mention included, so the thread shows who was
/// asked (a bare `@name` summons it with nothing to do yet).  Without a
/// mention it goes to the live managed session whose agent replied last.
pub fn dispatch(text: &str, data: &ThreadData) -> Dispatch {
    dispatch_pinned(text, data, None)
}

/// Resolve an explicit leading mention, if the draft has one.
pub fn dispatch_mention(text: &str, data: &ThreadData) -> Option<Dispatch> {
    let text = text.trim();
    let rest = text.strip_prefix('@')?;
    let (name, rest) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    // A live session takes `@agent@host` the same way it takes `@agent`.
    let agent = name.split_once('@').map_or(name, |(a, _)| a);
    if let Some(s) = data.live_sessions.iter().find(|s| s.managed && s.agent_name.eq_ignore_ascii_case(agent)) {
        return Some(Dispatch::Prompt { session_id: s.id.clone(), text: text.to_string() });
    }
    let text = if rest.is_empty() { String::new() } else { text.to_string() };
    Some(Dispatch::Summon { agent: name.to_string(), text })
}

pub fn dispatch_pinned(text: &str, data: &ThreadData, pin: Option<&ComposerTarget>) -> Dispatch {
    if let Some(dispatch) = dispatch_mention(text, data) {
        return dispatch;
    }
    let text = text.trim();
    if let Some(pin) = pin {
        return match pin.session(data) {
            Some(s) => Dispatch::Prompt { session_id: s.id.clone(), text: text.to_string() },
            None => Dispatch::Summon { agent: pin.agent.clone(), text: text.to_string() },
        };
    }
    if let Some(s) = reply_target(data) {
        return Dispatch::Prompt { session_id: s.id.clone(), text: text.to_string() };
    }
    match &data.last_agent_name {
        Some(agent) => Dispatch::Summon { agent: agent.clone(), text: text.to_string() },
        None => Dispatch::NoTarget,
    }
}

/// The live managed session a message without a mention goes to: the one
/// whose agent replied most recently, else the newest (the list is newest first).
pub fn reply_target(data: &ThreadData) -> Option<&crate::model::LiveSession> {
    data.live_sessions.iter().filter(|s| s.managed).fold(None, |best: Option<&crate::model::LiveSession>, s| match best {
        Some(b) if b.last_reply_at >= s.last_reply_at => Some(b),
        _ => Some(s),
    })
}

/// Who `text` would reach, as the composer shows it: the agent's name, with
/// `+` when it would be summoned onto the thread.
pub fn target_label(text: &str, data: &ThreadData) -> Option<String> {
    target_label_pinned(text, data, None)
}

fn target_label_pinned(text: &str, data: &ThreadData, pin: Option<&ComposerTarget>) -> Option<String> {
    if text.split_whitespace().next() == Some("/swarm") {
        return Some("swarm".into());
    }
    match dispatch_pinned(text, data, pin) {
        Dispatch::Prompt { session_id, .. } => data.live_sessions.iter().find(|s| s.id == session_id).map(|s| s.agent_name.to_lowercase()),
        Dispatch::Summon { agent, .. } => Some(format!("+{}", agent.to_lowercase())),
        Dispatch::NoTarget => None,
    }
}

#[derive(Clone, Debug)]
pub struct ThreadView {
    pub thread_id: String,
    pub data: ThreadData,
    pub focus: Focus,
    /// Cursor over `rows()`.
    pub cursor: usize,
    /// Pin the cursor to the newest row while items arrive.
    pub follow: bool,
    /// Item ids of folds (first tool id) and thoughts that are expanded.
    pub expanded: HashSet<String>,
    /// Tool ids whose output head is shown.
    pub expanded_tools: HashSet<String>,
    /// Highlighted option per pending choice item id.
    pub choice_sel: HashMap<String, usize>,
    /// Checked options for pending multiple-choice questions.
    pub choice_checked: HashMap<String, HashSet<String>>,
    pub composer: TextInput,
    /// Files dropped onto the composer, sent with the next message.
    pub attachments: Vec<PathBuf>,
    draft_pin: Option<ComposerTarget>,
    /// Selected chip while `focus == Attachments`.
    pub attach_sel: usize,
    /// Dim status line under the composer (`sending…`, errors).
    pub status: Option<String>,
    /// The status reports a failure (shown in red); set with it, by
    /// [`Self::set_status`] and [`Self::set_error`].
    pub status_is_error: bool,
    /// Set while a send is in flight to block double submits.
    pub sending: bool,
    /// Selected row while `focus == Queue`.
    pub queue_sel: usize,
    /// Prompts sent from this view, oldest first (history before the store catches up).
    sent: Vec<(String, Vec<SkillRef>)>,
    /// ↑/↓ history browsing: index into `history()` and the draft it replaced.
    hist_pos: Option<usize>,
    hist_draft: (String, Vec<SkillRef>),
    /// Text columns last reported by the terminal layout.
    composer_width: usize,
    in_flight: Option<InFlight>,
    /// The last prompt given back to the composer after a failed send, until
    /// it is sent again or turns up on the thread.
    returned: Option<Returned>,
    /// The not-yet-read prompt the composer is editing (its item id): Enter
    /// saves it in place, Esc leaves it as it was.
    pub editing: Option<String>,
    /// Composer-only pane (the timeline streams in the pane above): Tab skips
    /// the timeline and pending approvals are answered from the composer.
    pub compose_only: bool,
    /// A newer Axel worth updating to (its version), from the background
    /// check; shown in the footer, independent of draft and send status.
    pub update_hint: Option<String>,
    /// Agent suggestions for the `@name` being typed in the composer.
    pub mention: crate::mention::MentionMenu,
    pub(crate) slash: crate::slash::SlashMenu,
    /// Workspace files for the word being typed (Ctrl+G, or Tab on a path).
    pub(crate) files: crate::files::FileMenu,
    /// What Ctrl+V reads, and where a pasted image is staged.
    pub(crate) clipboard: Clipboard,
    /// When the draft's staged images last had their lease refreshed.
    held_at: Option<std::time::Instant>,
}

/// How often a draft refreshes the lease of its staged images; far below
/// the week `axel gc` waits.
const HOLD_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

impl ThreadView {
    pub fn new(thread_id: &str, data: ThreadData) -> Self {
        let mut v = Self {
            thread_id: thread_id.to_string(),
            data,
            focus: Focus::Composer,
            cursor: 0,
            follow: true,
            expanded: HashSet::new(),
            expanded_tools: HashSet::new(),
            choice_sel: HashMap::new(),
            choice_checked: HashMap::new(),
            composer: TextInput::new(),
            attachments: Vec::new(),
            draft_pin: None,
            attach_sel: 0,
            status: None,
            status_is_error: false,
            sending: false,
            queue_sel: 0,
            sent: Vec::new(),
            hist_pos: None,
            hist_draft: Default::default(),
            composer_width: usize::MAX,
            in_flight: None,
            returned: None,
            editing: None,
            compose_only: false,
            update_hint: None,
            mention: crate::mention::MentionMenu::default(),
            slash: crate::slash::SlashMenu::default(),
            files: crate::files::FileMenu::default(),
            clipboard: Clipboard::detect(),
            held_at: None,
        };
        v.cursor = v.rows().len().saturating_sub(1);
        v
    }

    pub(crate) fn set_composer_width(&mut self, width: u16) {
        // The prompt glyph and its space take the first two columns.
        self.composer_width = usize::from(width.saturating_sub(2)).max(1);
    }

    /// Replace the snapshot. Keeps the cursor on the same row key unless following.
    pub fn set_data(&mut self, data: ThreadData) {
        let old_rows = self.rows();
        let key = old_rows.get(self.cursor).map(|r| r.key(&self.data.items));
        self.data = data;
        self.choice_checked.retain(|id,checked| {
            let Some(it)=self.data.items.iter().find(|it|&it.id==id && it.status==Some(ItemStatus::Pending)) else {return false};
            let ItemBody::Choice {options,multiple:Some(_),..}=&it.body else {return false};
            checked.retain(|id|options.iter().any(|o|&o.id==id));
            true
        });
        // The message being edited was read (or withdrawn) meanwhile: the edit
        // ends, and what was typed stays in the composer, to send as it is.
        if let Some(id) = &self.editing
            && !self.data.items.iter().any(|it| it.id == *id && is_queued(it))
        {
            self.editing = None;
            self.set_status(t!("the agent read it before you saved · your text stays: Enter sends it as a new message"));
        }
        self.drop_returned_if_sent();
        if self.draft_empty() {
            self.draft_pin = None;
        }
        self.clamp_queue_sel();
        let rows = self.rows();
        if self.follow {
            self.cursor = rows.len().saturating_sub(1);
        } else {
            self.cursor = key
                .and_then(|k| rows.iter().position(|r| r.key(&self.data.items) == k))
                .unwrap_or_else(|| self.cursor.min(rows.len().saturating_sub(1)));
        }
    }

    /// A send that reported a failure got through after all: its message is
    /// on the thread, so the composer drops the copy it was given back.
    /// Text edited since then is a new draft and stays.
    fn drop_returned_if_sent(&mut self) {
        let Some(r) = &self.returned else { return };
        let arrived = self.data.items.iter().any(|it| {
            is_own_message(it) && !r.known.contains(&it.id) && matches!(&it.body, ItemBody::Text(t) if t.trim() == r.text.trim())
        });
        if !arrived {
            return;
        }
        let r = self.returned.take().expect("checked above");
        if self.composer.text() != r.composer_text {
            return;
        }
        self.composer.clear();
        if self.attachments == r.attachments {
            self.attachments.clear();
        }
        self.set_status(t!("sent"));
    }

    /// Visible rows derived from the items, the fold state and declutter.
    pub fn rows(&self) -> Vec<Row> {
        let items = &self.data.items;
        if !self.data.declutter {
            return self.rows_of(&group_items(items));
        }
        // Decluttered: runs of shown items draw as ever, and the work
        // between two of them is one quiet line.
        let shown = crate::declutter::shown(&self.data);
        let mut rows = Vec::new();
        let mut after: Option<usize> = None;
        let mut i = 0;
        while i < items.len() {
            let start = i;
            while i < items.len() && shown[i] == shown[start] {
                i += 1;
            }
            let drawn = |range: std::ops::Range<usize>| {
                self.rows_of(&group_items(&items[range.clone()]).into_iter().map(|e| e.offset(range.start)).collect::<Vec<_>>())
            };
            if shown[start] {
                let run = drawn(start..i);
                // Shown items that draw nothing (a turn's end) don't split the
                // work around them: it stays one stretch, after the same row.
                if !run.is_empty() {
                    after = Some(i - 1);
                }
                rows.extend(run);
            } else if self.expanded.contains(&quiet_key(items, after)) {
                // Opened in place (Space on its line): the work itself.
                rows.extend(drawn(start..i));
            } else {
                let idxs: Vec<usize> = (start..i).filter(|&k| crate::declutter::counts(&items[k])).collect();
                match rows.last_mut() {
                    Some(Row::Quiet { idxs: held, .. }) => held.extend(idxs),
                    _ if idxs.is_empty() => {}
                    _ => rows.push(Row::Quiet { after, idxs }),
                }
            }
        }
        rows
    }

    /// The rows `entries` draw as.
    fn rows_of(&self, entries: &[Entry]) -> Vec<Row> {
        let items = &self.data.items;
        let mut rows = Vec::new();
        for e in entries {
            match e {
                Entry::Item(i) => match items[*i].kind {
                    ItemKind::Permission | ItemKind::Question => rows.push(Row::Choice(*i)),
                    ItemKind::Thought => rows.push(Row::Thought(*i)),
                    ItemKind::TurnEnd if matches!(items[*i].body, ItemBody::Changes { .. }) => rows.push(Row::Changes(*i)),
                    ItemKind::ToolCall | ItemKind::TurnEnd => {}
                    // Queued prompts live in the strip above the composer.
                    _ if is_queued(&items[*i]) => {}
                    _ => rows.push(Row::Prose(*i)),
                },
                Entry::Fold(v) => {
                    let first = v[0];
                    if self.expanded.contains(&items[first].id) {
                        for &idx in v {
                            rows.push(Row::Tool { idx, fold_first: first });
                        }
                    } else {
                        rows.push(Row::Fold(v.clone()));
                    }
                }
            }
        }
        rows
    }

    /// Whether a decluttered thread hides the item right before `i` (turn
    /// ends aside): the row above `i` is then an activity line.
    pub fn follows_hidden(&self, i: usize) -> bool {
        if !self.data.declutter {
            return false;
        }
        let Some(prev) = self.data.items[..i].iter().rposition(|it| it.kind != ItemKind::TurnEnd) else { return false };
        !crate::declutter::shown(&self.data)[prev]
    }

    /// What declutter holds back right now: the quiet lines, summed.
    pub fn hidden(&self) -> crate::declutter::Quiet {
        let idxs: Vec<usize> = self
            .rows()
            .into_iter()
            .flat_map(|r| match r {
                Row::Quiet { idxs, .. } => idxs,
                _ => Vec::new(),
            })
            .collect();
        crate::declutter::quiet(&self.data, &idxs)
    }

    /// The newest stretch declutter holds back: where it sits, and each
    /// agent's activity in it.  What the thread controls' declutter step shows.
    pub fn activity(&self) -> Option<(String, crate::declutter::Quiet)> {
        self.rows().into_iter().rev().find_map(|r| match r {
            Row::Quiet { after, idxs } => Some((quiet_anchor(&self.data.items, after).to_string(), crate::declutter::quiet(&self.data, &idxs))),
            _ => None,
        })
    }

    /// The items declutter holds back of `agent` in the stretch named
    /// `anchor` (see [`quiet_anchor`]): its work there and what it was sent,
    /// whether or not the thread is decluttered right now.  Empty when the
    /// stretch has left the window.
    pub fn held_back(data: &ThreadData, anchor: &str, agent: &str) -> Vec<ThreadItem> {
        let mut data = data.clone();
        data.declutter = true;
        let view = ThreadView::new(&data.thread_id.clone(), data);
        let items = &view.data.items;
        let Some((first, last)) = view.rows().into_iter().find_map(|r| match r {
            Row::Quiet { after, idxs } if quiet_anchor(items, after) == anchor => Some((*idxs.first()?, *idxs.last()?)),
            _ => None,
        }) else {
            return Vec::new();
        };
        let shown = crate::declutter::shown(&view.data);
        (first..=last).filter(|&i| !shown[i] && crate::declutter::is_work_of(&items[i], agent)).map(|i| items[i].clone()).collect()
    }

    /// Ctrl+O: switch declutter.  The rows change at once; the store, which
    /// the stream pane reads, follows through the action.
    fn toggle_declutter(&mut self) -> ThreadAction {
        let key = self.current_row().map(|r| r.key(&self.data.items));
        let on = !self.data.declutter;
        self.data.declutter = on;
        let rows = self.rows();
        let last = rows.len().saturating_sub(1);
        self.cursor = if self.follow { last } else { key.and_then(|k| rows.iter().position(|r| r.key(&self.data.items) == k)).unwrap_or(last).min(last) };
        self.set_status(if on { t!("declutter on · ^O shows everything") } else { t!("declutter off") });
        ThreadAction::Declutter(on)
    }

    /// Indices of queued prompts, oldest first.
    pub fn queued(&self) -> Vec<usize> {
        self.data.items.iter().enumerate().filter(|(_, it)| is_queued(it)).map(|(i, _)| i).collect()
    }

    fn clamp_queue_sel(&mut self) {
        let n = self.queued().len();
        self.queue_sel = self.queue_sel.min(n.saturating_sub(1));
        if n == 0 && self.focus == Focus::Queue {
            self.focus = Focus::Composer;
        }
    }

    /// Whether a permission/question is waiting for an answer.  Sending a message
    /// then declines it and redirects the agent (t3code's behaviour): the
    /// prompt goes out as a steer, and the host's cancel rejects the request.
    pub fn awaiting_answer(&self) -> bool {
        self.data.items.iter().any(|it| matches!(it.kind, ItemKind::Permission | ItemKind::Question) && it.status == Some(ItemStatus::Pending))
    }

    /// The first pending permission/question, as an item index.
    pub fn pending_choice(&self) -> Option<usize> {
        self.data
            .items
            .iter()
            .position(|it| matches!(it.kind, ItemKind::Permission | ItemKind::Question) && it.status == Some(ItemStatus::Pending))
    }

    /// Keys for the composer-only pane.  With an empty composer and a pending
    /// approval, ↑/↓ pick an option, Enter or a digit answers; typing still
    /// declines and redirects.  Everything else is the normal composer.
    pub fn handle_compose_key(&mut self, key: KeyEvent) -> ThreadAction {
        if self.focus == Focus::Timeline {
            self.focus = Focus::Composer;
        }
        if self.focus == Focus::Composer
            && self.composer.is_empty()
            && self.attachments.is_empty()
            && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
            && let Some(i) = self.pending_choice()
        {
            let n = match &self.data.items[i].body {
                ItemBody::Choice { options, .. } => options.len(),
                _ => 0,
            };
            let id = self.data.items[i].id.clone();
            let cur = self.choice_index(&id);
            match key.code {
                KeyCode::Up => {
                    self.choice_sel.insert(id, cur.saturating_sub(1));
                    return ThreadAction::None;
                }
                KeyCode::Down => {
                    self.choice_sel.insert(id, (cur + 1).min(n.saturating_sub(1)));
                    return ThreadAction::None;
                }
                KeyCode::Char(' ') if matches!(self.data.items[i].body, ItemBody::Choice {multiple:Some(_),..}) => {
                    self.toggle_choice(i); return ThreadAction::None;
                }
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => return self.answer(i),
                KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                    let k = c as usize - '1' as usize;
                    if k < n {
                        self.choice_sel.insert(id, k);
                        if matches!(self.data.items[i].body, ItemBody::Choice {multiple:Some(_),..}) {
                            self.toggle_choice(i); return ThreadAction::None;
                        }
                        return self.answer(i);
                    }
                    return ThreadAction::None;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => ThreadAction::Manage,
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => ThreadAction::OpenTerminal,
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => ThreadAction::OpenDirectory,
            // ^L: show or minimize the session log of the agent you talk to.
            KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => match self.mode_session() {
                Some(s) => ThreadAction::OpenLog(s.id.clone()),
                None => {
                    self.set_status(t!("no agent session to show"));
                    ThreadAction::None
                }
            },
            // No timeline here: the pane above scrolls natively.
            KeyCode::PageUp | KeyCode::PageDown => ThreadAction::None,
            _ => self.handle_key(key),
        }
    }

    /// Whether an agent is actively working (not parked on a permission).
    pub fn is_working(&self) -> bool {
        self.data.agents.iter().any(|(_, _, st)| *st == crate::model::StatusState::Working)
    }

    /// Whether an agent on the thread is mid-turn (a send would be queued).
    pub fn is_busy(&self) -> bool {
        self.data.agents.iter().any(|(_, _, st)| matches!(st, crate::model::StatusState::Working | crate::model::StatusState::Blocked))
    }

    /// The owner's previous prompts on this thread, oldest first, without duplicates
    /// (the latest occurrence wins).
    pub fn history(&self) -> Vec<String> {
        self.history_entries().into_iter().map(|(text, _)| text).collect()
    }

    fn history_entries(&self) -> Vec<(String, Vec<SkillRef>)> {
        let stored = self.data.items.iter().filter(|it| is_own_message(it)).filter_map(|it| match &it.body {
            ItemBody::Text(t) if !t.trim().is_empty() => Some((t.trim().to_string(), it.skills.clone())),
            _ => None,
        });
        let mut out: Vec<(String, Vec<SkillRef>)> = Vec::new();
        for (text, skills) in stored.chain(self.sent.iter().cloned()) {
            out.retain(|(old, _)| old != &text);
            out.push((text, skills));
        }
        out
    }

    /// ↑ (older) / ↓ (newer) through `history()`; past the newest restores the draft.
    fn history_step(&mut self, older: bool) {
        let hist = self.history_entries();
        if hist.is_empty() {
            return;
        }
        let next = match (self.hist_pos, older) {
            (None, true) => {
                self.hist_draft = (self.composer.text(), self.composer.skills().to_vec());
                Some(hist.len() - 1)
            }
            (None, false) => return,
            (Some(p), true) => Some(p.saturating_sub(1)),
            (Some(p), false) if p + 1 < hist.len() => Some(p + 1),
            (Some(_), false) => None,
        };
        self.hist_pos = next;
        let (text, skills) = next.map_or_else(|| std::mem::take(&mut self.hist_draft), |p| hist[p].clone());
        self.composer.set_text_with_skills(&text, skills);
    }

    pub fn current_row(&self) -> Option<Row> {
        self.rows().into_iter().nth(self.cursor)
    }

    pub fn is_expanded(&self, item_id: &str) -> bool {
        self.expanded.contains(item_id)
    }

    pub fn is_tool_expanded(&self, item_id: &str) -> bool {
        self.expanded_tools.contains(item_id)
    }

    /// Highlighted option index of a choice item.
    pub fn choice_index(&self, item_id: &str) -> usize {
        self.choice_sel.get(item_id).copied().unwrap_or(0)
    }

    /// Whether any session of the thread is live (drives the poll rate).
    pub fn is_live(&self) -> bool {
        !self.data.live_sessions.is_empty()
    }

    /// Session to open the raw log of: the item under the cursor, else the latest live one.
    pub fn log_target(&self) -> Option<String> {
        let from_cursor = self.current_row().map(|r| match r {
            Row::Prose(i) | Row::Choice(i) | Row::Thought(i) | Row::Tool { idx: i, .. } | Row::Changes(i) => self.data.items[i].session_id.clone(),
            Row::Fold(v) => self.data.items[v[0]].session_id.clone(),
            Row::Quiet { idxs, .. } => idxs.first().map(|i| self.data.items[*i].session_id.clone()).unwrap_or_default(),
        });
        from_cursor.filter(|s| !s.is_empty()).or_else(|| self.data.live_sessions.first().map(|s| s.id.clone()))
    }

    pub fn set_status(&mut self, s: impl Into<String>) {
        self.status = Some(s.into());
        self.status_is_error = false;
    }

    /// A status that reports a failure: the footer shows it in red.
    pub fn set_error(&mut self, s: impl Into<String>) {
        self.status = Some(s.into());
        self.status_is_error = true;
    }

    /// Called by the app with the host's reply to the last send.
    pub fn on_reply(&mut self, reply: Result<SendReply, String>) {
        let was_empty = self.draft_empty();
        self.sending = false;
        let in_flight = self.in_flight.take();
        let failed = matches!(reply, Err(_) | Ok(SendReply::Error { .. }));
        match (&in_flight, &reply) {
            // Show the queued prompt right away; the next refresh brings the stored item.
            (Some(InFlight::Prompt { session_id, text, attachments, skills, .. }), Ok(SendReply::Queued { item_id } | SendReply::Steering { item_id }))
                if !self.data.items.iter().any(|it| it.id == *item_id) => {
                    let steering = matches!(reply, Ok(SendReply::Steering { .. }));
                    self.data.items.push(ThreadItem {
                        id: item_id.clone(),
                        session_id: session_id.clone(),
                        agent: None,
                        author: None,
                        seq: i64::MAX,
                        turn: 0,
                        at_ms: self.data.items.last().map(|l| l.at_ms).unwrap_or(0),
                        kind: ItemKind::UserMessage,
                        status: Some(ItemStatus::Pending),
                        body: ItemBody::Text(text.clone()),
                        attachments: attachments.clone(),
                        relay_to: None,
                        steering,
                        skills: skills.clone(),
                    });
                }
            // The edit is saved: the strip shows the new text before the store does.
            (Some(InFlight::Edit { item_id, text, skills }), Ok(SendReply::Ok)) => {
                if let Some(it) = self.data.items.iter_mut().find(|it| it.id == *item_id) {
                    it.body = ItemBody::Text(text.clone());
                    it.skills = skills.clone();
                }
            }
            // Read before the edit got there: keep the text, to send as a new message.
            (Some(InFlight::Edit { text, skills, .. }), _) if failed => {
                if self.composer.is_empty() {
                    self.composer.set_text_with_skills(text, skills.clone());
                }
            }
            // A failed send gives the text back instead of losing it.
            (Some(InFlight::Prompt { text, composer_text, attachments, pin, skills, .. }), _) if failed => {
                if self.composer.is_empty() {
                    self.composer.set_text_with_skills(composer_text, skills.clone());
                    self.draft_pin = pin.clone();
                    if self.attachments.is_empty() {
                        self.attachments = attachments.clone();
                    }
                    self.returned = Some(Returned {
                        text: text.clone(),
                        composer_text: composer_text.clone(),
                        attachments: self.attachments.clone(),
                        known: self.data.items.iter().filter(|it| is_own_message(it)).map(|it| it.id.clone()).collect(),
                    });
                } else if self.attachments.is_empty() {
                    self.attachments = attachments.clone();
                }
            }
            _ => {}
        }
        // An edit read before it was saved isn't an error: the text stays.
        let was_edit = matches!(in_flight, Some(InFlight::Edit { .. }));
        self.status = match reply {
            Ok(SendReply::Ok) => match in_flight {
                Some(InFlight::Edit { .. }) => Some(t!("edited").into()),
                _ => None,
            },
            Ok(SendReply::Queued { .. }) => Some(if self.queued().len() > 1 {
                t!("queued ({n})", n = self.queued().len())
            } else {
                t!("queued · runs when the turn ends · ^S interrupts for it").into()
            }),
            Ok(SendReply::Steering { .. }) => Some(t!("sent into the turn · read at its next step · ⌥↑ edits it until then").into()),
            Ok(SendReply::Status { state, turn, pending }) => Some(t!("{state} · turn {turn} · {pending} pending", state = state, turn = turn, pending = pending)),
            Ok(SendReply::Error { message }) => Some(match in_flight {
                Some(InFlight::Dequeue { .. }) => t!("error: {message} · text kept in the composer", message = message),
                Some(InFlight::Edit { .. }) => t!("{message} · your text stays: Enter sends it as a new message", message = message),
                _ => t!("error: {message}", message = message),
            }),
            Err(e) => Some(t!("error: {message}", message = e)),
        };
        if was_edit {
            self.update_draft_pin(was_empty);
        }
        self.status_is_error = failed && !was_edit;
        self.clamp_queue_sel();
    }

    fn draft_empty(&self) -> bool {
        self.composer.is_empty() && self.attachments.is_empty()
    }

    fn update_draft_pin(&mut self, was_empty: bool) {
        if self.draft_empty() {
            self.draft_pin = None;
        } else if was_empty {
            self.draft_pin = ComposerTarget::implicit(&self.data);
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        let was_empty = self.draft_empty();
        match parse_dropped_paths(text) {
            Some(paths) => {
                for p in paths {
                    if !self.attachments.contains(&p) {
                        self.attachments.push(p);
                    }
                }
            }
            // Pasted text keeps its line breaks.
            None => self.composer.paste(text),
        }
        self.focus = Focus::Composer;
        self.update_draft_pin(was_empty);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ThreadAction {
        let was_empty = self.draft_empty();
        let action = self.handle_key_inner(key);
        self.composer.prune_skills();
        self.files.update(&self.composer);
        self.update_draft_pin(was_empty);
        action
    }

    fn handle_key_inner(&mut self, key: KeyEvent) -> ThreadAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
            return ThreadAction::OpenDirectory;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && key.code == KeyCode::Char('c') {
            if self.composer.is_empty() {
                return ThreadAction::Quit;
            }
            self.composer.clear();
            return ThreadAction::None;
        }
        if ctrl && key.code == KeyCode::Char('o') {
            return self.toggle_declutter();
        }
        if ctrl && key.code == KeyCode::Char('v') {
            self.paste_clipboard();
            return ThreadAction::None;
        }
        // A workspace file being looked up or a path being completed.
        if self.focus == Focus::Composer {
            match self.files.handle_key(key, &mut self.composer) {
                crate::files::FileKey::Pass => {}
                crate::files::FileKey::Took => {
                    self.hist_pos = None;
                    return ThreadAction::None;
                }
                crate::files::FileKey::Unavailable => {
                    self.set_error(t!("file search needs a live agent session on this machine"));
                    return ThreadAction::None;
                }
                crate::files::FileKey::NeedsRestart => {
                    self.set_error(t!("this agent's host predates file search; restart its session"));
                    return ThreadAction::None;
                }
                crate::files::FileKey::Picked(path) => {
                    self.hist_pos = None;
                    if !self.attachments.contains(&path) {
                        self.attachments.push(path);
                    }
                    return ThreadAction::None;
                }
            }
        }
        if self.focus == Focus::Composer
            && self.slash.handle_key(key, &mut self.composer)
        {
            self.hist_pos = None;
            return ThreadAction::None;
        }
        // An `@name` being typed: its suggestions take ↑↓, Tab, Enter and Esc.
        if self.focus == Focus::Composer {
            let names = self.mention_names();
            if self.mention.handle_key(key, &mut self.composer, &names) {
                self.hist_pos = None;
                return ThreadAction::None;
            }
        }
        // Keys shared by both focuses.
        match key.code {
            // In the composer ↑/↓ move between its lines, and past the first or
            // last line (or while browsing) through prompt history; ⌘↑/⌘↓ go
            // to the start or end of the text. The timeline scrolls with PgUp/PgDn.
            // ⌥↑ on an empty composer: edit the latest message not read yet.
            KeyCode::Up if self.focus == Focus::Composer && key.modifiers.contains(KeyModifiers::ALT) && self.composer.is_empty() && self.editing.is_none() => {
                return match self.queued().last() {
                    Some(&i) => self.edit_queued(i),
                    None => ThreadAction::None,
                };
            }
            KeyCode::Up if self.focus == Focus::Composer => {
                self.composer_vertical(key, true);
                return ThreadAction::None;
            }
            KeyCode::Down if self.focus == Focus::Composer => {
                self.composer_vertical(key, false);
                return ThreadAction::None;
            }
            KeyCode::Up if self.focus != Focus::Queue => return self.move_cursor(-1),
            KeyCode::Down if self.focus != Focus::Queue => return self.move_cursor(1),
            KeyCode::PageUp => return self.move_cursor(-10),
            KeyCode::PageDown => return self.move_cursor(10),
            // Shift+Tab cycles the live session's runtime mode (Claude Code's binding).
            KeyCode::BackTab => return self.cycle_mode(),
            KeyCode::Tab => {
                self.next_focus();
                return ThreadAction::None;
            }
            KeyCode::Char(' ') if shift && self.focus == Focus::Timeline => {
                self.fold_all();
                return ThreadAction::None;
            }
            _ => {}
        }
        match self.focus {
            Focus::Composer => self.key_composer(key),
            Focus::Attachments => self.key_attachments(key),
            Focus::Queue => self.key_queue(key),
            Focus::Timeline => self.key_timeline(key),
        }
    }

    /// ↑/↓ in the composer: between its lines, and past the first or last
    /// (or while browsing) through prompt history; with ⌘, to the start or end.
    fn composer_vertical(&mut self, key: KeyEvent, up: bool) {
        if key.modifiers.contains(KeyModifiers::SUPER) {
            if up { self.composer.text_start() } else { self.composer.text_end() }
        } else if !self.composer.screen_line(self.composer_width, up) {
            self.history_step(up);
        }
    }

    /// Tab: composer → attachments → queue → timeline, skipping empty stops.
    fn next_focus(&mut self) {
        let order = [Focus::Composer, Focus::Attachments, Focus::Queue, Focus::Timeline];
        let has_queue = !self.queued().is_empty();
        let compose_only = self.compose_only;
        let available = |f: Focus| match f {
            Focus::Attachments => !self.attachments.is_empty(),
            Focus::Queue => has_queue,
            Focus::Timeline => !compose_only,
            Focus::Composer => true,
        };
        let cur = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        // Bounded: the composer is always available, so a lap finds a stop.
        let i = (1..=order.len()).map(|step| (cur + step) % order.len()).find(|&i| available(order[i])).expect("the composer is always available");
        self.focus = order[i];
        if compose_only && self.focus == Focus::Composer && !has_queue && self.attachments.is_empty() {
            self.set_status(t!("nothing to browse · scroll the message pane or click a tool-call link"));
        }
        self.attach_sel = self.attach_sel.min(self.attachments.len().saturating_sub(1));
        self.clamp_queue_sel();
    }

    fn key_queue(&mut self, key: KeyEvent) -> ThreadAction {
        let q = self.queued();
        if q.is_empty() {
            self.focus = Focus::Composer;
            return ThreadAction::None;
        }
        let sel = self.queue_sel.min(q.len() - 1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.queue_sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.queue_sel = (sel + 1).min(q.len() - 1),
            KeyCode::Enter | KeyCode::Char('s') => return self.steer_queued(q[sel]),
            KeyCode::Char('e') => return self.edit_queued(q[sel]),
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('x') => return self.dequeue(q[sel], false),
            KeyCode::Esc => self.focus = Focus::Composer,
            KeyCode::Char(_) => {
                self.focus = Focus::Composer;
                self.composer.handle_key(key);
            }
            _ => {}
        }
        ThreadAction::None
    }

    /// The session the composer talks to (and Shift+Tab switches the mode of).
    pub fn mode_session(&self) -> Option<&crate::model::LiveSession> {
        let session_id = if self.editing.is_some() {
            self.editing_item()?.session_id.clone()
        } else {
            let text = self.composer.text();
            if text.split_whitespace().next() == Some("/swarm") {
                return None;
            }
            let Dispatch::Prompt { session_id, .. } = self.composer_dispatch(&text) else { return None };
            session_id
        };
        self.data.live_sessions.iter().find(|s| s.managed && s.id == session_id)
    }

    fn editing_item(&self) -> Option<&ThreadItem> {
        let id = self.editing.as_ref()?;
        self.data.items.iter().find(|item| &item.id == id)
    }

    fn composer_dispatch(&self, text: &str) -> Dispatch {
        dispatch_pinned(text, &self.data, self.draft_pin.as_ref())
    }

    /// Agents an `@name` can name: the thread's, then every other local agent.
    pub fn mention_names(&self) -> Vec<crate::mention::Name> {
        let mut out: Vec<crate::mention::Name> = self.data.agents.iter().map(|(n, c, _)| (n.clone(), *c)).collect();
        for (n, c) in &self.data.known_agents {
            if !out.iter().any(|(o, _)| o.eq_ignore_ascii_case(n)) {
                out.push((n.clone(), *c));
            }
        }
        out
    }

    /// Agents suggested for the `@name` at the composer's cursor.
    pub fn mention_options(&self) -> Vec<crate::mention::Name> {
        if self.focus != Focus::Composer {
            return Vec::new();
        }
        self.mention.options(&self.composer, &self.mention_names())
    }

    /// Keep the slash and file menus on the composer's recipient: its
    /// command catalog, and the files of its launch directory when it runs
    /// on this machine.
    pub(crate) fn refresh_menus(&mut self, store: &axel_store::Store) {
        let text = self.composer.text();
        let target = || match self.composer_dispatch(&text) {
            Dispatch::Prompt { session_id, .. } => Some(session_id),
            _ => None,
        };
        let session = if self.focus != Focus::Composer {
            None
        } else if self.editing.is_some() {
            self.editing_item()
                .filter(|item| !text.trim_start().starts_with('@') || target().as_ref() == Some(&item.session_id))
                .map(|item| item.session_id.clone())
        } else {
            target()
        };
        let local = session.clone().filter(|id| self.data.live_sessions.iter().any(|s| &s.id == id && s.managed && s.host.is_none()));
        self.slash.refresh(store, session, self.composer.slash_at_cursor().is_some());
        self.files.refresh(store, local, &self.composer);
    }

    /// Take in what the menus received since the last draw; call right
    /// before drawing, so keys act on what is on screen.
    pub(crate) fn before_draw(&mut self) {
        self.files.show_incoming(&self.composer);
        self.hold_draft_images();
    }

    /// Refresh the lease of the staged images this draft (or the send in
    /// flight) holds, at most every [`HOLD_EVERY`], so `axel gc` keeps them.
    fn hold_draft_images(&mut self) {
        let mut held = self.attachments.clone();
        if let Some(InFlight::Prompt { attachments, .. }) = &self.in_flight {
            held.extend(attachments.iter().cloned());
        }
        if held.is_empty() || self.held_at.is_some_and(|at| at.elapsed() < HOLD_EVERY) {
            return;
        }
        axel_acp::attach::hold_staged(&held, &self.clipboard.dir);
        self.held_at = Some(std::time::Instant::now());
    }

    /// Ctrl+V: an image on the clipboard is staged and becomes a chip; text is
    /// pasted as a bracketed paste would be.
    fn paste_clipboard(&mut self) {
        match self.clipboard.read() {
            Ok(Clip::Image(bytes)) => match axel_acp::attach::stage_image(&bytes, &self.clipboard.dir, self.clipboard.limit) {
                Ok(path) => {
                    self.focus = Focus::Composer;
                    self.attachments.push(path);
                    self.set_status(t!("image pasted"));
                }
                Err(e) => self.set_error(t!("cannot attach the clipboard image: {error}", error = format!("{e:#}"))),
            },
            Ok(Clip::Text(text)) => self.handle_paste(&text),
            Ok(Clip::Empty) => self.set_status(t!("the clipboard is empty")),
            Err(e) => self.set_error(e),
        }
    }

    /// Who the composer's text would reach (see [`target_label`]).
    pub fn target(&self) -> Option<String> {
        if self.editing.is_some() {
            let item = self.editing_item()?;
            return self.data.live_sessions.iter().find(|s| s.id == item.session_id).map(|s| s.agent_name.to_lowercase());
        }
        target_label_pinned(&self.composer.text(), &self.data, self.draft_pin.as_ref())
    }

    /// Shift+Tab: next runtime mode, in Claude Code's order
    /// (ask → accept edits → plan → autopilot → ask).
    fn cycle_mode(&mut self) -> ThreadAction {
        if self.sending {
            return ThreadAction::None;
        }
        let Some(session_id) = self.mode_session().map(|s| s.id.clone()) else {
            self.set_status(t!("the composer target has no managed session to switch modes on"));
            return ThreadAction::None;
        };
        let s = self.data.live_sessions.iter_mut().find(|s| s.id == session_id).expect("mode session is live");
        let next = match s.mode {
            RuntimeMode::Supervised => RuntimeMode::Edits,
            RuntimeMode::Edits => RuntimeMode::Plan,
            RuntimeMode::Plan => RuntimeMode::Autopilot,
            RuntimeMode::Autopilot => RuntimeMode::Supervised,
        };
        // Optimistic: the next refresh brings the stored mode.
        s.mode = next;
        self.sending = true;
        self.in_flight = Some(InFlight::Other);
        self.status = None;
        ThreadAction::Send { session_id, cmd: SendCommand::SetMode { mode: next } }
    }

    /// Mouse wheel: scroll the timeline by `delta` rows, whatever has focus.
    /// (Without mouse capture the terminal sends the wheel as ↑/↓, which the
    /// composer reads as history.)
    pub fn scroll(&mut self, delta: i32) {
        let n = self.rows().len();
        if n == 0 {
            return;
        }
        let last = n as i64 - 1;
        let next = (self.cursor as i64 + delta as i64).clamp(0, last);
        self.cursor = next as usize;
        assert!(self.cursor < n, "the cursor is on a row");
        self.follow = next == last;
    }

    /// Interrupt the running turn and send queued item `i` now.
    fn steer_queued(&mut self, i: usize) -> ThreadAction {
        if self.sending {
            return ThreadAction::None;
        }
        let it = &self.data.items[i];
        let (session_id, item_id) = (it.session_id.clone(), it.id.clone());
        self.sending = true;
        self.in_flight = Some(InFlight::Other);
        self.follow = true;
        self.set_status(t!("sending it now…"));
        ThreadAction::Send { session_id, cmd: SendCommand::Steer { item_id } }
    }

    /// Withdraw queued item `i`; with `edit`, its text (and files) go back to the composer.
    fn dequeue(&mut self, i: usize, edit: bool) -> ThreadAction {
        if self.sending {
            return ThreadAction::None;
        }
        let it = self.data.items.remove(i);
        let text = match &it.body {
            ItemBody::Text(t) => t.clone(),
            _ => String::new(),
        };
        if edit {
            self.composer.set_text_with_skills(&text, it.skills.clone());
            for p in &it.attachments {
                if !self.attachments.contains(p) {
                    self.attachments.push(p.clone());
                }
            }
            self.focus = Focus::Composer;
        }
        self.clamp_queue_sel();
        self.sending = true;
        self.in_flight = Some(InFlight::Dequeue { text });
        self.set_status(if edit { t!("editing queued message…") } else { t!("removing…") });
        ThreadAction::Send { session_id: it.session_id, cmd: SendCommand::Dequeue { item_id: it.id } }
    }

    /// Edit queued item `i` in place: its text goes into the composer, and it
    /// stays queued (it can still be read meanwhile) until Enter saves it.
    fn edit_queued(&mut self, i: usize) -> ThreadAction {
        if !self.composer.is_empty() {
            self.set_status(t!("composer not empty · send or clear it first"));
            return ThreadAction::None;
        }
        let it = &self.data.items[i];
        let text = match &it.body {
            ItemBody::Text(t) => t.clone(),
            _ => String::new(),
        };
        self.editing = Some(it.id.clone());
        self.composer.set_text_with_skills(&text, it.skills.clone());
        self.focus = Focus::Composer;
        self.set_status(t!("editing a message not read yet · Enter saves · Esc cancels"));
        ThreadAction::None
    }

    /// Enter while editing: save the composer's text over the message.
    fn save_edit(&mut self) -> ThreadAction {
        if self.sending {
            return ThreadAction::None;
        }
        let Some(item_id) = self.editing.take() else { return ThreadAction::None };
        let text = self.composer.text();
        if text.trim().is_empty() {
            self.editing = Some(item_id);
            self.set_status(t!("empty · Esc cancels, or remove the message from the queue (Tab, x)"));
            return ThreadAction::None;
        }
        let Some(session_id) = self.data.items.iter().find(|it| it.id == item_id).map(|it| it.session_id.clone()) else {
            return ThreadAction::None;
        };
        let skills = self.composer.skills().to_vec();
        self.composer.clear();
        self.sending = true;
        self.in_flight = Some(InFlight::Edit { item_id: item_id.clone(), text: text.clone(), skills: skills.clone() });
        self.set_status(t!("saving…"));
        ThreadAction::Send { session_id, cmd: SendCommand::Edit { item_id, text, skills } }
    }

    /// Remove chip `i`; the selection moves to its neighbour.
    pub fn remove_attachment(&mut self, i: usize) {
        if i < self.attachments.len() {
            self.attachments.remove(i);
        }
        if self.attachments.is_empty() {
            self.attach_sel = 0;
            if self.focus == Focus::Attachments {
                self.focus = Focus::Composer;
            }
        } else {
            self.attach_sel = self.attach_sel.min(self.attachments.len() - 1);
        }
        if self.draft_empty() {
            self.draft_pin = None;
        }
    }

    fn key_attachments(&mut self, key: KeyEvent) -> ThreadAction {
        let n = self.attachments.len();
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => self.attach_sel = self.attach_sel.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => self.attach_sel = (self.attach_sel + 1).min(n.saturating_sub(1)),
            KeyCode::Home => self.attach_sel = 0,
            KeyCode::End => self.attach_sel = n.saturating_sub(1),
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('x') => self.remove_attachment(self.attach_sel),
            KeyCode::Esc => self.focus = Focus::Composer,
            KeyCode::Enter => return self.submit(false),
            KeyCode::Char(_) => {
                self.focus = Focus::Composer;
                self.composer.handle_key(key);
            }
            _ => {}
        }
        ThreadAction::None
    }

    fn key_composer(&mut self, key: KeyEvent) -> ThreadAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            // Editing a recalled prompt makes it the new draft.
            self.hist_pos = None;
        }
        match key.code {
            // Shift+Enter (Alt+Enter where the terminal can't tell Shift apart): a line break.
            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                self.composer.insert_newline();
                ThreadAction::None
            }
            KeyCode::Enter if self.editing.is_some() => self.save_edit(),
            KeyCode::Enter => self.submit(false),
            KeyCode::Esc if self.editing.is_some() => {
                self.editing = None;
                self.composer.clear();
                self.set_status(t!("edit cancelled · the message is as it was"));
                ThreadAction::None
            }
            // ^S: send now, interrupting the running turn; with an empty composer,
            // steer the oldest queued prompt.
            KeyCode::Char('s') if ctrl => {
                if self.composer.is_empty() && self.attachments.is_empty() {
                    match self.queued().first() {
                        Some(&i) => self.steer_queued(i),
                        None => ThreadAction::None,
                    }
                } else {
                    self.submit(true)
                }
            }
            KeyCode::Esc => {
                if self.composer.is_empty() {
                    ThreadAction::Back
                } else {
                    self.focus = Focus::Timeline;
                    ThreadAction::None
                }
            }
            // Space/→ on a fold/thought toggle it when nothing is being typed.
            KeyCode::Char(' ') | KeyCode::Right if self.composer.is_empty() && self.toggle_under_cursor() => ThreadAction::None,
            // Backspace on an empty composer removes the last attachment chip.
            KeyCode::Backspace if self.composer.is_empty() && key.modifiers.is_empty() => {
                let last = self.attachments.len().saturating_sub(1);
                self.remove_attachment(last);
                ThreadAction::None
            }
            _ => {
                self.composer.handle_key(key);
                ThreadAction::None
            }
        }
    }

    fn key_timeline(&mut self, key: KeyEvent) -> ThreadAction {
        match key.code {
            KeyCode::Esc => ThreadAction::Back,
            KeyCode::Char('q') => ThreadAction::Quit,
            KeyCode::Char('g') => {
                self.cursor = 0;
                self.follow = false;
                ThreadAction::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.cursor = self.rows().len().saturating_sub(1);
                self.follow = true;
                ThreadAction::None
            }
            KeyCode::Home => {
                self.cursor = 0;
                self.follow = false;
                ThreadAction::None
            }
            KeyCode::Char('l') => match self.log_target() {
                Some(sid) => ThreadAction::OpenLog(sid),
                None => {
                    self.set_status(t!("no session to show a log for"));
                    ThreadAction::None
                }
            },
            KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::Char(' ') | KeyCode::Right => {
                if let Some(Row::Choice(i))=self.current_row()
                    && matches!(self.data.items[i].body,ItemBody::Choice {multiple:Some(_),..})
                { self.toggle_choice(i); return ThreadAction::None; }
                self.toggle_under_cursor();
                ThreadAction::None
            }
            KeyCode::Left => {
                self.collapse_under_cursor();
                ThreadAction::None
            }
            KeyCode::Enter => match self.current_row() {
                Some(Row::Choice(i)) => self.answer(i),
                _ => {
                    self.toggle_under_cursor();
                    ThreadAction::None
                }
            },
            KeyCode::Char(_) | KeyCode::Backspace => {
                // Any other printable key starts typing.
                self.focus = Focus::Composer;
                self.composer.handle_key(key);
                ThreadAction::None
            }
            _ => ThreadAction::None,
        }
    }

    /// ↑/↓: on a pending choice card, cycle its options first; at the edges move on.
    fn move_cursor(&mut self, delta: i32) -> ThreadAction {
        let rows = self.rows();
        if rows.is_empty() {
            return ThreadAction::None;
        }
        if let Some(Row::Choice(i)) = rows.get(self.cursor) {
            let it = &self.data.items[*i];
            if it.status == Some(ItemStatus::Pending)
                && let ItemBody::Choice { options, .. } = &it.body
                && !options.is_empty()
            {
                let cur = self.choice_index(&it.id);
                let n = options.len();
                if delta < 0 && cur > 0 {
                    self.choice_sel.insert(it.id.clone(), cur - 1);
                    return ThreadAction::None;
                }
                if delta > 0 && cur + 1 < n {
                    self.choice_sel.insert(it.id.clone(), cur + 1);
                    return ThreadAction::None;
                }
            }
        }
        let last = rows.len() as i64 - 1;
        let next = (self.cursor as i64 + delta as i64).clamp(0, last);
        self.cursor = next as usize;
        assert!(self.cursor < rows.len(), "the cursor is on a row");
        self.follow = next == last;
        ThreadAction::None
    }

    /// Returns `true` when the row under the cursor was a fold/thought/tool and toggled.
    fn toggle_under_cursor(&mut self) -> bool {
        match self.current_row() {
            Some(Row::Fold(v)) => {
                let id = self.data.items[v[0]].id.clone();
                self.expanded.insert(id);
                true
            }
            Some(Row::Thought(i)) => {
                let id = self.data.items[i].id.clone();
                if !self.expanded.remove(&id) {
                    self.expanded.insert(id);
                }
                true
            }
            // The work it stands for, in place; Shift+Space folds it back.
            Some(Row::Quiet { after, .. }) => {
                self.expanded.insert(quiet_key(&self.data.items, after));
                true
            }
            Some(Row::Tool { idx, .. }) => {
                let id = self.data.items[idx].id.clone();
                if !self.expanded_tools.remove(&id) {
                    self.expanded_tools.insert(id);
                }
                true
            }
            _ => false,
        }
    }

    /// ←: collapse the tool output, else the whole fold the cursor is in.
    fn collapse_under_cursor(&mut self) {
        match self.current_row() {
            Some(Row::Tool { idx, fold_first }) => {
                let tool_id = self.data.items[idx].id.clone();
                if !self.expanded_tools.remove(&tool_id) {
                    self.expanded.remove(&self.data.items[fold_first].id);
                    // Put the cursor on the collapsed fold row.
                    let rows = self.rows();
                    if let Some(p) = rows.iter().position(|r| matches!(r, Row::Fold(v) if v[0] == fold_first)) {
                        self.cursor = p;
                    }
                }
            }
            Some(Row::Thought(i)) => {
                self.expanded.remove(&self.data.items[i].id);
            }
            _ => {}
        }
    }

    /// Shift+Space: collapse everything, keeping the cursor on its fold.
    pub fn fold_all(&mut self) {
        let anchor = match self.current_row() {
            Some(Row::Tool { fold_first, .. }) => Some(fold_first),
            _ => None,
        };
        let key = anchor.map(|f| format!("fold:{}", self.data.items[f].id)).or_else(|| self.current_row().map(|r| r.key(&self.data.items)));
        self.expanded.clear();
        self.expanded_tools.clear();
        let rows = self.rows();
        if let Some(k) = key
            && let Some(p) = rows.iter().position(|r| r.key(&self.data.items) == k)
        {
            self.cursor = p;
        } else {
            self.cursor = self.cursor.min(rows.len().saturating_sub(1));
        }
    }

    /// Space toggles a checkbox without submitting. Decline is exclusive.
    fn toggle_choice(&mut self, i: usize) {
        let it=&self.data.items[i];
        if self.sending || it.status != Some(ItemStatus::Pending) { return }
        let ItemBody::Choice {options,multiple:Some((_,max)),..}=&it.body else { return };
        let Some(opt)=options.get(self.choice_index(&it.id)) else { return };
        let checked=self.choice_checked.entry(it.id.clone()).or_default();
        if checked.remove(&opt.id) { self.status=None; return }
        if opt.exclusive { checked.clear(); }
        else {
            checked.retain(|id| !options.iter().any(|o|o.exclusive && &o.id==id));
            if checked.len()>=*max { self.set_status(format!("select at most {max} options")); return }
        }
        checked.insert(opt.id.clone());
        self.status=None;
    }

    /// Enter confirms the selected set, or a single highlighted choice.
    fn answer(&mut self, i: usize) -> ThreadAction {
        let it = &self.data.items[i];
        if it.status != Some(ItemStatus::Pending) || self.sending { return ThreadAction::None }
        let ItemBody::Choice { options, multiple, .. } = &it.body else { return ThreadAction::None };
        let Some(opt) = options.get(self.choice_index(&it.id)).cloned() else { return ThreadAction::None };
        let (option_id,label) = if let Some((min,max))=multiple {
            let selected:Vec<_>=options.iter().filter(|o| self.choice_checked.get(&it.id).is_some_and(|s|s.contains(&o.id))).collect();
            if let Some(decline)=selected.iter().find(|o|o.exclusive).copied().or_else(||opt.exclusive.then_some(&opt)) {
                (decline.id.clone(),decline.label.clone())
            } else {
                if selected.len()<*min || selected.len()>*max {
                    self.set_status(format!("select {min}–{max} options before confirming")); return ThreadAction::None;
                }
                let ids:Vec<_>=selected.iter().map(|o|o.id.as_str()).collect();
                (multi_answer_id(&ids),format!("{} selections",ids.len()))
            }
        } else { (opt.id,opt.label) };
        let (session_id, item_id) = (it.session_id.clone(), it.id.clone());
        self.sending = true;
        self.set_status(format!("answering {label}…"));
        ThreadAction::Send { session_id, cmd: SendCommand::Answer { item_id, option_id } }
    }

    /// Complete local launch without losing a rejected draft.
    pub fn on_swarm_reply(&mut self, reply: Result<String, String>) {
        assert!(self.sending, "swarm reply must follow a launch request");
        self.sending = false;
        match reply {
            Ok(status) => {
                self.composer.clear();
                self.draft_pin = None;
                self.set_status(status);
            }
            Err(error) => self.set_error(error),
        }
    }

    /// Enter (or ^S with `steer`) in the composer.
    fn submit(&mut self, steer: bool) -> ThreadAction {
        let composer_text = self.composer.text();
        if (composer_text.trim().is_empty() && self.attachments.is_empty()) || self.sending {
            return ThreadAction::None;
        }
        if composer_text.split_whitespace().next() == Some("/swarm") {
            if !self.attachments.is_empty() {
                self.set_error("swarm briefs do not support attachments; remove them first");
                return ThreadAction::None;
            }
            self.sending = true;
            self.set_status("starting swarm…");
            return ThreadAction::StartSwarm { command: composer_text };
        }
        let skills = self.composer.skills().to_vec();
        let remember = |v: &mut Self| {
            let t = composer_text.trim().to_string();
            if !t.is_empty() {
                v.sent.retain(|(old, _)| *old != t);
                v.sent.push((t, skills.clone()));
                if v.sent.len() > SENT_HISTORY_MAX {
                    v.sent.remove(0);
                }
            }
            v.hist_pos = None;
            v.hist_draft = Default::default();
            // Sent again: a copy that turns up now is not the failed one's.
            v.returned = None;
        };
        match self.composer_dispatch(&composer_text) {
            Dispatch::Prompt { session_id, text } => {
                let redirect = self.awaiting_answer();
                let steer = steer || redirect;
                remember(self);
                self.composer.clear();
                let attachments = std::mem::take(&mut self.attachments);
                self.sending = true;
                self.set_status(if redirect {
                    t!("declining · redirecting…")
                } else if steer {
                    t!("interrupting…")
                } else {
                    t!("sending…")
                });
                self.follow = true;
                self.in_flight = Some(InFlight::Prompt {
                    session_id: session_id.clone(),
                    text: text.clone(),
                    composer_text: composer_text.clone(),
                    attachments: attachments.clone(),
                    pin: self.draft_pin.take().or_else(|| ComposerTarget::implicit(&self.data)),
                    skills: skills.clone(),
                });
                ThreadAction::Send { session_id, cmd: SendCommand::Prompt { text, attachments, steer, skills } }
            }
            Dispatch::Summon { agent, text } => {
                remember(self);
                self.composer.clear();
                let attachments = std::mem::take(&mut self.attachments);
                self.in_flight = Some(InFlight::Prompt {
                    session_id: String::new(),
                    text: text.clone(),
                    composer_text: composer_text.clone(),
                    attachments: attachments.clone(),
                    pin: self.draft_pin.take().or_else(|| ComposerTarget::implicit(&self.data)),
                    skills: skills.clone(),
                });
                self.sending = true;
                self.set_status(t!("summoning @{agent}…", agent = agent));
                self.follow = true;
                ThreadAction::Summon { thread_id: self.thread_id.clone(), agent, text, attachments, skills }
            }
            Dispatch::NoTarget => {
                self.set_status(t!("no agent on this thread yet · start with @name"));
                ThreadAction::None
            }
        }
    }

    pub fn help(&self) -> Vec<(&'static str, &'static str)> {
        match self.focus {
            Focus::Composer if self.files.row_count() > 0 => vec![("↑↓", t!("pick")), ("Tab", t!("attach")), ("Esc", t!("dismiss"))],
            Focus::Composer if self.slash.row_count(&self.composer) > 0 => vec![("↑↓", t!("pick")), ("Tab", t!("complete")), ("Esc", t!("dismiss"))],
            Focus::Composer if !self.mention_options().is_empty() => vec![("↑↓", t!("pick")), ("Tab", t!("mention")), ("Esc", t!("dismiss"))],
            Focus::Composer => {
                let queued = !self.queued().is_empty();
                let slash = self.slash.can_open(&self.composer);
                if self.editing.is_some() {
                    let mut keys = vec![("Enter", t!("save edit")), ("Esc", t!("cancel edit")), ("⇧Enter", t!("new line"))];
                    if slash {
                        keys.insert(1, ("Tab", t!("commands")));
                    }
                    return keys;
                }
                let enter = if self.awaiting_answer() {
                    t!("decline & redirect")
                } else if self.is_busy() {
                    // Into the running turn: the agent reads it at its next step.
                    t!("send into turn")
                } else {
                    t!("send")
                };
                let mut v = vec![("Enter", enter)];
                if self.is_busy() {
                    v.push(("^S", t!("interrupt & send")));
                } else if queued {
                    v.push(("^S", t!("send queued")));
                }
                if queued && self.composer.is_empty() {
                    v.push(("⌥↑", t!("edit")));
                }
                if self.compose_only && self.pending_choice().is_some() && self.composer.is_empty() {
                    v[0] = ("Enter", t!("answer"));
                    v.insert(1, ("1-9", t!("pick")));
                    v.insert(2, ("↑↓", t!("choose")));
                } else if !self.composer.is_empty() {
                    v.push(("⇧Enter", t!("new line")));
                } else {
                    v.push(("↑↓", t!("history")));
                }
                if self.compose_only && self.mode_session().is_some() {
                    v.push(("^L", t!("log")));
                }
                if self.files.available() {
                    v.push(("^G", t!("files")));
                }
                v.push(("^O", if self.data.declutter { t!("show all") } else { t!("declutter") }));
                if !self.compose_only {
                    v.push(("PgUp", t!("scroll")));
                }
                if slash {
                    v.insert(1, ("Tab", t!("commands")));
                } else if !self.attachments.is_empty() {
                    v.push(("Tab", t!("attachments")));
                } else if queued {
                    v.push(("Tab", t!("queue")));
                } else if !self.compose_only {
                    v.push(("Tab", t!("timeline keys")));
                }
                v.push(("Esc", if self.compose_only { t!("close") } else { t!("dashboard") }));
                v
            }
            Focus::Attachments => vec![("←→", t!("select")), ("⌫", t!("remove")), ("Esc", t!("back"))],
            Focus::Queue => vec![("↑↓", t!("select")), ("Enter", t!("send now")), ("e", t!("edit")), ("x", t!("remove")), ("Esc", t!("back"))],
            Focus::Timeline => vec![
                ("Space", t!("expand")),
                ("⇧Space", t!("fold all")),
                ("Enter", t!("answer")),
                ("l", t!("log")),
                ("g/G", t!("top/bottom")),
                ("Esc", t!("dashboard")),
            ],
        }
    }
}

/// A thread to render in tests: this crate's and its integration tests
/// (`tests/zh_hans.rs`), which can't see `cfg(test)` items.
#[doc(hidden)]
pub mod fixtures {
    use super::*;
    use crate::model::{ChoiceOption, LiveSession};
    use axel_store::AgentColor;

    pub fn item(id: &str, kind: ItemKind, body: ItemBody, at_ms: i64) -> ThreadItem {
        ThreadItem {
            id: id.into(),
            session_id: "S1".into(),
            agent: Some(("Atlas".into(), Some(AgentColor::Purple))),
            author: None,
            seq: at_ms,
            turn: 1,
            at_ms,
            kind,
            status: Some(ItemStatus::Completed),
            body,
            attachments: Vec::new(),
            relay_to: None,
            steering: false,
            skills: Vec::new(),
        }
    }

    /// A tool call with the input its harness would send for that title:
    /// `Read src/a.rs`, `Grep pattern`, `` `command` ``.
    pub fn tool(id: &str, title: &str, kind: &str, at_ms: i64) -> ThreadItem {
        let rest = title.split_once(' ').map(|(_, r)| r).unwrap_or("");
        let raw = match kind {
            "execute" => serde_json::json!({ "command": title.trim_matches('`') }),
            "search" => serde_json::json!({ "pattern": rest, "path": "src" }),
            _ => serde_json::json!({ "file_path": rest }),
        };
        item(
            id,
            ItemKind::ToolCall,
            ItemBody::Tool {
                title: title.into(),
                kind: Some(kind.into()),
                input: raw.to_string(),
                output: (1..=20).map(|i| format!("line {i}")).collect(),
                summary: crate::tools::describe_line(title, Some(kind), &raw),
                actions: crate::tools::describe_all(title, Some(kind), &raw),
            },
            at_ms,
        )
    }

    /// Two prose items, five tool calls, one pending permission.
    pub fn items() -> Vec<ThreadItem> {
        let mut user = item("u1", ItemKind::UserMessage, ItemBody::Text("Fix the login bug".into()), 1_000);
        user.agent = None;
        let mut v = vec![
            user,
            item("a1", ItemKind::AssistantMessage, ItemBody::Text("\n\nLooking at the auth module first.\n\n\n\n".into()), 2_000),
            tool("t1", "Read src/auth.rs", "read", 3_000),
            tool("t2", "Read src/login.rs", "read", 3_400),
            tool("t3", "Grep session_token", "search", 3_900),
            tool("t4", "Edit src/login.rs", "edit", 4_800),
            tool("t5", "`cargo test`", "execute", 6_200),
            item(
                "p1",
                ItemKind::Permission,
                ItemBody::Choice {
                    prompt: "Run cargo test".into(),
                    options: vec![
                        ChoiceOption { id: "allow_once".into(), label: "Allow once".into(), exclusive: false },
                        ChoiceOption { id: "allow_always".into(), label: "Always allow".into(), exclusive: false },
                        ChoiceOption { id: "reject".into(), label: "Reject".into(), exclusive: false },
                    ],
                    chosen: None,
                    multiple: None,
                },
                6_300,
            ),
        ];
        v[7].status = Some(ItemStatus::Pending);
        v
    }

    pub fn data() -> ThreadData {
        ThreadData {
            session_statuses: Vec::new(),
            thread_id: "T1".into(),
            title: "Fix login".into(),
            agents: vec![("Atlas".into(), Some(AgentColor::Purple), axel_store::StatusState::Blocked)],
            environments: vec!["macbook".into()],
            known_agents: Vec::new(),
            tokens: 12_400,
            cache_read: 0,
            cost_usd: 0.42,
            items: items(),
            live_sessions: vec![LiveSession { id: "S1".into(), agent_name: "Atlas".into(), managed: true, started_at: 1, mode: RuntimeMode::Autopilot, host: None, last_reply_at: None, host_schema: None }],
            last_agent_name: Some("Atlas".into()),
            declutter: false,
            declutter_levels: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn shift_space() -> KeyEvent {
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT)
    }
    fn type_str(v: &mut ThreadView, s: &str) {
        for c in s.chars() {
            v.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn a_turn_that_changed_files_keeps_its_change_line() {
        let mut items = items();
        let changes = ItemBody::Changes { files: 3, authored: 2, added: 42, removed: 7, between_turns: false };
        items.push(item("e1", ItemKind::TurnEnd, changes.clone(), 7_000));
        items.push(item("e2", ItemKind::TurnEnd, ItemBody::Empty, 7_500));
        let g = group_items(&items);
        assert_eq!(g.last(), Some(&Entry::Item(8)), "the change line stays; a bare turn end goes: {g:?}");
        let v = ThreadView::new("T1", ThreadData { items, ..data() });
        let rows = v.rows();
        assert_eq!(rows.last(), Some(&Row::Changes(8)));
        assert_eq!(rows.last().unwrap().key(&v.data.items), "e1");
        let line = crate::view::thread_view::row_lines(&v, &Row::Changes(8), 80, false);
        let text: String = line[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "  ↗ 2 files (+1 not this agent)  +42 −7");
    }

    #[test]
    fn group_items_folds_consecutive_tool_calls_and_drops_turn_end() {
        let mut items = items();
        items.push(item("e1", ItemKind::TurnEnd, ItemBody::Empty, 7_000));
        items.push(tool("t6", "Read x", "read", 8_000));
        items.push(item("a2", ItemKind::AssistantMessage, ItemBody::Text("Done.".into()), 9_000));
        items.push(tool("t7", "Read y", "read", 9_500));
        let g = group_items(&items);
        assert_eq!(
            g,
            vec![
                Entry::Item(0),
                Entry::Item(1),
                Entry::Fold(vec![2, 3, 4, 5, 6]),
                Entry::Item(7),
                // TurnEnd dropped; t6 after it is its own fold because the permission broke the run
                Entry::Fold(vec![9]),
                Entry::Item(10),
                Entry::Fold(vec![11]),
            ]
        );
        assert!(group_items(&[]).is_empty());
    }

    #[test]
    fn rows_collapse_folds_by_default_and_follow_bottom() {
        let v = ThreadView::new("T1", data());
        let rows = v.rows();
        assert_eq!(rows.len(), 4, "user, assistant, fold, permission: {rows:?}");
        assert!(matches!(rows[2], Row::Fold(ref ids) if ids.len() == 5));
        assert!(matches!(rows[3], Row::Choice(7)));
        assert_eq!(v.cursor, 3, "starts on the newest row");
        assert!(v.follow);
        assert_eq!(v.focus, Focus::Composer);
    }

    #[test]
    fn expand_collapse_state_machine() {
        let mut v = ThreadView::new("T1", data());
        v.handle_key(key(KeyCode::Tab)); // timeline focus
        v.handle_key(key(KeyCode::Up)); // from permission (option 0, ↑ at first option moves) to fold
        assert!(matches!(v.current_row(), Some(Row::Fold(_))));
        assert!(!v.follow);
        v.handle_key(key(KeyCode::Char(' ')));
        let rows = v.rows();
        assert_eq!(rows.len(), 8, "fold expanded into 5 tool rows");
        assert!(matches!(v.current_row(), Some(Row::Tool { idx: 2, fold_first: 2 })));
        assert!(v.is_expanded("t1"));
        // Space on a tool shows its output; again hides it.
        v.handle_key(key(KeyCode::Char(' ')));
        assert!(v.is_tool_expanded("t1"));
        v.handle_key(key(KeyCode::Right));
        assert!(!v.is_tool_expanded("t1"));
        // ← inside the fold collapses it and lands on the fold row.
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Left));
        assert!(matches!(v.current_row(), Some(Row::Fold(_))));
        assert_eq!(v.rows().len(), 4);
        // Expand again, open an output, then Shift+Space folds everything.
        v.handle_key(key(KeyCode::Enter));
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Char(' ')));
        assert!(v.is_tool_expanded("t2"));
        v.handle_key(shift_space());
        assert!(v.expanded.is_empty() && v.expanded_tools.is_empty());
        assert!(matches!(v.current_row(), Some(Row::Fold(_))), "cursor back on the fold");
        // g / G
        v.handle_key(key(KeyCode::Char('G')));
        assert_eq!(v.cursor, 3);
        assert!(v.follow);
        v.handle_key(key(KeyCode::Char('g')));
        assert_eq!(v.cursor, 0);
        assert!(!v.follow);
    }

    #[test]
    fn thought_toggles_and_space_in_composer_only_when_empty() {
        let mut d = data();
        d.items.insert(2, item("th1", ItemKind::Thought, ItemBody::Text("hmm".into()), 2_500));
        let mut v = ThreadView::new("T1", d);
        v.handle_key(key(KeyCode::Tab)); // timeline focus
        v.handle_key(key(KeyCode::Up));
        v.handle_key(key(KeyCode::Up));
        assert!(matches!(v.current_row(), Some(Row::Thought(2))));
        v.handle_key(key(KeyCode::Tab)); // back to the composer
        // Space with an empty composer toggles the thought instead of typing.
        v.handle_key(key(KeyCode::Char(' ')));
        assert!(v.is_expanded("th1"));
        assert!(v.composer.is_empty());
        // With text in the composer, Space is just a space.
        type_str(&mut v, "hi");
        v.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(v.composer.text(), "hi ");
        assert!(v.is_expanded("th1"), "unchanged");
    }

    #[test]
    fn shift_space_in_the_composer_types_a_space() {
        let mut v = ThreadView::new("T1", data());
        type_str(&mut v, "I");
        v.handle_key(shift_space()); // Shift still held from the capital
        type_str(&mut v, "a");
        assert_eq!(v.composer.text(), "I a");
    }

    #[test]
    fn inline_answer_selection_and_send() {
        let mut v = ThreadView::new("T1", data());
        assert!(matches!(v.current_row(), Some(Row::Choice(7))));
        // ↓ cycles options on a pending card (timeline focus), clamped at the end.
        v.handle_key(key(KeyCode::Tab));
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Down));
        assert_eq!(v.choice_index("p1"), 2);
        assert_eq!(v.cursor, 3, "stays on the card at the last option");
        v.handle_key(key(KeyCode::Up));
        assert_eq!(v.choice_index("p1"), 1);
        // Enter answers from timeline focus.
        let a = v.handle_key(key(KeyCode::Enter));
        assert_eq!(
            a,
            ThreadAction::Send {
                session_id: "S1".into(),
                cmd: SendCommand::Answer { item_id: "p1".into(), option_id: "allow_always".into() }
            }
        );
        assert!(v.sending);
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ThreadAction::None, "blocked while sending");
        v.on_reply(Ok(SendReply::Ok));
        assert!(!v.sending && v.status.is_none());
        // Once answered, Enter does nothing.
        v.data.items[7].status = Some(ItemStatus::Allowed);
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ThreadAction::None);
        v.on_reply(Ok(SendReply::Error { message: "socket closed".into() }));
        assert_eq!(v.status.as_deref(), Some("error: socket closed"));
    }

    #[test]
    fn composer_dispatch_rules() {
        let d = data();
        // nova has no live session on this thread -> summon it with the text as typed
        assert_eq!(
            dispatch("@nova please review", &d),
            Dispatch::Summon { agent: "nova".into(), text: "@nova please review".into() },
            "the mention stays, so the thread shows who was asked"
        );
        assert_eq!(dispatch("@nova", &d), Dispatch::Summon { agent: "nova".into(), text: "".into() }, "a bare mention brings it in idle");
        assert_eq!(
            dispatch("@nova@mini fix the flaky test", &d),
            Dispatch::Summon { agent: "nova@mini".into(), text: "@nova@mini fix the flaky test".into() },
            "the host travels with the name"
        );
        // atlas has a live managed session -> prompt it with the full text as typed (case-insensitive name)
        assert_eq!(
            dispatch("@atlas please review", &d),
            Dispatch::Prompt { session_id: "S1".into(), text: "@atlas please review".into() }
        );
        // a live *pane* session for the mentioned agent cannot take prompts -> summon
        let mut pane = data();
        pane.live_sessions[0].managed = false;
        assert_eq!(
            dispatch("@Atlas go", &pane),
            Dispatch::Summon { agent: "Atlas".into(), text: "@Atlas go".into() }
        );
        assert_eq!(dispatch("  run the tests ", &d), Dispatch::Prompt { session_id: "S1".into(), text: "run the tests".into() });
        let mut no_live = data();
        no_live.live_sessions.clear();
        assert_eq!(dispatch("continue", &no_live), Dispatch::Summon { agent: "Atlas".into(), text: "continue".into() });
        let mut pane_only = data();
        pane_only.live_sessions[0].managed = false;
        assert_eq!(dispatch("hi", &pane_only), Dispatch::Summon { agent: "Atlas".into(), text: "hi".into() }, "pane sessions cannot take prompts");
        let mut empty = data();
        empty.live_sessions.clear();
        empty.last_agent_name = None;
        assert_eq!(dispatch("hi", &empty), Dispatch::NoTarget);
        assert_eq!(dispatch("@ hi", &empty), Dispatch::NoTarget, "bare @ is not a mention");
    }

    #[test]
    fn shift_enter_breaks_the_line_and_enter_sends_it_all() {
        let mut v = ThreadView::new("T1", data());
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        for c in "first".chars() {
            v.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(v.handle_key(shift_enter), ThreadAction::None, "no send");
        for c in "second".chars() {
            v.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(v.composer.text(), "first\nsecond");
        assert_eq!(v.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)), ThreadAction::None, "Alt+Enter too");
        v.composer.backspace();
        match v.handle_key(key(KeyCode::Enter)) {
            ThreadAction::Send { cmd: SendCommand::Prompt { text, .. }, .. } => assert_eq!(text, "first\nsecond"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn arrows_walk_a_multi_line_draft_before_history() {
        let mut v = ThreadView::new("T1", data());
        v.handle_paste("first line\nsecond");
        assert_eq!(v.composer.text(), "first line\nsecond", "a paste keeps its lines");
        v.handle_key(key(KeyCode::Up));
        assert_eq!(v.composer.text(), "first line\nsecond", "↑ moved to the first line, not into history");
        assert_eq!(v.composer.cursor(), 6);
        v.handle_key(key(KeyCode::Down));
        assert_eq!(v.composer.cursor(), 17, "↓ back to the end of `second`");
        v.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SUPER));
        assert_eq!(v.composer.cursor(), 0, "⌘↑: the start of the draft");
    }

    #[test]
    fn recalled_wrapped_prompts_allow_down_after_up_before_changing_history() {
        let mut v = ThreadView::new("T1", data());
        v.compose_only = true;
        v.set_composer_width(6); // Four text columns beside the prompt.
        v.sent.push(("abcdefghijklmnop".into(), vec![]));
        v.handle_paste("new");
        v.handle_compose_key(key(KeyCode::Up));
        assert_eq!(v.composer.text(), "abcdefghijklmnop");
        v.handle_compose_key(key(KeyCode::Up));
        assert_eq!(v.composer.cursor(), 12);
        v.handle_compose_key(key(KeyCode::Down));
        assert_eq!(v.composer.text(), "abcdefghijklmnop", "still editing the recalled prompt");
        assert_eq!(v.composer.cursor(), 16);
        v.handle_compose_key(key(KeyCode::Down));
        assert_eq!(v.composer.text(), "new", "only beyond the bottom row returns to the draft");
    }

    #[test]
    fn ctrl_l_in_the_composer_toggles_the_agents_log() {
        let mut v = ThreadView::new("T1", data());
        v.compose_only = true;
        let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert_eq!(v.handle_compose_key(ctrl_l), ThreadAction::OpenLog("S1".into()));
        assert!(v.composer.is_empty(), "not typed");
        assert_eq!(v.handle_compose_key(key(KeyCode::Char('l'))), ThreadAction::None, "a plain l is text");
        assert_eq!(v.composer.text(), "l");
    }

    #[test]
    fn tab_opens_composer_agent_suggestions_and_enter_completes_it() {
        let mut d = data();
        d.known_agents = vec![("Nova".into(), None)];
        let mut v = ThreadView::new("T1", d);
        type_str(&mut v, "ask @");
        assert!(v.mention_options().is_empty());
        assert_eq!(v.handle_key(key(KeyCode::Tab)), ThreadAction::None);
        assert_eq!(v.focus, Focus::Composer);
        assert_eq!(v.composer.text(), "ask @");
        let shown: Vec<String> = v.mention_options().into_iter().map(|(n, _)| n).collect();
        assert_eq!(shown, ["Atlas", "Nova"], "the thread's agents, then the others");
        type_str(&mut v, "n");
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ThreadAction::None, "Enter takes the suggestion, it doesn't send");
        assert_eq!(v.composer.text(), "ask @Nova ");
        assert!(v.mention_options().is_empty());
        type_str(&mut v, "@");
        assert!(v.mention_options().is_empty());
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.handle_key(key(KeyCode::Esc)), ThreadAction::None);
        assert_eq!(v.focus, Focus::Composer, "Esc hides the list and stays in the composer");
        assert!(v.mention_options().is_empty());
    }

    #[test]
    fn a_message_without_a_mention_goes_to_whoever_replied_last() {
        let live = |id: &str, name: &str, reply: Option<i64>| crate::model::LiveSession {
            id: id.into(),
            agent_name: name.into(),
            managed: true,
            started_at: 1,
            mode: RuntimeMode::Autopilot,
            host: None,
            last_reply_at: reply,
            host_schema: None,
        };
        let mut d = data();
        // Newest first: nova joined after atlas, but atlas spoke last.
        d.live_sessions = vec![live("S2", "Nova", Some(100)), live("S1", "Atlas", Some(200))];
        assert_eq!(dispatch("what do you think?", &d), Dispatch::Prompt { session_id: "S1".into(), text: "what do you think?".into() });
        assert_eq!(target_label("what do you think?", &d).as_deref(), Some("atlas"));
        assert_eq!(target_label("@nova and you?", &d).as_deref(), Some("nova"), "a mention picks its agent");
        assert_eq!(target_label("@vega join us", &d).as_deref(), Some("+vega"), "+ means it would be summoned");
        // Nobody has replied yet: the newest session.
        d.live_sessions = vec![live("S2", "Nova", None), live("S1", "Atlas", None)];
        assert_eq!(dispatch("go", &d), Dispatch::Prompt { session_id: "S2".into(), text: "go".into() });
        let v = ThreadView::new("T1", d);
        assert_eq!(v.mode_session().map(|s| s.id.as_str()), Some("S2"), "Shift+Tab acts on the composer's target");
        assert_eq!(v.target().as_deref(), Some("nova"));
    }

    #[test]
    fn attachment_draft_keeps_its_recipient_until_the_last_chip_is_removed() {
        let file = std::env::temp_dir().join(format!("axel-tui-pin-{}", std::process::id()));
        std::fs::write(&file, b"attachment").unwrap();
        let mut d = data();
        let mut nova = d.live_sessions[0].clone();
        nova.id = "S2".into();
        nova.agent_name = "Nova".into();
        nova.last_reply_at = None;
        d.live_sessions[0].last_reply_at = Some(1);
        d.live_sessions.insert(0, nova);
        let mut v = ThreadView::new("T1", d.clone());
        v.handle_paste(file.to_str().unwrap());
        std::fs::remove_file(file).unwrap();
        assert!(v.composer.is_empty());
        assert_eq!(v.attachments.len(), 1);
        d.live_sessions[0].last_reply_at = Some(2);
        v.set_data(d.clone());
        assert_eq!(v.target().as_deref(), Some("atlas"));

        type_str(&mut v, "@nova hello");
        assert_eq!(v.target().as_deref(), Some("nova"));
        v.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(v.target().as_deref(), Some("atlas"));

        assert!(matches!(v.handle_key(key(KeyCode::BackTab)), ThreadAction::Send { session_id, cmd: SendCommand::SetMode { .. } } if session_id == "S1"));
        v.on_reply(Ok(SendReply::Ok));
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { session_id, cmd: SendCommand::Prompt { attachments, .. } } if session_id == "S1" && attachments.len() == 1));
        v.on_reply(Err("offline".into()));
        assert_eq!(v.target().as_deref(), Some("atlas"));
        assert_eq!(v.attachments.len(), 1);

        d.live_sessions[1].id = "replacement".into();
        v.set_data(d.clone());
        assert_eq!(v.mode_session().unwrap().id, "replacement");
        d.live_sessions.pop();
        v.set_data(d);
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Summon { agent, attachments, .. } if agent == "Atlas" && attachments.len() == 1));
        v.on_reply(Err("summon failed".into()));
        assert_eq!(v.target().as_deref(), Some("+atlas"));
        v.handle_key(key(KeyCode::Backspace));
        assert!(v.attachments.is_empty());
        assert_eq!(v.target().as_deref(), Some("nova"));
    }

    #[test]
    fn swarm_is_local_blocks_double_submit_and_preserves_failed_drafts() {
        let mut v = ThreadView::new("T1", data());
        let command = "/swarm nova,atlas $5 inspect the code";
        assert_eq!(target_label(command, &v.data).as_deref(), Some("swarm"));
        v.composer.set_text(command);
        assert_eq!(v.handle_compose_key(key(KeyCode::Enter)), ThreadAction::StartSwarm { command: command.into() });
        assert_eq!(v.handle_compose_key(key(KeyCode::Enter)), ThreadAction::None);
        v.on_swarm_reply(Err("adapter missing".into()));
        assert_eq!(v.composer.text(), command);
        assert!(matches!(v.handle_compose_key(key(KeyCode::Enter)), ThreadAction::StartSwarm { .. }));
        v.on_swarm_reply(Ok("swarm launched".into()));
        assert!(v.composer.text().is_empty());
        assert!(!v.sending);
    }

    #[test]
    fn swarm_rejects_attachments_without_dispatching_or_losing_them() {
        let mut v = ThreadView::new("T1", data());
        v.composer.set_text("/swarm nova,atlas $5 inspect this");
        v.attachments.push(PathBuf::from("report.txt"));
        assert_eq!(v.handle_compose_key(key(KeyCode::Enter)), ThreadAction::None);
        assert_eq!(v.attachments.len(), 1);
        assert!(!v.sending);
    }

    #[test]
    fn composer_submit_actions_and_escape() {
        let mut v = ThreadView::new("T1", data());
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ThreadAction::None, "empty composer sends nothing");
        type_str(&mut v, "run the tests");
        // The fixture's permission is pending: sending declines it and redirects (a steer).
        assert!(v.awaiting_answer());
        assert_eq!(v.help()[0], ("Enter", "decline & redirect"));
        assert_eq!(
            v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Prompt { text: "run the tests".into(), attachments: vec![], steer: true, skills: vec![] } }
        );
        assert!(v.composer.is_empty() && v.sending);
        assert_eq!(v.status.as_deref(), Some("declining · redirecting…"));
        v.on_reply(Ok(SendReply::Ok));
        type_str(&mut v, "@nova take over");
        assert_eq!(
            v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Summon { thread_id: "T1".into(), agent: "nova".into(), text: "@nova take over".into(), attachments: vec![], skills: vec![] }
        );
        v.on_reply(Err("spawn failed".into()));
        assert_eq!(v.status.as_deref(), Some("error: spawn failed"));
        // Ctrl+C with text clears; Esc with text goes to timeline focus; Esc empty → Back; Ctrl+C empty → Quit.
        type_str(&mut v, "draft");
        v.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(v.composer.is_empty());
        type_str(&mut v, "draft");
        assert_eq!(v.handle_key(key(KeyCode::Esc)), ThreadAction::None);
        assert_eq!(v.focus, Focus::Timeline);
        assert_eq!(v.composer.text(), "draft", "text kept");
        assert_eq!(v.handle_key(key(KeyCode::Esc)), ThreadAction::Back);
        v.composer.clear();
        v.focus = Focus::Composer;
        assert_eq!(v.handle_key(key(KeyCode::Esc)), ThreadAction::Back);
        assert_eq!(v.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), ThreadAction::Quit);
        // No target → status, no action.
        let mut empty = data();
        empty.live_sessions.clear();
        empty.last_agent_name = None;
        let mut v = ThreadView::new("T1", empty);
        type_str(&mut v, "hello");
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ThreadAction::None);
        assert!(v.status.as_deref().unwrap().contains("@name"));
    }

    #[test]
    fn attachments_chips_and_dispatch_carry_them() {
        let dir = std::env::temp_dir().join(format!("axel-tui-thread-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        std::fs::write(&f1, b"x").unwrap();
        std::fs::write(&f2, b"x").unwrap();
        let mut v = ThreadView::new("T1", data());
        v.handle_paste(&format!("{} {}", f1.display(), f2.display()));
        assert!(v.composer.is_empty());
        assert_eq!(v.attachments.len(), 2);
        v.handle_paste("not a path");
        assert_eq!(v.composer.text(), "not a path");
        // Backspace with text edits text; on empty composer it pops a chip; Ctrl+U clears text only.
        v.handle_key(key(KeyCode::Backspace));
        assert_eq!(v.composer.text(), "not a pat");
        v.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(v.composer.is_empty() && v.attachments.len() == 2);
        v.handle_key(key(KeyCode::Backspace));
        assert_eq!(v.attachments.len(), 1);
        // A message with chips sends them and clears the chips.
        type_str(&mut v, "look at this");
        let a = v.handle_key(key(KeyCode::Enter));
        match a {
            ThreadAction::Send { cmd: SendCommand::Prompt { text, attachments, .. }, .. } => {
                assert_eq!(text, "look at this");
                assert_eq!(attachments.len(), 1);
                assert!(attachments[0].ends_with("a.txt"));
            }
            other => panic!("expected prompt, got {other:?}"),
        }
        assert!(v.attachments.is_empty());
        v.on_reply(Ok(SendReply::Ok));
        // Attachments alone (no text) can be sent; summon carries them too.
        v.handle_paste(f2.to_str().unwrap());
        type_str(&mut v, "@nova see");
        match v.handle_key(key(KeyCode::Enter)) {
            ThreadAction::Summon { agent, attachments, .. } => {
                assert_eq!(agent, "nova");
                assert_eq!(attachments.len(), 1);
            }
            other => panic!("expected summon, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attachment_focus_cycling_selection_and_removal() {
        let mut v = ThreadView::new("T1", data());
        // Without chips Tab goes straight to the timeline and back.
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Timeline);
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Composer);
        v.attachments = vec![PathBuf::from("/x/a.png"), PathBuf::from("/x/b.txt"), PathBuf::from("/x/c.rs")];
        // composer → attachments → timeline → composer.
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Attachments);
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Timeline);
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Composer);
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Attachments);
        // selection moves with ←/→ and h/l, clamped at the edges
        assert_eq!(v.attach_sel, 0);
        v.handle_key(key(KeyCode::Left));
        assert_eq!(v.attach_sel, 0);
        v.handle_key(key(KeyCode::Right));
        v.handle_key(key(KeyCode::Char('l')));
        v.handle_key(key(KeyCode::Right));
        assert_eq!(v.attach_sel, 2, "clamped at the last chip");
        v.handle_key(key(KeyCode::Char('h')));
        assert_eq!(v.attach_sel, 1);
        // removing the middle chip keeps the selection on its right neighbour
        v.handle_key(key(KeyCode::Char('x')));
        assert_eq!(v.attachments, vec![PathBuf::from("/x/a.png"), PathBuf::from("/x/c.rs")]);
        assert_eq!(v.attach_sel, 1);
        assert_eq!(v.focus, Focus::Attachments);
        // removing the last chip moves the selection left
        v.handle_key(key(KeyCode::Delete));
        assert_eq!(v.attachments, vec![PathBuf::from("/x/a.png")]);
        assert_eq!(v.attach_sel, 0);
        // a printable char returns to the composer and is typed
        v.handle_key(key(KeyCode::Char('o')));
        assert_eq!(v.focus, Focus::Composer);
        assert_eq!(v.composer.text(), "o");
        v.composer.clear();
        // Esc returns to the composer; removing the only chip also returns
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Attachments);
        v.handle_key(key(KeyCode::Esc));
        assert_eq!(v.focus, Focus::Composer);
        v.handle_key(key(KeyCode::Tab));
        v.handle_key(key(KeyCode::Backspace));
        assert!(v.attachments.is_empty());
        assert_eq!(v.focus, Focus::Composer);
        // Enter from the attachments focus sends as usual
        v.attachments = vec![PathBuf::from("/x/a.png")];
        type_str(&mut v, "see");
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Attachments);
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { .. }));
        assert!(v.attachments.is_empty());
    }

    #[test]
    fn timeline_typing_switches_to_composer_and_hotkeys_work() {
        let mut v = ThreadView::new("T1", data());
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Timeline);
        assert_eq!(v.handle_key(key(KeyCode::Char('l'))), ThreadAction::OpenLog("S1".into()));
        v.handle_key(key(KeyCode::Char('x')));
        assert_eq!(v.focus, Focus::Composer);
        assert_eq!(v.composer.text(), "x");
        // l/g/G type in composer focus
        type_str(&mut v, "lgG");
        assert_eq!(v.composer.text(), "xlgG");
    }

    #[test]
    fn set_data_follows_or_keeps_cursor() {
        let mut v = ThreadView::new("T1", data());
        let mut d = data();
        d.items.push(item("a2", ItemKind::AssistantMessage, ItemBody::Text("Tests pass.".into()), 9_000));
        v.set_data(d.clone());
        assert_eq!(v.cursor, 4, "following: cursor moved to the new last row");
        // Scroll up, add more: cursor stays on the same row key.
        v.handle_key(key(KeyCode::Tab));
        v.handle_key(key(KeyCode::Up));
        v.handle_key(key(KeyCode::Up)); // on the fold (↑ from permission with option 0 moves up)
        assert!(matches!(v.current_row(), Some(Row::Fold(_))));
        d.items.insert(0, item("u0", ItemKind::UserMessage, ItemBody::Text("earlier".into()), 500));
        v.set_data(d);
        assert!(matches!(v.current_row(), Some(Row::Fold(_))));
        assert!(!v.follow);
        // log target without cursor session falls back to the live session
        let mut v2 = ThreadView::new("T1", ThreadData { live_sessions: data().live_sessions, ..Default::default() });
        assert_eq!(v2.log_target(), Some("S1".into()));
        v2.data.live_sessions.clear();
        assert_eq!(v2.log_target(), None);
    }

    fn queued_item(id: &str, text: &str) -> ThreadItem {
        let mut it = item(id, ItemKind::UserMessage, ItemBody::Text(text.into()), 7_000);
        it.agent = None;
        it.status = Some(ItemStatus::Pending);
        it
    }

    /// Mid-turn, with the fixture's permission already answered.
    fn busy_data() -> ThreadData {
        let mut d = data();
        d.agents[0].2 = axel_store::StatusState::Working;
        d.items[7].status = Some(ItemStatus::Allowed);
        d
    }

    #[test]
    fn a_picked_file_rides_through_queue_edit_steer_and_a_failed_send() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/design notes.md"), "notes").unwrap();
        let file = root.join("docs/design notes.md");
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);

        let mut v = ThreadView::new("T1", busy_data());
        v.files = crate::files::FileMenu::loaded("S1", &root, &["docs/design notes.md"]);
        type_str(&mut v, "review design");
        assert!(v.help().iter().any(|(k, _)| *k == "^G"));
        v.handle_key(ctrl('g'));
        assert_eq!(v.files.row_count(), 1);
        assert!(v.help().iter().any(|(k, _)| *k == "Esc"));
        v.handle_key(key(KeyCode::Enter));
        assert_eq!(v.composer.text(), "review ");
        assert_eq!(v.attachments, std::slice::from_ref(&file));
        // Picking it again does not attach it twice.
        type_str(&mut v, "des");
        v.handle_key(ctrl('g'));
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.attachments, std::slice::from_ref(&file));
        type_str(&mut v, "it");

        // A failed send gives the chip back; the next send carries it.
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Prompt { attachments, .. }, .. } if attachments == [file.clone()]));
        assert!(v.attachments.is_empty());
        v.on_reply(Ok(SendReply::Error { message: "offline".into() }));
        assert_eq!(v.attachments, std::slice::from_ref(&file));
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Prompt { text, attachments, .. }, .. } if text == "review it" && attachments == [file.clone()]));

        // Queued: the message keeps it through an edit and a steer.
        v.on_reply(Ok(SendReply::Queued { item_id: "queued-file".into() }));
        assert!(v.attachments.is_empty());
        let i = v.data.items.iter().position(|it| it.id == "queued-file").unwrap();
        assert_eq!(v.data.items[i].attachments, std::slice::from_ref(&file));
        v.edit_queued(i);
        v.handle_paste(" now");
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Edit { text, .. }, .. } if text == "review it now"));
        v.on_reply(Ok(SendReply::Ok));
        let i = v.data.items.iter().position(|it| it.id == "queued-file").unwrap();
        assert_eq!(v.data.items[i].attachments, [file]);
        assert!(matches!(v.handle_key(ctrl('s')),
            ThreadAction::Send { cmd: SendCommand::Steer { item_id }, .. } if item_id == "queued-file"));
    }

    #[test]
    fn a_pasted_image_rides_through_a_failed_send_queue_and_edit() {
        use crate::clipboard::tests::{PNG, clipboard, fake_wl_paste};
        let tmp = tempfile::tempdir().unwrap();
        let shot = tmp.path().join("shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut v = ThreadView::new("T1", busy_data());
        v.clipboard = clipboard(fake_wl_paste(tmp.path(), "text/plain image/png", &shot, "ignored"), tmp.path());
        let staging = v.clipboard.dir.clone();

        type_str(&mut v, "what is this");
        v.handle_key(ctrl('v'));
        assert_eq!(v.attachments.len(), 1, "{:?}", v.status);
        let image = v.attachments[0].clone();
        assert!(axel_acp::attach::is_staged(&image, &staging));
        assert_eq!(std::fs::read(&image).unwrap(), PNG);
        assert_eq!(v.composer.text(), "what is this", "an image leaves the text alone");

        // A failed send gives the chip back; the retry carries it.
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Prompt { attachments, .. }, .. } if attachments == [image.clone()]));
        v.on_reply(Ok(SendReply::Error { message: "offline".into() }));
        assert_eq!(v.attachments, std::slice::from_ref(&image));
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Prompt { attachments, .. }, .. } if attachments == [image.clone()]));

        // Queued, then edited: the message keeps it, and removing a chip never deletes the file.
        v.on_reply(Ok(SendReply::Queued { item_id: "queued-image".into() }));
        let i = v.data.items.iter().position(|it| it.id == "queued-image").unwrap();
        assert_eq!(v.data.items[i].attachments, std::slice::from_ref(&image));
        v.edit_queued(i);
        v.handle_paste(" please");
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Edit { text, .. }, .. } if text == "what is this please"));
        v.on_reply(Ok(SendReply::Ok));
        let i = v.data.items.iter().position(|it| it.id == "queued-image").unwrap();
        assert_eq!(v.data.items[i].attachments, std::slice::from_ref(&image));
        v.attachments = vec![image.clone()];
        v.remove_attachment(0);
        assert!(image.exists());
    }

    #[test]
    fn ctrl_v_pastes_text_and_says_why_it_cannot_paste() {
        use crate::clipboard::tests::{clipboard, fake_wl_paste};
        let tmp = tempfile::tempdir().unwrap();
        let ctrl_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);
        let mut v = ThreadView::new("T1", data());
        let file = tmp.path().join("notes.md");
        std::fs::write(&file, "x").unwrap();
        // Text goes the bracketed-paste way: prose is typed, a file path becomes a chip.
        v.clipboard = clipboard(fake_wl_paste(tmp.path(), "text/plain", &file, "hello there"), tmp.path());
        v.handle_key(ctrl_v);
        assert_eq!(v.composer.text(), "hello there");
        v.composer.clear();
        v.clipboard = clipboard(fake_wl_paste(tmp.path(), "text/plain", &file, &file.display().to_string()), tmp.path());
        v.handle_key(ctrl_v);
        assert_eq!(v.attachments, [file.canonicalize().unwrap()]);
        assert!(v.composer.is_empty());
        // An image that is no image is refused, and nothing is staged.
        let bogus = tmp.path().join("bogus.png");
        std::fs::write(&bogus, "not a png").unwrap();
        v.clipboard = clipboard(fake_wl_paste(tmp.path(), "image/png", &bogus, ""), tmp.path());
        v.handle_key(ctrl_v);
        assert!(v.status_is_error && v.attachments.len() == 1, "{:?}", v.status);
        assert!(!v.clipboard.dir.exists() || std::fs::read_dir(&v.clipboard.dir).unwrap().count() == 0);
        // No tool: a status line, not a crash.
        v.clipboard = clipboard(tmp.path().join("wl-paste-missing"), tmp.path());
        v.handle_key(ctrl_v);
        assert!(v.status_is_error && v.status.as_deref().is_some_and(|s| s.contains("wl-paste-missing")), "{:?}", v.status);
    }

    #[test]
    fn a_draft_holds_its_staged_images() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = ThreadView::new("T1", data());
        v.clipboard.dir = tmp.path().to_path_buf();
        let image = axel_acp::attach::stage_image(b"GIF89a", tmp.path(), 100).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let age = |p: &PathBuf| std::fs::File::options().append(true).open(p).unwrap().set_modified(old).unwrap();
        age(&image);
        v.attachments.push(image.clone());
        v.before_draw();
        let mtime = || std::fs::metadata(&image).unwrap().modified().unwrap();
        assert!(mtime() > old, "the draft refreshed its lease");
        age(&image);
        v.before_draw();
        assert_eq!(mtime(), old, "at most once an hour");
    }

    #[test]
    fn file_search_follows_the_recipient_and_is_off_for_remote_ones() {
        let store = axel_store::Store::open_memory().unwrap();
        let mut d = data();
        let mut v = ThreadView::new("T1", d.clone());
        v.refresh_menus(&store);
        assert!(v.files.available(), "a local managed recipient");
        d.live_sessions[0].host = Some("mini".into());
        v.set_data(d);
        v.refresh_menus(&store);
        assert!(!v.files.available());
        assert!(matches!(v.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)), ThreadAction::None));
        assert!(v.status_is_error, "^G says why there is no search");
        assert!(!v.help().iter().any(|(k, _)| *k == "^G"));
    }

    #[test]
    fn arrows_in_the_composer_browse_prompt_history() {
        let mut d = data();
        let mut second = item("u2", ItemKind::UserMessage, ItemBody::Text("now run clippy".into()), 8_000);
        second.agent = None;
        let mut other = item("u3", ItemKind::UserMessage, ItemBody::Text("from a teammate".into()), 8_500);
        other.agent = None;
        other.author = Some("ana".into());
        d.items.push(second);
        d.items.push(other);
        let mut v = ThreadView::new("T1", d);
        assert_eq!(v.history(), vec!["Fix the login bug", "now run clippy"], "own prompts only");
        let cursor = v.cursor;
        type_str(&mut v, "draft");
        v.handle_key(key(KeyCode::Up));
        assert_eq!(v.composer.text(), "now run clippy");
        assert_eq!(v.cursor, cursor, "the timeline cursor does not move");
        v.handle_key(key(KeyCode::Up));
        assert_eq!(v.composer.text(), "Fix the login bug");
        v.handle_key(key(KeyCode::Up));
        assert_eq!(v.composer.text(), "Fix the login bug", "clamped at the oldest");
        v.handle_key(key(KeyCode::Down));
        assert_eq!(v.composer.text(), "now run clippy");
        v.handle_key(key(KeyCode::Down));
        assert_eq!(v.composer.text(), "draft", "past the newest restores the draft");
        v.handle_key(key(KeyCode::Down));
        assert_eq!(v.composer.text(), "draft");
        // Editing a recalled entry starts a fresh browse from the edited text.
        v.handle_key(key(KeyCode::Up));
        type_str(&mut v, "!");
        assert_eq!(v.composer.text(), "now run clippy!");
        v.handle_key(key(KeyCode::Up));
        v.handle_key(key(KeyCode::Down));
        assert_eq!(v.composer.text(), "now run clippy!");
        // Sending adds to the history right away, deduplicated.
        v.composer.clear();
        type_str(&mut v, "Fix the login bug");
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { .. }));
        v.on_reply(Ok(SendReply::Ok));
        assert_eq!(v.history(), vec!["now run clippy", "Fix the login bug"]);
        // PgUp still scrolls the timeline from the composer.
        v.handle_key(key(KeyCode::PageUp));
        assert_eq!(v.cursor, 0);
    }

    #[test]
    fn sending_mid_turn_shows_the_message_as_queued() {
        let mut v = ThreadView::new("T1", busy_data());
        type_str(&mut v, "also check logout");
        assert_eq!(
            v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Prompt { text: "also check logout".into(), attachments: vec![], steer: false, skills: vec![] } }
        );
        v.on_reply(Ok(SendReply::Queued { item_id: "q1".into() }));
        let q = v.queued();
        assert_eq!(q.len(), 1, "shown before the store refresh");
        assert_eq!(v.data.items[q[0]].body, ItemBody::Text("also check logout".into()));
        assert!(v.rows().iter().all(|r| r.key(&v.data.items) != "q1"), "not a timeline row");
        assert!(v.status.as_deref().unwrap().contains("queued"));
        // The store's copy replaces the optimistic one.
        let mut d = busy_data();
        d.items.push(queued_item("q1", "also check logout"));
        v.set_data(d);
        assert_eq!(v.queued().len(), 1);
    }

    #[test]
    fn failed_send_gives_the_text_back() {
        let mut v = ThreadView::new("T1", data());
        type_str(&mut v, "important prompt");
        v.handle_key(key(KeyCode::Enter));
        assert!(v.composer.is_empty());
        v.on_reply(Ok(SendReply::Error { message: "host unreachable".into() }));
        assert_eq!(v.composer.text(), "important prompt");
        assert!(v.status.as_deref().unwrap().starts_with("error"));
    }

    #[test]
    fn failed_send_restores_the_texts_pin_even_with_a_new_attachment() {
        let mut v = ThreadView::new("T1", data());
        type_str(&mut v, "original prompt");
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { session_id, .. } if session_id == "S1"));

        let mut refreshed = v.data.clone();
        let mut nova = refreshed.live_sessions[0].clone();
        nova.id = "S2".into();
        nova.agent_name = "Nova".into();
        nova.last_reply_at = Some(i64::MAX);
        refreshed.live_sessions.insert(0, nova);
        v.set_data(refreshed);
        let path = std::env::temp_dir().join(format!("axel-tui-in-flight-{}", std::process::id()));
        std::fs::write(&path, b"attachment").unwrap();
        v.handle_paste(path.to_str().unwrap());
        std::fs::remove_file(path).unwrap();
        assert_eq!(v.target().as_deref(), Some("nova"));

        v.on_reply(Err("offline".into()));
        assert_eq!(v.composer.text(), "original prompt");
        assert_eq!(v.target().as_deref(), Some("atlas"));
        assert_eq!(v.attachments.len(), 1);
    }

    #[test]
    fn a_send_that_failed_but_arrived_clears_the_text_it_gave_back() {
        let arrived = |id: &str, text: &str| {
            let mut d = data();
            let mut it = item(id, ItemKind::UserMessage, ItemBody::Text(text.into()), 9_000);
            it.agent = None;
            d.items.push(it);
            d
        };
        let fail = |v: &mut ThreadView, text: &str| {
            type_str(v, text);
            v.handle_key(key(KeyCode::Enter));
            v.on_reply(Ok(SendReply::Error { message: "host unreachable: timed out".into() }));
            assert_eq!(v.composer.text(), text);
        };
        // The host answered too late, but it has the message.
        let mut v = ThreadView::new("T1", data());
        fail(&mut v, "important prompt");
        v.set_data(data());
        assert_eq!(v.composer.text(), "important prompt", "not on the thread: the text stays");
        v.set_data(arrived("u9", "important prompt"));
        assert!(v.composer.is_empty(), "on the thread: nothing left to send");
        assert_eq!(v.status.as_deref(), Some("sent"));
        assert!(!v.status_is_error);

        // The same words sent before the failure are not this message.
        let mut v = ThreadView::new("T1", arrived("u9", "again"));
        fail(&mut v, "again");
        v.set_data(arrived("u9", "again"));
        assert_eq!(v.composer.text(), "again");

        // Text edited since is a new draft.
        let mut v = ThreadView::new("T1", data());
        fail(&mut v, "important prompt");
        type_str(&mut v, " and more");
        v.set_data(arrived("u9", "important prompt"));
        assert_eq!(v.composer.text(), "important prompt and more");

        // Sent again by hand: the second send's draft is not cleared by the first's arrival.
        let mut v = ThreadView::new("T1", data());
        fail(&mut v, "important prompt");
        v.handle_key(key(KeyCode::Enter));
        v.on_reply(Ok(SendReply::Ok));
        type_str(&mut v, "important prompt");
        v.set_data(arrived("u9", "important prompt"));
        assert_eq!(v.composer.text(), "important prompt");
    }

    #[test]
    fn ctrl_s_steers_typed_text_or_the_next_queued_message() {
        let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        let mut d = busy_data();
        d.items.push(queued_item("q1", "first"));
        d.items.push(queued_item("q2", "second"));
        let mut v = ThreadView::new("T1", d);
        assert!(v.help().iter().any(|(k, _)| *k == "^S"));
        // With text: send it now as a steer.
        type_str(&mut v, "stop, do this instead");
        assert_eq!(
            v.handle_key(ctrl_s),
            ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Prompt { text: "stop, do this instead".into(), attachments: vec![], steer: true, skills: vec![] } }
        );
        v.on_reply(Ok(SendReply::Queued { item_id: "q3".into() }));
        // Empty composer: steer the oldest queued message.
        assert_eq!(v.handle_key(ctrl_s), ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Steer { item_id: "q1".into() } });
        v.on_reply(Ok(SendReply::Ok));
        // Idle thread with nothing queued: ^S does nothing.
        let mut idle_data = data();
        idle_data.agents[0].2 = axel_store::StatusState::Idle;
        let mut idle = ThreadView::new("T1", idle_data);
        assert_eq!(idle.handle_key(ctrl_s), ThreadAction::None);
        assert!(!idle.help().iter().any(|(k, _)| *k == "^S"));
    }

    #[test]
    fn queue_edit_shows_and_switches_the_queued_sessions_mode() {
        let mut d = busy_data();
        let mut nova = d.live_sessions[0].clone();
        nova.id = "S2".into();
        nova.agent_name = "Nova".into();
        nova.last_reply_at = Some(i64::MAX);
        d.live_sessions.insert(0, nova);
        d.items.push(queued_item("q1", "@nova review the logs"));
        let mut v = ThreadView::new("T1", d);
        assert_eq!(v.target().as_deref(), Some("nova"));
        v.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(v.target().as_deref(), Some("atlas"));
        assert!(matches!(v.handle_key(key(KeyCode::BackTab)), ThreadAction::Send { session_id, cmd: SendCommand::SetMode { .. } } if session_id == "S1"));
        v.on_reply(Ok(SendReply::Ok));
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { session_id, cmd: SendCommand::Edit { .. } } if session_id == "S1"));
    }

    #[test]
    fn a_message_sent_into_the_turn_can_be_edited_until_the_agent_reads_it() {
        let mut d = busy_data();
        let mut sent = queued_item("s1", "also check logout");
        sent.steering = true;
        d.items.push(sent);
        let mut v = ThreadView::new("T1", d.clone());
        assert!(v.help().contains(&("Enter", "send into turn")) && v.help().contains(&("^S", "interrupt & send")));
        assert!(v.help().contains(&("⌥↑", "edit")));
        // ⌥↑ on an empty composer: the latest one, in place.
        assert_eq!(v.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)), ThreadAction::None);
        assert_eq!((v.composer.text().as_str(), v.editing.as_deref()), ("also check logout", Some("s1")));
        // The agent read it before the edit was saved: the edit ends, the text stays.
        v.composer.set_text("also check logout and signup");
        let mut read = d.clone();
        read.items.last_mut().unwrap().status = Some(ItemStatus::Completed);
        v.set_data(read);
        assert!(v.editing.is_none());
        assert_eq!(v.composer.text(), "also check logout and signup", "nothing typed is lost");
        assert!(v.status.as_deref().unwrap().contains("Enter sends it as a new message"));
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { cmd: SendCommand::Prompt { .. }, .. }), "Enter now sends it");
        // An edit the host refuses (read meanwhile) keeps its text in the composer.
        let mut v = ThreadView::new("T1", d);
        v.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        v.composer.set_text("edited");
        assert!(matches!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { cmd: SendCommand::Edit { .. }, .. }));
        v.on_reply(Ok(SendReply::Error { message: "the agent has read that message already".into() }));
        assert_eq!(v.composer.text(), "edited");
        assert!(v.status.as_deref().unwrap().contains("Enter sends it as a new message"), "{:?}", v.status);
    }

    #[test]
    fn a_skill_survives_queue_edit_and_a_failed_send() {
        let mut v = ThreadView::new("T1", busy_data());
        let skill = SkillRef { name: "notes".into(), path: "/project/notes/SKILL.md".into() };
        v.composer.set_text_with_skills("Use $notes", vec![skill.clone()]);
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Prompt { skills, .. }, .. } if skills == [skill.clone()]));
        v.on_reply(Ok(SendReply::Error { message: "offline".into() }));
        assert_eq!(v.composer.skills(), std::slice::from_ref(&skill));
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Prompt { skills, .. }, .. } if skills == [skill.clone()]));
        v.on_reply(Ok(SendReply::Queued { item_id: "queued-skill".into() }));
        let i = v.data.items.iter().position(|it| it.id == "queued-skill").unwrap();
        v.edit_queued(i);
        v.handle_paste(" on this draft");
        assert!(matches!(v.handle_key(key(KeyCode::Enter)),
            ThreadAction::Send { cmd: SendCommand::Edit { text, skills, .. }, .. }
            if text == "Use $notes on this draft" && skills == [skill]));
    }

    #[test]
    fn queue_focus_selects_steers_edits_and_removes() {
        let mut d = busy_data();
        d.items.push(queued_item("q1", "first"));
        d.items.push(queued_item("q2", "second"));
        let mut v = ThreadView::new("T1", d.clone());
        // Tab: composer → queue (no chips) → timeline → composer.
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Queue);
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Timeline);
        v.handle_key(key(KeyCode::Tab));
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Queue);
        // ↓ selects within the queue, not the timeline.
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Down));
        assert_eq!(v.queue_sel, 1);
        assert_eq!(v.cursor, 3);
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Steer { item_id: "q2".into() } });
        v.on_reply(Ok(SendReply::Ok));
        // e: edit in place. The message stays queued while its text is in the composer.
        v.handle_key(key(KeyCode::Up));
        assert_eq!(v.handle_key(key(KeyCode::Char('e'))), ThreadAction::None);
        assert_eq!((v.composer.text().as_str(), v.editing.as_deref()), ("first", Some("q1")));
        assert_eq!(v.focus, Focus::Composer);
        assert_eq!(v.queued().len(), 2, "still queued while edited");
        assert!(v.help().contains(&("Enter", "save edit")));
        // Enter saves it over the message: no new message is sent.
        v.composer.set_text("first, fixed");
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Edit { item_id: "q1".into(), text: "first, fixed".into(), skills: vec![] } });
        v.on_reply(Ok(SendReply::Ok));
        assert!(v.editing.is_none() && v.composer.is_empty());
        assert!(v.data.items.iter().any(|it| it.id == "q1" && it.body == ItemBody::Text("first, fixed".into())), "shown at once");
        // Esc cancels an edit, leaving the message as it was.
        v.handle_key(key(KeyCode::Tab));
        v.handle_key(key(KeyCode::Up));
        v.handle_key(key(KeyCode::Char('e')));
        v.handle_key(key(KeyCode::Esc));
        assert!(v.editing.is_none() && v.composer.is_empty());
        // e with text in the composer is refused.
        v.composer.set_text("draft");
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Queue);
        assert_eq!(v.handle_key(key(KeyCode::Char('e'))), ThreadAction::None);
        assert!(v.editing.is_none());
        v.composer.clear();
        v.queue_sel = 1;
        // x removes; the last one gone returns focus to the composer.
        assert_eq!(v.handle_key(key(KeyCode::Char('x'))), ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Dequeue { item_id: "q2".into() } });
        v.on_reply(Ok(SendReply::Ok));
        assert_eq!(v.handle_key(key(KeyCode::Char('x'))), ThreadAction::Send { session_id: "S1".into(), cmd: SendCommand::Dequeue { item_id: "q1".into() } });
        v.on_reply(Ok(SendReply::Ok));
        assert!(v.queued().is_empty());
        assert_eq!(v.focus, Focus::Composer);
        // A refresh that drops the queue while focused also returns to the composer.
        let mut v = ThreadView::new("T1", d);
        v.handle_key(key(KeyCode::Tab));
        v.set_data(busy_data());
        assert_eq!(v.focus, Focus::Composer);
    }

    #[test]
    fn shift_tab_cycles_the_session_mode_and_the_wheel_scrolls() {
        let mut v = ThreadView::new("T1", busy_data());
        assert_eq!(v.mode_session().unwrap().mode, RuntimeMode::Autopilot);
        let mut seen = vec![];
        for _ in 0..4 {
            match v.handle_key(key(KeyCode::BackTab)) {
                ThreadAction::Send { session_id, cmd: SendCommand::SetMode { mode } } => {
                    assert_eq!(session_id, "S1");
                    seen.push(mode);
                }
                other => panic!("expected SetMode, got {other:?}"),
            }
            v.on_reply(Ok(SendReply::Ok));
        }
        assert_eq!(seen, vec![RuntimeMode::Supervised, RuntimeMode::Edits, RuntimeMode::Plan, RuntimeMode::Autopilot]);
        assert_eq!(v.focus, Focus::Composer, "Shift+Tab no longer moves focus");
        // No managed session: nothing to switch.
        let mut d = busy_data();
        d.live_sessions[0].managed = false;
        let mut p = ThreadView::new("T1", d);
        assert_eq!(p.handle_key(key(KeyCode::BackTab)), ThreadAction::None);
        // The wheel scrolls the timeline and never touches the composer's history.
        type_str(&mut v, "draft");
        let last = v.cursor;
        v.scroll(-3);
        assert_eq!(v.cursor, last - 3);
        assert!(!v.follow);
        assert_eq!(v.composer.text(), "draft");
        v.scroll(100);
        assert_eq!(v.cursor, last);
        assert!(v.follow);
    }

    /// The fixture's turn, finished: a last message and the turn's end.
    fn finished() -> ThreadData {
        let mut d = fixtures::data();
        d.items.push(fixtures::item("a2", ItemKind::AssistantMessage, ItemBody::Text("Fixed: the token was never refreshed.".into()), 9_000));
        d.items.push(fixtures::item("e1", ItemKind::TurnEnd, ItemBody::Empty, 9_100));
        d
    }

    #[test]
    fn ctrl_o_declutters_the_thread_and_ctrl_o_again_brings_it_all_back() {
        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        let mut v = ThreadView::new("T1", finished());
        let items = v.data.items.clone();
        let cluttered = v.rows();
        assert_eq!(v.hidden(), crate::declutter::Quiet::default());

        assert_eq!(v.handle_key(ctrl_o), ThreadAction::Declutter(true));
        // Your message, one line for the work, the approval still waiting, the reply.
        assert_eq!(
            v.rows(),
            vec![Row::Prose(0), Row::Quiet { after: Some(0), idxs: vec![1, 2, 3, 4, 5, 6] }, Row::Choice(7), Row::Prose(8)]
        );
        let hidden = v.hidden();
        assert_eq!((hidden.hidden().updates, hidden.hidden().tool_calls), (1, 5));
        assert_eq!(v.cursor, 3, "following: the cursor stays on the newest row");
        assert!(v.pending_choice().is_some(), "the approval is still answerable");

        assert_eq!(v.handle_key(ctrl_o), ThreadAction::Declutter(false));
        assert_eq!(v.rows(), cluttered, "off shows exactly what it showed before");
        assert_eq!(v.data.items, items, "switching changes no item");
    }

    #[test]
    fn ctrl_o_works_from_the_composer_pane_with_text_typed() {
        let mut v = ThreadView::new("T1", finished());
        v.compose_only = true;
        v.composer.set_text("half a thought");
        assert_eq!(v.handle_compose_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)), ThreadAction::Declutter(true));
        assert_eq!(v.composer.text(), "half a thought", "the draft stays");
        assert!(v.help().iter().any(|(k, _)| *k == "^O"));
    }

    #[test]
    fn a_quiet_line_is_keyed_by_the_row_before_it() {
        let mut d = finished();
        d.declutter = true;
        let v = ThreadView::new("T1", d.clone());
        let quiet = v.rows().into_iter().find(|r| matches!(r, Row::Quiet { .. })).unwrap();
        assert_eq!(quiet.key(&v.data.items), "quiet:u1");
        // More hidden work arrives: the same line, grown.
        d.items.insert(2, fixtures::tool("t0", "Read Cargo.toml", "read", 2_500));
        let v = ThreadView::new("T1", d.clone());
        let grown = v.rows().into_iter().find(|r| matches!(r, Row::Quiet { .. })).unwrap();
        assert_eq!(grown.key(&v.data.items), "quiet:u1");
        // The top of the window has nothing before it.
        d.items.remove(0);
        let v = ThreadView::new("T1", d);
        assert_eq!(v.rows()[0].key(&v.data.items), "quiet:top");
    }

    #[test]
    fn space_on_a_quiet_line_opens_the_work_in_place_and_shift_space_folds_it_back() {
        let mut d = finished();
        d.declutter = true;
        let mut v = ThreadView::new("T1", d);
        v.handle_key(key(KeyCode::Tab)); // timeline focus
        v.cursor = 1;
        assert!(matches!(v.current_row(), Some(Row::Quiet { .. })));
        v.handle_key(key(KeyCode::Char(' ')));
        // The interim message and its run of tool calls, where the line was.
        assert_eq!(v.rows(), vec![Row::Prose(0), Row::Prose(1), Row::Fold(vec![2, 3, 4, 5, 6]), Row::Choice(7), Row::Prose(8)]);
        v.handle_key(shift_space());
        assert!(matches!(v.rows()[1], Row::Quiet { .. }));
    }

    #[test]
    fn held_back_is_an_agents_work_in_one_stretch_whether_or_not_declutter_is_on() {
        let d = finished(); // declutter off
        let ids = |items: Vec<ThreadItem>| items.into_iter().map(|it| it.id).collect::<Vec<_>>();
        assert_eq!(ids(ThreadView::held_back(&d, "u1", "atlas")), ["a1", "t1", "t2", "t3", "t4", "t5"]);
        assert!(ThreadView::held_back(&d, "u1", "nova").is_empty(), "nothing of an agent that wasn't there");
        assert!(ThreadView::held_back(&d, "gone", "atlas").is_empty(), "a stretch that left the window");
    }
}
