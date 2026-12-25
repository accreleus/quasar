#!/usr/bin/env python3
"""ci-parity.py [repo root]: no CI job is forgotten by `make ci`, and the required jobs stay.

Checks four things, for ci.yml and agent-live.yml as they are in this checkout:
  - every job is on a gate or a ci-only line of ci-jobs.txt, and every job named there exists;
  - each check develop requires is the name of exactly one job;
  - ci.yml has no path filter (a required check would never report);
  - the two jobs that gather others still run `if: always()`.

It does NOT defend against a change to the gate itself. A pull request that edits a workflow
step, a gate script, a floor, this file or its tests is judged by its own edit, so nothing here
can stop it. Reviewing such a change is the reviewer's job, from the base branch.
"""
import re
import sys
from pathlib import Path

REQUIRED = [
    "lint (scripts/verify/lint.d)",
    "changed areas",
    "control-plane (build + vet + test)",
    "web (typecheck + build + vitest)",
    "node-agent (fmt + clippy + test)",
]
GATHER = ("ci.yml:go", "ci.yml:web")

root = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).resolve().parents[2])
bad, jobs = [], {}
for wf in ("ci.yml", "agent-live.yml"):
    head, _, body = (root / ".github/workflows" / wf).read_text().partition("\njobs:\n")
    for line in body.split("\n"):
        if re.match(r"  [\w-]+:$", line):
            job = f"{wf}:{line.strip(' :')}"
            jobs[job] = []
        elif re.match(r" {0,3}[^\s#]", line):
            bad.append(f"{wf}: cannot read this line as a job: {line.strip()}")
        elif line.startswith("    ") and jobs:
            jobs[job].append(line)
    if wf == "ci.yml" and re.search(r"^\s+paths", head, re.M):
        bad.append("ci.yml has a path filter, so a required check would never report")

named = {}
for line in (root / "scripts/verify/ci-jobs.txt").read_text().split("\n"):
    w = line.split()
    if w and w[0] == "gate" and len(w) >= 5:
        named.update(dict.fromkeys(w[4:]))
    elif w and w[0] == "ci-only" and len(w) >= 5:
        named[w[1].split("/")[0]] = None
    elif w and not w[0].startswith("#"):
        bad.append(f"ci-jobs.txt: not a gate, or a ci-only line with a reason: {line}")
bad += [f"{j} is in the workflow but not in ci-jobs.txt" for j in jobs if j not in named]
bad += [f"ci-jobs.txt names {j}, which is not in the workflow" for j in named if j not in jobs]

names = [l[10:] for lines in jobs.values() for l in lines if l.startswith("    name: ")]
bad += [f"{names.count(n)} jobs are named `{n}`, which develop requires" for n in REQUIRED if names.count(n) != 1]
bad += [f"{j} must run `if: always()`" for j in GATHER if "    if: always()" not in jobs.get(j, [])]

if bad or not jobs:
    sys.exit("\n".join("ci-parity: " + b for b in bad or ["found no jobs"]))
print(f"ci-parity: {len(jobs)} jobs accounted for, {len(REQUIRED)} required checks present")
