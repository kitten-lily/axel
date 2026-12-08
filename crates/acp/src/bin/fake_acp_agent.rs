//! A tiny ACP agent for tests: NDJSON JSON-RPC over stdio, no SDK.
//!
//! Per prompt it streams two message chunks, one `tool_call`, asks for
//! permission, sends a `tool_call_update`, and ends the turn.  Special prompts:
//! `readfile:<path>` asks the client to `fs/read_text_file` and echoes the
//! content; `writefile:<path>:<text>` asks the client to write; `sleep` waits
//! until `session/cancel` and returns `cancelled`; `thought` also streams a
//! thought chunk.  Set `FAKE_AGENT_PERMISSION=0` to skip the permission request.
//! `FAKE_AGENT_LOAD` makes it take `session/load`; `FAKE_AGENT_EFFORT` makes it
//! advertise a reasoning-effort selector in its `configOptions`.
//! `FAKE_AGENT_MODES` advertises a set of permission modes.
//!
//! Run as `--print /usage` it is Antigravity's quota report instead (linked
//! as `agy`): it appends its working directory and how many entries it held
//! to `FAKE_AGY_LOG`, prints `FAKE_AGY_USAGE` (by default what the real `agy`
//! printed on 2026-11-12), and exits with `FAKE_AGY_EXIT` (0).

use std::io::{BufRead, Write};

use serde_json::{Value, json};

/// What `agy --print /usage` printed on 2026-11-12.
const AGY_USAGE: &str = "Gemini Models\tWeekly Limit Remaining\t0%\t2026-11-14T01:10:28Z\n\
    Gemini Models\tFive Hour Limit Remaining\tdisabled\t\n\
    Claude and GPT models\tWeekly Limit Remaining\t99%\t2026-11-20T03:10:01Z\n\
    Claude and GPT models\tFive Hour Limit Remaining\t99%\t2026-11-13T08:10:01Z\n";

fn agy_usage() -> ! {
    if let Some(log) = std::env::var_os("FAKE_AGY_LOG") {
        let cwd = std::env::current_dir().unwrap_or_default();
        let entries = std::fs::read_dir(&cwd).map_or(0, |d| d.count());
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log).expect("FAKE_AGY_LOG");
        writeln!(f, "{}\t{entries}", cwd.display()).expect("FAKE_AGY_LOG");
    }
    print!("{}", std::env::var("FAKE_AGY_USAGE").unwrap_or_else(|_| AGY_USAGE.to_string()));
    let _ = std::io::stdout().flush();
    std::process::exit(std::env::var("FAKE_AGY_EXIT").ok().and_then(|c| c.parse().ok()).unwrap_or(0));
}

