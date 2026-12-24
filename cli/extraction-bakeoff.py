#!/usr/bin/env python3
"""Compare extraction models or inference servers on real Loom episodes.

Runs the engine's two extraction calls (entities, then facts) against each
target through its OpenAI-compatible endpoint. Requests match the engine's
`build_ollama_chat_body` (loom-engine/src/llm/client.rs): with thinking on,
the extraction default, no temperature is sent, so the server's model
defaults apply, and the cap is 20,480 tokens. `--no-think` sends
`reasoning_effort` with temperature 0.1 and a 4,096 cap, as classification,
synthesis and the supersession judge do.

A target is `label,url,model[,KEY_ENV]`, so one model can be compared across servers
(Ollama against oMLX) as well as several models on one server
(`--models` is shorthand for targets on `--ollama`). Ollama targets are
detected by `/api/version`; for them the harness loads the model alongside
`--resident` and records how much of it sits on the GPU. Before any target,
Ollama keeps only `--resident` loaded, so a 27B model on another server isn't
competing with a resident copy of itself.

Each call streams, to record time to first token. Rows go to `--out` as
JSONL with the parsed facts, ready for blind C/U/W labelling. Timestamps let
you check for overlap with the live worker: a running engine competes for
the GPU whenever it picks up an episode.

KEY_ENV names an environment variable holding the server's API key (oMLX
requires one), sent as a bearer token; the key never goes on the command
line.

`--smoke` checks one target's compatibility instead: reasoning appears with
thinking on alongside a JSON schema, thinking off is honoured, the
supersession judge gives the expected answers, a cap reports
`finish_reason: "length"`, and usage is returned.

Usage:
    cli/extraction-bakeoff.py --schemas schemas.json --smoke \\
        --target omlx,http://localhost:8000,Qwen3.8-27B-oQ4e-mtp,OMLX_API_KEY

    cli/extraction-bakeoff.py --schemas schemas.json --per-bucket 3 \\
        --extra-episode d7ffab21-b752-4efb-b3ac-9e5d9ebd8d8d \\
        --target ollama,http://localhost:11434,qwen3.8-27b-32k \\
        --target omlx,http://localhost:8000,Qwen3.8-27B-oQ4e-mtp,OMLX_API_KEY --concurrency 2

`--schemas` is the sanitized entity/fact/supersession schema set the engine
sends; dump it with the ignored `dump_extraction_schemas` test (see
ollama/README.md). Keeping it as an input means the bake-off cannot drift
from a hand-copied schema. `--concurrency` only helps if the server also
accepts that many requests at once (`OLLAMA_NUM_PARALLEL`, oMLX
`--max-concurrent-requests`).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
PROMPTS = REPO / "loom-engine" / "prompts"

# Mirrors loom-engine/src/llm/client.rs.
MAX_OUTPUT_TOKENS = 4096
THINKING_MAX_OUTPUT_TOKENS = 20_480
NO_THINK_TEMPERATURE = 0.1

# Content-length buckets (chars). Extraction time and failures track size,
# so the sample is stratified rather than random.
BUCKETS = [(0, 5_000), (5_000, 15_000), (15_000, 30_000), (30_000, 10**9)]

# Supersession judge cases (2026-12-20), with the answers Ollama/Qwen3.8 gave
# and a careful reader would give.
JUDGE_CASES = [
    ("replacement", """New facts:
N1: Project Loom extracts_facts_with Qwen3.8 (valid from 2026-12-19)
N2: Qwen3.8 replaced gemma4 (valid from 2026-12-19)

Existing facts:
E1: Project Loom extracts_facts_with gemma4 (valid from 2026-12-10)
E2: Project Loom uses nomic-embed-text (valid from 2026-12-10)
E3: Project Loom uses Postgres (valid from 2026-12-02)
E4: Project Loom classifies_with gemma4-e4b-qat-8k (valid from 2026-12-12)
E5: gemma4 runs_on Ollama (valid from 2026-12-10)""", {("E1", "N1")}),
    ("coexisting", """New facts:
