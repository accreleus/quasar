#!/usr/bin/env python3
"""ci-parity.py [repo root]: CI and `make ci` run the same jobs, commands and counts.

Fails when a job of ci.yml or agent-live.yml is neither mapped nor CI-ONLY in
scripts/verify/ci-jobs.txt, when the map names a job or gate that does not exist, when a
mapped job's plain one-line command is not exactly one of the local gates', when any other step
or matrix differs from its pin, or when a test command is not under ci-count.sh. It also pins the jobs develop's branch protection requires
(REQUIRED): their names, their conditions, and no path filter on ci.yml. It reads the workflows by indentation and refuses what it cannot read.
"""
import hashlib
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
jobs = {}  # "ci.yml:rust" -> {"attrs": {key: value}, "steps": [step, ...], "strategy": text}
KEY = re.compile(r"([a-z][a-z-]*):(?: +(.*))?$")


def value(text):
    return re.sub(r"\s+#.*$", "", text or "").strip()


def read(wf):
    """The jobs of one workflow, by indentation. Anything it does not recognise ends the check."""
    def die(n, why):
        sys.exit(f"ci-parity: {wf}:{n}: {why}")

    lines = (root / ".github/workflows" / wf).read_text().split("\n")
    starts = [i for i, l in enumerate(lines) if re.match(r"jobs:\s*(#.*)?$", l)]
    if len(starts) != 1:
        sys.exit(f"ci-parity: {wf}: expected one `jobs:` line, found {len(starts)}")
    job = section = step = None
    for n, line in enumerate(lines[starts[0] + 1:], starts[0] + 2):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip())
        if indent == 0:
            break
        if indent <= 2:
            m = re.match(r"  ([A-Za-z_][\w-]*):\s*(#.*)?$", line)
            if not m:
                die(n, f"cannot read this job line: {line.strip()}")
            job = jobs[f"{wf}:{m.group(1)}"] = {"attrs": {}, "steps": [], "strategy": ""}
            section = step = None
        elif job is None:
            die(n, f"a line before the first job: {line.strip()}")
        elif indent <= 4:
            m = KEY.match(line.strip()) if indent == 4 else None
            if not m or m.group(1) in job["attrs"]:
                die(n, f"cannot read this job key: {line.strip()}")
            section = m.group(1)
            job["attrs"][section] = value(m.group(2))
            if section == "strategy":
                job["strategy"] = line
        elif section == "steps":
            if indent <= 6:
                m = KEY.match(line[8:]) if line.startswith("      - ") else None
                if not m:
                    die(n, f"cannot read this step: {line.strip()}")
                step = {"keys": {}, "text": [], "run": [], "at": m.group(1)}
                job["steps"].append(step)
            elif step is None or indent == 7:
                die(n, f"cannot read this step line: {line.strip()}")
            else:
                m = KEY.match(line.strip()) if indent == 8 else None
                if indent == 8 and (not m or m.group(1) in step["keys"]):
                    die(n, f"cannot read this step key: {line.strip()}")
            step["text"].append(line.rstrip())
            if m:
                step["at"] = m.group(1)
                step["keys"][m.group(1)] = m.group(2) or ""
            elif step["at"] == "run":
                step["run"].append(line.strip())
        elif section == "strategy":
            job["strategy"] += "\n" + line.rstrip()
    if not any(j.startswith(wf + ":") for j in jobs):
        sys.exit(f"ci-parity: {wf}: found no jobs")
    for n, line in enumerate(lines, 1):
        if re.search(r"""^\s*(- )?["']?(continue-on-error|shell)["']?\s*:""", line):
            bad.append(f"{wf}:{n}: no job or step may set {line.strip()}")


def logical(text):
    return re.sub(r"\\\n\s*", "", text).split("\n")


def script_commands(path, prefix):
    """Every command of a shell script or recipe, one per line, without its counting wrapper."""
    out = set()
    for line in logical(path.read_text()):
        for c in re.split(r" && |; ", line.strip()):
            c = c.strip().strip("()'").strip()
            c = re.sub(r"^(?:[A-Z_]+=\S+ )+", "", c)
            out.add(re.sub(prefix, "", c))
            out.add(c.split(" sh -c '")[-1])
    return out


for wf in ("ci.yml", "agent-live.yml"):
    read(wf)

every = "".join(f.read_text() + "\n" for f in sorted((root / ".github/workflows").glob("*.y*ml")))
for name, cond in REQUIRED.items():
    found = [j["attrs"] for job, j in jobs.items() if job.startswith("ci.yml:") and j["attrs"].get("name") == name]
    if not found:
        bad.append(f"ci.yml has no job named `{name}`, which develop requires")
        continue
    if len(re.findall(rf"""^\s+name:\s*["']?{re.escape(name)}["']?\s*(?:#.*)?$""", every, re.M)) != 1:
        bad.append(f"more than one job or step is named `{name}`, which develop requires")
    if found[0].get("if") != cond:
        want = f"`if: {cond}`" if cond else "no `if:`"
        bad.append(f"required job `{name}` must have {want}, not `{found[0].get('if')}`")
for line in re.split(r"^jobs:", (root / ".github/workflows/ci.yml").read_text(), flags=re.M)[0].split("\n"):
    if not line.lstrip().startswith("#") and re.search(r"""\bpaths(-ignore)?["']?\s*:""", line):
        bad.append(f"ci.yml has a path filter, so a required check would never report: {line.strip()}")

gate_script = (verify / "ci-gate.sh").read_text()
local = (script_commands(verify / "ci-gate.sh", r"^count \S+ ")
         | script_commands(verify / "ci-agent-live.sh", r"^bash \S*ci-count\.sh \S+ ")
         | script_commands(root / "Makefile", r"^@"))
