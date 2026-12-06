#!/usr/bin/env python3
"""Markdown summary of a test run, from the JUnit file cargo-nextest writes.

    scripts/test-summary.py JUNIT_FILE

A line per test binary, then every failed test with what it printed when it
failed, as binary/name: the name is what `cargo test` takes as a filter.
Without the file the tests did not run: they did not build.
"""

import html
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

LONGEST_ISSUE = 500


def cell(text):
    """Text for a Markdown table cell: escaped, one line."""
    return html.escape(text).replace("|", "&#124;").replace("\n", "<br>")


def issue(element):
    text = element.get("message") or (element.text or "").strip() or element.tag
    if len(text) > LONGEST_ISSUE:
        text = text[:LONGEST_ISSUE] + "…"
    return text


def results(file):
    """{binary: (passed, skipped, failures)}, in the order the file has them."""
    found = {}
    for suite in ET.parse(file).iter("testsuite"):
        passed, skipped, failures = found.get(suite.get("name", ""), (0, 0, []))
        for case in suite.iter("testcase"):
            problems = case.findall("failure") + case.findall("error")
            if problems:
                name = f"{suite.get('name', '')}/{case.get('name', '')}"
                failures.append((name, [issue(problem) for problem in problems]))
            elif case.find("skipped") is not None:
                skipped += 1
            else:
                passed += 1
        found[suite.get("name", "")] = (passed, skipped, failures)
    return found


def main():
    if len(sys.argv) != 2:
        sys.exit((__doc__ or "").strip())
    file = Path(sys.argv[1])
    if not file.exists():
        print("### Tests - not run")
        print()
        print("No test results: the tests did not build.")
        return
    found = results(file)

    failed = sum(len(result[2]) for result in found.values())
    passed = sum(result[0] for result in found.values())

    print(f"### Tests - {f'{failed} failed' if failed else f'{passed} passed'}")
    print()
    print("| binary | passed | failed | skipped |")
    print("| :--- | ---: | ---: | ---: |")
    # Failed first, then the rest in the order of the file.
    for binary in sorted(found, key=lambda b: 0 if found[b][2] else 1):
        result = found[binary]
        print(f"| {cell(binary)} | {result[0]} | {len(result[2])} | {result[1]} |")

    failures = [failure for result in found.values() for failure in result[2]]
    if failures:
        print()
        print("#### Failed")
        print()
        print("| test | issues |")
        print("| :--- | :--- |")
        for name, issues in failures:
            print(f"| <code>{cell(name)}</code> | {'<br>'.join(cell(text) for text in issues)} |")


if __name__ == "__main__":
    main()
