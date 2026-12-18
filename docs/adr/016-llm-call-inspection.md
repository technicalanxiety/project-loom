# ADR-016: LLM Call Inspection for Episode Processing

## Status

Proposed

## Context

The Runtime page's in-flight table (ADR-010, 2026-12 amendment) shows *where*
each episode is in the extraction pipeline. When an extraction comes out wrong
(missed entities, bad facts, an `OutputTruncated` loop, an episode burning
through its retries) the operator needs to see *what* the model was asked and
what it answered. Today that is not recorded anywhere:

- `tracing` logs record model, URL, status and attempt, not bodies.
- `extraction_metrics` on the episode holds counts and ratios only.
- `extract_entities` / `extract_facts` parse the response into typed results
  and discard the raw `serde_json::Value`.

Per episode there are two generative calls (entity extraction, fact
extraction; both schema-constrained against `EXTRACTION_MODEL`) plus
embedding calls for the episode, pending entities and new facts.

## Decision (proposed)

Record each generative call an episode makes, keyed to that episode and
attempt, and let the dashboard open them on demand. Build it in two steps and
stop after the first unless it proves insufficient.

### Capture point: the `EpisodeProgress` guard, not `LlmClient`

`EpisodeProgress` already knows the episode, namespace, attempt and current
stage, so the guard gains:

```rust
pub fn record_call(&self, call: LlmCallRecord);
```

Calls are recorded at the two pipeline call sites
(`extract_entities_from_episode`, `extract_facts_from_episode`), which means
`llm::extraction::{extract_entities, extract_facts}` must also return the user
prompt they sent, the raw response value and the latency alongside the parsed
result. Recording inside `LlmClient` is rejected: the client is shared with
intent classification, consolidation and the benchmark, none of which has
episode context, and it would start capturing `loom_think` query text, which
is out of scope.

Embedding calls are recorded as metadata only (model, input length, latency,
outcome); a 768-float vector is not useful to read.

```rust
pub struct LlmCallRecord {
    pub episode_id: Uuid,
    pub namespace: String,
    pub attempt: i32,
    pub stage: Stage,
    pub model: String,
    pub started_at: i64,         // unix_ms
    pub latency_ms: i64,
    pub outcome: CallOutcome,    // Ok | Error(String) | Truncated
    pub system_prompt: String,   // prompt name + hash is enough if size bites
    pub user_prompt: String,
    pub response: Option<serde_json::Value>,
}
```

Failed and truncated calls are the most useful records, so the error path must
record too — the guard is the right place because it is reachable from both
arms of every call site.

### Step 1: in-memory ring

A `RecentLlmCalls` ring (depth ~20 generative calls, about the last 10
episodes) next to `ActiveEpisodes`, shared through `AppState`. Prompts can
approach the 24K-token context, so the ring is bounded in bytes as well as
count (cap each body at ~128 KB, mark it truncated). Lost on restart, like the
rest of ADR-010.

- **Stream:** `ActiveEpisode` gains `llm_calls_done` and
  `llm_call_started_at: Option<i64>`, so the in-flight row can show "call 2
  in flight, 1m40s". Bodies never go over SSE.
- **Endpoint:** `GET /dashboard/api/episodes/{id}/llm-calls` returns that
  episode's records from the ring, oldest first, across attempts.
- **UI:** the in-flight row and the recent-failures row link to a panel with
  one collapsible entry per call: stage, attempt, model, latency, outcome,
  then prompt and pretty-printed response.
- **Forget:** `forget_episode` must also drop the episode's records from the
  ring, so a forgotten episode leaves no readable copy behind.

### Step 2 (only if step 1 is not enough): `loom_llm_calls` table

Only if the operator keeps needing calls from before a restart. A table keyed
by `(episode_id, attempt, stage)` with `namespace`, an FK to `loom_episodes`,
a TTL (default 7 days) enforced by the daily tier-management job, and deletion
alongside the episode in `forget_episode`. This is the expensive option: a
migration, a cleanup job, and durable storage that grows with ingest volume.

### Rejected: token streaming

Streaming partial output (`stream: true`) would change how
`call_llm_with_schema` handles schema-constrained output, `OutputTruncated`
detection and the adaptive context-length retry (ADR-011), and would push
large, high-frequency payloads through a 1 Hz snapshot stream. The live stage
and in-flight-call timer give the "is it moving" signal; full bodies are only
needed after the call ends.

## Consequences

### Positive

- A bad extraction can be diagnosed from the dashboard without reproducing it
- Retries of a poison-pill episode are visible side by side, per attempt
- Step 1 adds no schema, no dependency, and nothing to the SSE payload beyond
  two small fields

### Negative

- Recorded prompts contain verbatim episode content. They are a diagnostic
  copy only — never ingested, embedded, retrieved or summarized (ADR-005) —
  and must honour `loom_forget`. Step 2 makes that copy durable.
- `extract_entities` / `extract_facts` return types grow to carry the raw
  prompt and response
- Up to a few MB of resident memory for the ring

### Neutral

- Consolidation synthesis calls are not covered; the record shape could be
  reused for them later, keyed by run instead of episode
