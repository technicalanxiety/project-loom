# ADR-014: LLM-first intent classification with a word-boundary keyword fallback

## Status

Accepted

## Context

Every `loom_think` call classifies the query into one of five task
classes (debug, architecture, compliance, writing, chat). The class
decides which retrieval profiles run (`profiles_for_class` in
`pipeline/online/retrieve.rs`) and which per-class memory-type weights
apply (`pipeline/online/weight.rs`). A wrong class therefore degrades
the whole compiled context, not one score.

The spec (Requirement 8) and the "Weaving Memory" series describe
classification as a model call: Gemma 4 E4B returns a confidence per
class, the top class is primary, and the runner-up is kept as a
secondary class when the gap is under 0.3. Keywords were meant only as
a shortcut for high-confidence signals.

What shipped was different. `keyword_precheck` ran first and, on any
hit, returned that class with confidence **1.0** and never called the
model:

- **Substring matching.** It used `str::contains` on the lowercased
  query, so "prefix" matched `fix` (debug), "ladybug" matched `bug`,
  "auditorium" matched `audit`, "ecosystem" matched `system`, and
  "terrorism" matched `error`.
- **First list wins.** The lists were checked in a fixed order with no
  weighting, so "fix the typo in the README" was debug, and "how is
  error handling layered across the services?" was debug too.
- **Confidence was fiction.** Every keyword hit reported 1.0 with no
  secondary class, so the gap rule and the secondary-class profile merge
  never ran for those queries. The audit log's `primary_confidence`
  column recorded 1.0 for most traffic.
- **Phrasing without keywords fell through.** Only queries with no
  keyword reached the model; but the keyword lists were broad enough
  ("system", "control", "document", "generate") that most queries never
  did.

An LLM path already existed (`classification_model` in `LlmConfig`,
`prompts/classification.txt`, the gap logic in
`parse_classification_response`). It was bypassed, not missing. It also
used free-form `call_llm`; ADR-011 had left classification out of the
schema-constrained path on the grounds that a parse failure only
defaulted to chat. That fallback was itself a silent misclassification.

## Decision

1. **The model classifies every query.** `classify_intent` always calls
   `classification_model` (ADR-009: `gemma4:e4b`). There is no keyword
   short-circuit.

2. **The call is schema-constrained.** It goes through
   `call_llm_with_schema` with a hand-written JSON Schema whose `class`
   field is an enum of the five task classes (ADR-011). The schema stays
   inside what Ollama's GBNF conversion enforces: objects, arrays,
   enums, and primitive types. The prompt now tells the model to judge
   intent rather than vocabulary, with one counter-example each way.

3. **Confidence and secondary class come from the model.** Entries are
   sorted by confidence. The top entry is primary. The runner-up is
   kept as secondary when the gap is under 0.3. A primary confidence
   under 0.1 means "no clear signal" and yields chat at confidence 0.0.
   This logic is unchanged.

4. **Keywords are a fallback.** `keyword_classify` runs only if the LLM
   call fails (connection, HTTP, retries exhausted with no Azure
   fallback) or its output still cannot be parsed. The audit log
   records the model as `keyword_fallback`. The fallback:
   - splits the lowercased query into alphanumeric words and matches
     signals as whole words or adjacent-word phrases ("stack trace").
     Inflections are listed explicitly, because prefix matching would
     bring back "fixture" and "systematic";
   - weights signals as strong (1.0, e.g. `architecture`, `audit`,
     `readme`) or weak (0.5, e.g. `system`, `fix`, `policy`), sums them
     per class, and counts each phrase once;
   - adds a chat prior of 0.25 and normalizes, so one strong keyword
     reports 0.8 and one weak keyword about 0.67, never 1.0;
   - applies the same 0.3 gap rule for the secondary class. Ties break
     in the order debug, architecture, compliance, writing, so
     "debug the architecture" yields debug with architecture as
     secondary;
   - returns chat at confidence 0.0 when nothing matches.

5. **Classification cannot fail the request.** `classify_intent` and
   `classify_query` return their output directly. The old
   `ClassifyStageError` and the `Err → Chat` arm in the `loom_think`
   handler are gone. `ClassificationError::Validation` was never
   constructed, so it was removed.

## Consequences

### Positive

- Queries are classified by intent, not by vocabulary, including
  queries that name no keyword at all.
- `primary_confidence` and `secondary_class` in the audit log reflect
  the model's actual distribution, so the secondary-profile merge
  (Requirement 9.6) runs when it should.
- With the LLM down, the fallback no longer misfires on substrings, and
  its confidences show that it is a heuristic.
- The `model` column shows which path produced each classification, so
  fallback traffic is visible on the dashboard.

### Negative

- **Latency on every `loom_think`.** Queries that used to short-circuit
  now pay a `gemma4:e4b` round trip: typically well under a second when
  the model is warm, and several seconds on a cold load. ADR-009 chose
  the small model for exactly this stage; we accept the cost because a
  wrong class degrades the whole context.
- **Slow failure when Ollama hangs.** The client's 300 s
  `REQUEST_TIMEOUT` and three retries are not configurable (ADR-011).
  A hung (rather than down) Ollama delays classification before the
  fallback runs. A refused connection fails fast, after about 1.5 s of
  retry backoff.
- **Two lists to maintain.** Keyword signals still need curating, but a
  bad entry now only affects the fallback path.

### Neutral

- The retrieval profiles, per-class weights, and four-dimension ranker
  are unchanged. Only the input that selects them changed, so no
  benchmark retune is needed. The benchmark's per-condition precision
  can still move, because queries that used to be misclassified now
  pull different profiles.
- `task_class_override` on `loom_think` still bypasses classification
  entirely.
