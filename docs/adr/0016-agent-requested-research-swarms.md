# ADR 0016: Admit agent-requested research swarms through summon policy

Status: accepted (2026-12-03)

## Context

An owner asking in the composer for a swarm reaches an ordinary agent.
The blanket owner-only CLI guard then refuses the request, despite the
explicit task and spend allowance. Removing caller identity would bypass
existing reach, ancestry and runtime-mode restrictions.

## Decision

We allow a regular agent with a matching known session to start a run.
We check every selected worker against summon policy before admission.
We persist the caller in the local plan and restore it in the supervisor,
including after restart. Swarm-thread sessions cannot launch nested runs.
Cancel and resume remain owner-only.

## Consequences

Plain-language requests can launch a swarm without changing agent permissions.
Existing reach, cycle, depth and spend restrictions can still refuse a launch.
Old plans without caller metadata remain owner-launched. This extends the
[research launch flow](../DESIGN.md#launch-a-research-swarm) from ADR 0015.
