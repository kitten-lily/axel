//! One Gemini call answered by Nous: translated to chat completions, sent,
//! and the answer translated back (ADR 0018).
//!
//! A `streamGenerateContent` call streams: Nous's events are translated as
//! they arrive ([`crate::gemini_stream`]), so text and reasoning reach the
//! harness token by token. A `generateContent` call, and any error, is
//! answered whole.

use std::time::{Duration, Instant};

use axel_store::ModelProvider;
use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use serde_json::Value;

use crate::analyze::Analysis;
use crate::gemini;
use crate::nous::{self, NousKey, model_for_nous};
use crate::observe::Usage;
use crate::gemini_stream::{StreamFault, StreamTranslator};
use crate::record::{Failure, ProxyBody, Recording};
use crate::route::{Endpoint, Side};
use crate::server::Shared;
use crate::upstream::{CHAT_COMPLETIONS_PATH, Credential, Upstream};

/// The longest one model call may take, answer included. A high-effort turn
/// writing a large file runs a few minutes; ten is past that, and ends a
/// call whose provider stalled.
const CALL_TIMEOUT_MS: u64 = 600_000;
/// The largest answer read: 65,536 output tokens are under 1 MiB of JSON.
const ANSWER_BYTES_MAX: usize = 32 * 1024 * 1024;
/// Calls per request: the one asked for, and one with the fallback model
/// when the organization refuses the first by policy.
const ATTEMPTS_MAX: u32 = 2;

/// What Nous answered: a stream on its way, or a whole answer.
enum Reply {
    Streaming(Incoming),
    Whole(Answer),
}

/// What Nous answered whole: its status and body.
struct Answer {
    status: StatusCode,
    body: Value,
    bytes: u64,
}

/// Answer `body`, a Gemini call for `model`, from the session's chat upstream.
pub(crate) async fn serve(shared: &Shared, endpoint: Endpoint, model: &str, body: &Bytes, started: Instant) -> Response<ProxyBody> {
    assert_eq!(endpoint.side(), Side::Gemini);
    let (Some(chat), Credential::Nous(key)) = (&shared.upstreams.chat, &shared.upstreams.credential) else {
        unreachable!("the Gemini side is routed only when the session runs on Nous");
    };
    let Ok(call) = serde_json::from_slice::<Value>(body) else {
        return gemini_error(StatusCode::BAD_REQUEST, "the request body is not JSON");
    };
    let Some(slug) = model_for_nous(Side::Gemini, model) else {
        return gemini_error(StatusCode::NOT_FOUND, "not a model name");
    };
    let analysis = Analysis { model: Some(slug.clone()), breakdown: None };
    let recording = Recording::start(shared.sink.clone(), shared.owner(), ModelProvider::Nous, endpoint, analysis, body.len() as u64, started);

    let is_streaming = endpoint == Endpoint::GeminiStreamGenerate;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(CALL_TIMEOUT_MS);
    let mut slug = slug;
    let mut attempt = 0;
    let answer = loop {
        attempt += 1;
        assert!(attempt <= ATTEMPTS_MAX);
        let request = chat_request(&call, &slug, is_streaming);
        let answer = match open(shared, chat, key, &request, is_streaming, deadline).await {
            Ok(Reply::Streaming(body)) => return streaming(body, recording, deadline),
            Ok(Reply::Whole(answer)) => answer,
            Err(failure) => {
                recording.fail(failure);
                return gemini_error(StatusCode::BAD_GATEWAY, "Nous could not be reached");
            }
        };
        match fallback(shared, &answer, &slug) {
            Some(fallback) if attempt < ATTEMPTS_MAX => slug = fallback,
            _ => break answer,
        }
    };
    respond(endpoint, answer, recording)
}

/// The chat completions body for `call`, streaming when the harness asked
/// for a stream (with the usage as the stream's last event).
fn chat_request(call: &Value, slug: &str, is_streaming: bool) -> Value {
    let mut request = gemini::chat_request(call, slug);
    if is_streaming {
        request["stream"] = Value::Bool(true);
        request["stream_options"] = serde_json::json!({"include_usage": true});
    }
    request
}

