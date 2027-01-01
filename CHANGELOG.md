# Changelog

All notable changes to Project Loom will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `loom_definitions` (migration 035): what a thing is and who created it, per
  namespace, as `draft` or `approved`. The fact check gets the approved
  definitions of the things its facts name, and can reject a fact that
  contradicts one; a definition never supports a fact, and the extractor never
  sees them (ADR-023). The table starts empty, which changes nothing.

- GitHub runs the engine and dashboard checks, including the database tests, on
  pull requests and on `main`. Images are published only if they all pass.

- `loom_namespace_config.owner_name` (migration 034): the name of the person
  behind the `Human:` and `User:` lines in a namespace's chats. When set,
  extraction and the fact check are told who "I" is in those chats, so the
  owner's work is no longer credited to whoever else is named (ADR-022).
  Unset by default, set by SQL. Existing facts are unchanged until
  re-extracted.

### Changed

- Facts need a real object: the extraction prompt skips statements about one
  entity instead of filling the object with an unrelated one, and keeps the
  text's conditions in the predicate. The fact check drops facts whose object
  is filler or whose condition is missing (ADR-019 and ADR-020 amendments).
  Existing facts are unchanged until re-extracted.
- The thinking (extraction) output cap is 20,480 tokens, up from 12,288,
  and the trial extraction model is `qwen3.8-27b-32k`
  (`ollama/Modelfile.qwen3.8-27b-32k`), replacing the 24K build so prompt
  plus cap fit the context. Three dense episodes failed all five attempts
  at the old cap: Qwen drafted and re-checked the whole fact list in its
  reasoning and ran out before writing the JSON. `LlmError::OutputTruncated`
  now reports reasoning and content character counts instead of guessing
  at a generation loop.
- `cli/extraction-bakeoff.py` sends what the engine sends today (thinking
  on, no temperature, 20,480-token cap, no timeout), compares targets on
  any OpenAI-compatible server (`--target label,url,model`), keeps several
  episodes in flight (`--concurrency`), records time to first token,
  reasoning and peak swap, and saves facts for labelling. `--smoke` checks
  a server's compatibility with the engine's requests. The schema dump now
  includes the supersession judge schema.

- Fact extraction writes its own predicates: the prompt asks for a short,
  specific snake_case verb phrase instead of choosing from a registry
  (ADR-019). Existing facts keep their predicates until the namespace is
  re-extracted.
- Supersession is judged by the extraction model after each episode: one
  schema-constrained call (`prompts/supersession.txt`) decides which current
  facts sharing an entity the new ones make no longer true. It replaces the
  single-valued predicate rule, which never fired. Shown as the `supersede`
  stage on the Runtime page.
- Consolidation keeps a summary that leaves some cluster facts uncited
  instead of rejecting it; only cited facts become its `source_facts` (and
  are suppressed at recall), and the new `cluster_facts` column (migration
  031) records the whole cluster for selection (ADR-012 amendment). Large
  clusters failed every night under the old rule.
- The worker claims pending episodes by `occurred_at` instead of
  `ingested_at`, so re-extracts and late imports replay history in time
  order for supersession (ADR-007 amendment). The poll loop claims each
  episode before spawning its task, one per free slot; tasks used to claim
  for themselves and could start newest first.
- Benchmark `details.retrieval_precision` is entity recall only; predicate
  recall and `expected_facts` are gone. Not comparable with earlier runs.

### Removed

- The predicate registry: `loom_predicates`, `loom_predicate_packs` (with
  the GRC pack), `loom_predicate_candidates` and
  `loom_namespace_config.predicate_packs` (migration 032), the dashboard
  Predicates and pack pages, their API endpoints, and the canonical/custom
  predicate counts in extraction metrics.

### Fixed

- An alias on file decides which entity a name belongs to. An alias suggested by
  the extractor could make the match look ambiguous, so `Loom` became a separate
  entity from `Project Loom`. New entities also no longer store an alias that
  already belongs to another entity (ADR-015 amendment). Names already split
  need `loom_merge_entities`.

- Forgetting an episode clears the audit log's text of queries that surfaced it
  only through its passages. The log names a passage by its own id, which
  forget did not look for.

- Caddy runs under an init process. Its health check left a dead process behind
  every 10 seconds, so on hosts that cap processes per container it turned
  unhealthy within two days.

- `loom_recall` and the graph lookup in `loom_think` find an entity by its
  aliases, not only its current name. After a merge or rename, the old name
  returned nothing (ADR-015 amendment).

- Entity alias resolution is case-insensitive, as names are (ADR-015
  amendment). An extracted `Loom` no longer misses an alias `loom` and
  becomes a duplicate entity.

### Added

- Supersessions page: review the facts Loom retired, with the source text
  behind each, and restore the ones that are still true (ADR-021). The judge
  can't retire a restored fact again for the same new fact, and decisions
  survive a re-extract. Migration 033.
- Extracted facts are checked against their episode before they are stored
  (ADR-020): one schema-constrained call per 50 facts
  (`prompts/fact_check.txt`), and facts the text does not support are
  dropped. They are listed as `rejected_facts` in the episode's
  `extraction_metrics` until the episode is forgotten. A failed check keeps
  the facts. Shown as the `check_facts` stage on the Runtime page. Existing
  facts are not rechecked until their namespace is re-extracted.
- `ollama/headless-mac.sh` runs Ollama as a LaunchDaemon, so a Mac can serve
  models with nobody logged in. It has a read-only `check`, a `--dry-run` and
  an `uninstall` that restores the previous settings.
- `EXTRACTION_TIMEOUT_SECS` (default 300; 0 disables it) sets the timeout
  of extraction (thinking) calls; other LLM calls keep the fixed 300 s.
  Extraction calls no longer send temperature or top_p, so each model's
  Modelfile sampling applies. `ollama/Modelfile.qwen3.8-27b-24k` builds
  the extraction model on trial (ADR-009 amendment, 2026-12-19).
- ADR-018 (proposed): passages, not facts, fill the recall package.

- `POST /dashboard/api/namespaces/{namespace}/reextract` clears a
  namespace's extracted facts, procedures and summaries and requeues all of
  its episodes, so a prompt or model change can be applied to existing
  memory. Episodes and entities are kept.

- Runtime page "In-flight episodes" table: each episode the worker has
  claimed, its pipeline stage, time in stage, total time, attempt, and
  entity/fact counts, streamed in the telemetry SSE frame as
  `active_episodes` (ADR-010 amendment). LLM prompt/response inspection is
  proposed in ADR-016, not built.
- `templates/loom-capture.py` SessionEnd hook replaces the shell hook. It
  keeps user prompts and Claude's reply text verbatim, drops tool traffic,
  thinking and compaction summaries (ADR-005), cuts sessions into episodes
  of at most 7,500 characters, maps working folders to namespaces, and
  posts only new messages when a resumed session ends again.
- `cli/loom-seed.py` sends a frontmatter `date:` as `occurred_at` and has a
  `--dry-run`. `loom_recall` facts carry `subject` and `object` names.
