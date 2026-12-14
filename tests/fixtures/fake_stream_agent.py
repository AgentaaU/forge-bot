#!/usr/bin/env python3
"""Exercise the default binaries' steering protocols without network access."""
import json
import os
import select
import sys
import time
from pathlib import Path

mode = os.environ["FAKE_MODE"]
root = Path(os.environ.get("FAKE_DIR", "."))
args = sys.argv[1:]
agent = Path(sys.argv[0]).name


def send(**event):
    print(json.dumps(event), flush=True)


def read():
    return json.loads(input())


def ready():
    Path("ready").touch()


def record(file, text):
    with (root / file).open("a") as log:
        print(text, file=log)


def after_completion():
    if mode in ("after_disconnect", "quota_disconnect"):
        sys.exit(1)
    if mode in ("after_timeout", "quota_timeout"):
        time.sleep(10)
        sys.exit(1)


def rpc(method):
    req = read()
    assert req["method"] == method
    return req


def reply(req, **result):
    send(jsonrpc="2.0", id=req["id"], result=result)


def chunk(text):
    send(jsonrpc="2.0", method="session/update", params={
        "sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text}}})


if agent == "agy":
    with open("starts", "a") as log:
        print("started", file=log)
    if mode == "legacy":
        sys.exit(2)
    assert args == ["acp"]
    reply(rpc("initialize"), protocolVersion=1)
    new = rpc("session/new")
    assert new["params"]["cwd"] == os.getcwd()
    reply(new, sessionId="s", models={"currentModelId": "reported"})
    if mode == "model":
        config = rpc("session/set_model")
        assert config["params"]["modelId"] == "selected"
        reply(config)
    first = rpc("session/prompt")
    if mode == "busy" and "REDIRECT" in first["params"]["prompt"][0]["text"]:
        (root / "queued-turn").touch()
        reply(first, stopReason="end_turn")
        sys.stdin.read()
        sys.exit()
    assert "INITIAL" in first["params"]["prompt"][0]["text"]
    ready()
    second = rpc("session/prompt")
    assert second["params"]["sessionId"] == "s"
    assert "REDIRECT" in second["params"]["prompt"][0]["text"]
    if mode == "disconnect":
        sys.exit(1)
    if not mode.startswith("quota_"):
        record("completed", "INITIAL")
    if mode.startswith("quota_"):
        chunk("⚠ Individual quota reached. Resets in 1h.")
        reply(first, stopReason="end_turn")
        after_completion()
        if mode == "quota_both":
            chunk("⚠ Individual quota reached. Resets in 1h.")
            reply(second, stopReason="end_turn")
        else:
            reply(second, stopReason="cancelled")
    elif mode in ("hold_first", "hold_last"):
        marker = '{"defer":"host_load"}'
        chunk(marker if mode == "hold_first" else "original answer")
        reply(first, stopReason="end_turn")
        final = marker if mode == "hold_last" else "finished"
        chunk(final[:4])
        chunk(final[4:])
        reply(second, stopReason="end_turn")
    elif mode == "busy":
        deadline = time.monotonic() + 0.85
        while True:
            record("offers", "REDIRECT")
            send(jsonrpc="2.0", id=second["id"], error={"code": -32602, "message": "busy"})
            if not select.select([sys.stdin], [], [], max(0, deadline - time.monotonic()))[0]:
                break
            second = rpc("session/prompt")
        reply(first, stopReason="end_turn")
    elif mode.startswith("after_"):
        chunk("original answer")
        reply(first, stopReason="end_turn")
        after_completion()
        reply(second, stopReason="cancelled")
    elif mode in ("reject", "slow_reject"):
        if mode == "slow_reject":
            time.sleep(5.3)
        send(jsonrpc="2.0", id=second["id"], error={"code": -32602, "message": "busy"})
        if mode == "slow_reject":
            time.sleep(0.25)
            chunk("original answer")
        reply(first, stopReason="end_turn")
    elif mode == "quota":
        chunk("original answer")
        reply(first, stopReason="end_turn")
        chunk("  ⚠ Individual ")
        chunk("quota reached. Resets in 1h.")
        reply(second, stopReason="end_turn")
    else:
        reply(first, stopReason="end_turn")
        chunk("redirected")
        reply(second, stopReason="end_turn", usage={"inputTokens": 42})
    sys.stdin.read()
elif agent == "claude":
    assert "--replay-user-messages" in args
    assert args.count("stream-json") == 2
    assert "--session-id" in args
    assert "--dangerously-skip-permissions" not in args
    assert ("--model" in args) == (mode == "model")
    if mode == "model":
        assert args[args.index("--model") + 1] == "selected"
    first = read()
    assert "INITIAL" in first["message"]["content"]
    ready()
    second = read()
    assert "REDIRECT" in second["message"]["content"]
    send(**first, isReplay=True)
    if mode == "disconnect":
        sys.exit(1)
    if mode.startswith("after_"):
        record("completed", "INITIAL")
        (root / "session").write_text(args[args.index("--session-id") + 1])
        send(type="result", result="original answer")
        send(**second, isReplay=True)
        after_completion()
        error = "usage limit" if mode == "after_limit" else "error"
        send(type="result", result=error, is_error=True)
        sys.stdin.read()
        sys.exit()
    if mode in ("late", "slow_replay"):
        send(type="result", result="early")
    if mode == "slow_replay":
        Path("session").write_text(args[args.index("--session-id") + 1])
        time.sleep(6)
    send(**second, isReplay=True)
    send(type="result", result="redirected", usage={"input_tokens": 42, "cache_read_input_tokens": 0})
    sys.stdin.read()
else:
    raise AssertionError(agent)
