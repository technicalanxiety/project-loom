# ADR-009: Extraction model selection for memory-bandwidth-bound hosts

## Status

Accepted. Amended 2026-12 (Apple Silicon tier, measured bake-off,
classifier build) — see the amendment at the end, which supersedes the
classification default below.

## Context

ADR-002 and its 2026-04 amendment establish Ollama as the inference
path and give two defaults for `EXTRACTION_MODEL`: `gemma4:e4b` for
"16 GB hosts" and `gemma4:26b` for "larger-memory hosts." That framing
assumes total RAM is the only axis that matters. It isn't.

The reference dev node is a Beelink SER5 — AMD Ryzen 5 with integrated
Vega graphics and 32 GB DDR4. Memory *capacity* is fine (any of the
three candidate models fit). Memory *bandwidth* is the bottleneck: the
iGPU shares system DDR4 at ~50 GB/s, compared to dedicated VRAM on a
discrete card at ~500+ GB/s. Inference throughput on this class of
hardware tracks bandwidth, not compute, not RAM size.

Empirically on that host:

| Model | Size | Per-episode extraction | Structured-output quality |
|---|---|---|---|
| `gemma4:26b` | 17 GB | 4-5 min | Good |
| `gemma4:e4b` | 3.3 GB | ~5 s | **Unusable** — returns empty content for complex extraction prompts |
| `qwen2.5:14b` | 8.9 GB | 30-60 s | Reliable JSON |

`gemma4:26b` blows the worker's per-request timeout (previously 30 s,
now 300 s — see *Consequences*) and makes the pipeline impractically
slow: a 2000-episode backlog would take days. `gemma4:e4b` is fast
enough but silently returns `""` for the 25-predicate fact-extraction
prompt, so the pipeline completes without producing facts. Neither is
acceptable.

The timeout issue deserves its own note. Bumping `REQUEST_TIMEOUT` from
30 s to 300 s in `src/llm/client.rs` was a prerequisite: any model
slower than 30 s/request failed before it could produce output, which
also made this benchmarking impossible until the bump landed. 300 s
accommodates the slow path (`gemma4:26b` on iGPU) without masking real
connectivity problems, and embeddings — which always return in under a
second — are unaffected.

## Decision

Introduce a third hardware tier in the `EXTRACTION_MODEL` guidance:

- **Discrete GPU / high bandwidth (≥16 GB VRAM)**: `gemma4:26b` — use
  the full MoE extractor.
- **Shared-memory iGPU or CPU-only, ≥16 GB system RAM**:
  **`qwen2.5:14b`** — best quality/speed trade-off for the class.
- **Very tight memory (≤16 GB total, no discrete GPU)**: `gemma4:e4b`
  accepting lower extraction quality, *or* run extraction off-host via
  Azure OpenAI fallback.

`gemma4:e4b` remains the default for classification everywhere — the
classifier prompt is simple enough that it produces reliable output
even on the small model, and classification latency matters more than
classification quality in the overall pipeline.

The per-request HTTP timeout stays at 300 s project-wide. It is not
configurable — a single constant keeps the operating envelope honest.

## Consequences

### Positive

- Operators on iGPU / APU hardware get a practical default that
  actually produces facts within one ingestion cycle.
- The three-tier framing makes the *bandwidth* axis explicit, so
  future hardware classes (ARM SoCs, Snapdragon X, Strix Halo, etc.)
  map cleanly onto whichever tier their memory path resembles.
- Bumping `REQUEST_TIMEOUT` to 300 s unblocks anyone on slow hardware
  who hits the previous 30 s wall silently.

### Negative

- `qwen2.5:14b` is a different model family from `gemma4:*`, so
  prompt tuning that was validated against Gemma may need revisiting
  if output drift appears in the benchmark suite.
- The longer timeout means a genuinely hung Ollama process takes 5
  minutes to surface as a failed episode instead of 30 seconds.
  Acceptable trade-off given the retry/backoff state machine (ADR-007)
  bounds total wasted work.

### Neutral

- Total model-storage footprint is unchanged; operators pull only the
  tier they need.
- Azure OpenAI fallback still applies as the escape hatch for any
  host where local extraction is impractical at any tier.

## Amendment (2026-12): Apple Silicon tier, chosen by bake-off

### Context

The reference host is now a Mac mini (Apple M6, 32 GB unified memory)
running Ollama 0.40.22 natively (ADR-002 amendment). Metal can wire
about 25 GiB of that for models; Ollama evicts loaded models to fit
anything new inside that budget.

With `qwen2.5:14b` as extractor, episodes failed at a high rate once
the stale-claim fix (ADR-007) let every one of them run to completion.
A single episode could hold the worker for about 75 minutes: 300 s
timeouts retried three times in-client, then up to five worker attempts.
The timeouts were symptoms. Two root causes, both now fixed (see the
ADR-011 amendment):

1. **Schema gap.** `ExtractedEntity.properties` was skipped in the JSON
   Schema but present in the prompt's example. The grammar forbids keys
   the schema omits, so after `aliases` the model could not emit
   `properties` or close the object, and repeated aliases until the
   output budget ran out.
2. **Thinking models.** `gemma4` and Qwen3.x reason by default on
   Ollama's OpenAI endpoint. The reasoning consumed the whole output
   budget and returned no JSON.

Rather than pick the next model by reputation, we measured.

### Method

`cli/extraction-bakeoff.py` (stdlib only) replays real episodes against
each candidate with the engine's own prompts and JSON Schemas (dumped
from the Rust types, so the grammar is identical) and the engine's
4,096-token output cap, with thinking disabled. Sample: 8 episodes from
`weaving-memory-test`, stratified by size, 4,221–42,141 chars. Each
model ran entity extraction, then fact extraction, per episode. A stage
passes if it finishes (`finish_reason = stop`) with valid JSON inside
300 s.

