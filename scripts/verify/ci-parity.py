#!/usr/bin/env python3
"""ci-parity.py [repo root]: CI and `make ci` run the same jobs, commands and counts.

Fails when a job of ci.yml or agent-live.yml is neither mapped nor CI-ONLY in
scripts/verify/ci-jobs.txt, when the map names a job or gate that does not exist, when a
mapped job's one-line command is not in the local gates, or when CI runs a test command that
is not under ci-count.sh. It also pins the jobs develop's branch protection requires
(REQUIRED): their names, their conditions, and no path filter on ci.yml. It reads the workflows by indentation and refuses what it cannot read.
"""
import re
import sys
from pathlib import Path

# Required check -> its job's `if:`. GitHub matches a check by name and counts a skipped job as
# passed, so a new condition, or a second job with the name, would let anything through.
REQUIRED = {
    "lint (scripts/verify/lint.d)": None,
    "changed areas": None,
    "control-plane (build + vet + test)": "always()",
    "web (typecheck + build + vitest)": "always()",
    "node-agent (fmt + clippy + test)": "needs.changes.outputs.rust == 'true'",
}

root = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).resolve().parents[2])
verify = root / "scripts/verify"
bad = []
jobs = {}  # "ci.yml:rust" -> [run text, ...]
attrs = {}  # "ci.yml:rust" -> {"name": ..., "if": ..., "continue-on-error": True}
for wf in ("ci.yml", "agent-live.yml"):
    lines = (root / ".github/workflows" / wf).read_text().split("\n")
    starts = [i for i, l in enumerate(lines) if re.match(r"jobs:\s*(#.*)?$", l)]
    if len(starts) != 1:
        sys.exit(f"ci-parity: {wf}: expected one `jobs:` line, found {len(starts)}")
    job = None
    i = starts[0] + 1
    while i < len(lines):
        line = lines[i]
        i += 1
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip())
        if indent == 0:
            break
        if indent <= 2:
            m = re.match(r"  ([A-Za-z_][\w-]*):\s*(#.*)?$", line)
            if not m:
                sys.exit(f"ci-parity: {wf}:{i}: cannot read this job line: {line.strip()}")
            job = f"{wf}:{m.group(1)}"
            jobs[job], attrs[job] = [], {}
            continue
        if job is None:
            sys.exit(f"ci-parity: {wf}:{i}: a line before the first job: {line.strip()}")
        m = re.match(r"""    ["']?(name|if)["']?\s*:\s*(.*)$""", line)
        if m:
            if m.group(1) in attrs[job]:
                sys.exit(f"ci-parity: {wf}:{i}: a second `{m.group(1)}:` in this job")
            attrs[job][m.group(1)] = re.sub(r"\s+#.*$", "", m.group(2)).strip()
        if re.search(r"""\bcontinue-on-error["']?\s*:""", line):
            attrs[job]["continue-on-error"] = True
        m = re.match(r"\s*(?:- )?run:\s*(.*)$", line)
        if not m:
            continue
        text = m.group(1)
        if text[:1] in ("|", ">"):
            block = []
            while i < len(lines) and (not lines[i].strip() or len(lines[i]) - len(lines[i].lstrip()) > indent):
                block.append(lines[i].strip())
                i += 1
            text = "\n".join(l for l in block if not l.startswith("#"))
            jobs[job].append((text, False))
        else:
            jobs[job].append((text, True))
    if not any(j.startswith(wf + ":") for j in jobs):
        sys.exit(f"ci-parity: {wf}: found no jobs")

every = "".join(f.read_text() + "\n" for f in sorted((root / ".github/workflows").glob("*.y*ml")))
for name, cond in REQUIRED.items():
    found = [a for job, a in attrs.items() if job.startswith("ci.yml:") and a.get("name") == name]
    if not found:
        bad.append(f"ci.yml has no job named `{name}`, which develop requires")
        continue
    if len(re.findall(rf"""^\s+name:\s*["']?{re.escape(name)}["']?\s*(?:#.*)?$""", every, re.M)) != 1:
        bad.append(f"more than one job or step is named `{name}`, which develop requires")
    if found[0].get("if") != cond:
        want = f"`if: {cond}`" if cond else "no `if:`"
        bad.append(f"required job `{name}` must have {want}, not `{found[0].get('if')}`")
    if "continue-on-error" in found[0]:
        bad.append(f"required job `{name}` must not continue on error")
