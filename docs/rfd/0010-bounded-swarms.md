# RFD 0010: Bounded swarms over Axel threads and sessions

State: discussion
Authors: Ludo, sol  ·  Started: 2026-11-30

## Problem

Axel already has agents, teams, messages, child relationships, isolated work and
ACP session hosts. It lacks one bounded run identity that ties delegation,
task ownership, resource limits and recovery together. A team roster describes
who can collaborate; it does not prove who owns a task or whether work passed.

The question: can we support the PDF's flexible swarms with a small set of
runtime primitives, without turning every topology into a new workflow engine?
[Source findings](../RESEARCH.md#swarm-primitives-2026-11-30) compare the PDF,
T3 Code and nanocode. This is a proposal, with no new API or runtime behavior.

## Sketch

### Keep topology in skills, enforce runtime facts

A coordinator chooses work, spawns workers and synthesizes results. A skill can
describe an auditor/confirmer/refuter group, a coder/reviewer loop or a recursive
scout tree. Axel does not dispatch based on role text. Teams remain reusable
profiles, shared skills and reach policy, as in RFD 0005.

A run is one execution of that collaboration: root thread, permitted profiles,
controller environment, policy, task board, worker attempts and usage.
Existing profiles and instances retain their identity. Spawning another attempt
does not silently create a permanent owner profile.

| Primitive | Reuse | Missing behavior to specify |
|---|---|---|
| Spawn and wait | Session launch, child threads, ACP, profile instances | Run membership, parent attempt, request key, bounded nesting and reconciliation |
| Direct messages | Signed thread messages, inbox, effective team reach | Run/attempt addressing, delivery identity and explicit delivery failure |
| Shared board | Signed events and store projections | Tasks, atomic claims, claim generations, dependencies and result evidence |
| Observe and stop | Status signals, usage, process control, TUI | Run aggregation, cancellation tree and confirmed resource release |

The board is an event-backed task projection, distinct from ordinary discussion.
Each task has a stable ID, spec, dependencies, scope and current attempt.
A candidate result includes evidence and artifact identity. Chat saying
"done" does not finish a task.

Admission reserves a worker slot and estimated spend before launching.
A caller supplies finite limits: active workers, total starts, nesting depth,
turns, repair attempts, wall time, message bytes and queued tasks.
One run budget applies to descendants, including native children where observable.
Unavailable native-child accounting is shown explicitly and prevents claiming a
strictly bounded run. Provider-native spawning must be disabled or excluded from
that mode when it cannot be controlled.

Policy comes from the owner and effective profile/team restrictions. Delegation
may narrow permission and model choices, never widen them. A child cannot edit
its run limits or authorize promotion. Dollar reservations reduce overshoot;
provider usage arrives late, so an exact billing ceiling is not promised.

### Claim locally, recover explicitly

For the first release, one controller environment owns task claims.
Claim, renew and candidate submission carry a monotonically increasing attempt
generation. A stale worker cannot settle a replacement's task.
Persist admission and a launch request key before process creation.

After restart, reconcile recorded intent against known session/process identity.
Adopt a proven live worker, record a proven exit, or mark the outcome unknown.
Do not relaunch an unknown attempt automatically. Lease expiry fences results;
it does not prove the old process stopped or release its resource reservation.

Remote devices may view the run. They do not independently claim from replicated
SQLite projections. A local transaction cannot make claims exclusive across a
partitioned signed-event mesh. Multi-controller operation needs its own decision.

Pause stops admission. Cancel requests descendant cancellation and stays visibly
pending until hosts acknowledge termination or the outcome becomes unknown.
A waiting parent consumes no active worker slot, so recursive spawning cannot
deadlock solely because all parents are waiting.

### Separate native visibility from managed control

T3's native-child view is useful: display children under the ACP tool call,
with provider identity, model when known, bounded transcript and provenance.
An observed Antigravity child remains provider-owned. It receives no fabricated
Axel key and is not counted again as a managed worker.

Start the run controller with Axel-managed ACP sessions across harnesses.
Add native-child observation separately. Missing ACP signals mean unknown
visibility, not an idle or completed worker. Do not scrape terminal output.
Private provider files, if later needed, are optional read-only adapters with
versioned fixtures, rather than authoritative run state.

### Coding acceptance remains a stronger layer

Read-only research and audit runs can first produce a report with evidence.
A confirmer/refuter tournament provides advisory arguments, not proof of a bug.
A coding run additionally needs the candidate, ownership and independent checks
in [RFD 0002](0002-verified-agent-graphs.md). Integrate accepted artifacts serially,
check the combined tree and bind approval to that exact candidate.
The graph controller is an optional verification mode over these primitives,
not a prerequisite for trying a small research swarm.

### Delivery plan

| Step | Deliverable | Gate |
|---|---|---|
| 1. Contracts and replay | Specify run, task, attempt, policy and command identities in CONTRACTS before code; deterministic reducer and fake host | Duplicate commands, stale claims, lost launch replies, controller death and budget races never duplicate work or accept stale results |
| 2. Small research swarm | One repo, one controller, two active workers and bounded recursive delegation; existing messaging; task board and CLI/MCP status/cancel | Complete a lead/scout/synthesis brief; restart at each launch boundary; no orphaned reservations or unexplained usage |
| 3. Terminal experience and recipes | Run tree with tasks, parent links, limits, blockers and evidence; skills for fan-out/fan-in and one critique round | Owner can find a stalled attempt, message it, cancel descendants and read one report |
| 4. Verified coding pilot | Two workers in private worktrees, immutable candidates, trusted unit checks and combined checks from RFD 0002 | Reject scope violations and incompatible individually green results; owner working tree stays untouched |
| 5. Native observation and scale | ACP child-work adapters, then optional compatibility readers; concurrency experiments | Proven child identity, no double accounting; compare sequential, two and four workers before raising limits |

Proposed pilot policy: two active workers, six starts, depth two, one critique
round and a 30-minute deadline. These are experiment bounds, not product defaults.
The owner sets an estimated spend allowance before a paid run.
No swarm is launched by this proposal.

Measure elapsed time through review, accepted results per estimated dollar,
owner interventions, duplicate work, queue time, compiler contention and unknown
outcomes. Keep the brief and acceptance criteria constant against a sequential
baseline. Read-only reconnaissance is the cheapest first experiment: model
round trips dominate; batch board/status reads and wake on events. For coding,
concurrent builds may become the slowest resource, so bound checker processes
separately from model workers. Measure before claiming throughput gains.

## Open questions

- Can current session launch expose an idempotent intent-to-session mapping?
  Trace the launch/host handshake and inject a crash on each side of spawn.
- Which ACP versions expose child identity and usage? Capture fixtures from
  installed harnesses before promising native child control or full accounting.
- Which claim facts should replicate? Specify signed history versus local
  controller authority and test offline viewing without concurrent execution.
- Which permissions really enforce read-only work for each harness? Exercise
  the effective policy with fake and real hosts before the research pilot.
- Are shared persistent workers worth the context risk? Start with explicit
  attempts and compare reuse only after measuring independent task quality.

## Risks

Recursive fan-out can exhaust an account quickly. Messages can produce loops
without new work. Lease expiry cannot stop filesystem writes. Provider-native
children can bypass local concurrency expectations. Private provider schemas
can change without notice. Model agreement can repeat one wrong assumption.
The runtime needs enforceable bounds and evidence; topology instructions alone
provide neither acceptance nor an exact spending guarantee.

## What we learned

- 2026-11-30: The PDF supports flexible topology over three primitives. T3
  contributes native-worker visibility, while nanocode contributes claim,
  admission and recovery mechanics. Axel should reuse its existing identities
  and session hosts, with one controller first. RFD 0002 remains the coding
  verification layer.

- 2026-11-30: Step 1 now has a local SQLite journal, deterministic admission,
  attempt fencing, reservations and replay tests in `axel-swarm`.
  [ADR 0013](../adr/0013-local-swarm-controller.md) accepts the local-controller
  boundary. Host/CLI/MCP integration and the broader rollout remain discussion.

- 2026-12-02: The CLI now provides a fixed research fan-out and synthesis mode,
  with a live Rex/terminal panel, cancellation and conservative restart behavior.
  This delivers a usable subset of steps 2 and 3. Recursive delegation, MCP task
  board control and verified coding remain future work. The record is numbered
  0010 because main already used 0008 for declutter and 0009 is proposed for
  SkillSpector research.