- `cli/extraction-bakeoff.py` compares extraction models on real episodes;
  `ollama/` Modelfiles size `gemma4-26b-24k` and `gemma4-e4b-qat-8k` to stay
  co-resident on a 32 GB Mac (ADR-009 amendment).
- Consolidation failures are recorded on the run's `loom_consolidation_log`
  row (`error_detail`, status `failed`) and shown on the Consolidation page.
- `loom_forget` MCP tool (JSON-RPC + `POST /mcp/loom_forget`) and dashboard
  `DELETE /dashboard/api/episodes/{id}` / `DELETE /dashboard/api/facts/{id}`
  with Forget buttons on Entity Detail. Purges episode content and
  embedding (keeps an audit tombstone), deletes knowledge sourced only from
  it, hands a forgotten fact's slot back to its predecessor, invalidates
  citing summaries, and scrubs hot-tier snapshots and audit query text.
  MCP tools now carry `readOnlyHint` / `destructiveHint` annotations.
- Memory lifecycle (ADR-013, migration 024): selection bumps salience and
  stamps `last_accessed`; daily decay by `salience_daily_decay`; warm facts
  unused for `archival_ttl_days` (default 90) move to `tier = 'archived'`;
  fact recency decays from `max(valid_from, last_accessed)`.
- Embedding backfill scheduler job (startup + every 15 minutes, all
  namespaces) — the scheduler now runs five jobs.
- Conflicts page **Merge** folds the duplicate entity into the chosen
  target (`db::entity_merge`); hot-tier items recorded in
  `loom_audit_log.hot_items` (migration 023) and shown on Compilation
  Detail.

### Changed

- Entity and fact extraction now let the model reason before answering
  (temperature 1.0, top_p 0.95, 12,288-token cap). On a hand-labelled
  sample, wrong facts fell from 40% to 16% and correct facts rose from 36%
  to 59%; extraction takes 2–3.5 minutes per episode instead of 15–25 s.
  Classification and summary synthesis still answer directly. Extraction
  prompts also tighten rules on co-occurrence, authorship, AI assistants
  and containment. See the ADR-009 amendment.
- Entity identity is the name within a namespace (ADR-015, migration 028).
  Exact and alias resolution ignore `entity_type`; same-name entities were
  merged through the new `loom_merge_entities` SQL function, which the
  conflict Merge now uses too. Soft-deleted entities no longer block
  re-creating their name.
- Consolidation synthesis is schema-constrained and cites facts by short
  labels (`F1`…`Fn`) mapped back to UUIDs (`consolidation_v2`). Selection
  skips entities a current summary covers and orders by last attempt
  (migration 027), so failures cannot hold the 20-per-run cap. Re-synthesis
  invalidates the entity's previous summary. Synthesis uses the configured
  `EXTRACTION_MODEL`.
- Scheduled jobs run at clock times in the engine's `TZ` and catch up once
  after downtime (`loom_scheduler_runs`, migration 026).
- Ollama requests send `reasoning_effort: "none"` and cap output at 4,096
  tokens (`LlmError::OutputTruncated`); timeouts are not retried in-client.
- Intent classification is LLM-first with schema-constrained output;
  keyword matching is only the fallback, audited as `keyword_fallback`
  (ADR-014). Classification can no longer fail a `loom_think` call.
- Only single-valued predicates supersede (migration 021); one current fact
  per triple, with restatements adding source episodes (migration 022);
  entities embedded as `"{name} ({type})"`.
- Summaries and promoted procedures are retrieved for every task class; a
  summary's source facts are dropped from a package only once the summary
  is admitted, and the consolidation guard rejects summaries that leave a
  cluster fact uncited.

### Documentation

- Client guides and templates use `/mcp` (no trailing slash — `/mcp/`
  returns 404). Claude Code guide uses current `claude mcp add` syntax
  and `.mcp.json`; the capture hook is a `SessionEnd` hook that reads
  `transcript_path` from stdin (there is no `PostSession` event).
- Claude Desktop guide: `mcp-remote` env-var header expansion,
  `--allow-http` for LAN HTTP, and the 401 → "Dynamic Client Registration
  rejected (HTTP 404)" troubleshooting note.
- `bootstrap/README.md`: `claude_code_jsonl_v2`, 4 KiB chunking, dedup
  keys, per-parser flags.

### Fixed

- The dashboard's extraction and classification model cards show the
  configured models. They showed the model recorded on the most recently
  ingested episode, which lagged a model switch while new episodes queued.
- Summaries were embedded with the synthesis model instead of
  `nomic-embed-text`; they are now embedded before anything is written.
- Consolidation never ran: `identify_clusters` joined on a column that does
  not exist, summaries failed to decode `salience_score`, and namespaces had
  no `loom_namespace_config` row (now created with the first episode;
  migration 025 backfills).
- Episodes claimed when the engine stopped stayed `processing` forever;
  claims older than `STALE_CLAIM_SECS` are released (ADR-007 amendment).
- Extraction schemas now match the prompt examples, which stopped
  generation loops that ran into the 300 s timeout.
- An unset Azure fallback no longer masks the Ollama error.
- The test compose stack has its own project name, so
  `--remove-orphans` from either file cannot remove the other's containers.

#### Benchmark run lifecycle and verification cleanup

- `POST /dashboard/api/benchmarks/run` now creates a benchmark run row and
  returns it immediately while the A/B/C benchmark suite executes in a
  background task. The Benchmarks dashboard polls running run summaries and
  selected-run detail every 5 seconds, so operators can see partial progress
  and cancel the active run instead of waiting on one long HTTP request.
- Benchmark cancellation now stops future benchmark work: the runner checks
  the run status before every task condition and exits after the current
  in-flight condition returns. Background benchmark errors are logged and
  mark the run `failed`.
- Startup stale-run cleanup now uses a 12-hour threshold instead of 2 hours,
  avoiding false failures for slow local inference with 300-second LLM
  request timeouts, retry overhead, or Azure fallback.
- Cleaned repo verification noise: stale `FactCandidate` test fixtures now
  include hydrated subject/object names, dashboard formatting is Biome-clean,
  Rust clippy nits in tests were fixed, benchmark/audit helper APIs were
  reshaped to avoid high-argument warnings, and the binary target documents
  its intentional `dead_code` allowance for the mirrored route/helper module
  graph.

### Added

#### Memory consolidation and active forgetting pipeline (ADR-012)

- New nightly background job (`worker/consolidator.rs`) runs two phases per namespace:
  - **Consolidation**: identifies entities with ≥5 stable, non-superseded facts older than 48 hours
    (up to 20 clusters per run), calls the offline LLM with `prompts/consolidation.txt` to synthesize
    a single coherent paragraph, validates every cited fact UUID against the source cluster
    (hallucination guard — `ConsolidationError::HallucinatedFactReference` on any uncited UUID), and
    upserts the result into `loom_summaries` with full provenance (`source_facts` UUID array,
    `synthesis_model`, `synthesis_prompt_ver`, `contains_sole_source`). Summaries are embedded and
    stored in `loom_summary_state` for warm-tier similarity search.
  - **Pruning**: soft-deletes procedures where `last_matched_at + 90 days` has elapsed, auto-resolves
    resolution conflicts older than 60 days, and soft-deletes summaries where
    `invalidated_at + 30 days` has elapsed. All TTLs are configurable per namespace.
