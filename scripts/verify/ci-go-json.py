#!/usr/bin/env python3
"""Count the tests in `go test -json` output, and print what failed.

    ci-go-json.py <json log> <counts file>

Writes "<executed> <skipped>" (subtests included), or fails when the events contradict
themselves: a result without a start, a start without a result, a passing package with a
failed test, no package result, a package with test files that ran no test. Prints package output and the output of every test that did
not pass or skip. A line that is not an event, such as a compiler's, is printed as it is.
"""
import json
import sys

log, counts = sys.argv[1:3]
tests, packages, out, bad = {}, {}, [], []
for line in open(log, errors="replace"):
    try:
        ev = json.loads(line)
        action, key = ev["Action"], (ev.get("Package"), ev.get("Test"))
    except (ValueError, KeyError, TypeError):
        out.append((None, line))
        continue
    if action in ("output", "build-output"):
        out.append((key if key[1] else None, ev.get("Output", "")))
    elif key[1] and action == "run":
        if key in tests:
            bad.append(f"{key[1]} started twice")
        tests[key] = None
    elif action in ("pass", "fail", "skip"):
        if key[1] and tests.get(key, "") is not None:
            bad.append(f"{key[1]} has a result without a start")
        (tests if key[1] else packages)[key if key[1] else key[0]] = action
for (pkg, test), result in tests.items():
    if result is None:
        bad.append(f"{test} has no result")
    if result == "fail" and packages.get(pkg) != "fail" or pkg not in packages:
        bad.append(f"{test} disagrees with the result of {pkg}")
if not packages:
    bad.append("no package has a result")
ran = {pkg for pkg, _ in tests}
bad += [f"package {p} ran no tests" for p, r in packages.items() if r != "skip" and p not in ran]
for key, text in out:
    if (key is None or tests.get(key) not in ("pass", "skip")) and text != "PASS\n":
        sys.stdout.write(text)
if bad:
    sys.exit("ci-go-json: contradiction: " + "; ".join(bad[:5]))
skipped = sum(1 for r in tests.values() if r == "skip")
with open(counts, "w") as f:
    f.write(f"{len(tests) - skipped} {skipped}\n")
