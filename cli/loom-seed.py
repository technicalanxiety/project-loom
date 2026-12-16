#!/usr/bin/env python3
"""loom-seed — CLI tool for Mode 1 user-authored seed ingestion.

Reads markdown documents the user has authored describing their domain,
patterns, people, projects, or decisions, and POSTs each document to Loom's
``/api/learn`` endpoint with ``ingestion_mode=user_authored_seed``.

This is Mode 1 per ``docs/adr/004-ingestion-modes.md``. The user is the
author. An LLM may assist with *drafting* through interview-style prompting
— the user reviews and approves the content before running this tool — but
the content posted must be the user's own prose, not an LLM summary or
reconstruction. See ``docs/adr/005-verbatim-content-invariant.md`` for the
load-bearing discipline.

## Usage

```bash
export LOOM_URL="https://loom.yourdomain.com"
export LOOM_TOKEN="your-bearer-token"

# Seed a single file into a namespace
loom-seed.py --namespace my-project path/to/domain-overview.md

# Seed every .md in a directory
loom-seed.py --namespace my-project path/to/seeds/

# List what would be sent, send nothing
loom-seed.py --namespace my-project --dry-run path/to/seeds/
```

A document whose YAML frontmatter has a ``date:`` (``YYYY-MM-DD`` or a full
ISO 8601 timestamp) is sent with that date as ``occurred_at``, so recency
ranking reflects when it was written rather than when it was seeded.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import ssl
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Iterable

import urllib.request
import urllib.error


def _ssl_context() -> ssl.SSLContext | None:
    """Honor LOOM_TLS_INSECURE=1 for localhost / self-signed-cert
    development. Same pattern as `bootstrap/loom_http.py`; duplicated
    inline here to keep the CLI a single standalone file with no
    sibling imports.
    """
    if os.environ.get("LOOM_TLS_INSECURE", "").lower() in ("1", "true", "yes"):
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        return ctx
    return None


SOURCE = "seed"

FRONTMATTER_DATE = re.compile(r"\A---\r?\n(?:.*?\r?\n)??date:[ \t]*(.+?)[ \t]*\r?\n(?:.*?\r?\n)??---", re.S)


def frontmatter_date(content: str, path: Path) -> str | None:
    """Return the frontmatter ``date:`` as an RFC 3339 UTC timestamp, or None.

    A date that is present but unparseable is an error: silently falling
    back to "now" would misdate the document in recency ranking.
    """
    m = FRONTMATTER_DATE.match(content)
    if not m:
        return None
    raw = m.group(1).strip().strip("'\"")
    try:
        dt = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    except ValueError:
        raise SystemExit(f"error: {path}: frontmatter date {raw!r} is not ISO 8601")
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc).isoformat().replace("+00:00", "Z")


def iter_markdown(paths: Iterable[Path]) -> Iterable[Path]:
    """Yield every *.md file under the given paths.

    Accepts a mix of files and directories; directories are walked
    recursively. Non-markdown files are silently skipped so the tool is
    friendly to `seeds/` dirs that also contain supporting assets.
    """
    for p in paths:
        if p.is_file() and p.suffix.lower() == ".md":
            yield p
        elif p.is_dir():
            yield from sorted(p.rglob("*.md"))


def post_seed(
    base_url: str,
    token: str,
    namespace: str,
    content: str,
    source_event_id: str,
    occurred_at: str | None,
) -> None:
    """POST one markdown document as a user_authored_seed episode.

    Parser metadata is explicitly omitted — those fields are reserved for
    Mode 2 (vendor_import). The server rejects this combination if we get
    it wrong, which is the correct failure mode.
    """
    payload = {
        "content": content,
        "source": SOURCE,
        "namespace": namespace,
        "ingestion_mode": "user_authored_seed",
        "source_event_id": source_event_id,
    }
    if occurred_at:
        payload["occurred_at"] = occurred_at
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}/api/learn",
        data=data,
        method="POST",
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=30, context=_ssl_context()) as resp:
            body = resp.read().decode("utf-8")
            print(f"ok {source_event_id} -> {body}")
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        raise SystemExit(
            f"api/learn rejected {source_event_id} "
            f"(status={exc.code}): {body}"
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--namespace",
        required=True,
        help="Loom namespace to ingest these seed documents into.",
    )
    parser.add_argument(
        "paths",
        nargs="+",
        type=Path,
        help="One or more .md files or directories containing .md files.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="List each document with its occurred_at and size; send nothing.",
    )
    args = parser.parse_args(argv)

    loom_url = os.environ.get("LOOM_URL")
    loom_token = os.environ.get("LOOM_TOKEN")
    if not args.dry_run and (not loom_url or not loom_token):
        print("error: set LOOM_URL and LOOM_TOKEN in the environment", file=sys.stderr)
        return 2

    found = list(iter_markdown(args.paths))
    if not found:
        print("error: no .md files found under the given paths", file=sys.stderr)
        return 2

    for md in found:
        content = md.read_text(encoding="utf-8")
        if not content.strip():
            print(f"skip empty {md}", file=sys.stderr)
            continue
        source_event_id = f"seed:{md.resolve()}"
        occurred_at = frontmatter_date(content, md)
        if args.dry_run:
            print(f"would send {md} occurred_at={occurred_at or 'now'} chars={len(content)}")
            continue
        post_seed(
            base_url=loom_url,
            token=loom_token,
            namespace=args.namespace,
            content=content,
            source_event_id=source_event_id,
            occurred_at=occurred_at,
        )

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