- Three new migrations:
  - **018** — `loom_summaries` + `loom_summary_state`: knowledge summary storage with tier, salience,
    `invalidated_at`, and 768d embedding index.
  - **019** — `loom_consolidation_log`: telemetry table tracking every consolidation and pruning run
    with status, counters, duration, and error detail.
  - **020** — additive columns on `loom_procedures` (`last_matched_at`, `decay_eligible_at`),
    `loom_resolution_conflicts` (`auto_resolve_at`), `loom_fact_state` (`access_count`), and
    `loom_namespace_config` (`consolidation_min_cluster`, `consolidation_schedule`,
    `pruning_procedure_ttl_days`, `pruning_conflict_ttl_days`, `summary_invalidation_ttl_days`).
- Scheduler (`worker/scheduler.rs`) gains a fourth background job — `daily_consolidation` — on a
  24-hour interval alongside the existing snapshot, tier management, and entity health check jobs.
- New dashboard **Consolidation** page (`loom-dashboard/src/pages/ConsolidationPage.tsx`): KPIs
  (active summaries, invalidated summaries, latest run timestamps), recent run history table, and a
  "Run consolidation now" button.
- Two new dashboard API endpoints:
  - `GET /dashboard/api/consolidation/health/{namespace}` — summary inventory + latest run info.
  - `POST /dashboard/api/consolidation/run/{namespace}` — immediate manual trigger.
- ADR-012 documents the design rationale, alternatives considered (summarize at extraction time,
  no pruning, manual-only), and the invariants (summaries are derived artifacts never merged back
  into `loom_facts`, hallucination guard is non-negotiable, 48-hour stability window before
  clustering).

#### Bulk "Retry failed" button on the Runtime dashboard

- New `POST /dashboard/api/episodes/failed/requeue-all` endpoint at
  [loom-engine/src/api/dashboard.rs](loom-engine/src/api/dashboard.rs)
  resets every episode in `processing_status = 'failed'` back to
  `pending` in a single UPDATE. Idempotent — returns
  `{"requeued": <count>}`. Backed by `requeue_all_failed_episodes`
  in [loom-engine/src/db/episodes.rs](loom-engine/src/db/episodes.rs).
- New `RetryFailedButton` on the Runtime page
  ([loom-dashboard/src/pages/RuntimePage.tsx](loom-dashboard/src/pages/RuntimePage.tsx))
  surfaces in the "Recent failures" section header whenever
  `failed_episodes > 0`. Click triggers the bulk endpoint; the SSE
  telemetry stream picks up the count drop on the next sample. The
  failures section now renders even when the 5-minute sample window
  is empty but the failed-episode counter is non-zero — operators
  always have a reachable retry path. Pairs with ADR-011: lowering
  `EMBED_CHAR_LIMIT` made previously-poison-pill episodes
  processable, but they still needed an explicit requeue to leave
  the failed state.
- Auth follows the existing Caddy-injected bearer pattern (ADR 006);
  the dashboard fetch needs no client-side token handling.

#### Dashboard visual standardization across all 9 pages

- Apr 2026 redesign delivered in three commits on `main`. The change is
  visual-only: no API changes, no schema changes, no client behavior
  changes. The dashboard now uses one consistent vocabulary
  (`.page-header`, `.kpi-grid`, `.panel`, `.tbl`, status pills, threshold
  tones) across every route.
- **CSS foundation** (`App.css`, additive only): status pills
  (`.pill-success/-warning/-error/-info/-neutral`), tier pills
  (`.pill-tier-{hot,warm,cold}`), `.inline-bar` with tone modifiers,
  `.filter-bar` + `.form-control` + `.empty-state` + `.skeleton-row`,
  Runtime utilities (`.gauge`, `.stage-row`, `.queue-grid`, `.spark`),
  Distribution stacked-bar (`.dist-row`/`-stack`/`-seg-*`), Conflicts
  candidate-pair, Benchmarks winner card, callouts (`.callout-warn`/
  `-error`/`-info`), `.kpi-unit`. No new tokens; everything reuses the
  existing `--signal-*` / `--surface-*` / `--border-*` / `--fg-*` family.
- **Threshold helpers** (`src/lib/thresholds.ts`): single source of
  truth for the moss/saffron/madder cutoffs — `cpuTone`, `memTone`,
  `latencyTone`, `queueTone`, `failedTone`, `confidenceTone`,
  `utilizationTone`, plus `freshness()` for parser staleness and
  `relativeTime()` for "3m ago" labels.
- **Dark-theme rot fixed**: Distribution and Parser Health were drafted
  against a dark theme the rest of the app abandoned (`#222`, `#333`,
  `#aaa`, `#3a2a1a` callouts). Both rebuilt against light tokens.
  Distribution now renders as a horizontal stacked bar per namespace
  (live / seed / vendor in moss / saffron / indigo). Parser Health uses
  a freshness pill (fresh / aging / stale, sorted stale-first) and a
  KPI strip with a madder-accented "stale > 7d" tile when any are
  stale.
- **Per-page redesigns**:
  - **Runtime**: KPI strip (CPU · memory · total p50 · queue · model),
    `.pulse` while connected, `.pill-error` while reconnecting, panel-
    grid for resources + pipeline, `.tbl` for failures with mode-pilled
    sources.
  - **Compilations**: KPI strip (count · p50 · p95 · median tokens),
    `.tbl` with class pills, confidence and latency rendered as
    `.inline-bar` + tabular value with threshold tinting.
  - **Entities**: KPI strip, `.filter-bar` for namespace + search,
    tier pills, salience as `.inline-bar`, aliases shown under the
    entity name.
  - **Predicates**: card-per-candidate with inline Map / Promote
    drawers (was: forms crammed into a table cell), pack browser as a
    KPI grid with the largest pack accented.
  - **Metrics**: top KPI strip (today's precision · p95 retrieval ·
    active models · hot-tier util) and a 2×2 panel grid. Local
    sparkline / bar-chart components dropped in favour of the shared
    `.bk-row` + `.spark` vocabulary.
  - **Benchmarks**: Full Loom card picks up `.bench-card.winner`
    (warp-thread top border + moss tint + "best" pill), deltas
    rendered as `.bench-delta.up/.down` pills, run-list status pills
    are now palette-correct.
  - **Conflicts**: card-per-conflict layout (was: JSON dumped in a
    `<pre>` inside a 200×80 scroll box), candidate-pair viz with
    similarity score, action buttons recommend Merge or Keep Separate
    based on the resolver's score, resolved cards collapse into the
    `.resolved` style.

#### Streaming runtime telemetry (ADR 010)

