# Agent integration — the webhook contract

The bridge talks to **one** integration point: an HTTP webhook. Anything that accepts a POST
and returns `{"text": "..."}` can be the agent's brain. That's the entire contract — so you can
connect **OpenCode**, **Hermes Agent**, Claude, GPT, or your own service **without touching the
bridge**.

## The contract

**Bridge → agent** (POST to `CIDER_AGENT_WEBHOOK_URL`):

```json
{
  "chat_id": 42,
  "chat_name": "My Group",
  "chat_identifier": "group:My Group",
  "is_group": true,
  "from": "+14155551234",
  "text": "what's the plan for tonight?",
  "participants": ["+14155551234", "+14155551235"],
  "guid": "8DF...",
  "is_owner": true,
  "owner_addresses": ["+14155551234"],
  "reaction": null,
  "event": null,
  "attachments": [
    {
      "mime": "image/jpeg",
      "uti": "public.jpeg",
      "name": "photo.jpg",
      "size": 245760,
      "data_base64": "/9j/4AAQ..."
    }
  ],
  "context": [
    {
      "sender": "+14155551235",
      "text": "I'm hungry",
      "timestamp": 1735189000,
      "guid": "1AA...",
      "is_from_me": false,
      "reaction": null,
      "event": null,
      "attachments": []
    }
  ],
  "extra_context": "You are Bort — keep replies short and friendly."
}
```

`context` is the chat's recent messages (oldest first, unix-seconds timestamps),
present when `history.context` is on in the config — each entry carries its
`guid` so the agent can react to or quote-reply to a *specific past message*.
It's empty when the toggle is off (the history is still recorded either way —
edit/unsend events resolve their chat from it). Context entries can also be attachment-only
messages or tapback reactions (`reaction` set, `text` null); their attachment
metadata is included but the base64 bytes ride only on the triggering message.
The bot's **own** actions are recorded too — its sends, edits, unsends, and
reactions all appear as entries with `is_from_me: true` (edits/unsends carry
the `event` fields, keyed on the changed message's guid) — so the agent can
always see and target what it has already said, even when Apple never echoes
the send back as a push.

**`extra_context`** carries the standing instructions from `agent.extra_context`
in config.yaml (or `CIDER_AGENT_EXTRA_CONTEXT`) — typed once, sent on *every*
call. Empty string when unset. With `agent.provider: openai` the same text is
appended to the system message instead (after the action contract), since
chat-completions endpoints have no per-field convention.

### Reactions, attachments, and message events

- **`reaction`** — set when the trigger is a *tapback* (someone reacting to a
  message instead of writing one); `text` is then null. Fields: `reaction`
  (one of `love`/`like`/`dislike`/`laugh`/`emphasize`/`question`, or the raw
  emoji), `added` (false = the sender *removed* their reaction), `target_guid`
  (the reacted-to message — the natural `target_guid` for a reply/react-back),
  and `target_text` (the reacted-to message's text, when known). Reactions
  engage the bot like any message: a tapback on one of the bot's messages (or
  inside an open conversation window / DM) is forwarded, and the agent decides
  whether to say something again or stay silent (`none`).
- **`event`** — set when the trigger is a *message event*: someone **editing**
  or **unsending** a message. Fields: `kind` (`"edit"` | `"unsend"`) and
  `target_guid` (the guid of the changed message — the natural `target_guid`
  for an `edit`/`unsend`/`reply`/`react` action). For edits, `text` carries
  the message's **new** content; unsends carry no text. **Any edit or unsend
  wakes the bot** — the change itself is the signal, whoever made it (even
  after the conversation window lapsed) — so the agent can decide whether to
  act on the change or stay silent.
- **`attachments`** — the message's images/video/audio/files (empty array for
  plain text). Each carries `mime`, `uti`, `name` (when the sender's client
  provided one), and `size` in bytes. Image and audio attachments (up to 25 MB
  each) also carry `data_base64` — the raw bytes, base64-encoded — so a
  multimodal agent can actually see/listen to the picture; larger or non-media
  attachments are metadata-only. Uncommon image formats (HEIC/HEIF — the
  iPhone default — plus TIFF, BMP, AVIF) are converted to **PNG** before they
  ride the payload (name/mime/size updated to match), so every model can see
  them; JPEG/PNG/WebP/GIF pass through as-is. The example adapters write those
  bytes to files (CLI mode) or send them as data URLs (HTTP mode) so the agent
  gets the real picture, not just a description.

