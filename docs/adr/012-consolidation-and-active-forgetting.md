# ADR-012: Memory Consolidation and Active Forgetting Pipeline

## Status

Accepted. Amended 2026-12 (scheduling, synthesis model, cluster rotation,
labelled citations, schema-constrained synthesis) and 2026-12-20 (a summary's
sources are the facts it cites; supersession moved to ADR-019).

## Context

As loom accumulates extracted facts over time, two problems compound:

1. **Fact sprawl.** A single entity can accumulate dozens of stable,
   non-contradicting facts from multiple ingestion sessions. Querying these
   facts individually is verbose and expensive at compile time — the context
   package grows linearly with fact count for heavily-referenced entities.

2. **Stale artifact accumulation.** Procedures that haven't matched any
   episode in months, and resolution conflicts that no human has reviewed,
   silently occupy the hot tier and inflate context packages without
   contributing useful signal.

Both problems erode the precision of the retrieval layer over time: more
tokens consumed, lower signal-to-noise, slower compilation. The four-dimension
ranker (ADR-001, ADR-009) filters well at retrieval time but does not reduce
the underlying volume.

What was needed was a background lifecycle for memory: a **consolidation**
phase that synthesizes clusters of stable facts into higher-order summaries,
and a **pruning** phase that removes artifacts that have aged out of
usefulness.

## Decision

Add two new background phases to the offline pipeline, each running on a
configurable schedule (default: nightly at 02:00 per namespace).

### Consolidation phase (`worker/consolidator.rs`)

1. **Cluster identification.** For each namespace, query entities with
   ≥ `consolidation_min_cluster` stable, non-superseded facts older than 48
   hours. An entity whose eligible facts were all in the cluster of one active
   summary is skipped; it returns when it gains a fact or that summary is invalidated.
   Cap at 20 entities per run to bound LLM load; because summarized entities
   drop out, the cap rotates through the backlog instead of re-synthesizing
   the same 20 each night. Entities never attempted come first, then the
   least recently attempted (`loom_entities.consolidation_attempted_at`,
   migration 027, stamped before every attempt), then the largest. An entity
   whose synthesis keeps failing therefore goes to the back of the queue
   rather than taking a slot every night. Default minimum cluster size is
   5 facts.

2. **Synthesis.** For each cluster, call the extraction model with the
   system prompt `prompts/consolidation.txt` and a user message listing the
   entity's facts. Output is schema-constrained (`SynthesisResponse`, as in
   ADR-011): a single coherent paragraph plus a coverage map in which every
   claim cites at least one fact. Facts are labelled `F1`…`Fn` in the prompt
   and cited by label; the consolidator maps labels back to UUIDs. Copying
   36-character UUIDs was error-prone, and one mistyped character failed the
   guard twice (a stray citation and an uncited fact). The prompt also
   requests a `conflicts_detected` array.

3. **Hallucination guard.** After synthesis, every fact label cited in the
   coverage map is checked against the cluster's labels. Any label not in the
   cluster causes the summary to be rejected with
   `ConsolidationError::HallucinatedFactReference`, and a map that cites no
   fact with `ConsolidationError::NoCitedFacts`. Facts the map leaves out do
   not reject the summary: only cited facts become its `source_facts`, the
   set recall suppresses when the summary is admitted, so an uncited fact
   stays visible on its own. Until 2026-12-20 any uncited fact rejected the
   whole summary, and large clusters (32 and 106 facts) failed every night
   because the model dropped one or five citations. On rejection the run
   moves to the next cluster, and
   its `loom_consolidation_log` row records the number of failed clusters and
   the first failure's reason in `error_detail` (status `failed`), shown on
   the dashboard's Consolidation page. The guard checks citations, not the paragraph: the model
   writes both, so a summary that cites only real facts can still misstate
   them.