- New `/dashboard/api/stream/telemetry` SSE endpoint pushes a
  `TelemetrySnapshot` every second. Host CPU / memory (via `sysinfo`) are
  sampled every tick; Ollama `/api/ps`, pipeline-stage p50 latency
  (PERCENTILE_CONT over the most recent 60 `loom_audit_log` rows), and
  episode state counts are sampled every 5 seconds. Results live in an
  `Arc<RwLock<TelemetryState>>` shared between the sampler and the SSE
  handler — no new DB tables, no migrations.
- New `loom-engine/src/telemetry/` module: `state.rs` (ring buffers for
  5 minutes of sparkline history, de-duplicated error tail) and
  `sampler.rs` (cancellation-aware background task with
  log-once-on-transition error handling for Ollama / DB outages).
- New dashboard `Runtime` page (`/runtime`) renders a btop-style dense
  view: CPU + memory gauges, Ollama model + GPU/CPU badge, per-stage
  latency bars, queue counters with threshold-based colors, and a
  recent-failures table. Inline SVG sparklines — no charting library
  added.
- New Rust dependencies: `sysinfo 0.33`, `async-stream 0.3`,
  `tokio-stream 0.1`. No new npm dependencies.
- EventSource runs through Caddy's existing `header_up Authorization`
  injection on `/dashboard/api/*`; the dashboard needs no client-side
  token handling.
- ADR 010 covers the design decisions: SSE over WebSockets, in-process
  ring buffers over a time-series DB, `sysinfo` over NVML, and why
  browser auth requires no changes.

#### Real benchmark pipeline (conditions B and C)

- Replaced the synthetic benchmark runner with a real pipeline execution.
  Conditions B and C now actually embed the query (via `generate_embedding`),
  execute retrieval profiles against the live database, apply weights and the
  four-dimension ranker, and compile the context package — the same stages as
  `loom_think`, minus LLM classification (task class is inferred from the task
  name prefix to keep benchmark latency deterministic).
- Precision is now a real signal: fraction of `expected_entities` whose names
  appear (case-insensitive) in the compiled context package. If the `benchmark`
  namespace has no episodes, conditions B and C correctly return zero — that is
  the accurate result, not a defect.
- Condition A (no memory) returns empty context immediately, as before.
- Condition C includes hot-tier items; condition B (episode-only) does not.
- `execute_benchmark` signature changed from `(pool: &PgPool)` to
  `(pools: &DbPools, llm_client: &LlmClient, config: &AppConfig)`.
- Removed four unit tests that validated hardcoded mock arithmetic; replaced
  with tests for `precision_from_context` and `task_class_from_name`.

#### Dashboard design system

- New `loom-dashboard/src/design-system.css` token layer: full color
  palette (indigo warp, linen weft, madder, saffron, moss), semantic
  aliases (`--fg-1`, `--surface-canvas`, `--signal-error`, etc.),
  typography scale, spacing, radius, shadow, and motion variables.
- Three variable-weight web fonts added to `public/fonts/`:
  Inter Variable (UI body), JetBrains Mono Variable (code, labels,
  numeric columns), and Fraunces Variable (display / brand wordmark).
- Sidebar redesigned: CSS-rendered plain-weave logomark (linen warp
  threads, saffron weft threads on indigo ground), Fraunces "loom"
  wordmark, mono "/memory" subtext, saffron top-stripe accent, and a
  saffron inset shadow on the active nav item.
- `HomePage` (Pipeline Health) rebuilt to the design-system spec: KPI
  tiles with indigo accent top border; two-up breakdown panels for
  episodes-by-source and entities-by-type with inline bar charts and
  ingestion-mode color coding (moss = `live_mcp_capture`, saffron =
  `user_authored_seed`, indigo = `vendor_import`); episodes-by-namespace
  table in monospace tabular numerics.
- `App.css` rewritten entirely using design tokens — no raw hex values
  remain in layout or component styles.

#### Extraction-model guidance for iGPU / shared-memory hosts (ADR 009)

- ADR 009 introduces a third `EXTRACTION_MODEL` tier for hosts whose
  memory bandwidth — not capacity — is the bottleneck (AMD APUs,
  ARM SoCs, CPU-only). `qwen2.5:14b` is the new recommended model for
  that class: reliable structured-JSON output at ~30-60 s per episode
  on a Beelink SER5-class Ryzen 5 / Vega iGPU / 32 GB DDR4. `gemma4:26b`
  is retained for discrete-GPU hosts; `gemma4:e4b` remains the default
  classifier everywhere and a last-resort extractor on very tight
  hardware.
- Benchmark table and hardware-tier framing documented in the ADR so
  future hardware classes (Strix Halo, Snapdragon X, etc.) map onto
  whichever tier their memory path resembles.

#### GHCR image publishing on every push to main

- New `.github/workflows/docker-publish.yml` builds `loom-engine` and
  `loom-dashboard` images in parallel and pushes to
  `ghcr.io/technicalanxiety/project-loom/{engine,dashboard}` with both
  `:latest` and `:<sha>` tags on every push to `main`. Separate GHA
  cache scopes per image keep incremental rebuilds fast.
- `docker-compose.yml` switched to `pull_policy: always` on both images
  so `docker compose up -d` always lands the newest main build. The
  dashboard runs as a `busybox` copy-then-exit container that refreshes
  the shared `dashboard_dist` named volume on every start — without
  this, Docker only populates named volumes on first creation and
  updates would be invisible.
- Unblocks the remote dev node (Beelink SER5) from needing a local
  Rust/npm toolchain to deploy.

### Fixed

#### Retry-safe ingestion idempotency and hydrated fact context

- Migration 017 scopes source-event deduplication to
  `(namespace, source, source_event_id)`. Replaying the same seed file,
  vendor export, hook session, or webhook event into another namespace
  now creates/uses the row in that namespace instead of returning a row
  from the first namespace. This tightens ADR-003's hard namespace
  isolation invariant.
- Fact insertion is now retry-idempotent for exact
  `(namespace, subject_id, predicate, object_id, source_episodes)` rows.
  If an episode fails after inserting facts but before
  `mark_episode_processed`, requeueing the episode reuses the existing
  current fact rows instead of inserting duplicates.
- Supersession resolution now skips retry-returned facts that are no
  longer current, preventing a requeue from reversing an already-built
  temporal chain. Entity source links and procedure observations also
  ignore an episode that is already present in their provenance arrays.
- Warm-tier fact candidates now carry hydrated `subject_name` and
  `object_name` through retrieval and compilation. Structured XML and
  compact JSON context packages emit useful entity names rather than
  UUID subject/object values.
- `llm::client::truncate` now truncates on UTF-8 character boundaries,
  so non-ASCII provider error bodies cannot panic the engine while
  building response previews.
- ADR-003 and ADR-007 amended to document namespace-scoped idempotency
  and retry-safe side effects. README, AGENTS.md, Claude Code client
  docs, and rustdoc comments updated to match.

#### Pipeline reliability: bounded embedding input + constrained extraction output (ADR 011)

