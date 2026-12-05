//! Declutter (RFD 0008): which items of a thread a decluttered view shows.
//!
//! Pure, and a view only: [`shown`] reads a [`ThreadData`] and says, per
//! item, whether it is drawn.  Nothing is removed from the data, so sending,
//! reply targets and agent states see the whole thread either way.
//!
//! The owner's messages, permissions and questions (pending or answered) and
//! errors always show.  Of an agent, a decluttered thread shows what its
//! level says ([`Declutter`]): everything, its outcomes (the last message of
//! each finished turn), or only its replies (that, for turns a person started).  A turn still running
//! shows nothing of its prose yet: its last message isn't known until it
//! ends, and the stream prints a row once.

use std::collections::{HashMap, HashSet};

use crate::model::{AgentColor, Declutter, ItemBody, ItemKind, ThreadData, ThreadItem};

/// A turn: a session and the turn's number in it.
type TurnKey<'a> = (&'a str, i64);

fn turn_key(it: &ThreadItem) -> TurnKey<'_> {
    (it.session_id.as_str(), it.turn)
}

/// Whether `it` is a message one agent sent another (it sits in the
/// recipient's session, under the sender's badge).
fn is_relay(it: &ThreadItem) -> bool {
    it.kind == ItemKind::UserMessage && it.agent.is_some()
}

/// Whether `it` is a message a person wrote: the owner, or another participant.
fn is_from_person(it: &ThreadItem) -> bool {
    it.kind == ItemKind::UserMessage && it.agent.is_none()
}

/// The level `agent` is shown at: what the owner set, else the default.
pub fn level_of(data: &ThreadData, agent: &str) -> Declutter {
    data.declutter_levels.iter().find(|(n, _)| n.eq_ignore_ascii_case(agent)).map_or_else(Declutter::default, |(_, l)| *l)
}

/// What is known of each turn in the window.
#[derive(Default)]
struct TurnFacts {
    /// A person's message is in it.
    by_person: bool,
    /// An agent's message is in it.
    by_agent: bool,
    /// Its end is in the window.
    ended: bool,
    /// Its last assistant message.
    last_reply: Option<usize>,
}

impl TurnFacts {
    /// A person started it, or nothing in the window says who did: a turn
    /// whose start has scrolled out of the window is shown, not guessed away.
    fn addressed(&self) -> bool {
        self.by_person || !self.by_agent
    }
}

/// What an item is, in the terms a decluttered thread is described in: the
/// taxonomy the levels are defined over, and the words the UI counts in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// A person's message: the owner's, or another participant's.
    Yours,
    /// Something that waits on you or went wrong: a permission, a question,
    /// its answer, an error.
    Request,
    /// The last message of a finished turn a person started: an agent's
    /// reply to you.
    Reply,
    /// The last message of a finished turn another agent started: its
    /// report back to that agent.
    Report,
    /// Any other prose of an agent: said along the way, or in a turn that
    /// is still running.
    Update,
    /// A message one agent sent another.
    AgentMessage,
    ToolCall,
    Thought,
    /// The end of a turn: the change line under its last message.
    TurnEnd,
}

/// What is known of the thread's turns and sessions: what [`parts`] and
/// [`shown`] read the items against.
struct Facts<'a> {
    /// Whose session each is: its agent's own items say, and a relayed
    /// message names its recipient.
    session_agent: HashMap<&'a str, &'a str>,
    turns: HashMap<TurnKey<'a>, TurnFacts>,
    newest_turn: HashMap<&'a str, i64>,
    live: HashSet<&'a str>,
}

impl<'a> Facts<'a> {
    fn of(data: &'a ThreadData) -> Self {
        let mut f = Facts { session_agent: HashMap::new(), turns: HashMap::new(), newest_turn: HashMap::new(), live: data.live_sessions.iter().map(|s| s.id.as_str()).collect() };
        for (i, it) in data.items.iter().enumerate() {
            let owner_of_session = match it.kind {
                ItemKind::UserMessage => it.relay_to.as_deref(),
                ItemKind::Answer => None,
                _ => it.agent.as_ref().map(|(n, _)| n.as_str()),
            };
            if let Some(name) = owner_of_session {
                f.session_agent.entry(it.session_id.as_str()).or_insert(name);
            }
            let turn = f.turns.entry(turn_key(it)).or_default();
            match it.kind {
                ItemKind::UserMessage if is_relay(it) => turn.by_agent = true,
                ItemKind::UserMessage => turn.by_person = true,
                ItemKind::AssistantMessage => turn.last_reply = Some(i),
                ItemKind::TurnEnd => turn.ended = true,
                _ => {}
            }
            let newest = f.newest_turn.entry(it.session_id.as_str()).or_insert(it.turn);
            *newest = (*newest).max(it.turn);
        }
        f
    }

