# ADR 0018: Run a harness on another provider's account through its session proxy

Status: accepted (2026-12-06).

## Context

The owner holds a Nous Portal account and wants agents to spend it: Antigravity
first, Claude Code and Codex too. Nous serves Anthropic's, OpenAI's and Google's
models behind one key, under OpenRouter-style names (`anthropic/claude-opus-5.5`,
`openai/gpt-5.5`, `google/gemini-4-carbon`), on three APIs:
`/v1/messages` (Anthropic's), `/v1/responses` and `/v1/chat/completions`
(OpenAI's). Measured on 2026-12-06 with the owner's key:

- Claude Code and Codex already reach a custom endpoint (ADR 0017), but send
  their own model names, which Nous refuses (`claude-haiku-5-5` is a 404).
- Codex sends its MCP and built-in tools as `namespace` tools and routes a
  call by the `namespace` field beside its bare `name`; it has no option to
  send flat tools. Nous's Responses API accepts only flat `function` tools.
- Antigravity (`agy` 1.5.25) reaches a custom endpoint only in the Gemini API:
  `modelProvider: "gemini"` in its `settings.json`, `GEMINI_API_KEY`, and
  `GOOGLE_GEMINI_BASE_URL`. Nous has no Gemini API.
- Nous's edge refuses a request without a `User-Agent` (403, an HTML page).
- An organization can forbid models by policy: this one allows Gemini 4 Carbon
  and Neon, not the flash-lite model `agy` calls for titles.

A first cut was a separate loopback gateway (`axel antigravity-acp`, a crate of
its own on `ureq`). It duplicated the inspector proxy's listener, limits and
TLS with weaker checks, so it was folded into that proxy before landing.

## Decision

A harness's provider is chosen per machine (`axel provider use <harness>
native|nous`, the local-only `harness_providers` table): its own, or Nous. On
Nous the session's proxy (ADR 0017) always runs, whether or not the thread is
inspected (rows are written only if it is), and:

- **Holds the key, not the harness.** The key comes from the keychain item
  `axel`/`nous` (`axel provider key nous`), or `AXEL_NOUS_API_KEY` where there
  is no keychain; the host reads it, then removes the variable from its own
  environment before starting anything. The proxy sends only an allowlist of
  headers (`content-type`, `accept`, `anthropic-version`, `anthropic-beta`)
  plus `Authorization: Bearer <key>` and its own `User-Agent`: the harness's
  own credentials, cookies and account headers never leave the machine.
- **Renames the model** in the body: `claude-opus-5-5[1m]` to
  `anthropic/claude-opus-5.5`, `gpt-5.5` to `openai/gpt-5.5`. A body it can't
  read (compressed, not JSON, no model) is refused before Nous could bill it.
- **Flattens Codex's namespaces.** Each namespaced tool, and each namespaced
  call in the history, goes up as one function named `<namespace>__<name>`
  (or, past 64 bytes, a readable prefix and a stable hash). The map is
  rebuilt from each request; on the way back each event line naming a
  flattened call gets its `namespace` and bare `name` back as the line
  completes, so the stream still streams.
- **Translates Antigravity's Gemini calls** on a third side,
  `/<secret>/gemini/v1beta/models/<model>:(stream)generateContent`, routed only
  on Nous and only for a plain model name. Each becomes one chat completions
  call. A streaming call streams: text and reasoning go out as they arrive,
  while tool calls (whose arguments arrive in pieces) are held, bounded, and
  go out whole in the last chunk with the finish reason and usage. The
  provider's `reasoning_details` ride in the Gemini parts' `thoughtSignature`,
  which `agy` returns verbatim, so reasoning carries across tool calls with
  no state in the proxy. A model refused by policy is retried
  once with `google/gemini-4-neon` (`AXEL_GEMINI_FALLBACK_MODEL`; empty for none).
- **Points Antigravity at it** with `GOOGLE_GEMINI_BASE_URL`, a placeholder
  `GEMINI_API_KEY`, and `agy acp --gemini-dir ~/.axel/antigravity`, whose
  settings name the provider. The user's own `~/.gemini` stays on their Google
  sign-in, and `agy --print /usage` (Google's quota) is not read on Nous.

Fails closed: a harness set to Nous whose key is missing or unreadable, or
whose proxy can't start, does not start. Running direct would bill another
account.

## Consequences

One proxy, one security model (ADR 0017's eight points) for inspection and
providers; sessions on Nous show in the token inspector like any other.
Verified end to end through `axel thread new … --runtime managed` on
2026-12-06 and 07: Claude Code (`anthropic/claude-haiku-5.5`), Antigravity
(`google/gemini-4-carbon`, streaming, first chunk 19 s into a 116 s answer,
and the Neon fallback taken once) and Codex (`openai/gpt-5.4-mini`, calling
the namespaced `axel/list_agents`) all recorded with provider `nous`; the
running `agy` process's environment held the proxy URL and placeholder only.

Costs and gaps:

- A Gemini tool call reaches the harness only once its arguments are whole.
- A Codex event line longer than 8 MiB passes through unrenamed (its call
  then names an unknown tool) rather than be held without bound.
- Gemini requests get no context breakdown in the inspector, only the model
  and usage.
- Pane sessions (a harness's own CLI in a Rex pane) have no host, so no proxy:
  they run on the harness's own provider.
- On macOS, a keychain item another program created prompts before Axel can
  read it; `axel provider key nous` creates it from Axel.

## References

- ADR 0017: the session proxy and its security.
- `crates/proxy/src/{nous,gemini,gemini_call}.rs`, `crates/store/src/providers.rs`,
  `crates/axel/src/cmd/{provider,inspector}.rs`.
