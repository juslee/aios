# AIOS — Claude Code Project Instructions

> **Rules and conventions** are in `.claude/rules/` (auto-loaded). This file contains reference data only.

## Project Identity

```text
Name:           AIOS — AI-First Operating System
Target arch:    aarch64 (hard-float ABI)
Kernel target:  aarch64-unknown-none
UEFI target:    aarch64-unknown-uefi  (Phase 1+)
Host target:    native (for unit tests, shared crate)
Build system:   just + cargo
License:        BSD-2-Clause
Toolchain:      Rust nightly, pinned in rust-toolchain.toml; changes only through Renovate PRs, installed once by the merging session
Workspace:      resolver = "2", edition = "2021"
Linker script:  emitted via build.rs (not .cargo/config.toml), with --orphan-handling=error
Relocation:     static (relocation-model=static throughout all phases)
QEMU machine:   virt, cpu=cortex-a72, -smp 4 -m 2G
UART:           PL011 at 0x0900_0000 (QEMU); DTB-sourced Phase 1+
Kernel load:    0x4008_0000 physical (Phase 0–1, identity map); VMA 0xFFFF_0000_0008_0000 (Phase 2+)
```

---

## Architecture Document Map

Topic-to-document index lives in `docs/project/doc-map.md`. Read it on demand when locating arch sections; do not inline here.

---

## Key Technical Facts

Only invariants that are easy to get wrong, cross-binary, or have explicit hang/UNPREDICTABLE warnings. Per-driver registers, struct sizes, MAX_* consts, build paths, and test counts live in code — grep for them.