floors = {l.split()[0] for l in (verify / "ci-floors.txt").read_text().split("\n") if l.strip() and l[0] != "#"}
mapped, only, when, reasons, pins = set(), set(), {}, {}, {}
for line in (verify / "ci-jobs.txt").read_text().split("\n"):
    w = line.split()
    if not w or w[0].startswith("#"):
        continue
    if w[0] == "gate" and len(w) >= 5:
        mapped.update(w[4:])
        when.update({job: w[2] for job in w[4:]})
        if not re.search(rf"^\s*(?:[\w-]+\|)*{re.escape(w[1])}(?:\|[\w-]+)*\)", gate_script, re.M):
            bad.append(f"gate {w[1]} is not in ci-gate.sh")
        bad += [f"gate {w[1]}: suite {s} has no row in ci-floors.txt" for s in w[3].split(",") if s != "-" and s not in floors]
    elif w[0] == "ci-only" and len(w) >= 5:
        only.add(w[1])
        reasons[w[1].split("/")[0]] = reasons.get(w[1].split("/")[0], "") + line
    elif w[0] == "pin" and len(w) >= 4:
        pins[(w[1], w[2])] = line.strip()
    else:
        bad.append(f"ci-jobs.txt: not a gate, a pin, or a ci-only line with a reason: {line.strip()}")

whole = {j for j in only if "/" not in j}
for job in sorted(set(jobs) - mapped - whole):
    bad.append(f"{job} is in the workflow but not in ci-jobs.txt: map it to a gate or list it as ci-only")
for job in sorted((mapped | whole | {j.split("/")[0] for j in only}) - set(jobs)):
    bad.append(f"ci-jobs.txt names {job}, which is not in the workflow")
bad += [f"{job} is both a gate and wholly ci-only" for job in sorted(mapped & whole)]

# A job may be conditional on its own area only; GitHub shows a skipped job as passed.
for job, j in jobs.items():
    area = when.get(job)
    want = f"needs.changes.outputs.{area} == 'true'" if area not in (None, "always", "live") else None
    want = {"ci.yml:revert-proof": "github.event_name == 'pull_request'"}.get(job, want)
    if job not in whole and j["attrs"].get("if") != want:
        bad.append(f"{job} must have `if: {want}`, not `{j['attrs'].get('if')}`")
    if not j["steps"]:
        bad.append(f"{job} has no steps this check can read")

# Every `run:` step is compared with the local gates (one line, no variable, nothing but a name
# and a working directory), or pinned whole in ci-jobs.txt with its condition and environment.
# So is each matrix. A changed pin prints the line to put there.
TEST = re.compile(r"\b(cargo (nextest|test)|go test|go-test-parallel\.sh|vitest(?!=)|npm (run )?t(est)?|node --test|playwright test|pytest|make (test|ci)\S*)\b")
counted, pinned = set(), set()


def pin(job, text, what):
    key = (job, hashlib.sha256(text.encode()).hexdigest()[:12])
    pinned.add(key)
    if key not in pins:
        bad.append(f"{job}: `{what}` is new or changed. If that is meant: pin {key[0]} {key[1]} {what}")


for job, j in jobs.items():
    if j["strategy"]:
        pin(job, j["strategy"], "strategy")
    for step in j["steps"]:
        keys = step["keys"]
        if "run" not in keys:
            continue
        run, what = keys["run"], keys.get("name", keys["run"])
        block = run[:1] in ("|", ">")
        text = run if not block else (" " if run[0] == ">" else "\n").join(step["run"])
        for line in logical(text):
            m = re.search(r"""ci-count\.sh"? +"?([^\s"]+)""", line)
            if m:
                counted.add(m.group(1))
                cmd = line[m.end():].lstrip('" ')
                if job in mapped and "$" not in cmd and cmd not in local:
                    bad.append(f"{job} runs `{cmd}`, which no local gate runs")
            # --no-run builds a binary and runs nothing.
            if TEST.search(line) and not m and "--no-run" not in line and "ci-agent-live.sh" not in line:
                bad.append(f"{job} runs tests without ci-count.sh: {line}")
        if block or "$" in run or set(keys) - {"name", "run", "working-directory"}:
            pin(job, "\n".join(step["text"]), what)
        elif job in mapped and "ci-count.sh" not in run:
            cmd = run
            if cmd not in local and f"`{cmd}`" not in reasons.get(job, ""):
                bad.append(f"{job} runs `{cmd}`, which no local gate runs")
bad += [f"ci-jobs.txt has a stale pin: {pins[k]}" for k in sorted(set(pins) - pinned)]

workflows = "".join((root / ".github/workflows" / w).read_text() for w in ("ci.yml", "agent-live.yml"))
live = (verify / "ci-agent-live.sh").read_text()
for line in logical(live):
    if TEST.search(line) and "ci-count.sh" not in line:
        bad.append(f"ci-agent-live.sh runs tests without ci-count.sh: {line.strip()}")
LIVE = {"agent-live": "live", "webtransport": "webtransport"}  # suite -> ci-agent-live.sh command
for suite in sorted(floors):
    if suite in counted or re.search(rf"^\s*(- )?suite: {re.escape(suite)}$", workflows, re.M):
        continue
    if f"ci-count.sh {suite} " in live and f"ci-agent-live.sh {LIVE.get(suite)} " in workflows:
        continue
    bad.append(f"CI does not count suite {suite} (ci-floors.txt)")

if bad:
    sys.exit("\n".join("ci-parity: " + b for b in bad))
print(f"ci-parity: {len(jobs)} jobs, {len(mapped)} mapped, {len(whole)} ci-only, {len(pins)} pinned steps, {len(floors)} suites counted")