- `EMBED_CHAR_LIMIT` lowered from 30,000 → 8,000 in
  [loom-engine/src/llm/embeddings.rs](loom-engine/src/llm/embeddings.rs)
  (initially 16,000, dropped to 8,000 after observing recurring
  failures). The 16K limit assumed ~2 chars/token but oversized
  single-record chunks emitted by `bootstrap/claude_code_parser.py`
  (per its design: a single Claude Code record exceeding
  `MAX_CHUNK_BYTES = 4 KiB` is emitted as one oversized chunk rather
  than splitting mid-record) routinely tokenize at the ~1 char/token
  floor — every character its own WordPiece token. 8K matches the
  worst case with a small safety margin and stops the recurring
  `400 "the input length exceeds the context length"` failures.
- `truncate: true` added to the Ollama embeddings request body in
  [loom-engine/src/llm/client.rs](loom-engine/src/llm/client.rs).
  Ollama's OpenAI-compat layer reads this non-standard field and
  forwards it to the native `/api/embed` translator so the server
  trims overflowing tokens server-side as a second line of defense.
  The Azure OpenAI fallback path is unchanged (Azure handles its own
  limits internally).
- Episode `content` remains verbatim — the truncation is only what
  the embedding model sees as input. ADR-005 preserved. The
  truncation is paired with the retry/backoff state machine (ADR
  007) so genuinely-unprocessable episodes still bound out, but
  normal Claude Code transcripts no longer silently park in
  `processing_status = 'failed'` and disappear from recall (the
  `embedding IS NOT NULL` filter at
  [loom-engine/src/pipeline/online/retrieve.rs](loom-engine/src/pipeline/online/retrieve.rs)
  excludes NULL-embedding rows).
- `LlmClient::call_llm_with_schema` added at
  [loom-engine/src/llm/client.rs](loom-engine/src/llm/client.rs).
  Wraps the existing chat-completions plumbing with a
  `response_format: {"type": "json_schema", "json_schema": {...}}`
  block. On Ollama ≥ 0.5 this routes through llama.cpp's GBNF grammar
  enforcement so the model's sampler can only emit schema-conformant
  tokens; on Azure OpenAI it hits the OpenAI structured-outputs path.
  Both `extract_entities` and `extract_facts` now derive their schema
  via `schemars::schema_for!` from `ExtractionResponse` /
  `FactExtractionResponse` and pass it to the new method. Eliminates
  the three observed extraction parse failures (`trailing characters`,
  `missing field 'entities'`, `response is neither a valid JSON
  object nor a JSON string`).
- `schemars = { version = "0.8", features = ["chrono"] }` added to
  `loom-engine/Cargo.toml`. `JsonSchema` derive added to
  `ExtractedEntity`, `ExtractedFact`, `TemporalMarkers`,
  `ExtractionResponse`, `FactExtractionResponse`. The `chrono` feature
  is required for `DateTime<Utc>` fields on `TemporalMarkers`.
- `LlmClient::call_llm` (used by `classification.rs`) is unchanged.
  Classification's fallback-to-`Chat` behavior on parse failure makes
  schema mode unnecessary on that path.
- Stale module docstring on `loom-engine/src/llm/extraction.rs`
  rewritten — referenced "Gemma 4 26B MoE" but the configured
  extractor on iGPU hosts is `qwen2.5:14b` per ADR-009.
- Existing `failed`-state episodes do not auto-recover. Operators must
  hit `POST /dashboard/api/episodes/{id}/requeue` to re-process them
  under the new logic. Failed-state is operator-controlled by design
  (ADR-007).
- ADR 011 documents the design rationale, the bounded-system framing
  (lower at the input boundary, constrain at the output boundary),
  and the follow-up work (token-aware embedding truncation via the
  `tokenizers` crate).

#### Caddy TLS on LAN deployments (`LOOM_HOST` plumbing + SNI fallback)

- `Caddyfile` was referencing `$LOOM_LAN_HOST`, a variable that was never
  defined in `.env`, `.env.example`, or `docker-compose.yml`. The
  fallback `{$LOOM_LAN_HOST:localhost}` silently resolved to `localhost`,
  so Caddy never provisioned a cert for the deployment's LAN IP. Swapped
  the reference to the existing `$LOOM_HOST` to avoid introducing a
  parallel variable.
- `docker-compose.yml` caddy service now passes `LOOM_HOST` through to
  the container. Compose's project-level `.env` only substitutes into
  the compose file itself — it does not auto-inject variables into
  containers. Caddy's container env was empty, so the variable reference
  in the Caddyfile never resolved.
- New global `default_sni {$LOOM_HOST:localhost}` in the Caddyfile.
  Chrome and most TLS libraries do not send SNI when connecting to a
  bare IP literal (per RFC 6066). With multiple configured sites
  (`localhost` + the LAN IP) Caddy could not pick a cert and dropped
  the handshake with `ERR_SSL_PROTOCOL_ERROR` on the browser side. The
  directive names a fallback so the right cert serves even without SNI.
- `.env.example` `LOOM_HOST` redocumented as "the public address this
  deployment is reachable at" (used by Caddy for cert hostname + SNI
  fallback). Default flipped from `0.0.0.0` to `localhost`; the `0.0.0.0`
  was the engine's internal-bind meaning, which is separately set by
  an explicit override in `docker-compose.yml` and does not belong in
  `.env.example`.

#### LLM pipeline on memory-bandwidth-bound hardware

- `LlmClient::REQUEST_TIMEOUT` bumped from 30 s to 300 s
  ([loom-engine/src/llm/client.rs](loom-engine/src/llm/client.rs)).
  The previous value silently failed every extraction request on iGPU
  hosts because `gemma4:26b` takes several minutes per prompt there.
  Embeddings always return in under a second, so the long timeout has
  no practical cost on that path. Not configurable — a single constant
  keeps the operating envelope honest. See ADR 009.
- `generate_episode_embedding` now truncates content at 30,000
  characters before sending to `nomic-embed-text`
  ([loom-engine/src/llm/embeddings.rs:18](loom-engine/src/llm/embeddings.rs)).
  `nomic-embed-text`'s context window is ~32 K characters; episodes
  exceeding it previously became poison pills that consumed every
  retry attempt. Paired with the retry/backoff state machine (ADR 007)
  so genuinely unprocessable episodes still bound out, but normal
  oversized Claude Code session transcripts no longer fail.
- `WORKER_CONCURRENCY` env var (default 4, runtime-validated ≥1) lets
  operators on iGPU hosts set `WORKER_CONCURRENCY=1` to serialize
  inference. Parallel extraction on a bandwidth-bound iGPU thrashes
  the shared memory bus and ends up *slower* than serial; one-in-flight
  is the correct default for that hardware. Discrete-GPU hosts can
  leave the default.

#### Offline pipeline no longer clobbers `classification_model`

- `UPDATE loom_episodes SET classification_model = $3` in
  [loom-engine/src/db/episodes.rs](loom-engine/src/db/episodes.rs)
  now uses `COALESCE(NULLIF($3, ''), classification_model)` so an
  empty string preserves the existing value rather than overwriting
  it. The offline extraction pipeline always passed `""` (classification
  is an online-stage concern), which silently erased the classifier
  lineage every time an episode was (re)processed. The dashboard's
  "configured classification model" tile reads the most recent
  non-null value, so after a bulk reprocessing run it went blank. One-
  time backfill for affected deployments:
  `UPDATE loom_episodes SET classification_model = '<configured value>'
  WHERE classification_model = '' OR classification_model IS NULL`.

