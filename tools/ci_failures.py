# SPDX-License-Identifier: AGPL-3.0-or-later
"""Expose failed Cargo targets and libtest names without copying panic output."""

import re
import sys

FAILED_TEST = re.compile(
    r"^test ([A-Za-z0-9_:/.-]+(?: - [A-Za-z0-9_:<>,.&' -]+ \(line \d+\))?) \.\.\. FAILED$"
)
RERUN_TARGET = re.compile(
    r"^error: (?:test|doctest) failed, to rerun pass `"
    r"(-p [A-Za-z0-9_-]+ --(?:lib|doc|test [A-Za-z0-9_-]+|bin [A-Za-z0-9_-]+|example [A-Za-z0-9_-]+))`$"
)
COMPILE_ERROR = re.compile(r"^error\[(E\d{4})\]:")
COMPILE_TARGET = re.compile(r"^error: could not compile `([A-Za-z0-9_-]+)`(?: |$)")


def failure_lines(lines):
    """Deduplicate only the safe, structured parts of Cargo/libtest output."""
    seen = set()
    for line in lines:
        line = line.rstrip("\r\n")
        for pattern, label in (
            (FAILED_TEST, "test"),
            (RERUN_TARGET, "rerun"),
            (COMPILE_ERROR, "compiler error"),
            (COMPILE_TARGET, "compile target"),
        ):
            match = pattern.match(line)
            if match:
                entry = f"{label}: {match[1]}"
                if entry not in seen:
                    seen.add(entry)
                    yield entry
                break


def annotation(lines):
    failures = list(failure_lines(lines))
    if not failures:
        failures = ["Cargo failed without a recognized test name or compiler error; inspect the native job log."]
    # GitHub workflow commands encode line breaks. Never forward panic messages,
    # arbitrary test stdout, command lines with local paths, or environment data.
    return "::error title=Native test failures::" + "%0A".join(failures)


if __name__ == "__main__":
    print(annotation(sys.stdin))