```text
# Address layout (cross-binary contract)
QEMU virt RAM base:           0x4000_0000
Kernel LMA:                   0x4008_0000  (physical load; linker.ld AT clause)
Virtual kernel VMA:           0xFFFF_0000_0008_0000
VIRT_PHYS_OFFSET:             0xFFFE_FFFF_C000_0000  (KERNEL_VIRT - KERNEL_PHYS)
DIRECT_MAP_BASE:              0xFFFF_0001_0000_0000  (all RAM, RW+XN, 2MB blocks)
MMIO_BASE:                    0xFFFF_0010_0000_0000  (Attr0 device memory)
TTBR1 T1SZ:                   16  (48-bit kernel VA; set in boot.S before TTBR1_EL1 write)
BootInfo magic:               0x41494F53_424F4F54 ("AIOSBOOT")

# Early-boot fixed MMIO
UART base (PL011, QEMU):      0x0900_0000
PL011 APB clock (Phase 1+):   24 MHz
GICv3 GICD base:              0x0800_0000
GICv3 GICR base:              0x080A_0000
ARM Generic Timer freq:       62.5 MHz on QEMU; 1 ms tick = freq/1000 = 62500
Timer PPI INTID:              30 (EL1 physical timer)
Timer PPI setup (step 200):   every CPU configures the timer PPI on its own redistributor
                              (gic::setup_timer_ppi, logic in shared::gic): wake, disable + RWP,
                              GICR_IGROUPR0 = all Group 1, priority 0x80, level check, enable, readback.
                              Never rely on firmware: edk2 sets Group 1 on CPU 0 only, and a Group 0
                              PPI is never signalled (the kernel enables Group 1 only: GICD_CTLR.EnableGrp1,
                              ICC_IGRPEN1_EL1), so that CPU takes no tick (ppi_grp1=0, tick 0); it does
                              not fault. INTID comes from the DTB (published before CPU_ON); [smp] lines
                              report ppi_grp1/ppi_en/ppi_ok.
                              All 4 CPUs now run the tick work and IRQ-path switches.

# Boot invariants
QEMU boots to EL1 directly    (no EL2 setup)
MMU off at entry (Phase 0):   physical = virtual; MMIO works directly
FPU enable sequence:          mrs x1, CPACR_EL1; orr x1, x1, #(3 << 20); msr CPACR_EL1, x1; isb
                              MUST run before any Rust code.
Vector table:                 ALIGN(2048) in linker.ld + .balign 128 per entry in asm.
                              .text.vectors (boot.S stub) → .text.rvectors (exceptions.rs, set after kernel_main).
PSCI CPU_ON (64-bit):         0xC400_0003 — hvc on QEMU, smc on Pi 4/5
PSCI entry phys conversion:   smp.rs converts virtual _secondary_entry to physical before CPU_ON.
Boot CPU SP virt conversion:  boot.S adds VIRT_PHYS_OFFSET to SP before branching to virtual kernel_main.
Boot stack:                   128 KiB `.stack (NOLOAD)` section after .bss, inside the RW PT_LOAD segment.
                              The stub reserves only each PT_LOAD's [p_paddr, p_paddr + memsz), rounded up to pages.
                              A bare `. +=` after a segment's last output section is in no PT_LOAD: never reserved.
Syscall ABI:                  SVC #0 from EL0; x8 = number, x0-x5 = args, x0 = return.
                              Phase 3 threads run at EL1 → IPC is a direct call, NOT SVC. SVC path wired for future EL0.
EL1 IRQ entry frame (step 3): irq_el1_entry saves a full 272 B TrapFrame (trap.rs layout: x0-x30,
                              sp_el0 slot unused at EL1, ELR_EL1, SPSR_EL1) on the interrupted stack,
                              and restores all of it, ELR/SPSR included, before eret. The frame
                              travels with the thread across a switch (crash-fix ADR F1, H1).
                              irq_handler_el1 never switches; irq_exit(frame) is the one preemption
                              point (F2) and counts ELR/SPSR the restore corrected (elrmm/spsrmm).
                              SP stays 16-byte aligned (272 = 17 x 16). Step 4 adds 528 B FP/SIMD.
TPIDR_EL1 (1b):               MPIDR Aff0, written by boot.S on every CPU (_start, _secondary_entry)
                              before any Rust code, and by nothing else (not saved or restored on a
                              switch). The IRQ-class lock stamps its CPU id from it (tripwire::cpu_tpidr;
                              one inline load under TCG, where an MPIDR read is two helper calls).
                              kernel_main, secondary_main and note_dispatch count a mismatch (tpidrbad).
IRQ-path address values (1b): CPUs 1-3 install VBAR_EL1 with adrp while the MMU is off, so their
                              exception paths run at physical-alias PCs, and any address value
                              computed there (adrp, Location::caller()) is physical. An address
                              value computed on the IRQ path and compared, stored or published
                              across CPUs must be a VA captured at thread level on CPU 0 (e.g.
                              TEXT_LO/TEXT_HI from kernel_main) or be normalised (v < KERNEL_VIRT
                              -> v + VIRT_PHYS_OFFSET). Pointers that are only dereferenced are fine.

# MMU strategy (do not get this wrong)
edk2 state post-EBS:          MMU ON, SCTLR=0x30d0198d, TCR T0SZ=20 (44-bit VA)
edk2 MAIR:                    0xffbb4400 (Attr0=Device, Attr1=NC, Attr2=WT, Attr3=WB)
Kernel image UEFI type:       PF_X segment = EfiLoaderCode, other segments = EfiLoaderData (uefi-stub elf.rs).
                              Strict-NX edk2 (upstream ArmVirt, Ubuntu 26.04) maps LoaderData execute-never in
                              the TTBR0 map boot.S runs on; Homebrew/QEMU builds do not, so local boots miss it.
Kernel text cache sync:       stub cleans the PF_X segment to PoU only (DC CVAU, IC IALLUIS; per CTR_EL0.IDC/DIC).
                              Nothing reaches PoC, so code or data read with the MMU off (_secondary_entry)
                              is not covered. QEMU TCG models no caches, so missing maintenance never shows there.
Phase 1 MMU strategy:         TTBR0-only swap, reuse edk2 MAIR/TCR.
                              Changing MAIR/TCR while MMU on is CONSTRAINED UNPREDICTABLE — do not.
Phase 1 identity map:         3×1GB blocks (device@0, RAM@0x40M, RAM@0x80M) via L0→L1.
TLBI Phase 1 (init_mmu):      tlbi vmalle1 + dsb nsh — non-broadcast.
                              Broadcast (vmalle1is + dsb ish) HANGS with parked cores under NC memory.
TLBI Phase 2+ (kmap/tlb):     tlbi vmalle1is + dsb ish — safe after WB upgrade enables global exclusive monitor.
Boot TTBR1 (boot.S):          3 static BSS pages (L0/L1/L2), 4×2MB blocks covering kernel image.
                              Minimal map sufficient to jump to virtual kernel_main.
Full TTBR1 (kmap.rs):         Built in kernel_main: text=RX, rodata=RO, data=RW, direct map, MMIO.
                              Replaces boot TTBR1 via TLBI VMALLE1IS.
KASLR (M8):                   Slide computed (CNTPCT_EL0 / rng_seed entropy) but NOT applied;
                              init_kernel_address_space ignores it. Non-zero slide is a later milestone.
TTBR0 format:                 bits[63:48] = ASID, bits[47:0] = PGD physical address.
TTBR0 switch barriers:        DSB SY → MSR TTBR0_EL1 → TLBI VMALLE1IS → DSB ISH → ISB.
ASID width:                   16-bit. AsidAllocator tracks generation; full TLBI VMALLE1IS on generation wrap.

# NC memory atomic limitation (causes hangs — read before any inter-core sync)
Exclusive load/store pairs (ldaxr/stlxr) require the global exclusive monitor, which only works
on Inner Shareable + Cacheable memory. spin::Mutex (and any atomic RMW: fetch_add, compare_exchange,
swap) HANGS on Non-Cacheable Normal memory.
  Phase 1: use only load(Acquire) / store(Release) for inter-core sync.
  Phase 2 M8: TTBR0 RAM blocks upgraded to WB (Attr3); spinlocks safe after TTBR1 active.
  Kernel statics are not NC: boot.S maps the image WB + Inner Shareable in the boot TTBR1, and
  kernel_main runs at its VA from its first instruction, so atomic RMW on statics (e.g. the
  IrqSpinLock CAS, BOOT_LOG before init_mmu) is safe on every CPU; physical-alias accesses on
  CPUs 1-3 go through the identity map's RAM block, WB since M8.

# Slab allocator
Size classes: 5 (64, 128, 256, 512, 4096B); smaller rounds up to 64. Backed by frame allocator (kernel pool).

# Concurrency / kernel correctness
Lock ordering (full, M26):    PROCESS_TABLE > PROCESS_WAITERS (leaf) > SHARED_REGION_TABLE >
                              NOTIFICATION_TABLE > CHANNEL_TABLE > BLOCK_ENGINE > WINDOW_Z_ORDER >
                              DRAG_STATE > SURFACE_TABLE >
                              {VIRTIO_BLK, VIRTIO_GPU, VIRTIO_INPUT (leaf)} >
                              {INPUT_QUEUE, PENDING_POINTER, FOCUS_MANAGER, CURSOR_POS,
                               TITLE_FONT, STATUS_STRIP, TASKBAR, WORKSPACE (leaf, independent)}
PROCESS_TABLE nesting:        PROCESS_TABLE → CHANNEL_TABLE (create, channel cascade) and
                              PROCESS_TABLE → SHARED_REGION_TABLE (create, map, share, Kit
                              destroy, region cascade, exit A) are both allowed edges. They are
                              taken one after the other under one PROCESS_TABLE hold, never
                              nested in each other.
Capability enforcement:       channel_create → ChannelCreate, which mints ChannelAccess(new) as
                              a child; shared_memory_create likewise (SharedMemoryCreate →
                              SharedMemoryAccess(new));
                              ipc_call/send/recv/cancel, channel_destroy → ChannelAccess;
                              ipc_select → ChannelAccess (every channel entry; notification
                               entries unchecked);
                              shared_memory_share → a live SharedMemoryAccess(full id),
                               delegatable unless the target is the caller;
                              ipc_reply → NONE (spec §9.1).
                              Revoking ChannelCreate or SharedMemoryCreate destroys the channels
                              or regions created under it or a same-table descendant; the
                              creator's exit destroys both.
Id layout (cap-lifetime):     ChannelId and SharedMemoryId: slot bits 0-7, generation bits 8-31,
                              first generation 1, 0 = retired (never issued). Logs print S.G.
                              Process slots are never reused (a reaped pid is never installed
                              again). Dead is terminal for a thread.
Waiting sites (cap-lifetime): every wait arms with sched::prepare_block before it publishes any
                              waker record (timeout entries and deadlines included), passes its
                              own tid read with IRQs masked (current_tid(), or
                              current_thread_and_pid() for SVC 25), and block_current debug-asserts
                              the arm. unblock of an Armed Running/Runnable thread leaves a
                              token, which block_current consumes; Dead threads never take or
                              consume one. Call unblock only after releasing the lock.
Region memory (cap-lifetime): EL1 code reads region memory only between region_borrow and
                              region_release, and never releases under PROCESS_TABLE.
IPC call seq (step 14):       a reply or cancel binds to its call by a per-call seq
                              (ReplySlot.seq, PendingCall); a mismatch is dropped, and a
                              reply's mismatch counts latereply.
Compositor invariant (M25):   FOCUS_MANAGER is a true leaf — every public op returns a
                              FocusChange so the caller drops it before issuing IPC.
                              WINDOW_Z_ORDER and DRAG_STATE rank above SURFACE_TABLE
                              (hit-test walks Z then reads the table; drag handler enters
                              DRAG_STATE then snapshots geometry from the table). None of
                              the compositor mutexes is ever held across ipc_send / ipc_call.
Compositor invariant (M26):   Shell surfaces (Status Strip, Taskbar, Workspace) are
                              compositor-internal: owner_pid == ProcessId(10), channel ==
                              COMPOSITOR_CHANNEL — M25's is_self_channel suppression keeps
                              them off the recv ring. Surface::is_shell() is the canonical
                              predicate; surface::is_shell_id is the kernel-side wrapper.
                              Per-client channels: CompositorRequest carries client_channel;
                              effective_channel(client, service) routes events back to the
                              right endpoint. ProcessId(11) is reserved for the test-app.
                              surface_attach_buffer walks Created → Configured → Active
                              explicitly (each step gated by can_transition_to per protocol).
                              COMPOSITOR_PRESENT_ENABLED is still false at end of M26 — a
                              pre-existing M24 race produces intermittent crashes; see
                              docs/knowledge/lessons/2026-05-07-cl-phase-7-m26-step-28-shell-
                              attach-corruption.md for investigation notes.
Dispatch bookkeeping (1b):    tripwire::note_dispatch runs at the 4 CURRENT_THREAD commit sites
                              (enter_scheduler, schedule, try_direct_switch, try_reply_switch),
                              right after the write, THREAD_TABLE held, IRQs masked. It bumps
                              the per-CPU switch generation (SWITCH_GEN[MPIDR cpu]) and writes
                              CURRENT_TID, the lock-free CURRENT_THREAD mirror (TID_NONE = none).
                              CURRENT_TID is written only there, under THREAD_TABLE, so it
                              equals CURRENT_THREAD while THREAD_TABLE is held.
IRQ-class locks (1b):         THREAD_TABLE, CURRENT_THREAD[N], RUN_QUEUES[N], WAKEUP_ERRORS,
                              TIMEOUT_QUEUE, NOTIFY_DEADLINES, NOTIFICATION_TABLE and BOOT_LOG
                              (8 statics) are sync::IrqSpinLock (detect-only): spin::Mutex
                              exclusion, word = owner stamp (cpu, SWITCH_GEN). A lock() by the
                              holder's own stream panics "lock re-entry:" (in main it would spin
                              forever); other contention only counts (tripwire lk* keys).
                              PROCESS_WAITERS stays a plain spin::Mutex outside the set; the
                              heartbeat scan only try_locks it, alone. In
                              deadlock-prevention.md §3.3 PROCESS_WAITERS is position 2, so THREAD_TABLE
                              (3), SERVICE_MANAGER (4), SHARED_REGION_TABLE (5), NOTIFICATION_TABLE (6)
                              and CHANNEL_TABLE (7) moved down by one; TIMEOUT_QUEUE (8),
                              REPLY_SLOTS (9), WAKEUP_ERRORS (10), BLOCK_ENGINE (11), VIRTIO_BLK (12)
                              and AUDIT_RING (13) keep their numbers.
```