4. **Storage.** Accepted summaries are inserted into `loom_summaries`
   after the entity's previous active summary, if any, is invalidated, so an
   entity has at most one active summary. They are stored
   (migration 018) with full provenance: `source_facts` UUID array (the
   cited facts), `cluster_facts` (every fact in the cluster, migration 031;
   cluster selection treats an entity as covered while its eligible facts
   are all in one active summary's `cluster_facts`),
   `synthesis_model`, `synthesis_prompt_ver`, `contains_sole_source` flag, and
   `invalidated_at` (null until a source fact is superseded). A companion
   `loom_summary_state` table carries the 768-dimensional embedding (from the
   configured embedding model, computed before anything is written) and
   access tracking for warm-tier retrieval.

5. **Invalidation.** When a source fact is superseded during offline
   extraction (see "Supersession" below), any `loom_summaries` row that references that fact's UUID in
   its `source_facts` array has `invalidated_at` stamped. Invalidated summaries
   are excluded from retrieval but retained for the TTL window (default 30
   days) before pruning phase soft-deletes them.

### Pruning phase (`worker/consolidator.rs`)

Runs in the same daily cycle immediately after consolidation:

- **Stale procedures.** Soft-delete procedures below promotion confidence
  (< 0.8) where `last_observed + pruning_procedure_ttl_days` (default 90
  days) has elapsed. `last_observed` is the timestamp reinforcement updates.
  Migration 020 originally added `last_matched_at` and `decay_eligible_at`
  for this, but nothing wrote them and the query referenced a nonexistent
  `created_at`, so pruning never ran; migration 021 dropped both columns.

- **Auto-resolved conflicts.** Resolution conflicts older than
  `pruning_conflict_ttl_days` (default 60 days) that are still unresolved
  are auto-resolved by the pruning phase. The intent is that very old
  conflicts are almost certainly stale (the entity or fact that caused them
  has likely been superseded), and leaving them unresolved indefinitely
  pollutes the conflict queue.

- **Invalidated summaries.** Summaries where
  `invalidated_at + summary_invalidation_ttl_days` (default 30 days) has
  elapsed are soft-deleted.

The three steps are independent. A failure in one is recorded in the run's
`error_detail` (status `failed`) and the other steps still run. The run is
exercised against real Postgres in `tests/memory_lifecycle.rs`.

### Supersession

Superseded by ADR-019 (2026-12-20): after each episode, the extraction
model judges which existing facts the new ones make no longer true. The
single-valued predicate rule this section described (migration 021) never
fired on live data and went with the predicate registry. What carries over:
a missed supersession can be corrected later, a wrong one hides a fact that
is still true, and facts produced by the same extraction never supersede
each other.

### Entity and fact identity

Migration 022 fixed two identity bugs that undermined both consolidation
and forgetting:

- **Entities.** Pass-3 semantic resolution compares `"{name} ({type})"`
  embeddings, and never merges into an entity already linked to the same
  episode: the extractor emits each entity of an episode once, so two names
  from one episode are two things. The old `"{name}: {episode}"` embedding
  scored distinct same-episode entities at 0.97+ (above the 0.92 threshold)
  and real aliases at ~0.68, so it produced only false merges, and the facts
  about the merged-away entity were written against the wrong one. A merge
  (exact, alias or semantic) now only links the episode; it no longer resets
  the entity's salience, access count and tier. The migration cleared all
  stored entity embeddings; the pipeline embeds any entity without one before
  resolving, so each namespace re-embeds on its next episode.
- **Facts.** There is one current row per `(namespace, subject, predicate,
  object)` (`idx_facts_current_triple`). Restating a current fact adds the
  episode to its `source_episodes` (and upgrades evidence to `explicit` if
  the new statement is explicit) instead of inserting a duplicate; only a
  genuinely new row gets fresh serving state. This replaces the per-episode
  key from migration 017 and still makes retries idempotent. The migration
  merged existing duplicates into their oldest row and repointed summaries
  and `superseded_by` at it. Forgetting one of several episodes that stated a
  fact now detaches that episode and keeps the fact.

### Summaries in recall

Summaries are read back, not just written. Every `loom_think` retrieval,
whatever the task class and its profiles (`execute_summary_lookup` in
`pipeline/online/retrieve.rs`), pulls up to five current summaries (not
invalidated, not deleted, subject entity not deleted) by embedding
similarity, ranked with the class's `summary` weight. Compilation
(`select_within_budget`) admits candidates greedily by score; only when a
summary is admitted are the facts it cites dropped (rejection reason
`covered_by_summary`) and any already admitted evicted, their tokens going
back to the budget. A summary cut for budget therefore never takes its
facts with it.

### Procedures in recall

Promoted procedures reach compiled packages the same way: the
`procedure_assist` lookup (`execute_procedure_assist`) runs on every
`loom_think` retrieval alongside the class's profiles instead of taking a
profile slot. Before this, no task class listed `ProcedureAssist` in
`profiles_for_class`, so the lookup never ran and `<patterns>` was always
empty outside the hot tier.

It runs alongside rather than in a slot because:

- The per-class `procedural` weights (debug 0.8, writing 0.6, architecture
  and chat 0.3, compliance 0.0) already say how much procedures matter for
  each class. Gating the lookup on a slot as well would make those weights
  dead for every class that lacks the slot.
- Slots are capped at three and choose which stores answer the query.
  Adding `ProcedureAssist` to a class would change its tuned profile mix
  and, under a secondary class, push out another profile.
- The lookup is cheap and bounded: at most three rows, about 40 tokens
  each, drawn only from promoted procedures in one namespace.

The lookup keeps the spec's filters (promoted, confidence at least 0.8, at
least 3 observations, not deleted, active namespace only) and returns the
three closest to the query by embedding similarity, which is also the
candidate score. Ordering by confidence alone would put the same three
procedures in every package whatever the query. Compliance queries skip
the lookup, matching their 0.0 weight. Ranking weights and provenance
coefficients are unchanged.

