# Loom bootstrap

Vendor-export parsers that seed historical memory into Loom as Mode 2
(`vendor_import`) episodes. Each parser is a thin Python script that:

1. Asserts a pinned schema on its input export. On mismatch, it fails
   loudly with the specific field name. **No best-effort fallback.**
2. Emits one `POST /api/learn` per episode with:
   - `ingestion_mode: "vendor_import"`
   - `parser_version: "<name>@<semver>"`
   - `parser_source_schema: "<export_schema_name>"`
   - `content`: verbatim excerpt from the export (transcript message,
     conversation body, audit record, etc.) — never a rewritten summary.

The schema-assertion layer is deliberately strict. Vendor exports drift:
Claude.ai's account export has rotated field names between versions,
ChatGPT's export has added/dropped metadata blocks, Microsoft's Purview
audit schema has evolved through GA cadences. A parser that "tolerates
missing fields" quietly imports partial data and leaves the user with
an authority model full of silent gaps. Don't do that — fail loud,
surface the error, let the user decide to retry / skip / halt.

## Catalog

| Parser | Asserted schema | Supported client(s) |
|--------|-----------------|---------------------|
| [`claude_code_parser.py`](claude_code_parser.py) | `claude_code_jsonl_v2` | Claude Code (local session JSONL) |
| [`claude_ai_parser.py`](claude_ai_parser.py) | `claude_ai_export_v2` | Claude Desktop / Claude.ai (account data export) |
| [`chatgpt_parser.py`](chatgpt_parser.py) | `chatgpt_export_v1` | ChatGPT (Data Controls export `conversations.json`) |
| [`github_copilot_parser.py`](github_copilot_parser.py) | — (stub) | GitHub Copilot — no export available; stub exits with pointer to live-capture path |
| [`m365_copilot_parser.py`](m365_copilot_parser.py) | `m365_copilot_audit_v1` | Microsoft 365 Copilot (Purview Content Search / eDiscovery export) |

Episode granularity differs by parser. `claude_code_parser.py` splits
each session file into chunks of at most 4 KiB at record boundaries (a
single record larger than that becomes its own oversized chunk) and
posts one episode per chunk, skipping `file-history-snapshot` and
`queue-operation` records. Tool-heavy Claude Code JSONL tokenizes at
roughly one character per token, so larger chunks overflow the
embedding and extraction context windows. The Claude.ai and ChatGPT
parsers post one episode per conversation; the M365 parser posts one
per audit record.

Claude Code is the reference because its local JSONL is the most stable
export surface — the file format is driven by the CLI's own write path,
not a cloud product's feature flags. The other parsers target cloud
export schemas and will need their pinned versions bumped when the
vendor rotates fields.

For the per-client integration context each parser belongs to, see
[`docs/clients/`](../docs/clients/).

## Degraded-mode contract

When a schema assertion fails, the parser:

1. Prints a single-line error naming the specific field (e.g.
   `claude_ai_export_v2: missing conversations[].chat_messages[].created_at`).
2. Exits non-zero.
3. Does not retry, does not silently skip, does not best-effort parse.

Previously-ingested episodes from the same export remain in Loom, and
re-runs are safe: `/api/learn` dedups on
`(namespace, source, source_event_id)` and on `content_hash` within the
namespace, so re-ingesting an overlapping export only adds what is new.

## Running a parser

Every parser reads `LOOM_URL` and `LOOM_TOKEN` from the environment and
takes `--namespace` as a required flag. Input flags are parser-specific:
`--session-dir` (Claude Code, defaults to `~/.claude/projects`),
`--export` (Claude.ai, ChatGPT, or a single M365 file), and
`--export-dir` (an M365 bundle; mutually exclusive with `--export`).

`LOOM_URL` is the base URL — the parsers append `/api/learn`. Through
Caddy that is `https://<host>`; straight to the engine (bypassing Caddy)
it is `http://<host>:8080`.

For localhost development where Caddy serves a self-signed cert via its
local CA, set `LOOM_TLS_INSECURE=1` so Python's urllib tolerates the
cert. Leave it unset in production — the env var is an opt-in-per-run
bypass, not a default, precisely so a real deployment with a real cert
does not silently skip verification.

```bash
export LOOM_URL="https://loom.yourdomain.com"
export LOOM_TOKEN="your-bearer-token"
# Localhost / self-signed dev only:
# export LOOM_TLS_INSECURE=1

# Claude Code local JSONL sessions
python3 bootstrap/claude_code_parser.py \
    --session-dir ~/.claude/projects \
    --namespace my-project

# Claude.ai / Claude Desktop account export
python3 bootstrap/claude_ai_parser.py \
    --export ~/Downloads/claude-data-export/conversations.json \
    --namespace my-project

# ChatGPT Data Controls export
python3 bootstrap/chatgpt_parser.py \
    --export ~/Downloads/chatgpt-data-export/conversations.json \
    --namespace my-project

# Microsoft 365 Copilot Purview export bundle
python3 bootstrap/m365_copilot_parser.py \
    --export-dir ~/Downloads/m365-purview-export/ \
    --namespace my-tenant
```

See each parser's `--help` for its specific flags.