---

## Phase Doc Generation Workflow

When generating a phase doc for Phase N:

1. **READ** in order:
   - `docs/project/development-plan.md` §8 — phase name, duration, deliverable
   - Architecture docs for the subsystems this phase implements (use `docs/project/doc-map.md` to locate them)
   - The previous phase doc — for milestone numbering continuity and "Unlocks" field

2. **STRUCTURE** (match established Phase 04/05 conventions):
   - Header: `# Phase N: <Name>`
   - Metadata block, `-----` separators between all sections
   - `## Objective`, `## Architecture References` (relative links), `## Milestones` (numbering context + summary table)
   - `## Milestone N — <Name> (timeframe)` with italic `*Goal:*` line, `### Step N:` subsections
   - Each Step: What, Tasks (checkboxes), Note (if needed), Key reference, Acceptance criteria
   - `-----` between every step and between milestones
   - `## Decision Points`, `## Phase Completion Criteria`

3. **CONVENTIONS**:
   - Never duplicate architecture content — reference it
   - Acceptance criteria must be mechanical (run command → see output)
   - Each phase has 3+ milestones (variable, no upper limit)
   - Step numbering: continuous across milestones within a phase (variable count per milestone), resets to 1 each new Phase
   - Milestone numbering: continuous across all phases (M16, M17, M18, M19...)
   - Duration must match `development-plan.md`
   - Full details in `/generate-phase-doc` skill

