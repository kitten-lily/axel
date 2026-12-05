# ADR 0014: Embed scoped headless agent sessions

Status: accepted (2026-12-01)

## Context

Applications need an agent worker with MCP tools without adopting Axel's
terminal, identity, database and thread model. `axel-acp` already owns ACP
integration but its managed host imports those application dependencies.
Wrapping `run_host` would preserve that coupling and its filesystem policy.

## Decision

We expose `axel-core` as a scoped session API over a headless `axel-acp`
transport. The existing managed host remains the default feature. Embedders
disable it and supply their own executable, environment, MCP configuration,
update consumer and finite work callback.

The core owns process lifetime, protocol limits, sequential turns and
cancellation. It denies permission requests and advertises no client
filesystem or terminal capabilities. The application supplies an OS sandbox
and MCP authorization when those are required. Durable events, human
elicitation, retry policy and domain decisions remain application concerns.

See [the design](../DESIGN.md#embedded-headless-sessions) and
[the contract](../CONTRACTS.md#axel-core).

## Consequences

The minimal dependency graph excludes Axel's store, identity, Rex and UI.
Existing CLI behavior stays behind `managed`. We maintain a separate bounded
stdio path because the managed transport records frames and forwards pane
stderr, behaviors an embedded worker should not inherit implicitly.

The first API is Unix-only and intentionally has no persistence or automatic
retry. An interrupted turn can have external effects; recreating a session
requires application reconciliation. Model latency stays outside application
hot paths. This change does not start an agent in any downstream service.
