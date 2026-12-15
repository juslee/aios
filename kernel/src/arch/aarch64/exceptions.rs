//! Exception vector table and boot diagnostics for aarch64.
//!
//! The boot.S stub vectors serve as a safety net for the window between `_start`
//! and `kernel_main`. This Rust-owned table is installed from `kernel_main`.
//!
//! Handled entries:
//! - Current EL with SP_ELx, synchronous: reads ESR_EL1, FAR_EL1, ELR_EL1,
//!   the SP at the exception and SPSR_EL1, prints diagnostics (data and
//!   instruction aborts decoded, e.g. guard page faults; then the registers,
//!   the CPU's thread and context, and a `[tripwire] src=exc` line) and
//!   halts the core.
//! - Current EL with SP_ELx, IRQ: `irq_el1_entry` saves a full `TrapFrame`
//!   (x0-x30, ELR_EL1, SPSR_EL1), calls `irq_handler_el1` (handler and EOI)
//!   and then `irq_exit` (the one preemption point), restores the whole
//!   frame, ELR_EL1 and SPSR_EL1 included, and returns with `eret`.
//! - Lower EL (AArch64), synchronous and IRQ: full `TrapFrame` save, the
//!   handler (and `irq_exit` for IRQs), restore, `eret`.
//!
//! All other entries (SP_EL0, FIQ, SError, AArch32) halt with `b .`.

use core::arch::global_asm;

use shared::tripwire::Key;

use crate::arch::aarch64::trap::TrapFrame;
use crate::observability::tripwire;

// ---------------------------------------------------------------------------
// Rust-owned exception vector table
// ---------------------------------------------------------------------------
// Section .text.rvectors is placed by the linker script with ALIGN(2048).
// Each of the 16 entries occupies 128 bytes (.balign 128) per ARMv8-A spec.
global_asm!(
    ".section .text.rvectors, \"ax\"",
    ".balign 2048",
    ".global __vector_table_el1",
    "__vector_table_el1:",
    "",
    "// Current EL with SP_EL0",
    ".balign 128",
    "    b .",
    ".balign 128",
    "    b .",
    ".balign 128",
    "    b .",
    ".balign 128",
    "    b .",
    "",
    "// Current EL with SP_ELx — Synchronous",
    "// 13 of the slot's 32 instructions. x3 = the SP at the exception (the",
    "// three pushes below are 48 bytes), x4 = SPSR_EL1.",
    ".balign 128",
    "    stp x29, x30, [sp, #-16]!",
    "    stp x0, x1, [sp, #-16]!",
    "    stp x2, x3, [sp, #-16]!",
    "    mrs x0, ESR_EL1",
    "    mrs x1, FAR_EL1",
    "    mrs x2, ELR_EL1",
    "    add x3, sp, #48",
    "    mrs x4, SPSR_EL1",
    "    bl sync_exception_handler",
    "    ldp x2, x3, [sp], #16",
    "    ldp x0, x1, [sp], #16",
    "    ldp x29, x30, [sp], #16",
    "    b .", // halt after handler (no eret for now)
    "// Current EL with SP_ELx — IRQ",
    ".balign 128",
    "    b irq_el1_entry",
    "// Current EL with SP_ELx — FIQ",
    ".balign 128",
    "    b .",
    "// Current EL with SP_ELx — SError",
    ".balign 128",
    "    b .",
    "",
    "// Lower EL using AArch64 — Synchronous (SVC, data/instruction abort)",
    ".balign 128",
    "    b lower_el_sync_entry",
    "// Lower EL using AArch64 — IRQ",
    ".balign 128",
    "    b lower_el_irq_entry",
    "// Lower EL using AArch64 — FIQ",
    ".balign 128",
    "    b .",
    "// Lower EL using AArch64 — SError",
    ".balign 128",
    "    b .",
    "",
    "// Lower EL using AArch32",
    ".balign 128",
    "    b .",
    ".balign 128",
    "    b .",
    ".balign 128",
    "    b .",
    ".balign 128",
    "    b .",
);

// ---------------------------------------------------------------------------
// Out-of-line exception entry stubs (outside vector table, no size limit)
// ---------------------------------------------------------------------------

