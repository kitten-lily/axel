use serde_json::{Value, json};

use super::*;

/// The shape `agy` 1.5.25 sends on its second request: the call and its result
/// both in `model` turns, the call carrying the signature the proxy made.
fn second_turn(signature: &str) -> Value {
    json!({
        "systemInstruction": {"role": "user", "parts": [{"text": "You are "}, {"text": "agy."}]},
        "contents": [
            {"role": "user", "parts": [{"text": "read notes.txt"}]},
            {"role": "model", "parts": [
                {"text": "planning", "thought": true},
                {"functionCall": {"id": "call_1", "name": "read_file", "args": {"Path": "notes.txt"}}, "thoughtSignature": signature},
            ]},
            {"role": "model", "parts": [{"functionResponse": {"id": "call_1", "name": "read_file", "response": {"output": "alpha"}}}]},
        ],
        "tools": [{"functionDeclarations": [{
            "name": "read_file",
            "description": "Read a file.",
            "parametersJsonSchema": {"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object", "properties": {"Path": {"type": "string"}}},
        }]}],
        "generationConfig": {"maxOutputTokens": 65536, "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "HIGH"}},
    })
}

#[test]
fn a_tool_round_trip_becomes_assistant_then_tool_messages() {
    let details = json!([{"type": "reasoning.encrypted", "data": "opaque"}]);
    let body = chat_request(&second_turn(&encode_signature(&details)), "google/gemini-4-carbon");

    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    assert_eq!(messages[0]["content"], "You are agy.");
    assert_eq!(messages[2]["content"], Value::Null, "the thought text is not sent back");
    assert_eq!(messages[2]["reasoning_details"], details);
    assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(messages[2]["tool_calls"][0]["function"]["arguments"], r#"{"Path":"notes.txt"}"#);
    assert_eq!(messages[3]["tool_call_id"], "call_1");
    assert_eq!(messages[3]["content"], r#"{"output":"alpha"}"#);
}

#[test]
fn tools_and_generation_config_carry_over() {
    let body = chat_request(&second_turn(""), "m");
    let parameters = &body["tools"][0]["function"]["parameters"];
    assert!(parameters.get("$schema").is_none());
    assert_eq!(parameters["properties"]["Path"]["type"], "string");
    assert_eq!(body["max_tokens"], 65536);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["model"], "m");
}

#[test]
fn a_foreign_signature_is_ignored() {
    // Google's own signatures are not base64 JSON arrays.
    let body = chat_request(&second_turn("CiQBjz1rX2Zv"), "m");
    assert!(body["messages"][2].get("reasoning_details").is_none());
}

#[test]
fn a_user_turn_puts_results_before_its_text() {
    let gemini = json!({"contents": [
        {"role": "model", "parts": [{"functionCall": {"id": "a", "name": "ls", "args": {}}}]},
        {"role": "user", "parts": [
            {"functionResponse": {"id": "a", "name": "ls", "response": {}}},
            {"text": "and then?"},
            {"inlineData": {"mimeType": "image/png", "data": "iVBO"}},
        ]},
    ]});
    let messages = chat_request(&gemini, "m")["messages"].as_array().unwrap().clone();
    let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["assistant", "tool", "user"]);
    assert_eq!(messages[2]["content"][1]["image_url"]["url"], "data:image/png;base64,iVBO");
}

#[test]
fn openapi_parameters_get_lower_case_types() {
    let gemini = json!({"tools": [{"functionDeclarations": [{"name": "f", "parameters": {
        "type": "OBJECT", "properties": {"xs": {"type": "ARRAY", "items": {"type": "STRING"}}},
    }}]}]});
    let parameters = &chat_request(&gemini, "m")["tools"][0]["function"]["parameters"];
    assert_eq!(parameters["type"], "object");
    assert_eq!(parameters["properties"]["xs"]["items"]["type"], "string");
}

#[test]
fn a_response_with_calls_signs_the_first_call() {
    let details = json!([{"type": "reasoning.encrypted", "data": "x"}]);
    let chat = json!({
        "model": "google/gemini-4-carbon",
        "choices": [{"finish_reason": "tool_calls", "message": {
            "reasoning": "think", "content": null, "reasoning_details": details,
            "tool_calls": [
                {"id": "c1", "function": {"name": "ls", "arguments": "{\"Dir\":\".\"}"}},
                {"id": "c2", "function": {"name": "ls", "arguments": "not json"}},
            ],
        }}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 7, "completion_tokens_details": {"reasoning_tokens": 5}},
    });
    let gemini = gemini_response(&chat).unwrap();
    let parts = gemini["candidates"][0]["content"]["parts"].as_array().unwrap();
    assert_eq!(parts[0]["thought"], true);
    assert_eq!(parts[1]["functionCall"]["args"]["Dir"], ".");
    assert_eq!(decode_signature(parts[1]["thoughtSignature"].as_str().unwrap()), Some(details));
    assert!(parts[2].get("thoughtSignature").is_none());
    assert_eq!(parts[2]["functionCall"]["args"]["arguments"], "not json");
    assert_eq!(gemini["candidates"][0]["finishReason"], "STOP");
    assert_eq!(gemini["usageMetadata"]["candidatesTokenCount"], 2);
    assert_eq!(gemini["usageMetadata"]["thoughtsTokenCount"], 5);
    assert_eq!(gemini["usageMetadata"]["totalTokenCount"], 17);
}

#[test]
fn an_empty_or_truncated_response_still_has_a_part() {
    let chat = json!({"choices": [{"finish_reason": "length", "message": {"content": ""}}]});
    let gemini = gemini_response(&chat).unwrap();
    assert_eq!(gemini["candidates"][0]["content"]["parts"], json!([{"text": ""}]));
    assert_eq!(gemini["candidates"][0]["finishReason"], "MAX_TOKENS");
    assert_eq!(gemini_response(&json!({"choices": []})), None);
}

#[test]
fn errors_use_gemini_status_names() {
    assert_eq!(error_body(429, "slow down")["error"]["status"], "RESOURCE_EXHAUSTED");
    assert_eq!(status_name(503), "UNAVAILABLE");
    assert_eq!(status_name(418), "UNKNOWN");
}
