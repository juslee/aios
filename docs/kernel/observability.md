# AIOS Kernel Observability

## Deep Technical Architecture

**Parent document:** [architecture.md](../project/architecture.md)
**Related:** [model.md](../security/model.md) — Provenance recording (§2.7), behavioral baselines (§2.3 Layer 3), [inspector.md](../applications/inspector.md) — Security dashboard (consumer), [subsystem-framework.md](../platform/subsystem-framework.md) — Per-subsystem audit spaces (§7), [reclamation.md](./memory/reclamation.md) — MemoryPressure (§8.1), [ipc.md](./ipc.md) — AuditLog syscall, [scheduler.md](./scheduler.md) — Scheduling classes

-----

## 1. Overview

The kernel needs to answer two fundamentally different questions about itself. The first is a security question: "What did agent X do, and was it authorized?" The second is an operational question: "Why is the scheduler stalling on core 2, and how many pages did the buddy allocator split in the last second?"

The security question is answered by the **provenance system** — a tamper-evident Merkle chain of agent actions, designed in [model.md](../security/model.md) §2.7 and consumed by the [Inspector](../applications/inspector.md). The operational question has no answer today. The kernel uses `println!()` to a PL011 UART with informal `[boot]` and `[mm]` prefixes. There are no log levels, no structured format, no metric counters, no trace points. Once the scheduler is running across four cores, interleaved `println!()` output is unreadable, and there is no way to measure IPC latency, context switch frequency, or memory pressure trends.

This document specifies the kernel's **operational observability** infrastructure — the producer side that generates structured telemetry for debugging, performance analysis, and health monitoring. It covers three pillars:

1. **Structured Logging** — Leveled, subsystem-tagged log entries in per-core ring buffers, replacing `println!()`
2. **Metric Counters** — Per-core sharded atomic counters, gauges, and histograms for quantitative measurement
3. **Trace Points** — Compile-time switchable binary event records for high-frequency scheduler/IPC/memory instrumentation

### 1.1 Relationship to Security Observability

```mermaid
graph TD
    subgraph Consumers
        Inspector["Inspector<br/>(Phase 18)"]
        AIRS["AIRS<br/>(Phase 10)"]
        UART["UART Console<br/>(Phase 3)"]
    end

    subgraph Access["Access Layer"]
        AuditRead["AuditRead(Scope::All)<br/>AuditRead(Scope::Operational) — Phase 18"]
        InfoPage["KernelInfoPage (shared memory) — Phase 3"]
        Drain["UART drain"]
    end

    subgraph SecProd["Security Producers (security.md)"]
        Provenance["ProvenanceRecord"]
        Behavioral["BehavioralBaseline"]
        AuditRec["AuditRecord"]
        SecNote["Merkle chain, agent actions"]
    end

    subgraph OpsProd["Operational Producers (this doc)"]
        LogRing["LogRing"]
        Metrics["KernelMetrics"]
        TraceRing["TraceRing"]
        Health["HealthRegistry"]
        OpsNote["Ring buffers, atomic counters"]
    end

    Inspector --> AuditRead
    AIRS --> AuditRead
    Inspector --> InfoPage
    UART --> Drain

    AuditRead --> Provenance
    AuditRead --> Behavioral
    AuditRead --> AuditRec
    AuditRead --> LogRing
    InfoPage --> Metrics
    InfoPage --> Health
    Drain --> LogRing

    style SecProd fill:#f9f0ff,stroke:#9b59b6
    style OpsProd fill:#f0f9ff,stroke:#3498db
    style Access fill:#fdf6e3,stroke:#b58900
```

### 1.2 Scope Exclusions

This document does **not** cover:

- **Agent-action provenance** — The `ProvenanceRecord` Merkle chain that records "agent X read space Y" is specified in [model.md](../security/model.md) §2.7. That is a security audit system with cryptographic integrity guarantees. Operational logs do not go into the Merkle chain.
- **Per-subsystem hardware audit events** — The `AuditRecord` trait and per-subsystem audit spaces (`system/audit/network/`, `system/audit/audio/`, etc.) are specified in [subsystem-framework.md](../platform/subsystem-framework.md) §7. Those record hardware access for user-facing transparency.
- **Behavioral baselines and anomaly detection** — The `BehavioralBaseline` and `AnomalyType` system is specified in [model.md](../security/model.md) §2.3 (Layer 3). That system uses statistical analysis of agent behavior patterns.
- **Inspector UI/UX** — The Inspector dashboard layout, views, and refresh rates are specified in [inspector.md](../applications/inspector.md).

This document specifies the **kernel-internal instrumentation primitives** that these higher-level systems may consume, but the two streams (security provenance and operational telemetry) remain architecturally separate.

-----

## 2. Structured Logging

### 2.1 Problem

The current `println!()` macro in [uart.rs](../../kernel/src/arch/aarch64/uart.rs) writes directly to the PL011 UART, byte by byte, without any locking (UART locking is deferred — spinlocks are unsafe on Phase 1 Non-Cacheable memory). This has three problems:

1. **No filtering** — Every message goes to the UART at UART speed (115200 baud = ~11.5 KB/s). A burst of debug output during memory init blocks the boot sequence for hundreds of milliseconds.
2. **No structure** — Messages are free-form strings. The `[boot]` and `[mm]` prefixes are conventions, not enforced tags. There is no way to filter by subsystem or severity programmatically.
3. **No SMP safety** — Under multi-core execution, unlocked byte-by-byte writes from different cores interleave at the character level, producing garbled output. The Phase 1 turn-based protocol (`PRINT_TURN` in [smp.rs](../../kernel/src/smp.rs)) solved this for boot, but it serializes all cores — unacceptable for a running system.

### 2.2 Log Levels

```rust
/// Log severity levels, ordered from most to least verbose.
/// Compile-time filtering: levels below the configured minimum are
/// eliminated entirely by the compiler (zero cost when disabled).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    /// High-frequency instrumentation details. Compiled out in release.
    Trace = 0,
    /// Developer-facing diagnostic information.
    Debug = 1,
    /// Normal operational events: boot progress, subsystem initialization.
    Info  = 2,
    /// Unexpected but non-fatal conditions.
    Warn  = 3,
    /// Failures requiring attention.
    Error = 4,
    /// Unrecoverable conditions (precedes panic or halt).
    Fatal = 5,
}
```

The minimum log level is set at compile time via Cargo features. The default for debug builds is `Debug`; for release builds, `Info`. `Trace`-level logging is only available in debug builds and is intended for short-lived instrumentation during development.

### 2.3 Subsystem Tags

```rust
/// Subsystem tag identifying the origin of a log entry.
/// Fixed set — adding a new subsystem requires a kernel change.
/// Matches the informal [boot], [mm] prefixes already used in println!() calls.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subsystem {
    Boot    = 0,   // Boot sequence, phase transitions
    Mm      = 1,   // Memory management: buddy, slab, pools, pgtable
    Sched   = 2,   // Scheduler: context switch, runqueue, migration
    Ipc     = 3,   // IPC: channels, messages, capability checks
    Cap     = 4,   // Capability manager: grant, revoke, validate
    Irq     = 5,   // Interrupt handling: GIC, IRQ dispatch
    Timer   = 6,   // ARM Generic Timer: tick, deadline, sleep
    Uart    = 7,   // UART driver: init, drain, errors
    Gic     = 8,   // GICv3: distributor, redistributor, config
    Mmu     = 9,   // MMU: page table ops, TLB flush, ASID
    Smp     = 10,  // SMP: core bringup, PSCI, secondary init
    Storage = 11,  // Block engine: WAL, LSM, compaction (Phase 4+)
    Audit   = 12,  // Audit subsystem: provenance, export
}

impl Subsystem {
    pub const COUNT: usize = 13;
}
```

### 2.4 Log Entry Format

```rust
/// A single log entry in the kernel ring buffer.
/// Fixed 64 bytes — one per cache line on Cortex-A72.
/// No heap allocation: usable before and after heap init.
#[repr(C)]
pub struct LogEntry {
    /// Monotonic timestamp from CNTVCT_EL0 (timer ticks, not wall clock).
    /// Resolution depends on CNTFRQ_EL0 (e.g., ~16 ns at 62.5 MHz on QEMU).
    pub timestamp: u64,          // 8 bytes
    /// CPU core that produced this entry (0-based).
    pub core_id: u8,             // 1 byte
    /// Log severity level.
    pub level: LogLevel,         // 1 byte
    /// Originating subsystem.
    pub subsystem: Subsystem,    // 1 byte
    /// Flags: bit 0 = continued (the next entry of the same ring continues
    /// this message); bit 1 = continuation (this entry continues the
    /// message of the entry before it).
    pub flags: u8,               // 1 byte
    /// Length of valid bytes in `message` (0..=48).
    pub msg_len: u8,             // 1 byte
    /// Reserved for future use.
    pub _reserved: [u8; 3],      // 3 bytes
    /// Inline message buffer. A message longer than 48 bytes continues in a
    /// second entry (bits 0 and 1 of `flags`).
    /// UTF-8 encoded. Not null-terminated.
    pub message: [u8; 48],       // 48 bytes
}                                // Total: 64 bytes

const _: () = assert!(core::mem::size_of::<LogEntry>() == 64);
```

The 48-byte inline message covers most kernel log messages. A typical line like `"Pool init: 32768 pages in Kernel"` is 32 bytes. A longer message takes two entries, 96 bytes of message in all:

- The **head** entry has flags bit 0 set and holds the first 48 bytes. The **continuation** entry, the next entry of the same ring, has bit 1 set, holds the rest, and repeats the head's timestamp, core, level and subsystem.
- Each part ends on a UTF-8 character boundary. A character that would straddle byte 48 moves whole into the continuation, so the head can hold fewer than 48 bytes.
- A message longer than two entries keeps the first 95 bytes or fewer (again cut on a character boundary) and ends with `~`, which marks the dropped text.

The splitting and joining logic is host-tested in `shared/src/observability.rs`: `LogMessageBuf` formats a message and builds its entries, and `next_log_line` joins them again on the drain side (§2.7).

### 2.5 Per-Core Ring Buffer

```rust
/// Lock-free per-core log ring buffer.
///
/// One instance per CPU core, indexed by core ID. The owning core is the
/// sole producer (writes to `head`), with IRQs masked for the whole push.
/// The UART drain function is the sole consumer (reads from `tail`). This
/// single-producer/single-consumer design requires no locks or atomic RMW —
/// only Release/Acquire ordering.
pub struct LogRing {
    /// Fixed-size entry array. Power-of-2 count for efficient masking.
    entries: [LogEntry; 256],       // 256 * 64 = 16 KiB per core
    /// Next write position (producer, owning core only).
    head: AtomicU32,
    /// Next read position (consumer, drain task only).
    tail: AtomicU32,
    /// Messages dropped because the ring was full (producer only).
    dropped: AtomicU32,
    /// Ring position of the latest drop: `head` when it happened (producer only).
    drop_pos: AtomicU32,
    /// `dropped` as of the drain's last report (consumer only).
    dropped_reported: AtomicU32,
}

/// Global log rings, one per core. BSS-allocated (zero-initialized at boot).
/// MAX_CORES (8) * 16 KiB = 128 KiB total — fits comfortably in the kernel BSS.
static LOG_RINGS: [LogRing; MAX_CORES] = [const { LogRing::INIT }; MAX_CORES];
```