N1: Project Loom uses Rust (valid from 2026-12-19)
N2: loom-dashboard built_with React (valid from 2026-12-19)

Existing facts:
E1: Project Loom uses Postgres (valid from 2026-12-02)
E2: Project Loom uses Caddy (valid from 2026-12-02)
E3: loom-dashboard built_with Vite (valid from 2026-12-05)""", set()),
    ("legacy_generic", """New facts:
N1: Project Loom extracts_facts_with Qwen3.8 (valid from 2026-12-19)

Existing facts:
E1: Project Loom uses gemma4 (valid from 2026-12-10)
E2: Project Loom uses nomic-embed-text (valid from 2026-12-10)""", {("E1", "N1")}),
]


# ---------------------------------------------------------------------------
# Database and episodes
# ---------------------------------------------------------------------------

def psql(sql: str) -> str:
    """Run a query inside the postgres container and return raw output."""
    result = subprocess.run(
        ["docker", "compose", "exec", "-T", "postgres", "sh", "-c",
         'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -At -c "$0"', sql],
        cwd=REPO, capture_output=True, text=True, check=False,
    )
    if result.returncode != 0:
        sys.exit(f"psql failed: {result.stderr.strip()}")
    return result.stdout


def sql_list(values: list[str]) -> str:
    """Quote values for an IN list. Inputs are CLI args (ids, namespaces)."""
    for v in values:
        if not re.fullmatch(r"[A-Za-z0-9_.-]+", v):
            sys.exit(f"refusing unexpected value in SQL list: {v!r}")
    return ",".join(f"'{v}'" for v in values)


def episode_rows(where: str) -> list[dict]:
    rows = psql(
        "SELECT json_build_object('id', id, 'namespace', namespace, 'content', content) "
        f"FROM loom_episodes WHERE deleted_at IS NULL AND {where};"
    )
    return [json.loads(line) for line in rows.splitlines() if line]


def sample_episodes(namespaces: list[str], per_bucket: int, seed: str) -> list[dict]:
    """Deterministic stratified sample: the same episodes for the same seed."""
    if not re.fullmatch(r"[A-Za-z0-9_.-]+", seed):
        sys.exit(f"--seed must be a plain word, got {seed!r}")
    ns = f"namespace IN ({sql_list(namespaces)}) AND " if namespaces else ""
    episodes = []
    for low, high in BUCKETS:
        episodes += episode_rows(
            f"{ns}length(content) >= {low} AND length(content) < {high} "
            f"ORDER BY md5(id::text || '{seed}') LIMIT {per_bucket}"
        )
    return episodes


# ---------------------------------------------------------------------------
# Servers
# ---------------------------------------------------------------------------

def is_ollama(url: str) -> bool:
    try:
        with urllib.request.urlopen(f"{url}/api/version", timeout=5) as resp:
            return "version" in json.load(resp)
    except (OSError, ValueError):
        return False


def ollama_post(url: str, path: str, body: dict, timeout: float) -> None:
    urllib.request.urlopen(urllib.request.Request(
        f"{url}{path}", data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"}), timeout=timeout).read()


def load_model(url: str, model: str) -> None:
    """Load a model on Ollama and keep it resident for the run."""
    if "embed" in model:
        ollama_post(url, "/api/embed", {"model": model, "input": "warm", "keep_alive": "60m"}, 600)
    else:
        ollama_post(url, "/api/generate", {"model": model, "keep_alive": "60m"}, 600)


def unload_model(url: str, model: str) -> None:
    ollama_post(url, "/api/generate", {"model": model, "keep_alive": 0}, 60)


def residency(url: str) -> list[dict]:
    with urllib.request.urlopen(f"{url}/api/ps", timeout=10) as resp:
        models = json.load(resp)["models"]
    return [{"name": m["name"],
             "gib": round(m["size"] / 2**30, 1),
             "gpu_pct": round(100 * m["size_vram"] / m["size"]) if m["size"] else 0}
            for m in models]


def prepare_ollama(ollama: str, resident: list[str], target_model: str | None) -> list[dict]:
    """Leave only the resident models (plus an Ollama target) loaded."""
    keep = set(resident) | ({target_model} if target_model else set())
    for other in residency(ollama):
        if other["name"] not in keep:
            unload_model(ollama, other["name"])
    for m in [*resident, *([target_model] if target_model else [])]:
        load_model(ollama, m)
    return residency(ollama)


class SwapSampler:
    """Peak macOS swap use during a run: the sign a model doesn't fit."""

    def __init__(self) -> None:
        self.peak_mb = self.start_mb = self.read()
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    @staticmethod
    def read() -> float | None:
        try:
            out = subprocess.run(["sysctl", "-n", "vm.swapusage"],
                                 capture_output=True, text=True, check=True).stdout
            return float(re.search(r"used = ([\d.]+)M", out).group(1))
        except (OSError, subprocess.CalledProcessError, AttributeError):
            return None

    def _run(self) -> None:
        while not self._stop.wait(10):
            now = self.read()
            if now is not None and (self.peak_mb is None or now > self.peak_mb):
                self.peak_mb = now

    def __enter__(self) -> "SwapSampler":
        self._thread.start()
        return self

    def __exit__(self, *_exc) -> None:
        self._stop.set()
        self._thread.join()


