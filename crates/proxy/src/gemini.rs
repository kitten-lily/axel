//! Gemini `generateContent` ⇄ OpenAI chat completions, as pure JSON functions.
//!
//! Antigravity (`agy`) reaches a custom endpoint only through the Gemini API
//! (`GOOGLE_GEMINI_BASE_URL`); Nous serves Gemini models through OpenAI chat
//! completions. Two Gemini habits shape the mapping:
//!
//! - Tool results come back as `functionResponse` parts, sometimes inside a `model`
//!   turn; each becomes an OpenAI `tool` message right after the assistant message
//!   that called it.
//! - A part's `thoughtSignature` is opaque bytes the client returns verbatim on the
//!   next request. The proxy keeps the provider's `reasoning_details` there
//!   (base64 JSON), so a reasoning model keeps its chain across tool calls without
//!   the proxy holding any state.

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

/// The deepest JSON schema nesting rewritten from Gemini's upper-case types. Tool
/// schemas in practice nest three or four levels; 32 is far past them and bounds the
/// recursion against a hostile or cyclic-looking input.
const SCHEMA_DEPTH_MAX: u32 = 32;

/// An OpenAI chat completions request body for `model` from a Gemini request.
pub(crate) fn chat_request(gemini: &Value, model: &str) -> Value {
    assert!(!model.is_empty(), "a request needs an upstream model");
    let mut messages = Vec::new();
    if let Some(system) = gemini.get("systemInstruction") {
        let text = joined_text(system);
        if !text.is_empty() {
            messages.push(json!({"role": "system", "content": text}));
        }
    }
    for content in gemini.get("contents").and_then(Value::as_array).into_iter().flatten() {
        push_content(&mut messages, content);
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("messages".into(), Value::Array(messages));
    let tools = chat_tools(gemini);
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    apply_generation_config(&mut body, gemini.get("generationConfig"));
    Value::Object(body)
}

/// A Gemini `generateContent` response from an OpenAI chat completions response.
/// `None` when the response has no first choice.
pub(crate) fn gemini_response(chat: &Value) -> Option<Value> {
    let choice = chat.get("choices")?.as_array()?.first()?;
    let message = choice.get("message")?;
    let parts = response_parts(message);
    assert!(!parts.is_empty(), "a candidate always carries a part");
    let finish = finish_reason(choice.get("finish_reason").and_then(Value::as_str));
    Some(json!({
        "candidates": [{
            "content": {"role": "model", "parts": parts},
            "finishReason": finish,
            "index": 0,
        }],
        "usageMetadata": usage_metadata(chat.get("usage")),
        "modelVersion": chat.get("model").cloned().unwrap_or(Value::Null),
    }))
}

/// Gemini's status name for an HTTP status, for the error body `agy` parses.
pub(crate) fn status_name(http_status: u16) -> &'static str {
    match http_status {
        400 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        500..=599 => "UNAVAILABLE",
        _ => "UNKNOWN",
    }
}

/// A Gemini error body.
pub(crate) fn error_body(http_status: u16, message: &str) -> Value {
    json!({"error": {"code": http_status, "message": message, "status": status_name(http_status)}})
}

// ---------------------------------------------------------------------------
// Request: Gemini contents to chat messages
// ---------------------------------------------------------------------------

/// What one Gemini content splits into.
#[derive(Default)]
struct Turn {
    text: Vec<String>,
    images: Vec<Value>,
    calls: Vec<Value>,
    results: Vec<Value>,
    reasoning_details: Option<Value>,
}

fn push_content(messages: &mut Vec<Value>, content: &Value) {
    let mut turn = Turn::default();
    for part in content.get("parts").and_then(Value::as_array).into_iter().flatten() {
        read_part(&mut turn, part);
    }
    let is_model = content.get("role").and_then(Value::as_str) == Some("model");
    if is_model {
        if !turn.text.is_empty() || !turn.calls.is_empty() {
            messages.push(assistant_message(&mut turn));
        }
        messages.append(&mut turn.results);
    } else {
        // Results answer the previous assistant message, so they come first.
        messages.append(&mut turn.results);
        if !turn.text.is_empty() || !turn.images.is_empty() {
            messages.push(user_message(turn));
        }
    }
}