### Forgetting on request (`db/forget.rs`)

Automated pruning is one half of forgetting; the other is the user saying
"forget that". `loom_forget` (MCP) and `DELETE /dashboard/api/episodes/{id}`
/ `DELETE /dashboard/api/facts/{id}` run one transaction, scoped to a
namespace:

- **Episode.** The row is purged rather than removed: content, embedding,
  metadata, participants, tags and last error are cleared, `content_hash`
  becomes `forgotten:<id>` (so the same text can be learned again later),
  and `deleted_at` / `deletion_reason` are set. The tombstone keeps the
  audit trail without keeping the words. Facts and procedures sourced only
  from the episode are soft-deleted; multi-source ones drop it from
  `source_episodes`. Summaries citing a deleted fact are invalidated and
  age out through the normal TTL. Entities left with no source episodes and
  no live facts are soft-deleted.
- **Fact.** Soft-deleted; summaries citing it are invalidated.

Either way, a deleted fact that had superseded an older one hands its slot
back. Forgetting is "this should not be known", not "the value changed", so
the older fact becomes current again (forgetting "X owned_by Bob" restores
"X owned_by Alice"). If the deleted fact had itself been superseded, its
predecessor is re-pointed at that successor and stays retired. A
predecessor whose exact triple is current again is left retired.