# ---------------------------------------------------------------------------
# Chat calls
# ---------------------------------------------------------------------------

def chat_body(model: str, system: str, user: str, schema_name: str, schema: dict,
              think: bool, reasoning_off: str, max_tokens: int | None = None,
              thinking_budget: int | None = None, reasoning_on: str | None = None) -> dict:
    """Request body as the engine builds it for the given thinking mode."""
    body = {
        "model": model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "response_format": {
            "type": "json_schema",
            "json_schema": {"name": schema_name, "schema": schema, "strict": True},
        },
        "stream": True,
        "stream_options": {"include_usage": True},
    }
    if think:
        body["max_tokens"] = THINKING_MAX_OUTPUT_TOKENS
        if thinking_budget is not None:
            body["thinking_budget"] = thinking_budget
        if reasoning_on is not None:
            body["reasoning_effort"] = reasoning_on
    else:
        body["max_tokens"] = MAX_OUTPUT_TOKENS
        body["temperature"] = NO_THINK_TEMPERATURE
        body["reasoning_effort"] = reasoning_off
    if max_tokens is not None:
        body["max_tokens"] = max_tokens
    return body


def chat(target: dict, body: dict, timeout: float | None) -> dict:
    """One streamed chat call; never raises, returns a record."""
    headers = {"Content-Type": "application/json"}
    if target.get("api_key"):
        headers["Authorization"] = f"Bearer {target['api_key']}"
    req = urllib.request.Request(
        f"{target['url']}/v1/chat/completions", data=json.dumps(body).encode(),
        headers=headers)
    started_at = datetime.now(timezone.utc).isoformat(timespec="seconds")
    start = time.monotonic()
    first_token = first_content = None
    content, reasoning, finish, usage = [], [], None, {}
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            for raw in resp:
                line = raw.decode("utf-8", "replace").strip()
                if not line.startswith("data:"):
                    continue
                data = line[5:].strip()
                if data == "[DONE]":
                    break
                chunk = json.loads(data)
                if chunk.get("error"):  # the server gave up mid-stream
                    return {"ok": False, "error": f"stream error: {str(chunk['error'])[:300]}",
                            "started_at": started_at, "secs": round(time.monotonic() - start, 1)}
                usage = chunk.get("usage") or usage
                for choice in chunk.get("choices") or []:
                    delta = choice.get("delta") or {}
                    r = delta.get("reasoning") or delta.get("reasoning_content") or ""
                    c = delta.get("content") or ""
                    if (r or c) and first_token is None:
                        first_token = time.monotonic() - start
                    if c and first_content is None:
                        first_content = time.monotonic() - start
                    reasoning.append(r)
                    content.append(c)
                    finish = choice.get("finish_reason") or finish
    except (OSError, ValueError) as exc:  # URLError, timeouts, bad JSON chunks
        detail = exc.read().decode()[:300] if isinstance(exc, urllib.error.HTTPError) else ""
        return {"ok": False, "error": f"{type(exc).__name__}: {exc} {detail}".strip(),
                "started_at": started_at, "secs": round(time.monotonic() - start, 1)}

    secs = time.monotonic() - start
    text, reasoning_text = "".join(content), "".join(reasoning)
    # A grammar that covers the whole output leaves no room to think, and oMLX
    # then streams the JSON itself as reasoning before repeating it as content.
    if reasoning_text.strip() == text.strip():
        reasoning_text = ""
    completion = usage.get("completion_tokens")
    gen_secs = secs - (first_token or 0)
    record = {
        "started_at": started_at,
        "secs": round(secs, 1),
        "ttft_secs": round(first_token, 1) if first_token is not None else None,
        "first_content_secs": round(first_content, 1) if first_content is not None else None,
        "finish": finish,
        "prompt_tokens": usage.get("prompt_tokens"),
        "completion_tokens": completion,
        "tok_per_s": round(completion / gen_secs, 1) if completion and gen_secs > 0 else None,
        "reasoning_chars": len(reasoning_text),
        "content_head": text[:300],
        "content_tail": text[-300:],
    }
    try:
        record["parsed"] = json.loads(text)
        record["ok"] = finish == "stop"
    except json.JSONDecodeError:
        record["ok"] = False
        record["error"] = "invalid JSON"
    return record


