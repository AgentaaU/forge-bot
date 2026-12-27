#!/usr/bin/env python3
"""Minimal pi RPC stand-in for the pi_rpc pool tests.

Set ``FAKE_PI_WAIT_FOR_STEER=1`` to hold the run open after a prompt until a
``steer``/``follow_up`` command arrives. ``FAKE_PI_STEER_LOG`` records injected
follow-ups and ``FAKE_PI_RESULT`` lets the follow-up text become the final
assistant message.

``FAKE_PI_COMMAND_LOG`` records ``new_session``/``switch_session`` calls, and
``FAKE_PI_SESSION_LOG`` records the session id used for each prompt, so the pool
tests can assert on session management. ``FAKE_PI_CANCEL_ONCE`` is a
comma-separated list of session commands that fail once with
``data.cancelled = true`` before succeeding, to exercise the error paths.

``FAKE_PI_PID_FILE`` records this process's pid so tests can check it stops.
"""

import json
import os
import sys
import time
import uuid

delay = float(os.environ.get("FAKE_PI_DELAY", "0"))
wait_for_steer = os.environ.get("FAKE_PI_WAIT_FOR_STEER") == "1"
steer_log = os.environ.get("FAKE_PI_STEER_LOG")
result_path = os.environ.get("FAKE_PI_RESULT")
stream_text = os.environ.get("FAKE_PI_STREAM_TEXT")
prompt_log = os.environ.get("FAKE_PI_PROMPT_LOG")
command_log = os.environ.get("FAKE_PI_COMMAND_LOG")
session_log = os.environ.get("FAKE_PI_SESSION_LOG")
if scratch_log := os.environ.get("FAKE_PI_SCRATCH_LOG"):
    with open(scratch_log, "a") as handle:
        handle.write(os.environ["TMPDIR"] + "\n")
pid_file = os.environ.get("FAKE_PI_PID_FILE")
if pid_file:
    with open(pid_file, "w") as handle:
        handle.write(str(os.getpid()))

argv = sys.argv[1:]
session_id = os.environ.get("FAKE_PI_SESSION_ID")
if not session_id:
    if "--session-id" in argv:
        session_id = argv[argv.index("--session-id") + 1]
    else:
        session_id = "11111111-1111-5111-8111-111111111111"
session_file = os.environ.get(
    "FAKE_PI_SESSION_FILE", f"/tmp/fake-pi-{session_id}.jsonl"
)
thinking_log = os.environ.get("FAKE_PI_THINKING_LOG")
levels = os.environ.get("FAKE_PI_LEVELS", "off minimal low medium high xhigh").split()
extension = os.environ.get("FAKE_PI_PERSISTENT")
fast = os.environ.get("FAKE_PI_FAST")
persistent = False
model = {"provider": "test", "id": "fake-pi"}
if extension or fast:
    model = {"provider": "openai-codex", "id": "gpt-6.3-astra", "reasoning": True,
             "api": "openai-codex-responses", "thinkingLevelMap": {"max": "max"}}
    if fast == "other-api":
        model["api"] = "openai-responses"
    assert "persistent" not in argv

default_level = os.environ.get("FAKE_PI_THINKING", "medium")
if "--thinking" in argv:
    default_level = argv[argv.index("--thinking") + 1]


def read_level():
    if thinking_log:
        path = f"{thinking_log}.{session_id}"
        if os.path.exists(path):
            with open(path) as handle:
                return handle.read()
        # Pi records the initial launch level when creating a session.
        with open(path, "w") as handle:
            handle.write(default_level)
    return default_level


level = read_level()
cancel_once = {name for name in os.environ.get("FAKE_PI_CANCEL_ONCE", "").split(",") if name}
canceled = set()


def log_command(name, detail=""):
    """Record a session-management command for the pool tests to assert on."""
    if command_log:
        with open(command_log, "a") as handle:
            handle.write(name + (" " + detail if detail else "") + "\n")


def log_session():
    """Record the session a prompt runs in, to prove what a retry resumes."""
    if session_log:
        with open(session_log, "a") as handle:
            handle.write(session_id + "\n")


def emit_usage():
    """Two calls with 1,000 prompt tokens in aggregate and a smaller last call."""
    for tokens in [700, 300]:
        usage = {"input": tokens // 10, "cacheRead": tokens * 9 // 10,
                 "cacheWrite": 0, "output": 10, "totalTokens": tokens + 10}
        print(json.dumps({"type": "message_end",
                          "message": {"role": "assistant", "usage": usage}}), flush=True)