// Lower EL Synchronous: full TrapFrame save (272 bytes), dispatch, restore, eret.
global_asm!(
    ".section .text, \"ax\"",
    "",
    // Lower EL Sync — saves full TrapFrame, calls lower_el_sync_handler, restores, erets.
    ".global lower_el_sync_entry",
    "lower_el_sync_entry:",
    "    sub sp, sp, #272", // allocate TrapFrame
    "    stp x0,  x1,  [sp, #0x00]",
    "    stp x2,  x3,  [sp, #0x10]",
    "    stp x4,  x5,  [sp, #0x20]",
    "    stp x6,  x7,  [sp, #0x30]",
    "    stp x8,  x9,  [sp, #0x40]",
    "    stp x10, x11, [sp, #0x50]",
    "    stp x12, x13, [sp, #0x60]",
    "    stp x14, x15, [sp, #0x70]",
    "    stp x16, x17, [sp, #0x80]",
    "    stp x18, x19, [sp, #0x90]",
    "    stp x20, x21, [sp, #0xa0]",
    "    stp x22, x23, [sp, #0xb0]",
    "    stp x24, x25, [sp, #0xc0]",
    "    stp x26, x27, [sp, #0xd0]",
    "    stp x28, x29, [sp, #0xe0]",
    "    str x30,      [sp, #0xf0]", // x30 (LR)
    "    mrs x1, SP_EL0",
    "    str x1,        [sp, #0xf8]", // sp_el0
    "    mrs x1, ELR_EL1",
    "    str x1,        [sp, #0x100]", // elr_el1
    "    mrs x1, SPSR_EL1",
    "    str x1,        [sp, #0x108]", // spsr_el1
    "",
    "    mov x0, sp", // x0 = &TrapFrame
    "    bl lower_el_sync_handler",
    "",
    "    // Restore",
    "    ldr x1,        [sp, #0x108]",
    "    msr SPSR_EL1, x1",
    "    ldr x1,        [sp, #0x100]",
    "    msr ELR_EL1, x1",
    "    ldr x1,        [sp, #0xf8]",
    "    msr SP_EL0, x1",
    "    ldp x0,  x1,  [sp, #0x00]",
    "    ldp x2,  x3,  [sp, #0x10]",
    "    ldp x4,  x5,  [sp, #0x20]",
    "    ldp x6,  x7,  [sp, #0x30]",
    "    ldp x8,  x9,  [sp, #0x40]",
    "    ldp x10, x11, [sp, #0x50]",
    "    ldp x12, x13, [sp, #0x60]",
    "    ldp x14, x15, [sp, #0x70]",
    "    ldp x16, x17, [sp, #0x80]",
    "    ldp x18, x19, [sp, #0x90]",
    "    ldp x20, x21, [sp, #0xa0]",
    "    ldp x22, x23, [sp, #0xb0]",
    "    ldp x24, x25, [sp, #0xc0]",
    "    ldp x26, x27, [sp, #0xd0]",
    "    ldp x28, x29, [sp, #0xe0]",
    "    ldr x30,      [sp, #0xf0]",
    "    add sp, sp, #272",
    "    eret",
    "",
    // Current EL IRQ — full TrapFrame (crash-fix step 3, ADR F1 + F2). The
    // 272-byte frame on the interrupted thread's stack has the `TrapFrame`
    // layout: x0-x30 at 0x00-0xf0, 0x0f8 unused at EL1 (xzr), ELR_EL1 at
    // 0x100, SPSR_EL1 at 0x108. SP stays 16-byte aligned (272 = 17 * 16).
    // `irq_handler_el1` does the handler's work and EOI and never switches.
    // `irq_exit(frame)` is the one preemption point: it may switch this
    // thread out, and this thread comes back through it later, possibly on
    // another CPU, after other exceptions have rewritten ELR_EL1/SPSR_EL1.
    // So the stub reloads both from the frame before `eret`, with IRQs
    // still masked (exception entry set PSTATE.I, and every path that
    // resumes a thread runs masked). The frame travels with the thread.
    ".global irq_el1_entry",
    "irq_el1_entry:",
    "    sub sp, sp, #272",
    "    stp x0,  x1,  [sp, #0x00]",
    "    stp x2,  x3,  [sp, #0x10]",
    "    stp x4,  x5,  [sp, #0x20]",
    "    stp x6,  x7,  [sp, #0x30]",
    "    stp x8,  x9,  [sp, #0x40]",
    "    stp x10, x11, [sp, #0x50]",
    "    stp x12, x13, [sp, #0x60]",
    "    stp x14, x15, [sp, #0x70]",
    "    stp x16, x17, [sp, #0x80]",
    "    stp x18, x19, [sp, #0x90]",
    "    stp x20, x21, [sp, #0xa0]",
    "    stp x22, x23, [sp, #0xb0]",
    "    stp x24, x25, [sp, #0xc0]",
    "    stp x26, x27, [sp, #0xd0]",
    "    stp x28, x29, [sp, #0xe0]",
    "    stp x30, xzr, [sp, #0xf0]", // LR; sp_el0 slot unused at EL1
    "    mrs x0, ELR_EL1",
    "    mrs x1, SPSR_EL1",
    "    stp x0,  x1,  [sp, #0x100]", // elr_el1, spsr_el1
    "",
    "    bl irq_handler_el1",
    "    mov x0, sp", // x0 = &TrapFrame
    "    bl irq_exit",
    "",
    "    ldp x0,  x1,  [sp, #0x100]",
    "    msr ELR_EL1, x0",
    "    msr SPSR_EL1, x1",
    "    ldp x0,  x1,  [sp, #0x00]",
    "    ldp x2,  x3,  [sp, #0x10]",
    "    ldp x4,  x5,  [sp, #0x20]",
    "    ldp x6,  x7,  [sp, #0x30]",
    "    ldp x8,  x9,  [sp, #0x40]",
    "    ldp x10, x11, [sp, #0x50]",
    "    ldp x12, x13, [sp, #0x60]",
    "    ldp x14, x15, [sp, #0x70]",
    "    ldp x16, x17, [sp, #0x80]",
    "    ldp x18, x19, [sp, #0x90]",
    "    ldp x20, x21, [sp, #0xa0]",
    "    ldp x22, x23, [sp, #0xb0]",
    "    ldp x24, x25, [sp, #0xc0]",
    "    ldp x26, x27, [sp, #0xd0]",
    "    ldp x28, x29, [sp, #0xe0]",
    "    ldr x30,      [sp, #0xf0]",
    "    add sp, sp, #272",
    "    eret",
    "",
    // Lower EL IRQ — full TrapFrame save (same as Sync but calls irq_handler_el1).
    ".global lower_el_irq_entry",
    "lower_el_irq_entry:",
    "    sub sp, sp, #272",
    "    stp x0,  x1,  [sp, #0x00]",
    "    stp x2,  x3,  [sp, #0x10]",
    "    stp x4,  x5,  [sp, #0x20]",
    "    stp x6,  x7,  [sp, #0x30]",
    "    stp x8,  x9,  [sp, #0x40]",
    "    stp x10, x11, [sp, #0x50]",
    "    stp x12, x13, [sp, #0x60]",
    "    stp x14, x15, [sp, #0x70]",
    "    stp x16, x17, [sp, #0x80]",
    "    stp x18, x19, [sp, #0x90]",
    "    stp x20, x21, [sp, #0xa0]",
    "    stp x22, x23, [sp, #0xb0]",
    "    stp x24, x25, [sp, #0xc0]",
    "    stp x26, x27, [sp, #0xd0]",
    "    stp x28, x29, [sp, #0xe0]",
    "    str x30,      [sp, #0xf0]",
    "    mrs x1, SP_EL0",
    "    str x1,        [sp, #0xf8]",
    "    mrs x1, ELR_EL1",
    "    str x1,        [sp, #0x100]",
    "    mrs x1, SPSR_EL1",
    "    str x1,        [sp, #0x108]",
    "",
    "    bl irq_handler_el1",
    "    mov x0, sp", // x0 = &TrapFrame
    "    bl irq_exit",
    "",
    "    ldr x1,        [sp, #0x108]",
    "    msr SPSR_EL1, x1",
    "    ldr x1,        [sp, #0x100]",
    "    msr ELR_EL1, x1",
    "    ldr x1,        [sp, #0xf8]",
    "    msr SP_EL0, x1",
    "    ldp x0,  x1,  [sp, #0x00]",
    "    ldp x2,  x3,  [sp, #0x10]",
    "    ldp x4,  x5,  [sp, #0x20]",
    "    ldp x6,  x7,  [sp, #0x30]",
    "    ldp x8,  x9,  [sp, #0x40]",
    "    ldp x10, x11, [sp, #0x50]",
    "    ldp x12, x13, [sp, #0x60]",
    "    ldp x14, x15, [sp, #0x70]",
    "    ldp x16, x17, [sp, #0x80]",
    "    ldp x18, x19, [sp, #0x90]",
    "    ldp x20, x21, [sp, #0xa0]",
    "    ldp x22, x23, [sp, #0xb0]",
    "    ldp x24, x25, [sp, #0xc0]",
    "    ldp x26, x27, [sp, #0xd0]",
    "    ldp x28, x29, [sp, #0xe0]",
    "    ldr x30,      [sp, #0xf0]",
    "    add sp, sp, #272",
    "    eret",
);

