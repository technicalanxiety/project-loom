#!/usr/bin/env python3
"""Compare extraction models on real Loom episodes.

Runs the engine's two extraction calls (entities, then facts) against each
candidate model through Ollama's OpenAI-compatible endpoint, using the same
system prompts, sanitized JSON schemas, temperature, output cap and 300 s
timeout the engine uses. Records latency, token counts, how generation
ended, schema validity and entity/fact counts, plus an `/api/ps` snapshot
taken while the candidate is co-resident with the classifier and embedder,
so a model that only fits by spilling onto the CPU shows up.

Stop the engine first (`docker compose stop loom-engine`): Ollama serves one
request at a time, so a running worker queues ahead of the bake-off and
inflates every latency.

Usage:
    cli/extraction-bakeoff.py --schemas schemas.json \\
        --models gemma4:26b gemma4:12b qwen2.5:14b --per-bucket 3

`--schemas` is the sanitized entity/fact schema pair the engine sends;
dump it with the ignored `dump_extraction_schemas` test (see
ollama/README.md). Keeping it as an input means the bake-off cannot drift
from a hand-copied schema.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
PROMPTS = REPO / "loom-engine" / "prompts"

# Mirrors loom-engine/src/llm/client.rs.
REQUEST_TIMEOUT_SECS = 300
MAX_OUTPUT_TOKENS = 4096
TEMPERATURE = 0.1

# Content-length buckets (chars). Failures so far track size, so the sample
# is stratified rather than random.
BUCKETS = [(0, 5_000), (5_000, 15_000), (15_000, 30_000), (30_000, 10**9)]


def psql(sql: str) -> str:
    """Run a query inside the postgres container and return raw output."""
    result = subprocess.run(
        ["docker", "compose", "exec", "-T", "postgres",
         "psql", "-U", "loom", "-d", "loom", "-At", "-c", sql],
        cwd=REPO, capture_output=True, text=True, check=False,
    )
    if result.returncode != 0:
        sys.exit(f"psql failed: {result.stderr.strip()}")
    return result.stdout


def sample_episodes(namespace: str, per_bucket: int) -> list[dict]:
    """Deterministic stratified sample: same episodes on every run."""
    episodes = []
    for low, high in BUCKETS:
        rows = psql(
            "SELECT json_build_object('id', id, 'content', content) "
            "FROM loom_episodes "
            f"WHERE namespace = '{namespace}' AND deleted_at IS NULL "
            f"AND length(content) >= {low} AND length(content) < {high} "
            f"ORDER BY md5(id::text) LIMIT {per_bucket};"
        )
        episodes += [json.loads(line) for line in rows.splitlines() if line]
    return episodes


def predicate_block(namespace: str) -> str:
    """Rebuild the engine's predicate block (format_predicate_block)."""
    packs_raw = psql(
        "SELECT coalesce(array_to_json(predicate_packs), '[]') "
        f"FROM loom_namespace_config WHERE namespace = '{namespace}';"
    ).strip()
    packs = json.loads(packs_raw) if packs_raw else []
    if "core" not in packs:
        packs.insert(0, "core")
    pack_list = ",".join(f"'{p}'" for p in packs)
    rows = psql(
        "SELECT json_build_object('pack', pack, 'category', category, "
        "'predicate', predicate, 'description', description, 'inverse', inverse) "
        f"FROM loom_predicates WHERE pack IN ({pack_list}) "
        "ORDER BY pack, category, predicate;"
    )
    preds = [json.loads(line) for line in rows.splitlines() if line]
    if not preds:
        return "(no canonical predicates available)"

    grouped: dict[str, list[dict]] = {}
    for p in preds:
        grouped.setdefault(p["pack"], []).append(p)

    out = ""
    for pack, entries in grouped.items():
        cats = sorted({e["category"] for e in entries})
        out += f"### {pack} ({', '.join(cats)})\n"
        for e in entries:
            line = f"- {e['predicate']} ({e['category']})"
            if e.get("description"):
                line += f": {e['description']}"
            if e.get("inverse"):
                line += f" [inverse: {e['inverse']}]"
            out += line + "\n"
        out += "\n"
    return out.rstrip()