fn read_part(turn: &mut Turn, part: &Value) {
    if let Some(details) = part.get("thoughtSignature").and_then(Value::as_str).and_then(decode_signature) {
        turn.reasoning_details = Some(details);
    }
    // The provider's own reasoning text is not sent back: `reasoning_details` is.
    if part.get("thought").and_then(Value::as_bool) == Some(true) {
        return;
    }
    if let Some(text) = part.get("text").and_then(Value::as_str) {
        turn.text.push(text.to_string());
    } else if let Some(call) = part.get("functionCall") {
        turn.calls.push(tool_call(call));
    } else if let Some(response) = part.get("functionResponse") {
        turn.results.push(tool_result(response));
    } else if let Some(data) = part.get("inlineData") {
        turn.images.push(image_part(data));
    }
}

fn assistant_message(turn: &mut Turn) -> Value {
    let text = turn.text.join("\n");
    let mut message = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { json!(text) }});
    if !turn.calls.is_empty() {
        message["tool_calls"] = Value::Array(std::mem::take(&mut turn.calls));
    }
    if let Some(details) = turn.reasoning_details.take() {
        message["reasoning_details"] = details;
    }
    message
}

fn user_message(turn: Turn) -> Value {
    let text = turn.text.join("\n");
    if turn.images.is_empty() {
        return json!({"role": "user", "content": text});
    }
    let mut parts = Vec::with_capacity(turn.images.len() + 1);
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    parts.extend(turn.images);
    json!({"role": "user", "content": parts})
}

fn tool_call(call: &Value) -> Value {
    let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
    json!({
        "id": call_id(call, name),
        "type": "function",
        "function": {"name": name, "arguments": args.to_string()},
    })
}

fn tool_result(response: &Value) -> Value {
    let name = response.get("name").and_then(Value::as_str).unwrap_or_default();
    let output = response.get("response").cloned().unwrap_or_else(|| json!({}));
    json!({"role": "tool", "tool_call_id": call_id(response, name), "content": output.to_string()})
}

/// The id pairing a call with its result: Gemini's own when the client kept it (the
/// proxy always sets one), else the function name.
fn call_id(part: &Value, name: &str) -> String {
    part.get("id").and_then(Value::as_str).unwrap_or(name).to_string()
}

fn image_part(data: &Value) -> Value {
    let mime = data.get("mimeType").and_then(Value::as_str).unwrap_or("application/octet-stream");
    let bytes = data.get("data").and_then(Value::as_str).unwrap_or_default();
    json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{bytes}")}})
}

fn chat_tools(gemini: &Value) -> Vec<Value> {
    let declarations = gemini
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| tool.get("functionDeclarations").and_then(Value::as_array))
        .flatten();
    declarations.map(chat_tool).collect()
}

fn chat_tool(declaration: &Value) -> Value {
    let parameters = match (declaration.get("parametersJsonSchema"), declaration.get("parameters")) {
        (Some(schema), _) => without_schema_uri(schema.clone()),
        (None, Some(openapi)) => lower_case_types(openapi.clone(), 0),
        (None, None) => json!({"type": "object", "properties": {}}),
    };
    json!({
        "type": "function",
        "function": {
            "name": declaration.get("name").cloned().unwrap_or(Value::Null),
            "description": declaration.get("description").cloned().unwrap_or_else(|| json!("")),
            "parameters": parameters,
        },
    })
}

/// Drop `$schema`: some providers reject a draft URI they don't know.
fn without_schema_uri(mut schema: Value) -> Value {
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
    }
    schema
}

/// Gemini's OpenAPI-style `parameters` spell types `OBJECT`, `STRING`, …; JSON
/// schema wants them lower-case.
fn lower_case_types(mut schema: Value, depth: u32) -> Value {
    if depth >= SCHEMA_DEPTH_MAX {
        return schema;
    }
    match &mut schema {
        Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                let taken = value.take();
                *value = match (key.as_str(), taken) {
                    ("type", Value::String(name)) => Value::String(name.to_ascii_lowercase()),
                    (_, other) => lower_case_types(other, depth + 1),
                };
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                *item = lower_case_types(item.take(), depth + 1);
            }
        }
        _ => {}
    }
    schema
}