/// A response that translates `body`, Nous's event stream, as it arrives.
fn streaming(body: Incoming, mut recording: Recording, deadline: tokio::time::Instant) -> Response<ProxyBody> {
    recording.answered(StatusCode::OK);
    let translated = TranslatedBody::new(body, recording, deadline);
    let mut response = Response::new(ProxyBody::Translated(Box::new(translated)));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    response
}

/// The model to retry with: the fallback, when Nous refused `slug` by the
/// organization's policy and the fallback is another model.
fn fallback(shared: &Shared, answer: &Answer, slug: &str) -> Option<String> {
    let is_refused_by_policy = answer.status == StatusCode::FORBIDDEN && answer.body.get("code").and_then(Value::as_str) == Some("model_blocked_by_org_policy");
    let fallback = shared.upstreams.gemini_fallback_model.as_deref()?;
    (is_refused_by_policy && fallback != slug).then(|| fallback.to_string())
}

fn respond(endpoint: Endpoint, answer: Answer, recording: Recording) -> Response<ProxyBody> {
    let usage = usage(&answer.body);
    if !answer.status.is_success() {
        let message = provider_message(&answer.body);
        recording.complete(answer.status, usage, answer.bytes, false);
        return gemini_error(answer.status, &message);
    }
    let Some(translated) = gemini::gemini_response(&answer.body) else {
        recording.complete(StatusCode::BAD_GATEWAY, usage, answer.bytes, false);
        return gemini_error(StatusCode::BAD_GATEWAY, "Nous answered without a choice");
    };
    recording.complete(answer.status, usage, answer.bytes, false);
    match endpoint {
        Endpoint::GeminiStreamGenerate => whole(StatusCode::OK, "text/event-stream", format!("data: {translated}\r\n\r\n").into_bytes()),
        Endpoint::GeminiGenerate => whole(StatusCode::OK, "application/json", translated.to_string().into_bytes()),
        other => unreachable!("{other:?} is not a Gemini endpoint"),
    }
}

/// POST `request` to `chat`'s chat completions with the owner's key. A
/// successful stream comes back as it starts; anything else is read whole
/// within [`ANSWER_BYTES_MAX`], all before `deadline`.
async fn open(shared: &Shared, chat: &Upstream, key: &NousKey, request: &Value, is_streaming: bool, deadline: tokio::time::Instant) -> Result<Reply, Failure> {
    let mut outgoing = Request::new(Full::new(Bytes::from(request.to_string())));
    *outgoing.method_mut() = Method::POST;
    *outgoing.uri_mut() = chat.uri_for(CHAT_COMPLETIONS_PATH, None);
    let headers = outgoing.headers_mut();
    headers.insert(header::HOST, chat.host());
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let accept = if is_streaming { "text/event-stream" } else { "application/json" };
    headers.insert(header::ACCEPT, HeaderValue::from_static(accept));
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers.insert(header::AUTHORIZATION, key.bearer().clone());
    headers.insert(header::USER_AGENT, nous::user_agent());
    let call = async {
        let response = shared.client.request(outgoing).await.map_err(|e| if e.is_connect() { Failure::Connect } else { Failure::Request })?;
        let status = response.status();
        if is_streaming && status.is_success() {
            return Ok(Reply::Streaming(response.into_body()));
        }
        let collected = Limited::new(response.into_body(), ANSWER_BYTES_MAX).collect().await.map_err(|_| Failure::Stream)?;
        let bytes = collected.to_bytes();
        // A non-JSON answer (a proxy's HTML 502) keeps its status; its body says nothing usable.
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok(Reply::Whole(Answer { status, body, bytes: bytes.len() as u64 }))
    };
    tokio::time::timeout_at(deadline, call).await.unwrap_or(Err(Failure::Stream))
}

