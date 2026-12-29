---
author: jl + claude
date: 2026-12-16
tags: [tooling]
status: final
---

# Lesson: Tools R2a, `aios loop review` (read-only PR review) and `/justin:review`

## What happened

PR #282 (Tools R2a) added `aios loop review <PR>...` ([source](../../../tools/src/cmd/loop/)) and `/justin:review`. One run reviews each PR in one round:

1. Gather facts deterministically in a detached round worktree.
2. Run three model lenses (correctness, security, conventions).
3. Run a verify stage over the lens findings.
4. Report the findings and an advisory merge verdict (`ready`, `pending` or `needs-human`).

It also added the Option-A changed-paths gate, the shim's strict `loop)` arm (exit 3), the stage prompts and `scripts/agent/loop-config.json`, and a settings `ask` on every `aios loop` spelling. On 2026-10-27 the owner cut R2 into three PRs: R2a (this one, read-only), R2b (the write side: fix, push, thread replies, `aios loop merge`) and R2c (evals). The approved loop design, `docs/knowledge/discussions/2026-09-22-jl-justin-review-merge-loop.md`, was merged into R2a, and an Amendments section was added to it.

Most of R2a was built from 27 to 30 Oct 2026. The branch then sat for seven weeks. It was finished from 16 to 29 Dec 2026: merged with main, a simplify pass, a real review run on PR #283 (Task 9), the audit, and this ship pass.

## Why it happened (the decisions, and what the probes found)

The owner-attended probes (Task 1, $0.2797 of a $0.50 cap; fixtures and CLI versions in `tools/tests/fixtures/loop/README.txt`) settled these:

- **D1, stage isolation.** Every stage runs `claude -p` with `--restricted --disable-slash-commands --settings <stage settings> --strict-mcp-config --mcp-config '{"mcpServers":{}}'`, an `env_clear()` allowlist, and a required `CLAUDE_CONFIG_DIR` (unset is exit 2, so a run can never fall back to the default account). With these flags, project hooks and CLAUDE.md do not load, no MCP servers or skills load, and only Claude Code's three built-in plugins load.
- **D2, permissions.** `--permission-mode dontAsk`. A tool call outside `--allowedTools` is denied without a prompt and listed in `permission_denials`. Claude Code's built-in read-only auto-allow still runs commands such as `true`.
- **D3 (owner, amends D1), no Bash in stages.** The stage toolset is `Read,Grep,Glob`. An automated security review found that `git diff`, `git log` and `git show` all accept `--output=<path>`, which writes a file. Every other write or exec form of those commands would need its own deny rule. Gather now renders the commit list and the diff into the prompt (`{{diff}}`) instead.
- **D4 (owner), an `ask` on every `aios loop` spelling.** A model-invoked `/justin:review` could otherwise spend up to `per_pr_usd` per PR without a prompt: `Bash(.claude/hooks/aios *)` is allowed, so nothing asked. The ask landed in R2a, not R2b.
- **ROUND_ROOT = `<main>/.claude/worktrees`.** A stage call there with real-shaped settings could read files and run `git diff`. The guard gives `git diff`, `git log` and `git show` there no decision.
- **The read-only invariant holds by construction.** R2a has no gh write type: every gh call goes through `GhCli` with `LOOP_GH_ENV`, and only reads pass `is_read`. The stages have no write tool. Outside git's own data it writes to two places only: its state directory (`<git-common-dir>/aios-agent/loop/`) and its own round worktree. Its git writes are the fetch of `pull/<n>/head` (objects and `FETCH_HEAD`, no ref) and its round worktree's add and remove. Every scenario in `tools/tests/loop_scenarios.rs` runs `assert_read_only`, which also checks each gh call's environment and working directory and the claude toolset.

CLI behaviour the code depends on (claude 2.1.311, gh 2.103.3):