    fn turn<'s>(&'s self, it: &'s ThreadItem) -> &'s TurnFacts {
        &self.turns[&turn_key(it)]
    }

    /// A turn is over when its end is here, when its session went on to
    /// another turn, or when its session is: one that died mid-turn never
    /// wrote an end.
    fn is_over(&self, it: &ThreadItem) -> bool {
        let session = it.session_id.as_str();
        self.turn(it).ended || self.newest_turn.get(session).is_some_and(|n| *n > it.turn) || !self.live.contains(session)
    }

    /// The level of the agent whose session `it` sits in.
    fn level(&self, data: &ThreadData, it: &ThreadItem) -> Declutter {
        self.session_agent.get(it.session_id.as_str()).map_or_else(Declutter::default, |a| level_of(data, a))
    }

    fn part(&self, i: usize, it: &ThreadItem) -> Part {
        match it.kind {
            ItemKind::Permission | ItemKind::Question | ItemKind::Answer | ItemKind::Error => Part::Request,
            ItemKind::UserMessage if is_from_person(it) => Part::Yours,
            ItemKind::UserMessage => Part::AgentMessage,
            ItemKind::ToolCall => Part::ToolCall,
            ItemKind::Thought => Part::Thought,
            ItemKind::TurnEnd => Part::TurnEnd,
            ItemKind::AssistantMessage => {
                let turn = self.turn(it);
                if turn.last_reply != Some(i) || !self.is_over(it) {
                    Part::Update
                } else if turn.addressed() {
                    Part::Reply
                } else {
                    Part::Report
                }
            }
        }
    }
}

/// Per item of `data.items`, what it is (see [`Part`]).  The same whether
/// or not the thread is decluttered, and whatever the levels.
pub fn parts(data: &ThreadData) -> Vec<Part> {
    let facts = Facts::of(data);
    data.items.iter().enumerate().map(|(i, it)| facts.part(i, it)).collect()
}

/// Whether a decluttered thread draws a part of an agent shown at `level`.
/// What you wrote and what waits on you show at every level; a message
/// between agents and a turn's end depend on more than the level (see
/// [`shown`]).
pub fn level_shows(level: Declutter, part: Part) -> bool {
    matches!(
        (part, level),
        (Part::Yours | Part::Request | Part::Reply, _)
            | (_, Declutter::Everything)
            | (Part::Report, Declutter::Outcomes)
    )
}

/// Per item of `data.items`, whether a decluttered thread draws it.
/// Every item shows while declutter is off.
pub fn shown(data: &ThreadData) -> Vec<bool> {
    let items = &data.items;
    if !data.declutter {
        return vec![true; items.len()];
    }
    let facts = Facts::of(data);
    items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let level = facts.level(data, it);
            match facts.part(i, it) {
                // Between two agents: only when the owner watches one of them.
                Part::AgentMessage => it.agent.as_ref().map(|(n, _)| level_of(data, n)) == Some(Declutter::Everything) || level == Declutter::Everything,
                // The change line belongs under the turn's last message: it
                // shows when that message would.
                Part::TurnEnd => {
                    let last = if facts.turn(it).addressed() { Part::Reply } else { Part::Report };
                    level == Declutter::Everything || (facts.is_over(it) && level_shows(level, last))
                }
                part => level_shows(level, part),
            }
        })
        .collect()
}

/// How much a decluttered thread hides, by what it is (see [`Part`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hidden {
    pub updates: usize,
    pub reports: usize,
    pub agent_messages: usize,
    pub tool_calls: usize,
}

impl Hidden {
    /// Messages of every kind: what the composer's `DCLT n hidden` counts.
    pub fn messages(&self) -> usize {
        self.updates + self.reports + self.agent_messages
    }

    pub fn is_empty(&self) -> bool {
        self.messages() + self.tool_calls == 0
    }

    fn add(&mut self, other: Hidden) {
        self.updates += other.updates;
        self.reports += other.reports;
        self.agent_messages += other.agent_messages;
        self.tool_calls += other.tool_calls;
    }