When the ring has no room for a new message (one entry, or two for a head and its continuation), the new message is **dropped**, counted in `dropped`, and its position (the current `head`) kept in `drop_pos`; the entries already in the ring are kept. Log loss under pressure is preferable to blocking the producer (which could be in an interrupt handler or holding a lock). Dropping rather than overwriting the oldest entries keeps the single-producer/single-consumer split: the producer never writes `tail`, and it never writes a slot a single drain may be reading, because it loads `tail` with Acquire (pairing with the drain's Release store) and writes only slots that drain has finished with. Two overlapping `drain_logs` calls (§2.7) break this: one can store `tail` past a slot the other is still reading, and a push can then tear the entry the slower drain reads. The drain prints the count (§2.7).

`log_impl` formats the message before masking IRQs, in whatever IRQ state its caller has, then masks IRQs (saving and restoring DAIF, so a caller that is already masked stays masked) while it reads the core ID and pushes to that core's ring. Masking keeps the owning core the only producer: an IRQ-context log call on the same core, such as the load balancer's, cannot run in the middle of a push, and the thread cannot migrate between reading the core ID and pushing. A head entry and its continuation are written first and then published together by one Release store of `head`, so the drain sees both or neither, and a full ring drops the whole message, never half of it.

### 2.6 Logging Macros

```rust
/// Primary structured logging macro. Replaces println!() throughout the kernel.
///
/// Usage: klog!(Info, Mm, "Pool init: {} pages in {:?}", count, pool);
///
/// Entries below the compile-time minimum level are eliminated entirely.
/// At runtime, the entry is written to the current core's LogRing.
macro_rules! klog {
    ($level:ident, $subsys:ident, $($arg:tt)*) => {{
        const _LEVEL: $crate::observability::LogLevel = $crate::observability::LogLevel::$level;
        if _LEVEL >= $crate::observability::MIN_LOG_LEVEL {
            $crate::observability::log_impl(
                _LEVEL,
                $crate::observability::Subsystem::$subsys,
                format_args!($($arg)*),
            );
        }
    }};
}

/// Convenience macros:
macro_rules! kinfo  { ($subsys:ident, $($arg:tt)*) => { klog!(Info,  $subsys, $($arg)*) }; }
macro_rules! kwarn  { ($subsys:ident, $($arg:tt)*) => { klog!(Warn,  $subsys, $($arg)*) }; }
macro_rules! kerror { ($subsys:ident, $($arg:tt)*) => { klog!(Error, $subsys, $($arg)*) }; }
macro_rules! kdebug { ($subsys:ident, $($arg:tt)*) => { klog!(Debug, $subsys, $($arg)*) }; }
macro_rules! ktrace { ($subsys:ident, $($arg:tt)*) => { klog!(Trace, $subsys, $($arg)*) }; }
```

### 2.7 UART Drain

A drain function, called from the CPU 0 timer tick handler (every 4th 1 ms tick), from the boot sequence, from the scheduler's `pc=0` check before it panics (on any CPU), and from the panic handler on CPU 0 (a bounded loop that empties the rings, skipped when CPU 0 was already inside a drain), reads all per-core rings and writes formatted entries to the UART:

```text
[   0.003142] [0] INFO  Mm   Pool init: 32768 pages in Kernel
[   0.003287] [0] INFO  Mm   Pool init: 458752 pages in User
[   0.004501] [1] INFO  Smp  Core 1 online
[   0.004512] [2] INFO  Smp  Core 2 online
[   0.005001] [0] WARN  Mm   Slab OOM for size class 2048
```

The format is: `[seconds.micros] [core] LEVEL Subsys Message`. The timestamp is converted from CNTVCT_EL0 ticks to seconds using the timer frequency (62.5 MHz on QEMU).

The drain joins a head entry with its continuation into one line. The producer never splits a pair, but a second drain call popping the same ring at the same time can take part of one (`drain_logs` has callers besides the CPU 0 timer tick, listed above). If the entry after a head is not its continuation (same timestamp and core, bit 1 set), the drain prints the head followed by `~<lost>` and then prints the other entry on its own. A continuation read without its head prints as `<lost>~` followed by its text.

Messages dropped because a ring was full are not lost silently either. The drain prints one `[log] core N: K messages dropped (ring full)` line where the loss happened: when its read position in the ring reaches `drop_pos`, after the entries logged before the drop and before those logged after it. The report line has no timestamp of its own; its place in the log gives the gap. If a ring drops messages at more than one position before the drain reaches the first, the one report comes at the latest position and counts them all.

One drain call prints up to 16 lines (`DRAIN_BATCH_SIZE`; a joined pair counts as one line), plus one dropped-messages line per ring whose drop position it reaches, and then stops once no entry is pending. An entry popped while looking for a missing continuation cannot be put back, so the call prints it even past the limit, usually as one more line. When that pending entry is itself a head whose continuation is also missing, printing it pops another entry, so while drains overlap each such head can add one more line, up to what the ring holds. The limit on lines per call bounds how long the CPU 0 timer tick spends draining; a full batch still runs well past one 1 ms tick at 115200 baud (see `timer.rs`). The UART itself has no lock.

### 2.8 Early Boot Fallback

During early boot — before per-core rings are initialized, before the timer is running — `klog!()` falls back to direct synchronous UART write, identical to today's `println!()` behavior. The `boot_phase` check (before `HeapReady` or a dedicated `LogRingsReady` phase) gates this. Once rings are initialized (after BSS is zeroed and core ID is known), all logging goes through the ring buffer path.

This ensures the logging infrastructure is available from the very first line of `kernel_main`, with zero behavior change for early boot diagnostics.

-----

## 3. Metric Counters

### 3.1 Problem

The kernel currently has on-demand queries — `pool_free_pages()`, `total_free_pages()` in [frame.rs](../../kernel/src/mm/frame.rs) — but no persistent counters. These functions return a point-in-time snapshot. There is no way to answer "how many pages were allocated in the last 10 seconds" or "what is the syscall rate" without adding instrumentation to every call site.

### 3.2 Counter (Monotonic)

```rust
/// A monotonically increasing counter, sharded per core for zero-contention writes.
///
/// Write path (~3 instructions): read MPIDR for core ID, atomic fetch_add on local shard.
/// Read path: sum all shards (relaxed ordering — approximate but non-blocking).
///
/// Per-core sharding eliminates cache-line bouncing. On a 4-core system, each core's
/// shard lives on its own cache line (64-byte aligned), so concurrent increments
/// from different cores never contend.
pub struct Counter {
    shards: [CacheAligned<AtomicU64>; MAX_CORES],
}

/// Cache-line-aligned wrapper to prevent false sharing between cores.
#[repr(align(64))]
pub struct CacheAligned<T>(pub T);

impl Counter {
    /// Increment by 1 on the current core.
    #[inline(always)]
    pub fn inc(&self) {
        let core = current_core_id();
        self.shards[core].0.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment by `n` on the current core.
    #[inline(always)]
    pub fn add(&self, n: u64) {
        let core = current_core_id();
        self.shards[core].0.fetch_add(n, Ordering::Relaxed);
    }

    /// Read the total across all cores. Relaxed ordering: may lag slightly
    /// behind concurrent writes, but is non-blocking and eventually consistent.
    pub fn read(&self) -> u64 {
        self.shards.iter().map(|s| s.0.load(Ordering::Relaxed)).sum()
    }
}
```

### 3.3 Gauge (Point-in-Time)

```rust
/// A point-in-time value that can go up or down.
/// Not sharded — gauges represent a single system-wide value
/// (e.g., "current free pages in kernel pool").
///
/// Writes are infrequent relative to counters (updated on state change,
/// not on every operation), so contention is not a concern.
pub struct Gauge {
    value: AtomicI64,
}

impl Gauge {
    pub fn set(&self, val: i64) { self.value.store(val, Ordering::Relaxed); }
    pub fn get(&self) -> i64 { self.value.load(Ordering::Relaxed) }
    pub fn inc(&self) { self.value.fetch_add(1, Ordering::Relaxed); }
    pub fn dec(&self) { self.value.fetch_sub(1, Ordering::Relaxed); }
}
```

### 3.4 Histogram (Latency Distribution)

```rust
/// Fixed-bucket histogram for latency distributions.
/// Bucket boundaries are defined at compile time. Each bucket is a sharded Counter.
///
/// Used for IPC round-trip time, context switch latency, slab allocation time.
pub struct Histogram<const N: usize> {
    /// Upper bound (inclusive) for each bucket, in nanoseconds.
    /// The final bucket captures everything above buckets[N-2].
    /// Example for IPC: [1_000, 5_000, 10_000, 50_000, 100_000, 500_000, 1_000_000]
    ///                   <1us   <5us   <10us   <50us   <100us   <500us   <1ms    >1ms
    pub buckets: [u64; N],
    /// Per-bucket counters.
    pub counts: [Counter; N],
    /// Sum of all observed values, for computing mean.
    pub sum: Counter,
    /// Total observation count.
    pub total: Counter,
}

impl<const N: usize> Histogram<N> {
    /// Record an observation in nanoseconds.
    pub fn observe(&self, value_ns: u64) {
        let idx = self.buckets.iter().position(|&b| value_ns <= b).unwrap_or(N - 1);
        self.counts[idx].inc();
        self.sum.add(value_ns);
        self.total.inc();
    }

    /// Compute the mean observation value.
    pub fn mean_ns(&self) -> u64 {
        let total = self.total.read();
        if total == 0 { 0 } else { self.sum.read() / total }
    }
}
```

### 3.5 Kernel Metrics Registry

All kernel metrics are statically allocated in BSS. No heap, no registration, no dynamic dispatch. The compiler eliminates unused metrics entirely when the feature is disabled.

```rust
/// Central metrics registry. BSS-allocated, zero-initialized, always available.
/// Feature-gated: cfg(feature = "kernel-metrics"). When disabled, all types
/// become zero-sized and all methods are no-ops (zero runtime cost).
pub struct KernelMetrics {
    // ── Memory ──────────────────────────────────────────────────────────
    pub mm_page_alloc:       Counter,  // Pages allocated (any pool)
    pub mm_page_free:        Counter,  // Pages freed (any pool)
    pub mm_slab_alloc:       Counter,  // Slab allocations
    pub mm_slab_free:        Counter,  // Slab frees
    pub mm_slab_oom:         Counter,  // Slab allocation failures (OOM)
    pub mm_buddy_split:      Counter,  // Buddy block splits (order reduction)
    pub mm_buddy_coalesce:   Counter,  // Buddy block coalesces (order increase)
    pub mm_free_pages:       Gauge,    // Current free pages (all pools)
    pub mm_kernel_free:      Gauge,    // Current free pages (kernel pool)
    pub mm_user_free:        Gauge,    // Current free pages (user pool)

    // ── Scheduler (Phase 3) ─────────────────────────────────────────────
    pub sched_context_switch:    Counter,
    pub sched_switch_latency_ns: Histogram<8>,  // Context switch time
    pub sched_runqueue_depth:    [Gauge; MAX_CORES],  // Per-core runqueue length
    pub sched_idle_ticks:        Counter,  // Timer ticks spent in idle

    // ── IPC (Phase 3) ───────────────────────────────────────────────────
    pub ipc_send:            Counter,  // Messages sent
    pub ipc_recv:            Counter,  // Messages received
    pub ipc_call:            Counter,  // Synchronous call+reply pairs
    pub ipc_direct_switch:   Counter,  // IPC direct switch (bypass scheduler)
    pub ipc_roundtrip_ns:    Histogram<8>,  // Call round-trip latency
    pub ipc_timeout:         Counter,  // IPC operations that timed out
    pub ipc_cap_denied:      Counter,  // IPC denied by capability check

    // ── Shared Memory (Phase 3) ─────────────────────────────────────────
    pub shm_create:          Counter,  // Shared memory regions created
    pub shm_map:             Counter,  // Shared memory mappings established
    pub shm_unmap:           Counter,  // Shared memory unmappings

    // ── Notifications (Phase 3) ─────────────────────────────────────────
    pub notify_create:       Counter,  // Notification objects created
    pub notify_signal:       Counter,  // Notification signals sent
    pub notify_wait:         Counter,  // Notification waits initiated
    pub notify_wake:         Counter,  // Notification wakeups delivered

    // ── Interrupts ──────────────────────────────────────────────────────
    pub irq_total:           Counter,  // Total IRQs handled
    pub irq_timer:           Counter,  // Timer interrupts (PPI 30)
    pub irq_uart:            Counter,  // UART interrupts (SPI 33)
    pub irq_spurious:        Counter,  // Spurious interrupts (no pending IRQ)

    // ── Syscalls (Phase 3) ──────────────────────────────────────────────
    pub syscall_total:       Counter,  // Total syscall entries
    pub syscall_by_nr:       [Counter; MAX_SYSCALLS],  // Per-syscall-number count

    // ── TLB ─────────────────────────────────────────────────────────────
    pub tlb_flush_all:       Counter,  // TLBI VMALLE1IS
    pub tlb_flush_page:      Counter,  // TLBI VAE1IS (single page)
    pub tlb_flush_asid:      Counter,  // TLBI ASIDE1IS (entire ASID)
}

/// Global metrics instance. BSS-allocated.
pub static METRICS: KernelMetrics = KernelMetrics::new();
```

### 3.6 Feature Gating

When `cfg(feature = "kernel-metrics")` is disabled, the `Counter`, `Gauge`, and `Histogram` types become zero-sized structs with no-op methods:

```rust
#[cfg(not(feature = "kernel-metrics"))]
pub struct Counter;

#[cfg(not(feature = "kernel-metrics"))]
impl Counter {
    #[inline(always)]
    pub fn inc(&self) {}
    #[inline(always)]
    pub fn add(&self, _n: u64) {}
    pub fn read(&self) -> u64 { 0 }
}
```

This means every call site — `METRICS.mm_page_alloc.inc()` — compiles to zero instructions when metrics are disabled. The feature is **enabled by default** in all builds. It can be disabled for size-constrained deployments where the ~4 KB BSS overhead matters.

-----

## 4. Trace Points

### 4.1 Problem

Metrics tell you *how much* happened (e.g., 1,000 context switches per second). Trace points tell you *what* happened and *when* (e.g., "core 0 switched from thread 42 to thread 7 at tick 0x1A3F"). This level of detail is essential for debugging scheduler fairness, IPC deadlocks, and memory allocation patterns — but too expensive to leave enabled in production.

Trace points are modeled after Linux ftrace: binary, compact, per-core ring buffers, compile-time switchable. The key difference is simplicity — AIOS has dozens of trace events, not thousands.

### 4.2 Trace Events

```rust
/// Trace event variants. Each carries the minimum data needed to reconstruct
/// the event. Binary format — no string formatting on the hot path.
///
/// All fields use fixed-width integers for deterministic layout.
/// The enum discriminant is u8 (max 256 event types, currently 17).
#[repr(u8)]
pub enum TraceEvent {
    // ── Scheduler ───────────────────────────────────────────────────────
    /// Context switch: prev_tid was running, next_tid is now running.
    SchedSwitch   { prev_tid: u32, next_tid: u32, prev_state: u8 },
    /// Thread wakeup: tid is now runnable, placed on target_core's runqueue.
    SchedWakeup   { tid: u32, target_core: u8 },
    /// Thread migration: tid moved from one core's runqueue to another.
    SchedMigrate  { tid: u32, from_core: u8, to_core: u8 },
    /// Voluntary yield: tid gave up its timeslice.
    SchedYield    { tid: u32 },
    /// Thread blocked: tid is waiting for reason (IPC, mutex, sleep, etc.).
    SchedBlock    { tid: u32, reason: u8 },

    // ── IPC ─────────────────────────────────────────────────────────────
    /// IPC send initiated: message of len bytes to channel.
    IpcSendBegin  { channel: u32, len: u32 },
    /// IPC send completed.
    IpcSendEnd    { channel: u32 },
    /// IPC receive initiated: waiting on channel.
    IpcRecvBegin  { channel: u32 },
    /// IPC receive completed: got len bytes from channel.
    IpcRecvEnd    { channel: u32, len: u32 },
    /// Direct switch: IPC caused immediate context switch from sender to receiver.
    IpcDirectSwitch { from_tid: u32, to_tid: u32 },

    // ── Memory ──────────────────────────────────────────────────────────
    /// Physical page allocated: pool, order, physical address.
    PageAlloc     { pool: u8, order: u8, phys: u64 },
    /// Physical page freed: pool, order, physical address.
    PageFree      { pool: u8, order: u8, phys: u64 },
    /// Slab allocation: size class index, returned pointer (virtual).
    SlabAlloc     { size_class: u8, ptr: u64 },
    /// Slab free: size class index, freed pointer (virtual).
    SlabFree      { size_class: u8, ptr: u64 },
    /// TLB flush: scope (0=page, 1=asid, 2=all).
    TlbFlush      { scope: u8 },

    // ── Interrupts ──────────────────────────────────────────────────────
    /// IRQ handler entered: hardware IRQ number.
    IrqEnter      { irq_num: u16 },
    /// IRQ handler exited: hardware IRQ number.
    IrqExit       { irq_num: u16 },
}
```

### 4.3 Trace Record

```rust
/// Compact trace record: 32 bytes (two per cache line).
///
/// Uses an explicit tag + payload union rather than a Rust enum to guarantee
/// a stable binary layout regardless of compiler enum layout decisions.
#[repr(C)]
pub struct TraceRecord {
    /// Monotonic timestamp from CNTVCT_EL0 (same timebase as LogEntry).
    pub timestamp: u64,          // 8 bytes
    /// Core that produced this record.
    pub core_id: u8,             // 1 byte
    /// Event type discriminant (TraceEvent variant as u8).
    pub event_tag: u8,           // 1 byte
    /// Event payload (largest variant: 2×u32 + u8 = 9 bytes; padded to 14).
    pub event_data: [u8; 14],    // 14 bytes
    /// Reserved.
    pub _pad: [u8; 8],           // 8 bytes
}                                // Total: 32 bytes

const _: () = assert!(core::mem::size_of::<TraceRecord>() == 32);
```

### 4.4 Per-Core Trace Ring

```rust
/// Per-core trace ring buffer. Larger than the log ring because trace events
/// fire at much higher frequency (every context switch, every page alloc).
///
/// 4096 entries * 32 bytes = 128 KiB per core.
/// MAX_CORES (8) * 128 KiB = 1 MiB total.
///
/// At 1,000 context switches/sec + 500 page allocs/sec, this holds ~2.7 seconds
/// of trace history per core — sufficient for post-mortem debugging.
pub struct TraceRing {
    entries: [TraceRecord; 4096],
    head: AtomicU32,
    tail: AtomicU32,
}

static TRACE_RINGS: [TraceRing; MAX_CORES] = [const { TraceRing::INIT }; MAX_CORES];
```

### 4.5 Trace Point Macro

```rust
/// Emit a trace event. Compiles to nothing when the `kernel-tracing` feature
/// is disabled (off by default in release builds).
///
/// Usage:
///   trace_point!(TraceEvent::SchedSwitch {
///       prev_tid: prev.tid(),
///       next_tid: next.tid(),
///       prev_state: prev.state() as u8,
///   });
macro_rules! trace_point {
    ($event:expr) => {
        #[cfg(feature = "kernel-tracing")]
        {
            $crate::observability::trace::record($event);
        }
    };
}
```

The `record()` function reads `CNTVCT_EL0` for the timestamp, gets the current core ID from `MPIDR_EL1`, constructs a `TraceRecord`, and writes it to the core's `TraceRing`. Total overhead when enabled: ~20 ns per trace point (one timer read, one ring buffer write).

### 4.6 Trace Export

Trace data is consumed through two paths:

1. **GDB scripting** — A GDB Python script reads the `TRACE_RINGS` symbol from a connected QEMU instance and renders the trace as a timeline. This is the primary debugging workflow during development.
2. **KernelInfoPage extension (Phase 18)** — A snapshot of recent trace events can be exported through the shared memory page for Inspector visualization.

Trace data is **not** exported to UART — the volume would overwhelm the serial link. The ring buffer is designed for post-mortem analysis: when something goes wrong, attach GDB and read the last N events.

-----

## 5. Health Signals

### 5.1 Problem

The kernel has one health signal today: `MemoryPressure` in [shared/src/memory.rs](../../shared/src/memory.rs), a 4-level enum (`Normal`/`Low`/`Critical`/`Oom`) computed from the user pool's free page ratio. This works well for memory, but every subsystem needs its own health indicator — the scheduler needs to report runqueue depth pressure, the IPC system needs to report channel exhaustion, the storage engine needs to report WAL fullness.

There is no unified pattern for expressing "this subsystem is degraded" or "this subsystem has failed." Each subsystem would need to invent its own ad-hoc signaling, leading to inconsistent APIs and missed health events.

### 5.2 Health Level

```rust
/// Generalized health level for any kernel subsystem.
/// Semantically identical to MemoryPressure but subsystem-agnostic.
///
/// Ordered: Normal < Degraded < Critical < Failed.
/// System-wide health = max(all subsystem health levels).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HealthLevel {
    /// Operating normally within expected parameters.
    Normal   = 0,
    /// Degraded: still functional but approaching limits.
    Degraded = 1,
    /// Critical: at risk of failure, corrective action needed.
    Critical = 2,
    /// Failed: subsystem is non-functional or in an unrecoverable state.
    Failed   = 3,
}
```

### 5.3 Health Registry

```rust
/// Per-subsystem health registry. One atomic HealthLevel per subsystem,
/// BSS-allocated. Updated by subsystem code, read by the export interface.
pub struct HealthRegistry {
    /// One HealthLevel (as u8) per subsystem.
    levels: [AtomicU8; Subsystem::COUNT],
    /// Timestamp of last health change per subsystem.
    last_changed: [AtomicU64; Subsystem::COUNT],
}

impl HealthRegistry {
    /// Update a subsystem's health level.
    /// Called by the subsystem itself (e.g., memory manager after alloc/free).
    pub fn update(&self, subsystem: Subsystem, level: HealthLevel) {
        self.levels[subsystem as usize].store(level as u8, Ordering::Release);
        self.last_changed[subsystem as usize]
            .store(current_ticks(), Ordering::Release);
    }

    /// Read a subsystem's current health level.
    pub fn get(&self, subsystem: Subsystem) -> HealthLevel {
        match self.levels[subsystem as usize].load(Ordering::Acquire) {
            0 => HealthLevel::Normal,
            1 => HealthLevel::Degraded,
            2 => HealthLevel::Critical,
            _ => HealthLevel::Failed,
        }
    }

    /// System-wide health: the worst (highest) level across all subsystems.
    pub fn system_health(&self) -> HealthLevel {
        let max = self.levels.iter()
            .map(|l| l.load(Ordering::Acquire))
            .max()
            .unwrap_or(0);
        match max {
            0 => HealthLevel::Normal,
            1 => HealthLevel::Degraded,
            2 => HealthLevel::Critical,
            _ => HealthLevel::Failed,
        }
    }
}

pub static HEALTH: HealthRegistry = HealthRegistry::new();
```

### 5.4 Per-Subsystem Thresholds

Each subsystem defines its own threshold mapping from quantitative metrics to `HealthLevel`:

| Subsystem | Normal | Degraded | Critical | Failed |
|---|---|---|---|---|
| **Mm** | >20% free pages | 11–20% free | 5–10% free | <5% free (OOM) |
| **Sched** | runqueue < 4× cores | < 8× cores | < 16× cores | deadlock detected |
| **Ipc** | latency < 10 us | < 100 us | < 1 ms | channels exhausted |
| **Storage** | WAL < 50% full | < 80% full | > 80% full | WAL full, writes stalled |
| **Irq** | spurious < 1% | < 5% | < 10% | > 10% spurious |

### 5.5 Relationship to MemoryPressure

The existing `MemoryPressure` enum in `shared/src/memory.rs` remains unchanged — it is part of the shared crate's ABI and crosses the kernel/stub boundary. Inside the kernel, the memory manager updates both `MemoryPressure` (for the frame allocator API) and `HEALTH.update(Subsystem::Mm, ...)` (for the unified health registry). The two use the same thresholds and are always consistent. `MemoryPressure` is the public API; `HealthLevel` is the kernel-internal generalization.

-----

## 6. Export Interface

### 6.1 Design Principle

Operational observability data follows a different path than security audit data:

- **Security provenance** (ProvenanceRecord) goes into a Merkle chain, is cryptographically signed, and is append-only. It records agent-visible actions. High integrity, moderate volume.
- **Operational telemetry** (LogEntry, Counter, Gauge, TraceRecord) goes into per-core ring buffers and a metrics struct. It records kernel-internal events. High volume, no cryptographic requirements.

These two streams share the same **access interface** (`AuditRead` syscall, capability-gated) starting in Phase 18, but they are stored separately. Merging operational logs into the Merkle chain would bloat it by 100× and add no security value — kernel log entries are not agent actions.

### 6.2 UART Drain (Phase 3)

The primary export path during development. The drain function is called from the CPU 0 timer tick handler (every 4th 1 ms tick), from the boot sequence to flush bursts, and from the scheduler's `pc=0` check before it panics (on any CPU). Abridged from `drain_logs` in `kernel/src/observability/mod.rs`:

```rust
/// Drain the per-core log rings to the UART. One call prints
/// DRAIN_BATCH_SIZE (16) lines across all rings, plus entries left pending
/// and dropped-messages lines (§2.7), to bound each call. A head entry and
/// its continuation print as one line.
pub fn drain_logs() {
    let freq = read_cntfrq();
    let mut w = UartWriter;
    let mut drained = 0;
    for (core, ring) in LOG_RINGS.iter().enumerate() {
        // An entry popped while looking for a continuation that was not
        // there. It cannot be put back, so it prints next, even past the limit.
        let mut pending = None;
        while drained < DRAIN_BATCH_SIZE || pending.is_some() {
            // pop_entry prints the `[log] core N: K messages dropped` line
            // first when the read position reaches the ring's drop_pos.
            let Some(line) = next_log_line(&mut pending, || pop_entry(ring, core)) else {
                break;
            };
            let entry = &line.first;
            let (secs, micros) = timestamp_to_secs_micros(entry.timestamp, freq);
            let mut line_storage = [0u8; MAX_LINE_LEN];
            let mut lb = LineBuf::new(&mut line_storage);
            let _ = write!(lb, "[{:4}.{:06}] [{}] {} {} ", secs, micros,
                entry.core_id, entry.level.name(), entry.subsystem.name());
            // Joined text, with `~<lost>` / `<lost>~` for a missing half.
            let _ = line.write_message(&mut lb);
            let line_len = lb.len();
            emit_drained_line(&mut w, &line_storage[..line_len]);
            drained += 1;
        }
    }
}
```

The drain function formats each message (a single entry, or a head entry joined with its continuation) as a human-readable line (see §2.7) and writes it to the UART. Under normal load, the drain keeps up with log production. Under burst load, the ring buffer absorbs the burst and the drain catches up over subsequent ticks; a burst larger than the ring is dropped and counted (§2.5).

### 6.3 Kernel Info Page (Phase 3)

A read-only page mapped into the Inspector's address space, containing a snapshot of metrics and health:

```rust
/// Read-only page exported to userspace via shared memory mapping.
/// Inspector maps this page and reads it without syscalls.
///
/// Updated by the kernel on each timer tick (1 ms). Inspector polls
/// at its UI refresh rate (typically 1 Hz).
///
/// Uses a seqlock pattern for lock-free consistent reads:
/// Reader checks seq is even → reads data → checks seq unchanged.
/// If seq changed, retry. Writer increments seq (odd) → writes → increments seq (even).
#[repr(C)]
pub struct KernelInfoPage {
    /// Validation magic: 0x41494F53_494E464F ("AIOSINFO").
    pub magic: u64,
    /// Sequence counter for seqlock. Odd = update in progress, even = consistent.
    pub seq: AtomicU64,
    /// System uptime in milliseconds.
    pub uptime_ms: u64,
    /// Number of active CPU cores.
    pub core_count: u8,
    /// Per-subsystem health levels (indexed by Subsystem enum).
    /// Sized to 16 for ABI stability — reserves room for future subsystems
    /// beyond the current Subsystem::COUNT (13). Unused slots read as 0 (Normal).
    pub health: [u8; 16],
    /// System-wide health (worst of all subsystems).
    pub system_health: u8,
    /// Reserved alignment padding.
    pub _pad: [u8; 6],

    // ── Metric Snapshots ────────────────────────────────────────────────
    /// Total pages allocated since boot.
    pub mm_page_alloc_total: u64,
    /// Total pages freed since boot.
    pub mm_page_free_total: u64,
    /// Current free pages (all pools).
    pub mm_free_pages: i64,
    /// Current free pages (kernel pool).
    pub mm_kernel_free: i64,
    /// Current free pages (user pool).
    pub mm_user_free: i64,
    /// Total slab allocations since boot.
    pub mm_slab_alloc_total: u64,
    /// Total slab OOMs since boot.
    pub mm_slab_oom_total: u64,
    /// Total context switches since boot.
    pub sched_context_switch_total: u64,
    /// Total IRQs since boot.
    pub irq_total: u64,
    /// Total syscalls since boot.
    pub syscall_total: u64,
    /// Total TLB flushes since boot.
    pub tlb_flush_total: u64,
}
```

The seqlock pattern requires no atomic RMW on the reader side — just two `load(Acquire)` calls bracketing the data read. The writer (kernel timer tick) increments the sequence counter before and after the update. This is the same pattern used in the Linux `vDSO` for `clock_gettime()`.

### 6.4 AuditRead Extension (Phase 18)

The `Scope` enum used by `AuditRead` (see [ipc.md](./ipc.md)) gains an `Operational` variant for metrics access:

```rust
/// Extended from the existing Scope enum in ipc.md.
pub enum Scope {
    /// Read the agent's own provenance records (existing).
    Own,
    /// Read all provenance records (existing, requires AuditRead capability).
    All,
    /// Read operational telemetry: log entries, metric snapshots, health.
    /// New variant. Requires AuditRead capability. Returns data from the
    /// operational ring buffers, not from the provenance Merkle chain.
    Operational,
}
```

This allows Inspector to query both security provenance and operational metrics through the same capability-gated API, while keeping the underlying storage separate.

### 6.5 Tripwire Line (crash-fix step 1b)

The boot-crash fix ([ADR](../knowledge/decisions/2026-09-22-jl-crash-fix-preemption-and-fp.md), step 1b) adds detect-only counters, which the kernel prints to the UART as one-line `[tripwire]` records. The format and the key catalogue are in `shared/src/tripwire.rs`, where host tests pin them; `Key::ALL` is the print order. The kernel runtime (the counter table, the UART printer and the print schedule) is `kernel/src/observability/tripwire.rs`.

```text
[tripwire] v=2 src=hb cpu=0 t=12001 ncpu=4 tick=12001,11890,11875,11902 twc=655500 twn=13 twmax=210312 n=9
```

**Format (schema `v=2`).**

- After `[tripwire]`, every token is `key=value`. The prefix comes first: `v` (the schema version), `src`, `cpu` (the printing CPU), `t` (`TICK_COUNT`) and `ncpu` (the online CPUs). The counter keys follow in `Key::ALL` order, and `n` closes the line.
- Keys are lowercase. Values match `^[0-9,]+$`, except `src` (`hb`, `g1`, `panic` or `exc`). A key with several values prints them comma-separated in index order: per CPU (`ncpu` values), per wake source, per lock class, per scheduler class, per N2 kind or per bad-channel site.
- `n` is the number of `key=value` tokens before it, the prefix included.
- `NonZero` mode omits every key whose values are all 0, except the prefix, `twc`, `twn`, `twmax` and `n`. `Full` mode prints every key.
- A line never contains `[heartbeat]`, `PANIC:` followed by a space, or the uppercase exception fields (`ESR=`, `ELR=`, `EC=0x`, `FAR=`) that the soak classifier matches.
- **Versions.** The per-source and per-lock keys are positional. Appending a key, or an index at the end of a set, changes no earlier value's meaning (a missing key or trailing index reads 0) and needs no bump; deleting or reordering a set entry bumps `SCHEMA_VERSION` (`shared/src/tripwire.rs`). `v=1` (crash-fix step 1b to capability-lifetime step 10) has 16 wake sources (`call`, `reply`, `send`, `selcall`, `selsend`, `selsig`, `sig`, `ndestroy`, `nto`, `nsto`, `pwait`, `to`, `chdestroy`, `pexit`, `cancel`, `selftest`) and 9 lock classes (the per-thread select table's lock between `NOTIFICATION_TABLE` and `BOOT_LOG`). `v=2` (capability-lifetime step 11) deletes the select wake path, with `selcall`, `selsend`, `selsig`, `nsto` and that lock class: 12 sources and 8 lock classes.

