#!/usr/bin/env python3
"""
OpenCode adapter — put this behind the bridge's webhook.

The bridge POSTs each inbound iMessage here; this forwards it to OpenCode
(headless) and returns the reply, so the bridge can send it to the chat.

    opencode run "<prompt>"     # non-interactive, one-shot

Run:
    PORT=8080 python3 opencode_adapter.py
Then set the bridge env:
    CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage

Tune via env:
    OPENCODE_CMD      default "opencode"
    PROMPT_TEMPLATE   how to shape OpenCode's reply (see below)
    TIMEOUT_S         default 120

Note: `opencode run` spins up the agent per message. For lower latency under
heavy traffic, drive the OpenCode server/SDK instead (reuse a session) — this
adapter is a thin shim you can swap. See docs/agent-integration.md.
"""
import base64
import json
import mimetypes
import os
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

OPENCODE_CMD = os.environ.get("OPENCODE_CMD", "opencode")
TIMEOUT_S = int(os.environ.get("TIMEOUT_S", "120"))
ATTACH_DIR = os.environ.get(
    "ATTACH_DIR", os.path.join(tempfile.gettempdir(), "cider-attachments")
)
PROMPT_TEMPLATE = os.environ.get(
    "PROMPT_TEMPLATE",
    "Reply to this iMessage group chat message. Be brief and natural "
    "(1-3 sentences), like a helpful person in a group chat.\n"
    "To do more than reply, answer with a JSON action object instead of "
    "prose: {\"action\":\"react\",\"reaction\":\"love\"} (tapback), "
    "{\"action\":\"reply\",\"text\":\"...\"} (quoted reply), "
    "{\"action\":\"edit\",\"text\":\"...\",\"target_guid\":\"...\"} (edit "
    "a message in place), {\"action\":\"unsend\",\"target_guid\":\"...\"} "
    "(remove a message), {\"action\":\"members\",\"add\":[\"...\"],"
    "\"remove\":[\"...\"]} (add/remove people in the chat), {\"action\":\"vcard\"} (share the "
    "bot's contact card), or {\"action\":\"none\"} (stay silent). Omit "
    "target_guid to act on the message above; the recent-messages list "
    "below carries a guid for every past message.\n"
    "Chat: {chat_name}\n"
    "From: {sender}\n"
    "Message: {text}",
)


def describe(msg):
    """What the sender did: wrote text, reacted with a tapback, edited or
    unsent a message, or sent an attachment (or some mix). Reactions carry
    `reaction` (text is null); events carry `event` (kind edit|unsend +
    target_guid); attachments carry `attachments` (image/audio ones include
    base64 bytes)."""
    r = msg.get("reaction")
    if r:
        verb = "reacted" if r.get("added", True) else "removed a reaction"
        target = (r.get("target_text") or "a message").strip()
        return f'{verb} {r.get("reaction", "?")} to "{target}"'
    ev = msg.get("event")
    if ev:
        if ev.get("kind") == "edit":
            return f'edited a message to "{(msg.get("text") or "").strip()}"'
        return "unsent a message"
    text = (msg.get("text") or "").strip()
    atts = msg.get("attachments") or []
    names = ", ".join(
        a.get("name") or a.get("mime") or "attachment" for a in atts
    )
    if text and atts:
        return f"{text} [attachments: {names}]"
    if text:
        return text
    if atts:
        return f"sent attachment(s): {names}"
    return "(no text)"


def render_context(msg):
    """The chat's recent messages (oldest first), each with the guid the
    agent should target — including the bot's own (is_from_me), so it can
    edit/unsend/react to what it already said."""
    lines = []
    for h in msg.get("context") or []:
        who = "bot" if h.get("is_from_me") else (h.get("sender") or "unknown")
        target = (
            (h.get("reaction") or {}).get("target_guid")
            or (h.get("event") or {}).get("target_guid")
            or h.get("guid")
        )
        lines.append(f"[{who}]: {describe(h)} (guid: {target})")
    if not lines:
        return ""
    return (
        "\n\nRecent messages in this chat (oldest first — use these guids "
        "as target_guid):\n" + "\n".join(lines)
    )


def wrap_reply(reply):
    """The bridge's webhook response shape: pass a JSON action reply through
    as-is (the bridge performs the action); wrap plain prose as a send."""
    try:
        v = json.loads(reply)
    except (json.JSONDecodeError, ValueError, TypeError):
        return {"text": reply}
    if isinstance(v, dict) and (
        "action" in v or "actions" in v or "text" in v or "reply" in v
    ):
        return v
    return {"text": reply}


def materialize_attachments(msg):
    """Write the attachments whose webhook payload carries inline bytes
    (`data_base64` — image/audio ones) to files under ATTACH_DIR, so the agent
    can actually open them; returns the list of paths."""
    os.makedirs(ATTACH_DIR, exist_ok=True)
    paths = []
    for a in msg.get("attachments") or []:
        data = a.get("data_base64")
        if not data:
            continue
        suffix = mimetypes.guess_extension(a.get("mime", "")) or ""
        fd, path = tempfile.mkstemp(prefix="cider-", suffix=suffix, dir=ATTACH_DIR)
        with os.fdopen(fd, "wb") as f:
            f.write(base64.b64decode(data))
        paths.append(path)
    return paths


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length", 0))
            msg = json.loads(self.rfile.read(length) or b"{}")
        except (json.JSONDecodeError, ValueError):
            msg = {}

        prompt = PROMPT_TEMPLATE.format(
            chat_name=msg.get("chat_name") or "group chat",
            sender=msg.get("from") or "someone",
            text=describe(msg),
        )
        paths = materialize_attachments(msg)
        if paths:
            prompt += (
                "\n\nAttachment files (open them to see/hear what was "
                "sent):\n" + "\n".join(paths)
            )
        prompt += render_context(msg)

        reply = ""
        try:
            proc = subprocess.run(
                [OPENCODE_CMD, "run", prompt],
                capture_output=True,
                text=True,
                timeout=TIMEOUT_S,
            )
            reply = (proc.stdout or "").strip()
            if not reply:
                reply = (proc.stderr or "").strip()
        except FileNotFoundError:
            reply = f"[adapter] {OPENCODE_CMD} not found — is OpenCode installed and on PATH?"
        except subprocess.TimeoutExpired:
            reply = "[adapter] OpenCode timed out."

        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(wrap_reply(reply)).encode())

    def log_message(self, fmt, *args):  # keep it quiet
        pass


if __name__ == "__main__":
    port = int(os.environ.get("PORT", "8080"))
    server = ThreadingHTTPServer(("0.0.0.0", port), Handler)
    print(f"OpenCode adapter listening on :{port} (cmd: {OPENCODE_CMD})")
    server.serve_forever()