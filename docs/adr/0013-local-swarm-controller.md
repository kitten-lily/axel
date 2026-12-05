# ADR 0013: Keep swarm admission under one local controller

Status: accepted (2026-11-30)

## Context

[RFD 0010](../rfd/0010-bounded-swarms.md) needs bounded spawning and task
ownership over existing Axel sessions. Signed events replicate by union.
Two disconnected devices cannot make an exclusive task claim by independently
updating their local projections. Process creation can succeed before its
reply is recorded, so retrying a launch blindly can duplicate workers.

The [source research](../RESEARCH.md#swarm-primitives-2026-11-30) separates native
child visibility from task coordination and recovery.

## Decision

We implement the [swarm foundation](../DESIGN.md#local-swarm-admission-and-replay)
as a bounded deterministic reducer behind a local SQLite journal in
`axel-swarm`. One controller environment owns admission. An immediate
transaction serializes claims and resource reservations. A committed launch
intent precedes process creation. A duplicate command returns its original
receipt and cannot authorize another launch.

Attempts carry monotonically increasing generation IDs. Expiry fences stale
results but never proves process termination. Unknown outcomes retain resources
until the trusted host confirms exit. Journal format versions fail closed.

## Consequences

Topology remains in prompts and skills. We reuse profiles, sessions and messages
when host integration lands. Local control state is separate from the signed
history of user-visible activity. This foundation does not provide cross-device
claim consensus, a scheduler daemon, native-provider child control or verified
code integration. Those need explicit host contracts and further decisions.

Bounded replay favors simple recovery over maximum throughput. We can add
checkpoints after measuring the small-run pilot.