**Parser contract: use the last complete line of a log.** A line is complete when its token count equals `n`, and a key missing from a complete line is 0. Most keys count events and never decrease. The gauges (`orphan_now`, `nowaker_now`, `wakefl_now`, `scanhold1`, `scanhold2`, `twmax`) are levels or maxima, and the `*_now` gauges fall when a flag clears. A parser that keeps the last value seen per key across lines is therefore wrong for gauges.

The soak harness (`aios soak`, `tools/src/cmd/soak/tripwire.rs`, [developer-guide.md §5.6](../project/developer-guide.md)) is the consumer. It decodes each line with the catalogue of the line's own version: a `v=2` line with `shared`'s (`Key::ALL` and the index sets, so a new key needs no harness edit), a `v=1` line with a frozen copy of the step-10 catalogue (`tools/src/cmd/soak/schema_v1.rs`: 16 wake sources, 9 lock classes), so the logs of earlier branches and of `main` still decode. It applies the contract per boot: a line counts from its first `[tripwire] ` (another CPU's output can precede it), it is complete when every token after `[tripwire]` is `key=value` and the last is `n=N` with N equal to the number of `key=value` tokens before it (the prefix included, `[tripwire]` itself not), and the last complete line wins (`src=panic` and `src=exc` included); so does the last complete `src=g1` line. `summary.tsv` gets `tw_v`, `tw_src`, `tw_cpu`, `tw_t`, `tw_ncpu`, one `tw_<key>` column per key of the two catalogues joined by name (`v=1`'s order, then keys only `v=2` has; the same list as `Key::ALL` today; the value as printed, `0` for a key the line leaves out), `g1_elrmm`, and the whole lines `g1_line` and `tw_line`. A log with no complete line has `-` in every one of them; a complete line of any version other than 1 and 2 is kept whole in `tw_line`, with its version in `tw_v` and `-` in the decoded columns. The tripwire tables of `summary.md` (per class, and per arm in the pair report) put boots of both versions side by side and join their counters by key name and index name, never by position: `ubrun[cancel]` is one row though `cancel` is source 14 in a `v=1` line and 10 in a `v=2` one, and a name only one version has (`ubrun[selcall]`, `lkph[SELECT_WAITERS]`) has a value in that version's boots only. The `[tripwire-ev]` lock events are counted by `kind` into `ev_ph`, `ev_self`, `ev_self_irq` and `ev_stuck`.

