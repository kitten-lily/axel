//! A streamed chat completions answer, as a stream of Gemini chunks.
//!
//! Text and reasoning go out as they arrive, one Gemini chunk per delta.
//! Tool calls can't: their arguments come split across deltas, and a Gemini
//! `functionCall` part carries its arguments whole. So calls, the finish
//! reason, the usage and the reasoning signature are held (bounded) and go
//! out in one last chunk when the provider's stream ends.

use serde_json::{Map, Value, json};

use crate::gemini::{encode_signature, finish_reason, function_call_part, usage_metadata};

/// Most tool calls one answer may make: models make a handful in parallel;
/// past this the answer is cut, not the proxy's memory.
const TOOL_CALLS_MAX: usize = 128;
/// Most bytes of tool-call arguments and reasoning details held for the last
/// chunk: a large file written in one call is a few MiB.
const HELD_BYTES_MAX: usize = 32 * 1024 * 1024;
/// Most reasoning-detail entries held, against a provider sending one per token.
const REASONING_DETAILS_MAX: usize = 1024;

/// Why a stream could not be translated: the answer would be wrong, so the
/// stream ends with an error instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamFault {
    /// More calls or bytes than the limits above.
    TooLarge,
    /// The provider sent an error event mid-stream.
    Provider,
}

#[derive(Default)]
struct PendingCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

/// One answer being translated.
#[derive(Default)]
pub(crate) struct StreamTranslator {
    calls: Vec<PendingCall>,
    /// Reasoning details by their `index`, text pieces joined.
    details: Vec<Value>,
    finish: Option<String>,
    usage: Option<Value>,
    model: Option<String>,
    error: Option<Value>,
    held_bytes: usize,
}

impl StreamTranslator {
    /// One event's JSON. Returns the Gemini chunk to send now, if the event
    /// carried text or reasoning.
    pub(crate) fn event(&mut self, event: &Value) -> Result<Option<Value>, StreamFault> {
        if let Some(error) = event.get("error") {
            self.error = Some(error.clone());
            return Err(StreamFault::Provider);
        }
        if let Some(model) = event.get("model").and_then(Value::as_str) {
            self.model = Some(model.to_string());
        }
        if let Some(usage) = event.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(usage.clone());
        }
        let Some(choice) = event.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else {
            return Ok(None);
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish = Some(reason.to_string());
        }
        let Some(delta) = choice.get("delta") else { return Ok(None) };
        for call in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
            self.add_call(call)?;
        }
        for detail in delta.get("reasoning_details").and_then(Value::as_array).into_iter().flatten() {
            self.add_detail(detail)?;
        }
        Ok(text_chunk(delta))
    }

    /// The last chunk: the calls, the signature, why it ended, and the usage.
    pub(crate) fn finish(&self) -> Value {
        let mut parts: Vec<Value> = self.calls.iter().map(|call| function_call_part(&call.as_chat())).collect();
        if !self.details.is_empty() {
            if parts.is_empty() {
                // The signature needs a part to ride on, as on a text-only Gemini answer.
                parts.push(json!({"text": ""}));
            }
            parts[0]["thoughtSignature"] = json!(encode_signature(&Value::Array(self.details.clone())));
        }
        let mut candidate = json!({"content": {"role": "model", "parts": parts}, "finishReason": finish_reason(self.finish.as_deref()), "index": 0});
        if parts_is_empty(&candidate) {
            candidate["content"]["parts"] = json!([{"text": ""}]);
        }
        json!({"candidates": [candidate], "usageMetadata": usage_metadata(self.usage.as_ref()), "modelVersion": self.model})
    }

    /// The answer as a chat completions document, for the row's usage.
    pub(crate) fn as_chat_answer(&self) -> Value {
        json!({"model": self.model, "choices": [{"finish_reason": self.finish}], "usage": self.usage, "code": self.error.as_ref().and_then(|e| e.get("code")).cloned()})
    }

    /// The provider's error event, for the harness.
    pub(crate) fn error(&self) -> Option<&Value> {
        self.error.as_ref()
    }

    fn add_call(&mut self, delta: &Value) -> Result<(), StreamFault> {
        let index = delta.get("index").and_then(Value::as_u64).unwrap_or(self.calls.len() as u64);
        let index = usize::try_from(index).map_err(|_| StreamFault::TooLarge)?;
        if index >= TOOL_CALLS_MAX {
            return Err(StreamFault::TooLarge);
        }
        if index >= self.calls.len() {
            self.calls.resize_with(index + 1, PendingCall::default);
        }
        let call = &mut self.calls[index];
        if let Some(id) = delta.get("id").and_then(Value::as_str) {
            call.id = Some(id.to_string());
        }
        let function = delta.get("function");
        if let Some(name) = function.and_then(|f| f.get("name")).and_then(Value::as_str) {
            call.name.push_str(name);
            self.held_bytes += name.len();
        }
        if let Some(arguments) = function.and_then(|f| f.get("arguments")).and_then(Value::as_str) {
            call.arguments.push_str(arguments);
            self.held_bytes += arguments.len();
        }
        self.check_held()
    }

    /// OpenRouter streams a reasoning detail in pieces sharing an `index`:
    /// text fields join, the rest is taken from the first piece.
    fn add_detail(&mut self, piece: &Value) -> Result<(), StreamFault> {
        let Some(piece) = piece.as_object() else { return Ok(()) };
        let index = piece.get("index").cloned();
        let piece_bytes = Value::Object(piece.clone()).to_string().len();
        let found = index.as_ref().and_then(|i| self.details.iter().position(|d| d.get("index") == Some(i)));
        match found {
            Some(at) => match &mut self.details[at] {
                Value::Object(held) => join_detail(held, piece),
                _ => unreachable!("details are objects"),
            },
            None if self.details.len() >= REASONING_DETAILS_MAX => return Err(StreamFault::TooLarge),
            None => self.details.push(Value::Object(piece.clone())),
        }
        self.held_bytes += piece_bytes;
        self.check_held()
    }

    fn check_held(&self) -> Result<(), StreamFault> {
        if self.held_bytes > HELD_BYTES_MAX { Err(StreamFault::TooLarge) } else { Ok(()) }
    }
}

