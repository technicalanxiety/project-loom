# CLAUDE.md — project context for Claude Code sessions

This file is auto-loaded by Claude Code when working in this repo. It
documents the invariants and conventions you need to respect when making
changes.

For **integration setup** (how to wire Loom to Claude Code, Claude
Desktop, ChatGPT, GitHub Copilot, or M365 Copilot as an MCP memory
server), see [docs/clients/](docs/clients/). Each client has its own
guide.

---

## What Loom is

Project Loom is a PostgreSQL-native memory compiler for AI workflows.
It ingests episodes (verbatim interaction records), extracts entities
and facts, and compiles context packages for AI queries. It runs as
four Docker containers — loom-engine (Rust / axum / sqlx), loom-dashboard
(React SPA), PostgreSQL 17 with pgvector, and Caddy as the reverse proxy —
plus Ollama for local LLM inference, native on the host by default
(ADR-002 amendment; required on Apple Silicon for Metal).

This is **personal infrastructure**, not a maintained product. No PRs
reviewed, no issues answered. See [PROJECT-STANCE.md](PROJECT-STANCE.md).

## Load-bearing invariants — do not break

### Three-mode ingestion taxonomy

Every episode carries exactly one `ingestion_mode`:

| Mode | Path | Ranking coefficient |
|------|------|---------------------|
| `user_authored_seed` | `cli/loom-seed.py` posts user-authored markdown | 0.8 |
| `vendor_import` | `bootstrap/*.py` parsers post vendor-export excerpts with `parser_version` + `parser_source_schema` | 0.6 |
| `live_mcp_capture` | MCP `loom_learn` (server-hardcoded) or SessionEnd hook POST to `/api/learn` | 1.0 |

No `llm_reconstruction` mode exists. See
[ADR-004](docs/adr/004-ingestion-modes.md).

### Verbatim content invariant

Episode `content` must be verbatim — a transcript excerpt, a vendor
export excerpt, or user-authored prose. **Never** LLM summaries,
paraphrases, or reconstructions. The rule is not enforceable at runtime;
it's enforced by shipped templates, discipline, and the ADR. See
[ADR-005](docs/adr/005-verbatim-content-invariant.md). When editing
any template, docs, or client guide, preserve the "do not summarize,
paraphrase, or reconstruct" language — it's load-bearing.

### Namespace isolation

Memory in `namespace=a` is invisible to queries in `namespace=b`. No
cross-namespace retrieval. Every episode, entity, fact, procedure, and
summary belongs to exactly one namespace.

Idempotency keys are namespace-scoped too. `source_event_id` dedup is
`(namespace, source, source_event_id)`, not global. Re-ingesting the
same vendor export, seed file, or hook event into a second namespace must
create/use the row in that namespace, never return a row from another
namespace.

### Entity identity is the name within a namespace

An entity is unique on `(namespace, lower(name))` among live entities;
`entity_type` is an attribute, not part of identity. Exact and alias
resolution ignore type; only the semantic pass compares within one type.
Merge entities through the SQL function `loom_merge_entities`, never with
ad-hoc UPDATEs. See [ADR-015](docs/adr/015-entity-identity-by-name.md).

### MCP server hardcodes `live_mcp_capture`

The MCP handler ignores whatever `ingestion_mode` a client sends and
sets it to `live_mcp_capture`. Clients cannot forge the mode through
this transport. Do not add an override path.

### Episode processing state machine

Every episode carries a `processing_status` that moves through:
`pending` → `processing` → (`completed` | `failed`). The legacy
`processed BOOLEAN` column is kept in sync with `completed` for read-side
compatibility but is no longer authoritative — new code must consult
`processing_status`.

The worker:
1. Polls `pending` rows whose `processing_last_attempt` is NULL or older
   than `EPISODE_BACKOFF_BASE_SECS * 2^processing_attempts` seconds,
   never-attempted first, then by `occurred_at` (supersession needs
   history replayed in time order, ADR-019).
2. Atomically claims each row (pending → processing, increment attempts,
   stamp `last_attempt = NOW()`) via a conditional UPDATE, so two
   workers cannot both pick up the same episode. The poll loop does this
   itself, one row per free slot, before spawning the task; claiming inside
   the task loses the time order.
3. On success: status → `completed`, `last_error` cleared.
4. On failure: if `processing_attempts >= EPISODE_MAX_ATTEMPTS` (default
   5), status → `failed` and retries stop. Otherwise status → `pending`
   and the backoff predicate excludes the row until its window elapses.
5. Each claimed run is capped at `CLAIM_DEADLINE` (45 min). Once a minute
   the loop releases `processing` rows whose claim is older than
   `STALE_CLAIM_SECS` (60 min) through the same rule as step 4, so a
   crash or restart mid-flight cannot strand a row. Keep the stale bound
   above the deadline.