fn main() {
    if std::env::args().skip(1).eq(["--print", "/usage"]) {
        agy_usage();
    }
    let mut prompts = 0u32;
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => respond(
                id,
                json!({
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": std::env::var_os("FAKE_AGENT_LOAD").is_some(), "promptCapabilities": { "image": true, "embeddedContext": false } },
                    "agentInfo": { "name": "fake-acp-agent", "version": "0.0.1" }
                }),
            ),
            "session/new" | "session/load" => {
                let mut result = json!({ "sessionId": "fake-session-1" });
                let modes = match std::env::var("FAKE_AGENT_MODES").as_deref() {
                    Ok("snake") => &["default", "accept_edits", "dont_ask"][..],
                    Ok("claude-root") => &["default", "acceptEdits", "plan", "dontAsk"],
                    Ok("collision") => &["default", "accept_edits", "acceptEdits"],
                    _ => &[],
                };
                if !modes.is_empty() {
                    let available: Vec<_> = modes.iter().map(|mode| json!({ "id": mode, "name": mode })).collect();
                    result["modes"] = json!({ "currentModeId": "default", "availableModes": available });
                }
                let available = json!([{ "modelId": "provider/flash", "name": "Flash" }, { "modelId": "provider/slow", "name": "Slow" }]);
                match std::env::var("FAKE_AGENT_MODELS").as_deref() {
                    Ok("config") => {
                        result["configOptions"] = json!([{
                            "id": "model-picker", "name": "Model", "category": "model", "type": "select",
                            "currentValue": "provider/slow", "options": [{ "group": "provider", "name": "Provider", "options": [
                                { "value": "provider/flash", "name": "Flash" }, { "value": "provider/slow", "name": "Slow" }
                            ] }]
                        }]);
                        // The standard selector must win over this legacy state.
                        result["models"] = json!({ "currentModelId": "legacy", "availableModels": available });
                    }
                    Ok("legacy") => result["models"] = json!({ "currentModelId": "provider/slow", "availableModels": available }),
                    _ => {}
                }
                // An effort selector: by category, or only by what it is called.
                let levels = json!([{ "value": "low", "name": "Low" }, { "value": "medium", "name": "Medium" }, { "value": "high", "name": "High" }]);
                let effort = match std::env::var("FAKE_AGENT_EFFORT").as_deref() {
                    Ok("category" | "refuse") => Some(json!({
                        "id": "thinking-budget", "name": "Depth", "category": "thought_level", "type": "select", "currentValue": "medium", "options": levels
                    })),
                    // A selector that does not say what it is set to.
                    Ok("no-current") => Some(json!({ "id": "thinking-budget", "name": "Depth", "category": "thought_level", "type": "select", "options": levels })),
                    Ok("named") => Some(json!({
                        "id": "depth", "name": "Reasoning effort", "type": "select", "currentValue": "medium",
                        "options": [{ "group": "levels", "name": "Levels", "options": levels }]
                    })),
                    // Groups inside groups, which ACP does not have: `high` is forty groups down.
                    Ok("nested") => {
                        let mut deeper = json!({ "value": "high", "name": "High" });
                        for _ in 0..40 {
                            deeper = json!({ "group": "deeper", "name": "Deeper", "options": [deeper] });
                        }
                        Some(json!({
                            "id": "thinking-budget", "name": "Depth", "category": "thought_level", "type": "select", "currentValue": "medium",
                            "options": [{ "group": "levels", "name": "Levels", "options": [{ "value": "low", "name": "Low" }, { "value": "medium", "name": "Medium" }, deeper] }]
                        }))
                    }
                    // Codex-like: named only, listed after a summary selector that also says "reasoning".
                    Ok("after-summary") => Some(json!({
                        "id": "reasoning_effort", "name": "Reasoning Effort", "type": "select", "currentValue": "medium", "options": levels
                    })),
                    _ => None,
                };
                if let Some(effort) = effort {
                    let mut options = result["configOptions"].as_array().cloned().unwrap_or_default();
                    // A boolean and an unrelated selector the host must pass over.
                    options.push(json!({ "id": "thinking", "name": "Show thinking", "type": "boolean", "currentValue": true }));
                    options.push(json!({ "id": "sandbox", "name": "Sandbox", "type": "select", "currentValue": "on", "options": [{ "value": "on", "name": "On" }] }));
                    if std::env::var("FAKE_AGENT_EFFORT").as_deref() == Ok("after-summary") {
                        options.push(json!({
                            "id": "reasoning_summary", "name": "Reasoning Summary", "type": "select", "currentValue": "auto",
                            "options": [{ "value": "auto", "name": "Auto" }, { "value": "concise", "name": "Concise" }, { "value": "detailed", "name": "Detailed" }, { "value": "none", "name": "None" }]
                        }));
                    }
                    options.push(effort);
                    result["configOptions"] = json!(options);
                }
                respond(id, result);
            }
            "session/set_config_option" if params["configId"] != "model-picker" && std::env::var("FAKE_AGENT_EFFORT").is_ok() => {
                if std::env::var("FAKE_AGENT_EFFORT").as_deref() == Ok("refuse") {
                    send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32602, "message": "effort is locked" } }));
                } else {
                    respond(id, json!({ "configOptions": [] }));
                }
            }
            "session/set_config_option" if std::env::var("FAKE_AGENT_MODELS").as_deref() == Ok("config") => {
                assert_eq!(params["configId"], "model-picker");
                assert_eq!(params["value"], "provider/flash");
                respond(id, json!({ "configOptions": [] }));
            }
            "session/set_mode" => respond(id, json!({})),
            "session/set_model" if std::env::var("FAKE_AGENT_MODELS").as_deref() == Ok("legacy") => {
                assert_eq!(params["modelId"], "provider/flash");
                respond(id, json!({}));
            }
            "session/prompt" => {
                prompts += 1;
                prompt(&mut lines, id, &params, &format!("call-{prompts}"));
            }
            "session/cancel" => {}
            _ => {
                if id.is_some() {
                    send(
                        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } }),
                    );
                }
            }
        }
    }
}