def chat(ollama: str, model: str, system: str, user: str,
         schema_name: str, schema: dict, no_think: bool) -> dict:
    """One schema-constrained chat call; never raises, returns a record."""
    body = {
        "model": model,
        "temperature": TEMPERATURE,
        "max_tokens": MAX_OUTPUT_TOKENS,
        # Thinking models (gemma4, Qwen3.x) otherwise spend the whole output
        # budget on reasoning and emit no JSON.
        **({"reasoning_effort": "none"} if no_think else {}),
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "response_format": {
            "type": "json_schema",
            "json_schema": {"name": schema_name, "schema": schema, "strict": True},
        },
    }
    req = urllib.request.Request(
        f"{ollama}/v1/chat/completions",
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
    )
    start = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=REQUEST_TIMEOUT_SECS) as resp:
            data = json.load(resp)
    except OSError as exc:  # URLError, and socket.timeout on Python < 3.10
        return {"ok": False, "error": f"{type(exc).__name__}: {exc}",
                "secs": round(time.monotonic() - start, 1)}

    choice = data["choices"][0]
    message = choice["message"]
    content = message.get("content") or ""
    reasoning = message.get("reasoning") or message.get("reasoning_content") or ""
    record = {
        "reasoning_chars": len(reasoning),
        "content_head": content[:300],
        "content_tail": content[-300:],
        "secs": round(time.monotonic() - start, 1),
        "finish": choice.get("finish_reason"),
        "prompt_tokens": data.get("usage", {}).get("prompt_tokens"),
        "completion_tokens": data.get("usage", {}).get("completion_tokens"),
    }
    try:
        record["parsed"] = json.loads(content)
        record["ok"] = record["finish"] == "stop"
    except json.JSONDecodeError:
        record["ok"] = False
        record["error"] = "invalid JSON"
    return record


def load_model(ollama: str, model: str) -> None:
    """Load a model and keep it resident for the run."""
    body = json.dumps({"model": model, "keep_alive": "60m"}).encode()
    endpoint = "/api/embed" if "embed" in model else "/api/generate"
    if "embed" in model:
        body = json.dumps({"model": model, "input": "warm", "keep_alive": "60m"}).encode()
    urllib.request.urlopen(urllib.request.Request(
        f"{ollama}{endpoint}", data=body,
        headers={"Content-Type": "application/json"}), timeout=REQUEST_TIMEOUT_SECS).read()


def unload_model(ollama: str, model: str) -> None:
    body = json.dumps({"model": model, "keep_alive": 0}).encode()
    urllib.request.urlopen(urllib.request.Request(
        f"{ollama}/api/generate", data=body,
        headers={"Content-Type": "application/json"}), timeout=60).read()


def residency(ollama: str) -> list[dict]:
    with urllib.request.urlopen(f"{ollama}/api/ps", timeout=10) as resp:
        models = json.load(resp)["models"]
    return [{"name": m["name"],
             "gib": round(m["size"] / 2**30, 1),
             "gpu_pct": round(100 * m["size_vram"] / m["size"]) if m["size"] else 0}
            for m in models]


