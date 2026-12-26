# Ollama models for Loom

Loom uses three Ollama models: one for extraction and consolidation
synthesis, one for intent classification, and one for embeddings. On a
32 GB Apple Silicon host all three have to stay loaded at once. If they
don't, Ollama evicts one model to load another, and every query waits for
a reload behind an in-flight extraction (measured: 84 s for one
classification). The Modelfiles here set context sizes small enough for
the three models to fit together.

Why these models: [ADR-009 amendment (2026-12)](../docs/adr/009-extraction-model-for-igpu.md#amendment-2026-12-apple-silicon-tier-chosen-by-bake-off)
has the bake-off numbers.

| Role | `.env` variable | Ollama model | Built from | GPU memory |
|---|---|---|---|---|
| Extraction + synthesis | `EXTRACTION_MODEL` | `gemma4-26b-24k` | `Modelfile.gemma4-26b-24k` (`gemma4:26b`, 24K context) | ~16 GiB |
| Classification | `CLASSIFICATION_MODEL` | `gemma4-e4b-qat-8k` | `Modelfile.gemma4-e4b-qat-8k` (`gemma4:e4b-it-qat`, 8K context) | ~0.5 GiB |
| Embeddings | `EMBEDDING_MODEL` | `nomic-embed-text` | pulled as is | ~0.3 GiB |

### Trial: Qwen3.8 27B for extraction

`Modelfile.qwen3.8-27b-32k` builds the extraction model on trial since
2026-12-19 (ADR-009 amendment). It is more precise than gemma4 but about 3x
slower, so it needs `EXTRACTION_TIMEOUT_SECS=0`. It runs at 32K context so
the 20,480-token thinking cap fits on top of the largest prompts (ADR-009
amendment 2026-12-22):

```bash
ollama pull qwen3.8:27b
```

```bash
ollama create qwen3.8-27b-32k -f ollama/Modelfile.qwen3.8-27b-32k
```

```dotenv
EXTRACTION_MODEL=qwen3.8-27b-32k
EXTRACTION_TIMEOUT_SECS=0
```

Each Modelfile sets its family's recommended sampling: the engine sends no
temperature on extraction calls, so the Modelfile's applies.

## Setup on a new host

Ollama runs natively on the host, not in Docker (ADR-002 amendment: Docker
on macOS cannot reach Metal).

1. Pull the base models:

   ```bash
   ollama pull gemma4:26b
   ```

   ```bash
   ollama pull gemma4:e4b-it-qat
   ```

   ```bash
   ollama pull nomic-embed-text
   ```

   Use the `-it-qat` tag, not bare `gemma4:e4b`. On Apple Silicon the bare
   tag resolves to a 9.5 GB MLX build that does not fit beside the 26B
   model.

2. Build the context-sized variants from the repo root:

   ```bash
   ollama create gemma4-26b-24k -f ollama/Modelfile.gemma4-26b-24k
   ```

   ```bash
   ollama create gemma4-e4b-qat-8k -f ollama/Modelfile.gemma4-e4b-qat-8k
   ```

   A variant is a few-KB manifest over the base model's weights, so this
   uses no extra disk.

3. Point `.env` at them:

   ```dotenv
   EXTRACTION_MODEL=gemma4-26b-24k
   CLASSIFICATION_MODEL=gemma4-e4b-qat-8k
   EMBEDDING_MODEL=nomic-embed-text
   ```

   Restart the engine with `docker compose up -d loom-engine`. A model name
   Ollama doesn't know makes every episode fail with "model not found".

4. Keep the models loaded (next section).

## Keep-alive

By default Ollama unloads a model after 5 idle minutes, and the next
query pays a cold load of 10–30 s for the 26B model. Setting
`OLLAMA_KEEP_ALIVE=-1` keeps loaded models in memory indefinitely.

The Ollama app has no setting for this. Set it in the launchd environment,
then quit and reopen Ollama, because the app reads its environment only
at launch:

```bash
launchctl setenv OLLAMA_KEEP_ALIVE -1
```

**This does not survive a reboot.** To make it persistent, install a
LaunchAgent that sets it at login. Create
`~/Library/LaunchAgents/local.ollama-keepalive.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>local.ollama-keepalive</string>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/launchctl</string>
    <string>setenv</string>
    <string>OLLAMA_KEEP_ALIVE</string>
    <string>-1</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
```

Then load it:

```bash
launchctl load ~/Library/LaunchAgents/local.ollama-keepalive.plist
```

If Ollama opens at login before the agent has run, it starts without the
variable. Quit and reopen it once after login, or remove Ollama from Login
Items and start it after the agent.

## Headless Mac

`ollama/headless-mac.sh` runs Ollama as a system service, so a Mac can serve
models with nobody logged in. It also lets external drives mount before login
and keeps the Mac awake on AC power. It replaces the keep-alive setup above:
the service sets `OLLAMA_KEEP_ALIVE` itself, and login agents don't run
without a login.

See what the Mac is missing (read-only):

```bash
ollama/headless-mac.sh check
```

Preview the changes, using the model folder Ollama uses today:

```bash
ollama/headless-mac.sh install --models /path/to/ollama/models --dry-run
```

The service doesn't read the desktop app's settings. Carry over any that matter
with `--env`, once per setting, for example `--env OLLAMA_CONTEXT_LENGTH=4096`.
The app's current values are on the last `server config` line of
`~/.ollama/logs/server.log`.

Then turn off Ollama's launch at login, quit the app, and install:

```bash
sudo ollama/headless-mac.sh install --models /path/to/ollama/models
```

Test it with a real restart and nobody logged in, not just after installing:
some failures, such as the external drive block below, don't show while someone
is logged in.

`sudo ollama/headless-mac.sh uninstall` removes the service and restores the
previous settings.

- **FileVault.** With FileVault on, nothing starts after a reboot until the
  disk is unlocked. On macOS 26 and later, `ssh user@mac` with the account
  password unlocks it (`man apple_ssh_and_filevault`); SSH keys don't work
  until then. For a planned reboot, `sudo fdesetup authrestart` skips the
  unlock once. After a power cut, someone has to unlock it.
- **External model drive.** macOS may block a service from an external drive
  once nobody is logged in. If the log (`~/.ollama/logs/headless.log`) says
  "operation not permitted", give
  `/Applications/Ollama.app/Contents/Resources/ollama` Full Disk Access in
  System Settings, or move the models to the internal disk.
- **Updates.** The desktop app no longer runs, so it no longer updates
  itself. Update the app by hand, then rerun `install`.

### Loom on another host

Ollama has no authentication, so the service listens on 127.0.0.1 only. A
Loom host reaches it through an SSH tunnel, which also encrypts the traffic.
On the Mac, limit that host's key to the ports it needs in
`~/.ssh/authorized_keys`. `restrict` alone still allows commands, hence
`command`; `permitlisten` blocks tunnels in the other direction. Leave out port
11435 if you don't use the load reporter.

```text
restrict,port-forwarding,permitopen="127.0.0.1:11434",permitopen="127.0.0.1:11435",permitlisten="127.0.0.1:1",command="/usr/bin/false" ssh-ed25519 AAAA... loom-host
```

On a Linux Loom host, bind the tunnel to Docker's bridge address, so
`OLLAMA_URL=http://host.docker.internal:11434` works unchanged:

```bash
ssh -N -o ServerAliveInterval=30 -o ExitOnForwardFailure=yes -L 172.17.0.1:11434:127.0.0.1:11434 -L 172.17.0.1:11435:127.0.0.1:11435 user@mac
```

Run it as a systemd service with `Restart=always`.

### The Mac's load on the Runtime page

Loom can only measure the machine it runs on. To see the Mac's GPU, memory and
CPU as well, install the load reporter on it (`--dry-run` previews):

```bash
sudo ollama/headless-mac.sh install-metrics
```

It runs `host-metrics.py`, copied to `/Library/Application Support/loom-headless`,
as your user on 127.0.0.1:11435; rerun the command after changing the script.
Then set this in Loom's `.env` and recreate the engine:

```text
LLM_HOST_METRICS_URL=http://host.docker.internal:11435/metrics
```

Memory use is counted as Activity Monitor does, without the file cache, and the
page colours it by macOS's memory pressure: a Mac holding a large model sits near
full without being short of memory. Power draw is left out because macOS only
reports it to root.

## Verify

Run `ollama ps` after a few episodes have been processed and a query has
run:

```text
NAME                        SIZE      PROCESSOR    CONTEXT    UNTIL
gemma4-26b-24k:latest       16 GB     100% GPU     24576      Forever
gemma4-e4b-qat-8k:latest    467 MB    100% GPU     8192       Forever
nomic-embed-text:latest     336 MB    100% GPU     2048       Forever
```

What to check:

- **All three listed at the same time.** If one disappears whenever
  another loads, they don't fit together. Reduce a context size.
- **`100% GPU`.** A CPU/GPU split means the model spilled out of the
  Metal budget and runs several times slower.
- **`UNTIL` reads `Forever`.** If it shows a countdown, keep-alive isn't
  set in Ollama's environment.

## Memory headroom (32 GB Apple Silicon)

- **The Metal budget is about 25 GiB of the 32 GB.** The three models use
  about 17 GiB, leaving room for the 26B model's KV cache to grow toward
  its 24K context.
- **Why 24K for the extractor.** At its default 32K context the 26B model
  takes 20.5 GiB, which leaves no room for the classifier. 24K still
  covers the largest stored episode (~59K chars, ~18K tokens) plus the
  fact prompt and the 4,096-token output cap. If episodes get larger,
  raise the context and re-check `ollama ps`. The 8K embedding cap
  (ADR-011) is separate and unaffected.
- **Raising the GPU limit.** `sudo sysctl iogpu.wired_limit_mb=27648`
  lets Metal wire more memory. Ollama reads the limit only at launch, and
  the setting resets on reboot. The setup above fits without it.
- **Docker.** The containers use well under 1 GB. Docker Desktop's VM
  reserves whatever its memory slider says, and that memory is then
  unavailable to the models. About 6 GB leaves enough room for builds.

## Choosing a different model

Measure on your own episodes before changing `EXTRACTION_MODEL`.
`cli/extraction-bakeoff.py` replays real episodes against candidate
models with the engine's prompts, schemas and request settings (thinking
on, no temperature, 20,480-token cap, no timeout by default), and with the
production classifier and embedder kept loaded. A target is
`label,url,model`, so it also compares one model across servers, such as
Ollama against oMLX.