- `--output-format json` prints an event array on some calls and one result object on others. The parser uses the last element with `type == "result"`.
- `--max-budget-usd` is checked after spending: a $0.0001 cap still billed $0.00996. The per-PR cap can therefore be overshot by one call. The probes set `per_call_usd` to 0.15, because a probe-sized stage call cost about $0.04.
- A real PR costs far more than a probe. The Task 9 run on PR #283 (about 240 KB of prompt per lens) stopped every lens at the $0.15 cap (`error_max_budget_usd`) before it returned a finding: $2.16 spent and nothing learned. One call there cost $0.44 to $0.94. `per_call_usd` is now 1.25, with `per_pr_usd` still 5. The rerun finished all three lenses for $2.30.
- `--max-turns` is not in the CLI's help, so the loop never uses it.
- `gh pr checks --json` exits 0 even when a check fails, so `github::pr_checks` treats only a non-zero exit as an error and reads the states.

## What we learned

- **Judge trust per comment, not per thread.** Anyone can reply to a thread that a trusted author opened. The first version put such replies in the facts outside the nonce fence. A trusted thread's untrusted replies now render inside the fence (scenario 7b and a gather unit test pin this).
- **A cut diff makes the review incomplete.** A change over 192 KiB (commit list plus diff) is truncated, and the review is then `incomplete`: a lens that never saw the whole diff cannot say `clean`.
- **Read the PR again before the verdict.** A round can take minutes, so the verdict reads the PR and the kill switch again at the end. A head that moved during the round is `pending`.
- **The code a test checks must be the code that runs.** `gate::gated_paths` was tested, but `gather` rebuilt the same pipeline inline, so the two could drift without a failing test. The simplify pass made gather call `gate::changed_between` and `gate::gated`.
- **Sandboxed sessions can break hermetic tests.** In a Paperclip session, `BASH_ENV` put a `node`-based git wrapper in front of git in every shell, and the jailed test PATH has no `node`. About 170 tools tests failed locally with `env: node: No such file or directory`. With `BASH_ENV` unset and a real git first on `PATH`, all of them passed. CI was green throughout.
- **`mkdir` is not a lock on every system.** The fake `claude` claimed each call's log directory with `mkdir`. CI's ubuntu-26.04 ships uutils coreutils 0.10, whose `mkdir` can report success to two racing callers (40 concurrent claims gave 2 duplicates; GNU mkdir gave none). Two concurrent lens calls then shared one directory and overwrote each other's stdin. That made the two-PR scenario fail on Linux only, and once showed one prompt holding a reply twice. The fake now claims with the shell's own O_EXCL create (`set -C; : >file`). It failed 13 of 16 runs on ubuntu-26.04 before the fix and passed 24 of 24 after.
- **Size the per-call budget on a real PR, not a probe.** See the Task 9 run above.
- **A new nightly brings new lints.** Main moved to `nightly-2026-12-15` while the branch was stale. Its `unnecessary_to_owned` lint failed `loop_gh.rs` after the merge.

## How to avoid next time

- Probe a new `claude -p` shape headless, with the owner present and a cost cap, before writing the code. Re-run the probes after a CLI update; the fixtures record the versions.
- Give a model stage no tool that can write, including read-like commands that take an output-path flag. Put the data it needs into the prompt.
- Put an owner `ask` on every spelling of a command that spends money, as soon as a model can invoke that command.
- Fence untrusted text per comment, and fail closed (`incomplete`) whenever a stage saw less than the whole change.
- Before running the tools tests in a sandboxed session, check `BASH_ENV` and `which git`.
- Merge main into a long-lived branch early: new toolchain lints surface at the merge, not in review.
- In test fakes and shell scripts, claim names with `set -C` (O_EXCL), not `mkdir`. When a test fails on Linux CI only, check which coreutils the runner has.
- Run one real, large PR before fixing a cost cap.

## Follow-ups (R2b and later)

- R2b: the write side, multi-round state with resume, the settings asks for its writes, and `GhWrite` with `assert_allowed`.
- OQ8: widening the gate, and the shim's check-then-exec race (a known residual).
- A Unicode case-fold gap in the gate on APFS (a residual; a candidate for R2b).
- Kernel-area fixes always go to needs-human (OQ13).
