#!/usr/bin/env python3
"""
imessage-bridge
===============
Linux-hosted daemon that bridges iMessage (via a macOS VM running `imsg`)
to an AI agent.

  * runs `imsg rpc` (JSON-RPC 2.0 over stdio) inside the macOS VM over SSH
  * streams inbound messages (group chats + DMs) via watch.subscribe
  * forwards each message to an agent webhook, then sends the agent's reply
    back through imsg
  * group-aware: filters by is_group / chat allow-list, skips the bot's own echo

Stdlib only — no pip dependencies.

Usage:
    cp config.example.json config.json   # then edit
    python3 bridge.py
"""

import json
import logging
import queue
import signal
import subprocess
import threading
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from typing import Any, Optional

log = logging.getLogger("imessage-bridge")


# --------------------------------------------------------------------------- config


@dataclass
class Config:
    ssh_host: str = "localhost"
    ssh_port: int = 50922
    ssh_user: str = "user"

    agent_webhook_url: str = ""
    agent_webhook_headers: dict = field(default_factory=dict)
    agent_timeout_s: int = 60

    # [] = bridge every chat; or a list of chat_id ints to limit the bridge
    chat_filter: list = field(default_factory=list)
    group_only: bool = True      # only reply inside group chats
    skip_from_me: bool = True    # don't react to the bot's own outgoing messages

    reconnect_delay_s: int = 5
    log_level: str = "INFO"

    @staticmethod
    def load(path: str) -> "Config":
        cfg = Config()
        try:
            with open(path) as f:
                data = json.load(f)
            for key, val in data.items():
                if hasattr(cfg, key):
                    setattr(cfg, key, val)
        except FileNotFoundError:
            log.warning("config %s not found; using defaults", path)
        return cfg


# --------------------------------------------------------------------------- imsg rpc


class ImsgRpc:
    """Minimal JSON-RPC 2.0 client driving `ssh ... imsg rpc`."""

    def __init__(self, cfg: Config):
        self.cfg = cfg
        self._proc: Optional[subprocess.Popen] = None
        self._next_id = 0
        self._lock = threading.Lock()
        self._pending: dict = {}  # id -> queue.Queue
        self.notifications: "queue.Queue[dict]" = queue.Queue()

    # -- lifecycle ----------------------------------------------------------
    def start(self):
        cmd = [
            "ssh",
            "-p", str(self.cfg.ssh_port),
            "-o", "StrictHostKeyChecking=accept-new",
            "-o", "ServerAliveInterval=30",
            "-o", "ServerAliveCountMax=3",
            f"{self.cfg.ssh_user}@{self.cfg.ssh_host}",
            "imsg", "rpc",
        ]
        log.info("starting imsg rpc: %s", " ".join(cmd))
        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        threading.Thread(target=self._reader, daemon=True).start()

    def stop(self):
        if self._proc and self._proc.stdin:
            try:
                self._proc.stdin.close()
            except Exception:
                pass
        if self._proc:
            try:
                self._proc.terminate()
                self._proc.wait(timeout=5)
            except Exception:
                pass

    # -- reader -------------------------------------------------------------
    def _reader(self):
        assert self._proc and self._proc.stdout
        for line in self._proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                log.debug("non-JSON from imsg: %s", line[:200])
                continue
            if "id" in msg and ("result" in msg or "error" in msg):
                q = self._pending.get(msg["id"])
                if q is not None:
                    q.put(msg)
            else:
                # notification (method=message / watch.overflow / ...)
                self.notifications.put(msg)
        log.info("imsg rpc stdout closed")

    # -- request / response ---------------------------------------------------
    def request(self, method: str, params: Optional[dict] = None, timeout: int = 30) -> Any:
        if not self._proc or not self._proc.stdin:
            raise RuntimeError("imsg rpc not started")
        with self._lock:
            self._next_id += 1
            rid = self._next_id
        req = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            req["params"] = params
        q: "queue.Queue[dict]" = queue.Queue()
        self._pending[rid] = q
        try:
            self._proc.stdin.write(json.dumps(req) + "\n")
            self._proc.stdin.flush()
        except BrokenPipeError:
            self._pending.pop(rid, None)
            raise RuntimeError("imsg rpc stdin broken")
        try:
            resp = q.get(timeout=timeout)
        except queue.Empty:
            self._pending.pop(rid, None)
            raise TimeoutError(f"imsg rpc timeout: {method}")
        self._pending.pop(rid, None)
        if "error" in resp:
            err = resp["error"]
            raise RuntimeError(f"imsg rpc error {err.get('code')}: {err.get('message')}")
        return resp.get("result")


# --------------------------------------------------------------------------- agent


