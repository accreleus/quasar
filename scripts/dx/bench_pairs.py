#!/usr/bin/env python3
"""scripts/dx/bench_pairs.py — print a `qbench check` and refuse it when it compared unlike runs.

    qbench check … --json > out.json; rc=$?; bench_pairs.py "$rc" < out.json

bench_check.sh reads the check ONCE, as JSON, so the verdict printed and the
pairs judged here are the same pairs. This prints the check the way qbench's
own human view does, then, on a qbench rc of 0 or 3, compares each judged
pair's two runs (`compare.scenarios[].base_run` / `head_run`). The server pairs
by suite, scenario and host only, so a pair differing in any fact below is
printed, naming both runs and the fact:

  transport   tag `transport` (absent = unset): the transport the run asked for
  fell_back   yes when the run fell back part-way: tag `fallback` set to anything
              but no/none/false/0 (bench_submit.py derives it from a
              transport.fallback event), or summary `fb_at_s` holding a number
              (what the lab kits post); else no
  clear       tag `clear` (absent = unset): how the impairment was cleared

A pair's runs may also differ in tag `metrics_manifest` (absent = older than
any). The metrics whose measurement changed between those two versions, per
transport, are listed in docs/session-trace/metric-changes.json. When the two
versions differ, a NOTE names them and every listed metric, whatever the rc: a
redefined metric that reads equal or better is no more a result than one that
reads worse. A regression in a listed metric means nothing: when every
regression in the check is one, the rc 3 becomes 6; when some other metric
regressed too, the 3 stands and each listed one is printed as a NOTE. Where the
pair's transport is not known (no tag, two different ones, or a run that fell
back), a metric listed for any transport counts, and the NOTE says so.

The server judges one run per side, so every verdict is printed as n=1.

Exit: the qbench rc when it is not 0 or 3; else 6 when a pair is unlike, 1 when
the JSON is not the shape a 0 or 3 always has (a non-empty `compare.scenarios`,
each with `base_run` and `head_run` objects carrying an `id` and `tags`, and a
`deltas` list), so a
renamed field is never read as "no pairs" or "nothing set"; else the qbench rc.
"""

from __future__ import annotations

import json
import os
import re
import sys

EXIT_UNLIKE = 6
NOT_A_FALLBACK = {"", "no", "none", "false", "0"}
CHANGES = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                       "..", "..", "docs", "session-trace", "metric-changes.json")


class Drift(Exception):
    pass


def where(s: dict) -> str:
    return f"{s.get('suite')}/{s.get('scenario')}" + (f" @{s['host']}" if s.get("host") else "")


def facts(run: dict) -> dict:
    tags = run["tags"] or {}
    summary = run.get("summary") or {}
    if not isinstance(tags, dict) or not isinstance(summary, dict):
        raise Drift(f"run {run['id']}: tags or summary is not an object")
    fb = summary.get("fb_at_s")
    try:
        fb_set = fb is not None and not isinstance(fb, bool) and float(fb) == float(fb)
    except (TypeError, ValueError):
        fb_set = False
    fell = str(tags.get("fallback") or "").strip().lower() not in NOT_A_FALLBACK or fb_set
    return {"transport": tags.get("transport") or "unset",
            "fell_back": "yes" if fell else "no",
            "clear": tags.get("clear") or "unset"}


def unlike(compare: dict) -> list[str]:
    scenarios = compare.get("scenarios")
    if not isinstance(scenarios, list) or not scenarios:
        raise Drift("compare.scenarios is missing or empty")
    out = []
    for s in scenarios:
        if not isinstance(s, dict):
            raise Drift("a scenario is not an object")
        runs = [s.get("base_run"), s.get("head_run")]
        if not all(isinstance(r, dict) and r.get("id") and "tags" in r for r in runs):
            raise Drift(f"{where(s)}: base_run / head_run with an id and tags is missing")
        fb, fh = facts(runs[0]), facts(runs[1])
        diff = [f"{k} {fb[k]} (base) vs {fh[k]} (head)" for k in fb if fb[k] != fh[k]]
        if diff:
            out.append(f"UNLIKE {where(s)}: base run {runs[0]['id']} vs head run {runs[1]['id']}: "
                       + "; ".join(diff))
    return out


def version(v: str) -> tuple:
    return tuple(int(n) for n in re.findall(r"\d+", v))  # "" sorts before every version


def manifest(run: dict) -> str:
    v = (run["tags"] or {}).get("metrics_manifest")
    if v is None:
        return ""
    if not isinstance(v, str):
        raise Drift(f"run {run['id']}: tag metrics_manifest is not a string")
    return v