Do not add states, short-circuit the backoff, or retry `failed` rows
without going through `requeue_episode` (which resets the counter). The
whole point is to bound external LLM load for deterministically-bad
episodes — a poison pill (e.g. content too large for nomic-embed-text's
context window) must eventually stop consuming cycles. See
[ADR-007](docs/adr/007-episode-processing-retry-backoff.md).

Processing retries must also be idempotent. Any database side effect that
can happen before `mark_episode_processed` must tolerate re-entry after a
later failure. In particular, exact fact/triple/provenance rows must not
duplicate, retry-returned non-current facts must not re-run supersession,
and episode links on entities/procedures must not inflate provenance or
observation counts.

## Coding conventions for this repo

- **Rust**: stable, tokio + axum 0.8 + sqlx 0.9. The `ring` crypto
  provider is installed at startup (see `src/crypto.rs`) — do not
  pull in `aws-lc-sys`. SQL goes through sqlx's runtime-checked
  `query`/`query_as` functions, not the compile-time macros, so builds
  need no database or `.sqlx` offline data. Integration tests are what
  catch SQL errors.
- **Dashboard**: React 19 + Vite 8 + TypeScript 6 + vitest 4 + biome 2.
- **No defensive coding beyond system boundaries.** Don't validate
  internal invariants that the type system or DB constraints already
  enforce. Validate user input at REST / MCP handlers and trust
  downstream.
- **No backwards-compat shims.** This is single-operator infrastructure;
  change the call sites, don't add compatibility layers.
- **Comments are the exception.** Only when the "why" is non-obvious —
  a hidden constraint, a subtle invariant, a workaround for a specific
  bug. No comments restating what the code does.

## Testing

```bash
# Unit + property tests
cd loom-engine && cargo nextest run

# Integration tests (need the test DB running)
docker compose -f docker-compose.test.yml up -d postgres-test
cd loom-engine && DATABASE_URL_TEST=postgres://loom_test:loom_test@localhost:5433/loom_test \
  cargo nextest run --profile integration

# Dashboard
cd loom-dashboard && npm test

# Lint
cd loom-engine && cargo clippy -- -D warnings && cargo fmt --check
cd loom-dashboard && npx biome check src/
```

GitHub runs all of these on pull requests and on `main`; images are published
only from `main`, after both test jobs pass.

Integration tests hit a real PostgreSQL — do not mock the DB. We got
burned once by mocked tests passing while a prod migration was broken.

## Where the pieces live

| Thing | Location |
|-------|----------|
| Engine source | `loom-engine/src/` |
| DB migrations | `loom-engine/migrations/` (001–028+) |
| Consolidation worker | `loom-engine/src/worker/consolidator.rs` |
| Consolidation prompt | `loom-engine/prompts/consolidation.txt` |
| Dashboard SPA | `loom-dashboard/src/` |
| Per-client integration guides | `docs/clients/` |
| Architecture Decision Records | `docs/adr/` |
| Bootstrap parsers (vendor imports) | `bootstrap/` |
| Client templates (configs, hooks, instructions) | `templates/` |
| Seed CLI | `cli/loom-seed.py` |
| Extraction model bake-off harness | `cli/extraction-bakeoff.py` |
| Ollama Modelfiles (context-sized models) | `ollama/` |
| Benchmark seed corpus | `loom-engine/seed/benchmark/` |

## When in doubt

- **Integrating a new client?** Read [docs/clients/README.md](docs/clients/README.md)
  for the checklist. Every client needs a guide, a template, and
  (ideally) a bootstrap parser.
- **Touching ingestion?** Re-read [ADR-004](docs/adr/004-ingestion-modes.md)
  and [ADR-005](docs/adr/005-verbatim-content-invariant.md) before
  making changes.
- **Touching retrieval?** The four-dimension ranker (relevance 0.40,
  recency 0.25, stability 0.20, provenance 0.15) and the provenance
  coefficient (live 1.0, seed 0.8, vendor 0.6) are tuned. Don't
  retune without benchmark evidence. Verbatim episode passages
  ([ADR-017](docs/adr/017-passage-retrieval.md)) are searched on every
  query, outside the three-profile cap; a passage is an exact slice of
  its episode, built by a one-minute scheduler task, and forgetting an
  episode deletes its passages. Measure recall changes with
  `cli/recall-eval.py` (question sets stay outside the repo). Every
  embedding call names an `EmbeddingRole`: nomic's `search_query: ` on
  queries, `search_document: ` on passages, facts, episodes and
  summaries, and no prefix on entities and procedures, whose vectors are
  merge probes with tuned thresholds (ADR-017 amendment). Changing a
  stored text's role means re-embedding that table.