fn prompt(
    lines: &mut impl Iterator<Item = std::io::Result<String>>,
    id: Option<Value>,
    params: &Value,
    call_id: &str,
) {
    let sid = params
        .get("sessionId")
        .cloned()
        .unwrap_or(json!("fake-session-1"));
    let text = params
        .pointer("/prompt/0/text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let update = |u: Value| {
        send(
            json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": sid, "update": u } }),
        )
    };

    if let Some(amount) = text.strip_prefix("spend-standard:").and_then(|n| n.parse::<f64>().ok()) {
        for cost in [amount, amount, (amount - 0.01).max(0.0)] {
            update(json!({ "sessionUpdate": "usage_update", "used": 4763, "size": 1000000, "cost": { "amount": cost, "currency": "USD" } }));
        }
        update(json!({ "sessionUpdate": "usage_update", "used": 4763, "size": 1000000, "cost": { "amount": 99.0, "currency": "EUR" } }));
        respond(id, json!({ "stopReason": "end_turn" }));
        return;
    }
    // A turn that ends while work it started goes on: a sub-agent's tool
    // call and its report arrive after the response, as Claude Code's do.
    if text == "background" {
        update(json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Started a sub-agent." } }));
        respond(id, json!({ "stopReason": "end_turn" }));
        std::thread::sleep(std::time::Duration::from_millis(300));
        update(json!({ "sessionUpdate": "tool_call", "toolCallId": "toolu_bg", "title": "Search the logs", "kind": "search", "status": "in_progress" }));
        std::thread::sleep(std::time::Duration::from_millis(900));
        update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "toolu_bg", "status": "completed" }));
        // Streamed a few words at a time, as agents do.
        for words in ["The logs ", "show two ", "stuck channels.\nDetails follow."] {
            update(json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": words } }));
        }
        return;
    }
    // A provider refusing the turn, as Codex relays a workspace's spend cap.
    if text == "spend-cap" {
        send(json!({ "jsonrpc": "2.0", "id": id, "error": {
            "code": -32603,
            "message": "Internal error: You hit your spend cap set by the owner of your workspace.",
            "data": { "details": "You hit your spend cap set by the owner of your workspace." },
        } }));
        return;
    }
    if text == "spend-mixed" {
        let usage = json!({ "usage": { "inputTokens": 10, "outputTokens": 50 }, "_meta": { "axel": { "costUsd": 0.5 } } });
        send(json!({ "jsonrpc": "2.0", "method": "_axel/usage", "params": usage }));
        update(json!({ "sessionUpdate": "usage_update", "used": 4763, "size": 1000000, "cost": { "amount": 0.5, "currency": "USD" } }));
        // Even an adapter reporting the same cost through all three channels
        // must only charge it once.
        send(json!({ "jsonrpc": "2.0", "method": "_axel/usage", "params": { "usage": {}, "_meta": { "axel": { "costUsd": 0.5 } } } }));
        let mut reply = usage;
        reply["stopReason"] = json!("end_turn");
        reply["usage"] = json!({});
        respond(id, reply);
        return;
    }

    if let Some(path) = text.strip_prefix("readfile:") {
        let resp = request(
            lines,
            50,
            "fs/read_text_file",
            json!({ "sessionId": sid, "path": path }),
        );
        let content = resp
            .as_ref()
            .and_then(|r| r.pointer("/result/content"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("error: {}", resp.map(|r| r.to_string()).unwrap_or_default())
            });
        update(
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": format!("file says: {content}") } }),
        );
        respond(id, json!({ "stopReason": "end_turn" }));
        return;
    }
    if let Some(rest) = text.strip_prefix("writefile:") {
        let (path, body) = rest.split_once(':').unwrap_or((rest, ""));
        let resp = request(
            lines,
            51,
            "fs/write_text_file",
            json!({ "sessionId": sid, "path": path, "content": body }),
        );
        let ok = resp.as_ref().is_some_and(|r| r.get("error").is_none());
        update(
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": if ok { "written" } else { "write denied" } } }),
        );
        respond(id, json!({ "stopReason": "end_turn" }));
        return;
    }
    // A turn that spends: context fill, then the usage in the reply. `spend`
    // marks it as Axel's adapters do; `spend-unmarked` doesn't.
    if text == "spend" || text == "spend-unmarked" {
        update(json!({ "sessionUpdate": "usage_update", "used": 1234, "size": 200000 }));
        send(json!({ "jsonrpc": "2.0", "method": "_axel/limits", "params": { "windows": [{ "window": "five_hour", "usedPercent": 30.0, "resetsAt": 1000 }] } }));
        let mut reply = json!({ "stopReason": "end_turn",
            "usage": { "totalTokens": 160, "inputTokens": 10, "outputTokens": 50, "cachedReadTokens": 100, "cachedWriteTokens": 0, "thoughtTokens": 5 } });
        if text == "spend" {
            reply["_meta"] = json!({ "axel": { "costUsd": 0.5, "model": "fake-model" } });
        }
        respond(id, reply);
        return;
    }
    // Wait for session/cancel, then report spend and limits as the turn
    // ends: work a turn does after something else changed meanwhile.
    if text == "sleep-then-spend" {
        for l in lines.by_ref() {
            let Ok(l) = l else { break };
            if let Ok(v) = serde_json::from_str::<Value>(&l)
                && v.get("method").and_then(Value::as_str) == Some("session/cancel")
            {
                break;
            }
        }
        send(json!({ "jsonrpc": "2.0", "method": "_axel/limits", "params": { "windows": [{ "window": "five_hour", "usedPercent": 30.0, "resetsAt": 1000 }] } }));
        send(json!({ "jsonrpc": "2.0", "method": "_axel/usage", "params": { "usage": { "inputTokens": 10, "outputTokens": 50 }, "_meta": { "axel": { "costUsd": 0.5 } } } }));
        respond(id, json!({ "stopReason": "cancelled" }));
        return;
    }
    if text == "sleep" {
        // Wait for session/cancel.
        for l in lines.by_ref() {
            let Ok(l) = l else { break };
            if let Ok(v) = serde_json::from_str::<Value>(&l)
                && v.get("method").and_then(Value::as_str) == Some("session/cancel")
            {
                break;
            }
        }
        respond(id, json!({ "stopReason": "cancelled" }));
        return;
    }

    if text == "ask" || text == "ask-many" {
        // A question for the owner, as the Claude adapter asks AskUserQuestion.
        let resp = request(
            lines,
            60,
            "session/request_permission",
            json!({
                "sessionId": sid,
                "toolCall": { "toolCallId": "toolu_q#0", "title": "Database: Which one?", "kind": "think", "rawInput":{"multiSelect":text=="ask-many","minSelections":1,"maxSelections":2} },
                "options": [
                    { "optionId": "answer:0", "name": "Postgres", "kind": "allow_once" },
                    { "optionId": "answer:1", "name": "SQLite", "kind": "allow_once" },
                    { "optionId": "answer:none", "name": "None of these", "kind": "reject_once" }
                ]
            }),
        );
        let picked = resp.as_ref().and_then(|r| r.pointer("/result/outcome/optionId")).and_then(Value::as_str).unwrap_or("none").to_string();
        update(json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": format!("picked {picked}") } }));
        respond(id, json!({ "stopReason": "end_turn" }));
        return;
    }
    if text.contains("thought") {
        update(
            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "Let me think." } }),
        );
    }
    update(
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hello, " } }),
    );
    update(
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "world." } }),
    );
    update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call_id,
        "title": "Bash",
        "kind": "execute",
        "status": "pending",
        "rawInput": { "command": "cargo test" }
    }));
    let mut allowed = true;
    if std::env::var("FAKE_AGENT_PERMISSION").as_deref() != Ok("0") {
        let resp = request(
            lines,
            100,
            "session/request_permission",
            json!({
                "sessionId": sid,
                "toolCall": { "toolCallId": call_id, "title": "Bash", "kind": "execute", "rawInput": { "command": "cargo test" } },
                "options": [
                    { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "always", "name": "Always allow", "kind": "allow_always" },
                    { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
                ]
            }),
        );
        let outcome = resp
            .as_ref()
            .and_then(|r| r.pointer("/result/outcome").cloned())
            .unwrap_or(Value::Null);
        allowed = outcome.get("outcome").and_then(Value::as_str) == Some("selected")
            && outcome
                .get("optionId")
                .and_then(Value::as_str)
                .is_some_and(|o| o.starts_with("allow"));
    }
    update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "status": if allowed { "completed" } else { "failed" },
        "rawOutput": if allowed { "test result: ok" } else { "permission denied" },
        "locations": [{ "path": "Cargo.toml" }]
    }));
    update(
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": if allowed { "Tests pass." } else { "I was not allowed to run tests." } } }),
    );
    respond(id, json!({ "stopReason": "end_turn" }));
}

/// Send a request and block until its response arrives (other traffic is dropped).
fn request(
    lines: &mut impl Iterator<Item = std::io::Result<String>>,
    id: u64,
    method: &str,
    params: Value,
) -> Option<Value> {
    send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    for l in lines.by_ref() {
        let Ok(l) = l else { return None };
        let Ok(v) = serde_json::from_str::<Value>(&l) else {
            continue;
        };
        if v.get("id").and_then(Value::as_u64) == Some(id) && v.get("method").is_none() {
            return Some(v);
        }
    }
    None
}

fn respond(id: Option<Value>, result: Value) {
    send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn send(v: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}
