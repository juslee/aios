//! Optional negative test of the IRQ lock re-entry diagnostic.
//!
//! The CPU 0 test thread deliberately acquires THREAD_TABLE twice. The lock
//! masks IRQs on the first acquisition, so the second acquisition must fail
//! with `lock re-entry: THREAD_TABLE on CPU 0 ctx=thread` and the first
//! acquisition's source location.

use core::fmt::Write;
use core::sync::atomic::Ordering;

use crate::arch::aarch64::timer::TICK_COUNT;
use crate::arch::aarch64::uart::UartWriter;
use crate::sched;
use crate::task::{CpuSet, SchedulerClass, Thread, ThreadId, THREAD_TABLE};

/// Ticks the thread yields before it takes the lock, so that the scheduler,
/// the other threads and the first drains are running. Below the bench's
/// 500-tick settle, so the bench result block does not overlap the panic.
const SETTLE_TICKS: u64 = 200;

/// Create the self-test thread and queue it on CPU 0. Call during boot,
/// before `sched::start()`.
pub fn init() {
    let stack_phys = sched::alloc_kernel_stack();
    let stack_virt_top = sched::phys_to_virt(stack_phys) + sched::STACK_SIZE;

    let mut thread = Thread::new_kernel(
        ThreadId(0xC00),
        b"tw-selftest\0\0\0\0\0",
        selftest_entry as *const () as usize,
        stack_phys,
    );
    // Interactive, like the bench threads: CPU 0 picks classes in strict
    // priority order, and after Gate 1 the Interactive bench main spins
    // there for good, so a Normal thread pinned to CPU 0 would never run.
    thread.sched.class = SchedulerClass::Interactive;
    thread.sched.effective_class = SchedulerClass::Interactive;
    // Pin the test so the expected report has an unambiguous CPU.
    thread.sched.affinity = CpuSet::single(0);
    thread.context.sp = stack_virt_top as u64;

    let idx = sched::allocate_thread(thread).expect("thread table full for tripwire selftest");
    sched::enqueue_on_cpu(0, ThreadId(idx as u32), SchedulerClass::Interactive);
    crate::kinfo!(Sched, "Tripwire selftest thread created");
}

/// Self-test thread entry.
fn selftest_entry() -> ! {
    // SAFETY: DAIFClr #0x2 clears the IRQ mask bit, which is permitted at
    // EL1 where kernel threads run. The scheduler and the timer are
    // initialised before any thread is dispatched. Unmasking earlier would
    // let a tick preempt code that requires IRQs masked; nothing here does.
    unsafe { core::arch::asm!("msr DAIFClr, #0x2") };

    let start = TICK_COUNT.load(Ordering::Relaxed);
    while TICK_COUNT.load(Ordering::Relaxed).wrapping_sub(start) < SETTLE_TICKS {
        sched::thread_yield();
    }

    let mut w = UartWriter;
    let _ = writeln!(w, "[selftest] attempting IRQ lock re-entry");
    let guard = THREAD_TABLE.lock();
    let _reentry = THREAD_TABLE.lock();
    drop(guard);
    panic!("tripwire selftest: re-entry unexpectedly succeeded");
}