**Agent → bridge** (HTTP response):

```json
{ "text": "Pizza or sushi? Vote by 7." }
```

The bridge also accepts `reply` or `message` as the key — or a bare JSON string.
For richer behavior, answer with an **action object** instead:

```json
{ "action": "react", "reaction": "love", "target_guid": "1AA..." }
```

Recognized actions: `send` (the default — plain text), `none` (deliberately
stay silent), `react` (tapback: `love`/`like`/`dislike`/`laugh`/`emphasize`/
`question` or an emoji), `reply` (quoted reply — use only when quoting the
target adds clarity, e.g. answering one specific message in a busy group; in a
1:1 chat `send` is almost always better), `edit` (replace a message's content
in place — it keeps its guid; `text` is the new content), `unsend` (remove a
message from the chat), `members` (add/remove people in the chat: `add` and
`remove` lists of email/phone addresses — at least one non-empty; the bridge
normalizes them to the chat's participant form), and `vcard` (share the bot's
generated contact card — configured under `vcard:` in config.yaml; the card
carries the bot's name, its iMessage address, and an optional photo, and lands
as a tappable "Add to Contacts" card). `react`/`reply`/`edit`/`unsend` accept
an optional `target_guid` — any guid from `context`, or omit it to act on the
message that triggered this call (for a reaction trigger, the reacted-to
message; for an edit/unsend event trigger, the changed message).

Each action can be turned off under the `tools:` config section (all on by
default; `send`/`react`/`reply`/`edit`/`unsend`/`vcard`/`members`). A disabled
tool is left out of the action contract shown to the model and skipped if the
model emits it anyway; `none` (stay silent) is always available. Env overrides
`CIDER_TOOL_SEND` / `CIDER_TOOL_REACT` / `CIDER_TOOL_REPLY` / `CIDER_TOOL_EDIT`
/ `CIDER_TOOL_UNSEND` / `CIDER_TOOL_VCARD` / `CIDER_TOOL_MEMBERS` work too.

**@mentions**: `send`, `reply`, and `edit` accept an optional `mentions` array
— each entry `{"text": "@John", "address": "john@example.com"}` highlights
every occurrence of `text` in the message as a tappable iMessage mention
carrying `address` (a mail or phone handle; `mailto:`/`tel:` prefixes are
optional, and alias keys `name`/`email`/`handle` also parse). Mentions whose
`text` never appears in the message are silently skipped. **Several actions in
one turn**: return a JSON array of action objects (or `{"actions": [...]}`) and
they're performed in order — e.g. react to a message *and* reply to it.

The bridge sends the resulting action(s) back over iMessage (to the same
`chat_id`), and keeps the chat's typing indicator lit while the agent works.
Extra headers (e.g. an auth token) can be set via `CIDER_AGENT_WEBHOOK_HEADERS`
(a JSON object). With `agent.provider: openai`, the bridge speaks the
OpenAI chat-completions shape instead (system prompt carries the action
contract + any standing `agent.extra_context` instructions; the user prompt
carries the message + recent context). When an
attachment has inline bytes, the user message becomes a multimodal content
array: the text prompt first, then one `image_url` data-URL part per image and
one `input_audio` part per audio attachment — so a vision/audio-capable
endpoint sees the actual picture or hears the voice message. Without inline
bytes the content stays a plain string (text-only endpoints stay happy).

## Connect OpenCode

`examples/opencode_adapter.py` is a ready example. It runs OpenCode headless:

```
opencode run "<prompt>"
```

Run the adapter, then point the bridge at it:

```bash
PORT=8080 python3 examples/opencode_adapter.py
# bridge env -> CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage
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
2. Set `CIDER_AGENT_WEBHOOK_URL` to that adapter.
3. `cider run`.

Each inbound group message → adapter → your agent → `{"text": ...}` → back to the group.

## Notes

- The adapters are **stdlib only** (no pip) — thin shims you can swap for your own agent service.
- `ThreadingHTTPServer` handles several people messaging at once.
- Keep replies short for iMessage (1–3 sentences); split longer thoughts if your agent supports it.
- Treat inbound `text` as untrusted — anyone in the group can message the bot.