for line in re.split(r"^jobs:", (root / ".github/workflows/ci.yml").read_text(), flags=re.M)[0].split("\n"):
    if not line.lstrip().startswith("#") and re.search(r"""\bpaths(-ignore)?["']?\s*:""", line):
        bad.append(f"ci.yml has a path filter, so a required check would never report: {line.strip()}")

gate_script = (verify / "ci-gate.sh").read_text()
local = gate_script + (verify / "ci-agent-live.sh").read_text() + (root / "Makefile").read_text()
floors = {l.split()[0] for l in (verify / "ci-floors.txt").read_text().split("\n") if l.strip() and l[0] != "#"}
mapped, only, reasons = set(), set(), {}
for line in (verify / "ci-jobs.txt").read_text().split("\n"):
    w = line.split()
    if not w or w[0].startswith("#"):
        continue
    if w[0] == "gate" and len(w) >= 5:
        mapped.update(w[4:])
        if not re.search(rf"^\s*(?:[\w-]+\|)*{re.escape(w[1])}(?:\|[\w-]+)*\)", gate_script, re.M):
            bad.append(f"gate {w[1]} is not in ci-gate.sh")
        bad += [f"gate {w[1]}: suite {s} has no row in ci-floors.txt" for s in w[3].split(",") if s != "-" and s not in floors]
    elif w[0] == "ci-only" and len(w) >= 5:
        only.add(w[1])
        reasons[w[1].split("/")[0]] = reasons.get(w[1].split("/")[0], "") + line
    else:
        bad.append(f"ci-jobs.txt: not a gate or a ci-only line with a reason: {line.strip()}")

whole = {j for j in only if "/" not in j}
for job in sorted(set(jobs) - mapped - whole):
    bad.append(f"{job} is in the workflow but not in ci-jobs.txt: map it to a gate or list it as ci-only")
for job in sorted((mapped | whole | {j.split("/")[0] for j in only}) - set(jobs)):
    bad.append(f"ci-jobs.txt names {job}, which is not in the workflow")
bad += [f"{job} is both a gate and wholly ci-only" for job in sorted(mapped & whole)]

TEST = re.compile(r"\b(cargo test|go test|go-test-parallel\.sh|vitest run|npm (run )?test|node --test|nextest)\b")
counted = set()
for job, runs in jobs.items():
    for text, one_line in runs:
        m = re.search(r"ci-count\.sh\"? +\"?(\S+?)\"? ", text.replace("\n", " ") + " ")
        if m:
            counted.add(m.group(1))
        # ci-agent-live.sh does its own counting; --no-run builds a binary and runs nothing.
        if TEST.search(text) and not m and "--no-run" not in text:
            bad.append(f"{job} runs tests without ci-count.sh: {text.split(chr(10))[0]}")
        if one_line and job in mapped and "$" not in text:
            cmd = re.sub(r"^bash \S*ci-count\.sh \S+ ", "", text)
            if cmd not in local and f"`{cmd}`" not in reasons.get(job, ""):
                bad.append(f"{job} runs `{cmd}`, which no local gate runs")
workflows = "".join((root / ".github/workflows" / w).read_text() for w in ("ci.yml", "agent-live.yml"))
LIVE = {"agent-live": "live", "webtransport": "webtransport"}  # suite -> ci-agent-live.sh command
live = (verify / "ci-agent-live.sh").read_text()
for suite in sorted(floors):
    if suite in counted or re.search(rf"^\s*(- )?suite: {re.escape(suite)}$", workflows, re.M):
        continue
    if f"ci-count.sh {suite} " in live and f"ci-agent-live.sh {LIVE.get(suite)} " in workflows:
        continue
    bad.append(f"CI does not count suite {suite} (ci-floors.txt)")

if bad:
    sys.exit("\n".join("ci-parity: " + b for b in bad))
print(f"ci-parity: {len(jobs)} jobs, {len(mapped)} mapped, {len(whole)} ci-only, {len(floors)} suites counted")