Forgotten facts, procedures and entities are removed from `loom_snapshots`
hot-tier history. Audit entries whose package carried any forgotten item,
including a passage of the episode (recorded under the passage's own id),
in `selected_items` (warm tier) or `hot_items` (hot tier, recorded since
migration 023), lose `query_text`, the only free text the audit log
holds. A query that mentioned the words without retrieving them, or that
surfaced a hot item before migration 023 or a passage since rebuilt under a
new id, cannot be identified and keeps its text.

An episode in `processing` is refused (409): extraction would write facts
after the purge. Soft-deleted facts are excluded from `loom_recall` even
with `include_historical`, so forgotten knowledge cannot come back through
recall. The soft-deleted fact and entity rows keep structure (subject,
predicate, object ids, names) for audit; the verbatim text lives only in
episodes, which is what gets purged.

### Scheduling

The scheduler (`worker/scheduler.rs`) runs `daily_consolidation`
alongside the snapshot, tier management, and entity health check jobs. It
reads per-namespace settings from `loom_namespace_config` (migration 020
adds `consolidation_min_cluster`, `consolidation_schedule`,
`pruning_procedure_ttl_days`, `pruning_conflict_ttl_days`,
`pruning_summary_invalidation_ttl_days`).

*Amended 2026-12.* Jobs originally ran on fixed intervals counted from
process start, so a host that restarted more often than daily never ran
them, and `consolidation_schedule` was never read. Now:

- Each namespace consolidates daily at its `consolidation_schedule`
  (`HH:MM`, engine local time via `TZ`, default 02:00). Fixed times for
  the other jobs: snapshot 01:30, tier management 03:00 (after
  consolidation), health check Sunday 04:00.
- Every 5 minutes each job compares its latest scheduled time with its
  last start in `loom_scheduler_runs` (migration 026, keyed by job name or
  `consolidation:<namespace>`). After downtime that spans a scheduled
  time, the job runs once; a restart after a run does not repeat it. The
  start is recorded before the run, so a failing job waits for its next
  slot instead of retrying against the LLM every tick.
- Every namespace has a config row. `insert_episode` creates one with the
  table defaults alongside the first episode, and migration 025
  backfilled existing namespaces. Before this the table was empty on
  hosts that never configured a namespace by hand, so no scheduled job
  visited any namespace.

### Dashboard

A new **Consolidation** page (`loom-dashboard/src/pages/ConsolidationPage.tsx`)
surfaces:
- KPIs: active summaries, invalidated summaries, latest run timestamps.
- Recent run history table (type, status, duration, per-phase details).
- A **"Run consolidation now"** button that triggers an immediate
  consolidation + pruning cycle via
  `POST /dashboard/api/consolidation/run/{namespace}`.

The consolidation health endpoint is
`GET /dashboard/api/consolidation/health/{namespace}`.

Telemetry is logged to `loom_consolidation_log` (migration 019) with separate
rows for `consolidation` and `pruning` run types, each carrying a status
(`running` | `completed` | `failed`), durations, and per-phase counters.

### LLM model selection

Synthesis uses the configured `EXTRACTION_MODEL`, for both scheduled and
dashboard-triggered runs. The consolidation prompt is schema-constrained
JSON (consistent with ADR-011).

*Amended 2026-12.* The original selection hardcoded `qwen2.5:32b` (when
`hot_tier_budget > 1000`) or `qwen2.5:14b`, models a host need not have
pulled, so synthesis failed wherever they were absent. One configured
model also keeps a single model resident (ADR-009 amendment).

## Alternatives considered

1. **Summarize at extraction time.** Rejected: violates the verbatim content
   invariant (ADR-005). Summaries are derived artifacts, not episode content.
   They must be produced offline from extracted facts, not inlined into
   ingestion.

2. **No pruning — rely purely on tier demotion.** Tier demotion (ADR-001,
   tier management scheduler) moves stale facts and entities to warm, but does
   not remove them. Without pruning, the warm tier grows unboundedly. For a
   personal infrastructure system with multi-year lifetimes, unbounded growth
   is a real problem.

3. **Manual consolidation only.** The dashboard "run now" button exists, but
   relying on manual operation means consolidation never happens if the
   operator forgets. The nightly automatic cycle is the default; manual is the
   escape hatch.

4. **Merge consolidated facts back into `loom_facts`.** Rejected: summaries
   are derived artifacts and must be traceable to their source facts. Merging
   them into the fact table would destroy provenance and mix extraction-quality
   facts with synthesis-quality summaries. The separate `loom_summaries` table
   maintains the distinction.

## Consequences

### Positive

- Context packages can reference a single summary instead of N facts for a
  well-covered entity, reducing token consumption.
- Stale procedures and ancient unresolved conflicts are automatically removed,
  keeping the hot tier free of useless weight.
- The hallucination guard ensures every citation in a summary points at a fact
  in its cluster, and only cited facts are suppressed by it. It does not verify the
  paragraph against those facts.
- All consolidation activity is auditable: `loom_consolidation_log` records
  every run with counters, duration, and error detail.

### Negative

- Summaries are an additional artifact type that retrieval must account for.
  Warm-tier retrieval now searches `loom_summary_state.embedding` alongside
  `loom_fact_state.embedding` and `loom_entity_state.embedding`.
- Synthesis calls the LLM for each cluster — up to 20 times per namespace per
  night. On local Ollama this is low cost; on cloud LLMs it adds billing
  exposure proportional to namespace activity.
- Auto-resolution of stale conflicts discards human review. The 60-day default
  is conservative enough that most auto-resolved conflicts will genuinely be
  stale, but operators working on slow-moving data should raise the TTL.

### Neutral

- Three new migrations (018–020) and three new tables (`loom_summaries`,
  `loom_summary_state`, `loom_consolidation_log`). Existing migrations and
  tables are not altered except for the additive columns in migration 020.
- The consolidation prompt version is recorded in the
  `synthesis_prompt_ver` column (`CONSOLIDATION_PROMPT_VERSION`, now
  `"consolidation_v2"` for labelled citations). Prompt changes should bump
  it so historical summaries can be distinguished from re-synthesized ones.
- Consolidation only targets facts older than 48 hours to avoid synthesizing a
  cluster that is still actively receiving new facts from ongoing extraction.
