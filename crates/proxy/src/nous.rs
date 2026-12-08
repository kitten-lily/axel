//! What talking to Nous Portal changes about a request: the model's name and
//! which headers go up.
//!
//! Nous serves every provider's models under OpenRouter-style slugs
//! (`anthropic/claude-opus-5.5`, `openai/gpt-5.5`, `google/gemini-4-carbon`)
//! and refuses the names the harnesses send (`claude-opus-5-5`, `gpt-5.5`).
//! It bills one key, which the proxy adds itself: nothing the harness sends
//! about credentials or accounts reaches Nous, so only an allowlist of
//! headers is forwarded.

use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

use crate::analyze::clean_model;
use crate::namespaces::{self, NameMap};
use crate::route::Side;

/// Nous Portal's inference API root.
pub(crate) const NOUS_API_URL: &str = "https://inference-api.nousresearch.com";

/// The `User-Agent` sent to Nous. Its edge refuses a request without one
/// (403, an HTML page); the harness's own is not forwarded, as it says
/// which tool and version the owner runs.
const USER_AGENT: &str = concat!("axel/", env!("CARGO_PKG_VERSION"));

/// The headers a harness's request keeps on its way to Nous: what the body
/// means and how to answer it. Every credential, cookie, account and
/// telemetry header is dropped; the proxy sets `Authorization` itself.
const FORWARDED_HEADERS: [HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::ACCEPT,
    HeaderName::from_static("anthropic-version"),
    HeaderName::from_static("anthropic-beta"),
];

/// The owner's Nous key. Its `Debug` never shows it; it lives only in the
/// session host's memory and in the `Authorization` header sent to Nous.
#[derive(Clone)]
pub struct NousKey {
    bearer: HeaderValue,
}

/// Longest key accepted: Nous keys are 40 bytes.
const KEY_BYTES_MAX: usize = 256;

impl NousKey {
    /// A key that can go in a header: printable ASCII, no spaces.
    pub fn new(key: &str) -> anyhow::Result<NousKey> {
        let key = key.trim();
        anyhow::ensure!(!key.is_empty(), "the Nous key is empty");
        anyhow::ensure!(key.len() <= KEY_BYTES_MAX, "the Nous key is longer than {KEY_BYTES_MAX} bytes");
        anyhow::ensure!(key.bytes().all(|b| b.is_ascii_graphic()), "the Nous key has characters a key can't");
        let mut bearer = HeaderValue::from_str(&format!("Bearer {key}")).expect("printable ASCII is a header value");
        // Keeps the key out of HTTP/2 header compression tables and logs.
        bearer.set_sensitive(true);
        Ok(NousKey { bearer })
    }

    pub(crate) fn bearer(&self) -> &HeaderValue {
        &self.bearer
    }
}

impl std::fmt::Debug for NousKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NousKey(<redacted>)")
    }
}

/// `headers` reduced to what Nous may see, plus the owner's key.
pub(crate) fn headers_for_nous(headers: &HeaderMap, key: &NousKey) -> HeaderMap {
    let mut kept = HeaderMap::with_capacity(FORWARDED_HEADERS.len() + 1);
    for name in &FORWARDED_HEADERS {
        for value in headers.get_all(name) {
            kept.append(name.clone(), value.clone());
        }
    }
    kept.insert(header::AUTHORIZATION, key.bearer().clone());
    kept.insert(header::USER_AGENT, user_agent());
    assert_eq!(kept.get_all(header::AUTHORIZATION).iter().count(), 1, "exactly one credential goes up: the owner's");
    kept
}

/// [`USER_AGENT`] as a header value.
pub(crate) fn user_agent() -> HeaderValue {
    HeaderValue::from_static(USER_AGENT)
}

/// Nous's name for `model` as the harness on `side` sends it, or `None` when
/// it doesn't look like a model name at all.
pub(crate) fn model_for_nous(side: Side, model: &str) -> Option<String> {
    let model = clean_model(model.trim())?;
    if model.contains('/') {
        // Already a provider slug: the owner picked a Nous model by its own name.
        return Some(model);
    }
    let slug = match side {
        Side::Anthropic => format!("anthropic/{}", claude_slug(&model)?),
        Side::OpenAi => format!("openai/{model}"),
        Side::Gemini => format!("google/{model}"),
    };
    clean_model(&slug)
}

/// `claude-opus-5-5[1m]` or `claude-sonnet-4-5-20250929` to `claude-opus-5.5`,
/// `claude-sonnet-4.5`: no context-window tag, no date, the version dotted.
fn claude_slug(model: &str) -> Option<String> {
    let name = model.split_once('[').map_or(model, |(name, _)| name);
    let name = strip_date(name);
    if !name.starts_with("claude-") {
        return None;
    }
    // The last two dash-separated numbers are a version: `5-5` is `5.5`.
    let words: Vec<&str> = name.split('-').collect();
    let is_number = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
    let slug = match words.as_slice() {
        [head @ .., major, minor] if head.len() >= 2 && is_number(major) && is_number(minor) => format!("{}-{major}.{minor}", head.join("-")),
        _ => name.to_string(),
    };
    Some(slug)
}