/// The row's usage, from a chat completions answer.
fn usage(body: &Value) -> Usage {
    let count = |pointer: &str| body.pointer(pointer).and_then(Value::as_u64);
    let cached = count("/usage/prompt_tokens_details/cached_tokens");
    let prompt = count("/usage/prompt_tokens");
    Usage {
        model: body.get("model").and_then(Value::as_str).and_then(crate::analyze::clean_model),
        // The row counts uncached input; chat completions counts it all.
        input_tokens: prompt.map(|p| p.saturating_sub(cached.unwrap_or(0))),
        output_tokens: count("/usage/completion_tokens"),
        cache_read_tokens: cached,
        cache_write_tokens: count("/usage/prompt_tokens_details/cache_write_tokens"),
        reasoning_tokens: count("/usage/completion_tokens_details/reasoning_tokens"),
        stop_reason: body.pointer("/choices/0/finish_reason").and_then(Value::as_str).and_then(short_code),
        error_type: body.get("code").and_then(Value::as_str).and_then(short_code),
    }
}

/// Longest stop reason or error code kept: provider enums are short.
const CODE_BYTES_MAX: usize = 64;

fn short_code(code: &str) -> Option<String> {
    let is_code = !code.is_empty() && code.len() <= CODE_BYTES_MAX && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    is_code.then(|| code.to_string())
}

/// Nous's error message for `agy` to show, bounded; never the request.
fn provider_message(body: &Value) -> String {
    let message = body.pointer("/error/message").or_else(|| body.get("message")).and_then(Value::as_str);
    let message = message.unwrap_or("Nous refused the call");
    message.chars().take(MESSAGE_CHARS_MAX).collect()
}

/// Longest provider message relayed to the harness.
const MESSAGE_CHARS_MAX: usize = 500;

fn gemini_error(status: StatusCode, message: &str) -> Response<ProxyBody> {
    whole(status, "application/json", gemini::error_body(status.as_u16(), message).to_string().into_bytes())
}