#### MCP wire protocol at `POST /mcp` (ADR 008)

- New JSON-RPC 2.0 dispatcher at `POST /mcp` speaking the MCP wire
  protocol every real MCP client expects. Handles `initialize`,
  `notifications/initialized`, `ping`, `tools/list`, `tools/call`.
  Previously Loom advertised itself as an MCP server but only
  implemented per-tool REST endpoints under `/mcp/`, which real
  clients (Claude Desktop via `mcp-remote`, ChatGPT Developer Mode,
  GitHub Copilot Agent mode, M365 Copilot declarative agents, Claude
  Code) cannot connect to. This is the unblocker for every client in
  `docs/clients/`.
- `tools/list` advertises the three Loom tools with full JSON Schema
  input schemas. The `loom_learn` description carries the
  verbatim-content invariant (ADR 005) so MCP clients surface it to
  the model at the point of tool choice — a third line of defense
  alongside the per-client discipline templates and DB-level
  enforcement.
- The per-tool REST endpoints (`POST /mcp/loom_learn` etc.) remain
  mounted for direct curl testing and integration tests. Both
  surfaces share handler code so validation, dedup, and the
  `ingestion_mode = live_mcp_capture` hardcoding apply regardless of
  transport.
- Caddyfile matcher updated from `handle /mcp/*` (which does NOT
  match bare `/mcp`) to a named matcher covering both paths.
- 14 unit tests + 13 integration tests in `tests/mcp_rpc.rs`
  exercising the dispatcher end-to-end through the real axum router.
- ADR 008 documents the method surface, alternatives considered
  (rmcp crate, stdio-only shim, SSE fallback, dropping the REST
  endpoints), and the protocol-version negotiation strategy.

#### Multi-client integration (five first-class clients)

- `docs/clients/` folder with one guide per supported client —
  [claude-code.md](docs/clients/claude-code.md),
  [claude-desktop.md](docs/clients/claude-desktop.md),
  [chatgpt-desktop.md](docs/clients/chatgpt-desktop.md),
  [github-copilot.md](docs/clients/github-copilot.md),
  [m365-copilot.md](docs/clients/m365-copilot.md) — plus an index
  README. Each guide covers MCP registration, discipline template,
  vendor-import path (where an export exists), and known gaps. Equal
  billing across all five; there is no "primary" target.
- Discipline templates under `templates/` for ChatGPT Developer Mode
  custom instructions, GitHub Copilot `.github/copilot-instructions.md`,
  M365 Copilot declarative agent manifest + instructions, and an
  updated Claude Desktop config using the `mcp-remote` stdio bridge.
- Bootstrap parsers under `bootstrap/` for Claude.ai / Claude Desktop
  account export (`claude_ai_export_v2`), ChatGPT Data Controls
  export (`chatgpt_export_v1`), and M365 Copilot Purview audit
  export (`m365_copilot_audit_v1`). Plus a stub for GitHub Copilot
  Chat that exits non-zero pointing at the live-capture path (GitHub
  does not publish a conversation export at time of writing).
- Top-level `CLAUDE.md` slimmed to project-context-for-Claude-Code
  sessions; the Claude Code MCP integration details moved to
  `docs/clients/claude-code.md`.

#### Background workers actually start

- `start_processing_loop` (offline extraction) and `start_scheduler`
  (daily/weekly periodic jobs) were defined in `worker/processor.rs`
  and `worker/scheduler.rs` but never called from `main()`. Wired
  both into the runtime alongside `axum::serve`, with graceful
  shutdown on Ctrl-C via a shared `CancellationToken`. Before this
  fix, episodes landed in Postgres with `processed=false` forever —
  the pipeline claims of "async extraction runs in the background"
  were true in intent but unimplemented in practice.

#### Episode processing state machine with bounded retries (ADR 007)

- Migration 016 adds `processing_status` (`pending` / `processing` /
  `completed` / `failed`), `processing_attempts`,
  `processing_last_attempt`, `processing_last_error` to `loom_episodes`.
  Partial indexes on `processing_status='pending'` (for the poll path)
  and `processing_status='failed'` (for the dashboard).
- Worker atomically claims rows via conditional UPDATE before running
  the pipeline — safe for multiple replicas even though deployment
  currently runs one.
