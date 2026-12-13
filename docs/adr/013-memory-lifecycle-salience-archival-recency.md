# ADR-013: Memory Lifecycle — Salience, Archival, and Fact Recency

## Status

Accepted

## Context

The design (and the "Weaving Memory" series) describes memory that
strengthens with use and fades without it. Three parts of that were not
actually happening:

1. **Salience never moved.** `salience_score` on `loom_entity_state` and
   `loom_fact_state` stayed at its 0.5 default. `loom_think` incremented
   `access_count`, but nothing bumped salience on use or decayed it over
   time. The ranker also ignored it, using a hardcoded 0.5 in the stability
   dimension.
2. **The 90-day archival only demoted.** `archive_stale_facts` set hot
   facts to warm, which demotion after 30 days had already done. Nothing
   left warm retrieval.
3. **Fact recency was a constant.** `score_recency` returned 0.6 for every
   fact, because the fact candidate carried no timestamp.

The ranker weights (relevance 0.40, recency 0.25, stability 0.20,
provenance 0.15) are tuned and are not changed here. This ADR makes two of
the ranker's *inputs* real: fact recency and fact salience.

## Decision

### Salience: bumped on selection, decayed by elapsed time

- **Selection.** When `loom_think` selects a fact or entity into a warm-tier
  package, `state::record_selection` sets
  `salience = min(1, salience × 0.9 + 0.1)`, increments `access_count`, and
  stamps `last_accessed`. Repeated selection converges on 1.0. Hot-tier
  items are injected rather than selected, so they are not counted.
- **Decay.** The daily tier-management job runs `state::decay_salience`
  first:
  `salience × salience_daily_decay ^ days_since(salience_decayed_at)`.
  `salience_daily_decay` is per namespace in `loom_namespace_config`
  (default 0.95, about a 13.5-day half-life). Because the exponent is
  elapsed time, a missed run, an extra run, or an engine restart (which
  resets the scheduler's interval) neither skips nor doubles decay. Rows
  decayed within the last hour are skipped. A row never decayed before only
  gets its stamp set, so deploying this does not apply a backlog of decay.
  Pinned rows keep their salience, but the stamp still advances.
- **Use.** Salience feeds budget-overflow demotion (lowest salience goes
  first, as before) and the stability dimension's 0.2 salience term, which
  previously used a hardcoded 0.5. At the default 0.5 a fact's stability is
  unchanged. The full 0–1 range moves stability by ±0.1, which is ±0.02 of
  the final score.

### Archival: a third fact tier, `archived`

- The daily job runs `state::archive_stale_facts` last. It moves a current,
  unpinned warm fact to `tier = 'archived'` when
  `COALESCE(last_accessed, created_at)` is older than `archival_ttl_days`
  (per namespace, default 90). A fact that was never selected therefore
  ages from its creation. Migration 024 extends the tier CHECK constraint.
- **Effect.** Similarity fact lookup (`execute_fact_lookup`) skips archived
  facts. Nothing is deleted: the fact row, its provenance and its embedding
  stay. Graph traversal from an entity named in the query still reaches it.
  That is the deliberate way back in: asking about the entity directly
  surfaces old facts, and a vague similar query does not.
- **Revival.** Selection (`record_selection`) and restatement by a new
  episode (`state::reinforce_facts`, called from extraction for corroborated
  facts) return an archived fact to warm and restart its clock via
  `last_accessed`. A restatement is fresh evidence, not a use, so it does
  not bump salience or `access_count`.
- Superseded and soft-deleted facts are left alone, since they are already
  out of retrieval. Entities are not archived: they anchor resolution and
  graph traversal, and an entity whose facts are all archived already
  contributes nothing to similarity retrieval.

### Fact recency: the later of `valid_from` and `last_accessed`

The fact candidate now carries `valid_from`, `last_accessed` and
`salience`. Recency is the existing exponential decay (30-day half-life,
the same curve episodes use) applied to
`now − max(valid_from, last_accessed)`. A new fact and a fact in active use
both score near 1.0. An old fact nobody has selected for two months scores
about 0.25.

### Ordering inside `run_tier_management`

Decay, then promotion, then the demotions (stale hot items, superseded
facts, budget overflow), then archival. Decay runs first so that budget
overflow demotes by current salience.

## Alternatives considered

- **Archive by soft delete.** Rejected. Soft delete means "forgotten", and
  ADR-012's forgetting path owns it. Archival has to be reversible by use.
- **A boolean `archived` column instead of a tier value.** This adds a
  second axis that every tier query would have to consult. A tier value
  keeps "where does this fact live" in one column.
- **Fixed per-run decay** (`salience × 0.95` each run). Simpler, but the
  scheduler's interval restarts with the engine, so the rate would depend
  on how often the process restarts.
- **Recency from `valid_from` alone.** A fact that is true and in constant
  use would still fade to near zero. Using last access matches "memory that
  is used stays fresh."

## Consequences

### Positive

- The lifecycle described in the design happens: use strengthens memory,
  disuse fades it, and long disuse moves it out of similarity retrieval
  without losing it.
- The behaviour is tunable per namespace (`salience_daily_decay`,
  `archival_ttl_days`) without code changes.
- Integration tests in `tests/memory_lifecycle.rs` (`lifecycle_state`) cover
  each behaviour against real Postgres.

### Negative

- Feedback loop: a selected fact gains recency and salience, which makes
  selection a little more likely. Relevance (0.40) still dominates, and the
  most this adds is 0.25 from recency and 0.02 from salience, but it is a
  real rich-get-richer effect. Watch the benchmark for it.
- An archived fact that is only semantically related to a query (no entity
  named) is no longer found until it is restated.
- Fact ranking changed. The weights did not, but recency is no longer a
  flat 0.6, so old unused facts score lower than before and fresh or used
  ones score higher. Re-run the benchmark before comparing against older
  results.

### Neutral

- `pipeline/offline/state.rs` used to hold an `archive_stale_facts` that
  only demoted, a `record_fact_access` that nothing called, and an
  `is_fact_archived` predicate. All three are replaced by the functions
  above. The predicate's property test is removed along with it, and the
  integration tests now cover that behaviour.