    /// `3 updates · 1 report · 2 agent messages · 65 tool calls`: each kind
    /// there is some of, in that order.  Empty when there is none.
    pub fn label(&self) -> String {
        use axel_i18n::t;
        let mut parts: Vec<String> = Vec::new();
        let mut count = |n: usize, one: &str, many: String| match n {
            0 => {}
            1 => parts.push(one.to_string()),
            _ => parts.push(many),
        };
        count(self.updates, t!("1 update"), t!("{n} updates", n = self.updates));
        count(self.reports, t!("1 report"), t!("{n} reports", n = self.reports));
        count(self.agent_messages, t!("1 agent message"), t!("{n} agent messages", n = self.agent_messages));
        count(self.tool_calls, t!("1 tool call"), t!("{n} tool calls", n = self.tool_calls));
        parts.join(" · ")
    }
}

/// What a decluttered thread hides of one agent between two rows it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuietAgent {
    pub name: String,
    pub color: Option<AgentColor>,
    /// How much, by kind.  A message between agents counts for its sender.
    pub hidden: Hidden,
    /// Its newest hidden prose, as an item index: what it last said.
    pub last_message: Option<usize>,
    /// Its hidden tool calls, as item indices.
    pub tools: Vec<usize>,
}

/// The work between two rows a decluttered thread shows: an activity line
/// per agent, in order of appearance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Quiet {
    pub agents: Vec<QuietAgent>,
}

impl Quiet {
    /// How much is hidden, over every agent.
    pub fn hidden(&self) -> Hidden {
        let mut total = Hidden::default();
        for a in &self.agents {
            total.add(a.hidden);
        }
        total
    }
}

/// Whether a hidden item is work worth a line: a message or a tool call.
/// A thought, or a turn's end, hides without a trace.
pub fn counts(it: &ThreadItem) -> bool {
    match it.kind {
        ItemKind::AssistantMessage | ItemKind::ToolCall => true,
        ItemKind::UserMessage => is_relay(it),
        ItemKind::TurnEnd => matches!(it.body, ItemBody::Changes { .. }),
        _ => false,
    }
}

/// Whether a hidden item is `agent`'s work: what it did or said, and
/// what other agents sent it.
pub fn is_work_of(it: &ThreadItem, agent: &str) -> bool {
    it.agent.as_ref().is_some_and(|(n, _)| n.eq_ignore_ascii_case(agent)) || it.relay_to.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(agent))
}