**When lines print.**

| `src` | Mode | When |
|---|---|---|
| `hb` | `NonZero` | Once per `[heartbeat] tick=N` line, before the next heartbeat |
| `g1` | `Full` | Once, after `[bench] === Gate 1 Complete ===` |
| `panic` | `Full` | From the panic handler on the panicking CPU, after the `PANIC:` lines and a `[panic]` line |
| `exc` | `Full` | From the synchronous exception report on the faulting CPU, after its `regs:` and `ctx:` lines |

The `hb` and `g1` lines print from CPU 0's timer IRQ, as the last step of `timer_tick_handler`, after the tick's own work (time slice, IPC timeouts, load balance, `NEED_RESCHED`). The UART has no lock, so a line waits while a thread holds the console: the Gate 1 bench marks it busy from its header to `=== Gate 1 Complete ===`. A line also waits while the thread CPU 0 interrupted holds one of the IRQ-class locks (`sync::held_by_stream(0)`, [deadlock-prevention.md](./deadlock-prevention.md) §3.3), so that the print does not stretch that hold while other CPUs spin on it. After 256 ticks of waiting the line prints anyway, and `hbdefer` counts it. That cap is below the 1000 ticks between heartbeats. At most one line prints per tick, the heartbeat's first.

**Counters.** `CpuCounters` keeps one row of counters per CPU. Only that CPU writes its row, with IRQs masked, using `Relaxed` load and store only (no atomic read-modify-write). A per-CPU key prints each CPU's own row; any other key prints the sum over the rows, or the maximum for a gauge. `tick` counts each CPU's own timer IRQs, while `t` (`TICK_COUNT`) advances on CPU 0 only. Every CPU sets up its own timer PPI at boot (its `[smp]` line's `ppi_ok`, under "SMP lines" below). `ppi_ok=0` alone does not say whether a CPU ticks: a failed `group1` or `enabled` flag (named in the `kerror!`) leaves the CPU without timer IRQs, so its `tick` and `irqsw` read 0, while a failed `wake`, `rwp`, `priority` or `level` flag can leave the PPI firing; the CPU's `tick` column says which. `pcphys` (a single value) counts restores of threads that were switched out on the IRQ path at a physical-alias PC, which CPUs 1–3 run their exception paths at (`vbar_kva=0`).

**Key groups.** `shared/src/tripwire.rs` documents every key; in short:

| Keys | Width | Meaning |
|---|---|---|
| `tick`, `irqsw`, `irqsw0`, `nest`, `insched`, `n4` | per CPU | Timer IRQs; switches committed by `schedule()` on the IRQ return path (`irqsw0`: with no current thread); nested IRQ entries; `schedule()` calls refused by its re-entrancy guard; dispatches on a CPU other than the one read before masking (N4) |
| `elrmm`, `spsrmm` | per CPU | IRQ returns whose ELR_EL1 or SPSR_EL1 differs from the value the stub saved at entry (H1). Since crash-fix step 3 the stub restores both from its `TrapFrame` before `eret`, so `irq_exit` counts mismatches the restore corrected, not ones that escaped. Before step 3, every step-1b boot that runs past about tick 1000 shows one on CPU 0, most likely a harmless swap of the bench threads' `wfe` tail loops after Gate 1 (the crash-fix ADR's 2026-10-09 errata), so a single mismatch is not by itself evidence of harm |
| `rsthold`, `tpidrbad` | per CPU | A `restore_context` while the dispatching stream still held a lock stamped with its own generation; a TPIDR_EL1 that is not MPIDR_EL1 Aff0. Both expected 0 |
| `xdir`, `xrep`, `xnever`, `n1` | 1 | Direct and reply switches to a thread that last ran on another CPU, or never ran; `schedule()` on the IRQ return path leaving its Runnable current thread unqueued (N1) |
| `pcnull`, `pcphys`, `pcother`, `spbad` | 1 | Restore-site checks: a saved PC of 0, in the physical alias of the kernel text, or elsewhere (or misaligned); a saved SP outside the thread's stack |
| `n2` | 4 | `rpre`, `rblk`, `vpre`, `vblk`: wakes that skipped a waiter. `rblk` (reply side) and `vblk` (receive side) mean the waiter is left with no timeout, the N2 lost-wakeup precursor; `rpre`/`vpre` heal when the waiter's timeout fires |
| `latereply`, `misrep`, `ctbusy` | 1 | Reply skips that heal by the caller's timeout, and replies that delivered nothing because the claimed call had ended (its reply slot gone or carrying the caller's next call's `seq`); replies that woke a thread blocked in another wait; wakes whose `clear_timeout` found `TIMEOUT_QUEUE` busy and left a stale entry |
| `ubrun`, `ubrbl`, `ubdead`, `ubnone`, `ubmove` | 12, per wake source | `unblock` outcomes per source (`call`, `reply`, `send`, `sig`, `ndestroy`, `nto`, `pwait`, `to`, `chdestroy`, `pexit`, `cancel`, `selftest`): skipped a Running or Runnable target, reached a Dead target and skipped it (Dead is terminal), found no thread, queued off the target's last CPU. A select is woken by its sources' own wakers: `send` and `call` through a channel's receiver slot, `sig` through its notification record, `nto` at its deadline. `selftest` (index 11; index 15 in `v=1` lines) counts the boot self-tests' deliberate wakes, such as the Dead test's probe of its exited helper (one `ubdead[selftest]` per boot) and the loop tests' wake helper's stale wakes. `ubrun[reply]` (index 1) counts N2 and late replies together; `n2` splits them. Since the wake token (capability-lifetime step 9), `ubrun` and `ubrbl` count only a target whose wait word was Idle, a stale wake outside any armed window |
| `ubtok`, `ubpend` | 12, per wake source | Wake-token outcomes (capability-lifetime step 9): `unblock` found a Running or Runnable target Armed and left it the token, which its `block_current` consumes instead of blocking (`ubtok`), or found a token already pending (`ubpend`). Not skips: `n2` and `latereply` do not count them. The Wake-token self-test adds one `ubtok[selftest]` per pass of its cases 2 and 3 (two per boot) and one `ubrun[selftest]` for its case 1. Appended after `twmax`, so an older line without them reads 0 |
| `lkph`, `lkpho`, `lkphrun`, `lkoxp`, `lkself`, `lktry`, `lktph`, `lkstk` | 8, per lock class | IRQ-class lock contention (§3.3 of [deadlock-prevention.md](./deadlock-prevention.md)). `lkoxp` is large in healthy boots (tens to hundreds of thousands for `THREAD_TABLE` by `g1`): every dispatch bumps the CPU's switch generation while holding `THREAD_TABLE`, so a waiter on another CPU sees a stamp whose CPU has dispatched since. It counts mostly that window, not migrated holders |
| `lb`, `enqfull`, `badchan`, `badtid` | 1, 1, 3, 1 | Load-balancer migrations; enqueues dropped on a full run queue; malformed channel ids (a slot at or above `MAX_CHANNELS`, at any generation) rejected at the capability check, `ipc_select` and the table slot, where a stale id (a live slot, another generation) returns `EPIPE` uncounted; out-of-range thread ids met by the instrumentation |

