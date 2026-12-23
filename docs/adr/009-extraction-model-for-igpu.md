# ADR-009: Extraction model selection for memory-bandwidth-bound hosts

## Status

Accepted. Amended 2026-12 (Apple Silicon tier, measured bake-off,
classifier build), which supersedes the classification default below, and
2026-12-23 (Ollama kept over oMLX). See the amendments at the end.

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
- **Thinking off, except for extraction.** Classification and synthesis
  send `reasoning_effort: "none"`; without it a thinking model spends the
  output cap reasoning and returns no JSON. Extraction reasons first (see
  the 2026-12-18 amendment).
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

## Amendment — 2026-12-18: extraction thinks

The bake-off above measured whether extraction finished and how fast, not
whether the facts were right. A hand-labelled sample of 7
technical-anxiety episodes (each fact checked against its episode as
correct, true but useless, or wrong) showed the thinking-off extractor
was mostly wrong:

| `gemma4-26b-24k` | Facts | Correct | Useless | Wrong |
|---|---|---|---|---|
| Old prompt, thinking off | 67 | 32% | 28% | 38% |
| Tightened prompt, thinking off | 49 | 36% | 22% | 40% |
| Tightened prompt, thinking on | 49 | 59% | 24% | 16% |

Prompt rules alone barely moved it; the model ignored the new negative
rules. With reasoning it stopped attributing authorship to whoever was
named, stopped turning co-occurrence into relations, and nearly stopped
producing implied facts (2 of 49).

Thinking failed in the original bake-off because the engine samples at
temperature 0.1: gemma4's reasoning then repeats itself until any cap.
At Gemma's recommended sampling (temperature 1.0, top_p 0.95) all 14
calls finished.

**Decision.** Entity and fact extraction call Ollama with `Thinking::On`:
no `reasoning_effort`, temperature 1.0, top_p 0.95, and a 12,288-token
output cap (reasoning counts toward it; the largest call used 7,234).
Classification and consolidation synthesis keep `Thinking::Off`. The
Azure fallback body is unchanged.

**Cost.** Per episode, extraction went from 15–25 s to 2–3.5 minutes
(entity call 44–79 s, fact call 66–149 s). The worker processes one
episode at a time in the background, so live capture is unaffected; a
full namespace re-extract of ~200 episodes takes about 10 hours. The
slowest call (149 s, 31K-char episode) is inside the fixed 300 s
`REQUEST_TIMEOUT`; at ~55 tok/s the 12,288-token cap ends a runaway in
about 225 s, still inside it.


## Amendment — 2026-12-19: second bake-off, Qwen3.8 on trial

Eight configurations of ~20–32B models ran the tightened prompts on the
same 7 technical-anxiety episodes, thinking on unless noted. A second
run removed every limit (no timeout, no output cap, reasoning streamed
to logs) to separate slow models from looping ones: every call that had
failed finished, none looped. The earlier failures were slow dense
models and GPU contention with the live engine. Facts from all models
were pooled, deduplicated, shuffled and labelled with model names
hidden (one labeller).

| Model | Facts | Correct | Useless | Wrong | Correct facts | Per call |
|---|---|---|---|---|---|---|
| Bonsai 2.5 27B (ternary, Q2_0, llama-server) | 25 | 64% | 36% | 0% | 16 | 9–18 min |
| `qwen3.8:27b`, thinking | 82 | 60% | 30% | 10% | 49 | ~140–310 s |
| `gemma4:26b` (current) | 49 | 47% | 37% | 16% | 23 | ~45–150 s |
| `gpt-oss:20b` | 54 | 43% | 24% | 33% | 23 | fast |
| `qwen3.8:27b`, no thinking | 76 | 36% | 21% | 43% | 27 | ~50 s |
| `nemotron-3-nano:30b-a3b` | 38 | 29% | 29% | 42% | 11 | slow |
| `granite4:32b-a9b-h` | 9 | 22% | 0% | 78% | 2 | — |
| `glm-4.7-flash` | 51 | 16% | 41% | 43% | 8 | slow |

Qwen3.8 with thinking found twice gemma4's correct facts with fewer
wrong ones, but two of its calls exceed 300 s, and a dense 27B runs
about 3x slower than the gemma4 MoE on a 32 GB Mac. Bonsai never erred
but extracted little, and nothing at all from an episode whose human
speaker is unnamed. Its ternary weights halve memory, not latency.

**Decision.** Run `qwen3.8-27b-24k` (`ollama/Modelfile.qwen3.8-27b-24k`)
as `EXTRACTION_MODEL` on trial; synthesis follows it. Classification
and embeddings are unchanged. The repo default stays `gemma4-26b-24k`
until the trial ends.