1. Dump the schemas the engine sends (no database needed), from
   `loom-engine/`:

   ```bash
   LOOM_SCHEMA_DUMP=/tmp/loom-schemas.json cargo test --lib dump_extraction_schemas -- --ignored
   ```

   If you have no host Rust toolchain, run it in the `rust` image with
   `-e LOOM_SCHEMA_DUMP=/src/schemas.json`.

2. Stop the engine so its worker doesn't queue requests ahead of the
   bake-off:

   ```bash
   docker compose stop loom-engine
   ```

3. Run the bake-off:

   ```bash
   cli/extraction-bakeoff.py --schemas /tmp/loom-schemas.json --models gemma4-26b-24k qwen3.8:27b --per-bucket 2 --out bakeoff.jsonl
   ```

   For another server, use `--target label,url,model` (repeatable) and
   check it first with `--smoke`: reasoning appears with thinking on and a
   schema, thinking off is honoured, the supersession judge cases come out
   as expected, and a cap reports `finish_reason: "length"`.
   `--concurrency N` keeps N episodes in flight, which only helps if the
   server accepts that many at once (`OLLAMA_NUM_PARALLEL`).

A model passes an episode if both stages end with `finish_reason = stop`
and valid JSON (add `--timeout 300` to hold it to the engine's default
extraction timeout). The JSONL output keeps every fact for blind
labelling. Read the extracted entity names too: a model
that passes but extracts numbers and percentages as entities is worse
than one that is a little slower.

## Cleanup

Models that were pulled for the bake-off and aren't used now can be
removed. For example:

```bash
ollama rm qwen3.8:27b
```

Check `ollama list` first. `gemma4:26b` and `gemma4:e4b-it-qat` hold the
weights behind the two variants, so keep them.
