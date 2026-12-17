#!/usr/bin/env python3
"""Vendor-token census for the pi-only fork (T-T6 / T-J2).

Scans Rust + TypeScript sources under `crates/` for the retired vendor
tokens (claude / codex / opencode / grok / kimi / dsh_ / antigravity /
slack / lark / feishu / discord) and classifies every hit.

Production lines must be one of the whitelisted categories:

  path   — a `.claude/` / `CLAUDE.md` / `.claude-plugin` filesystem path or
           settings key. The agent runtime (pi) really does read those, so
           they are a live contract, not a leftover vendor branch.
  model  — a `claude-*` model id. Data, never a branch (model ids stay
           advisory in this fork).
  legacy — the `legacy harness` vendor scalar kept for old progress rows.

Test code (inline `#[cfg(test)]` modules, `crates/*/tests/`, `*.test.ts(x)`,
`*.spec.ts`) is fixture data and is reported separately.

Exit code 0 iff production code outside those categories is clean.

Usage: python3 scripts/vendor-census.py [--verbose]
"""

from __future__ import annotations

import os
import re
import sys

TOKENS = re.compile(
    r"claude|codex|opencode|grok|kimi|dsh_|antigravity|slack|lark|feishu|discord",
    re.IGNORECASE,
)

# A `.claude` path/settings literal, however it is spelled.
PATH_LITERAL = re.compile(
    r"""\.claude|CLAUDE\.md"""
)
# A `claude-<family>-<version>` (or bare `claude-<n>`) model id.
MODEL_ID = re.compile(
    r"claude-(?:[a-z]+-)*\d[\w.]*|claude-(?:opus|sonnet|haiku|fable)[\w.-]*",
    re.IGNORECASE,
)
LEGACY_SCALAR = re.compile(r"legacy harness", re.IGNORECASE)

ROOTS = ("crates",)
SKIP_DIRS = {"target", "node_modules", "dist", ".git", ".baseline"}
CODE_EXT = {".rs", ".ts", ".tsx"}


def is_test_file(path: str) -> bool:
    parts = path.split(os.sep)
    if "tests" in parts:
        return True
    name = parts[-1]
    return name.endswith((".test.ts", ".test.tsx", ".spec.ts", ".spec.tsx"))


def production_lines(path: str, lines: list[str]) -> int:
    """Number of leading lines that are production (not `#[cfg(test)]`)."""
    if not path.endswith(".rs"):
        return len(lines)
    for i, line in enumerate(lines):
        if re.match(r"\s*#\[cfg\(test\)\]", line):
            return i
    return len(lines)


def classify(line: str) -> str:
    if PATH_LITERAL.search(line):
        return "path"
    if MODEL_ID.search(line):
        return "model"
    if LEGACY_SCALAR.search(line):
        return "legacy"
    return "UNCATEGORIZED"


def main() -> int:
    verbose = "--verbose" in sys.argv[1:]
    prod: list[tuple[str, int, str]] = []
    tests: list[tuple[str, int, str]] = []
    uncategorized: list[tuple[str, int, str]] = []
    by_cat: dict[str, int] = {}

    for root in ROOTS:
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIRS)
            for name in sorted(filenames):
                path = os.path.join(dirpath, name)
                if os.path.splitext(name)[1] not in CODE_EXT:
                    continue
                try:
                    lines = open(path, encoding="utf-8", errors="replace").read().splitlines()
                except OSError:
                    continue
                if is_test_file(path):
                    cut = 0
                else:
                    cut = production_lines(path, lines)
                for i, line in enumerate(lines[:cut], 1):
                    if not TOKENS.search(line):
                        continue
                    cat = classify(line)
                    by_cat[cat] = by_cat.get(cat, 0) + 1
                    prod.append((path, i, line))
                    if cat == "UNCATEGORIZED":
                        uncategorized.append((path, i, line))
                for i, line in enumerate(lines[cut:], cut + 1):
                    if TOKENS.search(line):
                        tests.append((path, i, line))

    print(f"production hits: {len(prod)}  (categories: {by_cat})")
    print(f"test hits: {len(tests)}")
    print(f"UNCATEGORIZED production hits: {len(uncategorized)}")
    for path, i, line in uncategorized:
        print(f"  {path}:{i}: {line.strip()[:160]}")
    if verbose:
        for path, i, line in prod:
            print(f"  {classify(line):12} {path}:{i}: {line.strip()[:140]}")
    return 0 if not uncategorized else 1


if __name__ == "__main__":
    sys.exit(main())