def normalize_entity_name(name: str) -> str:
    """Mirrors normalize_entity_name in loom-engine/src/llm/extraction.rs."""
    return name.strip().strip("'\"`,; \t\n\r")


def fact_prompt_names(parsed: dict | None) -> list[str]:
    """Names the engine puts in the fact prompt: extracted names plus aliases."""
    if not isinstance(parsed, dict) or not isinstance(parsed.get("entities"), list):
        return []
    names: dict[str, None] = {}
    for e in parsed["entities"]:
        if not isinstance(e, dict):
            continue
        name = normalize_entity_name(str(e.get("name", "")))
        if name:
            names[name] = None
            for alias in e.get("aliases") or []:
                names.setdefault(str(alias), None)
    return sorted(names)


# ---------------------------------------------------------------------------
# Bake-off
# ---------------------------------------------------------------------------

def run_episode(target: dict, ep: dict, schemas: dict, prompts: dict, args) -> dict:
    url, model = target["url"], target["model"]
    ent = chat(target, chat_body(model, prompts["entity"], ep["content"], "entity_extraction",
                              schemas["entity"], args.think, args.reasoning_off,
                              thinking_budget=args.thinking_budget,
                              reasoning_on=args.reasoning_on), args.timeout)
    names = fact_prompt_names(ent.get("parsed"))
    if ent.get("ok"):
        system = prompts["fact"].replace(
            "{{ENTITY_NAMES}}", "\n".join(f"- {n}" for n in names) or "(none)")
        fact = chat(target, chat_body(model, system, ep["content"], "fact_extraction",
                                   schemas["fact"], args.think, args.reasoning_off,
                                   thinking_budget=args.thinking_budget,
                                   reasoning_on=args.reasoning_on), args.timeout)
    else:
        fact = {"ok": False, "error": "skipped"}
    facts = (fact.get("parsed") or {}).get("facts", []) if isinstance(fact.get("parsed"), dict) else []
    row = {
        "target": target["label"], "model": model, "url": url,
        "episode": ep["id"], "namespace": ep["namespace"], "chars": len(ep["content"]),
        "entity": {k: v for k, v in ent.items() if k != "parsed"},
        "fact": {k: v for k, v in fact.items() if k != "parsed"},
        "entity_names": names,
        "fact_count": len(facts),
        "facts": facts,
    }
    print(f"  [{target['label']}] {row['chars']:>6} chars  "
          f"entity {ent.get('secs'):>6}s {ent.get('finish') or ent.get('error')}/{len(names)}  "
          f"fact {fact.get('secs', '-')}s {fact.get('finish') or fact.get('error')}/{row['fact_count']}",
          flush=True)
    return row


