# AIOS Kernel Developer Guide

**Audience**: Experienced Rust developer new to OS kernel development, OR experienced C kernel developer new to Rust.

**Scope**: Kernel-side development only. For application/agent development, see [architecture.md SS4](./architecture.md#4-developer-experience).

**Related documents**:
- [CONTRIBUTING.md](../../CONTRIBUTING.md) -- PR process, commit style, branching
- [.claude/CLAUDE.md](../../.claude/CLAUDE.md) -- Technical facts, workspace layout, agent/skill tables (conventions and quality gates are in [.claude/rules/](../../.claude/rules/))
- [hal.md](../kernel/hal.md) -- Hardware Abstraction Layer and platform porting (SS7)
- [deadlock-prevention.md](../kernel/deadlock-prevention.md) -- Lock ordering rules (SS12)
- [memory.md](../kernel/memory.md) -- Memory management architecture and APIs (SS4)

> **How to read this guide:** Sections 1--2 cover the Rust patterns and kernel idioms
> you need before touching the codebase. Sections 3--4 cover style rules and known
> pitfalls (with exact do/don't code). Sections 5--6 cover the build and debug
> workflow. Section 8 provides cross-references to architecture documents for
> deeper topics.

---

## Table of Contents

1. [Rust Competency Model](#1-rust-competency-model)
2. [AIOS Kernel Patterns](#2-aios-kernel-patterns)
3. [Code Style and Organization](#3-code-style-and-organization)
4. [Common Pitfalls](#4-common-pitfalls)
5. [Build, Test, and Verification Workflow](#5-build-test-and-verification-workflow)
6. [Debugging Techniques](#6-debugging-techniques)
7. [Contributing a New Subsystem](#7-contributing-a-new-subsystem)
8. [Cross-Reference Index](#8-cross-reference-index)
9. [Planned Expansions](#9-planned-expansions)
10. [Appendix: AIOS Glossary](#10-appendix-aios-glossary)

---

## 1. Rust Competency Model

This section is organized into three tiers. Tier 1 is prerequisite knowledge for any contribution. Tier 2 enables effective work across the kernel. Tier 3 covers deep subsystem internals that you can learn as needed.

### Tier 1 -- Must Know (prerequisites for any contribution)

**`#![no_std]` / `#![no_main]`**

The kernel (`kernel/`) uses both `#![no_std]` and `#![no_main]` because it provides its own entry point (`_start` in `boot.S`). The shared crate (`shared/`) uses `#![no_std]` but *not* `#![no_main]` -- it is a library, not an entry point. There is no standard library and no runtime. You work with `core::` types only -- `core::fmt`, `core::sync::atomic`, `core::ptr`, `core::mem`, `core::arch::asm!`. The `alloc` crate (for `Vec`, `Box`, `String`) becomes available after heap bootstrap: initially via a 128 KiB static bump allocator (`mm/bump.rs`), then via the full slab allocator once `mm::enable_slab_allocator()` runs. Most kernel code avoids heap allocation on hot paths.

**`unsafe` blocks and the SAFETY contract**

AIOS requires a three-line SAFETY comment before every `unsafe` block. This is enforced during code review and audits. The format:

```rust
// SAFETY: <what invariant makes this safe>
// <who maintains the invariant>
// <what happens if violated>
unsafe { ... }
```

Real example from `kernel/src/arch/aarch64/uart.rs`:

```rust
// SAFETY: UART base is a valid PL011 MMIO address (set by init or default).
// init_pl011() sets the base from DTB; QEMU maps this unconditionally.
// Writing to an invalid address would cause a synchronous data abort.
unsafe {
    while mmio_read32(base + UARTFR) & FR_TXFF != 0 {}
    mmio_write32(base + UARTDR, byte as u32);
}
```

**`extern crate alloc`**

The heap becomes available after `mm::enable_slab_allocator()` is called in `kernel_main`. Before that point, only the 128 KiB static bump allocator (`mm/bump.rs`) backs `alloc::`. After the switch, the full slab allocator handles all allocations. The bump allocator never frees -- early boot allocations are intentionally leaked.

**`core::ptr::read_volatile` / `write_volatile`**

ALL hardware register access uses volatile operations. Regular pointer dereferences are optimized by LLVM and will miss register side effects. A read from a UART status register, for instance, must happen every iteration of a polling loop -- the optimizer would otherwise hoist it out. AIOS wraps these in `mmio_read32` / `mmio_write32` inline helpers (see SS2.1).

**`core::sync::atomic` ordering semantics**

The kernel uses atomics extensively. The orderings you will encounter:

| Ordering | Guarantee | AIOS usage |
|---|---|---|
| `Relaxed` | No ordering. Compiler may reorder freely. | Statistics counters (`TICK_COUNT`), single-writer statics (`BOOT_MAIR`) |
| `Acquire` | Subsequent reads/writes cannot be reordered before this load. | Consumer side of SPSC rings, gate checks (`SLAB_READY.load`) |
| `Release` | Prior reads/writes cannot be reordered after this store. | Producer side of SPSC rings, gate transitions (`SLAB_READY.store`) |
| `SeqCst` | Full sequential consistency across all threads. | Rarely needed -- prefer Acquire/Release |

**`core::arch::asm!()`**

Inline assembly for system register access, barriers, and instructions not expressible in Rust. Key operand syntax:

```rust
// Read a system register into a Rust variable
let val: u64;
unsafe { core::arch::asm!("mrs {}, CNTFRQ_EL0", out(reg) val) };

// Write a Rust variable to a system register
unsafe { core::arch::asm!("msr CNTP_TVAL_EL0, {}", in(reg) tick_interval) };

// Pure register read -- optimizer-friendly hints
unsafe {
    core::arch::asm!("mrs {}, MPIDR_EL1", out(reg) mpidr,
                      options(nomem, nostack, preserves_flags))
};
```

Key operand types:
- `in(reg) val` -- pass a Rust value into a general-purpose register
- `out(reg) val` -- capture a register value into a Rust variable
- `inout(reg) val` -- both input and output (same register)
- `options(nomem, nostack, preserves_flags)` -- for pure register reads with no side effects

**`#[repr(C)]` for FFI structs**

Any struct shared with assembly code must use `#[repr(C)]` to guarantee field layout matches assembly offsets. The Rust compiler is free to reorder fields in the default representation. Critical structs:

| Struct | Size | Where | Purpose |
|---|---|---|---|
| `TrapFrame` | 272 bytes | `trap.rs` | Saved on exception from EL0 |
| `ThreadContext` | 296 bytes | `task/mod.rs` | Saved during voluntary context switch |
| `FpContext` | 528 bytes | `task/mod.rs` | Floating-point register state |
| `RawPageTable` | 4096 bytes | `mmu.rs` | ARM page table (512 x 8-byte entries) |

Compile-time size assertions verify correctness:

```rust
const _: () = assert!(core::mem::size_of::<TrapFrame>() == 272);
```

### Tier 2 -- Should Know (effective contribution)

**Trait objects for hardware abstraction**

The `Platform` trait (`kernel/src/platform/mod.rs`) uses `&'static dyn Platform` -- a static lifetime because platform detection happens before the heap exists and the platform reference must live for the entire kernel lifetime.

```rust
pub trait Platform: Send + Sync {
    fn name(&self) -> &'static str;
    fn init_uart(&self, dt: &DeviceTree) -> Uart;
    fn init_interrupts(&self, dt: &DeviceTree) -> InterruptController;
    fn init_timer(&self, dt: &DeviceTree, ic: &InterruptController) -> Timer;
}

pub fn detect_platform(dt: &DeviceTree) -> &'static dyn Platform {
    let compat = dt.root_compatible_str();
    if compat.contains("virt") || compat.contains("qemu") {
        static QEMU: qemu::QemuPlatform = qemu::QemuPlatform;
        return &QEMU;
    }
    panic!("Unknown platform: {}", compat);
}
```

The `static QEMU` inside the function body is a function-scoped static -- it has `'static` lifetime but is only accessible through the returned reference. This pattern avoids global state while satisfying the lifetime requirement.

**`GlobalAlloc` switchable implementation**

The kernel allocator (`mm/mod.rs`) switches from bump to slab at runtime via an `AtomicBool` gate:

```rust
static SLAB_READY: AtomicBool = AtomicBool::new(false);

unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if SLAB_READY.load(Ordering::Acquire) {
            slab::alloc(layout)
        } else {
            bump::alloc(layout)
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if SLAB_READY.load(Ordering::Acquire) {
            slab::dealloc(ptr, layout);
        }
        // Bump allocator never frees -- early boot allocations are leaked.
    }
}

pub fn enable_slab_allocator() {
    SLAB_READY.store(true, Ordering::Release);
}
```

The `Release`/`Acquire` pairing guarantees that all slab initialization writes are visible to any thread that sees `SLAB_READY == true`. This is a one-way gate -- once set, it never reverts.

**`UnsafeCell` + manual `Sync` impl for write-once statics**

Used when a static is written once during single-core boot, then becomes read-only:

```rust
#[repr(C, align(4096))]
struct RawPageTable {
    entries: UnsafeCell<[u64; 512]>,
}

// SAFETY: Written once during single-core boot, then read-only by MMU hardware.
// No concurrent access during init (only boot CPU runs).
unsafe impl Sync for RawPageTable {}
```

Why not `Mutex`? Two reasons: (1) during early boot, spinlocks may not work (NC memory issue -- see SS4.1), and (2) the MMU hardware reads these tables directly -- it does not acquire locks.

**`spin::Mutex`**

Uses exclusive load/store pairs (`ldaxr`/`stlxr`) internally, which require the global exclusive monitor. The global exclusive monitor only functions with Inner Shareable + Cacheable memory attributes. **Current status (post-Phase 2 M8):** the TTBR0 identity map now uses WB cacheable (MAIR Attr3), so `spin::Mutex` works correctly on identity-mapped RAM. The NC constraint only applies if you explicitly map memory as Non-Cacheable (e.g., device MMIO regions, or the framebuffer). See SS4.1 for the full history.

**Linker script symbols as `extern "C"` statics**

Symbols defined in `linker.ld` (such as `__kernel_virt_base`, `__bss_start`, `__bss_end`) are accessed in Rust via:

```rust
extern "C" {
    static __bss_start: u8;
    static __bss_end: u8;
}

// To get the address (not the value):
let bss_start = unsafe { &__bss_start as *const u8 as usize };
```

These symbols have no storage -- the linker assigns them addresses. You take the address of the symbol, never read its value.

**`const fn` constructors**

Static initialization in Rust requires `const fn`. Any global `static` that is not zero-initialized needs a `const` constructor. Examples from the codebase:

```rust
// Array of const-initialized items (observability/mod.rs)
static LOG_RINGS: [LogRing; MAX_CORES] = [const { LogRing::INIT }; MAX_CORES];

// Const constructor for LogRing
impl LogRing {
    const INIT: Self = Self {
        entries: UnsafeCell::new([LogEntry::ZERO; LOG_RING_SIZE]),
        head: AtomicU32::new(0),
        tail: AtomicU32::new(0),
        dropped: AtomicU32::new(0),
        drop_pos: AtomicU32::new(0),
        dropped_reported: AtomicU32::new(0),
    };
}

// Const constructor for MessageRing (ipc/mod.rs)
impl MessageRing {
    const fn new() -> Self {
        Self {
            entries: [const { RawMessage::EMPTY }; RING_CAPACITY],
            head: 0,
            tail: 0,
            len: 0,
        }
    }
}
```

The `[const { T::INIT }; N]` syntax creates an array where each element is independently const-evaluated. This works even when `T` does not implement `Copy`.

### Tier 3 -- Nice to Have (deep kernel work)

These topics are documented in the architecture docs. Study them when you work on the relevant subsystem.

- **4-level page table mechanics**: PGD, PUD, PMD, PTE levels; descriptor bit fields; table vs. block descriptors. See `mm/pgtable.rs` and [memory.md SS3](../kernel/memory.md).

- **ARM exception model**: Exception levels EL0--EL3; ESR_EL1 syndrome register and fault status codes; FAR_EL1 faulting address; vector table layout with 16 entries (4 exception types x 4 source ELs). See `arch/aarch64/exceptions.rs` and `trap.rs`.

- **GICv3 architecture**: Distributor (global SPI routing), Redistributor (per-core PPI/SGI enable), CPU interface (IAR/EOIR/PMR for acknowledge/complete/priority masking). See `arch/aarch64/gic.rs` and [hal.md SS4.1](../kernel/hal.md).

- **PSCI for SMP**: `CPU_ON` function ID `0xC400_0003`, HVC conduit on QEMU, SMC on real hardware, SMCCC calling convention. See `arch/aarch64/psci.rs` and `smp.rs`.

- **ASID management and TLB invalidation**: 16-bit ASIDs, generation tracking with full flush on wrap, per-page vs. per-ASID vs. global invalidation. See `mm/asid.rs` and `mm/tlb.rs`.

- **VirtIO MMIO transport**: Legacy (v1) register layout, virtqueue descriptor chains, DMA page allocation, polled completion. See `drivers/virtio_blk.rs` and [block-engine.md §4.1](../storage/spaces/block-engine.md).

- **Block Engine internals**: Content-addressed storage with CRC-32C integrity, SHA-256 hashing, write-ahead log, LSM-tree MemTable. See `storage/block_engine.rs`, `storage/wal.rs`, `storage/lsm.rs` and [block-engine.md](../storage/spaces/block-engine.md).

### Rust Concepts NOT Used in AIOS

Understanding what AIOS does *not* use helps set expectations:

- **`std::` anything** -- No filesystem, no networking, no threads library, no `println!`. The kernel provides these services; it cannot depend on them. (This restriction applies to *kernel code only*; application developers will have full `std` access via AIOS runtimes in later phases.)
- **`async`/`await`** -- The kernel scheduler is cooperative/preemptive at the thread level, not at the Rust async task level. There is no executor.
- **Dynamic dispatch (mostly)** -- Outside the `Platform` trait, AIOS uses monomorphization (generics) rather than trait objects. This avoids vtable indirection on hot paths.
- **`String` and `Vec` on hot paths** -- Heap allocation in interrupt handlers or the scheduler is forbidden. Fixed-size arrays and stack buffers are used instead (e.g., `FixedQueue<T, N>`, `LogMessageBuf` with a 96-byte stack buffer).
- **`#[derive(Debug)]` on kernel structs** -- Debug formatting pulls in formatting machinery that increases binary size. Kernel structs implement display manually where needed.

### Recommended Reading

| Book | What It Covers | When You Need It |
|---|---|---|
| *Rust for Rustaceans* (Jon Gjengset) | Advanced Rust patterns, unsafe, FFI | New to Rust, experienced programmer |
| *Rust Atomics and Locks* (Mara Bos) | Memory ordering, atomics, lock-free structures | Concurrency in kernel code |
| *The Rustonomicon* (online) | Unsafe Rust, raw pointers, variance | Writing `unsafe` kernel code |
| *Operating Systems: Three Easy Pieces* (online) | VM, scheduling, concurrency concepts | New to OS development |
| *ARM Architecture Reference Manual* (ARM DDI 0487) | AArch64 system registers, exceptions | Deep hardware interaction |

---

## 2. AIOS Kernel Patterns

This section documents the recurring patterns in AIOS kernel code with real examples. Each pattern includes the code, an explanation of why it is written that way, and do/don't guidance.

### 2.1 Unsafe Pattern: MMIO Access

All hardware register access in AIOS uses volatile read/write helpers. The pattern separates the volatile access into `#[inline(always)]` functions, then wraps usage sites in SAFETY-documented `unsafe` blocks.

**Helper functions** (from `kernel/src/arch/aarch64/uart.rs`):

```rust
#[inline(always)]
unsafe fn mmio_read32(addr: usize) -> u32 {
    core::ptr::read_volatile(addr as *const u32)
}

#[inline(always)]
unsafe fn mmio_write32(addr: usize, val: u32) {
    core::ptr::write_volatile(addr as *mut u32, val);
}
```

**Usage with SAFETY comment** (from `uart.rs`):

```rust
pub fn putc(byte: u8) {
    let base = UART_BASE_ADDR.load(Ordering::Relaxed);
    // SAFETY: UART base is a valid PL011 MMIO address (set by init or default).
    unsafe {
        while mmio_read32(base + UARTFR) & FR_TXFF != 0 {}
        mmio_write32(base + UARTDR, byte as u32);
    }
}
```

**Register offsets** are defined as module-level constants with architecture doc references:

```rust
// PL011 register offsets (hal.md SS4.3)
const UARTDR: usize = 0x000;
const UARTFR: usize = 0x018;
const UARTIBRD: usize = 0x024;
const UARTFBRD: usize = 0x028;
const UARTLCR_H: usize = 0x02C;
const UARTCR: usize = 0x030;
```

**Do / Don't:**

```rust
// DO: Wrap volatile access in inline helpers, document the device
// SAFETY: GIC distributor at 0x0800_0000, valid on QEMU virt.
unsafe { mmio_write32(gicd_base + GICD_CTLR, 0x3); }

// DON'T: Scatter raw volatile calls without safety comments
unsafe { core::ptr::write_volatile(0x0800_0000 as *mut u32, 0x3); }

// DON'T: Use non-volatile writes to MMIO (optimizer will remove them)
*(0x0900_0000 as *mut u32) = byte as u32;  // WRONG: may be optimized away
```

### 2.2 Unsafe Pattern: Page Table Manipulation

Page tables use `UnsafeCell` for interior mutability of write-once statics:

```rust
#[repr(C, align(4096))]
struct RawPageTable {
    entries: UnsafeCell<[u64; 512]>,
}

// SAFETY: Page tables are written once during single-core boot, then read-only
// by the MMU hardware. No concurrent access during init.
unsafe impl Sync for RawPageTable {}

#[no_mangle]
static TTBR0_L0: RawPageTable = RawPageTable {
    entries: UnsafeCell::new([0; 512]),
};
```

**Why `UnsafeCell`?** Rust's `static` items are immutable by default. Page tables must be written during boot, then become read-only. `UnsafeCell` provides interior mutability; the `unsafe impl Sync` asserts thread safety (guaranteed by single-core boot -- secondaries are parked in `wfe` at this point).

**Why `#[repr(C, align(4096))]`?** ARM MMU requires page tables to be page-aligned (4 KiB). `repr(C)` ensures predictable layout for hardware traversal -- the MMU table walker reads entries at fixed 8-byte offsets.

**Why `#[no_mangle]`?** Assembly code in `boot.S` references these tables by symbol name. Without `#[no_mangle]`, the Rust compiler mangles the symbol and the linker cannot resolve it.

**Descriptor bit fields** are defined as constants (from `mmu.rs`):

```rust
const PTE_VALID: u64 = 1 << 0;
const PTE_TABLE: u64 = 1 << 1;       // Table descriptor (not block)
const PTE_AF: u64 = 1 << 10;         // Access flag
const PTE_SH_INNER: u64 = 0b11 << 8; // Inner shareable
const PTE_PXN: u64 = 1 << 53;        // Privileged execute-never
const PTE_UXN: u64 = 1 << 54;        // Unprivileged execute-never
```

**Cross-references:** Full 4-level table implementation in `mm/pgtable.rs`; kernel address space construction in `mm/kmap.rs`; W^X enforcement details in [memory.md SS3](../kernel/memory.md).

### 2.3 Unsafe Pattern: Lock-free SPSC Rings

Per-core logging uses a Single-Producer Single-Consumer (SPSC) ring buffer with no locking. Abridged from `kernel/src/observability/mod.rs`, which has the full `// SAFETY:` comments:

```rust
pub struct LogRing {
    entries: UnsafeCell<[LogEntry; LOG_RING_SIZE]>,
    head: AtomicU32,
    tail: AtomicU32,
    dropped: AtomicU32,          // producer only
    drop_pos: AtomicU32,         // producer only: `head` at the latest drop
    dropped_reported: AtomicU32, // consumer only
}

impl LogRing {
    /// Push a head entry and, for a message longer than one entry, its
    /// continuation. `log_impl` calls this inside `with_irqs_masked`.
    fn push(&self, entry: LogEntry, continuation: Option<LogEntry>) {
        let count = if continuation.is_some() { 2 } else { 1 };
        let head = self.head.load(Ordering::Relaxed);
        let next_head = head.wrapping_add(count);

        // Acquire pairs with the Release store of `tail` in `pop`.
        let tail = self.tail.load(Ordering::Acquire);
        if next_head.wrapping_sub(tail) > LOG_RING_SIZE as u32 {
            // Full: drop the message, record where, and count it; never
            // overwrite. The Release store publishes `drop_pos` with the count.
            self.drop_pos.store(head, Ordering::Relaxed);
            let dropped = self.dropped.load(Ordering::Relaxed);
            self.dropped.store(dropped.wrapping_add(1), Ordering::Release);
            return;
        }

        // write_slot is the unsafe slot write (SAFETY comment in the source).
        self.write_slot(head, entry);
        if let Some(continuation) = continuation {
            self.write_slot(head.wrapping_add(1), continuation);
        }

        // One Release store publishes the head entry and its continuation.
        self.head.store(next_head, Ordering::Release);
    }
}

// SAFETY (abridged): each field has one writer. The producer (`log_impl` on
// the owning core, IRQs masked) writes `head`, `dropped`, `drop_pos` and the
// free slots; the consumer (`drain_logs`) writes `tail` and `dropped_reported`.
unsafe impl Sync for LogRing {}
```

**Key design decisions:**

- **Per-core ownership**: Each CPU has its own `LogRing` in the `LOG_RINGS` array, and there is exactly one writer per ring. That holds because `log_impl` reads the core ID and pushes inside `with_irqs_masked`: an IRQ-context log call on the same core (such as the load balancer's, crash-fix ADR N6) would otherwise be a second producer, and a thread could migrate between reading its core ID and pushing.

- **Drop-on-full**: When the ring has no room for a message (one entry, or two for a head and its continuation), the message is dropped and counted, and its position (`head` at the drop) is kept. `drain_logs` prints the count when its read position reaches that point, so the report sits between the entries logged before the drop and those logged after it. Dropping instead of overwriting keeps the producer off `tail` and off slots a single drain may be reading, and logging still never blocks kernel execution. Two overlapping `drain_logs` calls break this: one can store `tail` past a slot the other is still reading, and a push can then tear the entry the slower drain reads.

- **Release/Acquire pairing**: `head.store(Release)` in `push` pairs with `head.load(Acquire)` in `pop`, so the entries written before the head advance are visible to the consumer when it reads the new head value. `tail.store(Release)` in `pop` pairs with `tail.load(Acquire)` in `push`, so the producer reuses a slot only after the consumer has finished reading it (with one drain at a time; see Drop-on-full). `dropped.store(Release)` in `push` pairs with `dropped.load(Acquire)` in `pop`, so the drain sees a `drop_pos` at least as new as the count it reports.

- **No lock needed**: The SPSC invariant (one producer, one consumer) eliminates the need for a mutex. Contrast this with `MessageRing` in `ipc/mod.rs`, which uses `spin::Mutex` because multiple threads may send to the same channel.

### 2.4 Unsafe Pattern: System Register Access

ARM system registers are accessed via `mrs` (read) and `msr` (write) instructions wrapped in inline assembly.

**Reading a system register** (from `timer.rs`):

```rust
#[inline(always)]
fn read_cntfrq() -> u64 {
    let val: u64;
    // SAFETY: CNTFRQ_EL0 is always readable at EL1.
    unsafe { core::arch::asm!("mrs {}, CNTFRQ_EL0", out(reg) val) };
    val
}
```

**Reading with optimizer hints** (from `observability/mod.rs`):

```rust
pub fn current_core_id() -> usize {
    let mpidr: u64;
    // SAFETY: MPIDR_EL1 is always readable at EL1.
    unsafe {
        core::arch::asm!("mrs {}, MPIDR_EL1", out(reg) mpidr,
                          options(nomem, nostack, preserves_flags))
    };
    (mpidr & 0xFF) as usize
}
```

**Writing a system register with barrier** (from `timer.rs`):

```rust
// SAFETY: System register writes for timer configuration at EL1.
unsafe {
    core::arch::asm!("msr CNTP_TVAL_EL0, {}", in(reg) tick_interval);
    core::arch::asm!("msr CNTP_CTL_EL0, {}", in(reg) 1u64);
    core::arch::asm!("isb");
}
```

**When to use each `options()` flag:**

| Flag | Meaning | Use when |
|---|---|---|
| `nomem` | Instruction does not access memory | Pure register reads/writes (`mrs`, `msr`) |
| `nostack` | Instruction does not use the stack | Most single instructions |
| `preserves_flags` | Instruction does not change condition flags (NZCV) | `mrs`, `msr`, `nop` |
| (none -- no options) | Instruction may have arbitrary side effects | Memory barriers (`dsb`, `tlbi`), `eret`, `wfe` |

**Critical rule:** Always add `isb` (Instruction Synchronization Barrier) after `msr` writes to registers that affect instruction fetch or translation:

- `VBAR_EL1` -- exception vector base address
- `SCTLR_EL1` -- MMU enable/disable
- `TTBR0_EL1`, `TTBR1_EL1` -- translation table base
- `TCR_EL1` -- translation control
- `CPACR_EL1` -- FPU/NEON enable

Without `isb`, the processor pipeline may execute subsequent instructions using stale register values.

### 2.5 Boot Sequence Pattern

The kernel boot sequence (`kernel_main` in `main.rs`) follows a strict phase progression. Each phase is tracked by the `EarlyBootPhase` enum (18 variants, from `EntryPoint` to `Complete`):

```rust
// From kernel/src/boot_phase.rs
pub fn advance_boot_phase(phase: EarlyBootPhase) {
    CURRENT_PHASE.store(phase as u64, Ordering::Relaxed);
    if phase >= EarlyBootPhase::UartReady {
        crate::kinfo!(Boot, "{:?} -- {}ms", phase, boot_elapsed_ms());
    }
}
```

The boot sequence in `kernel_main` is a linear chain of initialization steps. Each step advances the boot phase and may depend on earlier phases being complete:

```rust
// Simplified kernel_main structure (from main.rs)
pub extern "C" fn kernel_main(boot_info_ptr: u64) -> ! {
    // 1. Validate BootInfo
    let boot_info = validate_boot_info(boot_info_ptr);

    // 2. Install exception vectors
    exceptions::install_vector_table();
    advance_boot_phase(EarlyBootPhase::ExceptionVectors);

    // 3. Parse DTB, detect platform
    let dt = dtb::DeviceTree::parse(boot_info.device_tree);
    let platform = platform::detect_platform(&dt);
    advance_boot_phase(EarlyBootPhase::DeviceTreeParsed);

    // 4. Initialize UART (full PL011 init with baud rate)
    platform.init_uart(&dt);
    advance_boot_phase(EarlyBootPhase::UartReady);

    // 5. GIC + Timer
    let ic = platform.init_interrupts(&dt);
    let timer = platform.init_timer(&dt, &ic);
    advance_boot_phase(EarlyBootPhase::TimerReady);

    // 6. MMU (swap TTBR0 identity map)
    unsafe { mmu::init_mmu(); }
    advance_boot_phase(EarlyBootPhase::MmuEnabled);

    // 7. Physical memory (buddy allocator + pools)
    mm::init::init_memory(boot_info);
    advance_boot_phase(EarlyBootPhase::PageAllocatorReady);

    // 8. Slab allocator + heap
    mm::enable_slab_allocator();
    advance_boot_phase(EarlyBootPhase::HeapReady);

    // 9. Full kernel address space (TTBR1)
    mm::kmap::init_kernel_address_space();
    advance_boot_phase(EarlyBootPhase::KmapReady);

    // 10. Log rings ready (switch from synchronous to ring-buffered logging)
    advance_boot_phase(EarlyBootPhase::LogRingsReady);

    // 11. SMP bringup (secondary cores)
    smp::bring_up_secondaries(&dt, &ic);
    advance_boot_phase(EarlyBootPhase::SmpReady);

    // ... scheduler init, IPC init, etc.
    advance_boot_phase(EarlyBootPhase::Complete);
    // Enter scheduler idle loop
}
```

**Key ordering constraints:**

1. FPU must be enabled before any Rust code (done in `boot.S`, before `kernel_main`).
2. Exception vectors must be installed before interrupts are unmasked.
3. UART must be initialized before meaningful logging.
4. MMU swap must happen before buddy allocator init (buddy needs the identity map).
5. Buddy allocator must be initialized before slab allocator (slab allocates pages from buddy).
6. Slab allocator must be ready before any `alloc::` usage (Vec, Box, String).
7. Full TTBR1 (kmap) must be built before MMIO virtual addresses are used.
8. Log rings must be marked ready before timer tick handler starts draining them.

**Adding a new boot phase:** If you need to add initialization between existing phases, add a new variant to `EarlyBootPhase` in `shared/src/boot.rs` (renumbering subsequent variants) and insert the corresponding `advance_boot_phase()` call at the correct point in `kernel_main`.

### 2.6 Error Handling Patterns

AIOS uses three distinct error handling patterns, each suited to a different situation.

**Pattern 1: Syscall results** -- `Result<T, i64>` with numeric error code

```rust
pub fn channel_create(creator: ThreadId) -> Result<(ChannelId, CapabilityHandle), i64> {
    let pid = crate::cap::process_of_thread(creator).ok_or(IpcError::Eperm as i64)?;
    // One PROCESS_TABLE hold: check ChannelCreate, publish the channel
    // (`channel_alloc` returns ChannelId::new(slot, generation) or ENOSPC)
    // and mint ChannelAccess(id) as a child of the authorising token.
    crate::cap::create_with_access(pid, Capability::ChannelCreate, |auth| {
        let id = channel_alloc(pid, Some(auth))?;
        Ok((id, Capability::ChannelAccess(id)))
    })
}
```

The error code is returned to userspace in register `x0` via the `TrapFrame`. Error values are defined in `shared/src/syscall.rs` as `IpcError` enum variants with numeric discriminants.

**Pattern 2: Unrecoverable panic** -- mask IRQs, UART output, then halt

```rust
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // 1. mrs DAIF + msr DAIFSet, #0x2: mask IRQs for good, remember irq_was.
    // 2. PANICKING[cpu]: a second panic on this CPU halts at once.
    let mut w = crate::arch::aarch64::uart::UartWriter;
    let _ = writeln!(&mut w, "PANIC: {}", info);
    observability::tripwire::print_panic_report(irq_was_on); // [panic] + [tripwire] src=panic
    observability::drain_logs_after_panic(); // CPU 0 only: empty the log rings
    halt()
}

fn halt() -> ! {
    loop {
        // SAFETY: wfe is a hint instruction, safe at any EL.
        unsafe { core::arch::asm!("wfe") }
    }
}
```

Why `wfe` and not `loop {}`? `wfe` (Wait For Event) puts the core in a low-power state. A bare `loop {}` burns full CPU cycles doing nothing. On real hardware, this matters for power consumption and thermal management.

The handler masks IRQs before it prints, so the timer tick cannot preempt the report or run the scheduler on top of the broken state; it takes no lock and calls no `klog!`. After the unchanged `PANIC: ` lines (the soak harness keys on them and captures the message on the next line) it prints a `[panic] cpu=N tid=T|? ctx=<label> irq_was=on|off t=<secs.micros>` line, with `irq_elr=0x…` (the PC the IRQ interrupted) when it panicked in IRQ context, then a full `[tripwire] v=2 src=panic` line. On CPU 0 it then drains the log rings in a bounded loop, unless CPU 0 was already inside a drain. A synchronous exception's report likewise adds `  regs:` (SP, SPSR, TTBR0, VBAR) and `  ctx:` (CPU, thread, IRQ context, in-scheduler) lines and a `src=exc` tripwire line after its unchanged head and Abort lines. `free_pages`, `free_dma_pages` and the compositor's `release_buffer` are `#[track_caller]`, so a bad free's `[mm] BUG: free_pages(` assertion names the caller, not `frame.rs`.

**Pattern 3: Boot validation** -- structured log then explicit halt

```rust
let boot_info = if boot_info_ptr != 0 {
    let bi = unsafe { &*(boot_info_ptr as *const BootInfo) };
    if bi.magic == BOOTINFO_MAGIC {
        kinfo!(Boot, "BootInfo at {:#x}, magic OK", boot_info_ptr);
    } else {
        kerror!(Boot, "BootInfo at {:#x}, BAD magic {:#x}", boot_info_ptr, bi.magic);
        halt();
    }
    bi
} else {
    kerror!(Boot, "No BootInfo (Phase 0 mode)");
    halt();
};
```

This pattern uses the structured logging system (`kinfo!`/`kerror!`) for diagnostic output before halting, rather than `panic!`. The advantage is control over the output format and the ability to log multiple diagnostic values before stopping.

**When to use which:**

| Situation | Pattern | Example |
|---|---|---|
| Syscall fails (recoverable by caller) | `Result<T, i64>` | Channel full, permission denied |
| Invariant violated (kernel bug) | `panic!()` | Null pointer, impossible enum match |
| Boot validation failure | `kerror!` + `halt()` | Bad magic, missing BootInfo |

### 2.7 Atomic Patterns

**Pattern 1: NC-memory-safe atomics** -- load/store only, no read-modify-write

```rust
/// Serializes secondary core printing. Core N waits for PRINT_TURN == N
/// before printing, then stores N+1. Uses only load(Acquire)/store(Release)
/// -- no exclusive load/store pairs -- which is safe on NC memory.
static PRINT_TURN: AtomicUsize = AtomicUsize::new(1);
```

Usage: Core N spin-waits on `PRINT_TURN.load(Acquire) == N`, prints its output, then executes `PRINT_TURN.store(N + 1, Release)`. This turn-based protocol compiles to `ldar`/`stlr` instructions (plain load-acquire and store-release), which work on Non-Cacheable memory because they do not use exclusive load/store pairs.

**Pattern 2: AtomicBool gate** -- one-time phase transition

```rust
static SLAB_READY: AtomicBool = AtomicBool::new(false);

// Writer (called exactly once during boot):
pub fn enable_slab_allocator() {
    SLAB_READY.store(true, Ordering::Release);
}

// Reader (called on every allocation):
if SLAB_READY.load(Ordering::Acquire) {
    slab::alloc(layout)
} else {
    bump::alloc(layout)
}
```

The `Release`/`Acquire` pair ensures all slab initialization writes are visible before any allocation goes through the slab path. This is a one-way gate -- it transitions from `false` to `true` exactly once and never reverts.

**Pattern 3: Write-once statics** -- boot CPU writes, secondaries read

```rust
#[no_mangle]
static BOOT_MAIR: AtomicU64 = AtomicU64::new(0);
#[no_mangle]
static BOOT_TCR: AtomicU64 = AtomicU64::new(0);
#[no_mangle]
static BOOT_SCTLR: AtomicU64 = AtomicU64::new(0);
```

The boot CPU writes these with `store(Relaxed)` after reading the system registers during `init_mmu()`. Secondary cores read them with `load(Relaxed)` during `_secondary_entry` in `boot.S` to configure their own MMU with identical settings. `Relaxed` is sufficient because a `dsb sy` barrier between the write and the `sev` that wakes secondary cores guarantees visibility.

**Pattern 4: Per-CPU guard** -- preventing re-entrancy

```rust
// From sched/mod.rs
static IN_SCHEDULER: [AtomicBool; MAX_CORES] = [const { AtomicBool::new(false) }; MAX_CORES];

pub fn schedule() {
    let core = current_core_id();
    if IN_SCHEDULER[core].swap(true, Ordering::Acquire) {
        return; // Already in schedule() on this core (re-entrant timer tick)
    }
    // ... do scheduling work ...
    IN_SCHEDULER[core].store(false, Ordering::Release);
}
```

This prevents the timer tick handler from calling `schedule()` while `schedule()` is already executing on the same core. The `swap` atomically sets the flag and returns the previous value.

### 2.8 Macro Patterns

**Structured logging macros** (from `observability/mod.rs`):

```rust
#[macro_export]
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

// Convenience wrappers
#[macro_export]
macro_rules! kinfo {
    ($subsys:ident, $($arg:tt)*) => { $crate::klog!(Info, $subsys, $($arg)*) };
}
```

Key design decisions:

- The `const _LEVEL` binding makes the level comparison a compile-time constant. When `MIN_LOG_LEVEL` is `Info` and the call is `kdebug!(...)`, the entire macro expands to nothing -- zero runtime cost.
- `format_args!()` is used instead of `format!()` because it does not allocate. The formatting happens into a fixed 96-byte stack buffer (`LogMessageBuf`) inside `log_impl()`, which fills the 48-byte message of one `LogEntry`, or a head entry and a continuation for a longer message (observability.md §2.4).
- `#[macro_export]` places the macro at the crate root, so it is invoked as `crate::kinfo!()` from within the kernel crate.

**Feature-gated trace macro** (from `observability/trace.rs`):

```rust
#[macro_export]
macro_rules! trace_point {
    ($event:expr) => {
        #[cfg(feature = "kernel-tracing")]
        {
            $crate::observability::trace::record($event);
        }
    };
}
```

When `kernel-tracing` is not enabled (the default), this expands to an empty block that the compiler eliminates entirely. Adding trace points to hot paths has zero overhead in the default build.

**Print macros** (from `uart.rs`):

```rust
#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => {
        $crate::arch::aarch64::uart::_print(
            format_args!("{}\n", format_args!($($arg)*))
        )
    };
}
```

These mirror the standard library's `print!`/`println!` interface but route output through the PL011 UART driver. Available from anywhere in the kernel crate via `crate::println!()`.

### 2.9 Unsafe Pattern: VirtIO MMIO Device Probe

The VirtIO-blk driver (`drivers/virtio_blk.rs`) demonstrates a two-stage device discovery pattern used for MMIO-attached VirtIO devices on QEMU virt:

**Stage 1 -- DTB-first probe** (preferred):

```rust
fn probe(dt: &DeviceTree) -> Option<usize> {
    // Check DTB-provided VirtIO MMIO base addresses first.
    for i in 0..dt.virtio_mmio_count {
        let phys = dt.virtio_mmio_bases[i] as usize;
        if probe_slot(phys) {
            return Some(phys);
        }
    }
    // Stage 2: brute-force scan if DTB is incomplete.
    for slot in 0..VIRTIO_MMIO_SLOT_COUNT {
        let phys = VIRTIO_MMIO_REGION_BASE as usize + slot * VIRTIO_MMIO_REGION_STRIDE as usize;
        if probe_slot(phys) {
            return Some(phys);
        }
    }
    None
}
```

**Stage 2 -- Slot validation** (three-check chain):

```rust
fn probe_slot(phys: usize) -> bool {
    let virt = MMIO_BASE + phys;
    // SAFETY: MMIO read from the VirtIO MMIO region, mapped as device memory.
    let magic = unsafe { mmio_read32(virt + VIRTIO_MMIO_MAGIC_VALUE) };
    if magic != VIRTIO_MMIO_MAGIC {          // 0x74726976 ("virt" in LE)
        return false;
    }
    let version = unsafe { mmio_read32(virt + VIRTIO_MMIO_VERSION) };
    if version != 1 { return false; }        // Legacy MMIO only
    let device_id = unsafe { mmio_read32(virt + VIRTIO_MMIO_DEVICE_ID) };
    device_id == VIRTIO_DEVICE_ID_BLK        // 2 = block device
}
```

**Key design decisions:**

- **DTB-first, brute-force fallback**: DTB is authoritative but may be incomplete on some platforms. The brute-force scan covers all `VIRTIO_MMIO_SLOT_COUNT` (32) MMIO slots at 512-byte stride starting at `0x0A00_0000`.
- **MMIO via TTBR1 mapping**: All device registers are accessed through the kernel's MMIO virtual mapping (`MMIO_BASE + phys`), not via the identity map.
- **VirtIO spec compliance**: The three-check chain (magic → version → device ID) follows VirtIO spec §3.1 initialization sequence exactly.

**VirtIO initialization sequence** (after probe succeeds):

```text
1. Reset device          (write 0 to Status register)
2. Set ACKNOWLEDGE        (Status |= 1)
3. Set DRIVER             (Status |= 2)
4. Negotiate features     (read DEVICE_FEATURES, write DRIVER_FEATURES)
5. Set GUEST_PAGE_SIZE    (legacy v1 requirement: write 4096)
6. Configure virtqueue    (set QUEUE_SEL, read QUEUE_NUM_MAX, set QUEUE_NUM, QUEUE_ALIGN)
7. Allocate DMA pages     (buddy allocator, DMA pool)
8. Set QUEUE_PFN          (physical page frame number of descriptor table)
9. Set DRIVER_OK          (Status |= 4)
```

**DMA allocation pattern** (from `init_device`):

```rust
// Compute virtqueue memory layout using const helper functions.
let total = virtqueue_size(queue_size as usize);
let total_pages = total.div_ceil(4096);
let order = order_for_pages(total_pages);  // local helper: smallest order where 2^order >= pages

// Allocate from the DMA pool (ensures cache-coherent physical memory).
let vq_phys = crate::mm::frame::alloc_dma_pages(order)?;
let vq_virt = DIRECT_MAP_BASE + vq_phys;
```

### 2.10 Pattern: Content-Addressed Block I/O

The Block Engine (`storage/block_engine.rs`) implements a content-addressed storage layer with crash-safe writes:

**CRC-32C integrity verification** (inline, table-driven):

```rust
/// CRC-32C lookup table using Castagnoli polynomial 0x1EDC6F41.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let poly: u32 = 0x82F6_3B78; // bit-reversed 0x1EDC6F41
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 { crc = (crc >> 1) ^ poly; } else { crc >>= 1; }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc = CRC32C_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}
```

This pattern uses a **const-evaluated lookup table** -- the 256-entry table is computed entirely at compile time. The `const` block with `while` loops (not `for` -- `for` is not allowed in `const` contexts) generates the same table that would be produced by a runtime initializer, with zero startup cost.

**SHA-256 content hashing** (via `sha2` crate, `no_std`):

```rust
use sha2::{Digest, Sha256};

fn compute_hash(data: &[u8]) -> ContentHash {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    ContentHash(result.into())
}
```

**WAL append-then-commit pattern** (crash-safe write path):

```text
1. Compute SHA-256 hash of data
2. Check MemTable for existing hash → deduplicate if found (bump refcount)
3. CRC-32C the data, compute sectors needed
4. WAL append (uncommitted entry) → returns (sequence, index) for O(1) commit
5. Write data blocks to disk (header + data + padding per sector)
6. WAL commit at stored index → toggles committed=1, recomputes entry CRC
7. MemTable insert (new entry with refcount=1)
```

If the kernel crashes between steps 4 and 6, recovery replays only committed WAL entries. Uncommitted entries with valid data CRC-32C are salvaged; those with invalid CRC are discarded.

**On-disk data layout per block:**

```text
First sector:   [crc32c:u32 | data_len:u32 | data[..min(504, len)] | padding]
Remaining:      [data[rest...] | padding to sector boundary]
```

### 2.11 Pattern: Defensive Indexing

A lesson from the Redox OS project: in kernel code, always prefer fallible access over panicking indexing.

**Do:**

```rust
// Defensive: returns None on out-of-bounds, caller handles gracefully
if let Some(entry) = table.get(index) {
    process(entry);
}
```

**Don't:**

```rust
// Panicking: kernel crash on out-of-bounds (unacceptable in a kernel)
let entry = table[index];  // panics if index >= table.len()
```

AIOS uses direct indexing (`foo[n]`) only when the index is provably in-bounds (e.g., `core_id & 0x3` for a 4-element array, or iterating with `enumerate()`). For indices from external input (syscall arguments, device registers), always use `.get()` or explicit bounds checking.

### 2.12 Unsafe Pattern: Read-Unaligned Struct Recovery

The WAL (`storage/wal.rs`) reads on-disk structures from sector buffers where alignment is not guaranteed:

```rust
fn read_entry(&self, logical_index: u64) -> Result<WalEntry, StorageError> {
    let sector_index = logical_index / WAL_ENTRIES_PER_SECTOR as u64;
    let entry_offset = (logical_index % WAL_ENTRIES_PER_SECTOR as u64) as usize;
    let byte_offset = entry_offset * WAL_ENTRY_SIZE;

    let mut sector_buf = [0u8; SECTOR_SIZE];
    virtio_blk::read_sector(absolute_sector, &mut sector_buf)?;

    // SAFETY: WalEntry is repr(C) and 64 bytes. The sector buffer is valid for reads.
    // read_unaligned handles any alignment mismatch between the buffer and the struct.
    let entry = unsafe {
        core::ptr::read_unaligned(
            sector_buf[byte_offset..].as_ptr() as *const WalEntry
        )
    };
    Ok(entry)
}
```

**Why `read_unaligned`?** Sector buffers are `[u8; 512]` with alignment 1. `WalEntry` may have alignment requirements > 1. Using `core::ptr::read` on a misaligned pointer is undefined behavior. `read_unaligned` performs a byte-by-byte copy that is always safe regardless of the source pointer's alignment.

**The inverse -- writing structs to buffers:**

```rust
// SAFETY: WalEntry is repr(C), 64 bytes. Copies struct bytes into the sector buffer.
unsafe {
    core::ptr::copy_nonoverlapping(
        &entry as *const WalEntry as *const u8,
        sector_buf[byte_offset..].as_mut_ptr(),
        WAL_ENTRY_SIZE,
    );
}
```

**When to use which:**

| Operation | Function | When |
|---|---|---|
| Read struct from byte buffer | `ptr::read_unaligned` | On-disk structs, network packets, DMA buffers |
| Write struct to byte buffer | `ptr::copy_nonoverlapping` | Serializing structs to sector buffers |
| Read struct from aligned memory | `ptr::read` | Stack/heap structs with known alignment |
| Read hardware register | `ptr::read_volatile` | MMIO registers (prevents optimizer elimination) |

---

## 3. Code Style and Organization

### 3.1 File Size Norms

AIOS kernel files follow standard Rust community size expectations, adjusted for kernel overhead:

| Range | Interpretation | Examples |
|---|---|---|
| < 100 lines | Small, focused utility | `bump.rs` (~44), `budget.rs` (~55), `heap.rs` (~68), `boot_phase.rs` (~68), `lsm.rs` (~4) |
| 100--300 lines | Typical module | `uart.rs` (~153), `timer.rs` (~219), `smp.rs` (~220), `wal.rs` (~187), `space.rs` (~196), `object_store.rs` (~256) |
| 300--500 lines | Larger subsystem | `pgtable.rs` (~455), `slab.rs` (~493), `virtio_blk.rs` (~420), `posix_bridge.rs` (~423), `service/mod.rs` (~414) |
| 500--800 lines | Complex module; consider splitting | `buddy.rs` (~680), `cap/mod.rs` (~599), `bench.rs` (~586), `sched/scheduler.rs` (~759), `block_engine.rs` (~783) |
| > 800 lines | Must split into submodules | `storage/mod.rs` (~885 — self-tests inflate; consider extracting tests), `syscall/mod.rs` (~802), `ipc/shmem.rs` (~1301) |

**Guidelines:**

- Aim for 200--500 lines per file.
- Consider splitting at approximately 600 lines. Split by extracting a logical sub-concern into its own file within the same directory.
- Kernel code runs approximately 50% larger than application code due to `// SAFETY:` comments and MMIO boilerplate. A 600-line kernel file is roughly equivalent to a 400-line application file in terms of logic density.

**IPC as a split example:** The original 2035-line `ipc/mod.rs` was split by concern into focused submodules (current layout and line counts):

```text
ipc/
  mod.rs          (747)  # Channel struct, CHANNEL_TABLE, create/destroy, re-exports, IPC Kit impl
  channel.rs      (780)  # ipc_call, ipc_recv, ipc_reply, ipc_send, ipc_cancel, timeout arming
  timeout.rs      (400)  # Timeout queue, sleep helpers, wakeup error delivery
  direct.rs       (405)  # Direct switch fast path, priority inheritance, reply switch
  scan.rs         (138)  # Read-only waker-table accessors for the tripwire's heartbeat scan B
  tests/
    mod.rs        (791)  # Test initialization, thread entries, test-only helpers
    bad_pid.rs    (172)  # Out-of-range pid self-test on the SharedMemoryShare path
    select_cap.rs (187)  # IpcSelect capability self-test
    syscall_args.rs (361) # Syscall argument hardening (#188) and shared memory errno (#190) self-test
    kit_errors.rs (281)  # IPC Kit error variants through KernelIpc (#190) self-test
    timeout_args.rs (77) # IpcCall/IpcRecv timeouts near u64::MAX through syscall_dispatch, on the PI pair (#217) self-test
    create_abi.rs (204)  # SVC 6 / SVC 20 return the new id and the creator's access handle (#163) self-test
    stale_id.rs   (376)  # Stale channel and region ids fail with EPIPE (#185); Shm cascade and borrow self-tests
    share.rs      (179)  # SharedMemoryShare delegation and Kit shmem_destroy self-test
    dead_thread.rs (124) # A thread that exits stays Dead self-test
    wake_token.rs (117)  # A wake between arm and block is kept as a token self-test
    wake_helper.rs (316) # The pid-1 helper thread that acts on a wait for the loop tests
    wait_loops.rs (667)  # Loop tests of the converted waits (outcome-only)
    lifecycle.rs  (577)  # Process exit, wait and reap, cascade, endpoint walk self-tests
  notify.rs       (640)  # Notification objects (signal/wait)
  select.rs       (258)  # IPC select (multi-wait)
  shmem.rs        (1301) # Shared memory regions, borrow and release, private memory (MemoryMap/MemoryUnmap)
```

**Scheduler as a split example:** The 840-line `sched/mod.rs` was split into:

```text
sched/
  mod.rs         (293)  # RunQueue, globals, thread allocation helpers, re-exports
  scheduler.rs   (759)  # schedule(), enter_scheduler(), timer_tick(), block/unblock
  wake.rs        (183)  # Wake token: prepare_block, cancel_block, wait_state
  init.rs        (286)  # Scheduler init, idle/test threads, load balancer
```

### 3.2 Module Structure Patterns

**Pattern 1: Simple re-export** -- for arch-specific modules

```rust
// From kernel/src/arch/aarch64/mod.rs
pub mod daif;
pub mod exceptions;
pub mod gic;
pub mod mmu;
pub mod psci;
pub mod timer;
pub mod trap;
pub mod uart;
```

No `use` statements. Submodules are accessed via their full path: `crate::arch::aarch64::uart::putc()`. This keeps the module boundary explicit and avoids ambiguity about where a symbol originates.

**Pattern 2: Shared/kernel split** -- types in `shared/`, logic in `kernel/`

Types that cross the kernel/UEFI-stub boundary live in the `shared` crate. The kernel re-exports them:

```rust
// From kernel/src/observability/mod.rs
pub use shared::{LogEntry, LogLevel, Subsystem};

// From kernel/src/ipc/mod.rs
pub use shared::{
    ChannelId, EndpointState, RawMessage, DEFAULT_TIMEOUT_TICKS,
    MAX_CHANNELS, MAX_MESSAGE_SIZE, RING_CAPACITY,
};
```

The `shared` crate is `no_std` and has zero kernel dependencies. This ensures the UEFI stub can use the same type definitions without pulling in kernel internals.

**Pattern 3: Feature-gated modules**

```toml
# From kernel/Cargo.toml
[features]
default = ["kernel-metrics"]
kernel-metrics = []
kernel-tracing = []
```

```rust
// From kernel/src/observability/trace.rs
#[macro_export]
macro_rules! trace_point {
    ($event:expr) => {
        #[cfg(feature = "kernel-tracing")]
        {
            $crate::observability::trace::record($event);
        }
    };
}
```

When `kernel-tracing` is disabled (the default), `trace_point!()` compiles to nothing -- zero runtime cost, zero binary size impact. Metrics (`kernel-metrics`) are enabled by default because they have low overhead and are needed for scheduler tuning.

**Pattern 4: Driver module** -- for device drivers

```text
kernel/src/drivers/
  mod.rs          (~3)   # Module doc comment + pub mod declarations
  virtio_blk.rs   (~490) # Full VirtIO-blk MMIO driver
```

Driver modules follow a flat structure: `mod.rs` contains a `//!` doc comment and `pub mod` re-exports, and each driver is a standalone file. The driver file owns a global `Mutex<Option<Device>>` static and exposes a public API (`init()`, `read_sector()`, `write_sector()`). No trait abstraction yet -- that comes when a second driver is added.

**Pattern 5: Storage subsystem** -- layered with clear dependency direction

```text
kernel/src/storage/
  mod.rs            (~885) # init(), run_self_tests() (11 test categories), re-exports
  block_engine.rs   (~740) # BlockEngine, Superblock, LZ4 compression, encryption integration
  wal.rs            (~199) # Wal struct, circular buffer, append/commit (WalEntry in shared crate)
  lsm.rs              (~4) # Re-export: MemTable/ObjectIndex/SpaceTable in shared/src/storage.rs
  object_store.rs   (~218) # object_create/read/delete, generate_object_id
  version_store.rs  (~296) # version_create/list/rollback, object_update (Merkle DAG)
  crypto.rs         (~139) # DeviceKeyManager, AES-256-GCM encrypt/decrypt, nonce counter
  space.rs          (~154) # space_create/list/get/delete, init_system_spaces, register_service
  posix_bridge.rs   (~377) # PosixSpaceBridge, open/read/write/close/stat/readdir/unlink, path mapping
  budget.rs          (~55) # Storage budget stats, pressure monitoring, quota enforcement
```

Dependency direction is strictly downward: `mod.rs` → `posix_bridge.rs` → `object_store.rs` / `version_store.rs` / `space.rs` → `block_engine.rs` → `wal.rs` + `lsm.rs`. The `budget.rs` module reads from `block_engine`'s superblock, MemTable, and ObjectIndex. The `crypto.rs` module is called by `block_engine.rs` for transparent encryption. The block engine calls into the VirtIO driver (`crate::drivers::virtio_blk`) for disk I/O. Shared types (`ContentHash`, `BlockLocation`, `StorageError`, `StorageBudget`, `PressureLevel`, `CompressionType`, POSIX types) live in `shared/src/storage.rs`.

### 3.3 Naming Conventions

AIOS follows standard Rust naming with strict consistency:

| Category | Convention | Examples |
|---|---|---|
| Functions | `snake_case` | `init_gicv3()`, `enable_slab_allocator()`, `advance_boot_phase()` |
| Types | `CamelCase` | `InterruptController`, `CapabilityToken`, `ThreadContext` |
| Constants | `SCREAMING_SNAKE` | `UART_PHYS`, `MAX_CORES`, `BOOTINFO_MAGIC` |
| Statics | `SCREAMING_SNAKE` | `SLAB_READY`, `PRINT_TURN`, `CHANNEL_TABLE` |
| Modules | `snake_case` | `boot_phase`, `observability`, `context_switch` |
| Enum variants | `CamelCase` | `LogLevel::Info`, `ThreadState::Blocked`, `Syscall::IpcCall` |
| Feature flags | `kebab-case` | `kernel-metrics`, `kernel-tracing` |

**Module-level doc comments** are required for every new file (except crate roots like `main.rs` and `lib.rs`, which use crate-level attributes instead). They describe the module's purpose, its role in the system, and reference the relevant architecture doc:

```rust
//! PL011 UART driver.
//!
//! Supports two modes:
//! 1. Early boot: hardcoded base 0x0900_0000 (QEMU pre-initialized).
//! 2. Post-DTB: full PL011 initialization from DTB-sourced base address
//!    with baud rate programming (required on real hardware).
```

```rust
//! Kernel observability: structured logging, metric counters, trace points.
//!
//! Replaces raw `println!()` with per-core ring-buffered structured logging.
//! Per observability.md SS2-4.
```

### 3.4 Documentation Standards

**SAFETY comments** follow the three-line format described in SS1 Tier 1. Here is the full example from `uart.rs` showing the pattern in context:

```rust
pub fn init_pl011(base: usize) -> Uart {
    // SAFETY: All writes are to PL011 MMIO registers at the DTB-provided
    // base address. The initialization sequence follows the PL011 TRM.
    // Writing to an invalid base would cause a synchronous data abort.
    unsafe {
        mmio_write32(base + UARTCR, 0);          // Disable UART
        // ... (wait for TX complete, flush FIFO) ...
        mmio_write32(base + UARTIBRD, 13);        // Baud rate integer divisor
        mmio_write32(base + UARTFBRD, 1);         // Baud rate fractional divisor
        mmio_write32(base + UARTLCR_H, 0x70);    // 8N1, FIFO enabled
        mmio_write32(base + UARTCR, 0x301);       // Enable UART + TX + RX
    }
    UART_BASE_ADDR.store(base, Ordering::Relaxed);
    Uart { base }
}
```

**Architecture doc references** appear in code comments to connect implementation details to the specification:

```rust
// PL011 register offsets (hal.md SS4.3)
const UARTDR: usize = 0x000;
```

```rust
//! Per observability.md SS2-4.
```

```rust
// Kernel virtual address space layout (memory.md SS3.1)
pub const KERNEL_BASE: usize = 0xFFFF_0000_0000_0000;
```

**Compile-time assertions** verify struct sizes and alignment:

```rust
const _: () = assert!(core::mem::size_of::<TrapFrame>() == 272);
const _: () = assert!(core::mem::size_of::<LogEntry>() == 64);
```

These catch layout regressions at compile time rather than producing silent data corruption at runtime.

**`#[allow(dead_code)]`** is used for code wired for future phases:

```rust
#[allow(dead_code)]
pub mod pgtable;  // Full API used in Phase 2+
```

This annotation is acceptable only for modules/functions that will be used in a subsequent phase. It must not be used to silence warnings about genuinely unused code.

---

## 4. Common Pitfalls

Each pitfall follows the format: Symptom, Root Cause, Do, Don't. These are real issues encountered during AIOS development.

### 4.1 NC Memory Atomics

**Symptom:** Core hangs during SMP bringup or on first `spin::Mutex::lock()` call. No exception output -- the core is stuck in an infinite loop.

**Root cause:** The Phase 1 identity map originally used Non-Cacheable Normal memory (edk2 MAIR Attr1=0x44). Atomic read-modify-write operations (`fetch_add`, `compare_exchange`, `swap`) compile to exclusive load/store pairs (`ldaxr`/`stlxr`). These instructions require the global exclusive monitor, which only works with Inner Shareable + Cacheable memory attributes. On NC memory, the exclusive store (`stlxr`) always reports failure, causing an infinite retry loop.

> **Current status (post-Phase 2 M8):** The TTBR0 identity map was upgraded to WB cacheable (MAIR Attr3) in Phase 2 M8. `spin::Mutex` and atomic RMW operations now work correctly on identity-mapped RAM. This pitfall remains relevant if you explicitly map memory as Non-Cacheable (device MMIO regions, framebuffer, etc.).

`spin::Mutex` internally uses `compare_exchange` to acquire the lock. Under contention (or even on first lock if the implementation uses a CAS loop), it hangs on NC memory.

**Do:**

```rust
// Safe on NC memory: plain load/store (compiled to ldar/stlr)
static FLAG: AtomicBool = AtomicBool::new(false);
FLAG.store(true, Ordering::Release);     // Compiles to: stlr
while !FLAG.load(Ordering::Acquire) {    // Compiles to: ldar
    core::hint::spin_loop();
}
```

**Don't:**

```rust
// HANGS on NC memory: exclusive load/store pairs
static COUNTER: AtomicUsize = AtomicUsize::new(0);
COUNTER.fetch_add(1, Ordering::Relaxed);  // Uses ldaxr/stlxr -- hangs

// HANGS on NC memory: spin::Mutex uses compare_exchange internally
static LOCK: spin::Mutex<u32> = spin::Mutex::new(0);
let guard = LOCK.lock();  // Hangs on first contended access
```

**Resolution:** After Phase 2 M8 upgrades the TTBR0 RAM blocks from NC (Attr1) to Write-Back cacheable (Attr3), all atomic operations and spinlocks work correctly. Until then, use only `load`/`store` with `Acquire`/`Release` ordering for inter-core synchronization.

### 4.2 TTBR Swap with MMU On

**Symptom:** CONSTRAINED UNPREDICTABLE behavior. Possible symptoms include cache corruption, data aborts at seemingly random addresses, or silent data corruption.

**Root cause:** Changing `MAIR_EL1` or `TCR_EL1` while the MMU is enabled violates ARM Architecture Reference Manual constraints. The CPU may use a mix of old and new attribute values for in-flight translations, causing cache corruption or aliasing.

**Do:**

```rust
// Swap TTBR0 only (keeps MAIR/TCR unchanged -- safe while MMU is on)
core::arch::asm!(
    "msr TTBR0_EL1, {ttbr0}",
    "isb",
    ttbr0 = in(reg) new_ttbr0,
);
```

**Don't:**

```rust
// UNDEFINED BEHAVIOR: changing MAIR while MMU is on
core::arch::asm!("msr MAIR_EL1, {}", in(reg) new_mair);

// UNDEFINED BEHAVIOR: changing TCR while MMU is on
core::arch::asm!("msr TCR_EL1, {}", in(reg) new_tcr);
```

**AIOS strategy:** Reuse edk2's MAIR and TCR configuration from Phase 1 onward. Build page tables with edk2-compatible attribute indices (Attr0=Device, Attr3=WB). Only swap TTBR0/TTBR1 (safe while MMU is on). Writing MAIR/TCR is only safe when the MMU is off -- which is the case during secondary core bringup (before `SCTLR_EL1` write).

### 4.3 TLBI Broadcast with Parked Cores

**Symptom:** System hangs after executing a TLB invalidation instruction. No exception output.

**Root cause:** Broadcast TLB invalidation instructions (any `tlbi` with the `IS` suffix, or `tlbi alle1`) combined with `dsb sy` or `dsb ish` wait for the invalidation to complete on ALL processing elements in the shareability domain. Secondary cores parked in a `wfe` loop never process the TLBI maintenance broadcast, so the `dsb` waits forever.

**Do:**

```rust
// During boot (secondary cores parked): local-only TLBI + non-shareable barrier
core::arch::asm!(
    "tlbi vmalle1",    // VM-local, non-broadcast
    "dsb nsh",         // Non-shareable barrier (this core only)
    "isb",
);
```

**Don't:**

```rust
// HANGS during boot: broadcast TLBI + shareable barrier
core::arch::asm!(
    "tlbi alle1",      // Broadcasts to all PEs in the inner shareable domain
    "dsb sy",          // Waits for ALL PEs to complete -- parked cores never do
    "isb",
);
```

**When broadcast is safe:** After all secondary cores are online and running on Write-Back cacheable memory (post-Phase 2 M8). The standard TLBI sequence for runtime use is:

```rust
// After all cores are online: broadcast is safe
core::arch::asm!(
    "tlbi vmalle1is",  // Inner-shareable broadcast
    "dsb ish",         // Wait for all cores in inner-shareable domain
    "isb",
);
```

### 4.4 Missing ISB After MSR

**Symptom:** Stale system register values are used. Exceptions may jump to the old vector table. MMU enable/disable may not take effect for several instructions.

**Root cause:** ARM processors are pipelined. `msr` writes a system register, but subsequent instructions may already be decoded and executing with the old value. `isb` (Instruction Synchronization Barrier) flushes the pipeline, ensuring all subsequent instructions see the new register value.

**Do:**

```rust
// ISB after registers that affect instruction fetch or translation
core::arch::asm!("msr VBAR_EL1, {}", in(reg) vbar);
core::arch::asm!("isb");  // Pipeline flush -- new VBAR takes effect immediately

core::arch::asm!("msr SCTLR_EL1, {}", in(reg) sctlr);
core::arch::asm!("isb");  // Pipeline flush -- MMU enable/disable takes effect
```

**Don't:**

```rust
// WRONG: no ISB after VBAR write
core::arch::asm!("msr VBAR_EL1, {}", in(reg) vbar);
// If an interrupt fires HERE, it may jump to the OLD vector table address!
```

**Registers requiring ISB after write:**

| Register | Controls | ISB required? |
|---|---|---|
| `VBAR_EL1` | Exception vector base | Yes |
| `SCTLR_EL1` | MMU enable, alignment checks | Yes |
| `TCR_EL1` | Translation control | Yes |
| `TTBR0_EL1` | User translation table base | Yes |
| `TTBR1_EL1` | Kernel translation table base | Yes |
| `CPACR_EL1` | FPU/NEON enable | Yes |
| `CNTP_TVAL_EL0` | Timer compare value | Yes (if followed by timer-dependent code) |
| `CNTP_CTL_EL0` | Timer enable/mask | Yes (if timing is critical) |

### 4.5 W^X Violations

**Symptom:** Security policy violation during code review or audit. Page is both writable and executable.

**Root cause:** A page table entry has both write permission and execute permission bits set. AIOS enforces Write XOR Execute (W^X) -- every page is either writable OR executable, never both. This policy prevents code injection attacks where an attacker writes shellcode to a writable page and then executes it.

**Do:**

```rust
// Correct: text segment is RX (read + execute, not writable)
// PTE bits: AP=RO, PXN=0, UXN=1
map_text(vaddr, paddr, pages);

// Correct: data segment is RW (read + write, not executable)
// PTE bits: AP=RW, PXN=1, UXN=1
map_data(vaddr, paddr, pages);
```

**Don't:**

```rust
// WRONG: page is both writable and executable
entry |= PTE_AP_RW;  // Writable
// Missing PXN/UXN bits -- page is also executable = W^X violation
```

**Reference:** `mm/kmap.rs` demonstrates correct permission separation for the kernel address space: `.text` = RX, `.rodata` = RO, `.data`/`.bss` = RW+XN, direct map = RW+XN, MMIO = Device+XN.

### 4.6 Forgetting DSB Before SEV

**Symptom:** Secondary core wakes from `wfe` but reads stale data from shared memory. May see zeroes instead of the expected stack pointer or entry point address.

**Root cause:** `sev` (Send Event) wakes cores from `wfe`, but does not guarantee that prior memory stores are visible to the woken core. ARM's relaxed memory model means stores may still be in the store buffer or write-combine buffer.

**Do:**

```rust
// Ensure all stores are committed to the coherency point before waking cores
core::arch::asm!("dsb sy");  // All stores visible to all observers
core::arch::asm!("sev");     // Wake all cores -- they will see the stores
```

**Don't:**

```rust
// WRONG: sev without dsb -- woken core may read stale data
SHARED_DATA.store(42, Ordering::Relaxed);
core::arch::asm!("sev");  // Core wakes but may see 0 instead of 42
```

### 4.7 Stack Alignment

**Symptom:** Alignment fault (`EC=0x25` in ESR_EL1) on the first function call after setting up the stack pointer.

**Root cause:** The AArch64 Procedure Call Standard (AAPCS64) requires 16-byte stack alignment at every public function boundary. If SP is not 16-byte aligned when a function is called, `stp`/`ldp` instructions that assume alignment will fault.

**Do:**

```asm
// Correct: ensure 16-byte alignment before any function call
mov sp, x1
and sp, sp, #~0xf    // Force 16-byte alignment
bl some_function      // Safe -- SP is aligned
```

**Don't:**

```asm
// WRONG: odd number of 8-byte pushes leaves SP misaligned
stp x0, x1, [sp, #-16]!   // SP aligned (pushed 16 bytes)
str x2, [sp, #-8]!         // SP now 8-byte aligned (not 16!)
bl some_function            // FAULT: misaligned stack
```

**In practice:** Always push/pop registers in pairs using `stp`/`ldp`. If you need to save an odd number of registers, pair the last one with `xzr` (zero register) to maintain 16-byte alignment.

### 4.8 DMA Memory Coherence

**Symptom:** VirtIO operations succeed on QEMU but fail silently on real hardware (Raspberry Pi 4/5). Reads return stale data; writes appear to be lost.

**Root cause:** QEMU's memory model is cache-coherent for DMA -- the virtual CPU and virtual devices share the same memory view. Real ARM hardware requires explicit cache maintenance for DMA buffers, or the buffers must be allocated from non-cacheable DMA memory.

**Do:**

```rust
// Allocate from the DMA pool (cache-coherent on QEMU; requires NC mapping on real hardware)
let frame = crate::mm::frame::alloc_dma_pages(order)?;

// Use DSB SY before device notification (ensures writes are visible to device)
core::arch::asm!("dsb sy");
unsafe { mmio_write32(base + VIRTIO_MMIO_QUEUE_NOTIFY, 0); }
```

**Don't:**

```rust
// WRONG on real hardware: kernel pool memory may be WB-cacheable
let frame = crate::mm::frame::alloc_pages(Pool::Kernel, order)?;
// Device sees stale cache lines, not the CPU's latest writes
```

**AIOS strategy:** The DMA pool (64 MB on QEMU 2G) is reserved for all device-facing buffers. The VirtIO driver allocates virtqueue descriptors and request buffers exclusively from DMA pages via `alloc_dma_pages()`. On QEMU this is functionally identical to kernel pool allocation, but the separation ensures correctness when porting to real hardware.

**Cross-reference:** Linux kernel DMA API documentation emphasizes that "coherent DMA memory does not preclude the usage of proper memory barriers" -- even with DMA-coherent memory, CPU store reordering requires `dsb sy` (equivalent to Linux's `dma_wmb()`) before the device reads the data.

### 4.9 VirtIO Ring Barrier Ordering

**Symptom:** VirtIO device intermittently misses requests, returns stale descriptors, or reports I/O errors. Works most of the time but fails under load.

**Root cause:** The CPU may reorder stores to the virtqueue available ring and the device doorbell (QUEUE_NOTIFY) register. If the device reads the available ring before the CPU's descriptor writes are visible, it processes stale or incomplete descriptors.

**Do:**

```rust
// Write descriptor chain into available ring
unsafe {
    let ring_ptr = (avail_virt + ring_offset) as *mut u16;
    core::ptr::write_volatile(ring_ptr, 0); // descriptor chain head
}

// Barrier BEFORE updating avail idx (VirtIO spec §2.7.13.1:
// "The driver MUST perform a suitable memory barrier before the idx update,
// to ensure the device sees the most up-to-date copy.")
core::arch::asm!("dsb sy");

// Publish new available ring index
unsafe {
    let avail_idx_ptr = (avail_virt + 2) as *mut u16;
    core::ptr::write_volatile(avail_idx_ptr, new_idx);
}

// Barrier BEFORE doorbell write (ensures device sees updated avail idx)
core::arch::asm!("dsb sy");

// Notify device (doorbell write)
unsafe { mmio_write32(base + VIRTIO_MMIO_QUEUE_NOTIFY, 0); }
```

**Don't:**

```rust
// WRONG: no barrier between ring update and doorbell
core::ptr::write_volatile(avail_idx_ptr, new_idx);
mmio_write32(base + VIRTIO_MMIO_QUEUE_NOTIFY, 0);  // Device may see old ring index
```

The VirtIO specification (§2.7.13.1) requires: "The driver MUST perform a suitable memory barrier before the idx update, to ensure the device sees the most up-to-date copy."

---

## 5. Build, Test, and Verification Workflow

### 5.1 Just Commands

AIOS uses [just](https://just.systems/) as its build system wrapper. All recipes are defined in the `justfile` at the repository root:

| Command | What it does |
|---|---|
| `just build` | Debug kernel build (`cargo build --target aarch64-unknown-none`) |
| `just build-release` | Release kernel build (`cargo build --release`) |
| `just build-stub` | Compile the UEFI stub (`cargo build -p uefi-stub --target aarch64-unknown-uefi`) |
| `just disk` | Create the 64 MiB FAT32 ESP disk image with UEFI stub + kernel ELF |
| `just create-data-disk` | Create 256 MiB raw data disk image for VirtIO-blk storage (if not exists) |
| `just run` | Build everything and launch QEMU with edk2 UEFI firmware |
| `just run-display` | Same as `run` but with a graphical window (for framebuffer testing) |
| `just run-direct` | Phase 0 mode: direct `-kernel` boot, no UEFI (quick debugging) |
| `just debug` | Launch QEMU paused with GDB server on `tcp::1234` |
| `just soak` | Boot N times in a row (or interleave 2–4 checkouts with `--arm`) and classify each boot (PCZERO/PANIC-LOCK/PANIC/EXCEPTION/WEDGE-STUCK/WEDGE-ALIVE/INCONCLUSIVE/DEGRADED/CLEAN); see §5.6 |
| `just test` | Run host-side unit tests (shared crate only; excludes the tools crate, which is tested separately with `cargo test -p aios-tools`, CI's Tools (host) job) |
| `just tools` | Build the host tools binary (`cargo build --release -p aios-tools --target-dir target/tools`), then install it at `target/tools/installed/aios` by atomic rename, with the provenance stamp `installed/aios.stamp` beside it; `.claude/hooks/aios` runs it (in a worktree, the shim runs the main checkout's build; to test a branch's own build, set `AIOS_TOOLS_BIN=$PWD/target/tools/installed/aios`) |
| `just clippy` | Run clippy on kernel and stub targets with `-D warnings`, plus host clippy on the tools crate |
| `just fmt` | Format code with `cargo fmt` |
| `just fmt-check` | Check formatting without modifying files (CI mode) |
| `just check` | **CI gate**: `fmt-check` + `clippy` + `build` + `build-stub` |
| `just audit` | Audit dependencies for known vulnerabilities (RustSec) |
| `just deny` | Check dependency policy (licenses, bans, advisories) |
| `just miri` | Run Miri on the shared crate (detects undefined behavior in unsafe code) |
| `just security-check` | `audit` + `deny` + `miri` |
| `just clean` | Remove build artifacts and disk image |
| `just docs-check` | Report docs drift not in `scripts/docs/baseline.json` (exit 1 if any); `--all` lists every finding, `--update-baseline` accepts the current ones |
| `just docs-check-all` | List every docs drift finding, baselined and new |
| `just brief` | Orient a session: git state, open PRs and their merge-ready verdicts, CI, soak results, handoff, next step and docs drift (`aios brief`, run through the checkout's shim, which runs the main checkout's build; `--no-fetch` skips the fetch) |
| `just checkpoint` | Commit the work in progress and push the `claude/*` branch; `--handoff saved` records that a handoff was written (`aios checkpoint`, run through the checkout's shim, which runs the main checkout's build; the shim rebuilds a stale binary first and exits 3 only if that rebuild fails) |

**Note:** `just run`, `just run-display`, and `just debug` depend on `create-data-disk` and include VirtIO data disk QEMU flags (`-drive if=none,id=data0,file=data.img,format=raw -device virtio-blk-device,drive=data0`).

**Daily workflow:**

```bash
# Edit code, then verify it compiles
just build

# Full CI check before committing
just check

# Run unit tests
just test

# Test with QEMU (boots the full kernel)
just run
# Exit QEMU with: Ctrl-A X
```

#### PR review (`aios loop review`)

`aios loop review` reviews open pull requests with `claude -p` stages and reports findings and an advisory merge verdict. It is read-only on GitHub and in history: it writes nothing to GitHub and commits or pushes nothing. Locally it fetches the PR head and uses a temporary round worktree. Run it from the main checkout through the shim (a run spends model budget and can take more than 10 minutes), or use `/justin:review <PR>` in a session:

```bash
.claude/hooks/aios loop review 280 149    # one round per PR, in this order
```

- **Needs:** `CLAUDE_CONFIG_DIR` set (the loop refuses the default account config), `gh` authenticated, and a fresh `target/tools/installed/aios` built from merged inputs. The shim builds a missing or stale binary in the foreground and exits 3 if it cannot, if the build is dirty, or if `AIOS_TOOLS_BIN` is set.
- **Output:** one block per PR, then the paths of `report.json` and `report.md` under `$(git rev-parse --git-common-dir)/aios-agent/loop/pr-<n>/run-<epoch>/`. Exit 0 means every PR is clean and ready, 1 any finding, `incomplete`, `pending`, `needs-human` or refusal, 2 a usage or internal error, 4 a stop (the `STOP` file, an `agent-stop` issue or label problem, or a QEMU quiet window).
- **Prompts and config** are `scripts/agent/prompts/*.md` and `scripts/agent/loop-config.json`. The loop reads them from `origin/main`; to try a change before it merges, build the branch (`cargo build --release --locked -p aios-tools --target-dir <dir>`) and run that binary directly with `--tree <worktree>`. A binary other than `<main>/target/tools/installed/aios` runs only with `--tree`.
- **Tests:** `cargo test -p aios-tools --test loop_scenarios` runs the scenarios against fake `gh` and `claude` executables, and each scenario asserts the read-only invariant. Never point a test at the real `gh` or `claude`.

The runbook section is [agent-loop.md](agent-loop.md#pr-loop-r2a).

### 5.2 Quality Gates

Every milestone must pass the gates in [rule 02](../../.claude/rules/02-quality-gates.md), which holds the one gate table: Compile, Check, Test, Tools (when `tools/` changed), QEMU (a one-boot soak through the host QEMU lock, rule 11), CI, Objdump and EL, each with its command and pass condition. Rule 02 also defines the audit loop that runs before a PR is marked ready.

**Common failures and fixes:**

| Failure | Cause | Fix |
|---|---|---|
| `unused variable` warning | Clippy strict mode (`-D warnings`) | Prefix with `_` or remove the variable |
| `unsafe` without SAFETY comment | Code review / clippy custom lint | Add the three-line SAFETY comment |
| Test timeout in CI | QEMU boot regression | Check recent changes to `boot.S` or `kernel_main` init sequence |
| CI format check failure | Uncommitted formatting changes | Run `just fmt` then commit the changes |
| Clippy `dead_code` warning | Function added for future phase | Add `#[allow(dead_code)]` with a comment explaining which phase uses it |

### 5.3 QEMU Verification

After `just run`, QEMU boots with edk2 UEFI firmware and launches the kernel. The kernel outputs diagnostic information over the serial console (UART).

**Controls:**

| Shortcut | Action |
|---|---|
| `Ctrl-A X` | Exit QEMU immediately |
| `Ctrl-A C` | Switch to QEMU monitor (type `quit` to exit, or `info mtree` for memory map) |
| `Ctrl-A H` | Show QEMU multiplexer help |

**Matching acceptance criteria:** Phase docs specify exact UART strings to verify. Example acceptance criteria:

```text
Acceptance: `just run` shows:
  AIOS kernel booting...
  BootInfo at 0x..., magic OK
  EL: 1
```

Match the string patterns (literal text), not exact hex addresses (which may vary between boots or QEMU versions). The `0x...` notation indicates a variable hex value.

**Timeout:** If the kernel does not produce the expected output within approximately 10 seconds, something is wrong. QEMU boots in under 2 seconds on modern hardware.

### 5.4 Host-Side Tests

The kernel crate is `no_std` and cannot run host tests directly. All testable logic lives in the `shared` crate, which compiles for both the kernel target and the host. The host-only tools crate is tested separately with `cargo test -p aios-tools` (CI's Tools (host) job, which needs full git history):

```bash
# Run all shared crate tests
just test

# Equivalent manual command:
cargo test --workspace --exclude kernel --exclude uefi-stub --exclude aios-tools --target-dir target/host-tests
```

Currently 887 tests across: `boot`, `cache`, `cap`, `collections`, `compositor`, `font`, `gic`, `gpu`, `input`, `ipc`, `kaslr`, `kits`, `lock`, `memory`, `observability`, `sched`, `storage`, `syscall`, `tripwire`.

**Adding a new test:**

```rust
// In shared/src/collections.rs
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_queue_push_pop() {
        let mut q = FixedQueue::<u32, 4>::new();
        assert!(q.push(42).is_ok());
        assert_eq!(q.pop(), Some(42));
    }

    #[test]
    fn fixed_queue_overflow() {
        let mut q = FixedQueue::<u32, 2>::new();
        assert!(q.push(1).is_ok());
        assert!(q.push(2).is_ok());
        assert!(q.push(3).is_err());  // Queue full
    }
}
```

Test modules are placed inside the `shared` crate source files alongside the code they test. The `kernel` crate does not contain `#[cfg(test)]` modules -- kernel logic is tested via QEMU boot verification and through the shared crate's unit tests for any extractable logic.

### 5.5 Extracting Kernel Logic for Host Testing

A key testing strategy in AIOS is extracting pure logic from `kernel/` into `shared/` so it can be tested on the host. This was used extensively in Phase 3 to add 83 tests for capabilities, IPC types, memory utilities, and service types.

**What can be extracted:** Any function or data structure that does not depend on kernel-specific state (hardware registers, global statics, inline assembly, interrupt context). Good candidates include:

- Data structure methods (e.g., `CapabilityTable::grant/revoke/attenuate`)
- Pure computation (e.g., `order_for_pages()`, `ticks_to_ns()`)
- Validation logic (e.g., `validate_user_va()`, `Capability::permits()`)
- Type definitions with associated constants (e.g., `SelectEntry`, `ServiceName`)

**What cannot be extracted:** Functions that depend on kernel globals (`CHANNEL_TABLE`, `PROCESS_TABLE`), call assembly intrinsics, or interact with hardware.

**Dependency injection pattern:** When a function is mostly pure but has one kernel dependency, inject it as a parameter:

```rust
// BEFORE (in kernel): calls kernel-only new_token_id()
pub fn attenuate(&mut self, handle: CapabilityHandle, ...) -> Result<...> {
    let new_id = crate::cap::new_token_id();  // AtomicU64 in kernel
    // ...
}

// AFTER (in shared): caller provides the ID
pub fn attenuate(&mut self, handle: CapabilityHandle, ..., new_id: CapabilityTokenId) -> Result<...> {
    // Pure logic — no kernel dependencies
}
```

The kernel call site provides the injected value:

```rust
// kernel/src/syscall/mod.rs
let new_id = crate::cap::new_token_id();
proc.cap_table.attenuate(handle, new_cap, new_expiry, pid, new_id)
```

**Test helper pattern:** Create helpers at the top of the test module for common setup:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn make_token(id: u64, cap: Capability) -> CapabilityToken {
        CapabilityToken {
            id: CapabilityTokenId(id),
            capability: cap,
            holder: ProcessId(1),
            // ... sensible defaults
        }
    }

    #[test]
    fn grant_and_retrieve() {
        let mut table = CapabilityTable::new();
        let token = make_token(1, Capability::ChannelCreate);
        let handle = table.grant(token).unwrap();
        assert!(table.get(handle).is_some());
    }
}
```

**`no_std` test constraints:** The `shared` crate is `no_std` with `extern crate alloc`, so tests can use `Vec` and heap-backed data structures (the host test runner provides an allocator). Fixed-size arrays are preferred where practical, but `alloc` types are fine for data structures that need dynamic sizing (e.g., `MemTable`, `ObjectIndex`). The `#[cfg(test)]` module inherits the parent's `no_std` setting but `cargo test` links the standard library, so `assert_eq!` and `#[should_panic]` work normally.

**Current test distribution (887 tests):**

| Module | Tests | Coverage |
|---|---|---|
| `compositor` | 145 | Surface state machine, Z-order, damage tracking, focus history, hit zones, input routing (shell keyboard focus drop), title truncation, command/event wire format, `CompositorRequest` factories and per-client `effective_channel`, shell clock/percent formatting, Taskbar layout and pointer hit-test, Super-tap edge detection, Workspace render modes, shell redraw gating, frame-window summary |
| `storage` | 122 | Content types, block locations, VirtIO constants, struct sizes, WAL entry, CRC-32C, MemTable, ObjectIndex, SpaceTable, POSIX types, compression, budget, pressure levels, space quotas |
| `cap` | 96 | Capability permissions, token lifecycle, table grant/revoke/cascade/attenuate/list, attenuation (no Create to Access, expiry inheritance), `mint_child`, `revoke_all`, `share_decision` (foreign reserve, delegatable rule, failure order) |
| `ipc` | 82 | Channel and shared-memory ids (slot and generation layout, `next_generation`, retirement), `ChannelId::index`, message validation, select entries and the `RawSelectEntry` wire format, service names, user VA checks (page 0 rejected), timeout deadlines (`deadline_after`: `u64::MAX` and sums reaching it unbounded) |
| `kits` | 43 | Kit trait dyn-compatibility, capability/IPC error i64 conversions and round trips (`IpcKitError::from_code`), memory PagePermissions W^X validation, compute surface types, storage re-exports |
| `tripwire` | 43 | Tripwire line writer (golden `Full` line, `NonZero` omission, token count, hazard strings, maximum length), key catalogue and widths, `put_dec`/`put_hex`, the lock re-entry message bound, `classify_pc`, scan masks and `classify_slot`, two strikes and edge counting, the N2 reply/send classification, per-CPU counter rows, `wait_word_bad` |
| `memory` | 41 | Buddy math, pool config, order_for_pages, ticks_to_ns, BenchStats |
| `input` | 37 | evdev constants, keycode and keymap translation, modifiers, absolute-to-display scaling, VirtIO input struct layout |
| `observability` | 36 | Log level ordering, subsystem tags, log message splitting over a head and continuation entry, drain-side joining, lost-entry marks and the drain line limit |
| `syscall` | 31 | Syscall numbering, IpcError codes and `TryFrom<i64>`, `id_arg`, `cap_handle_arg` and `flags_arg` register decoding |
| `gpu` | 28 | GPU command/response wire format and sizes, fence tracker, pixel formats, error status mapping |
| `gic` | 28 | GICv3 timer PPI setup: register offsets, `PpiConfig` INTID and priority rules (non-zero, below the 0xF0 mask floor, low nibble clear), the per-flag readback check under `DS` = 1 and `DS` = 0, the `GICR_WAKER` wake steps, `GICD_CTLR.DS`, the `[smp]` field values and failed-flag names |
| `sched` | 61 | Thread state and transitions, scheduler class, CpuSet, resource limits, priority, `ProcessId::index`, the wake token (`WaitState`, `wake_action`, `block_action`) checked over every state, word and interleaving, process state and `process_wait_action` |
| `collections` | 23 | FixedQueue (including `iter`/`contains`), RingBuffer edge cases |
| `boot` | 22 | BootInfo validation, EarlyBootPhase ordering, memory descriptors |
| `lock` | 19 | Owner-stamp codec, the re-entry `classify` table, `read_stamp` and waiter-side models (exhaustive CPU switches), `StampedLock` CAS/release and the consistent holder snapshot, a threaded test (Miri-sized) |
| `cache` | 14 | `CTR_EL0` decode (DminLine, IDC, DIC), per-cache-line address walk over a range |
| `kaslr` | 11 | KASLR slide computation, alignment, bounds |
| `font` | 5 | PSF1 header geometry (mode before charsize), PSF1 to PSF2 conversion, rejection of PSF2 input, truncated fonts and wrong output lengths |

### 5.6 Boot Soak Testing (`just soak`)

A single `just run` cannot tell you whether a change affects intermittent boot failures: a crash that hits 7 boots in 10 will still miss some boots. `just soak` (backed by `aios soak` in the `tools/` crate) builds the ESP once, boots it N times in a row with the same QEMU arguments as `just run` (text mode) or `just run-gpu` plus `-display none` (gpu mode), and classifies every boot. Use it to measure a failure rate before you change anything, and again after.

```bash
just soak                                  # 10 text-mode boots x 75 s
just soak runs=20 secs=75                  # baseline-sized sample
just soak mode=gpu runs=10                 # VirtIO-GPU + input devices
just soak runs=5 secs=90 report_only=1     # exit 0 even if boots fail (used by CI)
just soak --no-build --reuse-data          # boot the existing image on data.img
just soak --arm ../aios-base --arm .       # interleave two checkouts (below)
just soak --help                           # all options
```

Each boot's QEMU runs in its own process group under the harness, which sends the group SIGTERM when `secs` run out and SIGKILL 10 s later if it is still running. QEMU's exit status is recorded as `timeout(1)` reported it: 124 when the time limit stopped it, 137 when SIGKILL was needed. No external `timeout` is needed. A soak exits 0 when every boot is `CLEAN` (or with `report_only=1`), 1 when some boot is not, and 2 on a usage or setup error (a setup error exits 2 even with `report_only=1`); interleave mode (below) has its own statuses. Ctrl-C (SIGINT), SIGTERM, SIGHUP and Ctrl-\ (SIGQUIT) stop the running QEMU and remove the scratch directory before the harness exits with 130, 143, 129 or 131. SIGKILL cannot be caught: a harness killed by it leaves that boot's QEMU running until you kill it by hand, so stop a soak with one of the other four. The harness catches these four even when it started with them ignored, unlike the script, which inherited an ignored signal: `nohup aios soak`, or a soak run as a background job of a non-interactive shell, still stops on SIGHUP, SIGINT or SIGQUIT, so run a long soak under `setsid`, `tmux` or `screen`. Ctrl-Z (SIGTSTP) suspends QEMU along with the harness, and on resume the boot's time limit and the timings in its footer are moved back by the time spent stopped, so a stopped stretch never hides a stall. SIGSTOP cannot be caught either, and SIGTTIN or SIGTTOU (a background soak touching the terminal) is not: each stops only the harness, and QEMU runs on past its time limit until the harness is continued. Each boot gets a freshly zeroed, sparse 256 MiB data disk (`--reuse-data` switches to the shared `data.img`, as `just run` uses). The ESP is snapshotted so rebuilding during a soak does not change the bits under test, and `summary.md` records the sha256 of the kernel ELF inside that snapshot (with a warning if it differs from `target/`, e.g. a stale `aios.img` under `--no-build`). The snapshot and the fresh data disks live in a private `.scratch.*` directory inside the output directory, removed on exit. The firmware comes from `AIOS_EDK2_FW` or the justfile default.

Results go to `target/soak/<timestamp>-<mode>/`. Override with `out=DIR`, which must be new or empty and must not be the repository root, so the harness never overwrites or deletes files it did not create. `just soak` runs in the directory you invoke `just` from, so a relative `out=` (or `--classify` path) resolves there, not at the repository root. Results in a PR worktree are ignored files that git deletes with the worktree; `/merge-and-cleanup` copies them to the main checkout as `target/soak/pr<number>-<run>` before merging.

`just soak` first builds the checkout's own `aios` (`just tools`, into that checkout's `target/tools/`) and runs it, unlike the recipes that go through `.claude/hooks/aios` and run the main checkout's build. From a PR worktree, both the kernel and the harness that classifies it therefore come from the worktree, so in a single soak the commit in `summary.md` (with `-dirty` for uncommitted changes, `tools/` included) identifies both, as the script's did. With `--arm` (below), the top-level `summary.md`'s Harness row names the classifier (its commit, read when the soak starts, before any arm build, `-dirty` only when the invoking checkout holds uncommitted, untracked or ignored host-tools build inputs, the files `just tools` stamps `source dirty` for, so an arm's uncommitted kernel edits there do not mark it; a note follows when the `.claude/hooks/aios` shim's freshness test would call the binary stale, that is when its `installed/aios.stamp` does not name that commit (as with a direct `aios soak` after a pull without `just tools`), when a build input is newer than the binary (an edit made or reverted since the build), or when the stamp says `source dirty` and no cause of that remains, and when the binary has no stamp) and each `arm-X/summary.md` names only that arm's kernel commit. The recipe runs a hard link to `installed/aios` (and its stamp) made for the soak in `target/tools/.soak.XXXXXX/`, as the shim's guard does, so a `just tools` in that checkout during the soak cannot swap the binary the Harness row checks: the row's path is that link, removed when the soak ends. A failed tools build stops the soak; there is no fallback to an older binary.

| File | Contents |
|---|---|
| `run-NN.log` | Raw serial output of boot NN, plus a trailing `[soak] meta` line with QEMU's exit status (`qemu_rc`), `elapsed` seconds, and the harness timing: seconds into the boot at which the kernel started (`kstart`), the first heartbeat (`hb_first`), the Gate 1 bench header (`bench_start`) and `=== Gate 1 Complete ===` (`g1done`) appeared, and the heartbeat last advanced (`hb_last_advance`); -1 means never. `hb_max_gap` is the longest wait between two heartbeat advances after the bench completed (-1 if it never did) |
| `summary.tsv` | One row per boot, with a header line; read it by column name. The first 22 columns predate crash-fix step 1a: class, last heartbeat tick, stall, the timing above (`g1done_s`, `hb_max_gap_s`, ...), markers, `lb_last`, detail, first fatal line, last three kernel INFO lines, log. Then the Gate 1 IPC line's `ipc_avg_us` and `ipc_iters`; a `PANIC-LOCK`'s `reentry_lock`, `reentry_ctx` and `reentry_holder_irqs`; the `[tripwire-ev]` lock event counts `ev_ph`, `ev_self`, `ev_self_irq` (`kind=self` with `ctx=irq` or `irq-exit`) and `ev_stuck`; from the last complete `[tripwire]` line ([observability.md §6.5](../kernel/observability.md)), `tw_v`, `tw_src`, `tw_cpu`, `tw_t`, `tw_ncpu` and one `tw_<key>` per key of the `v=1` and `v=2` catalogues joined by name (the same list as `Key::ALL` today; the comma list as printed, `0` for a key the line leaves out); `g1_elrmm` from the last complete `src=g1` line; and last the two whole lines, `g1_line` and `tw_line`. A `v=1` line is decoded with the frozen step-10 catalogue (`tools/src/cmd/soak/schema_v1.rs`) and a `v=2` line with `shared`'s, so logs from before capability-lifetime step 11 still read. `-` means unreadable or no such line; a line of any other schema version fills only `tw_v` and `tw_line`. `tw_t` beside `last_tick` shows a stale line |
| `summary.md` | Host/commit metadata, class counts, 95% Wilson interval for the CLEAN rate, the mean of `ipc_avg_us` over CLEAN boots, the tripwire counters by class (per class, "boots with a non-zero value / sum", or "/ max" for a gauge; a per-CPU key also gets a row summing its CPUs; `v=1` and `v=2` boots share rows joined by key and index name, so `ubrun[cancel]` is one row for both), per-boot table (with each boot's tripwire `src`) |
| `build.log` | Output of `just disk` |

**Classes.** Every boot gets exactly one class. The precedence is: UEFI stub never ran (`INCONCLUSIVE`) > `PCZERO` / `PANIC-LOCK` / `PANIC` / `EXCEPTION` > QEMU killed by a signal (`INCONCLUSIVE`) > `WEDGE-STUCK` / `WEDGE-ALIVE` / cut short (`INCONCLUSIVE`) > `DEGRADED` > `CLEAN`. So fatal reports take precedence over heartbeat state. If a log holds several fatal reports, the earliest decides the class, because later reports (for example a data abort after a panic) are usually fallout. `WEDGE-STUCK` and `WEDGE-ALIVE` split the former `WEDGE`, `PANIC-LOCK` splits off `PANIC`, and `DEGRADED` splits off `CLEAN` (crash-fix step 1a); soaks from before that report the old names, and a subclass folded to its base class gives exactly the old class.

| Class | Rule |
|---|---|
| `PCZERO` | An exception report with `ELR=0x0000000000000000`: the CPU jumped to address 0. The exception and panic handlers write without a lock, so output from other CPUs can split a report; the ELR is looked for up to 3 lines below the `EXCEPTION[CPU n]:` prefix. An instruction abort with FAR=0 (`EC=0x20`/`0x21` with `FAR=0x0000000000000000`, or `Instruction Abort at 0x0000000000000000`) is the same evidence |
| `PANIC-LOCK` | A `PANIC` whose joined first fatal line contains `lock re-entry:`: crash-fix step 1b's lock detector. The panic handler prints `PANIC: panicked at <file>:<line>:<col>:` and the message on the next line, and the harness joins the two. The lock, `ctx=` and `holder_irqs=` are parsed from the message. A `lock re-entry:` panic after an earlier fatal report keeps that report's class |
| `PANIC` | Any other `PANIC:` line from the kernel panic handler (the message on the next non-empty line is captured too) |
| `EXCEPTION` | Any other exception report: `EXCEPTION[CPU n]:` (EL1), `DATA ABORT (EL0)`, `INST ABORT (EL0)`, `UNKNOWN EXCEPTION (EL0)`, or an edk2-format `Synchronous Exception at 0x...` report from the firmware or the UEFI stub. A report whose prefix was itself split by another CPU's output is still caught (detail: "report prefix split by other output"): by its register fields (`ESR=0x.. EC=0x..` or `EC=0x.. FAR=0x.. ELR=0x..` for EL1, `(EL0): FAR=0x` / `(EL0): EC=0x` for EL0), or by a `Data Abort at 0x` / `Instruction Abort at 0x` line with no EL1 report in the 4 lines above it |
| `WEDGE-STUCK` | No fatal report, the boot misses rule 1 or 2 below (the CPU 0 heartbeat never printed, stayed at `tick=0`, or stopped), and it had more than `stall_secs` to meet it |
| `WEDGE-ALIVE` | No fatal report, the heartbeat kept running, but the boot misses rule 3 (the Gate 1 bench never completed) with more than `stall_secs` to meet it, or rule 4 (gpu markers missing) |
| `INCONCLUSIVE` | Not a result about the kernel, so left out of the CLEAN rate. Either the UEFI stub never ran, QEMU was killed by a signal, or the boot was cut short (see below) |
| `DEGRADED` | No fatal report and rules 1–4 below hold, but not rule 5: the Gate 1 IPC line reports a count other than 10000 iterations (fewer round trips, e.g. `(0 iters)`), is missing, or is cut before `(N iters)`. The console line and the per-boot table show `IPC <N> iters` or `IPC iteration count unreadable` ahead of the detail, and `summary.tsv` has the count in `ipc_iters`; the detail itself is `CLEAN`'s |
| `CLEAN` | No fatal report and every condition below holds |

**Not a boot result.** Two cases are `INCONCLUSIVE` whatever the heartbeat shows:

- *The UEFI stub never ran*: the log has no `AIOS UEFI stub` line and no kernel output, whatever QEMU's exit status. QEMU failed to start, or the firmware never loaded the stub (for example an `AIOS_EDK2_FW` that enforces Secure Boot and rejects the unsigned stub, a stale or corrupt `aios.img`, or the firmware dropping to the UEFI shell). A firmware exception in that phase is included. On the first boot of a soak this is a setup error instead: the harness stops with exit status 2, even with `report_only=1`. A stub that ran but never started the kernel (for example a stub panic) stays a `WEDGE-STUCK`, "kernel never started".
- *QEMU was killed by a signal* before the time limit, with no fatal report before it: exit status above 128 other than the harness's own (124 when the time limit stopped it, or 137 once SIGKILL follows SIGTERM at the limit), or 137 before the limit (a SIGKILL from outside, such as the OOM killer). The silence that follows is not the kernel's doing. An early exit with a status of 128 or below (QEMU ending on its own) is still judged by the rules below, with a "qemu exited before the time limit" note.

**Heartbeat rule.** CPU 0 prints `[heartbeat] tick=N` every 1000 timer ticks. The tick count lags wall time when the host is loaded, so the harness does not compute an expected tick. Instead it polls the log once a second and records the wall-clock times at which the kernel started, the first heartbeat, the bench header and `=== Gate 1 Complete ===` appeared, and a new heartbeat last appeared. A boot is `CLEAN` only if all of these hold:

1. The heartbeat advanced past `tick=0`. The Gate 1 bench waits 500 ticks, prints its header, then runs its IPC loop with IRQs on, on whichever CPU runs the bench main and server threads (enqueued on and pinned to CPU 0, capability-lifetime step 4). A heartbeat stuck at `tick=0` means CPU 0 took no timer interrupt after that point; when the bench header follows it, the usual cause is CPU 0's timer IRQ spinning forever, IRQs masked, on a lock that the thread it interrupted holds, such as `THREAD_TABLE` during the bench's IPC ("heartbeat stuck at tick 0 after the Gate 1 bench started"; [crash-fix ADR](../knowledge/decisions/2026-09-22-jl-crash-fix-preemption-and-fp.md) H3). From crash-fix step 1b that re-entry panics with `lock re-entry:` instead of spinning. A heartbeat past `tick=0` does not show that the bench finished, hence rule 3.
2. A new heartbeat arrived within the last `stall_secs` (default 15 s) before the planned end of the boot (`secs`). Silence is measured to that planned end, not to QEMU's actual exit, which follows the harness's SIGTERM by about 1 s (up to 10 s if SIGKILL is needed). A QEMU process that exits early counts as silent for the rest of the planned time.
3. The log contains `=== Gate 1 Complete ===`. The bench can hang while the timer keeps running (seen under TCG in CI, with heartbeats reaching tick 79000), so a live heartbeat alone does not mean the boot is healthy. Such a boot is reported as "heartbeat alive but the Gate 1 bench never completed". A completed bench must also have done all its round trips (rule 5).
4. In gpu mode, the log contains `GpuReady`, `InputReady` and `display handoff complete` (all printed before the bench); otherwise "gpu markers missing".
5. The first `[bench] IPC round-trip (same core): avg=N us, ... (N iters)` line reports `(10000 iters)`, the bench's `IPC_ITERATIONS` (`kernel/src/bench.rs`; a tools test keeps the two in step). A boot that meets rules 1–4 but not this one is `DEGRADED`: fewer round trips (`(0 iters)` is step 1b's Gate 1 FAIL), or an IPC line that is missing or cut before its count. `G1PASS` is not required, because the IPC latency threshold can legitimately fail on a slow or loaded host. The `avg=` figure (`ipc_avg_us`) is whole microseconds, truncated by the kernel's integer division, so a mean over boots has a resolution of 1 µs per boot.

**Wedge or cut short.** A boot that misses rule 1 or 2 is a `WEDGE-STUCK`, and one that misses rule 3 a `WEDGE-ALIVE`, only if it had more than `stall_secs` to get there, measured to the planned end of the boot from its last progress: the last heartbeat advance for rules 1 and 2 (before any heartbeat: the kernel start, or failing that QEMU start), and the bench header for rule 3 (before the header: the first heartbeat). Otherwise it is `INCONCLUSIVE`, for example a kernel that started late on a loaded host. Missing gpu markers (rule 4) are always a `WEDGE-ALIVE`, since they only matter once the bench has completed. The harness warns when `secs` is less than `stall_secs` + 20 s, because QEMU start to the bench takes about 6–8 s. A wedge that starts within the last `stall_secs` of a boot goes unnoticed, so the effective observation window is roughly `secs − boot time − stall_secs`.

**Per-boot diagnostics.** Each boot records the last heartbeat tick, the markers it reached (`EL1`, `BOOT` = "Boot sequence complete", `G1PASS`, `G1DONE`, and in gpu mode `GPU`, `INPUT`, `HANDOFF`), the first fatal line, and the last three kernel INFO lines before the failure. It also records `lb_last`, which says whether the last of those lines was a `Load balance: migrated` message. Treat the INFO lines and `lb_last` as hints only: CPU 0 drains INFO lines from per-CPU rings asynchronously, so lines logged just before a fatal report can appear after it (or never), and `lb_last` is not recorded for `CLEAN` boots, so it has no baseline rate. The footer's `hb_max_gap` traces CPU 0 stalls that recovered after the bench completed, which the class does not capture; when it exceeds `stall_secs` the detail says "heartbeat paused Ns after the bench completed". It has the harness's 1 s polling resolution. The deterministic self-test warnings (`denied ChannelAccess(S.G)`, 8 per boot, where `S.G` is the slot and generation of the channel id, and from the #188/#190 syscall-argument and Kit errno self-tests `denied SharedMemoryCreate`, `denied SharedMemoryAccess(N)`, `shm_create: W^X violation`, `shm_map: flags not subset of max_flags` and `shm_unmap: not mapped`) and the edk2 noise before the stub do not affect classification.

**Re-classifying saved logs.** `just soak --classify LOG...` runs the same classifier on existing logs. Logs written by the harness carry their timing in the `[soak] meta` line (footers from before `kstart`/`hb_first`/`bench_start` existed fall back to `WEDGE-STUCK` or `WEDGE-ALIVE` where those times would be needed). Any other serial log is classified from its content alone, which cannot detect a heartbeat that stops after `tick=0` or tell a cut-short boot from a wedge. With `--out DIR` (`out=DIR`; new or empty, as for a soak), it also writes `summary.tsv` and `summary.md` for those logs through the soak's own report code: the boots are numbered in the order given, the `log` column holds each path as given, the timing columns come from each log's `[soak] meta` line (`-` without one), and the settings a set of logs cannot tell (commit, QEMU, firmware, host, load before and after) read `-`. Over the logs of a soak that finished, given in boot order by their bare `run-NN.log` names from the soak's directory (the `log` column copies the path as given, and a soak writes the bare name), it reproduces that soak's `summary.tsv` row for row when the soak's `runs` value had no leading zeros: a soak numbers its boots to the width of `runs` as typed (`runs=010` gives `001`…`010`), `--classify --out` to the width of the number of logs given (`01`…`10`).

**Comparing before and after.** Boot failures are random, so treat every soak result as a sample:

- Keep everything but the change fixed: same `mode`, `secs`, `stall_secs` and host. Check the load averages in `summary.md`, because host load changes TCG timing and therefore interleavings. Run the before and after soaks back to back, or alternate smaller batches (`just soak --arm`, below, boots one of each per round, rotating the order).
- Small samples have wide intervals. 6 CLEAN out of 20 gives a 95% interval of about 15–52%. Doubling that to 12/20 is *not* significant (two-sided Fisher exact test p ≈ 0.11), while 6/20 → 18/20 is (p ≈ 0.0002). Compare the Wilson intervals printed in `summary.md`, or run a Fisher exact test on the 2×2 CLEAN / not-CLEAN table (an interleaved soak's report computes it per pair), before claiming an improvement.
- Zero failures is weak evidence. With no failures in n boots, the 95% upper bound on the failure rate is about 3/n (the rule of three): 20 clean boots only bound it below 15%, and you need about 60 to bound it below 5%.
- Look at the class mix, not just the CLEAN count. A change that turns `PCZERO` boots into `WEDGE-STUCK` boots has moved the bug, not fixed it.
- CI results (`qemu-soak` job: 5 boots × 90 s, TCG on x86, Ubuntu 26.04 QEMU and edk2) are a smoke signal. Do not pool them with local arm64 soaks. The job runs once per commit: on the push event for `main` and `claude/**` branches (their pull_request run skips it), on the pull_request event for every other PR head (`renovate/*` and other branches, forks), and on a manual dispatch, whose `runs` input (1–60, default 5) sets the number of boots, so one commit can be soaked again or with a larger sample; the soak step's time limit is computed from it. A newer push to a branch or PR cancels its running soak; on `main` every commit keeps its own soak, so back-to-back merges do not cancel each other. Each dispatch soaks in a concurrency group of its own, so dispatches can overlap each other and a push soak on the same branch without cancelling either. The logs are written to `$RUNNER_TEMP/aios-soak`, outside the cached `target/`, and uploaded as the `qemu-soak-logs` artifact.
- To compare revisions, interleave them. `just soak --arm DIR --arm DIR [--arm DIR [--arm DIR]]` soaks 2–4 git checkouts (worktrees are fine, e.g. `git worktree add --detach ../aios-base <sha>`; outside the checkout, so no parent `.cargo/config.toml` leaks into the build: cargo merges every ancestor's config, `rustflags` included, and the harness warns about one above an arm's checkout and names it in `summary.md`'s Parent cargo config row) in one host session, labelled A–D in the order given (`arm=DIR` is the `key=value` form). Each arm is built once in its own checkout and its ESP snapshotted, then each round boots every arm once, the order rotated each round, so host drift hits every arm alike. The build first installs the arm's pinned toolchain: `rustup toolchain install` (rustup 1.28 or later), run in the checkout with no toolchain named, reads its `rust-toolchain.toml`, components and targets included, so the soak does not rely on rustup's auto-install and works with `RUSTUP_AUTO_INSTALL=0`; then `just disk`, with `RUSTUP_TOOLCHAIN`, `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR` unset, since the justfile's `disk` recipe packages the kernel from the checkout's own `target/`. The running `aios` boots and classifies every arm with its own QEMU arguments (an arm's justfile `run` recipe is not used), so an arm from before crash-fix step 1a is reported in the current classes and columns; `arms.tsv` records the arguments used. A missing `git`, `just`, `rustup`, `rustc`, `qemu-system-aarch64` or `mcopy` is refused before anything runs (`rustup` with `--no-build` too, since the `rustc --version` check relies on it picking each arm's toolchain), and so is a `qemu-system-aarch64` whose `--version` prints nothing. With `--no-build` nothing is built: each arm boots the ESP image already in its checkout, the arm-base and toolchain checks below cover the checkout's HEAD and pinned toolchain rather than that image and the compiler that built it, and `summary.md`'s Arm base, Toolchains and Build rows say so. Keeping everything but the change fixed applies here too. Before any build the harness refuses an arm that does not contain 7167d40 (#196), without which the kernel faults at the jump on strict-NX edk2 such as the CI runner's; arms that boot different firmware or pin different toolchain channels; and a host whose 1-minute load average is above its CPU count (`--ignore-load` skips that check; the loads are recorded either way). After the builds it refuses arms whose `rustc --version` differ, since such a pair compares the change plus the compiler (`--allow-mixed-toolchains` overrides this and the channel check and marks the summary), and an arm whose HEAD moved after the arm-base check (a branch switched during a build, say). Every boot runs the QEMU binary and firmware file that the preflight resolved, links followed, so a package upgrade that moves a symlink mid-soak cannot change what boots. It stops the soak (exit 2) if the QEMU version line, the sha256 of the QEMU binary (which also catches a Homebrew revision bump that keeps the version line) or the firmware's sha256 changes mid-soak (an upgrade from another session, say), when the UEFI stub never ran on an arm's first boot, or after 3 such boots in a row later on. Results go to `target/soak/<timestamp>-<mode>-arms/` in the checkout you run it from: an `arm-X/` single-run directory per arm, `arms.tsv`, `boots.tsv` (every boot in boot order) and the pair report `summary.md`, rewritten after every boot with a status line (`running`, `stopped (<reason>)` or `finished`). The report gives each arm's class counts and CLEAN rate with its Wilson interval; each arm's load mean and max, with "redo the pair" when two arms' means differ by more than 25%; per pair, Fisher exact tests on conclusive boots (the regression guard, one-sided toward fewer CLEAN in the later arm, then per class and per `--combine CLASS+CLASS` group both one-sided p values, the two-sided p and the `removed` and `new` markers); each arm's mean Gate 1 IPC average; tripwire counters per arm; and every non-CLEAN boot. Interleave mode is report-only: it exits 0 whatever the classes, 1 only with `--fail-on-regression` when a regression guard fails, and 2 on a refusal or a stop; `just soak --help` has the details. Giving the same checkout twice makes an A/A control, built once, which shows how far two identical arms drift apart by chance. The `Soak matrix` workflow (`.github/workflows/soak-matrix.yml`, manual dispatch only, e.g. `gh workflow run soak-matrix.yml -f refs="c1ce1a24ef34be4082a84814b02790db60c44b08 43fc8d5bfc51acedd143f2e1f922e5916aeac3c0" -f runs=30`) runs it on one `ubuntu-26.04` runner, 90 s per boot by default: each arm is a detached worktree under `$RUNNER_TEMP`, the harness is the dispatching ref's `aios`, and `--ignore-load` is passed, since the runner is single-tenant and its load at the start comes from the job's own setup. It uploads the `soak-matrix-logs` artifact. A revision there must be reachable from a branch or a tag on `origin`, or from the head of a pull request whose branch is in this repository (the workflow fetches those heads, so a squash-merged PR's commits stay usable after its branch is deleted). Fork pull request heads are never fetched, so a fork commit cannot be an arm. Every arm's build scripts run on the runner and can write to the Actions cache of the dispatching ref, which `ci.yml`'s cached jobs may restore later, so dispatch only revisions you have reviewed, and give each as the full 40-digit SHA of the reviewed commit. The workflow refuses branch names, since a branch resolves only when the job runs and a later push would be built unreviewed, and short SHAs, since git takes a tag named like a short SHA over the commit, and that tag could point at a commit crafted to share the prefix. Each arm builds into its own worktree's `target/`, so arms never share build output. The job uses no `rust-cache`: it cached nothing the soak uses, and its post-job save would carry files an arm's build scripts write under `~/.cargo` into later dispatches. Like `qemu-soak`, its numbers are their own baseline: do not pool them with local arm64 soaks.

---

## 6. Debugging Techniques

### 6.1 UART Printf Debugging

The primary debugging tool in AIOS is structured logging via the `klog!` macro family:

```rust
kinfo!(Boot, "BootInfo at {:#x}, magic OK", boot_info_ptr);
kwarn!(Mm, "Pool {} has low free pages: {}", pool_name, free_count);
kerror!(Ipc, "Channel {} not found", channel_id);
kdebug!(Sched, "Context switch: {} -> {}", from_tid, to_tid);
```

**Output format:** `[timestamp] [core] LEVEL Subsystem message`

```text
[   0.001234] [0] INFO  Boot  AIOS kernel booting...
[   0.005678] [0] INFO  Mm    Buddy init: 508123 free pages across 4 pools
[   0.010000] [2] INFO  Boot  Secondary core 2 online
```

**Available subsystem tags:** `Boot`, `Mm`, `Sched`, `Ipc`, `Cap`, `Irq`, `Timer`, `Uart`, `Gic`, `Mmu`, `Smp`, `Storage`, `Audit`.

**Available log levels:** `Trace`, `Debug`, `Info`, `Warn`, `Error`. In debug builds, all levels from `Debug` up are emitted. In release builds, only `Info` and above.

**Early boot behavior:** Before the `LogRingsReady` boot phase is reached, `klog!` writes directly to the UART (synchronous, immediate output). After `LogRingsReady`, it writes to per-core ring buffers that are drained by CPU 0's timer tick handler every 4th 1 ms tick (and by boot-time flushes). This means early boot messages appear immediately, while later messages may be slightly delayed.

**Exception handler note:** Exception vector stubs use direct `putc()` calls, not `klog!`. This prevents recursive faults when TTBR0 is switched away from the identity map (which would make the logging format string inaccessible).

### 6.2 QEMU GDB

For low-level debugging where UART output is insufficient, attach GDB to QEMU:

```bash
# Terminal 1: start QEMU paused at first instruction
just debug

# Terminal 2: connect GDB
aarch64-none-elf-gdb target/aarch64-unknown-none/debug/kernel
(gdb) target remote :1234
(gdb) break kernel_main
(gdb) continue
```

**Useful GDB commands for kernel debugging:**

| Command | Purpose |
|---|---|
| `info registers` | Show all general-purpose and system registers |
| `x/16gx $sp` | Examine 16 quad-words (64-bit) at the stack pointer |
| `x/10i $pc` | Disassemble 10 instructions at the program counter |
| `break kernel_main` | Break at kernel entry point |
| `break *0xFFFF000000080000` | Break at a specific virtual address |
| `stepi` | Single-step one machine instruction |
| `nexti` | Step over one instruction (skip function calls) |
| `bt` | Show backtrace (if frame pointers are preserved) |
| `monitor info mtree` | Show QEMU's view of the memory map |
| `monitor info registers` | QEMU-level register dump (more complete than GDB's) |

**Reading system registers:** GDB for AArch64 provides access to system registers through `info registers`. You can also use `monitor` commands to query QEMU directly.

**Tip:** The `just debug` recipe starts QEMU with `-S` (paused). The CPU is stopped at the reset vector. Use `continue` to let it run to your breakpoint.

### 6.3 Objdump Section Verification

Verify that the linked binary has sections at the expected addresses:

```bash
cargo objdump --target aarch64-unknown-none -- -h
```

Expected output (Phase 2+, with virtual linking):

```text
Idx Name           Size     VMA              LMA              Type
  0 .text          ...      ffff000000080000 0000000040080000 TEXT
  1 .rodata        ...      ffff0000000xxxxx 00000000400xxxxx DATA
  2 .data          ...      ffff0000000xxxxx 00000000400xxxxx DATA
  3 .bss           ...      ffff0000000xxxxx 00000000400xxxxx BSS
```

**Key checks:**

- **VMA** (Virtual Memory Address) should be in the `0xFFFF_0000_...` range -- these are kernel virtual addresses.
- **LMA** (Load Memory Address) should be in the `0x4008_0000` range -- this is the physical address where UEFI loads the kernel ELF.
- `.text` should be the first section (code pages are RX under W^X policy).
- `.text.vectors` and `.text.rvectors` should appear before `.text` with correct alignment (2048 bytes for vector tables).

### 6.4 Common Debug Scenarios

**"Kernel hangs at boot" (no UART output at all):**

1. Is the UART initialized? Phase 0 uses QEMU's pre-initialized UART. Phase 1+ requires `init_pl011()` from DTB. Check the UART base address.
2. Is the exception vector table installed? A missing `VBAR_EL1` write means the first exception crashes silently -- the CPU jumps to address 0x0.
3. Is the stack pointer aligned to 16 bytes? A misaligned SP faults before the first `println!` call.
4. Is the FPU enabled? Rust generates NEON/FP instructions by default (hard-float ABI). A disabled FPU faults on the first such instruction.
5. Check `boot.S` execution order: FPU enable must come before any Rust code runs.

**"Data abort at address X" (ESR_EL1 in exception output):**

1. Read the ESR_EL1 value from the exception handler output.
2. Extract the Data Fault Status Code (DFSC) from bits [5:0]:

| DFSC | Meaning |
|---|---|
| `0b000100` (4) | Translation fault, level 0 -- L0 page table entry invalid |
| `0b000101` (5) | Translation fault, level 1 -- L1 entry missing |
| `0b000110` (6) | Translation fault, level 2 -- L2 entry missing |
| `0b000111` (7) | Translation fault, level 3 -- L3 (PTE) entry missing |
| `0b001001` (9) | Access flag fault -- PTE exists but AF bit not set |
| `0b001101` (13) | Permission fault -- write to read-only or execute of XN page |

3. Read FAR_EL1 (Faulting Address Register) to see which address triggered the fault.
4. Cross-reference the faulting address against your page table mappings. Is the address in the kernel range (`0xFFFF...`)? The direct map range? MMIO range? Unmapped?

**"Timer interrupts not firing":**

1. Is `CNTP_CTL_EL0.ENABLE` set? (bit 0 = 1)
2. Is `CNTP_CTL_EL0.IMASK` clear? (bit 1 = 0 means interrupts are not masked at the timer level)
3. Is the timer PPI set up on that CPU's redistributor? Each CPU's `[smp]` line reports it: `ppi=30` (the DTB's non-secure physical timer on QEMU virt), `ppi_grp1=1` (or `-` under `GICD_CTLR.DS` = 0), `ppi_en=1` and `ppi_ok=1`; on a failure a `cpu N timer PPI … setup failed` error names the failed flags ([observability.md §6.5](../kernel/observability.md), "SMP lines"). Enabled is not enough: the PPI must also be in Group 1, the only group the kernel enables, or it never fires (#200; [hal.md §4.1](../kernel/hal.md)).
4. Is `PSTATE.I` clear? The CPU-level interrupt mask must be cleared: `msr DAIFClr, #0x2`.
5. Is the GIC CPU interface priority mask set correctly? `ICC_PMR_EL1` must be higher than the interrupt priority.

**"IPC call blocks forever":**

1. Check that the channel exists in `CHANNEL_TABLE` and has not been destroyed.
2. Check the receiver thread's state -- is it actually blocked in `IpcRecv` waiting on this channel?
3. Check the timeout value -- `u64::MAX` means no timeout (intentional for some use cases, but verify).
4. Check capability enforcement -- does the calling thread's process have a `ChannelAccess` capability for this channel?
5. Check lock ordering -- if both `PROCESS_TABLE` and `CHANNEL_TABLE` locks are needed, `PROCESS_TABLE` must be acquired first (see [deadlock-prevention.md](../kernel/deadlock-prevention.md)).

**"VirtIO device not found" (storage init fails):**

1. Does `data.img` exist? Run `just create-data-disk` to create the 256 MiB data disk.
2. Check QEMU command line for the VirtIO data disk flags: `-drive if=none,id=data0,file=data.img,format=raw` and `-device virtio-blk-device,drive=data0`.
3. Verify the VirtIO MMIO probe range: the driver scans `0x0A00_0000` to `0x0A00_3E00` at 512-byte stride. If the data disk is attached as `virtio-blk-pci` instead of `virtio-blk-device`, it will not appear in the MMIO scan range.
4. Check the DTB for VirtIO MMIO slots: `dt.virtio_mmio_bases` should contain the device base address.

**"Block Engine CRC mismatch on read":**

1. The block was likely corrupted during a previous write. Check the WAL for the entry -- is it marked `committed=1`?
2. If the entry is committed but data CRC fails, the disk image may be corrupted. Delete `data.img` and re-run to trigger a fresh format.
3. On QEMU with `cache=none` or `cache=writeback`, I/O ordering guarantees differ. The default (`cache=none` on raw) should work correctly with the DSB SY barriers in the VirtIO driver.

### 6.5 Kernel Address Space Map

Understanding the virtual address layout is essential for interpreting faulting addresses and page table entries:

```text
Virtual Address Space (48-bit, T1SZ=16)
========================================

TTBR1 (kernel) — upper half: 0xFFFF_0000_0000_0000 and above
─────────────────────────────────────────────────────────────

0xFFFF_0010_0000_0000  ┌─────────────────────┐
                       │  MMIO mappings       │  Device memory (Attr0)
                       │  UART, GIC, etc.     │  2 MB blocks, RW+XN
                       └─────────────────────┘
          ...          │  (unmapped gap)       │
0xFFFF_0001_0000_0000  ┌─────────────────────┐
                       │  Direct map           │  All physical RAM
                       │  (DIRECT_MAP_BASE)    │  2 MB blocks, RW+XN
                       │  phys 0x4000_0000+    │  WB cacheable (Attr3)
                       └─────────────────────┘
          ...          │  (unmapped gap)       │
0xFFFF_0000_000x_xxxx  ┌─────────────────────┐
                       │  .bss / .data         │  RW+XN (4 KB pages)
                       ├─────────────────────┤
                       │  .rodata              │  RO+XN (4 KB pages)
                       ├─────────────────────┤
                       │  .text                │  RX (4 KB pages)
0xFFFF_0000_0008_0000  └─────────────────────┘  ← KERNEL_VIRT_BASE


TTBR0 (user / identity) — lower half: 0x0000_0000_0000_0000
─────────────────────────────────────────────────────────────

0x0000_0000_8000_0000  ┌─────────────────────┐
                       │  RAM block 2          │  1 GB block, WB (Attr3)
0x0000_0000_4000_0000  ├─────────────────────┤
                       │  RAM block 1          │  1 GB block, WB (Attr3)
                       │  (kernel load @       │  Contains kernel at
                       │   0x4008_0000)        │  physical load address
0x0000_0000_0000_0000  ├─────────────────────┤
                       │  Device block         │  1 GB block, Device (Attr0)
                       │  UART @ 0x0900_0000   │  MMIO peripherals
                       └─────────────────────┘
```

**Address translation quick reference:**

| Address range | What it is | How to interpret |
|---|---|---|
| `0xFFFF_0000_0008_xxxx` | Kernel code/data | Subtract `VIRT_PHYS_OFFSET` to get physical |
| `0xFFFF_0001_xxxx_xxxx` | Direct map | Subtract `DIRECT_MAP_BASE`, add `0x4000_0000` for physical |
| `0xFFFF_0010_xxxx_xxxx` | MMIO | Subtract `MMIO_BASE` to get MMIO physical |
| `0x0000_0000_4xxx_xxxx` | Identity-mapped RAM | Address IS the physical address |
| `0x0000_0000_09xx_xxxx` | Identity-mapped MMIO | Address IS the physical address |

**Converting between virtual and physical:**

```rust
// Kernel virtual to physical (for addresses in kernel image)
let phys = virt.wrapping_sub(VIRT_PHYS_OFFSET);
// VIRT_PHYS_OFFSET = 0xFFFE_FFFF_C000_0000

// Direct map virtual to physical
let phys = (virt - DIRECT_MAP_BASE) + 0x4000_0000;
// DIRECT_MAP_BASE = 0xFFFF_0001_0000_0000, RAM starts at 0x4000_0000
```

### 6.6 Common QEMU Failure Modes

These are failure patterns encountered during AIOS development (Phases 0--3), with root causes and resolutions. They are specific to QEMU `virt` with `-cpu cortex-a72 -smp 4`.

**Silent hang (no output, QEMU unresponsive to Ctrl-C):**

| Cause | Diagnosis | Fix |
|---|---|---|
| `dsb sy` with parked secondary cores on NC memory | Hang occurs during SMP init or first TLBI broadcast | Use `dsb nsh` (local only) until cores are fully online with WB memory |
| `spin::Mutex` on NC memory | Hang on first contended lock acquire | Replace with `load(Acquire)`/`store(Release)` protocol; see SS4.1 |
| Infinite loop in exception handler | Core took exception but handler loops forever | Add UART putc calls at top of exception vector stubs |
| PSCI CPU_ON with virtual entry address | Secondary core jumps to virtual address with MMU off | Convert `_secondary_entry` to physical before PSCI call (`smp.rs`) |
| VirtIO polling timeout | Hang during storage init or block I/O | Device not responding; verify `data.img` exists and QEMU flags include `virtio-blk-device` |

**Garbage UART output (random characters instead of text):**

| Cause | Diagnosis | Fix |
|---|---|---|
| Wrong baud rate divisors | Phase 1+ after PL011 full init | IBRD=13, FBRD=1 for 115200 baud at 24 MHz APB clock |
| Writing before UART FIFO ready | Characters dropped or corrupted | Check TXFF (bit 5 of FR) before each write |
| MMIO base address wrong | All output garbage from start | Verify UART base 0x0900_0000 on QEMU virt |

**Immediate reboot (QEMU restarts the kernel):**

| Cause | Diagnosis | Fix |
|---|---|---|
| Missing VBAR_EL1 setup | First exception causes jump to address 0x0 | Set VBAR_EL1 in boot.S before any Rust code runs |
| Stack pointer misaligned | SP not 16-byte aligned causes fault | Keep `ALIGN(16)` on the `.stack` output section in `linker.ld` (boot.S loads `__stack_top` from it) |
| FPU not enabled | First NEON instruction faults | Enable FPU in boot.S: `orr x1, x1, #(3 << 20); msr CPACR_EL1, x1; isb` |

**QEMU prints exception info then halts:**

| Cause | Diagnosis | Fix |
|---|---|---|
| Data abort from unmapped VA | FAR_EL1 shows the unmapped address | Check page table mappings cover the accessed range |
| W^X violation | Permission fault on write to RX page | Ensure page is mapped RW (not RX) for data sections |
| Address confusion (virt vs phys) | FAR_EL1 shows physical address while MMU expects virtual | After MMU enable, all pointers must be virtual; convert via `VIRT_PHYS_OFFSET` |

**IPC/scheduler specific failures:**

| Symptom | Cause | Fix |
|---|---|---|
| Thread blocks and never wakes | A wake landed between the waiter's publish and its block, or the site did not arm | Three rules for a waiting site: (1) `sched::prepare_block(tid)` inside, or before, the critical section that publishes the first record any waker can find the thread by (timeout entry, notification deadline, `pending_caller`, `waiting_receiver`, notification or select waiter record, `PROCESS_WAITERS` entry), with `tid` the caller's own, read with IRQs masked (`current_tid()`, or `current_thread_and_pid()` for SVC 25); (2) once armed, call `block_current` or `cancel_block`; (3) after `block_current` returns, re-check the condition under its own lock and loop, re-arming before each re-publish |
| IPC timeout never fires | `NOTIFY_DEADLINES` lock contention in timer IRQ | Use `try_lock()` in IRQ context, never blocking lock; call `unblock` only after releasing the lock |
| Use-after-free of region memory | A kernel thread read a shared region through the direct map after the region was destroyed | Read region memory only between `region_borrow` and `region_release`, never release under `PROCESS_TABLE` |
| Double context switch corruption | `IN_SCHEDULER` guard not set | Set per-CPU `IN_SCHEDULER` AtomicBool before schedule(), clear after |
| Direct switch to wrong thread | CURRENT_THREAD stale after save_context return | Re-read core ID from hardware (`MPIDR_EL1`) after save_context |

### 6.7 Code Navigation with LSP

Claude Code has LSP (Language Server Protocol) integration with `rust-analyzer` for semantic code intelligence. **Always prefer LSP over manual searching** when navigating the codebase.

**Configuration** (already set up):

- `.claude/settings.json` — `"ENABLE_LSP_TOOL": "1"` in the `env` section, and `rust-analyzer-lsp@claude-plugins-official` in `enabledPlugins` (the plugin registers `rust-analyzer` for `.rs` files and runs it from `PATH`)
- `rust-toolchain.toml` — `rust-analyzer` in `components`, so rustup installs the server that matches the pinned nightly

**Available LSP operations:**

| Operation | Use case | Example |
|---|---|---|
| `goToDefinition` | Jump to where a symbol is defined | Find `FrameAllocator` trait definition |
| `findReferences` | Find all usages of a symbol | Find all callers of `alloc_frame()` |
| `hover` | Get type info and docs | Check return type of a function |
| `documentSymbol` | List all symbols in a file | Overview of `mm/frame.rs` contents |
| `workspaceSymbol` | Search symbols across the workspace | Find `BuddyAllocator` anywhere |
| `goToImplementation` | Find trait implementations | Find all `Platform` trait impls |
| `incomingCalls` | What calls this function? | Trace callers of `schedule()` |
| `outgoingCalls` | What does this function call? | Trace callees of `kernel_main()` |

**Tool priority for code navigation** (most to least preferred):

1. **LSP** — semantic code intelligence (definitions, references, types, call hierarchy)
2. **Grep** — content search (patterns, strings, regex across files)
3. **Glob** — file discovery (by name pattern)
4. **Read** — file contents (when you need full implementation details)
5. **Bash** — system commands (only when dedicated tools cannot accomplish the task)

**When NOT to use LSP:** searching for string literals or comments (use Grep), finding files by name (use Glob), or working with non-Rust files.

---

## 7. Contributing a New Subsystem

This section describes the process for adding a new kernel subsystem, using the IPC subsystem as a concrete example of the pattern.

### 7.1 Directory and Module Setup

Create a directory under `kernel/src/` for the subsystem:

```text
kernel/src/mysubsys/
  mod.rs          # Public API, core data structures, module docs
```

Add it to `kernel/src/main.rs`:

```rust
mod mysubsys;
```

If the subsystem has types shared with the UEFI stub or used in host tests, add them to the `shared` crate:

```rust
// shared/src/mysubsys.rs
#![cfg_attr(not(test), no_std)]

pub const MAX_WIDGETS: usize = 64;

#[repr(C)]
pub struct WidgetId(pub u32);
```

And re-export from `shared/src/lib.rs`:

```rust
pub mod mysubsys;
```

### 7.2 Static Global State

Kernel subsystems typically use global statics protected by `spin::Mutex`:

```rust
// kernel/src/mysubsys/mod.rs
use spin::Mutex;

struct WidgetTable {
    widgets: [Option<Widget>; MAX_WIDGETS],
}

static WIDGET_TABLE: Mutex<WidgetTable> = Mutex::new(WidgetTable {
    widgets: [const { None }; MAX_WIDGETS],
});
```

**Rules for global statics:**

1. Use `spin::Mutex` for mutable shared state (safe only after Phase 2 M8 WB memory upgrade).
2. Use `AtomicBool`/`AtomicU64` for simple flags and counters.
3. Use `UnsafeCell` + `unsafe impl Sync` only for write-once-during-boot statics.
4. Document the lock ordering if your subsystem acquires multiple locks. See [deadlock-prevention.md](../kernel/deadlock-prevention.md).

### 7.3 Initialization Function

Follow the boot sequence pattern -- provide an `init()` function called from `kernel_main`:

```rust
pub fn init() {
    // Initialize subsystem state
    crate::kinfo!(Boot, "Widget subsystem initialized ({} max)", MAX_WIDGETS);
}
```

Add the call at the appropriate point in `kernel_main`, respecting ordering dependencies.

### 7.4 Adding Host Tests

Extract testable logic into the `shared` crate and add tests there:

```rust
// shared/src/mysubsys.rs
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widget_id_zero_is_valid() {
        let id = WidgetId(0);
        assert_eq!(id.0, 0);
    }
}
```

Run with `just test` to verify.

### 7.5 Adding Observability

Use the existing logging and metrics infrastructure:

```rust
use crate::{kinfo, kwarn, kerror};
use crate::observability::metrics::METRICS;

pub fn create_widget() -> Result<WidgetId, i64> {
    let mut table = WIDGET_TABLE.lock();
    // ... find free slot ...
    kinfo!(Boot, "Widget {} created", id.0);
    METRICS.ipc_messages_sent.increment();  // Reuse existing metrics or add new ones
    Ok(id)
}
```

If you need a new subsystem tag for logging, add a variant to `Subsystem` in `shared/src/observability.rs`.

### 7.6 Checklist

Before submitting a new subsystem:

- [ ] Module doc comment (`//!`) at the top of every file
- [ ] Architecture doc reference in the module doc (e.g., "Per mysubsys.md SS2")
- [ ] All `unsafe` blocks have three-line SAFETY comments
- [ ] `#[repr(C)]` on any struct shared with assembly
- [ ] Compile-time size assertions for critical structs
- [ ] Lock ordering documented if multiple locks are acquired
- [ ] Unit tests in `shared/` for extractable logic
- [ ] `just check` passes (zero warnings)
- [ ] `just test` passes (all tests green)

---

## 8. Cross-Reference Index

This guide covers Rust patterns and development workflow. For deeper topics on specific subsystems, consult these architecture documents:

| Topic | Document | Relevant Sections |
|---|---|---|
| **Platform porting** | [hal.md](../kernel/hal.md) | SS7 (step-by-step porting guide) |
| **Lock ordering rules** | [deadlock-prevention.md](../kernel/deadlock-prevention.md) | SS3 (ascending CPU ID), SS12 (developer rules) |
| **Kernel allocation API** | [memory.md](../kernel/memory.md) | SS4 (kalloc/kfree, slab API) |
| **Page table format** | [memory.md](../kernel/memory.md) | SS3 (4-level tables, PTE bits) |
| **Physical memory management** | [memory.md](../kernel/memory.md) | SS2.2 (buddy allocator, pools) |
| **IPC protocol** | [ipc.md](../kernel/ipc.md) | SS3-4 (channel API, synchronous call/reply) |
| **Scheduler classes** | [scheduler.md](../kernel/scheduler.md) | SS3.1 (RT/Interactive/Normal/Idle) |
| **Security model** | [model.md](../security/model.md) | All (eight-layer model) |
| **Capability system** | [ipc.md](../kernel/ipc.md) | SS8 (per-process tables, enforcement) |
| **Observability** | [observability.md](../kernel/observability.md) | SS2-4 (logging, metrics, tracing) |
| **Boot sequence** | [boot.md](../kernel/boot.md) | SS3.3 (step-by-step boot) |
| **Boot lifecycle** | [lifecycle.md](../kernel/boot/lifecycle.md) | All (18-phase boot progression) |
| **Storage architecture** | [spaces.md](../storage/spaces.md) | SS1-2 (core insight, architecture) |
| **Block Engine** | [block-engine.md](../storage/spaces/block-engine.md) | SS4.1-4.10 (on-disk layout, WAL, LSM) |
| **Flow (unified clipboard)** | [flow.md](../storage/flow.md) | SS1-2 (overview, architecture) |
| **System architecture** | [architecture.md](./architecture.md) | All (system overview) |
| **Development plan** | [development-plan.md](./development-plan.md) | SS8 (phase table) |
| **PR process** | [CONTRIBUTING.md](../../CONTRIBUTING.md) | All (branch naming, commit style, review) |
| **Code conventions** | [.claude/rules/](../../.claude/rules/) | 01-code-conventions, 06-unsafe-documentation |

---

## 8b. Browsing `docs/` in Obsidian (Optional)

`docs/` is plain Markdown, readable in any editor or on GitHub; you can optionally open it as a vault in the [Obsidian](https://obsidian.md) app (its `.obsidian/` config folder is gitignored).

---

## 8c. Claude Code Agents, Skills & Worktrees

AIOS development runs as one or two attended Claude Code lead sessions (`team-build`, `team-fix`, or a solo session) that spawn specialist agents, plus project skills. The agent roster with models and effort, and the skill list, are in [.claude/CLAUDE.md](../../.claude/CLAUDE.md) § Team & Agent Architecture. The rules for placing agents are in `.claude/rules/11-teams.md`; the two-lead protocol and the model-routing hooks are in [agent-loop.md](agent-loop.md) § Teams and § Model routing.

All agent and skill definitions live in `.claude/agents/` and `.claude/skills/` respectively; [.claude/CLAUDE.md](../../.claude/CLAUDE.md) § Team & Agent Architecture is the authoritative reference.

### Agents

Agents are definitions in `.claude/agents/`. A lead session spawns them as subagents; Claude Code teammates are not used. Writers (kernel-dev, worker, doc-writer, simplifier) and the verifier are spawned with `isolation: "worktree"` and work in their own temporary worktree, reset to the branch worktree's tip; the lead fast-forwards the branch worktree to their commits (rule 11, Placement), after a Fable review by code-reviewer for kernel-dev. The simplifier runs once per PR, over the PR's whole diff, before the audit. Readers (code-reviewer, doc-auditor, skeptic) run read-only in the main checkout. No agent keeps `memory:`; durable notes go to `docs/knowledge/lessons/`.

### Skills (Slash Commands)

Skills are reusable multi-step workflows invoked via slash commands. They encode the project's development patterns so common operations are repeatable and consistent.

The skill table, with triggers and purposes, is in `.claude/CLAUDE.md` § Team & Agent Architecture. There are seven project skills plus five `/justin:*` session skills, including `/justin:team <build|fix>` for team mode.

#### Skill usage examples

```bash
# Implement Phase 6 from its phase doc
/implement-phase 6

# Generate the phase doc for Phase 7
/generate-phase-doc 7

# After creating a PR, wait for and address reviewer comments
/review-pr-comments

# After PR is approved, merge and clean up everything
/merge-and-cleanup 121

# Create or update an architecture doc interactively
/write-arch-doc docs/kernel/memory.md

# In the team-build terminal session (team mode, agent-loop.md § Teams)
/justin:team build
```

### Worktree Workflow

Many skills use **git worktrees** to isolate work from the main branch. This prevents accidental commits to `main` and allows parallel work (e.g., team-build's writers on a tools branch while team-fix's kernel-dev works on a crash-fix step).

**Where worktrees live**: `.claude/worktrees/` (gitignored, created on demand)

**Naming conventions**:

| Work type | Worktree path | Branch name |
|---|---|---|
| Phase implementation | `.claude/worktrees/phase-N` | `claude/phase-N-MK-name` |
| Architecture docs | `.claude/worktrees/docs-$TOPIC` | `claude/docs-update-$TOPIC` |
| Kit/other docs | `.claude/worktrees/docs-kits-*` | `claude/docs-kits-*` |

**Lifecycle**:

```text
create worktree → writers commit on temporary branches from its tip, the lead fast-forwards it and pushes
    → draft PR → /audit-loop → gh pr ready → review → preserve soak results
    → squash merge (gh removes worktree + local branch) → verify → fast-forward main
```

**Manual commands** (if not using skills):

```bash
# Create a worktree for doc work
git worktree add .claude/worktrees/docs-memory -b claude/docs-update-memory main

# The session stays in the main checkout; writers work from the branch tip in their own temporary worktrees, and the session fast-forwards it (rule 11)

# Before the PR merges, from the main checkout: copy out what git ignores,
# because removing the worktree deletes ignored files without asking
cd /path/to/aios
mkdir -p target/soak && [ ! -e "target/soak/pr<number>-<run>" ] &&
  cp -Rp ".claude/worktrees/docs-memory/target/soak/<run>" "target/soak/pr<number>-<run>"   # per soak run

# Merge (gh 2.99+ removes the worktree and deletes the local branch), then confirm and fast-forward main
gh pr merge <number> --squash --delete-branch
git worktree list
git fetch --prune origin && git merge --ff-only origin/main
```

The `/merge-and-cleanup` skill runs this sequence with its safety checks (uncommitted work, unpushed commits, other ignored files, copy collisions). After a merge on GitHub, run it to preserve and clean up.

### Audit Loop Pattern

`/audit-loop` ([SKILL.md](../../.claude/skills/audit-loop/SKILL.md)) runs rounds of `.claude/workflows/audit-loop.js` against the merge-base, in modes kernel, tools, both or docs, with skeptics verifying each finding. It stops after 4 rounds, or after 2 incomplete rounds in a row, and runs before `gh pr ready` on the simplified head ([rule 02](../../.claude/rules/02-quality-gates.md)).

### Knowledge Hive Integration

Agents use the knowledge hive (`docs/knowledge/`, searched with Grep) for persistent memory across sessions:

| Directory | Persistence | Purpose |
|---|---|---|
| `docs/knowledge/decisions/` | Permanent | Architecture Decision Records — why we chose X over Y |
| `docs/knowledge/lessons/` | Permanent | Hard-won insights — bugs, gotchas, platform quirks |
| `docs/knowledge/research/` | Permanent | Research notes on explored topics |
| `docs/knowledge/plans/` | Ephemeral | Working implementation plans (use `_template.md`) — distill lessons/decisions after completion, then delete |
| `docs/knowledge/discussions/` | Semi-permanent | Design explorations — graduate to architecture docs when settled |

Naming convention: `YYYY-MM-DD-initials-short-description.md` with frontmatter (author, date, tags, status).

### Configuration

Agent teams and skills are configured in:

- **`.claude/settings.json`** — hooks (SessionStart; PreToolUse: the push guard, `aios hook path-guard --agent-type worker`, `route-shadow`, the Fable plan gate on ExitPlanMode (an agent hook on `claude-fable-5-1`); PostToolUse and PostToolUseFailure: `repeat-error`, `route-outcome`; SubagentStop: `route-outcome`), permissions (including the `git reset --hard *` allow for an isolated agent's first command, which the guard confines, and the verifier's two per-team `bash scripts/agent/qemu-lock.sh run --team team-build *` and `--team team-fix *` allows, whose wrapped command the guard analyses), environment variables (`RUSTUP_AUTO_INSTALL=0`), `effortLevel: "high"` (the leads' effort; `CLAUDE_CODE_EFFORT_LEVEL` stays unset), the plugins it enables (`enabledPlugins`: superpowers, rust-analyzer-lsp, pr-review-toolkit, security-guidance, railway, typesafe) and the third-party marketplace typesafe comes from (`extraKnownMarketplaces`: typesafe-ai, pinned to a release tag)
- **`.claude/hooks/`** — hook scripts: `git-push-guard.py` (PreToolUse on Bash, Monitor, Agent and EnterWorktree, run with `/usr/bin/python3`: denies pushes that update or delete `main`, plain force pushes, mirror pushes and `gh pr merge --admin`; asks for branch deletes, non-`claude/*` lease pushes, workflow changes, git options that run commands or discard work in any abbreviation git accepts (`rebase --exe`, `fetch --upload-pa`, `checkout --forc`, `add -f`, ...), gh posts to other repositories or from files outside the repository, and gh api writes other than routine review replies; denies every QEMU start that bypasses `scripts/agent/qemu-lock.sh run` or comes while the lock is held, and wrapper calls from any agent but the verifier or from a team lead, pattern kills of QEMU, toolchain installs and removals by agents, spawns that would become teammates or skip a writer's isolation or override a model, EnterWorktree from any agent or a team lead, `git reset --hard` outside an agent's own temporary worktree (an ask on a main thread), and agent commits in the main checkout; it fails closed; tests in `tests/`, run with `/usr/bin/python3 -m unittest discover -s .claude/hooks/tests`), `setup-dev-env.sh` (SessionStart: installs tools in web sessions and starts a background `just tools` build when the `aios` binary is missing or stale) and `aios` (the POSIX sh shim that runs `target/tools/installed/aios` from the main checkout after checking its provenance stamp; its `guard` branch fails closed with an "ask" decision on every path that runs neither a fresh binary nor a runnable `AIOS_TOOLS_BIN` override, which is run without a stamp or freshness test; its `hook` branch never builds in the foreground and always exits 0, and runs only a fresh binary: on a missing, stale or dirty binary, or one that exits non-zero, `path-guard` denies only the agent types it names and the other hook programs print nothing). They live under `.claude/` so edits to them are never auto-approved
- **`.claude/agents/*.md`** — individual agent definitions (role, tools, model, effort)
- **`.claude/rules/*.md`** — project rules Claude Code auto-loads (`01-code-conventions` … `11-teams`)
- **`.claude/workflows/`** — `audit-loop.js`, one audit round of read-only lenses and skeptics, run by `/audit-loop`
- **`tools/src/cmd/hook/`** — the `aios hook` programs (`repeat-error`, `path-guard`, `route-shadow`, `route-outcome`); design and limits in `docs/knowledge/decisions/2026-10-06-jl-model-routing-hooks.md`
- **`.claude/skills/*/SKILL.md`** — skill definitions (frontmatter + step-by-step instructions)
- **`.claude/skills/justin/`** — the `justin` skills-dir plugin (`.claude-plugin/plugin.json` + `skills/<name>/SKILL.md`). Claude Code loads it in place as `justin@skills-dir` in a trusted workspace (no marketplace or install step) and its skills run as `/justin:<name>`; `claude plugin list` shows it
- **`.claude/CLAUDE.md`** § Team & Agent Architecture — authoritative summary of all agents and skills

---

## 9. Planned Expansions

This guide is designed to grow alongside the kernel. The following areas are intentionally left as stubs or brief overviews, with expansion planned as the corresponding phases land.

### Section 5: Build, Test, and Verification

| Topic | Expand When | Content to Add |
|---|---|---|
| `just` recipe deep-dive | Phase 4+ | Annotated walkthroughs of each recipe, common flag combinations, customization |
| CI pipeline explanation | Phase 4+ | GitHub Actions workflow breakdown, what each job catches, how to read CI failures |
| Integration test patterns | Phase 4+ (user-space) | How to write kernel integration tests, QEMU-based acceptance test harness |
| `shared` crate test patterns | **Done (SS5.5)** | Extraction workflow, dependency injection, test helper patterns, no_std constraints, test distribution |
| Storage debugging patterns | Phase 6+ | Block Engine diagnosis, WAL recovery analysis, CRC verification procedures |
| Cross-compilation troubleshooting | Phase 8+ (multi-platform) | Common linker errors, target-specific build issues, conditional compilation patterns |

### Section 6: Debugging Techniques

| Topic | Expand When | Content to Add |
|---|---|---|
| QEMU GDB deep-dive | Ongoing | Breakpoints in exception handlers, `x/8gx` for page table inspection, system register reads |
| Memory debugging | Phase 4+ | Buddy poison patterns (`0xDEAD_DEAD`), slab red zone detection, diagnosing use-after-free |
| Common QEMU failure modes | **Done (SS6.6)** | Silent hang, garbage UART, immediate reboot, IPC/scheduler failures |
| Per-phase debugging recipes | Each phase | E.g., "Phase 4 storage debugging", "Phase 6 compositor debugging" |
| Multi-core debugging | Phase 4+ | IPC deadlock detection, priority inversion diagnosis, per-core log correlation |

### Section 7: Contributing a New Subsystem

| Topic | Expand When | Content to Add |
|---|---|---|
| Real subsystem walkthrough | Phase 4+ | Step-by-step example of how a subsystem (e.g., networking) was added end to end |
| Architecture doc template | Phase 4+ | What to write before coding: scope, API surface, resource budget, security model |
| Extending `Subsystem` enum | Ongoing | How to add a new observability subsystem tag and wire it through logging/metrics/tracing |

### New Sections (future)

| Section | Expand When | Content |
|---|---|---|
| Performance Profiling | Phase 6+ | Measurement methodology, timer-based profiling, IPC latency benchmarks |
| Security Review Checklist | Phase 4+ | Expanding beyond W^X: capability audit patterns, trust level verification, syscall boundary checks |
| Multi-Platform Porting | Phase 8+ (RISC-V) | Platform abstraction patterns, arch-conditional compilation, HAL trait implementation guide |
| Application Developer Guide | Phase 17+ | `std`-based development, runtime APIs, agent SDK, IPC from user-space |

---

## 10. Appendix: AIOS Glossary

Terms that may be unfamiliar or have AIOS-specific meanings.

| Term | Definition |
|---|---|
| **ASID** | Address Space Identifier. 16-bit tag in TTBR0 that allows the TLB to cache translations for multiple address spaces simultaneously without flushing on every context switch. Managed by `mm/asid.rs`. |
| **BootInfo** | Structure passed from the UEFI stub to the kernel at boot. Contains the memory map, DTB physical address, framebuffer info, RNG seed, and a magic value (`0x41494F53_424F4F54` = "AIOSBOOT"). Defined in `shared/src/boot.rs`. |
| **Block Engine** | Content-addressed storage layer providing crash-safe writes via WAL + CRC-32C integrity + SHA-256 hashing + LZ4 compression + AES-256-GCM encryption. Manages superblock (v2), data region, and MemTable index. Implemented in `storage/block_engine.rs`. |
| **Buddy allocator** | Physical page allocator that manages free pages in power-of-two blocks (orders 0--10, covering 4 KiB to 4 MiB). Uses bitmap coalescing to merge adjacent free blocks. Implemented in `mm/buddy.rs`. |
| **ContentHash** | SHA-256 hash of a data block, used as the primary identifier for content-addressed storage. Wrapper type `[u8; 32]` with custom `Ord` for sorted MemTable lookups. Defined in `shared/src/storage.rs`. |
| **CRC-32C** | Castagnoli variant of CRC-32 using polynomial 0x1EDC6F41. Used for both superblock and data block integrity verification. Computed via a 256-entry const-initialized lookup table in `shared/src/storage.rs`. |
| **Direct map** | A 1:1 virtual-to-physical mapping of all RAM at `DIRECT_MAP_BASE` (`0xFFFF_0001_0000_0000`). Allows the kernel to access any physical address via a fixed offset calculation. Built in `mm/kmap.rs`. |
| **Direct switch** | IPC fast path that bypasses the scheduler. When thread A calls thread B and B is already waiting in `IpcRecv`, the kernel context-switches directly from A to B without touching the run queue. Approximately 0.2 microseconds. Implemented in `ipc/direct.rs`. |
| **DMA pool** | Physical memory pool (64 MB on QEMU 2G) reserved for device-facing buffers. Required because DMA-capable devices need cache-coherent memory. VirtIO virtqueues and request buffers are allocated from this pool. |
| **DSB** | Data Synchronization Barrier. ARM instruction that ensures all prior memory accesses are complete before subsequent instructions execute. Variants: `dsb sy` (full system), `dsb ish` (inner shareable), `dsb nsh` (non-shareable / local only). |
| **EL** | Exception Level. ARM privilege levels: EL0 (user), EL1 (kernel), EL2 (hypervisor), EL3 (secure monitor). AIOS kernel runs at EL1. QEMU boots directly to EL1. |
| **ESR** | Exception Syndrome Register (`ESR_EL1`). Contains the exception class (EC, bits [31:26]) and instruction-specific syndrome (ISS, bits [24:0]). Used by the trap handler to determine the cause of a synchronous exception. |
| **FAR** | Faulting Address Register (`FAR_EL1`). Contains the virtual address that caused a data or instruction abort. |
| **GICv3** | Generic Interrupt Controller version 3. ARM's standard interrupt controller. Components: Distributor (SPI routing), Redistributor (per-core PPI/SGI), CPU Interface (acknowledge/complete). |
| **ISB** | Instruction Synchronization Barrier. ARM instruction that flushes the processor pipeline, ensuring all subsequent instructions are fetched and decoded using the current system register state. |
| **Magazine** | Per-CPU object cache in the slab allocator. Provides a two-chance fast path: check current magazine, then previous magazine, before falling back to the slab. 32 objects per magazine round. |
| **MemTable** | In-memory sorted index mapping `ContentHash` → `BlockLocation` with refcount for deduplication. Uses `Vec::binary_search_by()` for O(log n) lookup. Capacity 65536 entries. Pure data structure in `shared/src/storage.rs`; re-exported by `kernel/src/storage/lsm.rs`. |
| **MPIDR** | Multiprocessor Affinity Register (`MPIDR_EL1`). Each core has a unique value. AIOS uses bits [7:0] as the core ID (valid for up to 256 cores on QEMU virt). |
| **NC memory** | Non-Cacheable Normal memory. Phase 1 identity map uses NC attributes (edk2 MAIR Attr1=0x44). Atomic RMW operations hang on NC memory because the exclusive monitor requires cacheability. See SS4.1. |
| **Pool** | A partition of the physical memory managed by separate buddy allocator instances. AIOS defines four pools: `Kernel` (128 MB), `User` (remainder), `Model` (0 MB, reserved for future AI model memory), `DMA` (64 MB). |
| **PSCI** | Power State Coordination Interface. ARM firmware standard for CPU power management. AIOS uses `CPU_ON` (function ID `0xC400_0003`) to bring secondary cores online. Invoked via HVC on QEMU, SMC on real hardware. |
| **Slab allocator** | Kernel object allocator with 5 size classes (64, 128, 256, 512, 4096 bytes). Backed by the buddy allocator's kernel pool. Features magazine caching and red zone corruption detection. Implemented in `mm/slab.rs`. |
| **SPSC** | Single-Producer Single-Consumer. Lock-free ring buffer pattern used for per-core logging. Only the owning core writes (producer); only the drain function reads (consumer). See SS2.3. |
| **StorageBudget** | Aggregate storage usage summary: `total_bytes`, `used_bytes`, `free_bytes`, `data_blocks`, `wal_used`, `index_entries`. Computed from Block Engine superblock, MemTable, ObjectIndex, and WAL state. Used for pressure monitoring and quota enforcement. |
| **StorageError** | Enum covering all storage failure modes (19 variants): `BlockNotFound`, `ChecksumFailed`, `DecryptionFailed`, `IoError`, `QuotaExceeded`, `DeviceFull`, `WalFull`, `SuperblockCorrupt`, `DeviceNotFound`, `VirtioError`, `MemTableFull`, `ObjectNotFound`, `SpaceNotFound`, `SpaceNotEmpty`, `VersionNotFound`, `NameExists`, `NotADirectory`, `FdTableFull`, `InvalidFd`. All variants are `Copy` (no `String` fields) for `no_std` compatibility. |
| **Superblock** | On-disk metadata block (4096 bytes, sectors 0--7) containing storage layout parameters: WAL region location, data region start, append pointer, and CRC-32C checksum. Magic value `0x41494F53_50414345` ("AIOSPACE"). |
| **TrapFrame** | 272-byte structure saved on exception entry from EL0. Contains all 31 general-purpose registers + SP_EL0 + ELR_EL1 + SPSR_EL1. `#[repr(C)]` layout matches assembly save/restore offsets in `exceptions.rs`. |
| **ThreadContext** | 296-byte structure saved during voluntary context switch between kernel threads. Contains 31 GP regs + SP + PC + PSTATE + TTBR0 + timer state. Used by `save_context`/`restore_context` in `context_switch.S`. |
| **TLBI** | TLB Invalidate instruction family. Variants include: `tlbi vmalle1` (local, all entries), `tlbi vmalle1is` (inner-shareable broadcast), `tlbi vae1is` (single virtual address, broadcast), `tlbi aside1is` (single ASID, broadcast). |
| **Trust level** | Security classification for processes: 0=kernel, 1=system service, 2=privileged agent, 3=normal agent, 4=sandboxed. Determines default resource limits and the scope of capabilities that can be granted. |
| **TTBR** | Translation Table Base Register. `TTBR0_EL1` holds the user-space page table root (bits [47:0] = physical address, bits [63:48] = ASID). `TTBR1_EL1` holds the kernel page table root. |
| **VirtIO** | Virtual I/O specification for device emulation. AIOS uses VirtIO MMIO legacy (v1) transport with polled I/O for the block device driver. The driver probes MMIO slots at `0x0A00_0000` with 512-byte stride. |
| **W^X** | Write XOR Execute policy. Every memory page is either writable or executable, never both. Enforced at the page table level via PXN (Privileged Execute-Never) and UXN (Unprivileged Execute-Never) bits. |
| **WAL** | Write-Ahead Log. Circular buffer of 64-byte entries on disk (sectors 8--131079, 64 MiB) providing crash safety for the Block Engine. Entries are appended uncommitted, then committed after data is written. Recovery replays committed entries and salvages uncommitted entries with valid CRC. Implemented in `storage/wal.rs`. |
| **WFE** | Wait For Event instruction. Puts the core in a low-power state until an event (from `sev` or an interrupt) occurs. Used for secondary core parking and the halt loop. Preferred over `wfi` because `sev` wakes all `wfe`-parked cores simultaneously. |