---

## Workspace Layout

Cargo workspace, four members (`tools` is host-only and not a default member). Run `ls kernel/src` for current per-file breakdown.

```text
aios/
├── Cargo.toml            workspace root (resolver = "2"; members: kernel, shared, uefi-stub, tools; default: kernel, shared)
├── rust-toolchain.toml   pinned nightly (aarch64-unknown-none + aarch64-unknown-uefi)
├── justfile              build / build-stub / disk / run* / soak / check / test / tools / docs-check / brief / checkpoint / clean
├── .claude/
│   ├── CLAUDE.md         project memory (this file; Claude Code loads it like a root CLAUDE.md)
│   ├── agents/           kernel-dev, worker, doc-writer, simplifier, verifier, code-reviewer,
│   │                     doc-auditor, skeptic (models and effort: the Agents table below)
│   ├── hooks/            git-push-guard.py (PreToolUse: Bash, Monitor, Agent, EnterWorktree),
│   │                     setup-dev-env.sh (SessionStart), aios (shim for the tools binary; runs the
│   │                     aios hook registrations: path-guard, route-shadow, repeat-error,
│   │                     route-outcome), tests/; settings.json also holds the Fable plan gate
│   ├── rules/            01-code-conventions … 11-teams (auto-loaded)
│   ├── skills/           generate-phase-doc, implement-phase, review-pr-comments, verify-phase,
│   │                     write-arch-doc, audit-loop, merge-and-cleanup,
│   │                     justin:start, justin:brief, justin:doctor, justin:pause, justin:team,
│   │                     justin:review
│   │                     (justin:* = skills-dir plugin in skills/justin/, loaded as justin@skills-dir)
│   └── workflows/        audit-loop.js (one audit round; run by /audit-loop)
├── kernel/src/           bare-metal aarch64 kernel (no_std, no_main)
│   ├── arch/aarch64/     boot.S, daif, exceptions, gic, timer, mmu, psci, trap, uart, linker.ld
│   ├── platform/         Platform trait + per-board (qemu)
│   ├── mm/               buddy / slab / pools / page tables / kmap / kaslr / asid / tlb / heap / uspace
│   ├── sched/            scheduler, run queues, load balancer
│   ├── ipc/              channels, direct switch, shmem, notify, select, timeouts
│   ├── cap/              capability tokens & table
│   ├── task/             Thread, Process, ResourceLimits
│   ├── service/          service manager + audit ring
│   ├── syscall/          syscall dispatch (SVC #0)
│   ├── drivers/          virtio_common + virtio_blk / virtio_gpu / virtio_input
│   ├── input/            event translation, polling thread, INPUT_QUEUE
│   ├── gpu/              GPU Service, boot log text rendering
│   ├── compositor/       Compositor service, surface lifecycle, decorations,
│   │                     hit-test/cursor, focus, input routing + IPC dispatch,
│   │                     window move/resize, system hotkeys, shell surfaces
│   │                     (M25 adds window/cursor/focus/input_route/hotkey/text;
│   │                     M26 adds shell/{status_strip,taskbar,workspace} +
│   │                     test_app.rs — first kernel-mode IPC client)
│   ├── storage/          BlockEngine, WAL, MemTable, object/version stores, crypto, posix bridge, budget
│   ├── observability/    structured log, metrics, trace (feature-gated), tripwire (crash-fix 1b counters)
│   ├── sync/             IrqSpinLock (detect-only lock of the 9 IRQ-shared statics),
│   │                     selftest (tripwire-selftest feature, off by default)
│   └── (top-level)       main.rs, boot_phase, dtb, smp, framebuffer, bench
├── shared/src/           types crossing kernel/stub boundary (no_std)
│   ├── (top-level)       boot, cap, ipc, sched, memory, storage, gpu, input, compositor, syscall,
│   │                     kaslr, cache, observability, collections, lock, tripwire, gic, font, lib
│   └── kits/             Kit traits: memory, capability, ipc, storage, compute
├── uefi-stub/src/        UEFI stub: BootInfo assembly, ELF loader, I/D cache sync, ExitBootServices, kernel jump
├── tools/                host-only std crate aios-tools, binary aios (`just tools`):
│                         src/cmd/docs_check/ (docs drift checker), src/cmd/hook/ (Claude Code hook
│                         programs: repeat-error, path-guard, route-shadow, route-outcome),
│                         src/cmd/soak/ (boot soak harness, just soak: classify, tripwire, stats,
│                         interleave --arm (2-4 checkouts; CI: soak-matrix.yml), pair report),
│                         src/cmd/brief/ (aios brief: the session brief), src/cmd/checkpoint/
│                         (aios checkpoint: WIP commit + push of a claude/* branch, secret scan),
│                         src/cmd/loop/ (module pr_loop; aios loop review: read-only PR review,
│                         three lenses + verify, advisory merge verdict, the Option-A gate),
│                         src/inputs.rs (the aios binary's inputs: shim freshness and the gate),
│                         src/gh.rs (read-only gh runner), src/git.rs, src/merge_ready.rs (verdict),
│                         tests/ (goldens, fixtures); depends on shared/ (tripwire key catalogue)
├── scripts/              agent/ (qemu-lock.sh: the host QEMU lock; loop-config.json and
│                         prompts/*.md: aios loop's config and stage prompts),
│                         docs/baseline.json (accepted docs drift)
└── docs/                 architecture, phase, knowledge docs
```