- Exponential backoff between retries: delay for attempt N is
  `EPISODE_BACKOFF_BASE_SECS * 2^N`. After `EPISODE_MAX_ATTEMPTS`
  (default 5, base 30s) the episode transitions to `failed` and stops
  consuming worker cycles. Fixes the poison-pill retry loop where a
  deterministically-unprocessable episode (e.g. content exceeding
  nomic-embed-text's context window) generated infinite Ollama load.
- New env vars: `EPISODE_MAX_ATTEMPTS`, `EPISODE_BACKOFF_BASE_SECS`.
- New dashboard endpoints: `GET /dashboard/api/episodes/failed`
  (operator triage queue with per-episode error context),
  `POST /dashboard/api/episodes/{id}/requeue` (reset to `pending`,
  clear attempts — used after fixing the root cause).
- `PipelineHealthResponse` gains `failed_episode_count`. `queue_depth`
  is now pending-only — failed episodes are counted separately so the
  dashboard can distinguish "waiting on worker" from "waiting on
  operator."
- Truncates persisted error messages at 2 KiB so long Ollama 400
  bodies don't balloon the failed-episodes table.
- ADR 007 documents the design rationale, alternatives, and operator
  workflow.

#### Initial build (scaffolding through task 25 completion)

- PostgreSQL schema: episodes, entities, facts, predicates, procedures, resolution conflicts,
  namespace config, audit log, snapshots, benchmarks (migrations 001-014)
- Canonical predicate registry with core and GRC predicate packs
- Graph traversal SQL function (`loom_traverse`)
- Rust project scaffolding (axum, tokio, sqlx, serde, tracing)
- Dashboard scaffolding (React 18, Vite 6, TypeScript, react-router-dom)
- Docker Compose setup (Postgres 16 + pgvector, Ollama, Caddy reverse proxy)
- MCP, REST, and Dashboard API route structure
- Online pipeline stages: classify, namespace, retrieve, weight, rank, compile
- Offline pipeline stages: ingest, extract, resolve, supersede, state, procedures
- Background worker and scheduler scaffolding
- LLM client for Ollama (extraction, classification, embeddings)
- Bearer token authentication middleware
- Biome linting and formatting for dashboard
- Clippy and rustfmt configuration for engine
- Vitest + React Testing Library setup for dashboard
- cargo-nextest configuration with default, ci, and integration profiles
- Test database infrastructure (docker-compose.test.yml)
- Benchmark evaluation infrastructure (A/B/C conditions, Week 8 gate)

#### Ingestion-model amendment (ADR 004 + 005)

- Three-mode ingestion taxonomy enforced at schema and API:
  `user_authored_seed`, `vendor_import`, `live_mcp_capture` (migration 015)
- `parser_version` + `parser_source_schema` required for vendor_import,
  forbidden otherwise, via `chk_parser_fields_vendor_import` CHECK constraint
- Verbatim episode content invariant (ADR 005) — `content` must be
  transcript / vendor-export excerpt / user-authored prose; never LLM
  summarization output
- MCP `loom_learn` hardcodes `ingestion_mode = live_mcp_capture` at the
  server boundary; REST `/api/learn` requires explicit mode (HTTP 400 on
  missing)
- Stage 5 ranking: provenance coefficient lookup
  (live_mcp_capture 1.0, user_authored_seed 0.8, vendor_import 0.6) with
  MAX-across-source-episodes for fact candidates
- Stage 6 compilation: `sole_source` flag on facts, `mode="..."` attribute
  on episodes in both structured XML and compact JSON outputs
- Client templates shipped at `templates/`: Claude Code CLAUDE.md,
  Claude Desktop Projects instructions, MCP config example,
  PostSession capture hook (`loom-capture.sh`)
- Bootstrap parser scaffolding at `bootstrap/` with fail-loud schema
  assertion helper and Claude Code JSONL reference parser
- Mode 1 CLI seed tool at `cli/loom-seed.py`
- Dashboard: Parser Health view + Ingestion Mode Distribution view with
  seed-only-namespace warning list
- `.kiro/specs/loom-memory-compiler/{requirements,design,tasks}.md`
  amended with Requirements 53–59 and tasks 26–38
- ADR 004 (three-mode taxonomy) and ADR 005 (verbatim content invariant)
- PROJECT-STANCE.md at repo root (personal-infrastructure scope)
- License reconciled Apache-2.0 → MIT; README, CONTRIBUTING, SECURITY
  rewritten to reflect the "no PRs / no issues / no support" stance

### Changed

#### Stale benchmark runs no longer hang in `running` forever

- Closed a long-standing bug where `execute_benchmark` only updated the
  row to `completed` at the very end of the loop. Any of: a browser
  refresh during a run (axum cancels the handler when the client
  disconnects, dropping the future), a container restart, or a panic
  inside one of the runners — would orphan the row in `running` and
  the dashboard would show a permanent spinner. Two fixes that work
  together:
- **Startup reaper** — `reap_stale_benchmark_runs(pool, 2)` runs once
  in [loom-engine/src/main.rs](loom-engine/src/main.rs) right after
  migrations and marks any `running` row older than 2 hours as
  `failed`. Threshold is well past the worst-case legitimate runtime
  (30 LLM calls × 300 s timeout × 3 retries) on iGPU.
- **Manual cancel** — new `POST /dashboard/api/benchmarks/{id}/cancel`
  endpoint at [loom-engine/src/api/dashboard.rs](loom-engine/src/api/dashboard.rs)
  flips a `running` row to `failed` immediately. The pipeline keeps
  executing in the background — partial per-task results that already
  landed are preserved — but the spinner stops. The completion UPDATE
  in `execute_benchmark` is now conditional (`WHERE status = 'running'`)
  so a cancelled run doesn't get re-flipped to `completed` when the
  loop eventually finishes.
- **Dashboard surface** — Cancel button on each `running` row in the
  Benchmark page runs table
  ([loom-dashboard/src/pages/BenchmarkPage.tsx](loom-dashboard/src/pages/BenchmarkPage.tsx)).
  Madder-tinted ghost button so it reads as the destructive option
  without screaming. Errors from the cancel call surface as a standard
  `.error` div above the runs list.

#### One-click "Seed benchmark data" button on the Benchmark page

- New `POST /dashboard/api/benchmarks/seed` endpoint at
  [loom-engine/src/api/dashboard.rs](loom-engine/src/api/dashboard.rs).
  Posts the engine's embedded seed corpus (10 documents from
  `loom-engine/seed/benchmark/`) into the `benchmark` namespace as
  `user_authored_seed` episodes. Idempotent — repeat calls match on
  namespace-scoped content hash or
  `(namespace, source, source_event_id)` and return `{inserted: 0,
  duplicates: <total>}`.
- Seed corpus lives at `loom-engine/seed/benchmark/` (moved from the
  repo root so it sits inside the engine's Docker build context — the
  initial location used `include_str!` paths that walked outside the
  context and broke the GHCR build) and is embedded into the engine
  binary via `include_str!`
  ([loom-engine/src/pipeline/benchmark.rs](loom-engine/src/pipeline/benchmark.rs)).
  A fresh deploy ships with everything it needs to populate the
  namespace from the dashboard. The on-disk files remain authoritative
  for the CLI flow and as documentation.
- New "Seed benchmark data" button on the Benchmark page
  ([loom-dashboard/src/pages/BenchmarkPage.tsx](loom-dashboard/src/pages/BenchmarkPage.tsx))
  surfaces in the page header next to "Run new benchmark." A status
  toast reports inserted/duplicate counts and reminds the operator to
  wait for extraction to settle before running the benchmark. The
  empty-runs and empty-namespace copy were updated to point at the
  button instead of the CLI.
- Three new unit tests anchor the seed corpus to the task suite:
  `seed_corpus_matches_task_count`, `seed_corpus_files_are_non_empty`,
  and `seed_corpus_mentions_expected_entities` — the last one walks
  every `expected_entities` value in `benchmark_tasks()` and asserts
  it appears somewhere in the embedded markdown. Drift between seed
  prose and ground truth fails at build time.

#### Benchmark conditions are now apples-to-apples (every condition calls the LLM)

- Condition A is no longer a hardcoded zero stub. The bare query is sent to
  the chat LLM (`classification_model`) with no retrieved context; the
  answer reflects what the model knows from training alone. This is the
  lower bound A is supposed to be.
- Conditions B and C now also call the LLM with the compiled context as a
  system message. The headline `precision` column is therefore the same
  kind of number across the row: fraction of `expected_entities` mentioned
  in the LLM answer, comparable A vs B vs C.
- New predicate-aware retrieval-side metric in `details.retrieval_precision`
  (B and C only): average of entity recall and predicate recall over the
  candidates that survived the compilation budget. Entity names are
  hydrated by UUID from `loom_entities` in a single batch query, so warm-
  tier facts now contribute — the previous substring-on-JSON metric saw
  UUIDs and always returned zero. `details` also carries `entity_recall`,
  `predicate_recall`, `answer`, `candidates_considered` for diagnosis.
- `task_success` is now `precision > 0` (an expected entity made it into
  the answer) rather than "wrapper compiled".
- The dashboard's Benchmark page picks up: a "How to read" explainer panel
  above the cards, an empty-namespace hint when avg tokens < 50 across B
  and C, and click-to-expand per-task rows that show the LLM answer and
  the retrieval-side metrics for every condition. `BenchmarkTaskResult`
  gained an optional `details: BenchmarkTaskDetails` field.
