#!/usr/bin/env python3
"""Measure whether loom_think packages carry the answer to known questions.

Each question in the JSONL file names a namespace, a query, one or more
answer patterns (case-insensitive regexes over the verbatim episode text),
and the episode that holds the answer. The script asks every query through
`POST /mcp/loom_think` and counts a hit when any answer pattern appears in
the returned context package. It also records whether the answer episode's
id appears anywhere in the package, which separates "the right episode was
cited" from "the answer text arrived".

The question file holds namespace content, so keep it outside the repo.

Usage:
    LOOM_URL=http://localhost:8080 LOOM_TOKEN=... \\
        cli/recall-eval.py questions.jsonl --out results.json

Question line:
    {"id": "q01", "namespace": "technical-anxiety",
     "query": "What PGID should the Sonarr container use?",
     "answers": ["PGID=100"], "episode": "<episode uuid>"}
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

REQUEST_TIMEOUT_SECS = 120


def think(url: str, token: str, namespace: str, query: str) -> dict:
    body = json.dumps({"query": query, "namespace": namespace}).encode()
    req = urllib.request.Request(
        f"{url.rstrip('/')}/mcp/loom_think",
        data=body,
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=REQUEST_TIMEOUT_SECS) as resp:
        return json.load(resp)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("questions", type=Path)
    parser.add_argument("--out", type=Path, help="write per-question results as JSON")
    args = parser.parse_args()

    url = os.environ.get("LOOM_URL")
    token = os.environ.get("LOOM_TOKEN")
    if not url or not token:
        print("error: set LOOM_URL and LOOM_TOKEN in the environment", file=sys.stderr)
        return 2

    questions = [json.loads(line) for line in args.questions.read_text().splitlines() if line.strip()]
    results = []
    for q in questions:
        started = time.monotonic()
        try:
            resp = think(url, token, q["namespace"], q["query"])
        except urllib.error.HTTPError as err:
            print(f"{q['id']}: HTTP {err.code} {err.read().decode(errors='replace')[:200]}", file=sys.stderr)
            return 1
        except urllib.error.URLError as err:
            print(f"{q['id']}: cannot reach {url}: {err.reason}", file=sys.stderr)
            return 1
        package = resp["context_package"]
        answer_hit = any(re.search(p, package, re.IGNORECASE) for p in q["answers"])
        episode_hit = q["episode"] in package
        results.append({
            "id": q["id"],
            "query": q["query"],
            "answer_hit": answer_hit,
            "episode_hit": episode_hit,
            "package_chars": len(package),
            "token_count": resp["token_count"],
            "compilation_id": resp["compilation_id"],
            "latency_s": round(time.monotonic() - started, 2),
        })
        mark = "HIT " if answer_hit else "miss"
        print(f"{mark} {q['id']} ep={'y' if episode_hit else 'n'} {len(package):>6} chars  {q['query']}")

    n = len(results)
    answers = sum(r["answer_hit"] for r in results)
    episodes = sum(r["episode_hit"] for r in results)
    avg_chars = sum(r["package_chars"] for r in results) // max(n, 1)
    print(f"\nanswer in package: {answers}/{n}   answer episode cited: {episodes}/{n}   avg package: {avg_chars} chars")
    if args.out:
        args.out.write_text(json.dumps(results, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
