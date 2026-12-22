"""Leave the alerts listed in .github/codeql/accepted.txt out of CodeQL's results.

Usage: codeql-accepted.py <language> <folder with .sarif files>
"""

import json
import os
import pathlib
import sys

language, folder = sys.argv[1], pathlib.Path(sys.argv[2])
accepted = {}
for line in pathlib.Path(".github/codeql/accepted.txt").read_text().splitlines():
    if line.strip() and not line.startswith("#"):
        rule, path, reason = line.split(maxsplit=2)
        if rule.split("/")[0] == language:
            accepted[rule, path] = reason

files = list(folder.glob("*.sarif"))
if not files:
    sys.exit(f"no .sarif file in {folder}")

used = set()
for file in files:
    sarif = json.loads(file.read_text())
    for run in sarif["runs"]:
        kept = []
        for result in run.get("results", []):
            rule = result.get("ruleId") or result["rule"]["id"]
            place = result["locations"][0]["physicalLocation"]
            key = rule, place["artifactLocation"]["uri"]
            if key in accepted:
                used.add(key)
                print(f"accepted: {rule} {key[1]}:{place['region']['startLine']}: {accepted[key]}")
            else:
                kept.append(result)
        run["results"] = kept
    file.write_text(json.dumps(sarif))

# A pull request may be scanned for its changed lines only, so an entry without
# an alert says nothing there.
if os.environ.get("GITHUB_EVENT_NAME") != "pull_request":
    stale = accepted.keys() - used
    for rule, path in stale:
        print(f"::error file=.github/codeql/accepted.txt::`{rule} {path}` matches no alert: remove it")
    sys.exit(bool(stale))