- New seed corpus at [loom-engine/seed/benchmark/](loom-engine/seed/benchmark/)
  — 10 markdown documents, one per benchmark task, that mention each
  task's expected entities and use natural-language relations the
  extraction LLM should normalise to the expected predicates. Drive
  with `cli/loom-seed.py --namespace benchmark loom-engine/seed/benchmark/`
  or click "Seed benchmark data" on the dashboard.
- `precision_from_context` removed; replaced with `entity_match_fraction`
  (text-side) and `compute_retrieval_score` (structured, predicate-aware,
  hydrates names). The four old precision unit tests were updated to the
  new helper; `condition_a_always_zero` was deleted (no longer accurate);
  added `all_tasks_have_expected_entities_and_facts` to catch missing
  ground-truth at build time. 619 lib tests pass.
- No DB migration: the existing `precision` column carries answer
  precision and retrieval-side metrics live in the `details` JSONB.

#### Native Ollama is now the default (ADR 002 amendment)

- `.env.example` default `OLLAMA_URL=http://host.docker.internal:11434`
  (was `http://ollama:11434`). The engine now talks to a native
  Ollama on the Docker host by default. This recovers Metal / MPS
  acceleration on Apple Silicon (Docker cannot pass it through) and
  CUDA on Linux hosts without Docker GPU setup. Required for
  practical use on 16 GB M-series Macs where Docker Ollama was
  CPU-only and OOM'd on even the classifier model.
- `docker-compose.yml` Ollama service gated behind the
  `with-docker-ollama` Compose profile — invoked with
  `docker compose --profile with-docker-ollama up -d` for Linux +
  CUDA hosts that prefer the containerized path.
- `loom-engine` no longer declares `depends_on: ollama`. The LLM
  client already has retry + Azure OpenAI fallback, and
  `/api/health` reports Ollama as `degraded` rather than blocking
  engine startup.
- `EXTRACTION_MODEL` default changed to `gemma4:e4b` for 16 GB
  hosts (same compact model handles classification and extraction,
  lower quality but actually runs). Larger-memory hosts can set
  `gemma4:26b` for the full MoE extractor.
- ADR 002 amended with the native-vs-docker decision and Apple
  Silicon rationale. README architecture diagram, Container
  Overview table, and Quick Start "Pull Ollama models" section all
  lead with the native path.

#### Bootstrap ingestion plumbing

- `DefaultBodyLimit` raised from axum's 2 MiB default to 64 MiB on
  `/api/learn` and `/mcp` routes. Bootstrap parsers regularly POST
  multi-MB session transcripts; the default was rejecting them with
  413 before the handler saw the request.
- `bootstrap/claude_code_parser.py` now chunks Claude Code JSONL
  sessions at record boundaries with a 4 KiB per-episode cap (was:
  one session = one episode). Raw Claude Code session files run
  3-5 MB and blow past nomic-embed-text's 8192-token context
  window; even at 12 KiB chunks, JSON-dense records (escaped code
  diffs, tool-output blobs) tokenize at ~1 char/token and exceed
  the window. 4 KiB is the empirical floor that keeps worst-case
  chunks under 8 K tokens. Schema version stays
  `claude_code_jsonl_v2`; parser version bumps to 0.3.0 then 0.4.0.
- Parser envelope relaxed from requiring `type + timestamp` to
  `type + sessionId`. Claude Code's actual JSONL has two record
  types (`ai-title`, `last-prompt`) that never carry `timestamp` on
  the envelope; the parser now walks until it finds the first
  timestamp-bearing record per chunk for `occurred_at`.
- New `LOOM_TLS_INSECURE` env var (via shared
  `bootstrap/loom_http.py`) honored by all bootstrap parsers and
  `cli/loom-seed.py` so local development against Caddy's
  self-signed localhost cert works without disabling TLS
  verification globally. Unset in production leaves urllib's
  default (system trust store) verification in place.
- Claude Desktop template switched to the `mcp-remote` stdio
  bridge. Claude Desktop is stdio-only in shipped versions;
  `mcp-remote` wraps the HTTP MCP endpoint into stdio. Template
  documents the `NODE_TLS_REJECT_UNAUTHORIZED=0` env for localhost
  self-signed certs and the `${LOOM_TOKEN}` interpolation gotcha
  (Claude Desktop does not interpolate env vars in this file).

#### Dependency refresh (Phase 1–3)

- **Rust**: axum 0.7 → 0.8, reqwest 0.12 → 0.13, fake 3 → 5,
  sqlx trimmed to `default-features = false` with explicit feature list
  (drops the `any` feature and its sqlx-mysql/sqlx-sqlite dependencies
  from the runtime surface)
- **Dashboard**: React 18 → 19, react-router-dom 6 → 7, Vite 6 → 8,
  @vitejs/plugin-react 4 → 6, TypeScript 5.9 → 6.0, vitest 2 → 4,
  @vitest/coverage-v8 2 → 4, @biomejs/biome 1.9 → 2.4, jsdom 25 → 29
- CHECK constraint path notation updated to axum 0.8 `{segment}` syntax
  across 23 route declarations in `src/main.rs`, `src/api/dashboard.rs`,
  and integration test fixtures

#### Docker build pipeline

- Engine base image: musl static build → debian:bookworm-slim glibc
  (musl-gcc does not support `-m64` required by `ring` / `aws-lc`)
- reqwest compiled with `rustls-no-provider` + `ring` as the default
  rustls crypto provider — keeps `aws-lc-sys` out of the dependency
  graph entirely (it cannot cross-compile to musl even if we wanted to)
- `ensure_crypto_provider()` helper in `src/crypto.rs` — idempotent via
  `std::sync::Once`; called from both `main()` and `LlmClient::new()`
  so the binary and test harness install the provider on the same path
- PostgreSQL image: `pgvector/pgvector:pg16` → `pg17`
- Ollama: dropped the nvidia GPU hard requirement from the service
  definition (enable GPU reservation manually if your host has one)

#### Operational changes

- `pgaudit` extension is optional. `pgvector/pgvector` images do not
  ship it, so `validate_extensions` now warns and continues rather than
  halting startup. Application-level audit via `loom_audit_log` is
  unaffected; pgaudit (if enabled separately) provides DB-level audit
  as defense-in-depth.
- Caddy injects `Authorization: Bearer $LOOM_BEARER_TOKEN` on
  `/dashboard/api/*` requests so the in-browser SPA doesn't have to
  manage a token. `/mcp/*` and `/api/*` paths still require the caller
  to supply their own token. See ADR 006 for the trade-off.

### Security

- cargo-audit ignores `RUSTSEC-2023-0071` (Marvin Attack in `rsa` 0.9)
  via `loom-engine/.cargo/audit.toml`. The `rsa` crate is pulled in by
  `sqlx-macros-core → sqlx-mysql` for macro-expansion-time analysis; it
  is not linked into the runtime binary on our target (`cargo tree -i
  sqlx-mysql` returns nothing). Revisit when upstream ships a fix or
  sqlx restructures its macro crate.
- Resolved two moderate Dependabot alerts on `esbuild` (transitively
  fixed by the vitest 2 → 4 bump).