- **Touching the LLM client or extraction prompts?** Re-read
  [ADR-009](docs/adr/009-extraction-model-for-igpu.md) and its 2026-12
  amendment (models chosen by bake-off: `gemma4:26b` at 24K context for
  extraction and synthesis, `gemma4:e4b-it-qat` at 8K for classification,
  `nomic-embed-text` for embeddings, all co-resident; built from
  [ollama/](ollama/README.md)) and [ADR-011](docs/adr/011-bounded-inputs-constrained-outputs.md)
  (8K embedding char cap + adaptive context-length retry, schema-constrained extraction via
  `response_format: json_schema`). Invariants: the JSON Schema must cover
  every key the prompt example shows, in the same order — the grammar
  forbids omitted keys, and a gap makes the model loop until the
  4,096-token output cap (`LlmError::OutputTruncated`). Each schema call
  passes a `Thinking` mode: extraction (entities and facts) runs
  `Thinking::On` — no temperature sent, so the Modelfile's sampling
  applies (gemma4 1.0/0.95, Qwen3.8 0.6/0.95; at 0.1 gemma4's reasoning
  loops), 20,480-token cap (prompt plus cap must fit the context, hence the
  32K Qwen build); classification, synthesis, the fact
  check and the supersession judge run `Thinking::Off`
  (`reasoning_effort: "none"`, 0.1, 4,096), or the
  thinking model spends the cap reasoning and returns no JSON.
  Doc comments on schema types become schema descriptions sent to the
  model; put rationale in `//` comments. Extraction calls time out after
  `EXTRACTION_TIMEOUT_SECS` (default 300, 0 = none, bounded by the claim
  deadline); every other call keeps the fixed 300 s `REQUEST_TIMEOUT`.
  Timeouts are not retried in-client. `qwen3.8-27b-32k` is on trial as
  the extraction model (ADR-009 amendments 2026-12-19 and 2026-12-22). Before
  changing `EXTRACTION_MODEL`, run `cli/extraction-bakeoff.py` on real
  episodes rather than choosing by reputation.
- **Touching the MCP wire protocol?** Re-read [ADR-008](docs/adr/008-mcp-wire-protocol.md).
  The JSON-RPC dispatcher at `POST /mcp` and the per-tool REST
  endpoints share handler code; the server hardcodes
  `ingestion_mode = live_mcp_capture` at both entry points.
- **Touching the dashboard's Runtime page or telemetry?** Re-read
  [ADR-010](docs/adr/010-streaming-telemetry.md). The SSE stream at
  `/dashboard/api/stream/telemetry` pushes a `TelemetrySnapshot` every
  second from an in-process ring buffer — no time-series store.
  In-flight episodes come from the `ActiveEpisodes` registry, written by
  the processor through an `EpisodeProgress` guard that unregisters on drop;
  report new pipeline stages through that guard. The LLM host's CPU, memory and
  GPU come from `ollama/host-metrics.py` on that machine, polled by
  `telemetry/llm_host.rs` when `LLM_HOST_METRICS_URL` is set. An `/api/ps`
  timeout means Ollama is busy (it holds the request while loading a model),
  not that no model is loaded. Prompt/response capture is
  proposed in [ADR-016](docs/adr/016-llm-call-inspection.md), not built.
- **Touching predicates or supersession?** Re-read
  [ADR-019](docs/adr/019-open-predicates-and-judged-supersession.md).
  There is no predicate registry: the extractor writes its own specific
  snake_case predicates, and nothing may validate or map them against a
  vocabulary. The object must be one the fact needs: a statement with no
  clear object is skipped, never padded, and conditions stay in the
  predicate. Padding comes in bursts, so judge prompt changes on repeated
  runs with shuffled entity names. After each episode's facts are written, one
  schema-constrained call (`prompts/supersession.txt`, `EXTRACTION_MODEL`,
  `Thinking::Off`) judges which current facts sharing an entity the new
  ones supersede; at most 80 candidates, dated by their source episodes'
  `occurred_at` (fact `valid_from` is insert time), and a fact is never
  retired by one asserted earlier. The judge is biased toward leaving facts
  alone, and its failure is logged without failing the episode. The user has
  the final say ([ADR-021](docs/adr/021-user-review-of-supersessions.md)):
  calls apply at once, the dashboard's Supersessions page restores or keeps
  them, and a restored pair must never be retired again by the judge, so
  every judge-driven supersession goes through `apply_supersessions`.
