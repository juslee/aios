---
author: jl + claude
date: 2026-12-16
tags: [tooling, security]
status: final
---

# Lesson: Porting the push guard to Rust byte for byte

## What happened

Tools R5a (PR #283) ported `.claude/hooks/git-push-guard.py` to `aios guard` as an exact port: level, exit code and reason bytes equal on every input (decision: `docs/knowledge/decisions/2026-12-16-jl-guard-port-exact-parity-and-shadow.md`). The parity suite (`tools/tests/guard_parity.rs`) and a 3,502-command local replay ended at 0 differences. These are the things that would have broken parity, or the parity test, had they been missed. General Rust-port gotchas are in `2026-09-24-jl-rust-port-parity-gotchas.md`; this adds the guard-specific ones.

## Fixtures and the oracle

- **Record the oracle's tests by running them, not by reading them.** The tests mutate the repository between assertions, so a check only means something at its position. `cases.jsonl` holds one *scenario* per line (a test method, a #241 scenario or an adversarial corpus): ordered operations (`git`, `write`, `chmod`, `symlink`, …) and checks, on a named setup. The 160 test-method scenarios were extracted by running the tests under instrumentation; `goldens_match_python_tests` proves all 2,343 recorded decisions equal what the tests saw.
- **Record the environment a test patched.** In-process `decide()` reads the process environment, so a `mock.patch.dict` of `CLAUDE_PROJECT_DIR` must be stored as the check's `env`. Missing it gave two mismatches.
- **Scenario roots go under the system temp directory**, never the checkout: the guard treats paths containing `.claude` specially, and every checkout is under `.claude/worktrees/`.
- **Put the oracle under CI before trusting it.** Nothing ran the Python guard's tests until `just guard-test`. Its form is `/usr/bin/python3 -m unittest discover -s .claude/hooks/tests`; the path form fails with `ValueError: Empty module name`.
- **Interpreter warnings are not decisions.** CPython 3.13 prints a `DeprecationWarning` (positional `maxsplit` in `yaml_scalar`) on every frontmatter read; the Mac's 3.9.6 prints none. Goldens recorded with the warning failed on the Mac. The parity test now drops interpreter warning records before recording or comparing.
- **A git wrapper can change the oracle's decision.** The guard treats any `url.*.insteadOf` in effect as "the push may reach GitHub". An environment whose `git` on PATH is a wrapper adding `-c url.https://github.com/.insteadof=git@github.com:` (some agent runtimes do this for auth) fails `Allowed.test_local_remotes_are_exempt` with `deny`. The guard is right; run the suite with the real git first on PATH. Check `git config -l --show-origin` for `command line:` entries.
- **Pin the time zone in goldens that hold local times.** The lock message's `eta` is local time in both guards. The goldens were recorded in a UTC container, and on a GMT+8 Mac 8 lock rows failed in both directions (Python and Rust agreed with each other, not with the goldens). `guard_support`'s `base_env` now sets `TZ=UTC`. `env_clear()` alone does not do it: with no `TZ` the C library falls back to the host's `/etc/localtime`.
- **cargo takes one test filter.** More go after `--`: `cargo test -p aios-tools --lib -- cmd::guard::git_rules cmd::guard::gh_rules`.

## Python semantics the port had to copy

- `\w` is exactly `[\p{L}\p{N}_]`, so `\b` is emulated with that class (the `regex` crate's `\b` also counts marks). Under `re.I` only `i` (U+0130, U+0131), `k` (U+212A) and `s` (U+017F) gain non-ASCII equivalents, and `(?i)` in the `regex` crate lacks the two `i` ones, so those classes are spelled out. `str.isdigit()` is wider than decimal digits (`pystr::is_digit`).
- **Git output is strict UTF-8 in Python.** `Repo.run` lets a `UnicodeDecodeError` reach the hook's catch-all (an ask), strips five `GIT_*` variables and kills git after 4 s. `tools/src/git.rs` keeps the inherited environment, has no time limit and turns bad UTF-8 into `None`, so the guard has its own `guard::repo`.
- **The payload error text is CPython's C JSON scanner** (`Modules/_json.c`), not `json/decoder.py`: messages and positions differ. One bound changed between 3.13.7 and 3.13.8, found by a disagreeing row. Nesting past 9,997 levels is an uncaught `RecursionError` (exit 1, no decision on stdout, a traceback on stderr; `guard::protocol` lists the stderr difference), so the Rust scanner runs on a 256 MiB-stack thread to hit Python's limit, not the host's. An int over 4,300 digits asks with Python's `ValueError`.
- **Recursion limits are behaviour.** Python's `brace_expand` recurses once per group and the recursion limit turns into the parse-failure ask; the first port recursed until the stack overflowed, so the hook *failed open*. `shell::BRACE_FRAMES` (993) is 3.13's bound at top level; deeper call sites fail a few groups earlier in Python, accepted as a divergence.
- **stdin** is read without newline translation, with the error handler CPython picks from `PYTHONIOENCODING`, `PYTHONUTF8` and `LC_CTYPE`.
- **`os.path.realpath` raises on a NUL** in 3.13 (it `lstat`s every component), so `pyos::realpath` is fallible.
- **`localtime` without `unsafe` or a time crate:** the lock message formats `eta` with the system `date` (`date -d @N` on Linux, `date -r N` on macOS), which reads `TZ` and the zone database as Python does; if `date` cannot run, the raw `eta` is shown, which is Python's text for an unparsable value.
- `fnmatch.fnmatchcase` is CPython 3.13's `_translate` plus a matcher that reads class bodies as `re` does (empty ranges, unclosed `[`), and is O(pattern × name) since sed globs are agent input.

## Review findings worth remembering

- The commit-time security review found two fail-open paths in the QEMU-script rule that Python has too (`soak-qemu.sh --classify` bodies are never read; a non-genuine `qemu-lock.sh run` hides the QEMU start it wraps). In an exact port they are pinned at today's `none` and filed for R5c, not fixed.
- Rule tags had no test until audit round 1; all 146 `decide()` rows now pin their tags against the rule the reason comes from.