fn whole(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Response<ProxyBody> {
    let mut response = Response::new(ProxyBody::Whole(Some(Bytes::from(body))));
    *response.status_mut() = status;
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

/// The longest event line held while it arrives: one event carries at most
/// one delta, and a tool call's arguments come in pieces, so 4 MiB is far
/// past a real one.
const EVENT_LINE_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Nous's event stream, sent on as Gemini chunks while it arrives.
pub(crate) struct TranslatedBody {
    inner: Incoming,
    /// The event line being received.
    line: Vec<u8>,
    translator: StreamTranslator,
    /// Chunks translated, not yet sent.
    ready: std::collections::VecDeque<Bytes>,
    /// `None` once the final row is written: the stream is over.
    recording: Option<Recording>,
    response_bytes: u64,
    deadline: std::pin::Pin<Box<tokio::time::Sleep>>,
}

impl TranslatedBody {
    fn new(inner: Incoming, recording: Recording, deadline: tokio::time::Instant) -> TranslatedBody {
        TranslatedBody {
            inner,
            line: Vec::new(),
            translator: StreamTranslator::default(),
            ready: std::collections::VecDeque::new(),
            recording: Some(recording),
            response_bytes: 0,
            deadline: Box::pin(tokio::time::sleep_until(deadline)),
        }
    }

    pub(crate) fn poll(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        use std::task::Poll;
        loop {
            if let Some(chunk) = self.ready.pop_front() {
                return Poll::Ready(Some(Ok(Frame::data(chunk))));
            }
            if self.recording.is_none() {
                return Poll::Ready(None);
            }
            if self.deadline.as_mut().poll(cx).is_ready() {
                self.end_with_fault(Failure::Stream, "Nous took longer than the proxy allows");
                continue;
            }
            match std::pin::Pin::new(&mut self.inner).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref() {
                        self.response_bytes = self.response_bytes.saturating_add(data.len() as u64);
                        self.feed(data);
                    }
                }
                Poll::Ready(Some(Err(_))) => self.end_with_fault(Failure::Stream, "the stream from Nous broke"),
                Poll::Ready(None) => self.end(),
            }
        }
    }

    pub(crate) fn is_end_stream(&self) -> bool {
        self.recording.is_none() && self.ready.is_empty()
    }

    /// Split `data` into event lines and translate each complete one.
    fn feed(&mut self, data: &[u8]) {
        for piece in data.split_inclusive(|byte| *byte == b'\n') {
            if self.recording.is_none() {
                return;
            }
            self.line.extend_from_slice(piece);
            if self.line.len() > EVENT_LINE_BYTES_MAX {
                self.end_with_fault(Failure::Stream, "an event from Nous was larger than the proxy allows");
                return;
            }
            if self.line.ends_with(b"\n") {
                let line = std::mem::take(&mut self.line);
                self.on_line(&line);
            }
        }
    }

    fn on_line(&mut self, line: &[u8]) {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        // Blank lines end events; `:` lines are keep-alives; `[DONE]` is the end.
        let Some(data) = line.strip_prefix(b"data:") else { return };
        let data = data.strip_prefix(b" ").unwrap_or(data);
        if data == b"[DONE]" {
            return;
        }
        let Ok(event) = serde_json::from_slice::<Value>(data) else { return };
        match self.translator.event(&event) {
            Ok(Some(chunk)) => self.send(&chunk),
            Ok(None) => {}
            Err(StreamFault::TooLarge) => self.end_with_fault(Failure::Stream, "the answer from Nous was larger than the proxy allows"),
            Err(StreamFault::Provider) => self.end_with_provider_error(),
        }
    }

    fn send(&mut self, chunk: &Value) {
        if let Some(recording) = self.recording.as_mut() {
            recording.first_byte();
        }
        self.ready.push_back(Bytes::from(format!("data: {chunk}\r\n\r\n")));
    }

    /// Nous's stream ended: the held calls and the usage go out last.
    fn end(&mut self) {
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.on_line(&line);
        }
        let Some(recording) = self.recording.take() else { return };
        let last = self.translator.finish();
        self.ready.push_back(Bytes::from(format!("data: {last}\r\n\r\n")));
        recording.complete(StatusCode::OK, usage(&self.translator.as_chat_answer()), self.response_bytes, true);
    }

    /// The answer can't be completed: the harness gets a Gemini error event
    /// in place of the last chunk, and the row says why.
    fn end_with_fault(&mut self, failure: Failure, message: &str) {
        let Some(recording) = self.recording.take() else { return };
        let error = gemini::error_body(StatusCode::BAD_GATEWAY.as_u16(), message);
        self.ready.push_back(Bytes::from(format!("data: {error}\r\n\r\n")));
        recording.fail(failure);
    }

    fn end_with_provider_error(&mut self) {
        let Some(recording) = self.recording.take() else { return };
        let detail = self.translator.error().cloned().unwrap_or(Value::Null);
        let message = provider_message(&serde_json::json!({ "error": detail }));
        let error = gemini::error_body(StatusCode::BAD_GATEWAY.as_u16(), &message);
        self.ready.push_back(Bytes::from(format!("data: {error}\r\n\r\n")));
        recording.complete(StatusCode::BAD_GATEWAY, usage(&self.translator.as_chat_answer()), self.response_bytes, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn usage_counts_uncached_input_like_every_other_row() {
        let usage = usage(&json!({
            "model": "google/gemini-4-carbon",
            "choices": [{"finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 60}, "completion_tokens_details": {"reasoning_tokens": 5}},
        }));
        assert_eq!(usage.model.as_deref(), Some("google/gemini-4-carbon"));
        assert_eq!((usage.input_tokens, usage.cache_read_tokens, usage.output_tokens, usage.reasoning_tokens), (Some(40), Some(60), Some(7), Some(5)));
        assert_eq!(usage.stop_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn provider_text_is_bounded_and_codes_are_plain() {
        assert_eq!(provider_message(&json!({"message": "x".repeat(2000)})).len(), MESSAGE_CHARS_MAX);
        assert_eq!(provider_message(&Value::Null), "Nous refused the call");
        assert_eq!(short_code("model_blocked_by_org_policy").as_deref(), Some("model_blocked_by_org_policy"));
        assert_eq!(short_code("<script>"), None);
    }
}