- **Touching the fact check?** Re-read
  [ADR-020](docs/adr/020-fact-check-before-storage.md). Between extraction
  and storage, one schema-constrained call per 50 facts
  (`prompts/fact_check.txt`, `EXTRACTION_MODEL`, `Thinking::Off`) checks the
  facts against the episode text. Only an explicit `unsupported` drops a
  fact; a failed call keeps its facts and is logged without failing the
  episode. Rejected facts are listed as `rejected_facts` in the episode's
  `extraction_metrics`, and `forget_episode` removes them. Measure prompt
  changes against labelled facts before shipping them.
- **Touching speaker labels or the owner setting?** Re-read
  [ADR-022](docs/adr/022-owner-name-in-extraction.md). When
  `loom_namespace_config.owner_name` is set and the episode has `Human:` or
  `User:` lines, `prompts/owner_note.txt` is appended to the entity, fact and
  fact-check prompts; all three must get it. Never rewrite the labels in the
  content (ADR-005). The name must match the owner's existing entity. Keep the
  note narrow: a broader wording cost good facts that had nothing to do with
  the owner.
- **Touching definitions?** Re-read
  [ADR-023](docs/adr/023-definitions-in-the-fact-check.md).
  `loom_definitions` says what a thing is and who created it, in the user's
  words. Only `approved` rows have any effect, and only the user approves
  them. They go to the fact check alone, as a reason to reject a fact and
  never as support for one; the extractor must never see them, or it uses
  them as filler. With no matching definition the fact-check prompts must stay
  exactly as they are without the feature.
- **Touching the consolidation pipeline or summaries?** Re-read
  [ADR-012](docs/adr/012-consolidation-and-active-forgetting.md). Key
  invariants: summaries are derived artifacts (not episode content — ADR-005
  still applies); every claim in a synthesis must cite a fact from the
  cluster by its prompt label (`F1`…`Fn`, mapped back to UUIDs in code; the
  hallucination guard rejects unknown labels); invalidated summaries
  are soft-deleted after `summary_invalidation_ttl_days` (default 30), not
  immediately. Recall suppresses all of a summary's source facts once it
  is admitted, so `source_facts` holds only the facts the summary cites;
  uncited cluster facts stay visible on their own, and `cluster_facts`
  records the whole cluster so selection still treats the entity as
  covered. Synthesis is schema-constrained like extraction, summaries
  are embedded with the embedding model, and an entity's previous summary is
  invalidated when a new one is stored. Selection skips covered entities and
  puts the least recently attempted first, so failures don't hold the
  20-per-run cap. Synthesis uses the configured `EXTRACTION_MODEL` —
  don't hardcode model names. Per-namespace schedule, TTL and lifecycle
  knobs live in `loom_namespace_config` (migrations 018–020 and 024 added
  the columns); every namespace has a row, created by `insert_episode`
  with the first episode.
- **Touching the scheduler?** Daily and weekly jobs run at clock times in
  the engine's `TZ` (snapshot 01:30, consolidation per namespace at
  `consolidation_schedule`, tier management 03:00, health check Sunday
  04:00), not on intervals from process start. Each job checks every
  5 minutes whether its latest slot is newer than its last start in
  `loom_scheduler_runs`, so a restart neither delays nor repeats a run.
  Record the start before running, so a failing job waits for its next
  slot instead of hitting the LLM every tick. The embedding backfill is
  the exception: at startup and every 15 minutes.
- **Touching salience, archival, or fact recency?** Re-read
  [ADR-013](docs/adr/013-memory-lifecycle-salience-archival-recency.md).
  Selection into a package bumps salience and stamps `last_accessed`;
  daily tier management decays salience by elapsed time and moves warm
  facts unused for `archival_ttl_days` (default 90) to `tier = 'archived'`,
  which similarity fact lookup skips but graph traversal still reaches.
  Fact recency is the later of `valid_from` and `last_accessed`.
- **Touching intent classification?** Re-read
  [ADR-014](docs/adr/014-intent-classification-llm-first.md).
  `classify_intent` always asks `classification_model` via schema-constrained
  output; keyword matching is only the fallback when the LLM call fails or
  its output can't be parsed (audit model `keyword_fallback`).
  Classification never fails a `loom_think` call.
- **Touching the benchmark?** All three conditions (A/B/C) call the
  chat LLM so the `precision` column is comparable across the row —
  it measures fraction of expected entities mentioned in the answer.
  B and C also record `details.retrieval_precision` (entity recall,
  with hydrated entity names so warm-tier facts contribute; predicate
  recall was dropped with the registry, ADR-019). Run
  `cli/loom-seed.py --namespace benchmark loom-engine/seed/benchmark/`
  (or click "Seed benchmark data" on the dashboard) and let extraction
  settle before reading the cards; an empty `benchmark` namespace
  makes B/C indistinguishable from A.