/// Read the current exception level from `CurrentEL` (bits [3:2]).
pub fn current_el() -> u8 {
    let el: u64;
    // SAFETY: Reading CurrentEL is a pure register read with no side effects,
    // safe at any exception level.
    unsafe {
        core::arch::asm!("mrs {}, CurrentEL", out(reg) el, options(nomem, nostack, preserves_flags))
    };
    ((el >> 2) & 0x3) as u8
}

/// Read the core ID from `MPIDR_EL1` (Aff0 field, bits [7:0]).
pub fn core_id() -> u8 {
    let mpidr: u64;
    // SAFETY: Reading MPIDR_EL1 is a pure register read with no side effects,
    // safe at EL1.
    unsafe {
        core::arch::asm!("mrs {}, MPIDR_EL1", out(reg) mpidr, options(nomem, nostack, preserves_flags))
    };
    (mpidr & 0xFF) as u8
}

/// Install the Rust-defined exception vector table to `VBAR_EL1`.
///
/// Replaces the boot.S stub vectors. Returns the installed address for
/// diagnostic verification.
pub fn install_vector_table() -> u64 {
    extern "C" {
        static __vector_table_el1: u8;
    }
    let addr = core::ptr::addr_of!(__vector_table_el1) as u64;
    // SAFETY: __vector_table_el1 is defined in the global_asm above, placed in
    // a 2048-byte aligned section as required by VBAR_EL1. Writing VBAR_EL1
    // at EL1 is safe — it only changes where exceptions vector to.
    unsafe {
        core::arch::asm!(
            "msr VBAR_EL1, {addr}",
            "isb",
            addr = in(reg) addr,
            options(nomem, nostack, preserves_flags),
        );
    }
    addr
}

