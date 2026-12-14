#!/usr/bin/env python3
"""scripts/dx/bench_pairs.py — refuse a `qbench check` verdict that compared unlike runs.

    qbench check … --json | bench_pairs.py

The server pairs runs by suite, scenario and host only, and judges whole-run
numbers; it never looks at how a run was made. This reads each judged pair's two
runs (`compare.scenarios[].base_run` / `head_run`) and compares the facts below.
A pair that differs in any of them is printed, naming both runs and the fact.

  transport   tag `transport` (absent = unset): the transport the run asked for
  fell_back   yes when the run fell back part-way: tag `fallback` set, or a
              number in summary `fb_at_s` (what the lab kits post); else no
  clear       tag `clear` (absent = unset): how the impairment was cleared

Exit: 0 every pair is like for like (or there are none), 6 at least one pair is
not, 1 the input is not a `qbench check --json` result.
"""

from __future__ import annotations

import json
import sys

EXIT_UNLIKE = 6


def facts(run: dict) -> dict:
    tags = run.get("tags") or {}
    fb = (run.get("summary") or {}).get("fb_at_s")
    fell = bool(tags.get("fallback")) or (isinstance(fb, (int, float)) and not isinstance(fb, bool))
    return {"transport": tags.get("transport") or "unset",
            "fell_back": "yes" if fell else "no",
            "clear": tags.get("clear") or "unset"}


def unlike(compare: dict) -> list[str]:
    out = []
    for s in compare.get("scenarios") or []:
        b, h = s.get("base_run") or {}, s.get("head_run") or {}
        fb, fh = facts(b), facts(h)
        diff = [f"{k} {fb[k]} (base) vs {fh[k]} (head)" for k in fb if fb[k] != fh[k]]
        if diff:
            where = f"{s.get('suite')}/{s.get('scenario')}" + (f" @{s['host']}" if s.get("host") else "")
            out.append(f"UNLIKE {where}: base run {b.get('id')} vs head run {h.get('id')}: " + "; ".join(diff))
    return out


def main() -> int:
    try:
        data = json.load(sys.stdin)
        compare = data.get("compare") or {}
        if not isinstance(compare, dict):
            raise ValueError("compare is not an object")
        lines = unlike(compare)
    except (ValueError, AttributeError, TypeError) as e:
        print(f"bench_pairs: cannot read the check's pairs ({e})", file=sys.stderr)
        return 1
    for line in lines:
        print(line)
    return EXIT_UNLIKE if lines else 0


if __name__ == "__main__":
    sys.exit(main())
