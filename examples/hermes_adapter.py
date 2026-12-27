#!/usr/bin/env python3
"""
Hermes Agent adapter — put this behind the bridge's webhook.

The bridge POSTs each inbound iMessage here; this forwards it to Hermes Agent
and returns the reply.

Hermes Agent (NousResearch) can be driven a couple of ways depending on your
setup:
  1. CLI one-shot  — `hermes run "<message>"` (or however your Hermes exposes a
     headless one-shot).   Set HERMES_MODE=cli.
  2. HTTP API      — POST the message to Hermes's webhook/API endpoint.
     Set HERMES_MODE=http + HERMES_URL.

This file ships with the plumbing done; fill in the two `ADAPT` spots to match
how your Hermes Agent is configured.

Run:
    PORT=8081 HERMES_MODE=cli python3 hermes_adapter.py
Then set the bridge env:
    CIDER_AGENT_WEBHOOK_URL=http://localhost:8081/imessage
"""
import base64
import json
import mimetypes
import os
import subprocess
import tempfile
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERMES_MODE = os.environ.get("HERMES_MODE", "cli")    # "cli" or "http"
HERMES_CMD = os.environ.get("HERMES_CMD", "hermes")   # for cli mode
HERMES_URL = os.environ.get("HERMES_URL", "")         # for http mode
TIMEOUT_S = int(os.environ.get("TIMEOUT_S", "120"))
ATTACH_DIR = os.environ.get(
    "ATTACH_DIR", os.path.join(tempfile.gettempdir(), "cider-attachments")
)
PROMPT_TEMPLATE = os.environ.get(
    "PROMPT_TEMPLATE",
    "Reply to this iMessage group chat message. Be brief and natural "
    "(1-3 sentences).\n"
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


def call_hermes_cli(prompt: str) -> str:
    # ADAPT (1/2): `hermes run "<prompt>"` — match your Hermes Agent's headless
    # invocation (command + subcommand) if it differs.
    proc = subprocess.run(
        [HERMES_CMD, "run", prompt],
        capture_output=True,
        text=True,
        timeout=TIMEOUT_S,
    )
    return (proc.stdout or "").strip() or (proc.stderr or "").strip()


def call_hermes_http(prompt: str, msg: dict) -> str:
    # ADAPT (2/2): POST to your Hermes Agent endpoint. Adjust the request body /
    # headers to how your Hermes webhook/API expects input, and the reply field
    # it returns. Attachments with inline bytes ride along as data URLs, so a
    # remote Hermes can receive them too.
    body = {"message": prompt}
    urls = [
        f"data:{a.get('mime', 'application/octet-stream')};base64,{a['data_base64']}"
        for a in msg.get("attachments") or []
        if a.get("data_base64")
    ]
    if urls:
        body["attachments"] = urls
    req = urllib.request.Request(
        HERMES_URL,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=TIMEOUT_S) as resp:
        body = json.loads(resp.read().decode())
    # ADAPT: extract the reply from whatever shape Hermes returns.
    if isinstance(body, dict):
        for key in ("text", "reply", "message", "response"):
            if body.get(key):
                return body[key]
    return str(body)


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
    can actually open them; returns the list of paths (CLI mode only — HTTP
    mode sends data URLs in the request body instead)."""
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

        try:
            if HERMES_MODE == "http":
                prompt += render_context(msg)
                reply = call_hermes_http(prompt, msg)
            else:
                paths = materialize_attachments(msg)
                if paths:
                    prompt += (
                        "\n\nAttachment files (open them to see/hear what "
                        "was sent):\n" + "\n".join(paths)
                    )
                prompt += render_context(msg)
                reply = call_hermes_cli(prompt)
        except FileNotFoundError:
            reply = f"[adapter] {HERMES_CMD} not found — is Hermes Agent installed and on PATH?"
        except Exception as e:  # noqa: BLE001
            reply = f"[adapter] Hermes call failed: {e}"

        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(wrap_reply(reply)).encode())

    def log_message(self, fmt, *args):  # keep it quiet
        pass


if __name__ == "__main__":
    port = int(os.environ.get("PORT", "8081"))
    server = ThreadingHTTPServer(("0.0.0.0", port), Handler)
    print(f"Hermes adapter listening on :{port} (mode: {HERMES_MODE})")
    server.serve_forever()