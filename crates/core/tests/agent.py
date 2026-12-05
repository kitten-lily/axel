"""Deterministic ACP peer. No provider, credentials, network, or paid calls."""
import json
import os
import sys


def send(value):
    print(json.dumps(value), flush=True)


def reply(identifier, result):
    send({"jsonrpc": "2.0", "id": identifier, "result": result})


def update(text):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": "test-session", "update": {"sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text}}}})


pending = None
for _ in range(10000):
    line = sys.stdin.buffer.readline(1048577)
    if not line:
        break
    message = json.loads(line)
    method = message.get("method")
    identifier = message.get("id")
    if method == "initialize":
        if "--startup-hang" not in sys.argv:
            reply(identifier, {"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/new":
        reply(identifier, {"sessionId": "test-session"})
    elif method == "session/prompt":
        text = message["params"]["prompt"][0]["text"]
        if text == "sleep":
            pending = identifier
            update("sleeping")
        elif text == "oversized":
            print("x" * 1048577, flush=True)
        elif text == "permission":
            pending = identifier
            send({"jsonrpc": "2.0", "id": "permission", "method": "session/request_permission",
                  "params": {"sessionId": "test-session", "toolCall": {"toolCallId": "tool", "title": "write"},
                             "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]}})
        elif text == "flood":
            for _ in range(4097):
                update("flood")
            reply(identifier, {"stopReason": "end_turn"})
        else:
            if text == "environment":
                assert "HOME" not in os.environ
                assert os.environ["EXPLICIT"] == "present"
            update(text)
            reply(identifier, {"stopReason": "end_turn"})
    elif method == "session/cancel":
        assert pending is not None
        reply(pending, {"stopReason": "cancelled"})
        pending = None
    elif identifier == "permission":
        assert message["result"]["outcome"]["outcome"] == "cancelled"
        reply(pending, {"stopReason": "end_turn"})
        pending = None