/// The EL1 IRQ exit: the one preemption point (crash-fix ADR F2, step 3).
///
/// `irq_el1_entry` and `lower_el_irq_entry` call this after
/// `irq_handler_el1` has done the handler's work and EOI, with `frame` the
/// `TrapFrame` they saved on the interrupted thread's stack. The preemption
/// check may switch this thread out; when it is resumed later, possibly on
/// another CPU, it returns here and the stub reloads ELR_EL1 and SPSR_EL1
/// from `frame` before `eret` (F1). The registers then hold what the last
/// exception on the resuming CPU wrote, so a difference from `frame` adds 1
/// to `elrmm` or `spsrmm` in this CPU's row: since step 3 these count H1
/// events that the restore corrected, not ones that escaped.
///
/// A spurious IRQ (INTID 1020 or above) also reaches this point and may
/// preempt, unlike before step 3. That is intended: with the full frame
/// saved, every IRQ exit is a safe point, and `NEED_RESCHED` alone decides.
///
/// IRQ path: IRQs are masked here (exception entry sets PSTATE.I, and every
/// dispatch that resumes a thread runs with IRQs masked). No `core::fmt`,
/// and it compares register values only: CPUs 1–3 run their IRQ path at
/// physical-alias PCs, so an address this code computed would be physical
/// there.
#[no_mangle]
#[inline(never)]
extern "C" fn irq_exit(frame: &TrapFrame) {
    tripwire::irq_preempt_check();
    crate::sched::check_preemption();
    if read_elr_el1() != frame.elr_el1 {
        tripwire::bump_masked(Key::Elrmm, 0);
    }
    if read_spsr_el1() != frame.spsr_el1 {
        tripwire::bump_masked(Key::Spsrmm, 0);
    }
    // Back to thread context, on the CPU this thread returns on.
    tripwire::irq_leave();
}