The scan keys are under "Heartbeat scans" below, and `twc`, `twn` and `twmax` under "Cost".

**Heartbeat scans.** Right before each `src=hb` line, under the same deferral rule, CPU 0 runs two read-only scans of the scheduler and IPC state. Every lock is a try-lock that counts nothing (`try_lock_quiet`, and `spin::Mutex::try_lock` for `CHANNEL_TABLE` and `PROCESS_WAITERS`, the two `spin::Mutex` exceptions of [deadlock-prevention.md](./deadlock-prevention.md) §3.3), so a scan never waits and never panics; a busy lock skips the scan.

- **Scan A** (`sched::scan_snapshot`) holds all 8 run queues in ascending CPU order and then `THREAD_TABLE`, all at once, and reads each online CPU's current thread from the lock-free `CURRENT_TID` mirror, which equals `CURRENT_THREAD` while `THREAD_TABLE` is held. It flags an **orphan** (Runnable, not queued and not current) and a **starved** thread (queued and Runnable, not run for more than 1000 ticks, counted per scheduler class), and counts `dupq` (queued twice), `dupcur` (current on two CPUs) and `qbad` (queued but neither Runnable nor Dead) once per scan. A queued Dead thread is not counted: the pick drops a Dead thread lazily, when its CPU next picks it. It also flags a **bad wait word** (`bw`, capability-lifetime step 9): a thread blocked or Suspended whose wake-token word (`sched::wake`) is not Idle. Every block site clears the word in the same `THREAD_TABLE` critical section that blocks the thread, so `bw` reads 0 in a correct kernel; Dead threads are left out until crash-fix step 8's exit safe point, because a victim marked Dead while it runs may still arm. `bw` is appended after `twmax` and has no `_now` gauge. `scana` counts completed scans, `skipa` scans skipped on a busy lock, and `skipaself` those whose lock CPU 0's own interrupted stream held. `scanhold1` is the longest hold.
- **Scan B** (`ipc::scan_wakers`) runs only after a completed scan A, whose thread states it needs. It try-locks each waker table alone and drops it before the next: `CHANNEL_TABLE` (pending callers and waiting receivers), `TIMEOUT_QUEUE`, `NOTIFY_DEADLINES`, `NOTIFICATION_TABLE`'s waiter records, a `notification_wait`'s and an `ipc_select`'s (only when scan A saw a thread blocked on a notification or in a select), and `PROCESS_WAITERS` (only when scan A saw a thread in `process_wait`). A thread blocked in IPC with no timeout and no channel reference, asleep (`BlockedTimer`, `sleep_ticks`, capability-lifetime step 12) with no timeout, on a notification with no deadline, waiter entry or timeout, in a select with none of the four, or in `process_wait` with no `PROCESS_WAITERS` entry, has no waker. If the thread's lock-free wake-pending marker is set (a waker has taken its last reference and not yet run `unblock`), it is **`wakefl`**, a wake in flight: starvation of the waker, not a lost wakeup. Otherwise it is **`nowaker`**. `scanb` counts completed scans, `skipb` skipped ones, and `scanhold2` is the longest single-table hold.
- **Two strikes.** A flag is confirmed only when two consecutive completed scans of its kind (orphan, starved, bad wait word, no-waker, wake in flight; each kind keeps its own history) flag the thread, its last-run stamp is unchanged, and every online CPU whose `tick` has ever advanced has advanced by at least 100 since the first strike. A CPU whose `tick` is still 0 has taken no timer IRQ (it has not unmasked IRQs yet, or its timer PPI setup failed, `ppi_ok=0`) and does not gate. When the tick gate fails, `scanstall` counts it and the first strike is kept.
- **Edge counting.** The event keys `orphan`, `nowaker`, `wakefl`, `starved` and `bw` count a thread when it enters its kind's confirmed set, and again only after it has left the set and re-entered it. The gauges `orphan_now`, `nowaker_now` and `wakefl_now` hold the size of the confirmed set now, and fall when a flag clears.

**Lock event lines.** The IRQ-class lock (`kernel/src/sync/irq_spin_lock.rs`) prints rare contention events as `[tripwire-ev]` lines, from the waiting CPU, straight to the UART with IRQs masked:

```text
[tripwire-ev] kind=ph cpu=0 lock=THREAD_TABLE idx=- ctx=irq owner_cpu=0 owner_gen=4711 holder_tid=12 cur_tid=3 holder_running=none holder=kernel/src/cap/mod.rs:39
```

