//! Codex's tool namespaces, for a Responses API that has none (ADR 0018).
//!
//! Codex sends its MCP and built-in tools grouped as
//! `{"type":"namespace","name":"mcp__srv","tools":[{"type":"function","name":"echo"}]}`
//! and routes a call by the `namespace` field the model's `function_call`
//! carries beside the bare `name`. Nous accepts only flat `function` tools.
//! So on the way up each namespaced tool becomes one function under a flat
//! name (and so do history items), and on the way back each call's flat name
//! is split into `namespace` and `name` again. The map comes from the request
//! itself: nothing is kept between requests.

use std::collections::HashMap;

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body::{Body, Frame};
use hyper::body::Incoming;
use serde_json::{Map, Value, json};

/// The longest function name OpenAI-style APIs accept.
const FUNCTION_NAME_BYTES_MAX: usize = 64;
/// Most flattened names one request may define: Codex sends a few hundred.
const NAMES_MAX: usize = 4096;
/// The deepest a response is searched for calls to rename: events nest
/// `response.output[].…` three or four levels.
const RENAME_DEPTH_MAX: u32 = 16;

/// Flat name to `(namespace, name)`, for one request.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct NameMap {
    names: HashMap<String, (String, String)>,
}

impl NameMap {
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The flat name for `name` in `namespace`: `namespace__name` when that
    /// is a valid function name, else a shortened one with a hash of both.
    fn flatten(&mut self, namespace: &str, name: &str) -> Option<String> {
        let plain = format!("{namespace}__{name}");
        let candidates = [plain.clone(), hashed(namespace, name, &plain)];
        for candidate in candidates {
            if !is_function_name(&candidate) {
                continue;
            }
            match self.names.get(&candidate) {
                Some((ns, n)) if ns == namespace && n == name => return Some(candidate),
                Some(_) => continue,
                None if self.names.len() >= NAMES_MAX => return None,
                None => {
                    self.names.insert(candidate.clone(), (namespace.to_string(), name.to_string()));
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn split(&self, flat: &str) -> Option<&(String, String)> {
        self.names.get(flat)
    }
}

/// The Responses request with its namespaces flattened, and the map back.
/// A request without namespaces comes back unchanged with an empty map.
pub(crate) fn flatten_request(request: &mut Map<String, Value>) -> NameMap {
    let mut map = NameMap::default();
    if let Some(Value::Array(tools)) = request.get_mut("tools") {
        *tools = flatten_tools(std::mem::take(tools), &mut map);
    }
    if let Some(Value::Array(input)) = request.get_mut("input") {
        for item in input.iter_mut() {
            flatten_item(item, &mut map);
        }
    }
    map
}

fn flatten_tools(tools: Vec<Value>, map: &mut NameMap) -> Vec<Value> {
    let mut flat = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool.get("type").and_then(Value::as_str) != Some("namespace") {
            flat.push(tool);
            continue;
        }
        let namespace = tool.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        let members = tool.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
        for mut member in members {
            let Some(name) = member.get("name").and_then(Value::as_str).map(String::from) else { continue };
            // A member the map can't name is left out: the model can't call
            // what it can't name back.
            let Some(flat_name) = map.flatten(&namespace, &name) else { continue };
            member["name"] = json!(flat_name);
            flat.push(member);
        }
    }
    flat
}

/// A history item: a namespaced call goes up under its flat name; Codex's
/// `additional_tools` item carries tools of its own.
fn flatten_item(item: &mut Value, map: &mut NameMap) {
    let Some(object) = item.as_object_mut() else { return };
    if let Some(Value::Array(tools)) = object.get_mut("tools") {
        *tools = flatten_tools(std::mem::take(tools), map);
    }
    let is_call = matches!(object.get("type").and_then(Value::as_str), Some("function_call" | "function_call_output"));
    if !is_call {
        return;
    }
    let Some(namespace) = object.get("namespace").and_then(Value::as_str).map(String::from) else { return };
    let Some(name) = object.get("name").and_then(Value::as_str).map(String::from) else { return };
    if let Some(flat_name) = map.flatten(&namespace, &name) {
        object.insert("name".into(), json!(flat_name));
        object.remove("namespace");
    }
}

/// Every `function_call` in `value` named by `map` gets its namespace back.
/// Returns whether anything changed.
pub(crate) fn restore_names(value: &mut Value, map: &NameMap) -> bool {
    restore(value, map, 0)
}

fn restore(value: &mut Value, map: &NameMap, depth: u32) -> bool {
    if depth >= RENAME_DEPTH_MAX {
        return false;
    }
    match value {
        Value::Object(object) => {
            let mut changed = false;
            if object.get("type").and_then(Value::as_str) == Some("function_call")
                && let Some((namespace, name)) = object.get("name").and_then(Value::as_str).and_then(|flat| map.split(flat)).cloned()
            {
                object.insert("name".into(), json!(name));
                object.insert("namespace".into(), json!(namespace));
                changed = true;
            }
            for child in object.values_mut() {
                changed |= restore(child, map, depth + 1);
            }
            changed
        }
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| restore(item, map, depth + 1) | changed),
        _ => false,
    }
}

fn is_function_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= FUNCTION_NAME_BYTES_MAX && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A name that fits: the readable start of `plain`'s safe characters, then
/// a hash of the namespace and name, so long or odd names stay unique.
fn hashed(namespace: &str, name: &str, plain: &str) -> String {
    let hash = fnv1a(namespace.as_bytes(), name.as_bytes());
    let suffix = format!("_{hash:016x}");
    let safe: String = plain.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    let keep = FUNCTION_NAME_BYTES_MAX - suffix.len();
    let head: String = safe.chars().take(keep).collect();
    let head = if head.is_empty() { "tool".to_string() } else { head };
    format!("{head}{suffix}")
}

/// 64-bit FNV-1a over `namespace`, a zero byte, and `name`: stable across
/// requests, which a history item's name must be.
fn fnv1a(namespace: &[u8], name: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    namespace.iter().chain(&[0u8]).chain(name).fold(OFFSET, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(PRIME))
}

/// The longest event line or JSON answer held to restore names in: past
/// it, the bytes pass through as they are (a call in them keeps its flat
/// name, which Codex reports as an unknown tool, rather than the proxy
/// holding without bound).
const HELD_BYTES_MAX: usize = 8 * 1024 * 1024;

/// How the answer is laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// `text/event-stream`: each `data:` line is renamed as it completes.
    Stream,
    /// One JSON document, renamed when it ends.
    Whole,
    /// Too large to hold: passed through.
    Raw,
}

/// The provider's answer with namespaced calls restored, line by line, so a
/// stream still streams.
pub(crate) struct RenamedBody {
    inner: Incoming,
    names: NameMap,
    layout: Layout,
    held: Vec<u8>,
    is_done: bool,
}

impl RenamedBody {
    pub(crate) fn new(inner: Incoming, names: NameMap, layout: Layout) -> RenamedBody {
        assert!(!names.is_empty(), "a body with nothing to rename is passed as it is");
        RenamedBody { inner, names, layout, held: Vec::new(), is_done: false }
    }