terminal = os.environ.get("FAKE_PI_TERMINAL_ON_STEER")
waiting = False
prompt_count = 0
level_queries = 0
state_queries = 0
event_batches = json.loads(os.environ.get("FAKE_PI_EVENT_BATCHES", "null"))
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        message = json.loads(line)
    except ValueError:
        continue
    kind = message.get("type")
    request_id = message.get("id")
    if kind == "get_commands":
        path = "/agent/pi-shylock-distro/node_modules/pi-extension-persistent/index.ts"
        if extension == "unrelated":
            path = "/agent/other/index.ts"
        commands = []
        if extension:
            commands.append({"name": "thinking", "source": "extension", "sourceInfo": {"path": path}})
        if fast and fast != "missing":
            path = "/agent/pi-shylock-distro/node_modules/pi-extension-fast/index.ts"
            if fast == "unrelated":
                path = "/agent/other/index.ts"
            commands.append({"name": "fast", "source": "extension", "sourceInfo": {"path": path}})
        print(json.dumps({"type": "response", "id": request_id, "success": True,
                          "data": {"commands": commands}}), flush=True)
    elif kind == "prompt" and message["message"].startswith("/fast"):
        command = message["message"]
        log_command(command)
        assert command in ("/fast on", "/fast off") and "--no-session" not in argv
        status = "Fast: on. Priority may use more quota or cost more." if command == "/fast on" else "Fast: off"
        if fast == "inactive":
            status = "Fast: inactive on this model. Saved for supported Codex models."
        if fast != "unconfirmed":
            print(json.dumps({"type": "extension_ui_request", "method": "notify",
                              "message": status}), flush=True)
        disposition = "started" if fast == "started" else "handled"
        print(json.dumps({"type": "response", "id": request_id, "command": "prompt",
                          "success": True, "data": {"disposition": disposition}}), flush=True)
    elif kind == "prompt" and message["message"] == "/thinking persistent":
        log_command("/thinking persistent")
        assert extension and "--no-session" not in argv
        if extension != "unconfirmed":
            persistent = True
            print(json.dumps({"type": "extension_ui_request", "method": "setStatus",
                              "statusKey": "persistent", "statusText": "persistent"}), flush=True)
        disposition = "started" if extension == "started" else "handled"
        print(json.dumps({"type": "response", "id": request_id, "command": "prompt",
                          "success": True, "data": {"disposition": disposition}}), flush=True)
    elif kind == "prompt":
        if fast:
            log_command("task")
        prompt_id = request_id
        if task_log := os.environ.get("FAKE_PI_TASK_LOG"):
            with open(task_log, "a") as handle:
                handle.write(json.dumps(message["message"]) + "\n")
        if prompt_log:
            with open(prompt_log, "a") as handle:
                handle.write("received\n")
        log_session()
        if thinking_log:
            with open(thinking_log, "a") as handle:
                handle.write(f"{session_id} {'persistent' if persistent else level}\n")
        time.sleep(delay)
        if terminal != "prompt" or "reject this steer after" in message.get("message", ""):
            print(
                json.dumps({"type": "response", "id": request_id, "success": True}),
                flush=True,
            )
        if stream_text:
            print(json.dumps({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": stream_text}}), flush=True)
        if event_batches:
            events = event_batches[min(prompt_count, len(event_batches) - 1)]
            prompt_count += 1
            for event in events:
                print(json.dumps(event), flush=True)
        elif os.environ.get("FAKE_PI_EVENTS"):
            for event in json.loads(os.environ["FAKE_PI_EVENTS"]):
                print(json.dumps(event), flush=True)
        elif wait_for_steer and "reject this steer after" not in message.get("message", ""):
            waiting = True
        else:
            emit_usage()
            print(json.dumps({"type": "agent_settled"}), flush=True)
    elif kind in ("steer", "follow_up"):
        text = message.get("message", "")
        if terminal:
            limit = "You have hit your usage limit"
            events = {
                "capacity": {"type": "message_end", "message": {
                    "role": "assistant", "stopReason": "error", "errorMessage": limit}},
                "retry_start": {"type": "auto_retry_start", "errorMessage": limit},
                "retry_end": {"type": "auto_retry_end", "success": False, "finalError": limit},
                "prompt": {"type": "response", "id": prompt_id, "success": False,
                           "error": "prompt rejected"},
            }
            if terminal == "disconnect":
                print(json.dumps(events["capacity"]), flush=True)
                sys.exit(0)
            rejection = {"type": "response", "id": request_id, "success": False}
            print(json.dumps(events[terminal]) + "\n" + json.dumps(rejection), flush=True)
            continue
        if "reject this steer" in text:
            if "after settlement" in text:
                waiting = False
                print(json.dumps({"type": "agent_settled"}), flush=True)
            print(json.dumps({"type": "response", "id": "unrelated", "success": True}), flush=True)
            print(json.dumps({"type": "response", "id": message["id"], "success": False}), flush=True)
            continue
        if steer_log:
            with open(steer_log, "a") as handle:
                handle.write(f"{kind}:{text}\n")
        if result_path:
            with open(result_path, "w") as handle:
                handle.write(text)
        print(
            json.dumps({"type": "response", "id": message.get("id"), "command": kind, "success": True}),
            flush=True,
        )
        if waiting:
            waiting = False
            emit_usage()
            print(json.dumps({"type": "agent_settled"}), flush=True)
    elif kind == "get_last_assistant_text":
        text = "fake-result"
        if result_path and os.path.exists(result_path):
            with open(result_path) as handle:
                text = handle.read()
        print(
            json.dumps(
                {
                    "type": "response",
                    "id": request_id,
                    "data": {"text": text},
                }
            ),
            flush=True,
        )
    elif kind == "get_available_models":
        assert "--no-session" in argv and "--model" not in argv and "--thinking" not in argv
        print(json.dumps({"type": "response", "id": request_id, "success": True,
                          "data": {"models": [model]}}), flush=True)
    elif kind == "get_available_thinking_levels":
        level_queries += 1
        if os.environ.get("FAKE_PI_FAIL_LEVELS_ON") == str(level_queries):
            print(json.dumps({"type": "response", "id": request_id, "success": False,
                              "error": "thinking level lookup failed"}), flush=True)
            continue
        print(json.dumps({"type": "response", "id": request_id, "success": True,
                          "data": {"levels": levels}}), flush=True)
    elif kind == "set_thinking_level":
        persistent = False
        level = os.environ.get("FAKE_PI_APPLIED_LEVEL") or (
            message["level"] if message["level"] in levels else levels[-1]
        )
        if thinking_log:
            with open(f"{thinking_log}.{session_id}", "w") as handle:
                handle.write(level)
        print(json.dumps({"type": "response", "id": request_id, "success": True}), flush=True)
    elif kind == "get_state":
        state_queries += 1
        if fast == "fail-second-state" and state_queries == 2:
            print(json.dumps({"type": "response", "id": request_id, "success": False,
                              "error": "session state lookup failed"}), flush=True)
            continue
        if fast == "incomplete-second-state" and state_queries == 2:
            print(json.dumps({"type": "response", "id": request_id, "success": True,
                              "data": {"model": {"provider": "openai-codex"}}}), flush=True)
            continue
        gate = os.environ.get("FAKE_PI_STATE_GATE")
        if gate and not os.path.exists(gate):
            with open(gate + ".waiting", "w") as handle:
                handle.write(request_id)
        while gate and not os.path.exists(gate):
            time.sleep(0.01)
        print(json.dumps({"type": "response", "id": request_id, "success": True,
                          "data": {"model": {**model, "contextWindow": 4000},
                                   "thinkingLevel": level,
                                   "sessionId": session_id,
                                   "sessionFile": session_file}}), flush=True)
    elif kind == "new_session":
        if "new_session" in cancel_once and "new_session" not in canceled:
            canceled.add("new_session")
            log_command("new_session canceled")
            print(json.dumps({"type": "response", "id": request_id,
                              "command": "new_session", "success": True,
                              "data": {"cancelled": True}}), flush=True)
            continue
        # Start a fresh session in the already-running process. The id and file
        # change so a test can tell that the pool reset the conversation.
        session_id = str(uuid.uuid4())
        session_file = f"/tmp/fake-pi-{session_id}.jsonl"
        level = read_level()
        persistent = False
        log_command("new_session")
        print(json.dumps({"type": "response", "id": request_id,
                          "command": "new_session", "success": True,
                          "data": {"cancelled": False}}), flush=True)
    elif kind == "switch_session":
        path = message.get("sessionPath", "")
        if "switch_session" in cancel_once and "switch_session" not in canceled:
            canceled.add("switch_session")
            log_command("switch_session canceled", path)
            print(json.dumps({"type": "response", "id": request_id,
                              "command": "switch_session", "success": True,
                              "data": {"cancelled": True}}), flush=True)
            continue
        # Recover the id the pool switched to, so the next get_state reports it.
        restored = os.path.basename(path).rsplit("_", 1)[-1]
        if restored.endswith(".jsonl"):
            restored = restored[: -len(".jsonl")]
        if restored:
            session_id = restored
            session_file = path
        level = read_level()
        persistent = False
        log_command("switch_session", path)
        print(json.dumps({"type": "response", "id": request_id,
                          "command": "switch_session", "success": True,
                          "data": {"cancelled": False}}), flush=True)