def bakeoff(targets: list[dict], episodes: list[dict], schemas: dict, args) -> None:
    prompts = {"entity": (PROMPTS / "entity_extraction.txt").read_text(),
               "fact": (PROMPTS / "fact_extraction.txt").read_text()}
    results, runs = [], []
    with args.out.open("w") as out:
        for target in targets:
            fit = None
            if args.ollama and is_ollama(args.ollama):
                fit = prepare_ollama(args.ollama, args.resident,
                                     target["model"] if target["ollama"] else None)
            print(f"\n== {target['label']} ({target['model']} @ {target['url']})  "
                  f"concurrency {args.concurrency}  ollama resident: {fit}", flush=True)
            start = time.monotonic()
            with SwapSampler() as swap, ThreadPoolExecutor(args.concurrency) as pool:
                rows = list(pool.map(
                    lambda ep: run_episode(target, ep, schemas, prompts, args), episodes))
            run = {"target": target["label"], "wall_secs": round(time.monotonic() - start),
                   "concurrency": args.concurrency, "fit": fit,
                   "swap_start_mb": swap.start_mb, "swap_peak_mb": swap.peak_mb}
            runs.append(run)
            for row in rows:
                row["run"] = run
                out.write(json.dumps(row) + "\n")
            out.flush()
            results += rows
    summarize(results, runs)