class AgentClient:
    def __init__(self, cfg: Config):
        self.cfg = cfg

    def reply(self, message: dict) -> Optional[str]:
        """POST the inbound message to the agent; return the reply text."""
        url = self.cfg.agent_webhook_url
        if not url:
            log.warning("no agent_webhook_url configured; skipping reply")
            return None
        payload = {
            "chat_id": message.get("chat_id"),
            "chat_name": message.get("chat_name"),
            "chat_identifier": message.get("chat_identifier"),
            "is_group": message.get("is_group"),
            "from": message.get("sender") or message.get("handle"),
            "text": message.get("text"),
            "participants": message.get("participants"),
            "guid": message.get("guid"),
        }
        headers = {"Content-Type": "application/json"}
        headers.update(self.cfg.agent_webhook_headers or {})
        req = urllib.request.Request(
            url, data=json.dumps(payload).encode(), headers=headers, method="POST"
        )
        try:
            with urllib.request.urlopen(req, timeout=self.cfg.agent_timeout_s) as resp:
                body = json.loads(resp.read().decode())
        except urllib.error.URLError as e:
            log.error("agent webhook error: %s", e)
            return None
        except (json.JSONDecodeError, ValueError) as e:
            log.error("agent returned bad JSON: %s", e)
            return None
        # accept a few common reply shapes
        if isinstance(body, dict):
            for key in ("text", "reply", "message"):
                if body.get(key):
                    return body[key]
        elif isinstance(body, str):
            return body
        log.warning("agent reply missing 'text': %s", body)
        return None


# --------------------------------------------------------------------------- bridge


class Bridge:
    def __init__(self, cfg: Config):
        self.cfg = cfg
        self.agent = AgentClient(cfg)
        self._stop = threading.Event()

    def run(self):
        log.info("bridge starting")
        while not self._stop.is_set():
            rpc = ImsgRpc(self.cfg)
            try:
                rpc.start()
                self._session(rpc)
            except Exception as e:  # noqa: BLE001 - reconnect on anything
                log.warning("session ended (%s); reconnecting in %ss", e, self.cfg.reconnect_delay_s)
            finally:
                rpc.stop()
            if self._stop.is_set():
                break
            time.sleep(self.cfg.reconnect_delay_s)

    def _session(self, rpc: ImsgRpc):
        session_stop = threading.Event()

        rpc.request("initialize")
        status = rpc.request("status")
        log.info(
            "imsg status: version=%s db_ready=%s",
            status.get("version"),
            status.get("database", {}).get("ready"),
        )

        # discover chats (useful log + lets you copy a group's chat_id)
        try:
            chats = rpc.request("chats.list", {"limit": 50}).get("chats", [])
            for c in chats:
                log.info(
                    "chat %s: %s (group=%s)",
                    c.get("id"),
                    c.get("display_name") or c.get("chat_identifier"),
                    c.get("is_group"),
                )
        except Exception as e:  # noqa: BLE001
            log.warning("chats.list failed: %s", e)

        # subscribe to ALL chats; filtering happens in _handle_message
        rpc.request("watch.subscribe", {})
        log.info("subscribed; listening for messages...")

        work: "queue.Queue[dict]" = queue.Queue()
        # worker threads call the agent + send so a slow model can't block the stream
        workers = [
            threading.Thread(target=self._worker, args=(work, rpc, session_stop), daemon=True)
            for _ in range(4)
        ]
        for w in workers:
            w.start()

        try:
            while not self._stop.is_set():
                try:
                    note = rpc.notifications.get(timeout=1)
                except queue.Empty:
                    continue
                method = note.get("method")
                if method == "message":
                    work.put(note["params"]["message"])
                elif method == "watch.overflow":
                    p = note.get("params", {})
                    log.warning("watch overflow; resume_after_rowid=%s", p.get("resume_after_rowid"))
                    try:
                        rpc.request("watch.subscribe", {"since_rowid": p.get("resume_after_rowid")})
                    except Exception as e:  # noqa: BLE001
                        log.error("resume after overflow failed: %s", e)
        finally:
            session_stop.set()

    def _worker(self, work: "queue.Queue[dict]", rpc: ImsgRpc, session_stop: threading.Event):
        while not session_stop.is_set() and not self._stop.is_set():
            try:
                m = work.get(timeout=1)
            except queue.Empty:
                continue
            try:
                self._handle_message(m, rpc)
            except Exception as e:  # noqa: BLE001
                log.error("handling message failed: %s", e)

    def _handle_message(self, m: dict, rpc: ImsgRpc):
        if self.cfg.skip_from_me and m.get("is_from_me"):
            return
        if self.cfg.group_only and not m.get("is_group"):
            return
        if self.cfg.chat_filter and m.get("chat_id") not in self.cfg.chat_filter:
            return
        text = (m.get("text") or "").strip()
        if not text:
            return  # ignore attachment-only / non-text for now
        log.info(
            "inbound [%s] %s: %s",
            m.get("chat_name") or m.get("chat_id"),
            m.get("sender"),
            text[:80],
        )
        reply = self.agent.reply(m)
        if not reply:
            return
        chat_id = m.get("chat_id")
        if chat_id is None:
            log.error("message has no chat_id; cannot reply")
            return
        rpc.request("send", {"chat_id": chat_id, "text": reply})
        log.info("replied to chat %s", chat_id)

    def shutdown(self, *_):
        log.info("shutting down")
        self._stop.set()


def main():
    import argparse

    ap = argparse.ArgumentParser(description="iMessage -> AI agent bridge")
    ap.add_argument("-c", "--config", default="config.json")
    args = ap.parse_args()

    cfg = Config.load(args.config)
    logging.basicConfig(
        level=getattr(logging, cfg.log_level.upper(), logging.INFO),
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )
    bridge = Bridge(cfg)
    signal.signal(signal.SIGINT, bridge.shutdown)
    signal.signal(signal.SIGTERM, bridge.shutdown)
    bridge.run()


if __name__ == "__main__":
    main()