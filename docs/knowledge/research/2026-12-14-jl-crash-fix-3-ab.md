---
author: jl + claude
date: 2026-12-14
tags: [kernel, sched, smp]
status: final
---

# Research: Crash-fix step 3, A/B pair results

The A/B pair of crash-fix step 3 (F1 + F2: the full 272-byte IRQ frame with ELR_EL1/SPSR_EL1 restored before `eret`, and `irq_exit` as the one preemption point). See the [crash-fix ADR](../decisions/2026-09-22-jl-crash-fix-preemption-and-fp.md) for the hypotheses and the step's acceptance, and the [step-200 A/B note](2026-10-11-jl-crash-fix-200-ab.md) for the previous pair.

**Verdict: the step passes.** H1 is confirmed at runtime: the mechanism still fires in the new arm (`elrmm` > 0, now corrected by the restore), and PCZERO, EXCEPTION and the bad-free PANIC are all removed. Every remaining non-CLEAN boot of the new arm but one is an H3 lock re-entry (step 2's target).

## Order note

The ADR orders step 2 (IRQ-class locks) before step 3. Its reason was that WEDGE-STUCK was the largest class on `main` and censored the others. After step 200 that no longer holds: in step 200's lower baseline H1 carried 14 of 17 non-CLEAN boots, and the 2026-12-14 baseline below shows the same. The owner's task brief for this work (2026-12-14) asked for H1 first, so step 3 ran before step 2. Step 3 does not depend on step 2's code: F1 and F2 change only the IRQ entry and exit.

## Conditions

- **Arms:** A is `main` 493894f (kernel ELF of that commit); B is `claude/crash-fix-step-3-irq-frame` at a03fff3 (kernel ELF sha256 prefix `8d5885522b7560`). Both on nightly-2026-10-19, `rustc 1.101.0-nightly (b6eeb93c9 2026-10-18)`.
- **Runs:** `just soak --arm A --arm B runs=20 secs=75` (text, 40 boots) and `… mode=gpu runs=20 secs=75` (40 boots), 2026-12-14, through `scripts/agent/qemu-lock.sh run --team solo --mode boot --max-load 12`. Quiet mode (load ≤ 3.0) was not reachable on the host that evening; the harness's own load check (load1 at or below the CPU count, 10) passed for both runs.
- **Host:** macOS arm64, 10 CPUs, Homebrew QEMU and edk2 firmware.
- **Logs:** `target/soak/20261214-212111-text-arms` and `target/soak/20261214-221145-gpu-arms` in the main checkout.

## Pair reports

| Mode | Arm | CLEAN | Non-CLEAN classes | load1 mean / max |
| --- | --- | --- | --- | --- |
| text | A (`main`) | 4/20 | PCZERO 8, EXCEPTION 6, PANIC 1, WEDGE-ALIVE 1 | 10.10 / 24.04 |
| text | B (step 3) | 15/20 | PANIC-LOCK 4, PANIC 1 | 8.74 / 14.13 |
| gpu | A (`main`) | 0/20 | EXCEPTION 10, PANIC 7, PANIC-LOCK 3 | 7.17 / 11.47 |
| gpu | B (step 3) | 15/20 | PANIC-LOCK 3, WEDGE-STUCK 1, WEDGE-ALIVE 1 | 7.96 / 25.85 |

The arms' load means differ by 16% (text) and 11% (gpu), under the 25% redo threshold.

One-sided Fisher (fewer in B):

| Mode | Class | A | B | p | Marker |
| --- | --- | --- | --- | --- | --- |
| text | PCZERO | 8 | 0 | 0.0016 | removed |
| text | EXCEPTION | 6 | 0 | 0.010 | removed |
| text | CLEAN (more in B) | 4 | 15 | 0.0006 | — |
| gpu | PANIC | 7 | 0 | 0.0042 | removed |
| gpu | EXCEPTION | 10 | 0 | 0.0002 | removed |
| gpu | CLEAN (more in B) | 0 | 15 | 3.9e-7 | — |

- **Regression guard:** passes in both modes (CLEAN is higher in B).
- **Mechanism check:** `elrmm` is above 0 in B in both modes (text 17 of 20 boots, gpu 20 of 20), so the ELR/SPSR mismatch still occurs and is now corrected by the restore instead of escaping.
- **Bad-free PANIC.** All 7 arm-A gpu PANICs are `compositor/service.rs:450` / `free_pages(0x1500, <kernel-image address>)`, the ADR's `frame.rs:51` report. It is 0 in B, so H1 is its cause. The ADR held this report as the discriminator between step 3 (H1) and step 4 (H5); it is decided for H1 before step 4.
- **Remaining failures in B.** Text: 4 PANIC-LOCK plus 1 PANIC, which is the same `THREAD_TABLE` re-entry at `scheduler.rs:196` with its `lock re-entry:` marker split by another CPU's output (the classifier gap #253 also notes). Gpu: 3 PANIC-LOCK, 1 WEDGE-STUCK, which is also a `THREAD_TABLE` re-entry (`ctx=irq-exit`; heartbeat stuck at tick 0 because the panic came first and its line was garbled), and 1 WEDGE-ALIVE. So 9 of 10 are H3 (step 2), and 1 is the heartbeat-alive class (steps 6a/6b and the capability-lifetime PR).
- **Gate 1 IPC** (mean of per-boot averages over CLEAN boots): text A 11.50 µs (n = 4), B 10.53 µs (n = 15); gpu A n/a, B 11.73 µs (n = 15). Both arms are at or above 10 µs on this host, `main` included, so step 3 does not move it; the ADR's Gate 1 escalation (an owner decision before step 7) applies from here.

## Baseline (single arm, same evening)

A single-arm soak of `main` 493894f before the pair (`target/soak/20261214-205447-text`, `20261214-210728-gpu`, load1 6–12): text 3/10 CLEAN (PANIC-LOCK 3, EXCEPTION 2, PCZERO 1, WEDGE-ALIVE 1), gpu 0/10 (bad-free PANIC 6 or more, PANIC-LOCK 2, EXCEPTION 1). It agrees with arm A.

## #253

The two #253 reports (corrupt thread id and copy length in `ipc_recv`) are the register-corruption pattern H1 produces. No boot in either B run shows a `channel.rs` panic; neither do the A runs, so this pair cannot show removal for that specific signature. It is consistent with H1, and the CI soak after merge is the next check.