def summarize(results: list[dict], runs: list[dict]) -> None:
    """Per-target totals plus recall against the cross-target consensus.

    There is no gold set, so "consensus" is every entity name at least two
    targets found in the same episode. It is a proxy for recall, not
    precision: precision comes from labelling the facts in --out blind.
    """
    by_ep: dict[str, list[dict]] = {}
    for r in results:
        by_ep.setdefault(r["episode"], []).append(r)
    med = lambda xs: sorted(xs)[len(xs) // 2] if xs else "-"  # noqa: E731

    print("\ntarget        ok   wall_s  ent_s  fact_s  ttft_s  tok/s  reason_ch  "
          "entities  facts  consensus  swap_peak_mb")
    for run in runs:
        rows = [r for r in results if r["target"] == run["target"]]
        calls = [r[k] for r in rows for k in ("entity", "fact") if "secs" in r[k]]
        ok = sum(bool(r["entity"].get("ok") and r["fact"].get("ok")) for r in rows)
        hit = total = 0
        for ep_rows in by_ep.values():
            counts: dict[str, int] = {}
            for r in ep_rows:
                for n in {x.lower() for x in r["entity_names"]}:
                    counts[n] = counts.get(n, 0) + 1
            consensus = {n for n, c in counts.items() if c >= 2}
            mine = next(({x.lower() for x in r["entity_names"]} for r in ep_rows
                         if r["target"] == run["target"]), set())
            hit += len(consensus & mine)
            total += len(consensus)
        print(f"{run['target']:<12} {ok:>2}/{len(rows):<2} {run['wall_secs']:>7} "
              f"{med([r['entity']['secs'] for r in rows if 'secs' in r['entity']]):>6} "
              f"{med([r['fact']['secs'] for r in rows if 'secs' in r['fact']]):>7} "
              f"{med([c['ttft_secs'] for c in calls if c.get('ttft_secs') is not None]):>7} "
              f"{med([c['tok_per_s'] for c in calls if c.get('tok_per_s')]):>6} "
              f"{med([c.get('reasoning_chars', 0) for c in calls]):>10} "
              f"{sum(len(r['entity_names']) for r in rows):>9} "
              f"{sum(r['fact_count'] for r in rows):>6} "
              f"{(hit / total if total else 0):>10.0%} "
              f"{run['swap_peak_mb']}")


# ---------------------------------------------------------------------------
# Smoke test
# ---------------------------------------------------------------------------

def smoke(target: dict, episode: dict, schemas: dict, args) -> bool:
    """Compatibility checks the engine depends on. Returns True if all pass."""
    url, model = target["url"], target["model"]
    checks: list[tuple[str, bool, str]] = []

    ent = chat(target, chat_body(model, (PROMPTS / "entity_extraction.txt").read_text(),
                              episode["content"], "entity_extraction", schemas["entity"],
                              True, args.reasoning_off,
                              thinking_budget=args.thinking_budget,
                              reasoning_on=args.reasoning_on), args.timeout)
    checks.append(("thinking on + schema: reasoning and valid JSON",
                   bool(ent.get("ok") and ent.get("reasoning_chars", 0) > 0),
                   f"finish={ent.get('finish')} reasoning_chars={ent.get('reasoning_chars')} "
                   f"secs={ent.get('secs')} {ent.get('error', '')}"))
    checks.append(("usage returned",
                   ent.get("prompt_tokens") is not None and ent.get("completion_tokens") is not None,
                   f"prompt={ent.get('prompt_tokens')} completion={ent.get('completion_tokens')}"))

    judge_prompt = (PROMPTS / "supersession.txt").read_text()
    for name, user, expected in JUDGE_CASES:
        r = chat(target, chat_body(model, judge_prompt, user, "supersession",
                                schemas["supersession"], False, args.reasoning_off), args.timeout)
        got = {(p.get("old"), p.get("new")) for p in (r.get("parsed") or {}).get("superseded", [])} \
            if isinstance(r.get("parsed"), dict) else None
        checks.append((f"thinking off: judge '{name}'",
                       bool(r.get("ok") and r.get("reasoning_chars", 0) == 0 and got == expected),
                       f"got={sorted(got) if got is not None else None} expected={sorted(expected)} "
                       f"reasoning_chars={r.get('reasoning_chars')} secs={r.get('secs')} "
                       f"{r.get('error', '')}"))

    cap = chat(target, chat_body(model, (PROMPTS / "entity_extraction.txt").read_text(),
                              episode["content"], "entity_extraction", schemas["entity"],
                              False, args.reasoning_off, max_tokens=64), args.timeout)
    checks.append(("cap reports finish_reason=length", cap.get("finish") == "length",
                   f"finish={cap.get('finish')} {cap.get('error', '')}"))

    print(f"\n== smoke: {target['label']} ({model} @ {url}), "
          f"reasoning_effort off value {args.reasoning_off!r}")
    for name, passed, detail in checks:
        print(f"  {'PASS' if passed else 'FAIL'}  {name:<48} {detail}")
    return all(p for _, p, _ in checks)


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------

def parse_target(spec: str) -> dict:
    parts = spec.split(",")
    if len(parts) not in (3, 4) or not all(parts):
        sys.exit(f"--target must be label,url,model[,KEY_ENV]; got {spec!r}")
    label, url, model = parts[:3]
    api_key = None
    if len(parts) == 4:
        api_key = os.environ.get(parts[3])
        if not api_key:
            sys.exit(f"--target {label}: environment variable {parts[3]} is not set")
    url = url.rstrip("/")
    return {"label": label, "url": url, "model": model, "api_key": api_key,
            "ollama": is_ollama(url)}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--target", action="append", default=[], metavar="LABEL,URL,MODEL[,KEY_ENV]",
                    help="a model on a server, optionally with the env var holding its API key; "
                         "repeatable")
    ap.add_argument("--models", nargs="+", default=[],
                    help="shorthand: one target per model on --ollama")
    ap.add_argument("--schemas", type=Path, required=True)
    ap.add_argument("--namespace", action="append", default=[], dest="namespaces",
                    help="sample from this namespace; repeatable (default: all)")
    ap.add_argument("--per-bucket", type=int, default=3)
    ap.add_argument("--seed", default="loom-bakeoff", help="sample seed")
    ap.add_argument("--episode", action="append", default=[], dest="episodes",
                    help="run exactly these episode ids instead of sampling; repeatable")
    ap.add_argument("--extra-episode", action="append", default=[],
                    help="episode id added to the sample; repeatable")
    ap.add_argument("--resident", nargs="*", default=["gemma4-e4b-qat-8k", "nomic-embed-text"],
                    help="Ollama models kept loaded during every target, as in production")
    ap.add_argument("--ollama", default="http://localhost:11434",
                    help="Ollama server for --models and residency management ('' to skip)")
    ap.add_argument("--no-think", dest="think", action="store_false",
                    help="thinking off on extraction calls (the engine runs them thinking on)")
    ap.add_argument("--thinking-budget", type=int,
                    help="thinking_budget sent with thinking on (oMLX; its default under a "
                         "grammar is 4096 tokens)")
    ap.add_argument("--reasoning-on",
                    help="reasoning_effort sent with thinking on (engine: not sent; Ollama's "
                         "Qwen3.8 defaults to medium, oMLX's to low)")
    ap.add_argument("--reasoning-off", default="none",
                    help="reasoning_effort value sent with thinking off (engine: none)")
    ap.add_argument("--concurrency", type=int, default=1,
                    help="episodes in flight at once per target")
    ap.add_argument("--timeout", type=float, default=0,
                    help="per-call timeout in seconds; 0 = none (EXTRACTION_TIMEOUT_SECS=0)")
    ap.add_argument("--smoke", action="store_true",
                    help="run the compatibility checks on each target instead of the bake-off")
    ap.add_argument("--out", type=Path, default=Path("bakeoff-results.jsonl"))
    args = ap.parse_args()
    args.timeout = args.timeout or None

    targets = [parse_target(t) for t in args.target]
    targets += [{"label": m, "url": args.ollama, "model": m, "ollama": True} for m in args.models]
    if not targets:
        sys.exit("give at least one --target or --models")
    schemas = json.loads(args.schemas.read_text())
    missing = {"entity", "fact"} | ({"supersession"} if args.smoke else set())
    if missing - schemas.keys():
        sys.exit(f"--schemas lacks {sorted(missing - schemas.keys())}; re-run "
                 "dump_extraction_schemas")

    if args.episodes:
        episodes = episode_rows(f"id IN ({sql_list(args.episodes)})")
    else:
        episodes = sample_episodes(args.namespaces, args.per_bucket, args.seed)
    if args.extra_episode:
        seen = {e["id"] for e in episodes}
        episodes += [e for e in episode_rows(f"id IN ({sql_list(args.extra_episode)})")
                     if e["id"] not in seen]
    if not episodes:
        sys.exit("no episodes matched")
    print(f"{len(episodes)} episodes, sizes {sorted(len(e['content']) for e in episodes)}",
          flush=True)

    if args.smoke:
        shortest = min(episodes, key=lambda e: len(e["content"]))
        ok = True
        for target in targets:
            if args.ollama and is_ollama(args.ollama):
                prepare_ollama(args.ollama, args.resident,
                               target["model"] if target["ollama"] else None)
            ok &= smoke(target, shortest, schemas, args)
        sys.exit(0 if ok else 1)
    bakeoff(targets, episodes, schemas, args)


if __name__ == "__main__":
    main()
