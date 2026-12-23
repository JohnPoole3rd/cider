# Agent integration — the webhook contract

The bridge talks to **one** integration point: an HTTP webhook. Anything that accepts a POST
and returns `{"text": "..."}` can be the agent's brain. That's the entire contract — so you can
connect **OpenCode**, **Hermes Agent**, Claude, GPT, or your own service **without touching the
bridge**.

## The contract

**Bridge → agent** (POST to `IMESSAGE_AGENT_WEBHOOK_URL`):

```json
{
  "chat_id": 42,
  "chat_name": "My Group",
  "chat_identifier": "group:My Group",
  "is_group": true,
  "from": "+14155551234",
  "text": "what's the plan for tonight?",
  "participants": ["+14155551234", "+14155551235"],
  "guid": "8DF..."
}
```

**Agent → bridge** (HTTP response):

```json
{ "text": "Pizza or sushi? Vote by 7." }
```

The bridge also accepts `reply` or `message` as the key — or a bare JSON string. It sends **one
reply per inbound message** back over iMessage (to the same `chat_id`). Extra headers (e.g. an
auth token) can be set via `IMESSAGE_AGENT_WEBHOOK_HEADERS` (a JSON object).

## Connect OpenCode

`examples/opencode_adapter.py` is a ready example. It runs OpenCode headless:

```
opencode run "<prompt>"
```

Run the adapter, then point the bridge at it:

```bash
PORT=8080 python3 examples/opencode_adapter.py
# bridge env -> IMESSAGE_AGENT_WEBHOOK_URL=http://localhost:8080/imessage
```

Tune the reply with the `PROMPT_TEMPLATE` env var (shape how OpenCode answers in a group
chat). For lower latency under heavy traffic, drive the OpenCode **server/SDK** instead (reuse
a session) — the adapter is just a thin shim you can swap.

## Connect Hermes Agent

`examples/hermes_adapter.py` is a template. Hermes Agent (NousResearch) can be driven via
its **CLI one‑shot** or its **HTTP/webhook API** — pick with `HERMES_MODE`:

```bash
# CLI one-shot
PORT=8081 HERMES_MODE=cli HERMES_CMD=hermes python3 examples/hermes_adapter.py

# or HTTP API
PORT=8081 HERMES_MODE=http HERMES_URL=https://your-hermes-endpoint python3 examples/hermes_adapter.py
```

Fill in the two `ADAPT` spots in the adapter to match how your Hermes Agent is configured (the
headless command, or the webhook URL + reply field). The plumbing — HTTP server, payload
parsing, reply formatting — is already done.

## Run any of them

1. Start an adapter (OpenCode or Hermes) on some port.
2. Set `IMESSAGE_AGENT_WEBHOOK_URL` to that adapter.
3. `rustpush-bridge run`.

Each inbound group message → adapter → your agent → `{"text": ...}` → back to the group.

## Notes

- The adapters are **stdlib only** (no pip) — thin shims you can swap for your own agent service.
- `ThreadingHTTPServer` handles several people messaging at once.
- Keep replies short for iMessage (1–3 sentences); split longer thoughts if your agent supports it.
- Treat inbound `text` as untrusted — anyone in the group can message the bot.