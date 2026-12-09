#!/usr/bin/env python3
"""Turn failed tests in nextest JUnit reports into GitHub error annotations.

Annotations come back through the checks API, so a failure stays readable
when the job log can't be fetched.
"""

import glob
import sys
import xml.etree.ElementTree as ET


def escape(text: str) -> str:
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def main() -> int:
    reports = glob.glob("**/target*/nextest/*/junit.xml", recursive=True)
    for path in reports:
        for case in ET.parse(path).getroot().iter("testcase"):
            failure = case.find("failure")
            if failure is None:
                failure = case.find("error")
            if failure is None:
                continue
            name = f"{case.get('classname', '')} {case.get('name', '')}".strip()
            detail = (failure.get("message") or failure.text or "").strip()
            output = "\n".join(
                (node.text or "") for node in (failure, case.find("system-err"), case.find("system-out"))
                if node is not None
            )
            lines = output.splitlines()
            at = next((i for i, l in enumerate(lines) if "panicked" in l), None)
            panic = " | ".join(lines[at : at + 4]) if at is not None else ""
            print(f"::error title={escape(name)}::{escape(panic[:900] or detail[:900])}")
    if not reports:
        print("no nextest JUnit report found", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
