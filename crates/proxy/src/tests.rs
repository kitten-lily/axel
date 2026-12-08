//! The proxy end to end, against a fake provider on loopback over plain HTTP
//! (reachable only through the test-only constructor).

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axel_store::{ContextKind, ModelProvider, ModelRequest, RequestOutcome};
use bytes::Bytes;
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::upstream::{Credential, Upstream, Upstreams};
use crate::{OpenAiUpstream, Provider, Proxy, ProxyConfig, RequestSink};

/// Values that must never reach the sink.
const TOKEN: &str = "sk-ant-oat01-TOKEN-NEVER-STORED";
const ACCOUNT: &str = "ACCOUNT-NEVER-STORED";
const PROMPT: &str = "PROMPT-TEXT-NEVER-STORED";
const TOOL_OUTPUT: &str = "TOOL-OUTPUT-NEVER-STORED";
const REPLY_TEXT: &str = "REPLY-TEXT-NEVER-STORED";
/// How long a test waits for something that should take milliseconds.
const WAIT_MS: u64 = 5_000;

#[derive(Default)]
struct Sink {
    rows: Mutex<Vec<ModelRequest>>,
}

impl RequestSink for Sink {
    fn record(&self, request: &ModelRequest) {
        self.rows.lock().unwrap().push(request.clone());
    }
}

impl Sink {
    fn rows(&self) -> Vec<ModelRequest> {
        self.rows.lock().unwrap().clone()
    }

    /// Wait until `n` rows are in.
    async fn wait_for(&self, n: usize) -> Vec<ModelRequest> {
        for _ in 0..WAIT_MS / 10 {
            if self.rows.lock().unwrap().len() >= n {
                return self.rows();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected {n} rows, got {:?}", self.rows());
    }
}

/// What the fake provider saw.
#[derive(Clone, Debug)]
struct Seen {
    method: Method,
    path_and_query: String,
    headers: HeaderMap,
    body: Bytes,
}

/// What the fake provider answers: a status, a content type and chunks sent
/// one by one; with `gate`, the chunks after the first wait for a signal.
#[derive(Clone)]
struct Canned {
    status: StatusCode,
    content_type: &'static str,
    chunks: Vec<Bytes>,
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl Canned {
    fn sse(chunks: &[&str]) -> Canned {
        Canned { status: StatusCode::OK, content_type: "text/event-stream", chunks: chunks.iter().map(|c| Bytes::from(c.to_string())).collect(), gate: None }
    }
}

struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// A response body fed by a channel, so chunks arrive when the test says.
struct ChannelBody(mpsc::Receiver<Bytes>);

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;
    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx).map(|c| c.map(|b| Ok(Frame::data(b))))
    }
}

async fn fake_provider(base_path: &str, canned: Canned) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{base_path}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let seen_by_server = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            let (seen, canned) = (seen_by_server.clone(), canned.clone());
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                    let (seen, canned) = (seen.clone(), canned.clone());
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body.collect().await.unwrap().to_bytes();
                        let path_and_query = parts.uri.path_and_query().unwrap().to_string();
                        seen.lock().unwrap().push(Seen { method: parts.method, path_and_query, headers: parts.headers, body });
                        let (tx, rx) = mpsc::channel(16);
                        tokio::spawn(async move {
                            for (i, chunk) in canned.chunks.into_iter().enumerate() {
                                if i == 1 && let Some(gate) = &canned.gate {
                                    gate.notified().await;
                                }
                                if tx.send(chunk).await.is_err() {
                                    return;
                                }
                            }
                        });
                        let mut response = Response::builder().status(canned.status);
                        // ChatGPT's Codex backend streams with no content type at all.
                        if !canned.content_type.is_empty() {
                            response = response.header("content-type", canned.content_type);
                        }
                        let response = response.body(ChannelBody(rx)).unwrap();
                        Ok::<_, std::convert::Infallible>(response)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
            });
        }
    });
    Fake { url, seen }
}

fn config() -> ProxyConfig {
    ProxyConfig { session_id: "S1".into(), thread_id: "T1".into(), agent_pubkey: "PK1".into(), provider: native(None) }
}

fn native(anthropic_upstream: Option<&str>) -> Provider {
    Provider::Native { anthropic_upstream: anthropic_upstream.map(String::from), openai_upstream: OpenAiUpstream::ChatGpt }
}