`kind` is `ph` (a holder switched out on this CPU and not current elsewhere, met with IRQs masked; not by itself evidence of a wedge), `self` (the holder is the waiter's own thread, a same-stream deadlock the stamp cannot see) or `stuck` (one `lock()` has waited more than 2 s). `idx` is the per-CPU array index, or `-` for a scalar static; `ctx` is `thread`, `thread-off`, `irq` or `irq-exit`; `owner_cpu` and `owner_gen` decode the lock word the waiter saw; `holder_running` is the CPU the holder is current on, `none` or `?`. Unknown values print `?`. The same events are counted in the `lk*` keys, which the `[tripwire]` line carries. They are not `[tripwire]` lines and have no `n`.

**Re-entry panic and fatal dumps.** An `IrqSpinLock` whose word already holds its waiter's own stamp panics. The panic handler prints the location and the message on two lines, and the soak harness joins them:

```text
PANIC: panicked at kernel/src/sched/scheduler.rs:196:38:
lock re-entry: THREAD_TABLE on CPU 0 ctx=irq-exit holder=kernel/src/sync/selftest.rs:94 holder_irqs=on tid=19 gen=96512
[panic] cpu=0 tid=19 ctx=irq-exit irq_was=off t=6.142418 irq_elr=0xffff000000087c84
[tripwire] v=2 src=panic cpu=0 ...
```

That is the `tripwire-selftest` boot (below). `ctx` is the waiter's context, `holder` the holder's acquisition site (`?` when the IRQ landed between the holder's CAS and its field stores), and `gen` the stamp's switch generation. `ctx=irq` or `ctx=irq-exit` with `holder_irqs=on` is the crash-fix ADR's H3. The `[panic]` line names the CPU, the current thread, the context, whether IRQs were on, the CNTVCT time and, in IRQ context, `irq_elr`, the PC the IRQ interrupted (the holder's PC when the holder is the interrupted thread). The handler masks IRQs before it prints, halts at once on a second panic on the same CPU and, on CPU 0, then empties the log rings (§2.7). A synchronous exception report keeps its head and `Abort` lines and adds `regs:` (SP, SPSR, TTBR0_EL1, VBAR_EL1) and `ctx:` (CPU, thread, raw `IRQ_CTX`, in-scheduler) lines, indented two spaces, and a `src=exc` line.

A lock word is bit 63 HELD, bit 62 IRQS_ON (IRQs were on at the acquisition), bits 54–61 the CPU and bits 0–53 that CPU's switch generation (`shared/src/lock.rs`). A fatal ELR, FAR or register value with the top two bits set and a small number in the low bits is a lock word, not an address: 0xc000000000034f51 is held, IRQs on, CPU 0, generation 216,913. Seeing one as a PC means a stale copy of a lock word was used as a return address.

**Self-test.** The kernel feature `tripwire-selftest` (off by default, never in a soak arm) adds `kernel/src/sync/selftest.rs`: an Interactive thread pinned to CPU 0 takes `THREAD_TABLE` with IRQs on and spins for 3 ticks, so CPU 0's next tick re-enters the lock and prints the re-entry panic above end to end. Build it with `cargo build --target aarch64-unknown-none -p kernel --features tripwire-selftest`, assemble the ESP as the `justfile` `disk` recipe does, and boot it with `just soak runs=1 secs=40 --no-build report_only=1`. Without a panic it prints a `[selftest] ... FAIL` line.

**SMP lines.** Each CPU prints one `[smp]` line at boot, straight to the UART (`smp::print_cpu_line`), recording where its exception vectors and `TTBR0_EL1` point and how its timer PPI setup ended:

```text
[smp] cpu=1 vbar=0x0000000040081000 ttbr0=0x00000000402ad000 vbar_kva=0 ttbr0_idmap=1 ppi=30 ppi_grp1=1 ppi_en=1 ppi_ok=1
```

`vbar_kva` is 1 when `VBAR_EL1` is a kernel (TTBR1) VA, and `ttbr0_idmap` is 1 when `TTBR0_EL1`'s table base (ASID and CnP masked off) is the boot identity map. CPUs 1–3 install `VBAR_EL1` with `adrp` while their MMU is off, so theirs is the physical alias of the vector table (`vbar_kva=0`, `ttbr0_idmap=1`), and their exception paths run at physical-alias PCs. A secondary prints its line inside its `PRINT_TURN` window, right after `Core N online`. CPU 0 prints its own after the boot address-space switch test: a TTBR1 VBAR (`vbar_kva=1`) and address space B's `TTBR0_EL1`, whose ASID is in bits [63:48] (`ttbr0_idmap=0`). Those positions are execution order, not serial-log order: `Core N online`, `4 CPUs online` and `TTBR0 switch: ASID 1 -> ASID 2` are ring-buffered `kinfo!` entries that reach the UART only at the next log drain, while the `[smp]` line is a direct `println!`, so in the log all four `[smp]` lines appear above those earlier entries. The `[smp]` line has no timestamp; match CPU 0's `ttbr0` ASID to the `TTBR0 switch` line by content, not by line order. The four `ppi` fields come from the CPU's own timer PPI setup on its redistributor (`gic::setup_timer_ppi`; the readback rules are in `shared::gic`): `ppi` is the INTID the boot CPU published from the DTB (30 on QEMU virt), `ppi_grp1` and `ppi_en` are the group and enable flags, each `1` (pass), `0` (fail) or `-` (not checked: the group under `GICD_CTLR.DS` = 0, where `GICR_IGROUPR0` is RAZ/WI to the kernel, and both fields when the setup did not run because the boot CPU published no timer PPI: a DTB timer INTID of 32 or above, which `enable_irq` takes as an SPI, so the line reads `ppi=1023` and CPU 0 panics after SMP bringup instead of printing its own line), and `ppi_ok` is 1 when none of the six flags (wake, rwp, group1, enabled, priority, level) failed. When `ppi_ok=0`, a `kerror!` (`cpu N timer PPI I setup failed: <failed flags>`, or `… not run, <error>`) follows through the log ring, and the CPU carries on: without a timer IRQ when `group1` or `enabled` failed, and possibly still ticking when only `wake`, `rwp`, `priority` or `level` failed (its `tick` column says which; "Counters" above). A secondary sets the PPI up before its kmap TTBR1 install, while the UART is unreachable, so its status is printed here, after the install. Expect one line per CPU in `ONLINE_CPUS`. When the bring-up wait times out (`SMP timeout: …`, after 100 ms), CPU 0 stops waiting and goes on printing, so a late secondary's `[smp]` line can interleave with CPU 0's output, and a secondary that never comes up has no line. No parser depends on `[smp]` lines; they are not `[tripwire]` lines and have no `n`.

**Cost.** The printer uses `putc` only, with no `core::fmt`, no lock and no buffer, and runs with IRQs masked. `twc` is the cumulative CNTVCT time spent printing lines, `twn` the number of lines, and `twmax` the longest single line. A line's own cost is added after it prints, so the next line reports it. Under QEMU a line costs about 4.9 µs (about 300 CNTVCT ticks) per byte: a 95-byte heartbeat line about 29,000 ticks, and the `Full` `g1` line (about 940 bytes) 190,000–330,000 ticks (3.0–5.3 ms) in the boots so far, more under host load. So from Gate 1 on, `twmax` is the `g1` line's cost, and a bound meant for heartbeat lines must be checked against their own cost.

-----

## 7. I/O Observability

### 7.1 Problem

The Block Engine specified in [block-engine.md](../storage/spaces/block-engine.md) §4 uses a Write-Ahead Log (WAL), LSM-tree with multi-level compaction, and in-memory MemTables. Write amplification — the ratio of bytes written to disk versus bytes written by the application — is a critical tuning metric (§4.8). But the Block Engine specification does not include any instrumentation for measuring these values.

Without metrics, it is impossible to answer: "Is the compaction strategy working?", "How full is the WAL?", "What is the cache hit rate?"

### 7.2 Storage Metrics

```rust
/// Storage subsystem metrics. Instantiated when the Block Engine initializes (Phase 4).
/// Extends the KernelMetrics pattern but is separately allocated because the
/// storage subsystem does not exist until Phase 4.
pub struct StorageMetrics {
    // ── WAL ─────────────────────────────────────────────────────────────
    /// WAL entries written.
    pub wal_write_count:     Counter,
    /// Total bytes written to WAL.
    pub wal_write_bytes:     Counter,
    /// WAL sync (flush to disk) count.
    pub wal_sync_count:      Counter,
    /// WAL sync latency distribution.
    pub wal_sync_latency_ns: Histogram<8>,
    /// WAL utilization: percentage of the 64 MB circular buffer in use.
    pub wal_utilization:     Gauge,

    // ── LSM ─────────────────────────────────────────────────────────────
    /// Compaction runs completed.
    pub lsm_compaction_count:      Counter,
    /// Total bytes read + written during compaction.
    pub lsm_compaction_bytes:      Counter,
    /// Compaction latency distribution.
    pub lsm_compaction_latency_ns: Histogram<8>,
    /// Number of SSTables per LSM level (L0–L3).
    pub lsm_level_sstable_count:   [Gauge; 4],
    /// Write amplification: total disk writes / application writes.
    /// Updated after each compaction. Integer percentage (e.g., 300 = 3.0×).
    pub lsm_write_amplification:   Gauge,

    // ── MemTable ────────────────────────────────────────────────────────
    /// Current MemTable size in bytes.
    pub memtable_size:           Gauge,
    /// MemTable flush count (MemTable → immutable → SSTable).
    pub memtable_flush_count:    Counter,
    /// MemTable flush latency distribution.
    pub memtable_flush_latency_ns: Histogram<8>,

    // ── Block Cache ─────────────────────────────────────────────────────
    /// Block cache hits (SSTable block found in cache).
    pub cache_hit:       Counter,
    /// Block cache misses (SSTable block read from disk).
    pub cache_miss:      Counter,
    /// Block cache evictions.
    pub cache_eviction:  Counter,
}
```

### 7.3 Integration Points

Storage metrics are emitted at these points in the Block Engine pipeline (referencing [block-engine.md](../storage/spaces/block-engine.md)):

| Operation | Metrics Updated | block-engine.md Reference |
|---|---|---|
| Application write → WAL | `wal_write_count`, `wal_write_bytes`, `wal_utilization` | §4.2 Write Path |
| WAL sync to disk | `wal_sync_count`, `wal_sync_latency_ns` | §4.4 Crash Recovery |
| MemTable insert | `memtable_size` | §4.2 Write Path |
| MemTable flush → SSTable | `memtable_flush_count`, `memtable_flush_latency_ns`, `memtable_size` (reset) | §4.2 Write Path |
| Background compaction | `lsm_compaction_count`, `lsm_compaction_bytes`, `lsm_compaction_latency_ns`, `lsm_level_sstable_count`, `lsm_write_amplification` | §4.8 Write Amplification Tracking |
| SSTable block read | `cache_hit` or `cache_miss` | §4.3 Read Path |
| Block cache eviction | `cache_eviction` | §4.3 Read Path |

### 7.4 Health Signal Integration

The storage subsystem updates `HEALTH.update(Subsystem::Storage, ...)` based on WAL utilization:

```rust
fn update_storage_health(metrics: &StorageMetrics) {
    let wal_pct = metrics.wal_utilization.get();
    let level = match wal_pct {
        0..=50  => HealthLevel::Normal,
        51..=80 => HealthLevel::Degraded,
        81..=99 => HealthLevel::Critical,
        _       => HealthLevel::Failed,
    };
    HEALTH.update(Subsystem::Storage, level);
}
```

-----

## 8. Implementation Phases

| Phase | Components | Notes |
|---|---|---|
| **Phase 3** (IPC & Scheduler) | `LogLevel`, `Subsystem`, `LogEntry`, `LogRing`, `klog!()` macros | Core logging infrastructure. Replace all `println!()` with `klog!()`. |
| **Phase 3** | `Counter`, `Gauge`, `KernelMetrics` (mm + irq + boot counters) | Add `METRICS.mm_page_alloc.inc()` at alloc/free sites. |
| **Phase 3** | `HealthLevel`, `HealthRegistry`, `HEALTH` static | Generalize `MemoryPressure`. Wire mm health updates. |
| **Phase 3** | UART drain, `KernelInfoPage` | Primary export paths for development. |
| **Phase 3** | Scheduler + IPC metrics | Added alongside scheduler and IPC implementation. |
| **Phase 4** (Storage) | `StorageMetrics` | WAL, LSM, MemTable, cache instrumentation. |
| **Phase 4** | `Histogram`, `TraceEvent`, `TraceRecord`, `TraceRing`, `trace_point!()` | Tracing infrastructure. Backfill scheduler/IPC/mm trace points. |
| **Phase 18** (Security) | `AuditScope::Operational`, log-to-provenance bridge | Operational data accessible through `AuditRead` capability system. |

Phase 3 is the natural landing point for most infrastructure because the scheduler and IPC are the first subsystems that **require** observability to debug effectively. Tracing is deferred to Phase 4 because the scheduler will be functional (if hard to debug) without it, and the storage engine's compaction adds the most trace-worthy complexity.

-----

## 9. Design Decisions

| Decision | Options Considered | Chosen | Rationale |
|---|---|---|---|
| **Log ring topology** | (a) Global ring with spinlock; (b) Per-core lock-free rings | Per-core lock-free | No contention on hot path. UART drain reads all cores sequentially — latency is bounded by drain batch size, not ring contention. |
| **Log message format** | (a) Binary structured fields; (b) Inline string in fixed-size entry | Inline string (48 bytes) in 64-byte entry, with one continuation entry for longer messages | Strings are human-readable on UART without a decoder. Fixed-size entries avoid heap allocation and allow simple ring buffer indexing. 48 bytes covers most kernel messages; the continuation carries the rest up to 96 bytes. |
| **Metric sharding** | (a) Single atomic per counter (contention under SMP); (b) Per-core sharded atomics | Per-core sharded for Counters; single atomic for Gauges | Counters are write-heavy (every alloc increments). Per-core sharding eliminates cache-line bouncing. Gauges are write-infrequent and represent a single system-wide value, so sharding adds complexity without benefit. |
| **Trace record size** | (a) 16 bytes (minimal); (b) 32 bytes (comfortable); (c) 64 bytes (rich) | 32 bytes | Two per cache line. Enough for 8-byte timestamp + 1-byte core ID + 17-byte event payload + 6 bytes padding. 4096 entries per core = 128 KiB, fits comfortably alongside the 16 KiB log ring. |
| **Userspace export** | (a) Syscall per metric read; (b) Shared memory page with seqlock | Shared memory page | Zero-syscall reads for Inspector. Kernel updates on timer tick (1 ms). Inspector polls at UI rate (1 Hz). The seqlock pattern is proven (Linux vDSO) and requires no kernel entry on the read path. |
| **Provenance separation** | (a) Merge operational logs into Merkle chain; (b) Separate streams, shared access API | Separate streams | Merkle chain is for agent actions with cryptographic integrity guarantees. Kernel operational logs are high-volume (~1,000/sec) and low-security-relevance. Merging would bloat the chain 100× and slow provenance verification. Access is unified through `AuditRead` scope variants. |
| **Trace compile-time control** | (a) Runtime flag; (b) Cargo feature (compile-time) | Cargo feature (`kernel-tracing`, off by default in release) | Zero cost when disabled — the compiler eliminates all trace point call sites. Runtime flags would leave the function call overhead even when tracing is "off." |
| **Health signal model** | (a) Per-subsystem custom enums; (b) Unified `HealthLevel` with per-subsystem thresholds | Unified `HealthLevel` | Consistent API across all subsystems. Inspector can display system health as a single aggregate value or drill into per-subsystem health. The threshold table (§5.4) preserves subsystem-specific semantics. |

-----

## 10. AI-Enhanced Observability

Sections 1–9 describe the kernel's observability infrastructure — structured logging, metric counters, trace points, health signals, and export interfaces. This infrastructure *emits* data but does not *analyze* it. AIOS's intelligence layer (AIRS) closes the loop: consuming kernel telemetry, applying machine learning to detect anomalies and optimize behavior, and feeding adjustments back into the kernel.

### 10.1 The Feedback Loop

The core architectural principle of AI-enhanced observability is the **closed-loop feedback cycle**:

```text
Kernel emits metrics/traces
    → AIRS consumes via §6 export interfaces (AuditRead, KernelInfoPage, UART drain)
    → AIRS analyzes (ML models at Idle scheduler class)
    → AIRS adjusts kernel params via syscall
    → Kernel observes impact of adjustments
    → Loop
```

**Key invariants:**

1. **One-directional data flow.** The kernel emits telemetry through its existing export interface (§6). AIRS reads this data. The kernel never reads AIRS's internal state — the kernel has no dependency on AI availability.
2. **AI optimizes, kernel guarantees.** AIRS suggests parameter adjustments (timeouts, sampling rates, buffer sizes). The kernel validates all adjustments against safety bounds before applying them. An invalid suggestion is silently dropped.
3. **Graceful degradation.** If AIRS is unavailable, all observability subsystems operate with their static defaults (§1–9). No telemetry that the kernel emits in this configuration is lost; it simply isn't analyzed.

This feedback loop is the foundation for all mechanisms in §10.2–10.8 and powers the AI-driven improvements in scheduling (scheduler.md §16) and deadlock prevention (deadlock-prevention.md §13).

**Research.** KernelAGI [R6] formalizes this pattern as the "Kernel ML Subsystem" feedback architecture. The AI+OS survey [R7] identifies the closed-loop telemetry→action cycle as the defining feature of Stage 3 ("AI-driven") operating system design.

### 10.2 Adaptive Trace Sampling

**Problem.** Trace points (§4) are controlled by a compile-time feature gate (`kernel-tracing`) that decides whether tracepoints are compiled in at all. When `kernel-tracing` is enabled, every compiled tracepoint records an event; when disabled, no tracepoints exist. In production, enabling all traces overwhelms the per-core trace rings (4096 entries at 32 bytes each = 128 KiB per core), while disabling them loses diagnostic visibility.

**AI solution.** In builds where `kernel-tracing` is enabled (so tracepoints are compiled in), AIRS learns which trace events are diagnostically valuable based on historical correlation with anomalies. Rare events that frequently precede problems (scheduler anomalies during IPC, unexpected lock contention spikes) are always traced at 100%. Routine events (timer ticks, periodic metric updates) are sampled at 1–10%. The sampling rates adapt continuously based on system state. This is a **runtime policy over compiled-in tracepoints**, not a replacement for the compile-time feature gate.

**Effect.** Reduces trace buffer pressure by 10–100× without losing the events that matter for diagnosis. Enables production tracing that was previously infeasible due to buffer overflow.

**Safety and fallback.** When `kernel-tracing` is enabled, the kernel enforces a minimum sampling rate (0.1%) for all event types — no event can be completely silenced by AIRS. If AIRS is unavailable but tracing is enabled, all tracepoints record at their default rate (all-or-nothing). In builds where `kernel-tracing` is disabled, no trace events are produced and adaptive sampling does not apply.

**Research.** The eBPF ecosystem [R10] enables low-overhead dynamic tracing in production Linux systems. Industry AIOps platforms (Datadog, Grafana) achieve adaptive sampling via ML classifiers on event streams, reducing trace volume while preserving diagnostic value.

**Target.** Phase 15+.

### 10.3 Anomaly-Triggered Trace Escalation

**Problem.** When a production issue occurs (IPC latency spike, scheduler queue depth anomaly), the relevant trace data has often already been overwritten in the fixed-size trace rings. Increasing trace verbosity *after* detecting a problem misses the events that caused it.

**AI solution.** AIRS monitors kernel metrics (§3) in real time. When its anomaly detector spots an unusual metric (e.g., IPC latency exceeding 3σ from the learned baseline), it automatically escalates trace verbosity for the affected subsystem — increasing sampling rates and enabling additional trace points. This "focuses the microscope where the problem is."

When the anomaly resolves (metrics return to baseline), trace verbosity automatically de-escalates to avoid unnecessary overhead.

**Effect.** Captures detailed trace data during anomalies without the overhead of always-on verbose tracing. Transforms trace rings from "hope we caught it" to "always catch it when it matters."

**Safety and fallback.** Escalation is bounded: the total trace event rate is capped at a configurable maximum (default: 10,000 events/sec system-wide) to prevent trace storms from impacting system performance. If AIRS is unavailable, trace verbosity remains static (current behavior).

**Research.** Industry AIOps platforms [R10] — Datadog and Grafana implement anomaly-triggered deep dives that auto-escalate collection granularity. The AI+OS survey [R7] identifies adaptive instrumentation as a key capability of AI-powered operating systems.

**Target.** Phase 15+.

### 10.4 Automatic Causal Correlation

**Problem.** The kernel emits metrics from independent subsystems — scheduler queue depth, IPC latency, memory pressure, and (future) lock contention. These metrics are currently independent counters (§3) with no cross-analysis capability. Lock contention telemetry will require additional metrics and tracepoints beyond the current `KernelMetrics` registry. When multiple metrics spike simultaneously, there is no automated way to determine which is the cause and which is the effect.

**AI solution.** AIRS cross-correlates metrics across subsystems using time-series analysis and learned causal models. When correlated anomalies are detected, it reports root cause chains: "IPC latency rose to 50 ms (normal: 2 ms) because scheduler queue depth reached 15 (normal: 3), root cause: inference thread consuming 80% of CPU 2."

**Effect.** Transforms raw counters into actionable diagnostic reports. Reduces mean time to resolution (MTTR) by eliminating manual cross-correlation of independent metric streams.

**Safety and fallback.** Causal reports are advisory — they do not trigger automatic remediation. The underlying metrics (§3) remain available for manual analysis regardless of AIRS availability.

**Research.** Industry AIOps platforms [R10] demonstrate 50% MTTR reduction through ML-based causal correlation across metrics in production systems. KernelAGI [R6] proposes neurosymbolic reasoning over kernel telemetry for automated root cause analysis.

**Target.** Phase 22+.

### 10.5 Predictive Metric Alerting

**Problem.** The kernel's metric counters (§3) emit raw values with no alerting mechanism. Fixed-threshold alerts (e.g., "alert if queue depth > 10") generate false positives during legitimate high-load periods and miss anomalies during low-load periods where a queue depth of 5 is abnormal.

**AI solution.** AIRS learns normal distributions per metric, per time-of-day, per workload context. It alerts on statistical anomalies (3σ deviation from the learned baseline) rather than fixed thresholds. Baselines adapt as workload patterns evolve — a metric that gradually increases over weeks causes a baseline shift, not a sustained alert.

**Effect.** Achieves meaningful alerting with 30% fewer false positives compared to fixed-threshold approaches, while catching subtle anomalies that fixed thresholds miss entirely.

**Safety and fallback.** Alert thresholds have a configurable floor — even if the learned baseline is very low, critical metrics always trigger at absolute safety limits (e.g., memory pressure always alerts at `HealthLevel::Critical` regardless of learned baseline). If AIRS is unavailable, no alerting occurs (current behavior — raw counters only).

**Research.** Industry AIOps platforms [R10] demonstrate that ML-based anomaly detection achieves 30% fewer false positives vs. fixed thresholds in production monitoring. The AI+OS survey [R7] identifies learned baselines as a defining feature of AI-powered observability.

**Target.** Phase 22+.

### 10.6 Semantic Log Compression

**Problem.** Per-core log rings (§2) hold 256 entries each (64 bytes per entry = 16 KiB per core). Under high event rates, the ring fills within seconds and important log entries are dropped. The log ring treats all entries as equally important — a routine "timer tick" entry takes the slot that a later diagnostic "IPC timeout on channel 7" entry needed.

**AI solution.** AIRS learns normal log patterns from historical data. Common sequences — such as "IPC blocked on channel X" followed by "IPC unblocked on channel X" — are compressed to a single summary entry. Deviations from learned patterns are flagged and preserved at higher priority: "IPC blocked on channel 7 but unblocked by TIMEOUT instead of reply" is more informative than the two routine entries it replaces.

**Effect.** 10× more effective use of fixed-size log rings. The ring holds 10× as many semantically distinct events because routine patterns are compressed. Anomalous entries are never displaced by routine entries.

**Safety and fallback.** Compression is lossy for routine events but lossless for anomalies. A configurable fraction of ring entries (default: 25%) is always reserved for uncompressed entries, ensuring raw data remains available. If AIRS is unavailable, log rings operate in their current mode (§2) — fixed 256 entries/core, drop-on-full, no pattern awareness.

**Research.** KernelAGI [R6] proposes pattern-aware kernel logging as part of its ML subsystem. eBPF [R10] enables in-kernel log filtering and aggregation, which AIOS extends with learned pattern recognition.

**Target.** Phase 22+.

### 10.7 Intelligent Ring Management

**Problem.** Per-core trace rings are fixed at 4096 entries (128 KiB) per core regardless of activity level (§4). Busy cores (running the compositor, handling IPC) overflow their rings quickly, while idle cores waste allocated capacity.

**AI solution.** AIRS dynamically redistributes trace ring capacity based on per-core event rates. Busy cores receive larger rings (up to 2× default); quiet cores donate capacity. The total system-wide trace memory budget remains constant — this is a reallocation, not an increase.

**Effect.** Busy cores retain trace history for longer periods without increasing total memory usage. Idle cores contribute their unused capacity where it's needed.

**Safety and fallback.** Each core always retains a minimum ring size (1024 entries = 32 KiB) — no core can be starved. Ring resizing is performed atomically during timer tick processing when no trace write is in progress. If AIRS is unavailable, fixed 4096 entries/core (§4) applies.

**Research.** Alps [R3] demonstrates adaptive resource allocation based on learned workload characteristics. The AI+OS survey [R7] identifies dynamic telemetry buffer management as a low-hanging-fruit improvement for AI-powered kernels.

**Target.** Phase 15+.

### 10.8 Concurrency Anomaly Detection

**Problem.** Race conditions — TOCTOU (time-of-check-to-time-of-use), use-after-free, double-wake, and data races — are fundamentally different from deadlocks. Deadlock prevention (deadlock-prevention.md §1–13) addresses circular waits through structural invariants. Race conditions occur when concurrent operations interleave in unexpected ways, and they are notoriously difficult to detect because they are timing-dependent and may not manifest under normal load.

**AI solution.** AIRS analyzes kernel trace sequences (§4) and IPC event logs (§2) to detect race condition signatures:

- **TOCTOU detection.** AIRS learns the expected timing between "check" and "use" operations on shared state (e.g., channel existence check → channel access). When the gap between check and use exceeds learned thresholds, or when a "destroy" event appears between check and use for the same resource, AIRS flags a potential TOCTOU race.
- **Double-wake detection.** By correlating scheduler traces (scheduler.md §12) with IPC traces, AIRS detects when a thread is woken twice for the same event — a pattern indicating that a timeout and a reply raced on the same blocked thread.
- **Use-after-free detection.** AIRS monitors memory allocator traces (§4, PageAlloc/PageFree/SlabAlloc/SlabFree events) correlated with access traces. When a free event for a resource is followed by an access to the same address from a different thread, it flags a potential use-after-free.
- **Lock ordering violation detection.** Beyond static lock ordering (deadlock-prevention.md §3), AIRS detects *runtime* lock ordering violations — cases where the dynamic acquisition order diverges from the declared static hierarchy, indicating a potential deadlock or race not covered by the static analysis.

**Effect.** Shifts race condition detection from "hope we find it in code review" to "the system detects it from runtime behavior." Particularly valuable for timing-dependent bugs that only manifest under specific scheduling interleavings.

**Safety and fallback.** Detection is advisory — AIRS reports suspected races to the Inspector dashboard (inspector.md) but does not intervene. False positives are expected and acceptable; the goal is to surface candidates for developer investigation. If AIRS is unavailable, no race detection occurs (current behavior).

**Research.** Linux Lockdep [R11] performs runtime lock dependency analysis to detect potential deadlocks at lock acquisition time — AIOS extends this to runtime race detection via trace analysis. KernelAGI [R6] proposes neurosymbolic reasoning over kernel telemetry for automated anomaly classification. ThreadSanitizer (TSan) and similar tools detect data races at compile/run time; AIOS applies similar principles using production trace data rather than instrumented builds.

**Target.** Phase 22+ (requires stable trace infrastructure and sufficient historical data for pattern learning).

### 10.9 Hardware Performance Counter Integration

**Problem.** ARM Cortex-A72 (and most ARMv8-A implementations) expose Performance Monitor Unit (PMU) counters — cycle count, cache misses (L1D, L1I, L2), branch mispredictions, TLB misses, memory access stalls. These hardware counters provide ground-truth performance data that software-only metrics (§3) cannot capture. However, the PMU has a limited number of counter registers (typically 6 configurable counters on Cortex-A72), so only a subset of events can be monitored simultaneously. Choosing which counters to enable requires expertise about the current workload.

**AI solution.** AIRS manages PMU counter multiplexing: it rotates through different counter configurations on a configurable interval (e.g., every 100 ms), building a statistical profile of hardware-level behavior. Over time, AIRS learns which counter combinations are most informative for the current workload — an inference-heavy workload benefits from cache miss and memory bandwidth counters, while an IPC-heavy workload benefits from branch misprediction and pipeline stall counters.

AIRS correlates hardware counters with software metrics (§3) and traces (§4) to produce actionable insights: "IPC latency spike at t=1.23s correlates with L2 cache miss rate of 15% (normal: 2%), caused by inference thread evicting IPC buffer cache lines."

**Effect.** Bridges the gap between software observability (what happened) and hardware observability (why it happened at the microarchitectural level). Enables root cause analysis that would be impossible with software-only instrumentation.

**Safety and fallback.** PMU access is privileged by default (the kernel keeps EL0 access disabled via `PMUSERENR_EL0`). Counter overflow interrupts are optional and not required for this design — AIRS reads counters on a polled basis during timer tick processing. If AIRS is unavailable, PMU counters remain disabled (zero overhead).

**Research.** Linux perf subsystem [R12] demonstrates PMU multiplexing for profiling. ARM PMU architecture [R13] defines the counter configuration interface. The seL4 benchmarking framework [R14] provides a microkernel-specific approach to PMU integration with minimal kernel complexity.

**Target.** Phase 22+.

### 10.10 Flight Recorder (Black Box)

**Problem.** When the kernel panics or encounters an unrecoverable fault, the per-core log and trace rings are lost — they exist only in volatile memory. The most valuable diagnostic data (the events leading up to a crash) is destroyed at the moment it's most needed.

**AI solution.** AIRS maintains a persistent flight recorder — a circular buffer in a reserved memory region (or on the VirtIO-blk data disk) that continuously snapshots a compressed summary of recent kernel state. The flight recorder captures:

- Last N log entries per core (compressed via semantic log compression, §10.6)
- Last N trace events per core (sampled at AIRS-determined rates, §10.2)
- Current metric values (snapshot of KernelMetrics and StorageMetrics)
- Current health levels (snapshot of HealthRegistry)
- Stack traces of all running threads at snapshot time

AIRS determines the snapshot frequency and compression ratio based on available storage budget and current system stability. Under stable operation, snapshots are infrequent (every 10 seconds). When anomalies are detected (§10.3), snapshot frequency increases to every 100 ms.

**Effect.** Post-crash diagnosis shifts from "reproduce the bug" to "read the flight recorder." The first reboot after a crash reads the flight recorder and presents a timeline of events leading to the failure.

**Safety and fallback.** During normal operation, the kernel only writes to the flight recorder region — it never reads from it, preventing corrupted flight recorder data from affecting runtime behavior. The flight recorder is read only once: during the boot-time crash-recovery path on the first reboot after a crash. If AIRS is unavailable, a minimal flight recorder can operate with fixed-rate snapshots (no adaptive compression or frequency adjustment).

**Research.** Linux pstore [R15] provides persistent storage across reboots for kernel logs and crash dumps. Windows Kernel Trace Log (KTL) maintains a similar circular flight recorder. Hubris (Oxide Computer) uses a dedicated flash region for post-mortem diagnostics.

**Target.** Phase 22+ (requires stable VirtIO-blk driver and block engine from Phase 4).

### 10.11 Workload Fingerprinting

**Problem.** The kernel treats all workloads identically — the scheduler uses static time slices ([scheduler.md](./scheduler.md) §3.1), the memory allocator uses fixed pool ratios ([physical.md](./memory/physical.md) §2.4), and the IPC system uses fixed timeout defaults. In practice, workloads have distinct fingerprints: an LLM inference task generates predictable memory access patterns (sequential KV cache reads) and CPU utilization curves (bursty compute interspersed with memory stalls), while a web browser generates unpredictable access patterns with frequent small allocations. Optimal kernel parameters differ significantly between these workload types.

**AI solution.** AIRS clusters observed telemetry patterns into workload fingerprints — compact statistical signatures derived from metric time series (§3), trace event sequences (§4), and hardware counter profiles (§10.9). Each fingerprint captures:

- CPU utilization distribution (bursty vs. sustained vs. idle-heavy)
- Memory allocation pattern (large sequential vs. small random vs. mixed)
- IPC pattern (synchronous call-heavy vs. async notification-heavy vs. shared-memory-heavy)
- Cache behavior profile (working set size estimate, miss rate trend)

When AIRS detects a workload transition (fingerprint change), it proactively adjusts kernel parameters — scheduler time slices, memory pool ratios, IPC timeout defaults, trace sampling rates — before performance degrades. This is the mechanism through which the feedback loop (§10.1) achieves workload-adaptive behavior.

**Effect.** Shifts kernel tuning from "configure once, hope for the best" to "automatically adapt to workload changes." Particularly valuable for AIOS where a single system runs both AI inference and interactive applications simultaneously.

**Safety and fallback.** All parameter adjustments are bounded by safety limits (§10.1 Key invariant 2). Fingerprint-driven changes use the same syscall interface and validation as any other AIRS adjustment. If AIRS is unavailable, static defaults apply (current behavior).

**Research.** Alps [R3] demonstrates workload-aware scheduling through learned priority functions. Google's Borg [R16] uses workload classification for cluster-level resource allocation. The AI+OS survey [R7] identifies workload fingerprinting as a key enabler for self-tuning operating systems.

**Target.** Phase 22+ (requires stable metrics infrastructure, hardware counters, and sufficient workload diversity for training).

### 10.12 Cross-References

The AI-enhanced observability system is the foundation for AI-driven improvements across the kernel:

- **Scheduling** (scheduler.md §16): The feedback loop (§10.1) provides the telemetry that drives self-tuning kernel parameters (§16.1), lock-aware scheduler priority (§16.2), workload phase detection (§16.3), predictive thread wakeup (§16.4), thread affinity learning (§16.5), and jitter-aware RT scheduling (§16.6).
- **Deadlock prevention** (deadlock-prevention.md §13): Predictive deadlock detection (§13.1) consumes IPC call graph data from trace points (§4). Learned timeout calibration (§13.3) uses per-service latency metrics (§3). Adaptive lock management (§13.2) relies on lock contention metrics.
- **The feedback triangle.** Observability emits data → AIRS analyzes → AIRS adjusts scheduler and deadlock-prevention parameters → kernel observes impact → loop. All three subsystems are connected through the AIRS intelligence layer, but the kernel treats each independently — no circular dependencies.

### 10.13 References

| Ref | Paper/Project | Venue | URL |
|-----|--------------|-------|-----|
| R3 | Fu et al., "Alps: Adaptive Learning Priority Scheduler" | USENIX ATC'24 | https://www.usenix.org/system/files/atc24-fu.pdf |
| R6 | "KernelAGI: Composable OS Kernel with Embedded ML Subsystem" | arXiv 2025 | https://arxiv.org/abs/2508.00604 |
| R7 | "AI for Operating Systems: Survey and Roadmap" | arXiv 2024 | https://arxiv.org/abs/2407.14567 |
| R10 | eBPF + AIOps — Industry ML-driven observability platforms | Datadog, Grafana | Industry reports |
| R11 | Linux Lockdep — Runtime Lock Dependency Validator | kernel.org | https://docs.kernel.org/locking/lockdep-design.html |
| R12 | Linux perf subsystem — PMU multiplexing and event scheduling | kernel.org | https://perf.wiki.kernel.org/index.php/Main_Page |
| R13 | ARM Performance Monitor Unit (PMU) — ARMv8-A architecture | ARM | ARM Architecture Reference Manual, Chapter D11 |
| R14 | seL4 Benchmarking Framework — microkernel PMU integration | seL4 Foundation | https://docs.sel4.systems/projects/sel4-tutorials/benchmarking.html |
| R15 | Linux pstore — Persistent storage for kernel crash diagnostics | kernel.org | https://docs.kernel.org/admin-guide/ramoops.html |
| R16 | Verma et al., "Large-scale cluster management at Google with Borg" | EuroSys'15 | https://research.google/pubs/pub43438/ |

-----

## 11. Future Directions

Sections 1–10 describe the observability infrastructure and its AI-enhanced extensions via AIRS. This section collects kernel-internal techniques that do **not** require AIRS — they are purely statistical or structural improvements that can be implemented as frozen decision tables or compile-time transformations within the kernel itself.

### 11.1 eBPF-Inspired In-Kernel Filters

Linux's eBPF ecosystem demonstrates the power of programmable, safe in-kernel event filtering. While AIOS does not adopt eBPF's JIT-compiled bytecode model (the complexity is inappropriate for a microkernel), the core idea — allowing userspace to install filter predicates that the kernel evaluates at trace points — is valuable.

**Approach.** Define a small, fixed set of filter predicates (e.g., "trace only events from thread T", "trace only events where latency > N ns", "trace only events on core C") that can be installed via a syscall. The kernel evaluates these predicates at each trace point call site. Predicates are represented as a compact bytecode (not JIT-compiled — interpreted with bounded execution time), limited to comparison and logical operations on trace event fields.

**Benefit.** Enables targeted tracing without recompilation. A developer debugging IPC latency on channel 7 can install a filter that captures only `IpcSendBegin`/`IpcSendEnd` events for that channel, reducing trace ring pressure by 100× compared to capturing all trace events.

**Relationship to AIRS.** This is a mechanism that AIRS can *use* (AIRS installs filters via the same syscall), but it works independently of AIRS availability. It is the kernel-internal counterpart to AIRS's adaptive trace sampling (§10.2).

### 11.2 Learned Log Deduplication

High-frequency log messages — "timer tick" at 1 kHz, "scheduler: no threads ready" during idle periods — fill the log ring with repetitive entries. A simple kernel-internal approach: maintain a small hash table (8–16 entries) of recently logged message hashes. If the same message appears within a configurable window (default: 100 ms), suppress it and increment a repetition counter. When a different message arrives or the window expires, emit a single summary entry: `"[repeated 47 times] Sched: no threads ready"`.

**Benefit.** 5–10× more effective use of log ring capacity under repetitive workloads, without any AI/ML dependency. The hash table is O(1) per log entry (one hash computation + one table lookup).

**Relationship to AIRS.** This is a simpler, kernel-internal version of semantic log compression (§10.6). AIRS extends this with pattern learning and anomaly awareness; the kernel-internal version provides baseline deduplication even without AIRS.

### 11.3 Static Sampling Rate Tables

Before AIRS is available (early boot, AIRS crash, constrained deployments), trace points can use static sampling rate tables — a fixed array mapping `TraceEvent` discriminant to a sampling denominator. For example: `SchedSwitch → 1` (always trace), `IrqEnter → 10` (trace 1 in 10), `PageAlloc → 100` (trace 1 in 100). The table is compile-time configurable and evaluated with a simple modular counter per event type.

**Benefit.** Enables production tracing with controlled overhead (target: <1% CPU) without AIRS. The sampling rates are based on developer expertise about event frequencies.

**Relationship to AIRS.** AIRS's adaptive trace sampling (§10.2) supersedes static tables when available. The static table serves as the fallback default.

### 11.4 Structured Metric Export via Shared Memory

The KernelInfoPage (§6.3) is designed as a seqlock-protected shared memory page that userspace can read without syscalls. This pattern can be extended to expose a structured binary metrics dump — a fixed-layout struct containing all KernelMetrics fields, updated atomically on every timer tick. Userspace monitoring tools (Inspector, diagnostic agents) poll this page at their own rate without any kernel involvement.

**Benefit.** Zero-syscall metrics export. The seqlock pattern (proven in Linux vDSO for `gettimeofday`) ensures readers see a consistent snapshot even while the kernel is updating. Inspector can display live metrics at 60 Hz without generating 60 syscalls per second.

**Relationship to AIRS.** AIRS uses this same shared memory interface to read kernel metrics. The design serves both AIRS and non-AIRS consumers identically.
