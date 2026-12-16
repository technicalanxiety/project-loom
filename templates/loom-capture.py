#!/usr/bin/env python3
"""loom-capture.py: Claude Code SessionEnd hook for live capture into Loom.

Reads the session JSONL that Claude Code wrote and posts the conversation
to Loom's /api/learn as live_mcp_capture episodes. It keeps exactly two
kinds of record, word for word:

  * what the user typed (user records whose origin is "human")
  * the text Claude wrote back (assistant "text" blocks)

Tool calls, tool output, thinking, injected skill or system text, and the
compaction summaries Claude Code writes when a context fills are left out.
Those summaries are LLM reconstructions, which ADR-005 forbids as episode
content. Nothing here summarizes, paraphrases or rewrites. The kept text is
cut into episodes of at most MAX_CHARS characters at message boundaries
(and at paragraph or line breaks when one message alone is too long), so
each episode fits the embedding and extraction context windows.

Only sessions whose working folder is listed in the config's "namespaces"
map are sent; every other session is skipped. A state file per session
remembers the last message posted, so a resumed session that ends again
posts only what is new.

Install: see docs/clients/claude-code.md. In short, copy this file to
~/.claude/hooks/, write ~/.claude/loom-capture.json (example below), and
register the hook under "SessionEnd" in ~/.claude/settings.json.

    {
      "url": "https://localhost",
      "ca_file": "~/.claude/loom-capture/caddy-root.crt",
      "token_env_file": "~/Projects/project-loom/.env",
      "participants": ["Your Name", "Claude"],
      "namespaces": {
        "~/Projects/project-loom": "project-loom"
      }
    }

The bearer token comes from $LOOM_TOKEN if set, else from the
LOOM_BEARER_TOKEN line of token_env_file, so it is never copied into the
config. For a manual run, pass the transcript path as the first argument.
Python 3 standard library only.
"""

import hashlib
import json
import os
import ssl
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

CONFIG_PATH = Path(os.environ.get("LOOM_CAPTURE_CONFIG", "~/.claude/loom-capture.json")).expanduser()
STATE_DIR = Path("~/.claude/loom-capture/state").expanduser()
LOG_PATH = Path("~/.claude/loom-capture/capture.log").expanduser()
# Below the engine's 8K-character embedding cap (ADR-011), with room for
# the speaker headers.
MAX_CHARS = 7500
HTTP_TIMEOUT_SECS = 15
HOOK_VERSION = "2"


def log(message):
    LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
    stamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    with LOG_PATH.open("a", encoding="utf-8") as fh:
        fh.write(f"{stamp} {message}\n")
    print(f"loom-capture: {message}", file=sys.stderr)


def load_config():
    if not CONFIG_PATH.exists():
        raise SystemExit(f"loom-capture: no config at {CONFIG_PATH}")
    config = json.loads(CONFIG_PATH.read_text(encoding="utf-8"))
    config["namespaces"] = {
        str(Path(folder).expanduser().resolve()): ns
        for folder, ns in config.get("namespaces", {}).items()
    }
    return config


def read_token(config):
    token = os.environ.get("LOOM_TOKEN")
    if token:
        return token
    env_file = config.get("token_env_file")
    if env_file:
        for line in Path(env_file).expanduser().read_text(encoding="utf-8").splitlines():
            if line.startswith("LOOM_BEARER_TOKEN="):
                return line.split("=", 1)[1].strip().strip('"').strip("'")
    raise SystemExit("loom-capture: no token (set LOOM_TOKEN or token_env_file)")


def namespace_for(cwd, namespaces):
    """Longest mapped folder that contains cwd, so worktrees inherit their repo's namespace."""
    if not cwd:
        return None
    path = str(Path(cwd).resolve())
    best = None
    for folder, ns in namespaces.items():
        if path == folder or path.startswith(folder + os.sep):
            if best is None or len(folder) > len(best[0]):
                best = (folder, ns)
    return best[1] if best else None


def read_messages(transcript):
    """Yield (uuid, timestamp, speaker, text) for the user's own prompts and Claude's replies."""
    with open(transcript, encoding="utf-8") as fh:
        for line in fh:
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            if record.get("isSidechain") or record.get("isMeta") or record.get("isCompactSummary"):
                continue
            kind = record.get("type")
            content = (record.get("message") or {}).get("content")
            if kind == "user":
                origin = record.get("origin")
                if not (isinstance(origin, dict) and origin.get("kind") == "human"):
                    continue
                if isinstance(content, list):
                    text = "\n\n".join(b.get("text", "") for b in content if b.get("type") == "text")
                else:
                    text = content or ""
                speaker = "User"
            elif kind == "assistant" and isinstance(content, list):
                text = "\n\n".join(b.get("text", "") for b in content if b.get("type") == "text")
                speaker = "Claude"
            else:
                continue
            if text.strip():
                yield record.get("uuid"), record.get("timestamp"), speaker, text