---

## Team & Agent Architecture

Two attended lead sessions split by domain, `team-build` (harness, tools, CI, features) and `team-fix` (boot-crash fix, kernel bugs, capability lifetime), each launched as `AIOS_TEAM=<team> claude -n <team> --model opus`; or one solo session. The lead is the session, never an agent. Every agent is a subagent; Claude Code teammates are not used. Writers and the verifier work in their own temporary worktree (`isolation: "worktree"`), reset to the branch tip; the lead fast-forwards the branch worktree to their commits, after a Fable review for kernel-dev, and runs the simplifier once per PR before the audit. Reviewers run read-only in the main checkout. Only the verifier starts QEMU. Rules: `.claude/rules/11-teams.md`. Protocol: `docs/project/agent-loop.md` (Teams). Model routing: `docs/knowledge/decisions/2026-10-06-jl-model-routing-hooks.md`.

**Agents** (defined in `.claude/agents/`):

| Agent | Model / effort | Role | Spawned by |
| --- | --- | --- | --- |
| `kernel-dev` | opus / high | Writes kernel/, shared/, uefi-stub/ code from a branch's tip; the lead's Fable review (code-reviewer) approves each range before the fast-forward | a lead (`isolation: "worktree"`) |
| `worker` | sonnet / high | Writes tools/, scripts/, CI, harness files and docs/ work from a branch's tip; path-guard keeps it out of kernel code | a lead (`isolation: "worktree"`) |
| `doc-writer` | opus / high | Writes phase docs, architecture docs and ADR amendments | a lead (`isolation: "worktree"`) |
| `simplifier` | opus / high | Simplifies the code a PR changed without changing behaviour, over the PR's whole range; never boots QEMU, and reports kernel byte changes so the lead runs a gate boot | a lead (`isolation: "worktree"`), once per PR before `/audit-loop` |
| `verifier` | sonnet / medium | The only QEMU booter: gate boots, rate and A/B soaks, objdump/EL, under the host lock | a lead (`isolation: "worktree"`) |
| `code-reviewer` | fable / high | Read-only: rules, bugs and diagnose lenses; its plan lens drives the Fable plan gate | audit-loop lens; a lead for each kernel-dev range and for diagnose |
| `doc-auditor` | sonnet / medium | Read-only: docs accuracy, format, leftovers | audit-loop lens |
| `skeptic` | sonnet / medium | Read-only: confirms or refutes one finding | audit-loop; a lead before filing an issue |

