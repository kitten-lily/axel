# RFD 0008: Declutter: a composer toggle that quiets agents you aren't talking to

State: discussion
Authors: Dylan, fable  ·  Started: 2026-12-02

## Problem

A thread with several agents shows the owner every agent's every message. Most of
it is agents talking to each other:

- An owner who runs a team tends to work through one agent, which delegates.
- Most assistant messages then sit in turns another agent started, not the owner.
- A turn holds several assistant messages, so the final reply of a turn the owner
  started is a small part of the prose on screen.
- Tool calls are not the problem: a run already folds into one line.

The owner reads the orchestrator's account of the work and has to scroll past the
work itself to find it.

## Sketch

**Declutter**, as on an aircraft HUD: one switch that removes what you don't need
right now, and never removes a warning. Nothing is deleted or rerouted. It is a
view over the same items, and off shows everything, as today.

**The toggle** lives in the composer. Ctrl+O switches it (Ctrl+D is the thread
controls; Claude Code uses Ctrl+O for its own detail toggle). The footer shows it
ahead of the mode, with the messages it is holding back:

```
  → atlas · DCLT 412 hidden · ⏵⏵ autopilot on          Enter send · ^O show all
```

**Per agent, a level** says what declutter leaves of that agent while it is on.
It is layered, because how much of an agent you want is situational:

1. **The agent's own level**, the same on every thread: `axel agent edit nova
   --declutter replies` (`default` unsets it).
2. **The thread's level for that agent**, which wins: set in the thread controls
   (Ctrl+D, then `d`; below), or by a behavior.
3. **Behaviors** set the thread's level. One so far: addressing an agent by name
   (`@nova …` in the composer) on a decluttered thread shows it at `everything` on that
   thread from then on. You turned to it, so you see it.

**The words.** Everything on a thread is one of these, and the levels, the
counts and the menu all speak in them (`axel_tui::declutter::Part`):

| Kind | What it is | Hidden when |
|---|---|---|
| yours | a message a person wrote | never |
| request | a permission, a question, its answer, an error | never |
| reply | the last message of a finished turn a person started | never |
| report | the last message of a finished turn another agent started | the agent is at `replies` |
| update | any other prose of an agent, and all of a running turn's | below `everything` |
| agent message | what one agent sent another | neither agent is at `everything` |
| tool call, thought | | below `everything` |

So a count reads `hiding 3 updates · 1 report · 2 agent messages · 65 tool calls`,
and a level reads `shows replies to you · hides reports to other agents, updates,
agent messages, tool calls`.

The levels:

| Level | Shows of this agent | For |
|---|---|---|
| `everything` | everything, and the messages it sends and gets | an agent you want to watch |
| `outcomes` (default) | the last assistant message of each finished turn | the orchestrator: its account of what came back |
| `replies` | the last message of finished turns the owner started | workers |

`outcomes` is the default because it loses no turn's conclusion. A message is sent
without waiting, so an orchestrator's turn ends when it has asked, and the answer
starts a new turn of its own: at `replies` that turn, the one that tells the
owner what came back, would be hidden.

**A turn still running shows none of its prose.** Its last message isn't known
until it ends, and the stream prints a row once. The quiet line grows and the
"working" line spins meanwhile; the reply appears whole when the turn ends. A turn
is over when its end is in the window, when its session went on to another turn, or
when its session is no longer live.

**What it never hides**, at any level:

- the owner's own messages;
- a pending permission or question, and its answer;
- an error;
- a reach request.

**What hidden work becomes: activity.** Everything held back between two rows that
show is a line per agent, saying what it last said there (or, having said nothing,
what its tool calls did) and how much more there is:

```
  ⋯ nova  All green; the flaky test is gone · 8 updates · 1 report · 14 tool calls
  ⋯ vega  Read 3 files, ran `cargo test`
```

- **Visible.** The newest stretch's lines are redrawn while its agents work.
- **Expandable.** In Rex each line is a link (`axel-links://activity?…`) that opens
  that agent's held-back work in that stretch in a floating pane, printed as the
  thread prints it with declutter off (`axel thread activity THREAD AFTER AGENT`).
  In the full-screen thread view, Space on the line opens the work in place.

**The declutter menu** is a step of the thread controls: Ctrl+D, then `d`. It has
the pane to itself: the switch, every agent with its level and where that level
comes from (default, its own, this thread), and what the newest held-back stretch
holds of it. Selecting an agent opens what it last said there, under the list.

```
Declutter  on · hiding 12 updates · 2 reports · 3 agent messages · 80 tool calls

  vega   outcomes    default      latest work: no updates or tool calls
› nova   replies     this thread  hiding 2 updates · 9 tool calls · All green…
  atlas  outcomes    default      latest work: no updates or tool calls

replies: shows replies to you
         hides reports to other agents, updates, agent messages, tool calls

nova's latest hidden message:
  All green; the flaky test is gone. Two warnings remain in the parser. …
```

↑↓ pick an agent; Space steps its level for this thread; `u` goes back to its own;
`p` saves the level as its own, on every thread; `r` puts every agent back to its
own on this thread; `o` switches declutter. A change applies while the pane stays
up. No change asks first (none is
destructive), and the pane stays on the step.