impl PendingCall {
    fn as_chat(&self) -> Value {
        json!({"id": self.id, "function": {"name": self.name, "arguments": self.arguments}})
    }
}

fn join_detail(held: &mut Map<String, Value>, piece: &Map<String, Value>) {
    for (key, value) in piece {
        match (held.get_mut(key), value) {
            (Some(Value::String(text)), Value::String(more)) if matches!(key.as_str(), "text" | "summary" | "data") => text.push_str(more),
            (None, value) => {
                held.insert(key.clone(), value.clone());
            }
            _ => {}
        }
    }
}

fn parts_is_empty(candidate: &Value) -> bool {
    candidate["content"]["parts"].as_array().is_none_or(Vec::is_empty)
}

/// The chunk for a delta's reasoning and text, or `None` when it has neither.
fn text_chunk(delta: &Value) -> Option<Value> {
    let mut parts = Vec::new();
    if let Some(reasoning) = delta.get("reasoning").and_then(Value::as_str).filter(|r| !r.is_empty()) {
        parts.push(json!({"text": reasoning, "thought": true}));
    }
    if let Some(text) = delta.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        parts.push(json!({"text": text}));
    }
    (!parts.is_empty()).then(|| json!({"candidates": [{"content": {"role": "model", "parts": parts}, "index": 0}]}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini::decode_signature;

    fn delta(delta: Value) -> Value {
        json!({"model": "google/gemini-4-carbon", "choices": [{"delta": delta, "finish_reason": null}]})
    }

    /// The events Nous sent on 2026-12-06 for "say a sentence, then call
    /// get_weather for Paris and Rome", in order.
    fn recorded() -> Vec<Value> {
        vec![
            delta(json!({"role": "assistant", "content": "I will check the"})),
            delta(json!({"role": "assistant", "content": " weather."})),
            delta(json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "EqoB", "format": "google-gemini-v1", "index": "0"}]})),
            delta(json!({"tool_calls": [{"index": 0, "id": "call_a", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]})),
            delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":"}}]})),
            delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]})),
            delta(json!({"tool_calls": [{"index": 1, "id": "call_b", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Rome\"}"}}]})),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 40, "completion_tokens": 30, "completion_tokens_details": {"reasoning_tokens": 20}}}),
        ]
    }

    #[test]
    fn text_goes_out_at_once_and_calls_whole_at_the_end() {
        let mut translator = StreamTranslator::default();
        let sent: Vec<Value> = recorded().iter().filter_map(|e| translator.event(e).unwrap()).collect();
        let texts: Vec<&str> = sent.iter().map(|c| c["candidates"][0]["content"]["parts"][0]["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["I will check the", " weather."]);
        assert!(sent.iter().all(|c| c["candidates"][0].get("finishReason").is_none()), "only the last chunk finishes");

        let last = translator.finish();
        let parts = last["candidates"][0]["content"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["functionCall"], json!({"id": "call_a", "name": "get_weather", "args": {"city": "Paris"}}));
        assert_eq!(parts[1]["functionCall"]["args"]["city"], "Rome");
        let details = decode_signature(parts[0]["thoughtSignature"].as_str().unwrap()).unwrap();
        assert_eq!(details[0]["data"], "EqoB");
        assert!(parts[1].get("thoughtSignature").is_none());
        assert_eq!(last["candidates"][0]["finishReason"], "STOP");
        assert_eq!(last["usageMetadata"]["thoughtsTokenCount"], 20);
        assert_eq!(last["usageMetadata"]["candidatesTokenCount"], 10);
    }

    #[test]
    fn reasoning_text_streams_as_thoughts_and_its_pieces_join() {
        let mut translator = StreamTranslator::default();
        let thought = translator.event(&delta(json!({"reasoning": "Plan", "reasoning_details": [{"type": "reasoning.text", "text": "Pl", "index": 0}]}))).unwrap().unwrap();
        assert_eq!(thought["candidates"][0]["content"]["parts"][0], json!({"text": "Plan", "thought": true}));
        translator.event(&delta(json!({"reasoning_details": [{"type": "reasoning.text", "text": "an", "index": 0, "signature": "s"}]}))).unwrap();
        translator.event(&json!({"choices": [{"delta": {"content": "Done."}, "finish_reason": "stop"}]})).unwrap();
        let last = translator.finish();
        let part = &last["candidates"][0]["content"]["parts"][0];
        assert_eq!(part["text"], "", "a text-only answer's signature rides on an empty part");
        let details = decode_signature(part["thoughtSignature"].as_str().unwrap()).unwrap();
        assert_eq!(details, json!([{"type": "reasoning.text", "text": "Plan", "index": 0, "signature": "s"}]));
    }

    #[test]
    fn an_answer_with_nothing_held_still_ends_with_a_part() {
        let translator = StreamTranslator::default();
        assert_eq!(translator.finish()["candidates"][0]["content"]["parts"], json!([{"text": ""}]));
    }

    #[test]
    fn limits_and_provider_errors_end_the_stream() {
        let mut translator = StreamTranslator::default();
        let too_many = delta(json!({"tool_calls": [{"index": TOOL_CALLS_MAX, "function": {"name": "x"}}]}));
        assert_eq!(translator.event(&too_many), Err(StreamFault::TooLarge));
        let huge = delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "x".repeat(HELD_BYTES_MAX + 1)}}]}));
        assert_eq!(StreamTranslator::default().event(&huge), Err(StreamFault::TooLarge));
        let mut failed = StreamTranslator::default();
        assert_eq!(failed.event(&json!({"error": {"code": 502, "message": "upstream died"}})), Err(StreamFault::Provider));
        assert_eq!(failed.error().unwrap()["message"], "upstream died");
    }
}