Limits, stated plainly: n = 8 on one host, no gold labels. Quality was
judged by reading the output, not scored. A consensus-recall metric
(entities most models agree on) was computed and discarded because it
moved with the set of voters.

### Results — extraction

| Model | Both stages pass | Entity s (median) | Fact s (median) | GPU GiB | Failure mode |
|---|---|---|---|---|---|
| `gemma4:26b` (MoE, 4B active) | **8/8** | **8.2** | **8.4** | 15.0 | none |
| `gemma4:12b` | 4/8 | 18.5 | 20.8 | 7.1 | repetition loops (a name repeated to the token cap) |
| `qwen2.5:14b` | 3/8 | 35.8 | 30.7 | 14.1 | 3 fact calls timed out at 300 s, 1 hit the token cap |
| `qwen3.8:27b` (dense) | 7/8 | 50.0 | 78.0 | 18.1 | over-extracts: 283 entities to `gemma4:26b`'s 122 across the same episodes (71 vs 11 on one 4,914-char episode), 9 of them bare numbers (`0.03`, `15%`, `zero`); 1 fact output exceeded 4,096 tokens |

Medians are over the calls that passed. `Ternary-Bonsai-2.5-27B`
(Q2_0 GGUF) could not be tested: Ollama 0.40.22 refuses to load it
(`unsupported tensor "output.weight" size overflows`).

`gemma4:26b` was the only model to pass every episode, and also the
fastest by 2–6×. It is a mixture-of-experts model, so on a
bandwidth-bound host it reads about 4B parameters per token while
keeping 26B of capacity. That is exactly the axis this ADR identified,
and it is why it beats the smaller dense models here.

### Results — classification

30 hand-labelled queries plus 8 real queries from the audit log:

| Build | Labelled | Median latency | GPU GiB |
|---|---|---|---|
| `gemma4:e4b` (bare tag → MLX nvfp4 on Apple Silicon) | 30/30 | 0.41 s | 8.7–10.2 |
| `gemma4:e4b-it-qat` (llama.cpp, quantization-aware trained) | 30/30 | ~2.0 s | 0.44 |

The two agreed on 7 of the 8 real queries. They split on "What does
Loom use?", which is ambiguous either way.

### Co-residency

At its default 32K context `gemma4:26b` took 20.5 GiB. Next to the MLX
classifier that exceeded the Metal budget, so the two evicted each
other. One classification waited 84 s behind an in-flight extraction,
and every query paid a model reload. Two changes fixed it, both shipped
as Modelfiles in `ollama/`:

- **Extractor at 24K context** (`gemma4-26b-24k`, ~16 GiB). The largest
  stored episode (~59K chars, ~18K tokens) still fits with the fact
  prompt and the output cap.
- **QAT classifier at 8K context** (`gemma4-e4b-qat-8k`, 0.44 GiB).

Extractor, classifier and `nomic-embed-text` now stay resident together
at about 17 GiB, with `OLLAMA_KEEP_ALIVE=-1`. Classification during
extraction measured 0.13–1.2 s on short prompts, and about 2 s with the
full prompt. The backlog of 55 episodes then completed with 0 failures.
The QAT build is ~5× slower per classification than the MLX build, but
still faster than any single extraction, and it never forces an
eviction.

### Decision

Tiers, revised:

- **Apple Silicon, ≥32 GB unified memory**: `gemma4:26b` at a 24K
  context (`ollama/Modelfile.gemma4-26b-24k`) for extraction and
  consolidation synthesis. Classifier `gemma4:e4b-it-qat` at an 8K
  context. Embeddings `nomic-embed-text`. Keep-alive forever.
- **Discrete GPU, ≥16 GB VRAM**: `gemma4:26b`. Unchanged and not
  re-measured.
- **Shared-memory iGPU / APU / CPU-only**: `qwen2.5:14b` remains the
  recorded recommendation from the original measurement. That
  measurement predates the schema fix and thinking-off. On Apple Silicon
  `qwen2.5:14b` lost to `gemma4:26b` on both reliability and speed, so
  re-run the bake-off on such a host before relying on it.
- **Very tight memory**: unchanged.

Rules that hold on every tier:

- **Classify with the QAT build, not the bare tag.** On Apple Silicon
  `gemma4:e4b` resolves to a 9.5 GB MLX build that will not co-reside
  with a 26B extractor in 32 GB.
- **Thinking off.** The engine sends `reasoning_effort: "none"` on every
  Ollama chat request. A thinking model without it returns no JSON.
- **Size contexts so every model fits at once.** Check `ollama ps`: all
  three models at 100% GPU, `UNTIL` reads `Forever`.
- **Choose by measurement.** Run `cli/extraction-bakeoff.py` against
  your own episodes before changing `EXTRACTION_MODEL`.

### Consequences

- **Positive.** Extraction went from 3/8 to 8/8 on the sample, and from
  minutes to under 10 s per stage. Classification no longer queues
  behind extraction. Consolidation synthesis uses the configured
  extraction model (ADR-012 amendment), so one model now serves both.
- **Negative.** The setup depends on two locally built Ollama models.
  `ollama create` has to be re-run on a new host, and the engine fails
  with "model not found" until it is. `OLLAMA_KEEP_ALIVE` set through
  `launchctl` does not survive a reboot (see `ollama/README.md`). The
  QAT classifier adds ~1.6 s per query compared with the MLX build.
- **Neutral.** The evidence is one host and eight episodes. A new model
  family, a new Ollama release, or a different corpus can change the
  answer; the harness exists so that changing it is cheap.