/// Synchronous exception handler called from the vector table.
///
/// Decodes ESR_EL1 to identify the exception class and prints diagnostics.
/// Uses direct putc() instead of println!() to avoid recursive faults when
/// TTBR0 has been switched away from the identity map.
///
/// The head line and the Abort line are unchanged; the soak harness parses
/// them. Then come, all lowercase:
///
/// ```text
///   regs: sp=0x… spsr=0x… ttbr0=0x… vbar=0x…
///   ctx: cpu=0 tid=12 irq=1 sched=0
/// [tripwire] v=2 src=exc …
/// ```
///
/// `sp` is the SP when the exception was taken (the stub passes it), and
/// `ttbr0` and `vbar` are read here. Exception entry masked IRQs.
#[no_mangle]
extern "C" fn sync_exception_handler(esr: u64, far: u64, elr: u64, sp: u64, spsr: u64) {
    use crate::arch::aarch64::uart::putc;

    let ec = (esr >> 26) & 0x3F;

    // Print using only putc — safe even when TTBR0 is switched
    put_str("EXCEPTION[CPU ");
    putc(b'0' + core_id());
    put_str("]: ESR=0x");
    put_hex(esr);
    put_str(" EC=0x");
    put_hex(ec);
    put_str(" FAR=0x");
    put_hex(far);
    put_str(" ELR=0x");
    put_hex(elr);
    putc(b'\r');
    putc(b'\n');

    match ec {
        0x24 | 0x25 => {
            put_str("  Data Abort at 0x");
            put_hex(far);
            putc(b'\r');
            putc(b'\n');
        }
        0x20 | 0x21 => {
            put_str("  Instruction Abort at 0x");
            put_hex(far);
            putc(b'\r');
            putc(b'\n');
        }
        _ => {}
    }

    put_str("  regs: sp=0x");
    put_hex(sp);
    put_str(" spsr=0x");
    put_hex(spsr);
    put_str(" ttbr0=0x");
    put_hex(read_ttbr0_el1());
    put_str(" vbar=0x");
    put_hex(read_vbar_el1());
    putc(b'\r');
    putc(b'\n');
    tripwire::print_exception_ctx();

    // Halt this core to prevent infinite re-fault loops.
    // SAFETY: wfe is a hint instruction, safe at any EL.
    loop {
        unsafe { core::arch::asm!("wfe") };
    }
}

/// Print a string using direct putc (no formatting machinery).
fn put_str(s: &str) {
    for b in s.bytes() {
        crate::arch::aarch64::uart::putc(b);
    }
}

/// Print a 64-bit value as hex using direct putc.
fn put_hex(val: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for i in (0..16).rev() {
        let nibble = ((val >> (i * 4)) & 0xF) as usize;
        crate::arch::aarch64::uart::putc(HEX[nibble]);
    }
}

/// Read the current `VBAR_EL1` value.
pub fn read_vbar_el1() -> u64 {
    let vbar: u64;
    // SAFETY: Reading VBAR_EL1 is a pure register read, safe at EL1.
    unsafe {
        core::arch::asm!("mrs {}, VBAR_EL1", out(reg) vbar, options(nomem, nostack, preserves_flags))
    };
    vbar
}

/// Read `TTBR0_EL1`: ASID in bits [63:48], translation table base below.
pub fn read_ttbr0_el1() -> u64 {
    let ttbr0: u64;
    // SAFETY: TTBR0_EL1 is readable at EL1 and reading it has no side
    // effects. All kernel code runs at EL1, which the boot path establishes.
    // At EL0 the read would trap as an undefined instruction and the
    // exception handler would report it.
    unsafe {
        core::arch::asm!("mrs {}, TTBR0_EL1", out(reg) ttbr0, options(nomem, nostack, preserves_flags))
    };
    ttbr0
}

/// Read `ELR_EL1`: the return address the next `eret` on this CPU uses.
/// In IRQ context with no exception returned since entry, that is the PC
/// the IRQ interrupted (the panic report's `irq_elr`).
#[inline(always)]
pub(crate) fn read_elr_el1() -> u64 {
    let elr: u64;
    // SAFETY: ELR_EL1 is readable at EL1 and reading it has no side effects.
    // All kernel code runs at EL1, which the boot path establishes. At EL0
    // the read would trap as an undefined instruction and the exception
    // handler would report it.
    unsafe {
        core::arch::asm!("mrs {}, ELR_EL1", out(reg) elr, options(nomem, nostack, preserves_flags))
    };
    elr
}

/// Read `SPSR_EL1`: the PSTATE the next `eret` on this CPU restores.
#[inline(always)]
fn read_spsr_el1() -> u64 {
    let spsr: u64;
    // SAFETY: SPSR_EL1 is readable at EL1 and reading it has no side
    // effects. All kernel code runs at EL1, which the boot path establishes.
    // At EL0 the read would trap as an undefined instruction and the
    // exception handler would report it.
    unsafe {
        core::arch::asm!("mrs {}, SPSR_EL1", out(reg) spsr, options(nomem, nostack, preserves_flags))
    };
    spsr
}
