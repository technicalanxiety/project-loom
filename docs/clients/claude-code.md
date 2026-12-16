# Claude Code + Loom

Claude Code is Anthropic's terminal / IDE harness. It ships native MCP
support, can run shell hooks on session lifecycle events, and writes
session transcripts to local JSONL — all three of which Loom uses.

## Live MCP capture

Register Loom as an MCP server in Claude Code:

```bash
export LOOM_BEARER_TOKEN="your-token-here"

claude mcp add --transport http --scope user loom https://localhost/mcp \
  --header "Authorization: Bearer $LOOM_BEARER_TOKEN"
```

Use `--scope project` instead to write a shareable `.mcp.json` at the
repo root (keep the token out of it — reference an env var, below), or
omit `--scope` for a local, this-project-only registration. Or edit
`.mcp.json` directly:

```json
{
  "mcpServers": {
    "loom": {
      "type": "http",
      "url": "https://localhost/mcp",
      "headers": {
        "Authorization": "Bearer ${LOOM_BEARER_TOKEN}"
      }
    }
  }
}
```

Claude Code expands `${VAR}` in `.mcp.json` from its own environment.
The URL is `/mcp` with **no trailing slash** — the engine routes the
JSON-RPC dispatcher at exactly `POST /mcp`, and `/mcp/` returns 404.

Verify:

```bash
curl -sk https://localhost/api/health | jq '.status'   # "ok"

curl -sk -X POST https://localhost/mcp/loom_recall \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $LOOM_BEARER_TOKEN" \
  -d '{"entity_names": ["test"], "namespace": "default"}' | jq
```

The server hardcodes `ingestion_mode = live_mcp_capture` at the MCP
boundary. A client cannot claim any other mode through this transport.

## Discipline block — project CLAUDE.md

Drop [templates/CLAUDE.md](../../templates/CLAUDE.md) into the project's
`CLAUDE.md` (or append to it). It establishes the rule Claude needs to
follow on this transport: `loom_learn` is only for verbatim content, and
exhaustive capture is the hook's job, not the model's.

## Exhaustive live capture — SessionEnd hook

Claude Code can run a shell hook after every session. The shipped hook
at [templates/loom-capture.sh](../../templates/loom-capture.sh) reads
the raw session JSONL from disk and POSTs it to `/api/learn` verbatim
with `ingestion_mode = live_mcp_capture`. No LLM inference at the
boundary — the transcript is the transcript.

Install:

```bash
cp templates/loom-capture.sh ~/.claude/hooks/loom-capture.sh
chmod +x ~/.claude/hooks/loom-capture.sh
```

Add to `~/.claude/settings.json`:

```json
{
  "hooks": {
    "SessionEnd": [
      {
        "hooks": [
          { "type": "command", "command": "~/.claude/hooks/loom-capture.sh" }
        ]
      }
    ]
  }
}
```

Claude Code hands the hook a JSON object on stdin; the script reads the
session file from its `transcript_path` field (it needs `jq`).

Export the env vars (the hook refuses to run without them):

```bash
export LOOM_URL="https://localhost"
export LOOM_TOKEN="your-bearer-token"
export LOOM_NAMESPACE="your-project-namespace"
```

The hook derives its `source_event_id` from the session file's path +
mtime, so re-running it on the same session is a no-op at the
content-hash layer within the configured namespace.

## Vendor import — bootstrap from local JSONL

If you have Claude Code sessions on disk that predate the hook, backfill
them with [bootstrap/claude_code_parser.py](../../bootstrap/claude_code_parser.py).
It walks every `*.jsonl` under `~/.claude/projects/` (recursively),
asserts the `claude_code_jsonl_v2` envelope (`type` + `sessionId`) on
each record, skips `file-history-snapshot` and `queue-operation`
records, and splits each session at record boundaries into chunks of
at most 4 KiB. Each chunk is one `vendor_import` episode with
`source_event_id = claude-code-bootstrap:<relative path>:<chunk index>`.
The small chunk size is deliberate: tool-heavy JSONL tokenizes at about
one character per token, and larger chunks overflow the embedding and
extraction context windows.

```bash
export LOOM_URL="https://localhost"
export LOOM_TOKEN="your-bearer-token"
export LOOM_TLS_INSECURE=1   # only for Caddy's self-signed localhost cert

python3 bootstrap/claude_code_parser.py \
    --session-dir ~/.claude/projects \
    --namespace my-project
```

Chunks are deduped by content hash within the namespace plus
`(namespace, source, source_event_id)`, so this is safe to re-run. The
hook and the parser use different `source_event_id` schemes and chunk
differently, so a session captured by both is stored twice — once as
one whole-session `live_mcp_capture` episode, once as `vendor_import`
chunks. Backfill only sessions that predate the hook.

## Namespaces

Pick a consistent namespace per project (usually the repo name) and use
it across all `loom_learn` / `loom_think` / `loom_recall` / `loom_forget` calls.
Namespace isolation is strict — memory in `namespace=a` is invisible to
queries in `namespace=b`.

## Known gaps

- Claude Code's per-project namespace is set by your discipline, not
  derived automatically from the working directory. Set `LOOM_NAMESPACE`
  per-project in your shell rc or a direnv file.
- The hook fires after the session ends — in-session `loom_learn` calls
  during the conversation still need discipline to pass verbatim content.
  See [ADR-005](../adr/005-verbatim-content-invariant.md).
- The hook posts a whole session as **one** episode, unchunked. Only the
  first 8K characters are embedded ([ADR-011](../adr/011-bounded-inputs-constrained-outputs.md)),
  and a multi-megabyte session can overflow the extraction model's
  context window and end up `failed` after the retry budget
  ([ADR-007](../adr/007-episode-processing-retry-backoff.md)). The
  bootstrap parser chunks at 4 KiB for this reason; the hook does not
  yet.
