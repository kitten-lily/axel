# Axel v2 — Design

Axel is agent orchestration designed for Rex: threads and named agents, back in the terminal. It runs inside
[Rex](https://www.superlogical.com/rex) and treats Rex as the window manager:
Axel never draws windows, it asks Rex for panes.

This is a from-scratch reboot. The previous Axel (tmux launcher + macOS app) and two
other tools the author used (Buzz, t3code) were studied first; see `RESEARCH.md`.
Code is imported piece by piece, never by trimming the old repo. This file says what
Axel is; why it is that way is in `adr/` (one decision per file), and ideas that
aren't decisions yet are in `rfd/`.

## Principles

1. **Terminal first.** The UI is a TUI in a Rex block. Agents run as their real CLIs in
   Rex blocks, so you keep their native UX. Axel adds the layer around them.
2. **Structured over scraped.** Every signal comes through a protocol: Claude Code
   hooks, Codex notify, ACP frames, OSC 7501 program status. Never `capture-pane`
   and grep. (This is where Axel v1 failed.)
3. **Agents are principals.** An agent is a *profile*, the owner's and the same on
   every machine, with an *instance* per machine: an Ed25519 key attested by that
   machine, addressable as `@name`, with an inbox. Identity outlives any process or
   thread. (Borrowed from Buzz, re-keyed from secp256k1 to Ed25519; ADR 0012.)
4. **Local-first, the signed log is the truth.** One `~/.axel/axel.db` per machine holds
   the event log and its projections. CLI, hooks and the TUI all append to it. Replicas
   merge by union. No daemon in v0; one appears only for always-on sync.
5. **Threads are the primitive, and they are multiplayer.** A thread is an intent plus
   the signed history of everything done in its name, by any participant's agents, on any
   environment. It survives processes, panes and machines. (Thread/run/session split
   from t3code; signed events from Buzz.)
6. **Capabilities, not names.** Harness behaviour is driven by a capability struct
   (hooks? acp? status-escapes?) so new harnesses slot in without `match harness`.

## Glossary

| Term | Meaning |
|---|---|
| **Environment** | A machine running Axel: its filesystem, credentials, DB. Identified by a stable `environment_id`, and by the Rex `host_id` when reachable through Rex. |
| **Project** | A directory on an environment, usually a git root, optionally with an `AXEL.md`. Projects on different environments that share a `repo_key` (canonical remote URL) are the same repository. |
| **Agent** | A *profile* and its *instances* (ADR 0012). Reusable across threads. `@name` names the profile. |
| **Agent profile** | What an agent is: name, harness, model, reasoning effort, skills, default prompt, colour, runtime mode. The owner's, the same on every device, no key. Names are unique per owner. |
| **Agent instance** | A profile on one machine: an Ed25519 keypair attested by that machine's key. It signs, it has the inbox, its sessions hang off its pubkey. `@name@device` names one. |
| **Device** | A machine whose key an owner linked (kind 120): its key then speaks for that owner. |

| **Agent** | A named identity (Ed25519 keypair, owner attestation) plus a *profile*: harness, model, reasoning effort, skills, default prompt, colour. Reusable across threads. Has an inbox. |
| **Team** | A named set of the owner's agent profiles, with skill sources and a reach rule they share, and a free-text role per member (RFD 0005). See *Teams*. |
| **Harness** | The program that runs the agent: `claude`, `codex`, `opencode`, or a custom command. |
| **Thread** | **The primitive.** An intent (the initial prompt) and everything done in its name: attached to 0..n projects, realized by many agent *sessions* over time, on one or many environments. States: `open → done → archived`. Live state is derived from its sessions. |
| **Session** | One agent instance working on a thread: agent + environment + (optional) project + harness process. Owns the Rex block, the harness's own session id (for `--resume`), the transcript, status and token usage. States: `starting → running ⇄ blocked ⇄ idle → ended`. |
| **Message** | A signed envelope from one identity (you, or an agent) addressed to identities via `p` tags. Stored in the DB. Kinds: `note`, `task`, `permission_request`, `permission_reply`, `question`, `answer`, `status`, `handoff`. |
| **Inbox** | For an identity: messages that mention it, plus live status records from its sessions, minus what it has read (a per-identity read frontier). |
| **Owner** | You. One Ed25519 key per environment, generated on first run, kept in the OS keychain. Signs agent attestations and your own messages. Once another machine's key is linked to it, that key speaks for you too (see *Linked devices*). |

## The thread model

The thread is the primitive. Getting this right matters more than any screen.

```
Thread            an intent; title; state open|done|archived; optional parent (fork|subagent|delegation)
 ├── ThreadProject*   0..n projects the thread touches, each with its workspace
 │                    (in place | worktree + branch). 0 projects = a scratch thread
 │                    (~/.axel/scratch/<slug>, promotable later, as in t3code).
 ├── Session*         agent instances over time: agent × environment × (project?) × harness process.
 │     ├── harness_session_id   Claude `session_id` / Codex `thread-id`, for --resume
 │     ├── transcript_path      where usage is read from
 │     ├── rex ids              the pane currently hosting it (if any)
 │     ├── Status               live: working | blocked(kind) | done | error | idle
 │     └── Usage                tokens + cost; thread totals are sums over sessions
 └── Message*         signed envelopes tagged ["t", thread_id] and optionally ["s", session_id]
```

Rules:
- **IDs are Axel's.** Harness ids (`claude --resume …`, Codex rollouts) are references held
  by a session, never identity (t3code's "app IDs primary, provider IDs are refs").
- **A thread never moves; sessions do.** "Move Atlas to studio" = end the local session,
  start a new session for the same thread on `studio`, resuming the harness conversation
  from the copied transcript and the pushed branch. The thread keeps its id, projects,
  messages and usage history. "Add Nova to this thread" = another session, same thread.
- **Projects are per environment; repositories are not.** A session on environment B for a
  thread attached to project P (environment A) resolves P's `repo_key` to a project on B,
  creating it if B has a checkout.
- **Thread state is coarse** (`open|done|archived`) and set by you or by policy. Live
  state (`working`, `blocked`, …) is derived from the thread's non-ended sessions, so a
  thread with two agents shows `blocked` if either is.
- **Hooks address a session.** Harness processes get `AXEL_THREAD`, `AXEL_SESSION`,
  `AXEL_AGENT` in their environment; status and usage rows are keyed by session.

Schema:

```sql
threads(id PK, title, intent, state, parent_thread_id, relationship, created_at, updated_at, done_at)
thread_projects(thread_id, project_id, workspace_kind, branch, worktree_path, added_at, PRIMARY KEY(thread_id, project_id))
sessions(id PK, thread_id, agent_pubkey, environment_id, project_id NULL, harness, runtime_mode,
         harness_session_id NULL, transcript_path NULL, resumed_from_session_id NULL,
         rex_session_id, rex_window_id, rex_block_id, state, started_at, ended_at, ended_reason)
status(session_id PK, state, kind, title, msg, progress, updated_at)
usage(session_id PK, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, turns, cost_usd_est, transcript_offset, updated_at)
usage_samples(session_id, at, input_tokens, output_tokens)
messages(id PK, from_pubkey, created_at, kind, tags_json, content, sig, thread_id NULL, session_id NULL)
projects(id PK, environment_id, path, name, repo_key NULL, has_axel_md, last_opened_at, UNIQUE(environment_id, path))
```

CLI surface that follows from the model:

```
axel thread new "intent" --agent atlas [--project P]... [--worktree [BRANCH]] [--host H]   # thread + first session
axel thread spawn THREAD --agent nova [--env studio]                         # another session on the thread
axel thread resume THREAD [--env studio]                                     # new session continuing the last one (--resume)
# new, spawn, resume: --here hosts a managed session in this process (or pane); see *Session host*
# new --open: then bring the thread's view to the front, as `axel thread focus` (Rex's "Axel: New thread" passes it)
axel thread attach THREAD --project P [--worktree BRANCH]
axel thread ls | show THREAD | done THREAD | archive THREAD
```

## Multiplayer: a thread is a signed event log

Several humans, each with their own agents, on several machines, work the same thread.
So a thread is not a row owned by one database. It is an **append-only log of signed
envelopes**, and every table above is a **projection** of that log that any replica can
rebuild. Two replicas merge by taking the union of envelopes (ids are content hashes, so
duplicates are free) and replaying. This is the t3code event-log design with Buzz's
signed-event lineage, minus the relay.

- **Thread id = the id of its root envelope** (`THREAD_CREATE`). Globally unique and
  self-certifying; no coordination needed to create threads offline.
- **Every change is an envelope** signed by the human (owner key) or agent that made it:

  | kind | name | content / tags |
  |---|---|---|
  | 100 | `thread.create` | content = intent; tags `title` |
  | 101 | `thread.update` | content = JSON `{title?, state?}` |
  | 102 | `thread.project` | content = JSON `{op: attach\|detach, repo_key, path_hint, workspace_kind, branch}` |
  | 103 | `thread.participant` | tags `["p", pubkey]`, content = JSON `{role: owner\|member\|agent, op: add\|remove}` |
  | 110 | `session.start` | tags `["s", session_id]` `["p", agent]`; content = JSON `{environment_id, environment_label, project_repo_key?, harness, runtime_mode, resumed_from?}` |
  | 111 | `session.update` | tags `s`; content = JSON `{state?, harness_session_id?, transcript_path?, rex: {session, window, block}?}` |
  | 112 | `session.end` | tags `s`; content = JSON `{reason}` |
  | 20 | `status` | tags `s`; content = JSON `{state, kind?, title?, msg?, progress?}` |
  | 21 | `usage` | tags `s`; content = JSON delta `{input, output, cache_read, cache_write, turns, cost_usd_est}` |
  | 1,2,10–13,30 | notes, tasks, requests, replies, handoff | as before, tags `t` and optionally `s` |
  | 120 | `owner.device` | no `t` tag; tag `["d", device]`; content = JSON `{op: link\|revoke\|label, device, label, route?}` (see *Linked devices*) |
  | 121 | `agent.announce` | no `t` tag; tag `["d", instance]`; content = JSON `{instance, profile_id, auth}` |
  | 122 | `agent.profile` | no `t` tag; tag `["d", profile_id]`; content = JSON profile `{profile_id, owner, name, harness, model, effort, skills, prompt, color, runtime_mode, archived}` |
  | 123 | `team` | no `t` tag; tag `["d", team_id]`; content = JSON `{team_id, owner, name, members, skills, policy, lead, archived}` (see *Teams*) |
  | 124 | `schedule` | no `t` tag; content = JSON `{schedule_id, op: add\|cancel, to, thread \| new_thread, prompt, when, runs_max, until, device}` (see *Scheduled work*) |

  All thread-scoped envelopes carry `["t", thread_id]`. Session ids are ULIDs minted by
  the starting replica (unique enough; the `s` tag binds them to the signer).
- **Authorization at ingest.** The root signer is the thread's first owner. A `thread.
  participant add` must be signed by an owner. Any envelope on the thread must be signed
  by a participant, or by an agent whose owner attestation points at a participant. Local
  `status`/`usage` from one's own agents is always accepted. Unauthorized envelopes are
  stored but not projected (`events.rejected_reason`), so a later participant-add can
  revive them.
- **Conflicts.** Projections apply events in `(created_at, id)` order; scalar fields are
  last-writer-wins, sets (projects, participants) are add/remove with LWW per element.
  Counters (`usage`) are sums of deltas, so they merge exactly.
- **Local-only state** (what is not an envelope): the agents registry with its keys,
  environment rows, Rex pane ids are still *recorded in events* for others to see where
  work runs, but they are only *actionable* on the replica that owns them.
- **Sync (P1).** `axel sync PEER` exchanges envelopes since a per-peer cursor over SSH or
  Tailscale (two Axel replicas, no server). A relay (P2) is just a third replica that is
  always on. Names like `@atlas` are resolved within a thread's participants and their
  agents; the canonical reference is always the pubkey.

The `axel-store` crate therefore holds: `events` (the log: every envelope, with
`applied_at` and `rejected_reason`), the projections (`threads`, `thread_projects`,
`thread_participants`, `sessions`, `status`, `usage`, `usage_samples`, `mentions`,
`message_refs`, `read_frontiers`), and local-only `agents`, `environments`, `projects`.
Writes go through typed methods that build, sign and append envelopes, then project them.

## Scheduled work

A **schedule** is a signed `kind 124` envelope; a **run** is an ordinary message that
arrives in the recipient's inbox when it falls due (RFD 0006).

```
axel schedule add @reviewer --thread 01JD… --daily 09:00 [--tz +01:00] "review yesterday's merges"
axel schedule add @scout --new "Dependency audit" --project ~/Coding/axel --every 7d "…"
axel schedule add @atlas --thread 01JD… --at 2026-11-26T15:00:00+01:00 [--runs-max N] [--until T] "…"
axel schedule ls [--all]  |  rm ID  |  tick
```

- **When** is a closed set: `once {at}`, `every {interval_s}` (60 s to a year, counted
  from the schedule's `created_at`), `daily {hh, mm, tz_offset_minutes}` (a fixed offset;
  it doesn't follow daylight saving). No cron syntax, and the time math is hand-rolled.
- **A run** is a kind-1 note from the schedule's author to `to`, tagged `["sched",
  schedule_id, run_number]`, sent through the same path as `axel send`: reach, chatter,
  budget and depth, then a live note or a summons. A `new_thread` schedule opens a fresh
  thread for every run, the way `axel thread new` records one.
- **`axel schedule tick`** sends every run that is due on this device, as the owner
  (whatever `$AXEL_AGENT` says). A run is recorded when its note is ingested, so a
  second tick sends nothing new. A cron job calling it every minute is all a timer needs.
- **Missed runs coalesce.** Occurrences are counted after the newest run, so a device
  that slept through several sends one run whose text says how many it stands for.
- **Limits.** `runs_max` defaults to 1000 (at most 100 000). No run fires once `until`
  has passed. A run waits while the previous run's session is still working
  (status `working` or session `running`); the next tick coalesces what fell due.
- **One device fires.** The schedule names a device: today the local environment id. At
  ingest a second run with the same `(schedule_id, run_number)` is dropped, not stored,
  so two firing devices still deliver each run once.
- **Who.** Only the owner arms and cancels schedules (`add`/`rm` refuse an agent's
  process); only the author's cancel counts. A schedule signed by one of this machine's
  agents fires under that agent's reach; anyone else's never fires here.
- **Store.** Two projections: `schedules` (one row per schedule: the first valid `add` in
  `(created_at, id)` order, `cancelled_at` from its author's cancel in any order) and
  `schedule_runs (schedule_id, run_number, event_id, fired_at)`.

## The launch flow

```
$ axel                               # in any Rex terminal
```

1. Axel sees `REX_BLOCK` (and finds its session from `REX_SESSION`, or from
   `rex whoami` on Rex 0.1.0-preview.23 and later), and asks Rex for a **floating layer** in the
   upper part of the window (`session.new_layer`) split in two, like a thread's
   stream and composer: the **prompt** (`axel ui --screen launch`) on top, focused,
   and the **recent threads** (`axel ui --screen threads`) below. Outside Rex, the
   prompt runs inline on its own.
2. **Type and press Enter.** That launches at once with the defaults, shown under the
   prompt: the agent used last (or the one a leading `@name` names, which is dropped
   from the prompt), working in place in the current directory. The prompt becomes
   the thread title and the first prompt. With no agent yet, Enter asks who.
   - **↓** moves to the recent threads: open ones first, then the settled ones
     (dimmed, ✓). Type to filter, Enter opens one (docked, see 3), ↑ on the first row
     goes back to the prompt. Esc in either pane closes both.
   - In that pane, like t3code's sidebar: **Ctrl+S** settles a thread (finished,
     still listed) or reopens a settled one; **Ctrl+X** archives it (hidden; `axel
     thread reopen` brings it back); **Ctrl+D** twice deletes it. Tab marks a row and moves down; Ctrl+A marks
     filtered results, up to 1000. Marked rows have checkboxes and a selection count.
     Filtering keeps the selection, including hidden rows. Esc clears it first.
     Management shortcuts act on all marked rows, or the cursor when none are marked.
     Ctrl+S settles a mixed selection and reopens an entirely settled selection.
     Delete confirms the exact selected set; another key cancels confirmation.
     Successful operations clear their marks; failures stay selected with an error. Archive and delete
     stop the thread's live sessions first. A deleted thread is a tombstone
     (`state = deleted`): the log is append-only, so it stays in the log but is hidden
     everywhere, including `axel thread ls --all`. The CLI has the same verbs:
     `axel thread done|reopen|archive|delete`.
   - **Tab** opens the full form instead, and the prompt pane grows to fit it
     (Tab/Shift-Tab to move, Enter to confirm):
   - **Where?** Project picker, multi-select (Space toggles): recent projects from the
     DB, fuzzy path entry, or none for a scratch thread.
   - **Who?** Agent picker: existing agents with harness, last-seen and unread count,
     or `+ new agent` → name, harness, model, skills. Creating one generates an
     Ed25519 key, stores it in the keychain, and writes an owner attestation.
   - **Workspace:** in place, or a new worktree (branch name suggested from the title).
3. On confirm, Axel:
   - creates the thread, attaches the projects, and creates the first session,
   - prepares the workspace (worktree if asked),
   - installs the agent's skills into the harness's expected location (sources from
     `AXEL.md`: directories, and skills.sh / GitHub skills pinned to a commit in
     `AXEL.lock`; a directory skill is linked whole, scripts and all), and links
     `AXEL.md` as `CLAUDE.md` / `AGENTS.md` (relative; when the project has its own,
     `AXEL.md` goes into the appended system prompt instead), then every skill of every
     live team the agent belongs to (see *Teams*). Hermes skills go under
     `.hermes/skills` at the nearest Git root, including linked worktrees. Hermes
     loads them after the owner runs `hermes skills trust <root>` for that checkout,
   - writes a **roster** of each of the agent's teams into the appended system prompt:
     the team's name, every member's name and role, and the team's reach rule,
   - writes the owner's **standing rules** into that appended system prompt, in full:
     every global skill (`~/.config/axel/skills`) whose frontmatter says `always: true`,
     such as the coding style and the commit convention. Skills are otherwise loaded
     only when an agent invokes them; standing rules hold in every session and every
     harness (Claude in a pane or managed, Codex), whatever the agent's skill list.
     Only the global directory can hold them: they are the owner's, not a project's,
   - writes harness hook config so events flow back (see *Signals*),
   - starts the session: a managed one is hosted by `axel session host`; a pane one
     runs the harness with `AXEL_THREAD`, `AXEL_SESSION`, `AXEL_AGENT`, `AXEL_DB` in
     its environment,
   - **docks the thread view** in the window: the stream above, the composer below,
     in the place of the shell `axel` was typed in (`$AXEL_ORIGIN_BLOCK`). That shell
     is split, then taken out of the window with `session.detach_block`, still running;
     nothing else moves. When the composer closes, by Esc or by its pane's ×, it moves
     the shell back with `session.move_block` and the shell fills the space again.
     The × hangs the composer up about a second before it's killed, so a SIGHUP
     handler does that work from its own thread, its `rex` calls ignoring the hangup.
     A shell that's busy (its foreground program isn't the shell) keeps its place, and
     the thread docks as a column on the right instead,
   - closes the floating layer.
4. `axel` again toggles the floating pane. It opens on the **inbox** when anything is
   blocked or unread, otherwise on the launcher. A Rex `init.lua` action
   (`rex do axel`) can bind this to a key.

`thread new --no-launch` prepares and records the workspace without starting a
session. A later `thread spawn` or `thread resume` uses that recorded worktree
regardless of the current directory. If the recorded worktree is missing, Axel
restores it from the named branch in a matching local checkout. It tries the
local branch first, then cached remote-tracking refs in upstream, origin, and
remaining remote order. Only when none is available does it fetch in the same
order. Recovery fetches preserve custom SSH commands and allow up to 60 seconds
per remote. The restored worktree reflects the branch as this device sees it.
Unpushed commits from another device cannot be restored. If restoration fails,
the launch names the missing path.

## Web panes (RFD 0007)

Experimental, and off until `axel panes web` turns it on: a thread view's
three panes can then be web pages instead of terminal text, wherever Ladybird
is installed. The layout and Rex labels are the terminal view's: the
conversation above, the five-row composer below, the activity pane beside it.
The bottom row splits 73% composer and 27% activity, with at least 24 columns
for activity and 50 for composing. Narrower windows omit activity. The web
composer fits once after its terminal has dimensions, including on restore. Each pane
runs `axel web pane THREAD --view messages|composer|activity`, which serves
the thread on `127.0.0.1` from that process and runs `Ladybird
--headless=terminal --temporary-profile --device-pixel-ratio R URL` in the same
pane. Ladybird draws the page as Kitty graphics, and `R` comes from the pane's
pixels per cell.

The usage dashboard is the same machinery on a page of its own: `axel usage`
opens it in a large floating Rex pane (`axel web usage`, which Rex's
iPhone app shows too), or outside Rex in the browser (`--browser`). It reads
every session's usage by the hour (`Store::usage_hours`) and shows, for today,
7 days, 30 days or all time, in tokens or estimated cost: the total against
the period before, a mirrored dotted chart of tokens sent and written (btop's
style, as the terminal token graph), rankings of agents, models, threads and
days, the hours and weekdays you work, averages per turn and day, where the
tokens go (cache, fresh input, output), and a few plain sentences on what
stands out (cache use, context against output, cost per turn by model, peak
hours, heavy threads and days). It only reads.

Ladybird runs on a pty of the pane process's own (`web/terminal.rs`), one row
taller than the pane. Terminal mode keeps its last row for a status line (the
page's address and port, its keys) with no option to hide it. Here that row is
the extra one, and what Ladybird writes to it is dropped, so the page fills the
pane. Ctrl-L, which opens its address prompt there, is dropped too. The same
layer follows the pane's size. A terminal whose size has no pixels is asked with
`CSI 14 t`. When the cells change enough to change `R`, as when a phone shows the
pane, Ladybird is started again at the new ratio, on a fresh pty. When the pane
hangs up, Ladybird's process group is ended: it ignores SIGTERM in terminal mode,
so it gets SIGKILL after 1.5 s.

Ladybird's frames are opaque RGB, so the page can't be transparent. It is drawn
the way the terminal view is drawn instead, in the terminal's own terms. Before
Ladybird starts, the pane asks its terminal, in one round trip, for its text and
background colours (OSC 10, 11), its 16-colour palette (OSC 4) and, when needed,
its pixel size. `CSI c` goes last as the end marker. The page takes them as CSS
properties (`web/theme.rs`): `--bg`, `--text`, `--p0` to `--p15`, `--dim` from
palette 8, and surfaces as steps between background and text. The text is
JetBrains Mono, Rex's default terminal font, which the binary carries
(`/fonts/*.woff2`, OFL) since Ladybird can't reach the copy built into Ghostty.
It is sized so a character is one terminal cell wide. The properties are
appended to `/app.css` as a `:root` rule, since the page's CSP allows no inline
style, and replaced when Ladybird restarts at another scale. The page and
composer share that background. Code, questions and controls have no extra
panel fills. Only agent badges and action buttons carry filled colours. A background
reply applies even if the terminal does not return a foreground colour.

The web composer accepts terminal file-path pastes and browser image drops.
It shows removable attachment chips and carries their paths through dispatch,
including when summoning an agent. Browser uploads use generated filenames in
`~/.axel/attachments`. A request accepts at most eight files of 10 MiB each.
PNG, JPEG, GIF and WebP uploads are supported. The Axel version and cached
update hint appear on the right of the rounded composer footer when there is
room. The message field sits above a divider; the agent and runtime mode sit
below it. Shift+Tab, or clicking the mode, uses the terminal mode cycle.

The pages follow the terminal view:
- **Conversation.** Each agent's turn has a bold name badge in its palette
  colour, with rounded corners and an arrow, and the time on the right. Your
  messages are `> ` lines. A run of tool calls is one dim `↗` line that opens on
  a click. The conversation uses the pane's full width.
- **Activity.** Each agent's last hour is a braille chart as wide as the pane:
  dots where a braille character's would be, two across and four down per cell,
  the series resampled to the dots that fit, the top dot of each column lit in
  part for the exact value, and a gradient up the column. The agent's name,
  name is on the left, tokens and cost sit above the context meter in the
  middle, and the chart fills the right. Smaller sans-serif type uses uppercase
  labels and tabular numbers. Shared identity and metric column widths align
  every chart. Quiet time buckets stay blank in web and terminal activity
  strips. Names truncate at narrow widths. Plan limits share a row when they fit. Context and plan limits
  are gauges two dots high, green to yellow to red along their length.
- **Thread controls.** Ctrl+D in the web composer or conversation opens the
  thread controls as a web pane too (`--view controls`), in the same floating
  layer as the terminal pane. Each session uses the activity strip design with
  its own last-hour chart. Terminal views use uppercase names, figures and
  context followed by a braille chart, dropping columns at narrow widths.
  It shows the sessions, a chart of the thread's last
  hour with its totals, and the terminal pane's menu, walked with the same keys.
  The page only walks the steps: `POST /api/control` with an outcome returns the
  question `axel_tui::manage::confirm_question` asks, and with `confirmed`
  carries it out through `manage::act`. It accepts only agents and hosts the menu
  offered.
- **Scrolling.** The page takes the wheel itself. Ladybird eases each 40-pixel
  step over about 200 ms, a dozen full-pane frames each. The page moves a line
  per step at once instead, at most one frame per batch of steps.

Nothing on the page animates. Ladybird sends the whole pane again for any
change, as a frame of several megabytes. A CSS animation kept the conversation
at 60 frames a second while idle, and scrolling waited behind it. A working
agent's mark is still, and an update replaces only the timeline entries that
changed.

The pages draw `axel_tui::load_thread_data` and `load_usage_data`, and send
through `axel_tui::thread::dispatch`, as the terminal view does. Closing the
composer closes the view, as the terminal composer does.

Only the page the pane's own Ladybird opened may talk to its server
(`web/guard.rs`). Ladybird's address carries a token that opens one page load
within 30 s, minted for each start: on macOS any local process can read every
process's arguments, so a token read from `ps` afterwards opens nothing.
Spending it sets the `axel_web` cookie, a second secret no command line
carries, `HttpOnly` and `SameSite=Strict`. Both are 32 bytes from
`/dev/urandom`, compared in constant time. Every request must name this server
(`Host`, against DNS rebinding), and every write must be JSON with this
server's `Origin`.

How a pane is drawn is one trait, `display::PaneDisplay`, implemented by
`TerminalPanes` and `WebPanes`. It gives the command Rex runs to show a `Pane`
(conversation, composer, activity, controls), runs one here, and sizes the
composer. `Display::chosen()` picks the implementation: the owner's choice,
where it can draw. Docking, splitting, the controls and the web fallback all go
through it.

`axel panes web|terminal` chooses (`$AXEL_PANES` overrides it; the default is
`terminal`). Ladybird is found at `$AXEL_LADYBIRD`, else on PATH, else as
`Ladybird.app` in `/Applications` or `~/Applications`. Without it, or when it
can't draw, each pane shows its terminal counterpart and says why.

## Coming back after Rex restarts (OSC 7577)

Rex's Program Resume Protocol (OSC 7577, revision 0.5) lets a program tell
Rex how to start it again. Rex gives each pane a token in `$OSC7577_TOKEN`;
a report is `pid`, `time`, base64 `argv` and `cwd`, signed with
`mac = sha256(body ":" token)` (`axel_rex::resume`). `axel` takes the token
out of its environment first thing in `main`, so no harness or child ever
sees it, and hands it back only when it execs another `axel` in the same
pane.

| Pane | Comes back as |
|---|---|
| A thread's web panes | `axel web pane T --view V` |
| The usage dashboard | `axel web usage` |
| A thread's stream, composer, tokens pane | the same command: `axel thread stream T`, `axel thread compose T`, `axel ui --screen usage --thread T` |
| An agent's session, managed host or harness in a pane | `axel session resume S`, with the session's work directory as `cwd` |
| The floating launcher, its threads list, the corner tokens pane, questions | nothing: they are summoned, not kept |

`axel session resume S` ends what is left of the agent's sessions on that
thread and starts a new one in this pane (`Target::ThisPane`), continuing the
newest conversation it had there (`--resume`, `codex resume`, or ACP
`session/load`) with no prompt sent again. It is safe to run twice: when the
agent already runs on the thread, it says so and changes nothing. A session
with no harness conversation is not resumed. Leaving the composer sends
`clear`; signals never do, as the spec asks.

## Signals (how status gets back without scraping)

| Harness | Mechanism | Notes |
|---|---|---|
| Claude Code | `.claude/settings.json` hooks → `axel hook claude` | Hook reads the event JSON on stdin and `$AXEL_THREAD` from its *inherited environment*, so a workspace-wide settings file no longer misroutes events (the v1 bug). |
| Codex | `notify` in config → `axel hook codex` | Same shape. |
| Any ACP agent | `axel acp <target>` stdio relay (ported from v1) | Parses `session/request_permission`, `session/update` frames. |
| Anything else | `axel status working|blocked|done "msg"` | Plain CLI. |

Every hook invocation does two things: appends a `status` or `permission_request`
message to the DB, and writes **OSC 7501** to `/dev/tty` so Rex itself shows the
blocked/working indicator in tab headers and the session picker. Axel's inbox and Rex's
native indicators therefore always agree.

A **managed** session's host does the same into its own pane, on every change, following
the Program Status Protocol (revision 0.4): `working` with the head of the prompt when a
turn starts or resumes after an answer, `blocked` + `kind=permission` with the tool's
title while it waits for you, then `done` with the head of the reply when the turn ends
(`idle` if it was cancelled, `error` if it failed), and `clear` when the session ends.
Each report replaces the record whole, so every one carries `app=axel` and the agent's
name as `title`.

Replies (approve/deny, answer a question) are delivered through the protocol that asked:
ACP gets a JSON-RPC response; Claude Code hooks get a hook response on stdout
(`PermissionRequest` hooks can allow/deny); a harness with neither gets the reply
appended to its inbox for the agent to read on its next turn. No `send-keys`.

## Autopilot: no babysitting

t3code achieves "only ask me about design decisions" by running Claude through the
Agent SDK with `permissionMode: bypassPermissions` (its `full-access` runtime mode) and
surfacing `AskUserQuestion` as a user-input request. Axel does the same with the CLI.
Each agent (overridable per thread) has a **runtime mode**:

| Mode | Claude Code flags | Codex | Managed Hermes | Hermes pane | Meaning |
|---|---|---|---|---|---|
| `autopilot` (default) | `--permission-mode bypassPermissions` | `--full-auto` / `-a never -s workspace-write` | `dont_ask` | `--yolo` | Never asks for tool permission. A `PreToolUse` guard hook still denies a short list of irreversible actions. |
| `edits` | `--permission-mode acceptEdits` | `-a on-request` | `accept_edits` | default | File edits auto-approved; shell commands prompt. |
| `supervised` | default | default | `default` | default | Every prompt is forwarded to the inbox. |
| `plan` | `--permission-mode plan` | read-only sandbox | `default` with Axel Plan policy | launch refused | Reads only; produces a plan. |

Managed Hermes can auto-approve file edits outside sensitive paths. Shell approval requests
still reach Axel’s policy. Hermes panes use Hermes's default approvals for Edits
and Supervised. Plan, including a Plan cap from a summon, requires managed Hermes.
A fresh Hermes pane passes the first prompt via `chat --query=<prompt>`, which
Hermes v0.23.5 submits as the first turn in an interactive terminal. A known Hermes
session ID adds `--resume <id> --no-restore-cwd`. Hermes v0.23.5 can still restore
the saved directory later during session loading. Axel has no Hermes pane hook to
learn the ID, so a pane with no recorded ID starts fresh on the same thread.

The **guard** (`axel hook claude` on `PreToolUse`) returns
`permissionDecision: "deny"` with a reason for: `git push --force`, `git reset --hard`,
`rm -rf` outside the workspace, `git clean -f`, pushing to protected branches, and
anything in the agent's `disallowed_tools`. Everything else passes. Runtime mode is
separate from **interaction mode** (`build` | `plan`), as in t3code.

**Design decisions** reach you because the agent uses `AskUserQuestion` (Claude) or
asks in prose then stops (Codex). The guard sees `AskUserQuestion` in `PreToolUse`,
marks the thread `blocked kind=question`, and posts a `question` message into the
owner's inbox with the options. You answer in the agent's pane (native UI) or, in P1,
from the Axel inbox through a `PermissionRequest`-style hook reply.

## Token accounting

No telemetry server. Harnesses already write structured transcripts:

- Claude Code: `transcript_path` arrives in every hook payload. Each assistant message
  carries `usage{input_tokens, output_tokens, cache_creation_input_tokens,
  cache_read_input_tokens}`. `axel hook claude` tails the file from the last seen byte
  offset on `PostToolUse`/`Stop` and adds the deltas to the thread's `usage` row.
- Codex: `~/.codex/sessions/**/rollout-*.jsonl` has `token_count` events with
  `total_token_usage{input_tokens, cached_input_tokens, output_tokens, ...}`.
  `axel hook codex` (notify) locates the rollout by session id and records totals.
- Cost is estimated from a small per-model price table (`axel-config::pricing`), shown
  as an estimate.

Transcripts say how much a turn cost, not why. For that, each managed session's host
runs the token inspector's proxy (`axel-proxy`, ADR 0017): a loopback HTTP proxy the
harness is pointed at, which forwards every model request unchanged to the provider and
records one `model_requests` row per request: model, usage read from the streamed
response, timings, sizes, and a breakdown of the context by kind (system prompt, each
tool's definition, text, tool calls and results by tool, images, reasoning). Metadata
only: no header, body or prompt text is stored. It is off until the owner turns it on
for a thread, `axel inspect on` in it or `r` in the pane (`off` and `status` too;
`AXEL_INSPECT=1` or `0` for one session); a
proxy that can't start leaves the session direct, with a notice on the thread.

The same proxy lets a harness run on another provider's account (ADR 0018):
`axel provider use antigravity nous` sends Antigravity's model calls, translated from the
Gemini API, to Nous Portal on the owner's key; Claude Code and Codex go to Nous's
Anthropic and Responses APIs. The key stays in the host; the harness never sees it, and
a session that can't reach its provider this way doesn't start.

## Dashboard (the main screen)

`axel` opens on the **dashboard**, styled after bashtop/cxgpu: dense, boxed widgets,
one accent palette, braille sparklines, keyboard-driven.

```
┌ agents ──────────────────────────────────────┐┌ environments ─────────────┐
│ ● Atlas    claude  axel-next   local  12.4k ▂▃▅│ ● macbook    3 agents 41k │
│ ◐ Nova     codex   pay-kit     studio  8.1k ▁▂▂│ ○ studio     1 agent  8k  │
│ ✓ Rex      claude  axel        local   2.0k    │ ○ cloud-1    offline      │
└──────────────────────────────────────────────┘└───────────────────────────┘
┌ tokens (1h) ────────────────────────────────┐┌ inbox ─────────────────────┐
│ ▁▂▃▅▇▆▅▃▂▁▂▃▅▇ in 310k  out 42k  $1.84 est  ││ ? Atlas: pick ORM: sqlx/.. │
│                                             ││ ✓ Nova: turn finished      │
└─────────────────────────────────────────────┘└────────────────────────────┘
 n new thread   enter open pane   i inbox   e environments   q quit
```

Widgets: **threads** (live glyph, title, agents on it, projects, environments, sessions
count, tokens, sparkline, age), **agents** (state glyph, name, harness, current thread,
environment, tokens), **tokens** (1h series, totals, estimated cost), **inbox**
(questions and permission requests first, then recent). `Enter` on a thread or agent
focuses the Rex window of its latest live session; `n` opens the launcher; `s` spawns
another agent onto the selected thread; `x` ends a session.

## Remote hosts

A **host** is another machine with Axel that runs agents for this one (the Mac mini at
home, say), so you can ask, close the laptop, and find the results when you're back.
`axel host add mini [--install]` puts Axel in `~/.local/bin` there over SSH, installs
what's missing (Node, Claude Code, the ACP adapter), and records the host with its
**host key** (its Axel owner key). On a host of the same platform (`uname -sm`) it copies
this binary. On another platform, Linux from a Mac say, it keeps an `axel` of our version
already there, or else runs the release installer (`https://axel.md/install`) for our
version. When there is no such release, as for a source build, an `axel` already there is
used with a warning that the versions differ; with none, `host add` stops and says how to
install one. It also copies the global skills (`~/.config/axel/skills`) to the same path
there. Symlinks are followed, so skills linked in from a home repo arrive as files; a
link to nothing, or back up to a directory holding it, is skipped with a warning. Claude Code must be logged in once on the host, from a pane of its own
Rex (`rex -S mini run -- claude`): the keychain isn't reachable from SSH.

**Asking.** `@atlas@mini …` in the composer, `axel send`, or the MCP `send` tool
(`to: ["atlas@mini"]`) summons atlas on the host. An agent can have a **default host**
(`axel agent edit atlas --host mini`, local-only like its policy): then plain `@atlas`,
the launcher, `axel thread new` and `axel thread spawn` run it there, and `@atlas@local`
or `--host local` runs it here. Attachments travel with the job or the relayed prompt
(base64, 32 MB per prompt). Everything goes over SSH (one
ControlMaster connection), each call being `axel host rpc` with one JSON request:

1. The thread's envelopes are pushed, and the thread is shared with the host from then on.
2. The code: a snapshot commit of the working tree (tracked + untracked, not ignored;
   index and branches untouched) is pushed into `~/.axel/repos/<repo>.git` on the host.
3. The host makes a **job key** (kept in its keystore) and atlas signs a **delegation**
   to it for this thread, valid 7 days. The job (agent profile + attestation, its reach
   and budget, the agents it may reach so `@name` resolves there, delegation, prompt,
   branch, attachments) is started: a worktree
   on `axel/<thread>-<agent>` and a managed session in the host's `axel` Rex session,
   on autopilot (nobody can answer prompts; the guard hook still runs). Rex shows
   OSC 9 notifications when a turn ends or a permission is needed.

   **`--worktree` with a host.** A remote job always works in its own worktree on the
   host, so a bare `--worktree` changes nothing. `--worktree BRANCH` names the job branch
   of the thread's first agent: its job works on `BRANCH` instead of
   `axel/<thread>-<agent>`, starting from this machine's working state (an older
   `BRANCH` on the host is reset to it, its work that never came back kept first under
   `refs/axel/replaced/<branch>/<commit>` in the host's repo), and syncing brings
   `BRANCH` back under that name. Other agents spawned on the thread keep their own `axel/<thread>-<agent>`
   (two worktrees can't share a branch). Nothing is checked out here: the project is
   recorded as a worktree on `BRANCH` with no path, so a later local session restores a
   worktree on `BRANCH` once it has synced back, and the remote job's code comes from
   the project itself. It is refused before anything is recorded when it can't be
   honored: a scratch thread, a project that isn't a git repository, an invalid branch
   name, or a `BRANCH` that already exists here and isn't the one checked out (syncing
   would overwrite it with work that didn't start from it).
4. A background follower (`axel sync mini --follow`) pulls envelopes and conversation
   items every couple of seconds while the host has live sessions, so the thread view
   streams; git branches every 30 s and on state changes. It backs off while the laptop
   sleeps and resumes after; `axel ui` restarts followers after a reboot.

Composer prompts, steering, approvals and agent messages to a remote session are relayed
to its socket on the host. `axel thread stop` stops remote sessions too.

**Agents on a host messaging home.** On the host, `send` reaches the sessions it runs;
for anyone else it reports `awaiting_sync`. When the laptop pulls that message, it
delivers it as the sender would have from here: the sender's reach is checked, and a
summon is checked as a child of the sender's session (depth, loops, budget). Recipients
already running on the sending host are skipped, since the host delivered to them.

**Moving a session** (`axel session move SESSION --to mini|local`, Claude only): the
session stops and ends, and its Claude conversation file (`~/.claude/projects/<cwd>/
<id>.jsonl`) travels with the code; a new session on the same thread `session/load`s
the conversation in the new directory and gets a short "you were moved" prompt. Out:
the snapshot is taken from where the conversation last ran (its `cwd`), and the host's
branch is reset to it (work there that never came back is kept under
`refs/axel/replaced/<branch>/<commit>`); a worktree Axel made here is cleaned after (kept under
`refs/axel/sent/<branch>`). Home: the branch and uncommitted work are fetched, checked
out in a worktree under `~/.axel/worktrees` with the host's uncommitted work left
uncommitted, and the session resumes there. While that branch is checked out here, later
fetches land beside it in `refs/axel/<host>/heads/<branch>` and are fast-forwarded in
on the next move home.

**Delegation** (`axel-identity::delegate`): `["deleg", agent, thread, conditions, sig]`,
`sig = Ed25519(agent_sk, "axel:delegate:v1:" || job_pk || ":" || thread || ":" ||
conditions)`, conditions always bounding time. One key per job means the signing key
alone says which agent an envelope is for, even with several agents of one thread on a
host. The host signs with the job key and
attaches the delegation and the agent's owner attestation. At ingest every replica
verifies them; a valid one makes the agent the envelope's **author**
(`axel_store::author`), which is what authorization and projections use. A delegation
can't create, update or re-membership a thread, can't leave its thread, and expires.
Agent keys never leave home; forgetting a host (`axel host rm`) stops future jobs, and
outstanding delegations die on their own.

**Replication.** Envelopes move by per-peer `seq` cursors in both directions (only shared
threads go out). Conversation items are local rows, mutable while a turn streams; they
carry a revision kept by triggers (with tombstones for deletes) and flow one way, from
the host that runs the session. Results come back as the job branch plus
`refs/axel/<host>/<branch>` for uncommitted work.

Not yet: moving a session straight from one host to another (bring it home first),
moving Codex sessions, and agents on two different hosts messaging each other directly
(it goes through the laptop's sync).

## Linked devices

One owner, many machines (RFD 0004, ADR 0012). Each machine keeps signing with its own
key. `axel device link LABEL [--ssh TARGET] [--route ssh|confirm|wireguard] [--code CODE]`
installs Axel there the way `axel host add` does and asks its key, checks the far end is
the machine meant, asks it to consent (`axel host rpc` `consent_link`: the device signs
`axel:device-link:v1:<owner>:<device>`), and signs a kind-120 link carrying that consent
with this machine's key. Only after the check and the consent does it copy our skills
there and record it as a host (`host::reach`, then `host::adopt`), so a wrong code leaves
nothing of ours behind but the public binary that answered. A link without the device's consent is refused, so no key can
claim another machine. From then on:

- **Its key speaks for the owner.** Authorization resolves every signer to its
  *principal*: device, then owner, at most `PRINCIPAL_DEPTH_MAX` (4) links. Roster
  entries, participant checks and attestations compare principals, so a thread a device
  started is the owner's, and any of the owner's machines may act on it. A home that was
  an owner of its own, linked as a device, brings its threads and agents along with no
  re-signing (the #40 case: two homes become one).
- **Pairing proves the far end.** `ssh` (default): `axel host add` reached it with
  `BatchMode=yes`, so its host key matched `known_hosts`. `confirm` and `wireguard`: both
  machines compute an eight-digit code from the two keys (`axel device code OWNER` prints
  it there); a code that doesn't match links nothing. `rex_tailscale` is refused until
  `axel` can read Rex's caller identity.
- **Everything syncs.** `sync_host` sends a linked device every thread and every owner
  record (kinds 120-129: links, profiles, instances, schedules); a host of another owner
  gets only the threads shared with it plus our device links. Sync first signs what
  changed here (`device::publish`): edited profiles, new instances, this machine's label.
  Each batch that arrives is stored with one `Store::append_all`: every thread it touches
  is replayed once at the end, and every thread at most once when a link or an
  announcement in it changed who may sign. The first sync of a large home therefore
  replays each thread once, not once per agent it announces.
- **Profiles and instances.** A profile edit is unsigned (`updated_id NULL`) until the
  next publish; the newest `(created_at, id)` per profile wins. A profile that runs on a
  machine for the first time gets that machine's own instance: a new key, attested by
  the machine, announced with kind 121. `@name` resolves to this machine's instance,
  else the one on a known host, which runs it there.
- **Two homes, one name.** Linking a home that had agents of its own can leave two live
  profiles of one owner with one name (#40: a `reviewer` on each). Name lookups refuse
  to pick between them. `device link` merges the ones with the same definition
  (`AgentProfile::same_definition`: harness, model, effort, skills, prompt and mode,
  not colour) into the oldest, so every device picks the same survivor. The rest wait
  for `axel device merge NAME --keep PROFILE` or `--rename PROFILE NEW_NAME`, and
  `axel device merge` alone merges the identical ones again and lists what is left. A
  merge is a kind-122 record of the merged profile, archived, with `merged_into`.
  Every device moves that profile's instances to the survivor, and each announces its
  own moved instances again. Team seats move with them.
- **Jobs on a linked device** carry `instance: true` and no delegation: the device runs
  its own instance of the profile, signing as itself. Hosts of other owners still get a
  job key and a delegation (*Remote hosts*).
- **Revocation.** `axel device revoke LABEL` signs a kind-120 revoke, from any key that
  speaks for the owner: the device authorizes nothing signed at or after it, and it is
  pushed to the other devices. Each link is its own row, so linking the device again
  later leaves the revoked span unlinked; a key's first link alone vouches for what it
  signed before. A revocation also takes back profiles, teams and instances the device
  signed after it, even ones that arrived first, falling back to what still holds.
- **Other owners' records stay theirs.** A profile's or team's owner never changes, and
  sync keeps profiles, teams, instances and schedules only from keys that speak for this
  machine's owner. A host of another owner gets only our own device links.
- **The human's inbox** is the owner's: a message to any live device key counts on every
  machine.
- **Out of scope:** an offline owner key (RFD 0004 phase 8), Rex's caller identity as a
  route, and refusing backdated envelopes from a revoked device.

## Teams

A team is the owner's, like an agent profile: a named set of profiles plus what they
share (RFD 0005). Issue #40's nine-agent setup is one team instead of nine hand-kept
policies and a coordinator prompt.

```
axel team new core --lead coordinator --member scout:"code reconnaissance" \
    --member reviewer-spec:"reviews against the spec" --skills ./skills/core --reach lead
axel team edit core --add auditor --remove scout --reach team
axel team show core · axel team ls · axel team rm core
```

- **Members are profiles, not instances.** A team doesn't care which machine a member
  runs on, and a profile may be in several teams. Members are named by agent and
  stored as profile ids. A team has at most 32 members (`TEAM_MEMBERS_MAX`: #40's
  team is nine). The lead is always a member; naming one adds it.
- **Roles are text.** Axel shows them and writes them into each member's roster; it
  never acts on a role, and never routes by one. The orchestration stays in prompts
  and skills.
- **Team skills** are a level between project and agent: global, project, team,
  agent. When a member launches, every skill in every source of each of its live
  teams is installed, parsed as `AXEL.md`'s `skills:` entries (`SkillSource`) and
  installed the same way as the agent's. A relative directory is taken from the
  session's work directory. A remote source is fetched as a project's is but not
  pinned: a team has no `AXEL.lock`. A team skill wins over a project or global
  skill of the same name.
- **Reach.** A team's rule is `team` (members may reach each other), `lead` (the
  lead may reach every member; members may reach the lead alone) or `none`. An
  agent's own reach may also be `team` or `lead` (`axel agent edit --reach team`),
  meaning the same across all its teams. The **effective reach** combines them:
  - the agent's own rule is `anyone`, `team` or `lead`. `nobody` and a bare `--allow`
    list set no rule: `nobody` is the default, and an untouched agent can't be told
    from one set to nobody on purpose;
  - its teams' rule is the union of every live team whose rule isn't `none`;
  - with both, the stricter wins (both must allow). With one, that one applies.
    With neither, the agent reaches nobody;
  - the agents its own reach names (`--allow`, or the owner's "always allow") are
    allowed on top: the owner named each one.

  `axel send`, summons (`check_summon`) and the "may answer whoever may reach it"
  rule all use the effective reach. `axel agent show` prints each team's part and
  how they combine. A remote job carries the reach as the names it allows today,
  since a host knows no teams.
- **Wire.** Kind 123, on no thread, signed by the owner or one of its devices, tag
  `["d", team_id]`, content `{team_id, owner, name, members: [{profile_id, role}],
  skills, policy: {reach}, lead, archived}`. Latest `(created_at, id)` wins per
  `team_id`, as for profiles. A record whose signer doesn't speak for `owner`, or
  that names another owner's profile, is refused. One that names a profile not
  received yet waits and is revived when the profile arrives. Local edits are
  unsigned (`updated_id` NULL) until published; every `axel team` change publishes
  at once, with the owner key.
- **Archive.** `axel team rm` archives the team on every device. Its rule and its
  skills stop applying, and members get no roster for it.

Not yet: `@core` as an address, teams spanning owners, and teams scoped to a thread.

## Identity and crypto

- **Curve:** Ed25519 via `ed25519-dalek` 3. Public keys are 32 bytes, shown as
  base58 (the same encoding as Solana addresses, so an agent key *is* a valid Solana
  address if you ever want it to be). Signatures are 64 bytes, verified with
  `verify_strict`.
- **Owner key:** one per environment, generated on first run. It is also the machine's
  device key: linked by another owner (kind 120), it speaks for that owner.
- **Agent key:** one per instance, generated on `axel agent new` or the first time a
  profile runs on a machine, attested by that machine's key.
- **Attestation** (adapted from Buzz NIP-OA):
  `preimage = "axel:agent-auth:v1:" || agent_pubkey_b58 || ":" || conditions`,
  `sig = Ed25519(owner_sk, preimage)`. Stored as `["auth", owner_pk, conditions, sig]`.
  `owner == agent` is rejected. Conditions mini-language (`kind=N`, `created_at<T`,
  `&`-joined) is ported verbatim.
- **Key storage:** OS keychain (`keyring` crate), service `axel`, one JSON blob under
  user `secrets` so there is one prompt per process; entries `owner` and
  `agent:<pubkey>`. Fallback: `~/.axel/secrets.json` written atomically with `0600`.
  Write-then-read-back verify. Refuse to launch an agent whose key is missing.
- **Encryption** is out of scope for v0 (local DB, single user). When needed, each
  identity gets a separate X25519 key rather than converting the Ed25519 key.

## Message envelope

NIP-01 shape, Ed25519 signature:

```
Envelope { id: [u8;32], from: PubKey, created_at: u64, kind: u32,
           tags: Vec<Vec<String>>, content: String, sig: [u8;64] }
id  = sha256(canonical_json([0, from_b58, created_at, kind, tags, content]))
sig = Ed25519(from_sk, id)
```

Tags: `["p", pubkey]` recipients (mention resolution from `@name`, ported from Buzz),
`["e", id, "", "root"|"reply"]` threading (NIP-10 port), `["t", thread_id]` the Axel
thread this concerns, `["h", harness]`, `["k", permission|question|auth]` for blocked
kinds.

## Data model (SQLite, WAL)

See *The thread model* above for `threads`, `thread_projects`, `sessions`, `status`,
`usage`, `usage_samples`, `messages`, `projects`. Plus:

```sql
environments(id PK, label, rex_host_id, is_local, created_at)
agent_profiles(profile_id PK, owner, name, harness, model, effort, skills_json, prompt,
       color, runtime_mode, created_at, updated_at, updated_id, archived_at)
agents(pubkey PK, profile_id, device NULL, auth_tag_json, announced_id, created_at,
       last_seen_at, archived_at)        -- instances; device NULL = this machine
devices(pubkey PK, owner NULL, label, route NULL, link_event_id, linked_at, revoked_at,
       revoke_event_id)                  -- owner NULL = an owner's own label
mentions(message_id, pubkey, PRIMARY KEY(message_id, pubkey))
message_refs(message_id, ref_id)
read_frontiers(pubkey, scope, through_created_at, through_id, PRIMARY KEY(pubkey, scope))
```

## Workspace layout

```
axel-next/
  Cargo.toml              workspace, edition 2024
  AXEL.md                 dogfood config for this repo (CLAUDE.md links to it)
  docs/DESIGN.md          this file
  docs/RESEARCH.md        what we learned from Rex, t3code, Buzz, Axel v1, Entire
  docs/IMPORTS.md         provenance of every imported module
  docs/adr/               decision records: why a design is what it is
  docs/rfd/               requests for discussion: ideas, risky research, open questions
  crates/
    axel-identity         Ed25519 keys, base58 encoding, attestation, keystore
    axel-inbox            envelope, kinds, threading, mentions, inbox queries
    axel-config           AXEL.md frontmatter+body, agent profiles, skills, harness drivers
    axel-store            SQLite schema, migrations, repositories
    axel-rex              Rex client (floating layers, windows, labels, status, events)
    axel-tui              ratatui launcher + inbox
    axel                  the `axel` binary
```

Imports: see `IMPORTS.md`. Nothing is copied with its relay/tmux/Tauri coupling.

## Phases

- **P0 (now):** skeleton; identity; inbox core; config+skills port; Rex client via
  CLI JSON; dashboard + launcher TUI; thread launch into a Rex window in autopilot;
  Claude hooks → status, questions, token usage; guard hook.
- **P1:** ACP runtime mode (chat rendered in the TUI, permissions answered in-protocol);
  worktree isolation port; `init.lua` action and key mode; Codex notify.
- **P2:** remote environments: register SSH/Rex hosts, launch on them, aggregate their
  DBs into one dashboard; `axel thread move` (transcript + branch handoff with
  `claude --resume`); t3code-style delegation (child thread elsewhere, follower here).
- **P3:** provider handoff mid-thread (context transfer records), checkpoints as hidden
  git refs.

## Non-goals

- A GUI. Rex is the GUI.
- Nostr interop. Ed25519 and a local DB are deliberate.
- Driving agents by typing into their terminals.

## Managed runtime (ACP) and the thread view

The `pane` runtime (the native CLI in a Rex pane) stays. The **managed** runtime is what
makes the thread the place you work: Axel drives the harness over **ACP** (Agent Client
Protocol, JSON-RPC over stdio) and owns the conversation. One protocol covers Claude,
Codex, OpenCode (`opencode acp`), Goose (`goose acp`) and others.
Antigravity is a builtin harness launched with `agy acp`. The `agy` alias
selects the same harness. Neon is selected as an Antigravity model, for example
`antigravity/gemini-4-neon-xhigh`. Model and thinking options use the shared
ACP negotiation. Quota polling keeps the existing `agy` bucket names.

**Claude's adapter is built in** (`axel claude-acp`, `axel-acp/src/claude/`): a Rust port of
Zed's `claude-code-acp` 0.16.2 that drives the `claude` CLI directly, the way Anthropic's
Agent SDK does (`--output-format stream-json --input-format stream-json
--permission-prompt-tool stdio`, plus the SDK's control protocol: `initialize` with the
appended system prompt and a PostToolUse hook, `can_use_tool`, `interrupt`,
`set_permission_mode`, `set_model`). Up to the host it sends the same ACP as the Node
adapter: message and thought chunks, tool calls with the same titles, kinds, diffs and
locations, plans, slash commands, the same permission options and stop reasons, the same
replay on `session/load`. One difference on purpose: Claude uses its native Read / Write /
Edit / Bash instead of the adapter's `mcp__acp__*` stand-ins (Axel's `fs/*` handlers read
and write the disk just like them), which also saves Claude a ToolSearch round trip per
turn. No Node or npm is needed; `AXEL_ACP_CLAUDE=claude-code-acp` goes back to Zed's.
`crates/acp/tests/claude_acp.rs` checks it against a fake `claude`.

**Composer completion.** Tab opens the destination session's slash menu. Codex lists enabled skills
for that session's cwd through app-server and refreshes the catalog on `skills/changed`, even while
idle. The menu shows skill names and descriptions and distinguishes duplicate names by path. Codex
skills can be completed at later word starts with `/` or `$`. The menu inserts `$name` and keeps the
selected path with its name through edits, queuing, retries, and steering. Owners can also type an
unambiguous `$name` or use `/name` in command position. Built-in command names are reserved.
Axel resolves only the owner's invocations and sends typed skill input. If the selected path is disabled or removed, the reference goes
through as ordinary text.

**Workspace files in the composer.** Nothing opens while typing, as with `@` and `/`. Ctrl+G
looks files up by name for the word at the cursor (names starting with it first, then names
and paths containing it, then fuzzy matches); Tab on a path-shaped word (`./`, `../`, `~/`, or a
`/` after its first character) completes it like a shell, at once when only one file fits. A pick
removes the word and adds the file as an attachment chip, so it reaches Claude and Codex as the
same ACP blocks as a dropped file and survives queueing, editing, retries and steering. The
search runs in the launch directory of the session the draft goes to, which the host reports over
its socket (`Workspace`), so a thread with several projects searches the one its agent works in.
Files come from `git ls-files -co --exclude-standard` (ignore rules hold; deleted tracked paths
are dropped) or, outside a repository, a walk that skips hidden entries. Reading stops at 50,000
paths, and only regular files that stay under the root after resolving symlinks are offered. The
list is read on a worker thread and reused for five seconds. A new listing goes on screen only at
the next draw, keeping the picked file picked, so a key always acts on the rows the owner saw. A change of recipient drops the list and any
listing in flight. A host from before `Workspace` turns the search off for its session, and Ctrl+G
says to restart it. Remote recipients have no file search yet: that needs a host-side lookup.
The web composer has the same picker, with the same keys (issue #47). Its server looks files up
for the session a send would reach (a leading `@name`, else the pinned recipient) and binds each
pick to that session: a pick is refused once the draft goes to another session, and the typed word
stays in the draft until the attachment is taken.

**Images from the clipboard.** Ctrl+V in the terminal composer reads the system clipboard,
since a bracketed paste carries only text. It uses the platform's own tool, so Axel takes no
new dependency: `wl-paste` on Wayland, `xclip` on X11, each with a 2-second timeout. An image
(PNG, JPEG, GIF or WebP, by its bytes) is staged as `~/.axel/attachments/image-*`, the web
pane's directory and code (`axel_acp::attach::stage_image`), and becomes a chip like a dropped
file. The terminal accepts at most 5 MiB, the ACP inline limit, so a pasted image always reaches
the agent as an image block rather than a link; the web upload keeps its 10 MiB. Text on the
clipboard is pasted as a bracketed paste would be, so copied file paths still become chips. A
missing tool, an empty clipboard or an oversized image is a status line. macOS is left out for
now: reading «class PNGf» through `osascript` has not been shown to yield real PNG bytes, and
Ctrl+V there says to drop the file in or pick it with Ctrl+G. Linked devices are a follow-up:
`Command::Prompt` would have to carry the bytes, not a path.

Staged images are removed by `axel gc` after 7 days unless something may still send them: a
queued or failed message, a turn still running in a live session, or a turn that failed, on a
thread that is not archived. Drafts are not in the store, so the terminal composer, and the web
composer's server for the chips its page reports, refresh their mtime every hour; removing a chip never deletes
the file, since the same path may be queued or in flight.

**So is Codex's** (`axel codex-acp`, `axel-acp/src/codex/`). Zed's `codex-acp` compiles
OpenAI's engine in (codex-core, pinned to one Codex release), so it lags the `codex` you
have installed: it can't use models newer than its pin. Axel's drives your `codex` over
its own JSON-RPC protocol, `codex app-server` (`thread/start` or `thread/resume`,
`turn/start` with the session's approval policy, sandbox and model, `turn/interrupt`,
`model/list`, `review/start`, `thread/compact/start`), and answers Codex's command,
file-change and permission approvals from the host. Up to the host it sends what `codex-acp`
0.16.0 sends: chunks, tool calls with its titles, kinds, locations and diffs, plans, usage,
its slash commands and permission options, replay on `session/load`. It differs in three ways:

- it takes the host's mode ids, each an approval policy and a sandbox:
  - `default` asks unless the action is known to be safe, in a workspace-write sandbox;
  - `acceptEdits` asks on request, in a workspace-write sandbox;
  - `plan` is read-only;
  - `bypassPermissions` never asks and has no sandbox;
- it supports `session/set_model`;
- it passes the identity prompt as Codex developer instructions.

`AXEL_ACP_CODEX=codex-acp` goes back to Zed's. `crates/acp/tests/codex_acp.rs` checks it
against a fake app-server.

**Custom ACP agents** use the same host as the built-in adapters. When a model
selector is advertised in `configOptions`, the host selects it with
`session/set_config_option`; otherwise it uses legacy `session/set_model`.
Grouped provider choices are supported. Standard `usage_update.used` and `size`
are context gauges. A cumulative USD `cost` is added only as it grows, without
counting it again from the adapter's usage extension or prompt reply. Other
currencies stay out of the USD total.

**Reasoning effort** is part of an agent's profile, beside its model: `low`, `medium`,
`high`, `xhigh` or `max` (`axel agent new|edit --effort`), or none for the harness's own
default. It lives on the agent's record and travels in each remote job's agent profile,
updating (or clearing) the host's record for that agent before the session starts. It is
applied by capability, never by harness name:

- a **pane** gets the harness's own flag ahead of its other arguments
  (`Harness::pane_effort_args`: Claude Code `--effort`, Codex `-c model_reasoning_effort=`,
  Pi `--thinking`, Grok `--reasoning-effort`, Hermes `--reasoning`);
- a managed session under one of **Axel's own adapters** gets it in `_meta.axel.effort` of
  `session/new` / `session/load`, and the adapter starts the harness at it (Claude Code
  `--effort`, Codex `model_reasoning_effort` in the thread's config overrides);
- **any other ACP agent**, a Claude or Codex behind an `AXEL_ACP_CLAUDE` / `AXEL_ACP_CODEX`
  override included, is set through the effort selector it advertises in `configOptions`
  (category `thought_level`, else one named for effort, reasoning or thinking, never a
  summary selector), with `session/set_config_option` and only to a value it offers.

A level that cannot be applied never fails the session. Axel says so: at launch for a pane,
on the thread and in the log for a managed session, and in `axel agent show` for what is
knowable in advance. A pane, or a session under Axel's own adapter, then runs at the
harness's default; an ACP agent Axel could not change keeps the level it already has, which
the warning names when the agent reports it.

An agent without the live-steering capability queues prompts until its turn
finishes. Ctrl+S cancels that turn and sends the new prompt. The live-steering
extension is available to any ACP agent, not only Claude and Codex.

**A message sent while the agent works goes into its turn.** The agent reads it at its next
step instead of after the whole turn, and nothing is interrupted. ACP has no word for it, so
both adapters take two requests of Axel's own, and advertise them as
`agentCapabilities._meta.axel.steer`:

- `_axel/steer {sessionId, messageId, prompt}`: into the running turn; `accepted: false`
  when none is running (the host then sends it as a prompt). When it lands, the adapter
  sends `_axel/steered {messageId}`.
- `_axel/unsteer {sessionId, messageId}`: withdraw it if it hasn't landed;
  `withdrawn: false` once it has. The host edits a message by withdrawing it and sending the
  new text.

Claude takes such a message into its queue and folds it in at the turn's next step, between
tool calls. It echoes it back as it does, with `--replay-user-messages`, and one sent after
the turn's last step runs as a turn of its own, which the same prompt waits for.
`cancel_async_message` withdraws it. On `session/cancel`, the adapter withdraws what hasn't
landed and says so (`_axel/unsteered`), and the host runs those next. Codex takes one with
`turn/steer` against the active turn id, at once, so there is nothing to withdraw.

Messages from other agents still wait for their own turn, so the answer goes back to the
sender by itself. So does anything sent to an adapter without the capability. `Ctrl+S` still
interrupts the turn and starts a new one with the message.

```
thread view (TUI, any pane) ──unix socket──▶ axel session host <id> ──stdio/ACP──▶ adapter ──▶ harness
        ▲                                        │  prints the raw log (this pane *is* `l`)
        └──────── polls conversation_items ◀─────┘  appends every frame to ~/.axel/logs/<id>.jsonl
```

- **Session host**: `axel session host SESSION` runs in its own Rex block, labelled
  `agent · title`. Outside Rex (an agent's shell, say) `thread new`, `spawn` and `resume`
  start it detached instead: its own process session (`setsid`), stdin from `/dev/null`,
  output to `~/.axel/logs/SESSION.host.log`. The command returns once the host's socket
  accepts, so the session outlives it (a tool call's limit, a `timeout`); a host that
  exits first ends the session and the command fails with the log's tail. `--here` makes
  the command itself the host, in Rex or out. Pane runtimes and `axel session resume`
  still run in the foreground. A child never inherits its caller's launch inputs
  (`AXEL_PROMPT`, `AXEL_ATTACHMENTS`, `AXEL_PROMPT_FROM`, `AXEL_CWD`, `AXEL_RESUME`):
  an agent's shell would otherwise hand its own first prompt to every session it starts.
  The host drops them from its own environment once read, so its harness never sees them. It spawns the adapter, does `initialize` → `session/new` (cwd = the
  thread's workspace), then serves commands on `$AXEL_HOME/run/SESSION.sock` (JSON lines:
  `prompt`, `cancel`, `answer`, `status`, `stop`). It turns `session/update` notifications
  into `conversation_items` rows and answers `session/request_permission` by **policy**:
  `autopilot` allows everything the guard doesn't deny; `edits` allows read/edit tools and
  asks for execute; `supervised` asks for all; `plan` denies writes. "Asks" = a `Permission`
  item with `Pending` status; the thread view answers it through the socket. Every frame
  is logged to `~/.axel/logs/SESSION.jsonl`, and the host pane prints a readable, coloured
  line per event. That pane is the raw altitude.
- **A host older than the database** (issue #26): a host runs for days, and a newer
  `axel` may migrate `~/.axel/axel.db` meanwhile. Every store write checks `user_version`
  inside its `BEGIN IMMEDIATE`, under the write lock a migration also takes, so the old
  build's SQL never runs against the new schema: once the database is newer the store
  refuses every write (`SchemaUpgraded`, latched). The host then starts no turns: a turn
  is admitted by storing its prompt as the thread's message, before `session/prompt`, so a
  refused write refuses the turn (new prompts, `steer`, and the queue after a turn ends;
  queued prompts stay pending). It stops printing one `store:` line per failed write, says
  once in its pane to restart it, and keeps its OSC 7501 record at `error` until it exits. It can't say so on the thread, since that is a write.
  Instead the host records its build's `SCHEMA_VERSION` with its socket (local column
  `sessions.host_schema`), and `axel session ls`, the thread view's footer, the agents
  pane and the web pane compare it with the database: **stale** when older, **unknown**
  for a host from before hosts recorded it. `axel session restart SESSION` stops the host,
  waits until it, its adapter and its harness have all exited (they may still be writing
  the conversation) and its socket refuses; it refuses to go on when it can't find the
  host's processes or confirm that. It then ends the session and starts a new one on the running
  `axel` that `session/load`s that session's own conversation, in its mode or narrower.
  Managed hosts, including detached hosts, check for a compatible installed executable when
  idle or after the active turn finishes. They wait for the old adapter and harness to exit,
  then replace the host process in place. The replacement loads that session's own native
  conversation, reusing its workspace, runtime mode, socket and session id. It restores the
  pending prompts in queue order. If no compatible executable is available, the host keeps
  reporting the manual restart command. Pane sessions and bounded single-turn workers stay
  outside the automatic handoff.
- **Thread view**: the timeline at *conversation* altitude (your messages, agent prose,
  questions inline), tool bursts folded into one line; Space expands a fold into the
  *tools* altitude; `l` focuses the host pane (raw); Esc back. A composer at the bottom:
  text → `prompt`; `@name` → summon that agent onto the thread (new managed session) or
  hand the text to it if live; pick an option on a pending permission/question → `answer`.
  The text goes as typed, mention included. Without a mention it goes to the live session
  whose agent replied last; the footer shows the target (`→ nova`, `→ +vega` to summon).
- **Catch-up**: agents can't see each other's turns, so the host starts each turn with
  what its agent missed since its last one (`axel-acp/src/catchup.rs`): other sessions'
  assistant replies, the owner's and other agents' messages to them, `fyi` notes left in
  this session, and the live peers with their status. On the wire only; the stored user
  message stays as written. The first turn of a session gets the recent thread instead.
- **Questions**: Claude's `AskUserQuestion` is on. The Claude adapter asks each question
  as a `session/request_permission` whose options are the choices (ids `answer:<n>`, plus
  `answer:none` for "none of these"); the host never lets policy answer those, records a
  `Question` item, and reports `blocked` + `kind=question`. The composer puts each new
  question to you through Rex (`axel thread ask THREAD ITEM`, its own process): every
  connected Rex app, Mac and iPhone, shows it in the command palette and the first answer
  wins. A single-choice question also takes typed text, which declines it and redirects
  the agent as the composer's Enter does. A multi-select answer outside its bounds is
  asked again with the bounds in the title. When the question is answered elsewhere, Axel
  stops waiting and Rex closes the prompt everywhere. Rex asks only from a configuration
  file action, so Axel keeps `axel.lua` in Rex's config directory, required from a fenced
  block in `init.lua` (`axel rex setup [--remove]`; installed on first use and by `axel
  setup`). When Rex can't reach anyone (no app, module refused) the question opens in a
  floating, centered pane instead (`axel thread answer THREAD ITEM`), as it always does
  with `AXEL_QUESTIONS=pane`: ↑↓ and Enter, or a digit, answers it; Esc leaves it to the
  composer. The labels picked go back to
  Claude as the tool's `answers`. Multi-select questions show checkboxes: Space or
  digits toggle, Enter confirms the selected set. Decline clears other checks;
  single-choice questions retain immediate Enter/digit answers. MCP array enum
  forms use the same popup, honoring min/max selection counts and returning the
  original values. The host validates composite answers only for explicitly
  marked questions; permission grants never accept multiple selections. Failed
  sends retain checks, and completed cards show the selected labels. Existing
  live hosts need restarting to load this protocol extension.
- **Tool call details**: in the conversation pane each run of tool calls is an OSC 8
  link, `axel-links://tools?thread=…&fold=<first call id>&session=…&server=…`
  (`axel://` is the app's sign-in callback). A small handler app,
  `~/.axel/apps/Axel Links.app` (an AppleScript applet that declares the scheme;
  `axel links install`, or built on first use), hands each URL to `axel open-url`,
  which opens a floating Rex pane down the right of the window (titled with the agent and
  the number of calls) running `axel thread tools`: the run's agent and time span, then
  each call with its start, duration and status, its input as its kind reads best (a
  command and what it's for, an edit as a diff, a file and its lines, a search), and its
  output (as stored, up to 4 KB), printed as plain output so it scrolls natively; Esc or
  q closes it. Code is highlighted with syntect's bundled syntaxes (no themes: syntax
  scopes map to the terminal's own palette, like bat's `ansi` theme): commands as shell,
  edits and writes and what a read returned as their file's language.
- **Recovering a session**: a message for a managed session whose host has died
  (its socket refuses, or is gone) ends that session and resumes the agent on the
  thread, in its harness conversation (`--resume`/`session/load`), with the message as
  the first prompt. Any summon of an agent back onto a thread it worked on resumes its
  last conversation there. The reconciler counts every Rex block (`session.list_blocks`),
  detached ones included, so a minimized agent pane is never taken for a closed one.
  A managed session in no Rex block is checked through its socket instead (a pid can be
  reused; the socket is the session's own): refused or gone ends it, `its host exited`.
  The probe never blocks, and a full queue counts as a listener. Where a full queue is
  refused too (macOS), a paused session ends only once the host its pause recorded is gone.
  It runs when the UI opens and when threads or sessions are listed, Rex or not.
- **Answers come back**: a turn another agent's message started (`Sender`, not `reply`)
  ends by returning its last assistant message to that agent: the host runs `axel send
  --reply --to <agent>` with the session's environment (signed, policy-checked and
  delivered as any message; tagged `reply`; never summons). The asker reads it framed as
  an answer the owner has already seen. A turn a reply started returns nothing, so
  agents can't ping-pong.
- **Summon loops**: a target is a loop if it already appears in the caller's
  ancestry on the destination thread. An agent can start a fresh thread for
  itself, start a session on an empty thread, or join a thread it has already
  worked on, subject to the loop check. Any agent that knows the ID of an empty
  recorded thread can claim it. Parent links cross threads, so the caller still
  supplies the depth and runtime-mode limits and the target still needs budget. Remote jobs do not carry session links and
  continue to refuse re-entry by an agent already in the chain.
- **Asking for reach**: when `send` is refused only because the sender may not reach a
  recipient, Axel's MCP server asks the owner by MCP elicitation (one choice: allow this
  message, always allow, don't allow). The Claude adapter answers Claude's `elicitation`
  control request like a question, so it floats in front of the owner. "Always" writes
  the policy as `agent edit --allow` would; "this message" is a grant scoped to that one
  `send` call (a guard), honoured by both the message and summon checks. A client that
  can't elicit gets the refusal with the command, as before.
- **The window's name is the thread's**: a docked thread names its Rex window after its
  title, and the stream pane watches `rex events` for `window_label_changed`: a name typed
  over the window in Rex becomes the thread's title (Rex's placeholder and the title as
  Axel shortens it for the tab don't count, so Axel's own labelling renames nothing).
- **Composer panels**: Ctrl+D opens the thread controls. `t` selects an agent,
  then offers Pause/Resume, Kill, and Remove from thread. Pause freezes its host
  and descendants while keeping their memory; Resume continues them in place.
  A local process record stores their PID and start time to avoid signalling
  reused PIDs. Killing a paused agent wakes it before using the normal stop path.
  Remove stops that agent and applies a signed participant removal. The roster
  follows session starts and participant add/remove events; old session rows and
  turn history remain. An explicit new summon rejoins the agent. The default
  composer target excludes removed agents. `x` at the top level stops all live
  sessions. These actions leave other agents and other threads intact.
  `axel thread refresh THREAD` reloads the thread's Rex views on the installed
  binary while its agents keep running. Ctrl+T opens a focused
  floating shell in the thread’s project directory, using its worktree when present.
  A thread without a local project uses the composer’s directory.
- **Usage reconciliation**: the usage pane reads native Claude transcripts (in
  Claude's own config directory and every agent's `--claude-config-dir`) and
  Codex rollouts on a worker every 30 seconds. Deduplicated native calls replace
  reported token and cost estimates in local read views; signed events stay intact.
  Calls retain their timestamps and belong to the Axel session active when they
  occurred. Resuming a native conversation cannot import its old cost as new spend.
  Missing or invalid logs retain the last good snapshot. Unavailable local logs,
  including remote sessions, fall back to reported usage. Rebuilds preserve this
  local cache. Codex request ledger rows are authoritative once available; their
  cumulative notification mirrors are not added again, including after compaction.
  Older rollouts use cumulative differences. Prices apply per call, including
  one-hour Claude cache writes and supported Codex long-context tiers. All cost
  reads and budget checks use the same reconciled views, with budget windows based
  on call timestamps. The pane labels Axel's rolling 24-hour estimates with `~$`;
  external tools can include work outside Axel and use calendar-day windows.
  `axel usage --refresh` reconciles explicitly and prints per-agent 24-hour totals.
- **Tokens and cache reads.** Every token figure (pane, dashboard, thread header,
  controls, CLI, web, charts) is input + cache writes + output. Cache reads stand beside
  it, dimmed, as "cached": a Claude call re-reads the whole conversation from the
  cache, so they are most of the raw sum and would make a session look many
  times heavier than it is. They are still recorded, sent in usage events and
  priced. A row that only read from the cache stays listed; its chart is empty.
- **Release hints**: the split composer checks GitHub's latest release on a worker
  thread and only reads results through a channel. A shared six-hour cache avoids
  repeated requests across panes. A newer major or minor, or a patch gap greater
  than ten, adds a footer suggesting `axel update`. Drafts and status stay intact.
  `axel update` runs `curl -fsSL https://axel.md/install | sh` with inherited
  terminal output and propagates download or installer failures.
- **Terminal colours**: normal text and surfaces use the terminal's own foreground
  and background. Selections reverse those colours, and code explicitly resets
  its background and uses the terminal's blue. Approval cards do not force a dark
  surface. Tool-detail bands and their inline edit diffs derive subtle backgrounds
  from the terminal palette, using native defaults when the bounded probe fails.
  Tools and diffs share a cached probe, run before terminal event reading begins.
  The same rendering works with light and dark Rex themes.
- **Conversation history**: the latest 500 local items form the visible window.
  Shared turn summaries fill in sessions that have no local items anywhere.
  Local sessions that age out of the window do not reappear as summary rows.
- **Composer arrows**: Up and Down move through the wrapped rows on screen,
  keeping the intended column across shorter lines. This also applies to recalled
  prompts. History changes only beyond the first or last screen row.
- **Typing in the message pane**: plain typing or pasted text goes into the composer
  directly below that stream, which takes focus. Existing draft text is preserved.
  The transfer is a paste, so digits cannot answer a waiting approval and newlines
  cannot send a message. Scrolling and selection stay native to the terminal.
- **Agent panes**: a managed session's host pane (`<agent> · <thread> · log`) starts
  minimized: a detached Rex block, running but in no window. ^L in the composer shows the
  log of the agent you're talking to beside the conversation (`session.move_block`), and
  minimizes it again (`session.detach_block`). The thread's stream pane reports one
  OSC 7501 record per live agent (`id=<agent>`, its state, `kind` when blocked), and a
  root record (no `id`) for the thread: the most urgent agent state, the thread's title,
  and each agent's state as `msg`. The root record is what Rex's tab and sidebar show.
  A finished turn is recorded `done` (cancelled: `idle`, failed: `error`), which Rex marks
  as an unseen result, and the pane rings the bell (BEL) whenever an agent becomes `done`
  or `blocked`, as Claude Code does when it finishes or needs you.
- **Declutter** (RFD 0008): Ctrl+O in the composer switches the thread between
  everything and a decluttered view, as a HUD's declutter does. It is a view only:
  no item is removed, and sending, reply targets, agent states and catch-up see the
  whole thread either way. Decluttered, the owner's messages, permissions and
  questions (pending or answered) and errors always show. Of an agent, the thread
  shows what its level says: `everything` is everything, with the messages it sends and
  gets; `outcomes` (the default) is the last assistant message of each finished turn;
  `replies` is that only for turns the owner started. The level is the thread's
  for that agent when it has one, else the agent's own (`axel agent edit NAME
  --declutter everything|outcomes|replies|default`). Addressing an agent by name in the
  composer of a decluttered thread sets the thread's level for it to `everything`. A turn
  still running shows none of its prose: its last message isn't known until it ends.
  Everything held back between two rows that show is **activity**, a line per agent:
  what it last said there, or what its tool calls did, and how much more there is
  (`⋯ nova  All green; the flaky test is gone · 8 updates · 1 report · 14 tool calls`). In Rex
  each line links to a floating pane of that agent's held-back work in that stretch
  (`axel thread activity`); in the full-screen view Space opens it in place. The
  thread controls (Ctrl+D) have a **Declutter** step (`d`): the switch (`o`), every
  agent with its level and where it comes from (default, its own, this thread), and
  under the list what the selected agent last said in the newest held-back stretch.
  Space steps the selected agent's level for this thread, `u` goes back to its own,
  `p` saves the level as its own on every thread, `r` puts every agent back to its
  own on this thread. No change asks first, and the pane stays on the step. The
  composer footer says `DCLT n hidden`. The switch (`thread_views`) and the levels
  (`agent_declutter`, `thread_agent_declutter`) are local-only rows, never
  envelopes; the stream pane reads them on its tick and prints the thread again when
  they change. The web panes don't declutter yet.
- **Notes**: `send` with `fyi` (`axel send --fyi`) tags the signed message `fyi`. To a
  live managed session it's `Command::Note`: a `UserMessage` item with `fyi: true`, no
  turn started, read in the next catch-up. It never summons. Inbox entries that already
  reached the recipient as a prompt or note are `handled`.
- **What is shared**: per completed turn, one signed `turn` envelope (kind 40): user text,
  assistant text head, tool-call counts, duration, stop reason, usage if known. Remote
  participants see the conversation; raw logs and full items stay on the environment.
- **Usage** for managed sessions: taken from adapter `_meta`/usage fields when present,
  else from Claude's transcript as for pane sessions. Best effort in P0.

## Turn checkpoints: what a turn changed

Autopilot only works if what comes after is cheap: what changed, is it right, and if
not, make it go away. The host saves the owner's message before context preparation
or checkpoint I/O so the conversation can display it promptly. It still takes the
before snapshot before sending the prompt to the agent.
Every turn in a git workspace leaves a **checkpoint**: a hidden
commit of the tree before the turn and another after it, made the way the remote handoff
snapshots a tree (`axel_acp::checkpoint`: a temporary index, tracked and untracked files,
not ignored ones, unsigned, on top of HEAD; a clean tree is HEAD itself). They live under
`refs/axel/checkpoints/<thread>/<session>/<ordinal>/{before,after}`, which nothing lists
or pushes. A snapshot has a time budget (10 s in the host, 6 s in a hook): past it, or
outside a repository, the turn simply has no checkpoint.

- **Managed sessions**: the host snapshots before the prompt goes out and after the turn
  ends, and notes the files the edit tool calls name (their ACP locations).
- **Pane sessions** (Claude): `UserPromptSubmit` opens the turn and takes `before`,
  `PostToolUse` notes `Write`/`Edit` paths, `Stop` takes `after` and shares the turn. Each
  hook is a fresh process, so the open turn sits in the local `turn_marks` table. (Codex
  has only `notify`, at the end of a turn: not covered yet.)
- **What is shared**: the `turn` envelope (kind 40) gains `changes`: the two commit ids,
  the file list (status, lines added and removed, `authored` when this session's edit
  tools touched the file) and `between_turns` when the tree at the start didn't match the
  previous turn's end. The diff itself stays in the repository that ran the turn.
- **Seeing it**: a dim change line under the turn in the thread view, `↗ 3 files  +42 −7`,
  or `2 files (+1 not this agent)` when other hands changed files during the turn. In Rex
  it's a link that opens the turn's diff in a floating pane; `axel thread diff THREAD
  [--session S] [--turn N] [--stat]` prints the same.
- **The diff pane** (`axel_tui::diff`): the default reader prints all changed
  files as ordinary terminal output, like the conversation and tool-call panes.
  Rex owns scrolling, trackpad momentum, text selection, and search. The reader
  does not use the alternate screen or capture the mouse. Output changes only
  when the terminal width settles after a resize, a layout is selected, or the
  turn or saved notes change. `s` switches split and unified layouts. `[` and
  `]` step between the session's turns. The agent's own files come first.
  Old and new text sit side by side when the code area has 110 columns.
  Syntax comes from the immutable before/after checkpoint blobs, parsed as
  complete files to preserve multiline state. Highlighting is bounded and
  optional. Terminal foreground and background queries derive soft addition
  and removal surfaces. Changed words use a slightly stronger tint while
  retaining syntax colours. Unsupported terminals use native surfaces and word
  underlines. Tabs and wide characters use terminal columns.
  `r` enters explicit line review on the alternate screen. Wide panes show a
  directory-grouped file navigator and a pinned file header. Left/Right pan
  long lines; clicking a file or line selects it. `n`/`p` jump between hunks.
  `v` marks lines, `c` writes a note, and Tab chooses the old or new side.
  `q` or Esc returns to native reading. With no edits, the printed diff stays
  intact. Notes wrap on their source side and share geometry with code.
  Drafts are kept in `~/.axel/reviews/`; Enter sends them as one message, a
  fenced `review` block per note with its path, line range, side, source text,
  and note. Delivery uses the live managed session, else summons the agent.
  Enter, undo, restore, and turn navigation work in both modes. See
  [ADR 0010](adr/0010-native-scrollback-for-diff-reading.md).
- **Undo** (`u` in the pane, `axel thread undo`): the reverse of the turn's
  `before..after` patch, limited to its authored files (all of them when none is
  marked), applied to the working tree only, after a snapshot of the tree under
  `refs/axel/checkpoints/<thread>/undo/<n>` so an undo can be undone. A hunk that later
  work overlaps stops it before anything is written; `R` (`--restore`) then rewrites the
  turn's files to their `before` content instead. Not offered while the agent is
  mid-turn. The agent gets a note saying which files went back, so it doesn't build on
  code that's gone.
- **Across environments**: a turn that ran on a host is read here after `git fetch` of
  `refs/axel/checkpoints/<thread>/*` from the host's copy of the repository, over the
  same SSH connection the handoff uses. Undo runs where the checkout is.
- **Pruning** (`axel gc`, also after `axel thread archive`): checkpoints of archived or
  deleted threads go after 7 days; on live threads, after 30 days only each session's
  latest 20 turns stay. Git's own gc reclaims the objects. The same command removes old
  staged images (see "Images from the clipboard").
- **Not yet**: Codex pane sessions (no turn-start hook), and settings for the retention
  numbers. Why turns and not commits, and what to borrow from Entire's commit-time
  design: `adr/0001-turn-checkpoints-not-commit-checkpoints.md`.

## Embedded headless sessions

`axel-core` embeds finite ACP sessions in other applications. It depends on
`axel-acp` with default features disabled. The `managed` feature preserves
the existing CLI host, adapters, store projection, identity and Rex support.
The headless dependency graph includes none of those application crates.

The caller supplies the executable, working directory, environment and MCP
servers. `run` owns the child process group and drives a scoped callback.
The callback issues sequential turns and receives typed ACP updates through
a nonblocking observer. Observer failure, protocol limits and deadlines stop
the session. Interrupted prompts cannot be retried on the same session.
Permissions default to cancellation. The process inherits no environment.
These controls complement an external sandbox; they cannot constrain tools
implemented inside the adapter itself.

The embedding application owns durable inputs, inboxes, tool authority,
provider policy and restart recovery. This keeps model supervision outside
latency-sensitive application loops. There is no database or per-update disk
I/O in the core. Expected provider latency is seconds; local framing and
callback dispatch should be small by comparison. Input memory is bounded to
one 1 MiB frame at the transport edge; the SDK also owns protocol state.
We make no end-to-end latency claim without a provider benchmark.

See [the crate guide](../crates/core/README.md) for the API and limits and
[the contract](CONTRACTS.md#axel-core) for ownership guarantees.
## Local swarm admission and replay

`axel-swarm` implements the first foundation of
[RFD 0010](rfd/0010-bounded-swarms.md). The library supplies deterministic command
application and a local SQLite journal. The CLI adds a local research controller
and a dedicated live panel. Existing teams and messages retain their behavior.

A run identifies a root thread, controller environment and finite resource
policy. Tasks declare existing dependencies. Admission allocates a unique
attempt generation and reserves active capacity and estimated spend atomically.
Waiting parents retain their spend reservation while yielding active capacity.

Every write takes an immediate SQLite transaction, replays the bounded journal,
validates the command and commits its receipt. Request keys are idempotent.
The host can launch only after a fresh `BeginLaunch` receipt. A repeated receipt
requires reconciliation and never authorizes another process start.

Lease expiry rejects stale results while retaining capacity and spend.
Host observations resolve launching or unknown attempts to a known session or a
confirmed exit. Only exit releases reservations. Evidence submission, confirmed
exit and explicit trusted-host acceptance are separate steps. Cancellation
remains pending until every launched attempt has a confirmed exit.

The library trusts its host to verify authority, process identity and evidence.
The run snapshot returned to a caller is a read model, not a writable authority.
Its journal is local control state; it is not replicated claim authority.
See [ADR 0013](adr/0013-local-swarm-controller.md) and the
[API contract](CONTRACTS.md#axel-swarm-local-run-foundation).

Replay is deliberately bounded for the small-run pilot. At the implementation
ceilings, 4353 entries of at most 16 KiB plus framing occupy about 69 MiB on disk
before SQLite overhead; decoding also holds strings and task state in memory.
Each command performs linear replay and one commit. For a six-start pilot,
commit latency is expected to dominate CPU. No network or model work occurs.
Measure before adding snapshots or batching, which complicate recovery.

### Launch a research swarm

Run `axel swarm start "Investigate this module" --agents scout,critic --budget-usd 5`.
Use names from `axel agent ls`. Each profile needs a local ACP adapter. The first
agent also writes the final synthesis. Two through four agents are supported;
`--workers 2` and `--minutes 30` bound concurrency and elapsed time. Each worker
gets one turn in Plan mode. This is research mode, not verified code promotion.

Start creates an ordinary thread and a detached local controller. In Rex it
opens a floating swarm panel automatically. Elsewhere it watches in the current
terminal. The panel shows queued, working, report-ready, failed and unknown
attempts, plus progress and accounted spend. `q` detaches, `c` cancels and `t`
opens the thread in Rex. `axel swarm watch RUN` reopens the panel. The final
synthesis and full worker transcripts live in the thread. The synthesis receives
bounded report excerpts with session and turn references, not entire transcripts.

The controller holds an OS file lock, commits launch intent, prepares a managed
session and owns the host child directly. The host exits after one turn and
reaps its adapter before successful exit. It also has an independent timeout,
so loss of the controller does not remove the worker deadline. A restarted
controller treats previously launched workers as unknown until their host's
atomic completion receipt proves adapter cleanup. It can then recover their
reports without starting them again. Unlaunched reservations may still start;
ambiguous launches never do. Cancellation retains unknown reservations.

Each turn reserves an equal share of the owner-supplied estimate. Reported cost
estimates replace reservations after confirmed exit; missing cost retains the
whole reservation as an estimate. The panel labels this explicitly. Provider
native children and escaped processes are outside this pilot's control. Plan
mode and disabled Axel MCP servers narrow permissions but are not an OS sandbox.
The controller accepts a successful nonempty research report as synthesis input,
not as proof of correctness or permission to merge code.

No recursive delegation or arbitrary DAG authoring is exposed by this mode yet.
The admission library retains those primitives for the later workflows in
RFD 0010. No model call is made by the test suite.


For this five-turn pilot, model round trips dominate expected latency. The
controller polls at 250 ms, the view at one second. Each journal operation
replays at most 128 ordinary commands for this mode, each bounded by 16 KiB;
five reports retain at most 20 KiB of evidence. Existing host transcript storage
has its own limits and is not included in that estimate. We make no throughput
claim without a provider benchmark. Signed-event appends take the SQLite writer
lock before reading, avoiding stale WAL snapshot upgrades between parallel hosts.
See [ADR 0015](adr/0015-research-swarm-mode.md).

The thread composer also launches research runs with
`/swarm astra,sol $5 your research brief`. The allowance is required.
The command uses the thread's workspace and opens the live swarm panel in Rex.
It is handled locally before agent dispatch. Invalid commands keep their draft
and show an error. The empty composer advertises the command syntax.

An agent can also run `axel swarm start` when the owner asks in plain language.
We admit the request under that agent's existing summon policy and persist its
identity in the plan. Each worker remains a child of the requesting session,
including after a controller restart. A swarm worker cannot start another swarm.
This replaces the blanket owner-only start restriction; cancel and resume still
require the owner.

Codex user-input requests pass through the same pending-question path as Claude
questions. The host marks the session blocked, emits OSC 7501 with
`kind=question`, and the composer opens the Rex prompt or its pane fallback.
Selecting an answer sends its label back under Codex's original question ID.
Choosing to answer in chat leaves an empty answer list, never an invented choice.

### Rex Activity reporting

The visible thread pane reports a root record titled with the thread and one
child per agent. It preserves the selected live session's status message and
measured progress. A pending question or current tool summary supplies more
specific detail. The root highlights the most urgent agent's message without
combining unrelated percentages. Detail changes replace records without ringing
again. Existing OSC encoding bounds text and removes terminal control characters.

The swarm panel reports `task/N` children with worker names and a synthesis row.
Its percentage counts accepted tasks out of admitted tasks, including synthesis.
Unknown outcomes and unaccepted exited workers report errors, never completion.
Detaching clears the panel's records. Updates use the existing refresh interval
and write only when the serialized activity changes, at most six records per
pilot run. This adds no network calls or model requests to the refresh path.

### Opening the working directory

Ctrl+P in the thread composer or conversation opens its current directory in
Finder on macOS, Explorer on Windows, or the default file manager through
`xdg-open` on Linux. We resolve the thread's worktree on each press, falling back
to its project directory and then the pane directory. The file manager runs on
the host running Axel; a remote host does not open a directory on another client.