fn apply_generation_config(body: &mut Map<String, Value>, config: Option<&Value>) {
    let Some(config) = config else { return };
    if let Some(tokens) = config.get("maxOutputTokens").and_then(Value::as_u64) {
        body.insert("max_tokens".into(), json!(tokens));
    }
    for (gemini_key, chat_key) in [("temperature", "temperature"), ("topP", "top_p"), ("stopSequences", "stop")] {
        if let Some(value) = config.get(gemini_key) {
            body.insert(chat_key.into(), value.clone());
        }
    }
    let level = config.pointer("/thinkingConfig/thinkingLevel").and_then(Value::as_str);
    if let Some(level) = level {
        body.insert("reasoning".into(), json!({"effort": level.to_ascii_lowercase()}));
    }
}

fn joined_text(content: &Value) -> String {
    let parts = content.get("parts").and_then(Value::as_array).into_iter().flatten();
    parts.filter_map(|part| part.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("")
}

// ---------------------------------------------------------------------------
// Response: chat message to Gemini parts
// ---------------------------------------------------------------------------

fn response_parts(message: &Value) -> Vec<Value> {
    let mut parts = Vec::new();
    if let Some(reasoning) = message.get("reasoning").and_then(Value::as_str).filter(|r| !r.is_empty()) {
        parts.push(json!({"text": reasoning, "thought": true}));
    }
    if let Some(text) = message.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        parts.push(json!({"text": text}));
    }
    for call in message.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
        parts.push(function_call_part(call));
    }
    if !parts.iter().any(|part| part.get("thought").is_none()) {
        parts.push(json!({"text": ""}));
    }
    let signature = message.get("reasoning_details").filter(|d| !d.is_null()).map(encode_signature);
    if let Some(signature) = signature {
        // The first part that is not a thought carries it, as Gemini does.
        let carrier = parts.iter_mut().find(|part| part.get("thought").is_none());
        let carrier = carrier.expect("a non-thought part was ensured above");
        carrier["thoughtSignature"] = json!(signature);
    }
    parts
}

pub(crate) fn function_call_part(call: &Value) -> Value {
    let function = call.get("function").cloned().unwrap_or_else(|| json!({}));
    let arguments = function.get("arguments").and_then(Value::as_str).unwrap_or("{}");
    // A model that emits arguments that are not JSON gets them back as one string,
    // so the client reports the tool error instead of the proxy dropping the call.
    let args = match serde_json::from_str::<Value>(if arguments.trim().is_empty() { "{}" } else { arguments }) {
        Ok(Value::Object(object)) => Value::Object(object),
        Ok(other) => json!({"value": other}),
        Err(_) => json!({"arguments": arguments}),
    };
    json!({"functionCall": {
        "id": call.get("id").cloned().unwrap_or(Value::Null),
        "name": function.get("name").cloned().unwrap_or(Value::Null),
        "args": args,
    }})
}

pub(crate) fn finish_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("stop" | "tool_calls" | "function_call") | None => "STOP",
        Some("length") => "MAX_TOKENS",
        Some("content_filter") => "SAFETY",
        Some(_) => "OTHER",
    }
}

pub(crate) fn usage_metadata(usage: Option<&Value>) -> Value {
    let count = |pointer: &str| usage.and_then(|u| u.pointer(pointer)).and_then(Value::as_u64).unwrap_or(0);
    let prompt = count("/prompt_tokens");
    let completion = count("/completion_tokens");
    let thoughts = count("/completion_tokens_details/reasoning_tokens");
    // OpenAI counts reasoning inside completion tokens; Gemini keeps them apart.
    json!({
        "promptTokenCount": prompt,
        "candidatesTokenCount": completion.saturating_sub(thoughts),
        "thoughtsTokenCount": thoughts,
        "cachedContentTokenCount": count("/prompt_tokens_details/cached_tokens"),
        "totalTokenCount": prompt.saturating_add(completion),
    })
}

pub(crate) fn encode_signature(details: &Value) -> String {
    STANDARD.encode(details.to_string())
}

/// `None` for a signature the proxy didn't make (Google's own, from a session
/// that started on Google's endpoint): it means nothing to the provider.
pub(crate) fn decode_signature(signature: &str) -> Option<Value> {
    let bytes = STANDARD.decode(signature).ok()?;
    let details: Value = serde_json::from_slice(&bytes).ok()?;
    details.is_array().then_some(details)
}

#[cfg(test)]
mod tests;