def split_text(text, limit):
    """Cut text into pieces of at most limit characters, preferring paragraph, then line breaks."""
    pieces = []
    while len(text) > limit:
        cut = text.rfind("\n\n", 0, limit)
        if cut <= 0:
            cut = text.rfind("\n", 0, limit)
        if cut <= 0:
            cut = limit
        pieces.append(text[:cut])
        text = text[cut:].lstrip("\n")
    pieces.append(text)
    return pieces


def build_chunks(messages):
    """Group messages into episodes of at most MAX_CHARS, never splitting a message unless it alone is too long."""
    chunks, current, size = [], [], 0
    for uuid, ts, speaker, text in messages:
        header = f"[{ts}] {speaker}:\n"
        pieces = split_text(text, MAX_CHARS - len(header) - 2)
        for index, piece in enumerate(pieces):
            block = header + piece
            if current and size + len(block) + 2 > MAX_CHARS:
                chunks.append(current)
                current, size = [], 0
            current.append((uuid, index, index == len(pieces) - 1, ts, block))
            size += len(block) + 2
    if current:
        chunks.append(current)
    return chunks


def post(config, token, payload):
    context = ssl.create_default_context(cafile=str(Path(config["ca_file"]).expanduser())) if config.get("ca_file") else None
    request = urllib.request.Request(
        config["url"].rstrip("/") + "/api/learn",
        data=json.dumps(payload).encode("utf-8"),
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT_SECS, context=context) as response:
        return response.status


def main():
    hook_input = {}
    if len(sys.argv) > 1:
        transcript = sys.argv[1]
    else:
        raw = sys.stdin.read()
        hook_input = json.loads(raw) if raw.strip() else {}
        transcript = hook_input.get("transcript_path")
    if not transcript or not Path(transcript).is_file():
        raise SystemExit(f"loom-capture: no session file ({transcript!r})")

    config = load_config()
    session_id = hook_input.get("session_id") or Path(transcript).stem
    messages = list(read_messages(transcript))
    cwd = hook_input.get("cwd")
    if not cwd:
        with open(transcript, encoding="utf-8") as fh:
            for line in fh:
                cwd = json.loads(line).get("cwd")
                if cwd:
                    break
    namespace = namespace_for(cwd, config["namespaces"])
    if namespace is None:
        return  # Folder not mapped: this session is not captured.

    state_path = STATE_DIR / f"{session_id}.json"
    last_uuid = json.loads(state_path.read_text())["last_uuid"] if state_path.exists() else None
    if last_uuid:
        seen = [m[0] for m in messages]
        if last_uuid in seen:
            messages = messages[seen.index(last_uuid) + 1:]
    if not messages:
        return

    token = read_token(config)
    participants = config.get("participants", ["User", "Claude"])
    posted = 0
    for chunk in build_chunks(messages):
        first_uuid, first_piece, _, first_ts, _ = chunk[0]
        content = "\n\n".join(block for *_, block in chunk)
        payload = {
            "content": content,
            "namespace": namespace,
            "source": "claude-code",
            "ingestion_mode": "live_mcp_capture",
            "source_event_id": f"claude-code:{session_id}:{first_uuid}:{first_piece}",
            "occurred_at": first_ts,
            "participants": participants,
            "metadata": {
                "capture": "sessionend-hook",
                "hook_version": HOOK_VERSION,
                "session_id": session_id,
                "cwd": cwd,
                "content_sha256": hashlib.sha256(content.encode("utf-8")).hexdigest(),
            },
        }
        try:
            post(config, token, payload)
        except urllib.error.HTTPError as err:
            body = err.read().decode("utf-8", "replace")[:300]
            log(f"{session_id}: HTTP {err.code} on chunk starting {first_uuid}: {body}")
            break
        except (urllib.error.URLError, OSError) as err:
            log(f"{session_id}: cannot reach {config['url']}: {err}")
            break
        posted += 1
        # Record the last message posted in full, so a failure part-way
        # resumes from the right place.
        done = [uuid for uuid, _, is_last, _, _ in chunk if is_last]
        if done:
            STATE_DIR.mkdir(parents=True, exist_ok=True)
            state_path.write_text(json.dumps({"last_uuid": done[-1], "namespace": namespace}))
    log(f"{session_id}: posted {posted} episode(s) to {namespace}")


if __name__ == "__main__":
    main()