async fn proxy_to(fake: &Fake, sink: &Arc<Sink>) -> Proxy {
    let upstreams = Upstreams {
        anthropic: Upstream::plain_for_test(&fake.url),
        anthropic_provider: ModelProvider::Anthropic,
        openai: Upstream::plain_for_test(&fake.url),
        openai_provider: ModelProvider::ChatGpt,
        chat: None,
        credential: Credential::PassThrough,
        gemini_fallback_model: None,
    };
    Proxy::start_for_test(config(), upstreams, sink.clone()).await.unwrap()
}

type Sender = hyper::client::conn::http1::SendRequest<Full<Bytes>>;

async fn connect(port: u16) -> Sender {
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(connection);
    sender
}

fn request(proxy: &Proxy, method: Method, path: &str, body: &str) -> Request<Full<Bytes>> {
    Request::builder()
        .method(method)
        .uri(format!("/{}/{path}", proxy.secret()))
        .header("host", format!("127.0.0.1:{}", proxy.port()))
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("x-api-key", TOKEN)
        .header("chatgpt-account-id", ACCOUNT)
        .header("cookie", format!("session={TOKEN}"))
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

async fn send(proxy: &Proxy, request: Request<Full<Bytes>>) -> (StatusCode, Bytes) {
    let mut sender = connect(proxy.port()).await;
    let response = sender.send_request(request).await.unwrap();
    let status = response.status();
    (status, response.into_body().collect().await.unwrap().to_bytes())
}

/// Every row, as text: what the store would hold.
fn assert_nothing_secret(rows: &[ModelRequest]) {
    let text = serde_json::to_string(rows).unwrap() + &format!("{rows:?}");
    for secret in [TOKEN, ACCOUNT, PROMPT, TOOL_OUTPUT, REPLY_TEXT, "Bearer", "session="] {
        assert!(!text.contains(secret), "{secret} reached the sink");
    }
}

fn anthropic_body() -> String {
    serde_json::json!({
        "model": "claude-opus-5-5",
        "stream": true,
        "system": [{"type": "text", "text": "You are Claude Code."}],
        "tools": [{"name": "Bash", "description": "Run a command", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": PROMPT}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": "ls"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu1", "content": TOOL_OUTPUT}]}
        ]
    })
    .to_string()
}

const ANTHROPIC_EVENTS: [&str; 3] = [
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-5-5-20261101\",\"usage\":{\"input_tokens\":4,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":26000,\"output_tokens\":1}}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"REPLY-TEXT-NEVER-STORED\"}}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
];

#[tokio::test]
async fn an_anthropic_stream_passes_through_unchanged_and_is_recorded() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    proxy.set_turn(Some(3));
    let body = anthropic_body();
    let (status, received) = send(&proxy, request(&proxy, Method::POST, "anthropic/v1/messages?beta=true", &body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(received, ANTHROPIC_EVENTS.concat().as_bytes(), "byte for byte");

    let seen = fake.seen.lock().unwrap()[0].clone();
    assert_eq!((seen.method, seen.path_and_query.as_str()), (Method::POST, "/v1/messages?beta=true"));
    assert_eq!(seen.body, body.as_bytes(), "the body goes up unchanged");
    assert_eq!(seen.headers["host"], fake.url.trim_start_matches("http://"));
    assert_eq!(seen.headers["accept-encoding"], "identity");
    assert_eq!(seen.headers["authorization"], format!("Bearer {TOKEN}").as_str(), "credentials are forwarded");
    assert_eq!(seen.headers["anthropic-version"], "2023-06-01");

    let rows = sink.wait_for(2).await;
    let (start, end) = (&rows[0], &rows[1]);
    assert_eq!(start.id, end.id);
    assert_eq!(start.outcome, RequestOutcome::InFlight);
    assert_eq!((start.model.as_deref(), start.turn), (Some("claude-opus-5-5"), Some(3)));
    assert_eq!(end.outcome, RequestOutcome::Completed);
    assert_eq!((end.provider, end.endpoint.as_str(), end.http_status, end.streamed), (ModelProvider::Anthropic, "/v1/messages", Some(200), true));
    assert_eq!(end.model.as_deref(), Some("claude-opus-5-5-20261101"));
    assert_eq!((end.input_tokens, end.cache_write_tokens, end.cache_read_tokens, end.output_tokens), (Some(4), Some(100), Some(26_000), Some(7)));
    assert_eq!(end.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!((end.request_bytes, end.response_bytes), (body.len() as u64, ANTHROPIC_EVENTS.concat().len() as u64));
    assert!(end.first_byte_ms.is_some() && end.duration_ms.is_some() && end.error.is_none());
    let breakdown = end.breakdown.as_ref().unwrap();
    assert_eq!((breakdown.messages, breakdown.tools), (3, 1));
    for kind in [ContextKind::System, ContextKind::ToolDefinition, ContextKind::UserText, ContextKind::ToolCall, ContextKind::ToolResult] {
        assert!(breakdown.parts.iter().any(|p| p.kind == kind), "{kind:?}");
    }
    assert!(breakdown.parts.iter().any(|p| p.kind == ContextKind::ToolResult && p.label == "Bash"));
    assert_nothing_secret(&rows);
}

const OPENAI_EVENTS: [&str; 2] = [
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-5.5-codex\",\"status\":\"in_progress\"}}\n\n",
    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"REPLY-TEXT-NEVER-STORED\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-5.5-codex\",\"status\":\"completed\",\"usage\":{\"input_tokens\":9000,\"input_tokens_details\":{\"cached_tokens\":8000},\"output_tokens\":40,\"output_tokens_details\":{\"reasoning_tokens\":16}}}}\n\n",
];

#[tokio::test]
async fn an_openai_stream_passes_through_unchanged_and_is_recorded() {
    let fake = fake_provider("/backend-api/codex", Canned::sse(&OPENAI_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let body = serde_json::json!({
        "model": "gpt-5.5-codex",
        "instructions": "You are Codex.",
        "tools": [{"type": "function", "name": "shell", "parameters": {}}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": PROMPT}]},
            {"type": "function_call", "name": "shell", "call_id": "c1", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": TOOL_OUTPUT}
        ],
        "stream": true
    })
    .to_string();
    let (status, received) = send(&proxy, request(&proxy, Method::POST, "openai/responses", &body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(received, OPENAI_EVENTS.concat().as_bytes());
    let (models_status, _) = send(&proxy, request(&proxy, Method::GET, "openai/models?client_version=0.99.0", "")).await;
    assert_eq!(models_status, StatusCode::OK);

    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(seen[0].path_and_query, "/backend-api/codex/responses");
    assert_eq!(seen[0].headers["chatgpt-account-id"], ACCOUNT);
    assert_eq!(seen[1].path_and_query, "/backend-api/codex/models?client_version=0.99.0");
    let rows = sink.wait_for(4).await;
    let end = rows.iter().find(|r| r.endpoint == "/responses" && r.outcome != RequestOutcome::InFlight).unwrap();
    assert_eq!(end.provider, ModelProvider::ChatGpt);
    assert_eq!(end.turn, None);
    assert_eq!((end.input_tokens, end.cache_read_tokens, end.output_tokens, end.reasoning_tokens), (Some(1000), Some(8000), Some(40), Some(16)));
    assert_eq!(end.stop_reason.as_deref(), Some("completed"));
    let breakdown = end.breakdown.as_ref().unwrap();
    assert!(breakdown.parts.iter().any(|p| p.kind == ContextKind::ToolResult && p.label == "shell"));
    let models = rows.iter().find(|r| r.endpoint == "/models" && r.outcome == RequestOutcome::Completed).unwrap();
    assert!(models.breakdown.is_none() && models.input_tokens.is_none());
    assert_nothing_secret(&rows);
}

#[tokio::test]
async fn the_response_streams_as_it_arrives() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let canned = Canned { gate: Some(gate.clone()), ..Canned::sse(&ANTHROPIC_EVENTS) };
    let fake = fake_provider("", canned).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let mut sender = connect(proxy.port()).await;
    let response = sender.send_request(request(&proxy, Method::POST, "anthropic/v1/messages", &anthropic_body())).await.unwrap();
    let mut body = response.into_body();
    // The provider holds the rest back until the first event has reached us.
    let first = tokio::time::timeout(Duration::from_millis(WAIT_MS), body.frame()).await.expect("the first event arrives alone").unwrap().unwrap();
    assert_eq!(first.into_data().unwrap(), ANTHROPIC_EVENTS[0].as_bytes());
    gate.notify_one();
    let rest = body.collect().await.unwrap().to_bytes();
    assert_eq!(rest, ANTHROPIC_EVENTS[1..].concat().as_bytes());
}

#[tokio::test]
async fn a_harness_that_hangs_up_mid_stream_is_recorded_as_cancelled() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let canned = Canned { gate: Some(gate), ..Canned::sse(&ANTHROPIC_EVENTS) };
    let fake = fake_provider("", canned).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let mut sender = connect(proxy.port()).await;
    let response = sender.send_request(request(&proxy, Method::POST, "anthropic/v1/messages", &anthropic_body())).await.unwrap();
    let mut body = response.into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);
    drop(sender);
    let rows = sink.wait_for(2).await;
    assert_eq!(rows[1].outcome, RequestOutcome::Cancelled);
    assert_eq!(rows[1].input_tokens, Some(4), "what was seen before the hang-up is kept");
}

#[tokio::test]
async fn a_stream_without_a_content_type_that_the_harness_leaves_after_its_last_event_is_complete() {
    // Codex stops reading at `response.completed`, before the body's end.
    let gate = Arc::new(tokio::sync::Notify::new());
    let canned = Canned { content_type: "", gate: Some(gate), ..Canned::sse(&[&OPENAI_EVENTS.concat(), "\n"]) };
    let fake = fake_provider("", canned).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let mut sender = connect(proxy.port()).await;
    let response = sender.send_request(request(&proxy, Method::POST, "openai/responses", "{\"model\":\"gpt-5.5-codex\"}")).await.unwrap();
    let mut body = response.into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);
    drop(sender);
    let rows = sink.wait_for(2).await;
    assert_eq!((rows[1].outcome, rows[1].streamed, rows[1].output_tokens), (RequestOutcome::Completed, true, Some(40)));
    assert_eq!(rows[1].error, None);
}

#[tokio::test]
async fn provider_errors_and_unreachable_providers_are_recorded() {
    let canned = Canned { status: StatusCode::TOO_MANY_REQUESTS, content_type: "application/json", chunks: vec![Bytes::from_static(br#"{"type":"error","error":{"type":"rate_limit_error","message":"PROMPT-TEXT-NEVER-STORED"}}"#)], gate: None };
    let fake = fake_provider("", canned).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let (status, _) = send(&proxy, request(&proxy, Method::POST, "anthropic/v1/messages", &anthropic_body())).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let rows = sink.wait_for(2).await;
    assert_eq!(rows[1].outcome, RequestOutcome::HttpError);
    assert_eq!(rows[1].error.as_deref(), Some("the provider answered 429 (rate_limit_error)"));
    assert_nothing_secret(&rows);

    // A port nothing listens on.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = Fake { url: format!("http://{}", closed.local_addr().unwrap()), seen: Arc::default() };
    drop(closed);
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&dead, &sink).await;
    let (status, _) = send(&proxy, request(&proxy, Method::POST, "anthropic/v1/messages", &anthropic_body())).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let rows = sink.wait_for(2).await;
    assert_eq!((rows[1].outcome, rows[1].error.as_deref()), (RequestOutcome::Failed, Some("could not connect to the provider")));
}

/// Send raw bytes and read the status line of the answer (or nothing, if
/// the proxy closed the connection).
async fn raw(port: u16, what: &str, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    let read = tokio::time::timeout(Duration::from_millis(WAIT_MS), stream.read_to_end(&mut answer)).await;
    assert!(read.is_ok(), "{what}: the proxy answers and closes");
    String::from_utf8_lossy(&answer).lines().next().unwrap_or("").to_string()
}

#[tokio::test]
async fn requests_the_proxy_refuses_never_reach_the_provider() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let (port, secret) = (proxy.port(), proxy.secret().to_string());
    let host = format!("127.0.0.1:{port}");
    let post = |path: &str, extra: &str| format!("POST {path} HTTP/1.1\r\nHost: {host}\r\n{extra}Content-Length: 2\r\nConnection: close\r\n\r\n{{}}");
    let wrong_secret = "0".repeat(64);
    let cases: Vec<(&str, String, &str)> = vec![
        ("wrong secret", post(&format!("/{wrong_secret}/anthropic/v1/messages"), ""), "404"),
        ("no secret", post("/anthropic/v1/messages", ""), "404"),
        ("secret prefix only", post(&format!("/{}/anthropic/v1/messages", &secret[..32]), ""), "404"),
        ("outside the allowlist", post(&format!("/{secret}/anthropic/v1/complete"), ""), "404"),
        ("path traversal", post(&format!("/{secret}/anthropic/v1/messages/../../admin"), ""), "404"),
        ("other side's path", post(&format!("/{secret}/openai/v1/messages"), ""), "404"),
        ("wrong method", format!("DELETE /{secret}/anthropic/v1/messages HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"), "405"),
        ("Origin", post(&format!("/{secret}/anthropic/v1/messages"), "Origin: https://evil.example\r\n"), "403"),
        ("Origin null", post(&format!("/{secret}/anthropic/v1/messages"), "Origin: null\r\n"), "403"),
        ("foreign Host", post(&format!("/{secret}/anthropic/v1/messages"), "").replace(&host, "evil.example"), "403"),
        ("rebinding Host", post(&format!("/{secret}/anthropic/v1/messages"), "").replace(&host, &format!("evil.example:{port}")), "403"),
        ("absolute URI", post(&format!("http://api.anthropic.com/{secret}/anthropic/v1/messages"), ""), "400"),
        ("CONNECT", "CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\nConnection: close\r\n\r\n".to_string(), "405"),
        (
            "oversized body",
            format!("POST /{secret}/anthropic/v1/messages HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", 32 * 1024 * 1024 + 1),
            "413",
        ),
    ];
    for (what, request, status) in cases {
        let line = raw(port, what, request.as_bytes()).await;
        assert!(line.starts_with(&format!("HTTP/1.1 {status}")), "{what}: {line:?}");
    }
    assert!(fake.seen.lock().unwrap().is_empty(), "no refused request reached the provider");
    assert!(sink.rows().is_empty(), "refusals are not recorded");
}

#[tokio::test]
async fn a_chunked_body_past_the_limit_is_refused_while_it_streams() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    let head = format!("POST /{}/anthropic/v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nTransfer-Encoding: chunked\r\n\r\n", proxy.secret(), proxy.port());
    stream.write_all(head.as_bytes()).await.unwrap();
    let chunk = vec![b'a'; 1024 * 1024];
    let mut chunk_frame = format!("{:x}\r\n", chunk.len()).into_bytes();
    chunk_frame.extend_from_slice(&chunk);
    chunk_frame.extend_from_slice(b"\r\n");
    for _ in 0..33 {
        // The proxy may close as soon as it has seen enough.
        if stream.write_all(&chunk_frame).await.is_err() {
            break;
        }
    }
    let mut answer = vec![0u8; 64];
    let n = tokio::time::timeout(Duration::from_millis(WAIT_MS), stream.read(&mut answer)).await.unwrap().unwrap_or(0);
    assert!(String::from_utf8_lossy(&answer[..n]).starts_with("HTTP/1.1 413"));
    assert!(fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn connections_past_the_limit_are_closed() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let mut open = Vec::new();
    for _ in 0..crate::server::CONNECTIONS_MAX {
        open.push(TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap());
    }
    let mut one_more = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_millis(WAIT_MS), one_more.read(&mut byte)).await.expect("closed, not left waiting");
    assert!(matches!(read, Ok(0) | Err(_)), "the connection past the limit is closed");
    // A slot freed is a slot served.
    drop(open.pop());
    for attempt in 0.. {
        let mut stream = TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
        let get = format!("GET /{}/anthropic/v1/models HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", proxy.secret(), proxy.port());
        stream.write_all(get.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_millis(WAIT_MS), stream.read_to_end(&mut answer)).await;
        if answer.starts_with(b"HTTP/1.1 200") {
            break;
        }
        assert!(attempt < 100, "a freed slot is served again");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_plain_http_upstream_is_refused_at_start() {
    let sink: Arc<dyn RequestSink> = Arc::new(Sink::default());
    let mut config = config();
    config.provider = native(Some("http://127.0.0.1:8080"));
    assert!(Proxy::start(config.clone(), sink.clone()).await.is_err());
    config.provider = native(Some("https://gateway.example/anthropic"));
    let proxy = Proxy::start(config, sink).await.unwrap();
    let url = proxy.anthropic_base_url();
    assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/anthropic"));
    assert!(proxy.openai_base_url().ends_with("/openai"));
    proxy.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_the_listener() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    let port = proxy.port();
    proxy.shutdown().await;
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
}

// ---------------------------------------------------------------------------
// Nous: the owner's key instead of the harness's, and Gemini translated
// ---------------------------------------------------------------------------

const NOUS_KEY: &str = "sk-nous-OWNERS-KEY";

/// A proxy on Nous whose every side is the fake provider.
async fn nous_proxy_to(fake: &Fake, sink: &Arc<Sink>, fallback: Option<&str>) -> Proxy {
    let upstreams = Upstreams {
        anthropic: Upstream::plain_for_test(&fake.url),
        anthropic_provider: ModelProvider::Nous,
        openai: Upstream::plain_for_test(&fake.url),
        openai_provider: ModelProvider::Nous,
        chat: Some(Upstream::plain_for_test(&fake.url)),
        credential: Credential::Nous(crate::NousKey::new(NOUS_KEY).unwrap()),
        gemini_fallback_model: fallback.map(String::from),
    };
    Proxy::start_for_test(config(), upstreams, sink.clone()).await.unwrap()
}

#[tokio::test]
async fn on_nous_the_owners_key_replaces_every_credential_and_the_model_is_renamed() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, None).await;
    let (status, _) = send(&proxy, request(&proxy, Method::POST, "anthropic/v1/messages", &anthropic_body())).await;
    assert_eq!(status, StatusCode::OK);

    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let headers = &seen[0].headers;
    assert_eq!(headers["authorization"], format!("Bearer {NOUS_KEY}").as_str());
    for dropped in ["x-api-key", "chatgpt-account-id", "cookie"] {
        assert!(!headers.contains_key(dropped), "{dropped} reached Nous");
    }
    let all_headers = format!("{headers:?}");
    assert!(!all_headers.contains(TOKEN) && !all_headers.contains(ACCOUNT), "the harness's credentials stay home");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    let body: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(body["model"], "anthropic/claude-opus-5.5");
    assert_eq!(body["messages"][0]["content"][0]["text"], PROMPT, "the rest of the body as sent");

    let rows = sink.wait_for(2).await;
    assert_eq!(rows[1].provider, ModelProvider::Nous);
    assert_eq!(rows[1].outcome, RequestOutcome::Completed);
    assert_nothing_secret(&rows);
    assert!(!serde_json::to_string(&rows).unwrap().contains(NOUS_KEY), "the owner's key never reaches a row");
}

#[tokio::test]
async fn on_nous_a_body_without_a_model_is_refused_before_it_is_billed() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, None).await;
    for body in [r#"{"messages":[]}"#, "not json", r#"{"model":"gpt-5.5"}"#] {
        let (status, _) = send(&proxy, request(&proxy, Method::POST, "anthropic/v1/messages", body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert!(fake.seen.lock().unwrap().is_empty(), "nothing reached Nous");
}

#[tokio::test]
async fn off_nous_there_is_no_gemini_side() {
    let fake = fake_provider("", Canned::sse(&ANTHROPIC_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = proxy_to(&fake, &sink).await;
    assert_eq!(proxy.gemini_base_url(), None);
    let (status, _) = send(&proxy, request(&proxy, Method::POST, "gemini/v1beta/models/gemini-4-carbon:generateContent", "{}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(fake.seen.lock().unwrap().is_empty());
}

fn chat_answer(status: StatusCode, body: serde_json::Value) -> Canned {
    Canned { status, content_type: "application/json", chunks: vec![Bytes::from(body.to_string())], gate: None }
}

fn gemini_call() -> String {
    serde_json::json!({
        "systemInstruction": {"parts": [{"text": "You are agy."}]},
        "contents": [{"role": "user", "parts": [{"text": PROMPT}]}],
        "tools": [{"functionDeclarations": [{"name": "read_file", "parametersJsonSchema": {"type": "object"}}]}],
        "generationConfig": {"maxOutputTokens": 1000, "thinkingConfig": {"thinkingLevel": "HIGH"}},
    })
    .to_string()
}

/// What Nous streams for one text delta and one tool call, split the way it
/// splits them, with keep-alive comments between.
const CHAT_EVENTS: [&str; 5] = [
    ": OPENROUTER PROCESSING\n\ndata: {\"model\":\"google/gemini-4-carbon\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"REPLY-TEXT-NEVER-STORED\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"Pa\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{\"tool_ca",
    "lls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\"a\\\"}\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":9,\"prompt_tokens_details\":{\"cached_tokens\":20}}}\n\ndata: [DONE]\n\n",
];

#[tokio::test]
async fn a_streamed_gemini_call_streams_back_translated() {
    let fake = fake_provider("", Canned::sse(&CHAT_EVENTS)).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, None).await;
    assert!(proxy.gemini_base_url().unwrap().ends_with("/gemini"));
    let mut call = request(&proxy, Method::POST, "gemini/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse", &gemini_call());
    call.headers_mut().insert("x-goog-api-key", TOKEN.parse().unwrap());
    let (status, body) = send(&proxy, call).await;
    assert_eq!(status, StatusCode::OK);

    let chunks: Vec<serde_json::Value> = std::str::from_utf8(&body)
        .unwrap()
        .split("\r\n\r\n")
        .filter(|event| !event.is_empty())
        .map(|event| serde_json::from_str(event.strip_prefix("data: ").unwrap()).unwrap())
        .collect();
    assert_eq!(chunks.len(), 2, "the text as it came, then the call whole: {chunks:?}");
    assert_eq!(chunks[0]["candidates"][0]["content"]["parts"][0]["text"], REPLY_TEXT);
    let call = &chunks[1]["candidates"][0]["content"]["parts"][0]["functionCall"];
    assert_eq!(*call, serde_json::json!({"id": "c1", "name": "read_file", "args": {"Path": "a"}}));
    assert_eq!(chunks[1]["usageMetadata"]["promptTokenCount"], 50);

    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(seen[0].path_and_query, "/chat/completions");
    assert_eq!(seen[0].headers["authorization"], format!("Bearer {NOUS_KEY}").as_str());
    assert!(!format!("{:?}", seen[0].headers).contains(TOKEN), "the harness's placeholder key stays home");
    let sent: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!((sent["model"].as_str(), sent["stream"].as_bool()), (Some("google/gemini-4-carbon"), Some(true)));
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert_eq!(sent["messages"][1]["content"], PROMPT);

    let rows = sink.wait_for(2).await;
    let row = &rows[1];
    assert_eq!((row.provider, row.outcome, row.streamed), (ModelProvider::Nous, RequestOutcome::Completed, true));
    assert_eq!(row.endpoint, "/v1beta/models:streamGenerateContent");
    assert_eq!((row.input_tokens, row.cache_read_tokens, row.output_tokens), (Some(30), Some(20), Some(9)));
    assert!(row.first_byte_ms.is_some());
    assert_nothing_secret(&rows);
}

#[tokio::test]
async fn the_first_chunk_reaches_the_harness_before_nous_finishes() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let mut canned = Canned::sse(&CHAT_EVENTS);
    canned.gate = Some(gate.clone());
    let fake = fake_provider("", canned).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, None).await;
    let mut sender = connect(proxy.port()).await;
    let response = sender.send_request(request(&proxy, Method::POST, "gemini/v1beta/models/gemini-4-carbon:streamGenerateContent", &gemini_call())).await.unwrap();
    let mut body = response.into_body();
    // Nous holds every chunk after the first until the gate opens.
    let first = tokio::time::timeout(Duration::from_millis(WAIT_MS), body.frame()).await.expect("the first chunk streamed").unwrap().unwrap();
    assert!(std::str::from_utf8(first.data_ref().unwrap()).unwrap().contains(REPLY_TEXT));
    gate.notify_one();
    let rest = body.collect().await.unwrap().to_bytes();
    assert!(std::str::from_utf8(&rest).unwrap().contains("functionCall"));
}

#[tokio::test]
async fn a_whole_gemini_call_is_answered_whole() {
    let answer = serde_json::json!({
        "model": "google/gemini-4-carbon",
        "choices": [{"finish_reason": "stop", "message": {"content": "hi"}}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 1},
    });
    let fake = fake_provider("", chat_answer(StatusCode::OK, answer)).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, None).await;
    let (status, body) = send(&proxy, request(&proxy, Method::POST, "gemini/v1beta/models/gemini-4-carbon:generateContent", &gemini_call())).await;
    assert_eq!(status, StatusCode::OK);
    let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["candidates"][0]["content"]["parts"][0]["text"], "hi");
    let sent: serde_json::Value = serde_json::from_slice(&fake.seen.lock().unwrap()[0].body).unwrap();
    assert!(sent.get("stream").is_none(), "a whole call asks for a whole answer");
    assert!(!sink.wait_for(2).await[1].streamed);
}

#[tokio::test]
async fn a_provider_error_mid_stream_ends_it_with_a_gemini_error() {
    let events = ["data: {\"choices\":[{\"delta\":{\"content\":\"par\"}}]}\n\n", "data: {\"error\":{\"code\":502,\"message\":\"upstream died\"}}\n\n"];
    let fake = fake_provider("", Canned::sse(&events)).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, None).await;
    let (_, body) = send(&proxy, request(&proxy, Method::POST, "gemini/v1beta/models/gemini-4-carbon:streamGenerateContent", &gemini_call())).await;
    let text = std::str::from_utf8(&body).unwrap();
    assert!(text.contains("\"par\"") && text.contains("upstream died") && text.contains("UNAVAILABLE"), "{text}");
    assert_eq!(sink.wait_for(2).await[1].outcome, RequestOutcome::HttpError);
}

#[tokio::test]
async fn a_gemini_model_refused_by_policy_is_retried_once_with_the_fallback() {
    let refused = serde_json::json!({"status": 403, "message": "not permitted", "code": "model_blocked_by_org_policy"});
    let fake = fake_provider("", chat_answer(StatusCode::FORBIDDEN, refused)).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, Some("google/gemini-4-neon")).await;
    let (status, body) = send(&proxy, request(&proxy, Method::POST, "gemini/v1beta/models/gemini-3.1-flash-lite:generateContent", &gemini_call())).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "the fallback was refused too: the answer says so");
    let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["error"]["status"], "PERMISSION_DENIED");

    let models: Vec<String> = fake.seen.lock().unwrap().iter().map(|s| serde_json::from_slice::<serde_json::Value>(&s.body).unwrap()["model"].as_str().unwrap().to_string()).collect();
    assert_eq!(models, ["google/gemini-3.1-flash-lite", "google/gemini-4-neon"], "two attempts, never more");
    let rows = sink.wait_for(2).await;
    assert_eq!(rows[1].outcome, RequestOutcome::HttpError);
}

#[tokio::test]
async fn codex_namespaces_go_to_nous_flat_and_come_back_namespaced() {
    let events = [
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"name\":\"mcp__ax",
        "el__send\",\"arguments\":\"{}\",\"call_id\":\"c2\"}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"openai/gpt-5.5\",\"output\":[{\"type\":\"function_call\",\"name\":\"mcp__axel__send\"}],\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n",
    ];
    let fake = fake_provider("", Canned::sse(&events)).await;
    let sink = Arc::new(Sink::default());
    let proxy = nous_proxy_to(&fake, &sink, None).await;
    let codex = serde_json::json!({
        "model": "gpt-5.5",
        "stream": true,
        "tools": [{"type": "namespace", "name": "mcp__axel", "tools": [{"type": "function", "name": "send", "parameters": {"type": "object"}}]}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": PROMPT}]},
            {"type": "function_call", "namespace": "mcp__axel", "name": "send", "arguments": "{}", "call_id": "c1"},
            {"type": "function_call_output", "call_id": "c1", "output": TOOL_OUTPUT},
        ],
    });
    let (status, body) = send(&proxy, request(&proxy, Method::POST, "openai/responses", &codex.to_string())).await;
    assert_eq!(status, StatusCode::OK);

    let sent: serde_json::Value = serde_json::from_slice(&fake.seen.lock().unwrap()[0].body).unwrap();
    assert_eq!(sent["model"], "openai/gpt-5.5");
    assert_eq!(sent["tools"], serde_json::json!([{"type": "function", "name": "mcp__axel__send", "parameters": {"type": "object"}}]));
    assert_eq!(sent["input"][1]["name"], "mcp__axel__send");
    assert!(sent["input"][1].get("namespace").is_none());

    let text = std::str::from_utf8(&body).unwrap();
    let datas: Vec<serde_json::Value> = text.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect();
    assert_eq!(datas.len(), 2, "{text}");
    assert_eq!((datas[0]["item"]["namespace"].as_str(), datas[0]["item"]["name"].as_str()), (Some("mcp__axel"), Some("send")), "a call split across chunks is renamed whole");
    assert_eq!(datas[1]["response"]["output"][0]["namespace"], "mcp__axel");
    assert!(text.contains("event: response.completed\n"), "other lines pass as they were");

    let rows = sink.wait_for(2).await;
    assert_eq!((rows[1].outcome, rows[1].input_tokens, rows[1].output_tokens), (RequestOutcome::Completed, Some(12), Some(3)), "usage still read through the renaming");
    assert_nothing_secret(&rows);
}
