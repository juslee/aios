#!/usr/bin/env python3
"""Require new kernel statics to use an explicit lock class."""

from pathlib import Path
import re
import sys


source = Path("kernel/src")
# Existing thread-context locks are grandfathered until step 8.
allowlist = Path(__file__).with_name("legacy-kernel-mutexes.txt")
allowed = set(allowlist.read_text(encoding="utf-8").splitlines())
static = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?static\s+(?:mut\s+)?(\w+)\s*:\s*([^=]+)=", re.MULTILINE)
mutex = re.compile(r"\bMutex\s*<")

violations = []
for path in sorted(source.rglob("*.rs")):
    for name, declaration in static.findall(path.read_text(encoding="utf-8")):
        key = f"{path.relative_to(source).as_posix()}:{name}"
        if mutex.search(declaration) and key not in allowed:
            violations.append(f"kernel/src/{key}: choose an explicit lock class")

for violation in violations:
    print(violation, file=sys.stderr)
sys.exit(int(bool(violations)))