def remeasured(compare: dict) -> tuple[list[str], list[str], bool]:
    """A note per pair whose manifest versions differ, a line per regressed metric
    the two runs measured differently, and whether any regression is left that
    the two runs measured the same way."""
    with open(CHANGES, encoding="utf-8") as f:
        changes = json.load(f)["versions"]
    notes, out, real = [], [], False
    for s in compare["scenarios"]:
        base, head, deltas = s["base_run"], s["head_run"], s.get("deltas")
        if not isinstance(deltas, list) or not all(isinstance(d, dict) for d in deltas):
            raise Drift(f"{where(s)}: deltas is not a list of objects")
        vb, vh = manifest(base), manifest(head)
        lo, hi = sorted((version(vb), version(vh)))
        between = [entry for v, entry in changes.items() if lo < version(v) <= hi]
        fb, fh = facts(base), facts(head)
        known = (fb["transport"] == fh["transport"] and fb["transport"] in ("webrtc", "webtransport")
                 and "yes" not in (fb["fell_back"], fh["fell_back"]))
        changed = {m for entry in between for transport, keys in entry.items()
                   if not known or transport == fb["transport"] for m in keys}
        if vb != vh:
            scope = fb["transport"] if known else "not known (every transport's list applies)"
            notes.append(f"NOTE {where(s)}: metrics_manifest {vb or 'unset'} (base) vs {vh or 'unset'} (head), "
                         f"transport {scope}; measured differently, so no result either way: "
                         + (", ".join(sorted(changed)) or "none listed"))
        regressed = [d.get("metric") for d in deltas if d.get("regressed")]
        for m in regressed:
            if m in changed:
                out.append(f"{where(s)}: base run {base['id']} vs head run {head['id']}: {m} is measured "
                           f"differently, metrics_manifest {vb or 'unset'} (base) vs {vh or 'unset'} (head)")
            else:
                real = True
        # A regressed verdict no delta accounts for is not ours to explain away.
        if not regressed and s.get("verdict") in ("regressed", "mixed"):
            real = True
    return notes, out, real


def human(d: dict) -> None:
    """qbench's own human view of a check (vendor/qbench cmd_check / print_commit_compare)."""
    if isinstance(d.get("error"), dict):
        print(f"error: {d['error'].get('message')}", file=sys.stderr)
        return
    c = d.get("compare")
    if not isinstance(c, dict):
        print(d.get("message") or "(no message)")
        return
    print(f"{d.get('repo')} {str(d.get('base'))[:12]} (base, via {d.get('base_source')}) -> "
          f"{str(d.get('head'))[:12]} (head)")
    print((c.get("verdict") or {}).get("text") or "(no verdict text)")
    for s in c.get("scenarios") or []:
        if isinstance(s, dict) and s.get("verdict") != "unchanged":
            print(f"  {str(s.get('verdict')):<10} {where(s)}: {s.get('text', '')}")
    for label, key in (("only at base", "only_base"), ("only at head", "only_head")):
        if c.get(key):
            print(f"  {label}: " + ", ".join(where(i) for i in c[key]))
    for x in c.get("excluded_invalid") or []:
        print(f"  excluded ({x.get('which')}): run {str(x.get('run_id'))[:8]} {where(x)} is {x.get('validity')}")
    print(f"result: {d.get('result')}  {d.get('url')}")


def main() -> int:
    rc = int(sys.argv[1]) if len(sys.argv) > 1 else 0
    raw = sys.stdin.read()
    try:
        data = json.loads(raw)
        if not isinstance(data, dict):
            raise ValueError("not an object")
    except ValueError:
        sys.stdout.write(raw)
        if rc in (0, 3):
            print("bench_pairs: the check is not JSON, so its pairs cannot be read", file=sys.stderr)
            return 1
        return rc
    human(data)
    if rc not in (0, 3):
        return rc
    try:
        if not isinstance(data.get("compare"), dict):
            raise Drift("compare is missing")
        lines = unlike(data["compare"])
        notes, other, real = remeasured(data["compare"])
    except Drift as e:
        print(f"bench_pairs: the check's JSON is not the shape a verdict has ({e}); qbench and "
              "this reader disagree, so no pair can be vouched for", file=sys.stderr)
        return 1
    refused = bool(other) and not real
    for line in notes:
        print(line)
    for line in other:
        print(("UNLIKE " if refused else "NOTE not comparable, ignore this one: ") + line)
    for line in lines:
        print(line)
    # shortcut: the server compares only the newest valid run per side, so this is
    # always one; count them here if /v1/commits/compare ever pools runs.
    print("n=1: each pair is one run at base against one at head; quote the verdict as n=1")
    return EXIT_UNLIKE if lines or refused else rc


if __name__ == "__main__":
    sys.exit(main())