def names(parsed: dict | None, key: str, field: str) -> set[str]:
    if not isinstance(parsed, dict) or not isinstance(parsed.get(key), list):
        return set()
    return {str(x.get(field, "")).strip().lower() for x in parsed[key]
            if isinstance(x, dict) and x.get(field)}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--models", nargs="+", required=True)
    ap.add_argument("--schemas", type=Path, required=True)
    ap.add_argument("--namespace", default="weaving-memory-test")
    ap.add_argument("--per-bucket", type=int, default=3)
    ap.add_argument("--resident", nargs="*", default=["gemma4-e4b-qat-8k", "nomic-embed-text"],
                    help="models kept loaded alongside each candidate, as in production")
    ap.add_argument("--ollama", default="http://localhost:11434")
    ap.add_argument("--out", type=Path, default=Path("bakeoff-results.jsonl"))
    ap.add_argument("--think", action="store_true",
                    help="let thinking models reason (the engine always sends "
                         "reasoning_effort=none, so results then differ from production)")
    args = ap.parse_args()

    schemas = json.loads(args.schemas.read_text())
    entity_prompt = (PROMPTS / "entity_extraction.txt").read_text()
    fact_template = (PROMPTS / "fact_extraction.txt").read_text()
    preds = predicate_block(args.namespace)
    episodes = sample_episodes(args.namespace, args.per_bucket)
    print(f"{len(episodes)} episodes, sizes "
          f"{sorted(len(e['content']) for e in episodes)}", flush=True)

    results = []
    with args.out.open("w") as out:
        for model in args.models:
            for other in residency(args.ollama):
                if other["name"] not in args.resident and other["name"] != model:
                    unload_model(args.ollama, other["name"])
            for m in [*args.resident, model]:
                load_model(args.ollama, m)
            fit = residency(args.ollama)
            print(f"\n== {model}  resident: {fit}", flush=True)

            for ep in episodes:
                ent = chat(args.ollama, model, entity_prompt, ep["content"],
                           "entity_extraction", schemas["entity"], not args.think)
                ent_names = names(ent.get("parsed"), "entities", "name")
                fact_prompt = (fact_template
                               .replace("{{PREDICATE_BLOCK}}", preds)
                               .replace("{{ENTITY_NAMES}}",
                                        "\n".join(f"- {n}" for n in sorted(ent_names)) or "(none)"))
                fact = (chat(args.ollama, model, fact_prompt, ep["content"],
                             "fact_extraction", schemas["fact"], not args.think)
                        if ent.get("ok") else {"ok": False, "error": "skipped"})
                row = {
                    "model": model, "episode": ep["id"], "chars": len(ep["content"]),
                    "fit": fit,
                    "entity": {k: v for k, v in ent.items() if k != "parsed"},
                    "fact": {k: v for k, v in fact.items() if k != "parsed"},
                    "entity_names": sorted(ent_names),
                    "fact_count": len(fact.get("parsed", {}).get("facts", []))
                    if isinstance(fact.get("parsed"), dict) else 0,
                }
                results.append(row)
                out.write(json.dumps(row) + "\n")
                out.flush()
                print(f"  {row['chars']:>6} chars  entity {ent.get('secs'):>6}s "
                      f"{ent.get('finish') or ent.get('error')}/{len(ent_names)}  "
                      f"fact {fact.get('secs', '-')}s "
                      f"{fact.get('finish') or fact.get('error')}/{row['fact_count']}",
                      flush=True)

    summarize(results, args.models)


def summarize(results: list[dict], models: list[str]) -> None:
    """Per-model totals plus recall against the cross-model consensus.

    There is no gold set, so "consensus" is every entity name at least two
    models found in the same episode. It is a proxy for recall, not
    precision: a model that finds real entities nobody else does is not
    penalized, and one that hallucinates is not caught.
    """
    by_ep: dict[str, list[dict]] = {}
    for r in results:
        by_ep.setdefault(r["episode"], []).append(r)

    print("\nmodel               ok  ent_s(med)  fact_s(med)  entities  facts  consensus_recall  gpu")
    for model in models:
        rows = [r for r in results if r["model"] == model]
        ok = sum(r["entity"].get("ok") and r["fact"].get("ok") for r in rows)
        ent_s = sorted(r["entity"].get("secs", 0) for r in rows)
        fact_s = sorted(r["fact"].get("secs", 0) for r in rows if "secs" in r["fact"])
        hit = total = 0
        for ep_rows in by_ep.values():
            counts: dict[str, int] = {}
            for r in ep_rows:
                for n in r["entity_names"]:
                    counts[n] = counts.get(n, 0) + 1
            consensus = {n for n, c in counts.items() if c >= 2}
            mine = next((set(r["entity_names"]) for r in ep_rows if r["model"] == model), set())
            hit += len(consensus & mine)
            total += len(consensus)
        gpu = next((f["gpu_pct"] for f in rows[0]["fit"] if f["name"] == model), "?") if rows else "?"
        med = lambda xs: xs[len(xs) // 2] if xs else "-"  # noqa: E731
        print(f"{model:<18} {ok:>2}/{len(rows):<2} {med(ent_s):>9}  {med(fact_s):>10}  "
              f"{sum(len(r['entity_names']) for r in rows):>8}  "
              f"{sum(r['fact_count'] for r in rows):>5}  "
              f"{(hit / total if total else 0):>15.0%}  {gpu}%")


if __name__ == "__main__":
    main()
