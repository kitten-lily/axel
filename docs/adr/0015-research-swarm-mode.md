# ADR 0015: Ship research swarms as finite managed turns with a live panel

Status: accepted (2026-12-02)

## Context

The owner wants a usable swarm mode with visual feedback when it launches.
The admission journal exists, but has no launcher or view. Existing managed
hosts already select profiles, apply narrowed permissions and record transcripts.
A separate headless path would duplicate those integrations.

## Decision

We run a bounded research fan-out followed by synthesis over managed ACP hosts.
Each host performs one turn with its own deadline, then confirms adapter cleanup.
The controller persists intent before launch and uses an OS lock for exclusivity.
A host publishes an atomic completion receipt after cleanup. Recovery accepts
that proof but never retries an ambiguous launch. The owner chooses the agents
and estimated spend allowance. We narrow sessions to Plan mode and omit Axel MCP.

Start opens a dedicated Rex terminal panel, or watches in the current terminal.
The ordinary thread retains worker transcripts and the final synthesis. The
[design](../DESIGN.md#launch-a-research-swarm) describes commands and lifecycle.

## Consequences

This gives the owner an immediately usable research mode without claiming full
[RFD 0010](../rfd/0010-bounded-swarms.md) completion. Recursive delegation, task-board
MCP access and verified coding promotion remain separate work. Provider-native
children are not independently controlled. Plan mode is not an OS sandbox.
Missing cost is charged conservatively as an estimate, not presented as billing.
Unknown process outcomes retain their reservations and can require owner action.
