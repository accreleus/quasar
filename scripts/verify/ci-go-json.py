#!/usr/bin/env python3
"""Turn one package's `go test -json` output back into what `go test` prints.

    ci-go-json.py <json log> <counts file>

Prints package output and the output of every test that failed or never finished, and writes
"<executed> <skipped>" (subtests included) to the counts file. A line that is not JSON, such
as a compiler's, is printed as it is.
"""
import json
import sys

log, counts = sys.argv[1:3]
state, out = {}, []
for line in open(log, errors="replace"):
    try:
        ev = json.loads(line)
        action, test = ev["Action"], ev.get("Test")
    except (ValueError, KeyError, TypeError):
        out.append((None, line))
        continue
    if action in ("output", "build-output"):
        out.append((test, ev.get("Output", "")))
    elif test and action in ("pass", "fail", "skip"):
        state[test] = action
for test, text in out:
    if (test is None or state.get(test) not in ("pass", "skip")) and text != "PASS\n":
        sys.stdout.write(text)
skipped = sum(1 for s in state.values() if s == "skip")
with open(counts, "w") as f:
    f.write(f"{len(state) - skipped} {skipped}\n")