`CLAUDE_CODE_EFFORT_LEVEL` stays unset (it overrides every agent's effort); the leads' effort is `effortLevel: "high"` in `.claude/settings.json`.

**Skills** (defined in `.claude/skills/`):

| Skill | Trigger | Purpose |
| --- | --- | --- |
| `/justin:start` | Session start (user only) | Runs `/justin:brief`, then proposes one next action |
| `/justin:brief` | Where the project stands | Deterministic brief (`aios brief`): git, PRs + merge-ready, CI, soak, handoff, needs-human, next step, docs drift |
| `/justin:doctor` | Docs/harness health check | Drift report from `just docs-check --all`, grouped by who fixes it; read-only (bare `/doctor` is Claude Code's own) |
| `/justin:pause` | Before a break or `/clear` (user only) | Writes this session's `.remember/handoff-<key>.md` (`team-build`, `team-fix` or `solo-<name>`), then the WIP checkpoint (`aios checkpoint`) |
| `/justin:team <build\|fix>` | Team mode, in each lead (user only) | Makes the session the team-build or team-fix lead: checks the session, restores state from its handoff file and team labels, greets the peer, runs the loop |
| `/justin:review <PR...>` | Review of a named PR, before `/review-pr-comments` | Read-only `aios loop review` in the background: three review lenses and a verify stage per PR, a findings report and an advisory merge verdict; writes nothing to GitHub or git |
| `/implement-phase N` | Phase implementation request | Full phase implementation workflow |
| `/generate-phase-doc N` | Phase doc request | Generates phase doc from arch docs |
| `/verify-phase N` | After implementation | Runs all quality gates |
| `/audit-loop` | Before `gh pr ready` | Rule 02 audit: workflow rounds of read-only lenses and skeptics; confirmed in-diff findings fixed by a writer; stop after 4 rounds or 2 incomplete |
| `/review-pr-comments` | After PR creation | Wait for reviewer comments, fix, reply, resolve |
| `/write-arch-doc <topic-or-path>` | Architecture doc request | Interactive create/update architecture docs with research |
| `/merge-and-cleanup [PR]` | User only, after PR approval | Preserve soak results, squash merge, delete branch, remove worktree, update main, install a changed toolchain, tell the other lead; refuses gated PRs and quiet soaks. Agents never merge or push to `main`; they hand off (rule 03) |

**Runbook**: [docs/project/agent-loop.md](../docs/project/agent-loop.md) — current autonomy stage, the `/justin:*` session skills, pause/resume, where state lives, merge policy, staged rollout.

**Document Lifecycle**: All doc changes go to `claude/*` branches with PRs. `/audit-loop` runs before the PR is marked ready (docs mode for doc-only branches).

**Existing skills reused** (not recreated):

- `superpowers:writing-plans`, `superpowers:verification-before-completion`
- `pr-review-toolkit:review-pr`
