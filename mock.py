#!/usr/bin/env python3
"""Deterministic OpenAI-compatible mock for protocol testing.

Not part of the binary: a dev tool. Serves `/v1/models` and
`/v1/chat/completions` with fixed SSE output, so streaming, tool-call
accumulation and the event loop can be exercised without a provider.

The reply is chosen by the last user message:

  text:...        stream that text, split into small chunks
  split:...       same, but each character arrives in its own chunk
  blank:...       same, padded with leading and trailing blank lines
  slow:...        same, one chunk every 20 ms
  tool:NAME:ARG   one tool call, arguments streamed in pieces
  once:REPLY      REPLY asked for once: once a tool result is in the history
                  the answer is `text:done` instead, so a test drives a call an
                  instant tool would otherwise loop on
  fetch:PAGE      one `fetch` call to FETCH_BASE/PAGE
  fetch:PAGE@START+CHARS   same, with the paging arguments
  show:           stream the last tool result back, so a test can read it
  reason:...      reasoning deltas first, then the text after `|`; `\n` in
                  the reasoning is a line break, since a typed turn cannot
                  carry one
  empty:          no content at all, no calls
  cut:...         the text, then a finish reason of `length`: a reply the
                  provider cut at its cap
  died:...        the text, then the body ends with no `[DONE]`: a stream that
                  died mid-answer
  plain:...       stream the rest verbatim (used for generated titles)

A request whose system prompt starts with "You name conversations" is a title
request: the mock answers `plain:TITLE: ...\nSUMMARY: ...` regardless of the
last user message. One that starts with "You summarize" is `/compact`: the
answer is a fixed `plain:## Task\n\nMock summary of the session.`.

Usage: mock.py [port]
"""

import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL = "mock/mock-1"

# Set by the harness: the fixture server a `fetch:PAGE` reply points at.
FETCH_BASE = ""
LAST_TOOL = ""

CHUNKS = {
    "id": "chatcmpl-mock",
    "object": "chat.completion.chunk",
    "model": MODEL,
}


def frame(delta, finish=None):
    body = {
        "id": CHUNKS["id"],
        "object": CHUNKS["object"],
        "created": 0,
        "model": CHUNKS["model"],
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    }
    return f"data: {json.dumps(body)}\n\n".encode()


def plan(reply):
    """A list of (delay, bytes) for one completion."""
    kind, _, rest = reply.partition(":")
    out = []

    if kind == "show":
        return [(0.0, frame({"role": "assistant", "content": ""}))] + [
            (0.0, frame({"content": piece})) for piece in wrap(LAST_TOOL, 200)
        ] + [(0.0, frame({}, finish="stop")), (0.0, b"data: [DONE]\n\n")]

    if kind == "empty":
        return [(0.0, frame({"role": "assistant", "content": ""})), (0.0, b"data: [DONE]\n\n")]

    if kind == "fetch":
        page, _, window = rest.partition("@")
        args = {"url": f"{FETCH_BASE}/{page}"}
        if window:
            # PAGE@START+CHARS: the paging arguments, so a test can read a
            # window instead of the whole page.
            start, _, chars = window.partition("+")
            args["start"] = int(start)
            if chars:
                args["chars"] = int(chars)
        kind, rest = "tool", "fetch:" + json.dumps(args)

    if kind == "tool":
        name, _, args = rest.partition(":")
        out.append((0.0, frame({"role": "assistant", "content": ""})))
        out.append(
            (
                0.0,
                frame(
                    {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_mock",
                                "type": "function",
                                "function": {"name": name, "arguments": ""},
                            }
                        ]
                    }
                ),
            )
        )
        # Arguments arrive in pieces: this is what accumulation must survive.
        for i in range(0, len(args), 7):
            out.append(
                (
                    0.0,
                    frame(
                        {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "function": {"arguments": args[i : i + 7]},
                                }
                            ]
                        }
                    ),
                )
            )
        out.append((0.0, frame({}, finish="tool_calls")))
        out.append((0.0, b"data: [DONE]\n\n"))
        return out

    if kind == "reason":
        text, _, answer = rest.partition("|")
        # A typed turn cannot carry a line break: `\n` spells one.
        text = text.replace("\\n", "\n")
        for piece in wrap(text, 6):
            out.append((0.0, frame({"reasoning_content": piece})))
        rest = answer
        kind = "text"

    if kind in ("cut", "died"):
        out.append((0.0, frame({"role": "assistant", "content": ""})))
        for piece in wrap(rest, 4):
            out.append((0.0, frame({"content": piece})))
        if kind == "cut":
            out.append((0.0, frame({}, finish="length")))
            out.append((0.0, b"data: [DONE]\n\n"))
        # `died` returns here: the body ends without the SSE terminator.
        return out

    text = rest
    if kind == "blank":
        text = "\n\n" + text + "\n\n\n"
    for piece in wrap(text, 4 if kind != "split" else 1):
        out.append((0.02 if kind == "slow" else 0.0, frame({"content": piece})))
    out.append((0.0, frame({}, finish="stop")))
    out.append((0.0, b"data: [DONE]\n\n"))
    return out


def wrap(text, n):
    return [text[i : i + n] for i in range(0, len(text), n)] or [""]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        body = json.dumps(
            {"object": "list", "data": [{"id": MODEL, "context_length": 8192}]}
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        request = json.loads(self.rfile.read(length) or b"{}")
        global LAST_TOOL
        for message in request.get("messages", []):
            if message.get("role") == "tool":
                LAST_TOOL = message.get("content") or ""
        reply = "text:ok"
        system = ""
        for message in request.get("messages", []):
            if message.get("role") == "system":
                system = message.get("content") or ""
                break
        if system.startswith("You name conversations"):
            reply = "plain:TITLE: Mock session title\nSUMMARY: A mock conversation about session replay."
        elif system.startswith("You summarize"):
            # `/compact`: a fixed summary, so a test can read the block it
            # prints without depending on the transcript it summarized.
            reply = "plain:## Task\n\nMock summary of the session."
        else:
            for message in reversed(request.get("messages", [])):
                if message.get("role") == "user":
                    reply = message.get("content") or reply
                    break
            if reply.startswith("once:"):
                # A call asked for once: the round after its result answers in
                # words, so a test drives one call without the mock looping on
                # it — which an instant tool like `agent` would otherwise do.
                has_tool = any(m.get("role") == "tool" for m in request.get("messages", []))
                reply = "text:done" if has_tool else reply[len("once:") :]

        # Chunked, like a real provider: the client must decode framing.
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        for delay, data in plan(reply):
            if delay:
                time.sleep(delay)
            # A keep-alive comment ahead of each event: SSE parsers must skip it.
            for part in (b": keep-alive\n\n", data):
                self.wfile.write(b"%x\r\n%s\r\n" % (len(part), part))
                self.wfile.flush()
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8099
    print(f"mock on http://127.0.0.1:{port}/v1", flush=True)
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