**Why this is the orchestrator "surfacing what is relevant".** A turn another agent
started already ends by returning its last message to the asker (`send --reply`),
and that reply starts a turn of the asker's. So the orchestrator's last message of
that turn is its judgment of what the owner should hear. Showing an orchestrator at
`outcomes` and its workers at `replies` is the whole mechanism. Axel routes
nothing by role (RFD 0005's rule holds): the level is the owner's, per agent, and
"orchestrator" is only the agent the owner happens to set to `outcomes`.

**Where it lives.**

- The filter is pure, in `axel_tui::declutter`: `shown(&ThreadData)` says per item
  whether it is drawn, and `ThreadView::rows()` gains one row, `Row::Quiet`.
  `ThreadData.items` stays whole, so `dispatch`, `reply_target`, `agent_records`
  and catch-up see everything.
- The composer and the stream are separate processes that share only the store, so
  the switch is a local row the stream reads on its tick: `thread_views (thread_id
  PK, declutter)`. Local-only, no envelope: it is how one person looks at a thread.
- The stream prints rows once as scrollback. A switch, or a changed level, clears
  and prints again, as a settled new width does (`Stream::forget`). A quiet line is
  keyed by the row before it, so it is printed once however much it grows.
- The levels are local too, schema v17: `agent_declutter (agent_pubkey PK, level)`
  and `thread_agent_declutter (thread_id, agent_pubkey, level)`.

Shipped as a first version on `feat/thread-fidelity`.

Not in scope: an agent marking one of its own messages for the owner, hiding
anything from other agents (catch-up is unchanged), changing what a turn envelope
(kind 40) shares, and the web panes (they draw the same `load_thread`, and follow
once the terminal view is right).

## Open questions

- **One switch, or HUD-style steps?** Off → 1 → 2 on one key is closer to a real
  DCLT button. Per-agent levels already give the degrees, so a second step may add
  nothing. Find out by using the binary switch for a week.
- **Should the reply stream while its turn runs?** Today it appears whole at the
  end. Showing the newest message live would need the stream to take a row back.
- **When does an agent you mentioned go quiet again?** Today it stays at `everything` on
  that thread until its level is stepped in the menu. Alternatives: only the turn
  the mention started shows in full; or switching declutter on again clears the
  thread's levels.
- **More behaviors.** An agent that reports a failure, one that has been blocked,
  the agent the owner last answered: each could raise its own level.
- **Should the agent's own level be part of its profile (kind 122)?** The owner
  thinks of it as a profile option. It is a local row today, so it doesn't follow
  the profile to another device.
- **The bell.** An agent whose finished turn shows nothing still rings `done` in
  the stream pane. It should ring only for what shows, and for `blocked`.
- **A summarized turn's start is unknown.** A session with no local items (it ran
  on another owner's machine) is drawn from turn summaries, which don't say who
  started the turn, so `replies` shows all of its turns.

## Risks

- **A hidden message mattered.** A worker reports a failure in prose, not as an
  error item, and the orchestrator doesn't pass it on. The count in the footer and
  the collapse line are the guard; they must stay visible.
- **Two views of one thread disagree.** The switch is per thread, not per pane, so
  the composer and the stream can't.
- **The levels become roles.** If Axel ever sets a level from a team's lead, it has
  started routing by role. The level stays the owner's setting.

## Checks

- A table test of the filter: item kind × level × who started the turn × switch.
- Replay of a recorded thread: off yields exactly today's rows; on, every pending
  permission, question and error row is present at every level.
- Off → on → off prints a byte-identical stream.
- The items table is unchanged by any number of switches.

## What we learned

- 2026-12-02: Conversation items are local rows, not envelopes, so declutter is a
  view and needs no signed record. The name and the composer toggle are the owner's.
- 2026-12-02: First version built. The default moved from `replies` to `outcomes`
  (see the Sketch), and a running turn shows no prose: the first sketch had the
  newest message as a tentative reply, which the append-only stream can't withdraw.
- 2026-12-02: The owner, on the first version: held-back work must stay visible as
  activity, and be selectable and expandable. A count (`9 messages · 212 tool calls`)
  is not enough, and Ctrl+O is too coarse a way in.
- 2026-12-02: Built: activity lines per agent, their links and pane, the composer's
  strip, and Space to open a stretch in place.
- 2026-12-02: The owner: levels belong with the agent's profile but are highly
  situational; a direct mention should expand an agent, and a thread should keep
  its own state of who is decluttered. Built as three layers: the agent's own
  level, the thread's, and behaviors that set the thread's (the mention).
- 2026-12-02: Tried on a copy of the live database (`AXEL_DB`), with `sessions.
  socket_path` cleared so the copy can't reach a running agent.
- 2026-12-02: The composer's activity strip (Tab) was built and dropped the same
  day: five rows are too few for a settings surface. The owner asked for a popup
  like Ctrl+D; it became a step of Ctrl+D itself (`d`), which also gave resetting a
  thread's levels a home.
- 2026-12-02: The owner: "nothing held back" and a bare message count say too
  little; name the kinds. The taxonomy above came of it, and the counts, the
  activity lines and the menu now use its words. The level names predated it
  and were renamed after it (below).
- 2026-12-02: A change in the menu used to close the pane, reload every session's
  spend and reopen it: a second or more on a large database. Changes are now
  carried out while the pane stays up, and only the step's own data is read again.
- 2026-12-02: Levels renamed after the taxonomy, the owner agreeing: `all` is
  `everything`, `replies` is `outcomes` (replies and reports), and `addressed` is
  `replies` (replies to the owner only). Nothing had shipped under the old names.