This supersedes two earlier rules:

- **The timeout is configurable for extraction.**
  `EXTRACTION_TIMEOUT_SECS` (default 300; 0 disables it) sets the
  per-request timeout of thinking calls. Every other call keeps the
  fixed 300 s `REQUEST_TIMEOUT`, so a stuck classification still cannot
  hang `loom_think`. With no timeout, the worker's 45-minute claim
  deadline (ADR-007) bounds an episode, and the 12,288-token output cap
  still ends a runaway generation with a named error (Qwen used at most
  8,361 tokens).
- **Thinking sampling lives in the Modelfile.** Extraction calls send no
  temperature or top_p; each Modelfile sets its family's recommended
  values (gemma4 1.0/0.95, Qwen3.8 0.6/0.95/top_k 20). Verified on
  Ollama 0.40: the OpenAI-compatible endpoint applies Modelfile sampling
  when the request omits it. Calls with thinking off still send 0.1.

**Trial exit.** Re-label a sample of Qwen-extracted facts the same way
and re-run the recall comparison of ADR-018. Keep Qwen if its facts stay
more precise in production; drop back to gemma4 if the slower pipeline
buys nothing recall or the dashboard uses.

**Open.** Transcripts label the human `Human:` and never name the
namespace owner, so models drop or garble facts about them. Telling the
extractor who the human speaker is should help every model.

## Amendment — 2026-12-22: thinking cap 20,480, Qwen at 32K context

**Context.** The full re-extract on Qwen (ADR-019) left three episodes
`failed` after five attempts each, all on fact extraction at the
12,288-token cap. They are dense: 24–32K characters and 37–56 entities.
Replaying them showed no loop (12-gram repetition at most 0.11). Qwen
numbers every candidate fact in its reasoning, re-checks each against the
text, then writes the JSON, so the list is written twice. How long it
reasons varies a lot by sample: one episode produced 70 facts after
6,115 tokens and nothing after 12,288 on the next run. Entity calls on
the same episodes reached 11,073 tokens.

**Decision.**

- `THINKING_MAX_OUTPUT_TOKENS` is 20,480.
- Prompt plus cap must fit `num_ctx`. The largest episode (45K
  characters) makes a prompt of about 13K tokens, so the trial model is
  rebuilt as `qwen3.8-27b-32k` (`ollama/Modelfile.qwen3.8-27b-32k`).
  Only 16 of Qwen3.8's 64 layers keep a KV cache, so 32K costs about
  0.5 GiB more than 24K.
- The `gemma4-26b-24k` default leaves about 11–15K tokens of output room
  on large prompts. gemma4 reasons in ~7K tokens, so it stays at 24K; a
  call that fills the context still ends as a named failure.
- `LlmError::OutputTruncated` reports reasoning and content character
  counts, replacing "likely a generation loop".

**Consequence.** Calls that already finish early are unaffected. The
higher cap did not remove the failure: on the requeue, 3 of the 6 fact
attempts on these episodes still hit it, with 67–76K characters of
reasoning and no content. All three episodes completed within three
attempts, so the ADR-007 retry is what recovers them. A further raise is
not the next step; each truncated attempt already costs 13–20 minutes.

## Amendment — 2026-12-23: Ollama stays the server, oMLX rejected

**Context.** oMLX 0.8.8 (a macOS-native MLX server) was compared with
Ollama on this Mac, each running its own build of Qwen3.8-27B: oMLX's
`oQ4e-mtp` and Ollama's `qwen3.8-27b-32k`. Twelve episodes completed on
both. Fifty storable facts per server were labelled blind.

| | Ollama | oMLX |
|---|---|---|
| Time for the 12 episodes | 92 min | 71 min |
| Tokens per second | 29.0 | 23.8 |
| Storable facts | 283 | 127 |
| Correct / vague / wrong | 39 / 6 / 5 | 44 / 5 / 1 |
| Correct facts, scaled up | ~221 | ~112 |

oMLX finished sooner because it wrote fewer tokens, not because it
generated them faster.

**Decision.** Ollama stays. A wrong fact can be caught after extraction; a
missed one cannot. The fact check (ADR-020) caught about three quarters of
Ollama's wrong facts and kept nearly all of the correct ones, which leaves
about twice oMLX's correct facts at close to its accuracy.

**Also against oMLX.** On one supersession case (React added, so Vite
retired) its build was wrong 10 times out of 10, where Ollama's was right
every time. Extraction needs `reasoning_parser` set in oMLX's model
settings, or a JSON schema silently turns thinking off.

**Not tested.** Two requests at once, and one episode a live capture
interrupted. Neither would close a gap of this size in facts found. This
settles the server only; the Qwen3.8 trial above keeps its own exit test.