    /// What can go out now of what arrived.
    fn take(&mut self, data: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(data);
        if self.held.len() > HELD_BYTES_MAX {
            self.layout = Layout::Raw;
        }
        match self.layout {
            Layout::Raw => std::mem::take(&mut self.held),
            Layout::Whole => Vec::new(),
            Layout::Stream => {
                let Some(end) = self.held.iter().rposition(|b| *b == b'\n') else { return Vec::new() };
                let rest = self.held.split_off(end + 1);
                let complete = std::mem::replace(&mut self.held, rest);
                complete.split_inclusive(|b| *b == b'\n').flat_map(|line| rename_line(line, &self.names)).collect()
            }
        }
    }

    /// The end: what was held, renamed if it can be.
    fn flush(&mut self) -> Vec<u8> {
        let held = std::mem::take(&mut self.held);
        match self.layout {
            Layout::Raw => held,
            Layout::Stream => rename_line(&held, &self.names),
            Layout::Whole => {
                let Ok(mut answer) = serde_json::from_slice::<Value>(&held) else { return held };
                match restore_names(&mut answer, &self.names) {
                    true => answer.to_string().into_bytes(),
                    false => held,
                }
            }
        }
    }
}

/// One event line, its calls renamed; any other line as it was.
fn rename_line(line: &[u8], names: &NameMap) -> Vec<u8> {
    let Some(data) = line.strip_prefix(b"data:") else { return line.to_vec() };
    let ending_at = data.iter().position(|b| *b == b'\r' || *b == b'\n').unwrap_or(data.len());
    let (json, ending) = data.split_at(ending_at);
    let Ok(mut event) = serde_json::from_slice::<Value>(json) else { return line.to_vec() };
    if !restore_names(&mut event, names) {
        return line.to_vec();
    }
    [b"data: ".as_slice(), event.to_string().as_bytes(), ending].concat()
}

impl Body for RenamedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let this = &mut *self;
        loop {
            if this.is_done {
                return Poll::Ready(None);
            }
            match Pin::new(&mut this.inner).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => {
                        let out = this.take(&data);
                        if !out.is_empty() {
                            return Poll::Ready(Some(Ok(Frame::data(Bytes::from(out)))));
                        }
                    }
                    Err(trailers) => return Poll::Ready(Some(Ok(trailers))),
                },
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => {
                    this.is_done = true;
                    let rest = this.flush();
                    if !rest.is_empty() {
                        return Poll::Ready(Some(Ok(Frame::data(Bytes::from(rest)))));
                    }
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.is_done && self.held.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex_request() -> Map<String, Value> {
        let request = json!({
            "model": "gpt-5.5",
            "tools": [
                {"type": "function", "name": "shell", "parameters": {"type": "object"}},
                {"type": "web_search", "external_web_access": false},
                {"type": "namespace", "name": "mcp__axel", "description": "Axel", "tools": [
                    {"type": "function", "name": "send", "parameters": {"type": "object"}},
                    {"type": "function", "name": "read_inbox", "parameters": {"type": "object"}},
                ]},
                {"type": "namespace", "name": "mcp__codex_apps__chatgpt_space_with_a_very_long_server_name", "tools": [
                    {"type": "function", "name": "_execute_artifact_code_and_more", "parameters": {}},
                ]},
            ],
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "namespace": "mcp__axel", "name": "send", "arguments": "{}", "call_id": "c1"},
                {"type": "function_call_output", "call_id": "c1", "output": "sent"},
            ],
        });
        request.as_object().unwrap().clone()
    }

    #[test]
    fn namespaces_become_flat_functions_and_history_follows() {
        let mut request = codex_request();
        let map = flatten_request(&mut request);
        let names: Vec<&str> = request["tools"].as_array().unwrap().iter().filter_map(|t| t.get("name").and_then(Value::as_str)).collect();
        assert_eq!(&names[..3], ["shell", "mcp__axel__send", "mcp__axel__read_inbox"]);
        assert_eq!(names.len(), 4);
        assert!(names[3].len() <= FUNCTION_NAME_BYTES_MAX && is_function_name(names[3]), "{}", names[3]);
        assert!(request["tools"].as_array().unwrap().iter().all(|t| t["type"] != "namespace"));
        assert_eq!(request["tools"][1]["type"], "web_search", "other tools as they were");
        let call = &request["input"][1];
        assert_eq!((call["name"].as_str(), call.get("namespace")), (Some("mcp__axel__send"), None));
        assert_eq!(request["input"][2], json!({"type": "function_call_output", "call_id": "c1", "output": "sent"}));
        assert_eq!(map.names.len(), 3);
    }

    #[test]
    fn a_call_in_the_answer_gets_its_namespace_back() {
        let mut request = codex_request();
        let map = flatten_request(&mut request);
        let long = request["tools"][4]["name"].as_str().unwrap().to_string();
        let mut event = json!({"type": "response.output_item.done", "item": {"type": "function_call", "name": "mcp__axel__read_inbox", "arguments": "{}", "call_id": "c2"}});
        assert!(restore_names(&mut event, &map));
        assert_eq!(event["item"]["name"], "read_inbox");
        assert_eq!(event["item"]["namespace"], "mcp__axel");
        let mut completed = json!({"type": "response.completed", "response": {"output": [{"type": "function_call", "name": long}, {"type": "function_call", "name": "shell"}]}});
        assert!(restore_names(&mut completed, &map));
        assert_eq!(completed["response"]["output"][0]["namespace"], "mcp__codex_apps__chatgpt_space_with_a_very_long_server_name");
        assert_eq!(completed["response"]["output"][0]["name"], "_execute_artifact_code_and_more");
        assert!(completed["response"]["output"][1].get("namespace").is_none(), "a flat tool stays flat");
        let mut text = json!({"type": "response.output_text.delta", "delta": "mcp__axel__send"});
        assert!(!restore_names(&mut text, &map), "only calls are renamed");
    }

    #[test]
    fn stream_lines_are_renamed_and_everything_else_passes_as_it_is() {
        let mut request = codex_request();
        let map = flatten_request(&mut request);
        let call = b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"name\":\"mcp__axel__send\"}}\r\n";
        let renamed: Value = serde_json::from_slice(rename_line(call, &map).strip_prefix(b"data: ").unwrap()).unwrap();
        assert_eq!(renamed["item"]["namespace"], "mcp__axel");
        assert!(rename_line(call, &map).ends_with(b"\r\n"), "the line ending is kept");
        for line in [&b"event: response.output_item.done\n"[..], b"\n", b"data: [DONE]\n", b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n", b": keep-alive\n"] {
            assert_eq!(rename_line(line, &map), line, "{}", String::from_utf8_lossy(line));
        }
    }

    #[test]
    fn names_are_stable_unique_and_bounded() {
        let mut map = NameMap::default();
        let first = map.flatten("ns", &"x".repeat(100)).unwrap();
        assert_eq!(map.flatten("ns", &"x".repeat(100)).unwrap(), first, "the same pair, the same name, every request");
        assert!(first.len() <= FUNCTION_NAME_BYTES_MAX);
        let a = map.flatten("a__b", "c").unwrap();
        let b = map.flatten("a", "b__c").unwrap();
        assert_ne!(a, b, "two pairs never share a name");
        assert_eq!(map.split(&b), Some(&("a".to_string(), "b__c".to_string())));
        assert!(is_function_name(&map.flatten("odd ns!", "tool.name").unwrap()));
        assert_eq!(map.split("unknown"), None);
        let mut full = NameMap::default();
        for i in 0..NAMES_MAX {
            full.flatten("ns", &format!("t{i}")).unwrap();
        }
        assert_eq!(full.flatten("ns", "one_more"), None);
    }
}