/// Sum up the hidden items `idxs` of `data`, per agent.
pub fn quiet(data: &ThreadData, idxs: &[usize]) -> Quiet {
    let items = &data.items;
    let facts = Facts::of(data);
    let mut q = Quiet::default();
    for &i in idxs {
        let it = &items[i];
        let part = facts.part(i, it);
        if !matches!(part, Part::Update | Part::Report | Part::Reply | Part::AgentMessage | Part::ToolCall) {
            continue;
        }
        let Some((name, color)) = &it.agent else { continue };
        let at = match q.agents.iter().position(|a| a.name == *name) {
            Some(at) => at,
            None => {
                q.agents.push(QuietAgent { name: name.clone(), color: *color, hidden: Hidden::default(), last_message: None, tools: Vec::new() });
                q.agents.len() - 1
            }
        };
        let agent = &mut q.agents[at];
        match part {
            Part::ToolCall => {
                agent.tools.push(i);
                agent.hidden.tool_calls += 1;
            }
            Part::AgentMessage => agent.hidden.agent_messages += 1,
            Part::Report => agent.hidden.reports += 1,
            // A reply is never hidden; one counted here is an update like the rest.
            _ => agent.hidden.updates += 1,
        }
        if it.kind == ItemKind::AssistantMessage {
            agent.last_message = Some(i);
        }
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ItemStatus, LiveSession, RuntimeMode};

    /// An item of `agent`'s `session`, turn `turn`.
    fn item(id: &str, session: &str, agent: &str, turn: i64, kind: ItemKind) -> ThreadItem {
        let owner_wrote = matches!(kind, ItemKind::UserMessage | ItemKind::Answer);
        ThreadItem {
            id: id.into(),
            session_id: session.into(),
            agent: (!owner_wrote).then(|| (agent.to_string(), None)),
            author: None,
            seq: 0,
            turn,
            at_ms: 0,
            kind,
            status: Some(ItemStatus::Completed),
            body: ItemBody::Text(id.into()),
            attachments: Vec::new(),
            relay_to: None,
            steering: false,
            skills: Vec::new(),
        }
    }

    /// A message `from` sent to `to`, in `to`'s session.
    fn relay(id: &str, session: &str, from: &str, to: &str, turn: i64) -> ThreadItem {
        ThreadItem { agent: Some((from.into(), None)), relay_to: Some(to.into()), ..item(id, session, to, turn, ItemKind::UserMessage) }
    }

    fn live(id: &str, agent: &str) -> LiveSession {
        LiveSession { id: id.into(), agent_name: agent.into(), managed: true, started_at: 0, mode: RuntimeMode::Autopilot, host: None, last_reply_at: None, host_schema: None }
    }

    /// The owner asks atlas (turn 1), atlas asks nova, nova answers, and the
    /// answer starts atlas's turn 2.
    fn orchestrated() -> ThreadData {
        use ItemKind::*;
        ThreadData {
            declutter: true,
            live_sessions: vec![live("F", "atlas"), live("S", "nova")],
            items: vec![
                item("u1", "F", "atlas", 1, UserMessage),
                item("f1", "F", "atlas", 1, AssistantMessage),
                item("ft", "F", "atlas", 1, ToolCall),
                item("f2", "F", "atlas", 1, AssistantMessage),
                item("fe1", "F", "atlas", 1, TurnEnd),
                relay("r1", "S", "atlas", "nova", 1),
                item("s1", "S", "nova", 1, AssistantMessage),
                item("st", "S", "nova", 1, ToolCall),
                item("sth", "S", "nova", 1, Thought),
                item("s2", "S", "nova", 1, AssistantMessage),
                item("se1", "S", "nova", 1, TurnEnd),
                relay("r2", "F", "nova", "atlas", 2),
                item("f3", "F", "atlas", 2, AssistantMessage),
                item("fe2", "F", "atlas", 2, TurnEnd),
            ],
            ..Default::default()
        }
    }

    /// The ids `shown` keeps, in order.
    fn kept(d: &ThreadData) -> Vec<&str> {
        let s = shown(d);
        d.items.iter().zip(s).filter(|(_, keep)| *keep).map(|(it, _)| it.id.as_str()).collect()
    }

    #[test]
    fn off_shows_every_item() {
        let mut d = orchestrated();
        d.declutter = false;
        assert_eq!(shown(&d), vec![true; d.items.len()]);
    }

    #[test]
    fn the_default_level_shows_the_last_message_of_each_finished_turn() {
        let d = orchestrated();
        assert_eq!(kept(&d), ["u1", "f2", "fe1", "s2", "se1", "f3", "fe2"]);
    }

    #[test]
    fn replies_shows_only_turns_the_owner_started() {
        let mut d = orchestrated();
        d.declutter_levels = vec![("nova".into(), Declutter::Replies)];
        assert_eq!(kept(&d), ["u1", "f2", "fe1", "f3", "fe2"], "nova's turn was atlas's asking");
        // The orchestrator at `replies` too: its account of what came back goes.
        d.declutter_levels.push(("Atlas".into(), Declutter::Replies));
        assert_eq!(kept(&d), ["u1", "f2", "fe1"], "names match whatever their case");
    }

    #[test]
    fn all_shows_an_agents_every_item_and_the_messages_it_sends_and_gets() {
        let mut d = orchestrated();
        d.declutter_levels = vec![("nova".into(), Declutter::Everything)];
        assert_eq!(kept(&d), ["u1", "f2", "fe1", "r1", "s1", "st", "sth", "s2", "se1", "r2", "f3", "fe2"]);
    }

    #[test]
    fn a_running_turn_shows_no_prose_until_it_ends() {
        let mut d = orchestrated();
        d.items.pop(); // atlas's turn 2 hasn't ended
        assert_eq!(kept(&d), ["u1", "f2", "fe1", "s2", "se1"]);
        // Its session went on to another turn: that turn was over.
        d.items.push(item("f4", "F", "atlas", 3, ItemKind::ToolCall));
        assert_eq!(kept(&d), ["u1", "f2", "fe1", "s2", "se1", "f3"]);
    }

    #[test]
    fn a_session_that_died_mid_turn_still_shows_its_last_message() {
        let mut d = orchestrated();
        d.items.pop();
        d.live_sessions.retain(|s| s.id != "F");
        assert_eq!(kept(&d), ["u1", "f2", "fe1", "s2", "se1", "f3"]);
    }

    #[test]
    fn requests_answers_and_errors_show_at_every_level_and_in_a_running_turn() {
        use ItemKind::*;
        for level in Declutter::ALL {
            let mut d = orchestrated();
            d.declutter_levels = vec![("nova".into(), *level), ("atlas".into(), *level)];
            // nova's turn 2, started by atlas and still running.
            d.items.extend([
                relay("r3", "S", "atlas", "nova", 2),
                ThreadItem { status: Some(ItemStatus::Pending), ..item("q", "S", "nova", 2, Question) },
                item("p", "S", "nova", 2, Permission),
                item("a", "S", "nova", 2, Answer),
                item("err", "S", "nova", 2, Error),
            ]);
            let kept = kept(&d);
            for id in ["u1", "q", "p", "a", "err"] {
                assert!(kept.contains(&id), "{id} hidden at {level}");
            }
        }
    }

    #[test]
    fn a_turn_whose_start_left_the_window_counts_as_the_owners() {
        let mut d = orchestrated();
        d.declutter_levels = vec![("nova".into(), Declutter::Replies)];
        d.items.retain(|it| it.id != "r1");
        assert!(kept(&d).contains(&"s2"), "unknown who started it: shown");
    }

    #[test]
    fn a_message_the_owner_sends_into_an_agents_turn_makes_it_addressed() {
        let mut d = orchestrated();
        d.declutter_levels = vec![("nova".into(), Declutter::Replies)];
        d.items.insert(7, item("u2", "S", "nova", 1, ItemKind::UserMessage));
        assert!(kept(&d).contains(&"s2"));
    }

    #[test]
    fn the_quiet_line_counts_messages_per_agent_and_tool_calls() {
        let d = orchestrated();
        let s = shown(&d);
        let hidden: Vec<usize> = (0..d.items.len()).filter(|i| !s[*i] && counts(&d.items[*i])).collect();
        let q = quiet(&d, &hidden);
        // f1 and atlas's message to nova; nova's s1 and its answer back to atlas.
        let one_of_each = Hidden { updates: 1, reports: 0, agent_messages: 1, tool_calls: 1 };
        let atlas = QuietAgent { name: "atlas".into(), color: None, hidden: one_of_each, last_message: Some(1), tools: vec![2] };
        let nova = QuietAgent { name: "nova".into(), color: None, hidden: one_of_each, last_message: Some(6), tools: vec![7] };
        assert_eq!(q.agents, vec![atlas, nova]);
        assert_eq!(q.hidden(), Hidden { updates: 2, reports: 0, agent_messages: 2, tool_calls: 2 });
        assert_eq!(q.hidden().label(), "2 updates · 2 agent messages · 2 tool calls");
        assert_eq!((q.hidden().messages(), Hidden::default().label().as_str(), Hidden::default().is_empty()), (4, "", true));
        assert!(!counts(&d.items[8]), "a thought hides without a trace");
        // What a click on nova's line opens: its work, and what it was asked.
        let sols: Vec<&str> = d.items.iter().filter(|it| is_work_of(it, "Nova")).map(|it| it.id.as_str()).collect();
        assert_eq!(sols, ["r1", "s1", "st", "sth", "s2", "se1", "r2"]);
    }

    #[test]
    fn every_item_has_a_part_whatever_the_levels_or_the_switch() {
        use Part::*;
        let mut d = orchestrated();
        let expected = vec![
            Yours, Update, ToolCall, Reply, TurnEnd, // the owner asks atlas; atlas works, replies
            AgentMessage, Update, ToolCall, Thought, Report, TurnEnd, // atlas asks nova; nova reports back
            AgentMessage, Report, TurnEnd, // nova's answer starts atlas's turn 2: its report
        ];
        assert_eq!(parts(&d), expected);
        d.declutter = false;
        d.declutter_levels = vec![("nova".into(), Declutter::Replies)];
        assert_eq!(parts(&d), expected);
        // A turn still running has no last message yet: all of it is updates.
        d.items.pop();
        assert_eq!(parts(&d)[12], Update);
        // With nova at `replies`, its report is what hides, and is counted as one.
        d.declutter = true;
        let s = shown(&d);
        let hidden: Vec<usize> = (0..d.items.len()).filter(|i| !s[*i] && counts(&d.items[*i])).collect();
        let nova = quiet(&d, &hidden).agents.into_iter().find(|a| a.name == "nova").unwrap();
        assert_eq!(nova.hidden, Hidden { updates: 1, reports: 1, agent_messages: 1, tool_calls: 1 });
    }

    #[test]
    fn a_level_is_a_set_of_parts() {
        use Part::*;
        for part in [Yours, Request] {
            assert!(Declutter::ALL.iter().all(|l| level_shows(*l, part)), "{part:?} shows at every level");
        }
        let shows = |l| [Reply, Report, Update, ToolCall, Thought].into_iter().filter(|p| level_shows(l, *p)).collect::<Vec<_>>();
        assert_eq!(shows(Declutter::Everything), [Reply, Report, Update, ToolCall, Thought]);
        assert_eq!(shows(Declutter::Outcomes), [Reply, Report]);
        assert_eq!(shows(Declutter::Replies), [Reply]);
    }

    #[test]
    fn deciding_what_shows_changes_no_item() {
        let d = orchestrated();
        let before = d.clone();
        let _ = shown(&d);
        assert_eq!(d, before);
    }
}