/// `name` without a trailing `-YYYYMMDD` snapshot date.
fn strip_date(name: &str) -> &str {
    match name.rsplit_once('-') {
        Some((head, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => name,
    }
}

/// The request body as Nous takes it: the `model` renamed, and Codex's tool
/// namespaces flattened (with the map to restore them in the answer).
/// `None` when the body is not a JSON object naming a model Nous could
/// serve: the proxy refuses it rather than send Nous something it would
/// bill for and fail.
pub(crate) fn body_for_nous(side: Side, body: &[u8]) -> Option<(Vec<u8>, NameMap)> {
    let mut json: Value = serde_json::from_slice(body).ok()?;
    let object = json.as_object_mut()?;
    let model = object.get("model")?.as_str()?;
    let renamed = model_for_nous(side, model)?;
    object.insert("model".into(), Value::String(renamed));
    let names = match side {
        Side::OpenAi => namespaces::flatten_request(object),
        Side::Anthropic | Side::Gemini => NameMap::default(),
    };
    Some((serde_json::to_vec(&json).ok()?, names))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_model_names_become_nous_slugs() {
        let cases = [
            (Side::Anthropic, "claude-opus-5-5", "anthropic/claude-opus-5.5"),
            (Side::Anthropic, "claude-opus-5-5[1m]", "anthropic/claude-opus-5.5"),
            (Side::Anthropic, "claude-sonnet-4-5-20250929", "anthropic/claude-sonnet-4.5"),
            (Side::Anthropic, "claude-opus-5", "anthropic/claude-opus-5"),
            (Side::Anthropic, "claude-fable-5-1", "anthropic/claude-fable-5.1"),
            (Side::Anthropic, "anthropic/claude-haiku-5.5", "anthropic/claude-haiku-5.5"),
            (Side::OpenAi, "gpt-5.5", "openai/gpt-5.5"),
            (Side::OpenAi, "gpt-6-astra", "openai/gpt-6-astra"),
            (Side::Gemini, "gemini-4-carbon", "google/gemini-4-carbon"),
        ];
        for (side, harness, nous) in cases {
            assert_eq!(model_for_nous(side, harness).as_deref(), Some(nous), "{harness}");
        }
    }

    #[test]
    fn what_is_not_a_model_name_is_refused() {
        assert_eq!(model_for_nous(Side::Anthropic, "gpt-5.5"), None, "not a Claude model on Claude's side");
        assert_eq!(model_for_nous(Side::OpenAi, ""), None);
        assert_eq!(model_for_nous(Side::OpenAi, "gpt 5"), None);
        assert_eq!(model_for_nous(Side::Gemini, &"g".repeat(200)), None);
        assert_eq!(body_for_nous(Side::OpenAi, b"not json"), None);
        assert_eq!(body_for_nous(Side::OpenAi, br#"{"input":"hi"}"#), None, "no model");
        assert_eq!(body_for_nous(Side::OpenAi, br#"["gpt-5.5"]"#), None);
    }

    #[test]
    fn the_body_keeps_everything_but_the_model_name() {
        let (body, names) = body_for_nous(Side::Anthropic, br#"{"model":"claude-opus-5-5","max_tokens":5,"stream":true}"#).unwrap();
        assert!(names.is_empty());
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json, serde_json::json!({"model": "anthropic/claude-opus-5.5", "max_tokens": 5, "stream": true}));
    }

    #[test]
    fn only_allowlisted_headers_and_the_owners_key_go_up() {
        let key = NousKey::new(" sk-nous-test ").unwrap();
        let mut from_harness = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Bearer users-anthropic-oauth"),
            ("x-api-key", "sk-ant-users"),
            ("x-goog-api-key", "placeholder"),
            ("cookie", "session=1"),
            ("chatgpt-account-id", "acct"),
            ("content-type", "application/json"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "a"),
            ("anthropic-beta", "b"),
            ("user-agent", "claude-cli"),
        ] {
            from_harness.append(HeaderName::from_static(name), HeaderValue::from_static(value));
        }
        let sent = headers_for_nous(&from_harness, &key);
        let names: Vec<&str> = sent.keys().map(HeaderName::as_str).collect();
        assert_eq!(names, ["content-type", "anthropic-version", "anthropic-beta", "authorization", "user-agent"]);
        assert!(sent[header::USER_AGENT].to_str().unwrap().starts_with("axel/"), "Axel's own, not the harness's");
        assert_eq!(sent.get_all("anthropic-beta").iter().count(), 2);
        assert_eq!(sent[header::AUTHORIZATION], "Bearer sk-nous-test");
        assert!(sent[header::AUTHORIZATION].is_sensitive());
    }

    #[test]
    fn a_key_is_checked_and_never_printed() {
        assert!(NousKey::new("").is_err());
        assert!(NousKey::new("sk nous").is_err());
        assert!(NousKey::new("sk-nous\n-x").is_err());
        assert!(NousKey::new(&"k".repeat(KEY_BYTES_MAX + 1)).is_err());
        let key = NousKey::new("sk-nous-secret").unwrap();
        assert!(!format!("{key:?}").contains("secret"));
    }
}
