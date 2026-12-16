---
author: jl + claude
date: 2026-12-16
tags: [tooling, security]
status: in-progress
---

# ADR: The Rust guard port is exact, then shadowed, then switched (R5a, R5, R5b, R5c)

Distilled from the R5 working plan (`docs/knowledge/plans/2026-10-27-jl-tools-r5-guard-shadow.md`, removed when R5a, PR #283, went ready; it is in that PR's history). The owner took D1–D6 on 2026-10-27. Parent doc: `docs/knowledge/discussions/2026-09-22-jl-rust-agent-tools.md` (R5/R5b rows). Porting gotchas: `docs/knowledge/lessons/2026-12-16-jl-guard-port-python-parity.md`.

## Context

`.claude/hooks/git-push-guard.py` (3,523 lines; 160 unittest methods in 16 classes) is the PreToolUse guard for Bash, Monitor, Agent and EnterWorktree. The tools plan moves it to `aios guard` in the host crate. A wrong guard either fails open (a push to `main` gets through) or blocks routine work, so the switch needs evidence that the Rust guard decides exactly as the Python one does on real calls, not only on tests.

## Options Considered

### D1: when the #241 gaps are fixed

- **(a) Exact port first, fixes after the switch (chosen).** Rust reproduces Python's level, exit code and reason bytes on every input, the known #241 gaps included. Those gaps are pinned at today's decision as the `Gap241.*` scenarios (fixture `tools/tests/fixtures/guard/cases.jsonl`, each keeping the issue's `issue_now` and `issue_expected`; goldens in `tools/tests/golden/guard/Gap241.json`).
- **(b) Fix during the port**, and have the shadow class each Rust-stricter result as intended. Rejected: Rust would have to know which rule a fix changed, and #241 §3 and §7 *loosen* false denies, so "Rust stricter is fine" is not a rule. Any fix during shadow makes every input it touches a disagreement, and "0 disagreements" stops measuring parity.

### D6: PR shape

- **R5a (port and parity, no wiring) then R5 (shadow, report, wiring) (chosen)**, so each audit stays a reviewable size. One PR per port would have been about 25k lines with goldens.

## Decision

- **D1:** (a). R5c fixes #241 against the pinned rows, after R5b, with Python gone.
- **D2, the R5b bar:** 1,000 *consecutive* counted calls on one certified pair, 0 `disagree`, exact match on level, exit code and reason bytes. Coverage floor: at least 50 non-`none` decisions, at least one hit on each rule tag (`push`, `gh`, `sed`, `r1`…`r4`), and calls from at least one lead, one solo session and one agent type with `isolation`. Any `disagree` resets the streak; `skew` must stay under 1% of calls.
- **D3, the log path:** `<common>/aios-agent/hooks/guard-shadow.jsonl` (the hooks' `Ctx::state_dir` convention), not the discussion doc's `.git/aios-agent/guard-shadow.jsonl`.
- **D4, parse failures:** keep Python's keyword-gate fallback and pin it for R5; a full grammar or "always ask" is R5c.
- **D5:** R5 does not wait for R2's changed-paths gate; the owner merges by hand.
- **D6:** R5a then R5, as above.
- **Pair certification:** a call counts only for the pair being certified, main's `installed/aios` git hash plus `git rev-parse origin/main:.claude/hooks/git-push-guard.py`. A change to either restarts the count, so the Python guard is frozen during shadow: any change to it lands in Rust in the same PR.

### What R5a delivered (PR #283)

- `just guard-test` runs the Python guard's 160 tests in CI's Tools (host) job, so the oracle is itself checked. R5b deletes the recipe with the guard.
- `aios guard` (`tools/src/cmd/guard/`): the shell model, analyzer, git/gh rules, protected-sed rule, team rules r1–r4, spawn shape and the hook protocol, byte-compatible with `emit()`/`main()` (JSON on stdout; a deny also prints its reason on stderr and exits 2; an unreadable payload or internal error asks, with the `git-push-guard: ` / `git-push-guard error: ` prefixes kept until R5b). `decide()` returns a `Verdict` with rule tags for the shadow's coverage. Accepted divergences are listed in `guard::protocol`'s module docs: all are on inputs or host conditions (helper time limits, thread-start failure) Claude Code never produces, except that the guard's Unicode classes are 16.0 where the oracle's follow its interpreter (15.1 for 3.13, 13.0 for the Mac's 3.9), which rare characters in a command can reach.
- `tools/tests/guard_parity.rs`: 2,694 fixture checks (every assertion of the 160 tests, recorded under instrumentation; the stage-0, round-2 and round-3 corpora (`Corpus.json`); 27 #241 scenarios) run through both `aios guard` and the live Python guard, plus a 1,727-row shell-parse table. 0 differences. A local-only replay of the 3,502-command history (never committed: secrets) gave `3502 commands, levels {none: 3377, ask: 61, deny: 64}, 0 differences` in each of three settings (owner, `AIOS_TEAM=team-build`, `AIOS_SESSION=cloud-r5`). #234's 18,948-evaluation set was not in port-inputs and dropped out.
- Nothing is wired: settings still run the Python guard.

### What R5 (the next PR) builds

1. **Shadow hook** `aios hook guard-shadow` (`tools/src/cmd/hook/guard_shadow.rs`; `Cmd::GuardShadow` with its `name()` and `OnError::Open` arms), registered `async: true` on the Python guard's matcher. It runs `guard::decide` in-process, then reruns `/usr/bin/python3 "$CLAUDE_PROJECT_DIR"/.claude/hooks/git-push-guard.py` (the exact command the settings run; a PATH python makes false disagreements) as a child with the same stdin and environment under a 20 s limit, and compares `{level, exit, reason}`. Hooks cannot read each other's output, so rerunning is the only way to get Python's decision.
2. **Skew:** a state fingerprint before and after the pair (cwd repository's HEAD and branch, lock directory present, `worktrees/` names). A disagreement with a changed fingerprint is `skew`: kept for triage, not counted. Needed because the hook is async and the tool runs at the same time.
3. **Record** per call via `append_jsonl`: `ts`, `rust_bin`, `py_blob`, `tool`, `ctx` (`main` / `agent:<type>`, team), `rules`, `rust`, `python`, `outcome` (`agree` / `disagree` / `skew` / `py-timeout` / `py-error` / `rust-error`), `ms_rust`, `ms_py`. The command and both reasons are logged **only** on `disagree`/`skew` (secrets). Never prints, always exits 0, a broken log directory is a no-op, as `route-shadow`. Tests in `tools/tests/hook_guard_shadow.rs` with a fake Python guard.
4. **Report** `aios guard shadow-report [--pair current]`: counted calls, current streak, excluded counts by outcome, coverage per rule tag and context, the disagreements; prints `R5b: ready` only when D2 is met. A one-line `guard shadow: N/1000` in `aios brief` (goldens under `tools/tests/golden/brief/`).
5. **Wiring (owner-run):** one PreToolUse entry `{"matcher": "Bash|Monitor|Agent|EnterWorktree", "hooks": [{"type": "command", "command": "\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/aios hook guard-shadow", "async": true, "timeout": 30}]}`; the Python entry unchanged. Rule 11's "the guard keeps no state files" becomes "the deciding guard keeps no state; the shadow writes a log it never reads". The guard's docstring stays unchanged so the certified blob hash holds.
6. **Discussion doc corrections** (found while planning R5a): the subcommand table should mark `aios guard` built but not wired; the R5 row's size (1,817 lines, "55 unit tests") is stale; the log path is D3's; D1 resolves the conflict between #241 ("deferred to R5") and the R5 row (decisions equal Python's); D2 defines "1,000 real calls"; the guard's later rules (protected sed, `run --` wrapped analysis, `wf_` worktrees from #234) are missing from the R5 row; Open Questions still list R2's gate scope as open though rule 03 records Option A; and §1 Protection claims `Write(...)` asks on the guard sources that `.claude/settings.json` does not have (only `Edit(...)`; a headless probe decides whether that is wording or a real gap).

**R5b:** the settings entry moves to `.claude/hooks/aios guard`; the shadow entry and `guard_shadow.rs` go; `git-push-guard.py`, its tests and `just guard-test` are deleted; the parity test becomes golden-only (R1 precedent); the reason prefix is renamed in one deliberate golden bless. **R5c:** the #241 fixes, flipping the `Gap241.*` rows, plus Python-side fixes found during the port (two QEMU-script fail-open paths pinned by `qemu_script_gaps_are_pinned`; `yaml_scalar`'s positional `maxsplit`).

## Consequences

- The shadow is evidence for a cutover decision, not enforcement: the log is under `.git` and an agent can write it. `shadow-report` should cross-check the count against the transcripts' Bash-call count.
- The 1,000 calls will be mostly `none`; D2's coverage floor is what makes the count say anything about deny and ask paths.
- Sessions started in an old worktree run that worktree's Python guard while the shadow's Rust is main's; records whose `py_blob` is not main's are logged but not counted.
- **Behaviour change at R5b:** the guard will come from main's build through the shim rather than from the session checkout's file, so a worktree made before a guard change gets the new rules at once, where today it keeps the old ones until it merges main.
- The shadow is async because the Python guard already costs a Python start-up per Bash call; a sync shadow would add the shim (about 68 ms idle, 130 ms under load) plus a second Python run. The price is state skew, handled by the fingerprint.
