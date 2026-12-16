# Claude Desktop + Loom

Claude Desktop is Anthropic's consumer + Pro + Team app. It supports
MCP over HTTP via `claude_desktop_config.json`, and its account data
export is the path for backfilling historical conversations.

Unlike Claude Code, Desktop has no session hook — there is no way to
capture every conversation automatically at its close. Live capture on
this client is selective: the model calls `loom_learn` when the user
asks it to, following the Projects instructions.

## Live MCP capture

Servers in `claude_desktop_config.json` are launched as local stdio
processes — the file has no way to point Desktop straight at an HTTP
MCP endpoint with a static bearer header. The established bridge is [`mcp-remote`](https://www.npmjs.com/package/mcp-remote), a
small Node shim that Claude Desktop spawns via stdio and that speaks
HTTP to Loom.

Copy [templates/claude_desktop_config.example.json](../../templates/claude_desktop_config.example.json)
into the client's config file:

- **macOS:** `~/Library/Application Support/Claude/claude_desktop_config.json`
- **Windows:** `%APPDATA%\Claude\claude_desktop_config.json`
- **Linux:** `~/.config/Claude/claude_desktop_config.json`

```json
{
  "mcpServers": {
    "loom": {
      "command": "npx",
      "args": [
        "-y",
        "mcp-remote",
        "https://loom.yourdomain.com/mcp",
        "--header",
        "Authorization:${LOOM_AUTH_HEADER}"
      ],
      "env": {
        "LOOM_AUTH_HEADER": "Bearer REPLACE_WITH_LOOM_BEARER_TOKEN",
        "NODE_TLS_REJECT_UNAUTHORIZED": "0"
      }
    }
  }
}
```

Replace the bearer token and URL. Restart Claude Desktop — it rereads
the config at launch and respawns the `mcp-remote` process, which then
connects to Loom via the JSON-RPC 2.0 MCP dispatcher at `POST /mcp`.

The server hardcodes `ingestion_mode = live_mcp_capture` at the MCP
boundary, same as every other MCP transport.

### Self-signed cert handling

The `NODE_TLS_REJECT_UNAUTHORIZED=0` env var tells Node to tolerate
Caddy's self-signed localhost cert. Remove that line once you are
deploying Loom behind a real domain with a Let's Encrypt cert — leaving
certificate verification disabled in production is the kind of thing
that shows up in a post-incident review.

### Token placement

Claude Desktop itself does **not** expand `${ENV_VAR}` in this file,
but `mcp-remote` does: it replaces `${NAME}` inside a `--header` value
with that variable from its own environment, which is the `env` block
above. Keeping the token in `env` and the header as
`Authorization:${LOOM_AUTH_HEADER}` also avoids a known problem with
spaces inside `args` on Windows. Write the header with no space after
the colon. A `${…}` reference to a variable that is not in `env` is
sent to Loom literally and auth fails.

### Plain HTTP on a LAN

If clients reach the engine directly on port 8080 (bypassing Caddy, so
no TLS), use `http://<host>:8080/mcp` and add `--allow-http` to `args` —
`mcp-remote` refuses non-HTTPS URLs other than localhost without it.
The bearer token then crosses the network in clear text; prefer Caddy's
HTTPS endpoint where you can.

### Troubleshooting: "Dynamic Client Registration rejected (HTTP 404)"

This error in the `mcp-remote` log almost always means **the token is
wrong**, not that OAuth is misconfigured. When Loom answers a request
with 401, `mcp-remote` assumes the server wants an OAuth sign-in and
tries to register a client; Loom deliberately returns 404 on the OAuth
discovery and registration paths, so that attempt fails with this
message. Compare the token in `env` with `LOOM_BEARER_TOKEN` in the
server's `.env`, then check it directly:

```bash
curl -s -o /dev/null -w "%{http_code}\n" -X POST https://loom.yourdomain.com/mcp \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

200 means the token is good; 401 means it does not match the server.
Restart Claude Desktop after editing the config.

## Discipline block — Projects instructions

Claude Desktop Projects has an "Instructions" field that the model
treats as a system prompt for every chat in that project. To set one up:

1. Register the `loom` MCP server (above) and restart Desktop. Confirm the
   four tools (`loom_learn`, `loom_think`, `loom_recall`, `loom_forget`)
   appear in a new chat's tools menu.
2. Projects → [your project] → Edit project → Instructions. Paste the block
   below the `---` in
   [templates/claude_desktop_projects_instructions.md](../../templates/claude_desktop_projects_instructions.md).
3. Replace `your-project-namespace` on the last line. One namespace per
   Project is the usual mapping.
4. Smoke-test in a chat inside the Project: ask it to save a sentence
   verbatim, check the episode lands in the dashboard with
   `source = claude-desktop` and the right namespace, then (after
   extraction settles) ask a question that should hit it.

MCP servers are registered app-wide, not per Project; only the namespace
and the discipline live in the Project instructions. Chats outside a
Loom-configured Project still see the tools but have no namespace or
verbatim rule — don't use Loom from them.

The key line is "Do not summarize, paraphrase, or reconstruct. Do not
pass your own descriptions of what was discussed. Only pass raw content
authored by me or quoted verbatim from source material I provided."
That sentence is load-bearing — it's the only thing standing between
Desktop's "let me summarize our conversation" tendency and the authority
hierarchy. See [ADR-005](../adr/005-verbatim-content-invariant.md).

## Vendor import — Claude.ai account export

Claude.ai (the web app backing Desktop conversations) has an account
data export under **Settings → Privacy → Export data**. You receive a
zip containing `conversations.json` after a short delay.

The [bootstrap/claude_ai_parser.py](../../bootstrap/claude_ai_parser.py)
parser asserts the `claude_ai_export_v2` schema on each conversation,
emits one episode per conversation (not per message — keeping causal
order for the extractor), and fails loud on any schema drift.

```bash
export LOOM_URL="https://loom.yourdomain.com"
export LOOM_TOKEN="your-bearer-token"

python3 bootstrap/claude_ai_parser.py \
    --export ~/Downloads/claude-data-export/conversations.json \
    --namespace my-project
```

Schema drift (Claude.ai rotates field names periodically) causes the
parser to exit non-zero with the specific failing field named. No
best-effort fallback — see the [degraded-mode contract](../../bootstrap/README.md#degraded-mode-contract).

## Namespaces

Claude Desktop has no working-directory concept. Pick a namespace per
Project (or per topical area) and let the Projects instructions carry
it — the template reserves a `Namespace:` line for you to fill in.

## Known gaps

- **No session-end hook.** Live capture depends on the model's
  discipline to call `loom_learn` when you ask. Desktop sessions that
  ended without a `loom_learn` call are lost to live capture; they only
  enter Loom via the account export, if at all.
- **Selective capture is lossy by design.** The Desktop path is "save
  the things I pointed at." Everything else goes through the
  exhaustive-capture gap. If you need every turn, use Claude Code with
  the SessionEnd hook instead.
- **Vendor export cadence is user-driven.** You have to re-request the
  export when you want new conversations backfilled. The parser dedups
  by content hash, so re-ingesting the overlap is free.
- **`source` field omission.** `loom_learn` requires three fields:
  `content`, `namespace`, and `source`. Models that have not been given
  explicit instructions to include `source` will omit it, and the server
  will return a validation error. The Projects instructions template
  (`templates/claude_desktop_projects_instructions.md`) now includes this
  instruction — if you pasted an older version of the template, update it.
- **Desktop only — not claude.ai web or mobile.** Projects sync across
  surfaces, but the `mcp-remote` bridge runs locally inside Desktop, so
  the same Project opened in a browser or on mobile has no Loom tools.
  claude.ai's remote custom connectors would reach Loom directly, but they
  authenticate with OAuth and Loom accepts only a static bearer token, so
  that path is not wired up. The Projects template tells the model to say
  when the tools are missing rather than pretend it saved anything.
