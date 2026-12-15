//! Gate 1 benchmark: IPC round-trip, context switch, and shared memory throughput.
//!
//! Runs all benchmarks sequentially from a single thread, producing structured
//! output with avg/p99 latencies. Gate 1 criteria:
//! - IPC round-trip < 10 us
//! - Context switch < 20 us

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

use crate::arch::aarch64::timer;
use crate::arch::aarch64::uart::UartWriter;
use crate::cap;
use crate::ipc::{self, ChannelId};
use crate::observability::tripwire;
use crate::sched;
use crate::task::process::{process_install, KernelResourceLimits, ProcessId};
use crate::task::{CpuSet, SchedulerClass, Thread, ThreadId};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Number of IPC round-trip iterations.
const IPC_ITERATIONS: usize = 10_000;

/// Number of context switch iterations.
const CTX_SWITCH_ITERATIONS: usize = 1_000;

/// Shared memory throughput test size (256 KiB).
const SHM_SIZE: usize = 256 * 1024;

/// Maximum samples for p99 computation.
const MAX_SAMPLES: usize = 10_000;

// ---------------------------------------------------------------------------
// Bench result (samples stored in BSS — stack is only 32KB)
// ---------------------------------------------------------------------------

/// Static sample buffer in BSS (80 KiB). Benchmarks run sequentially,
/// so a single shared buffer is safe.
static SAMPLE_BUF: Mutex<[u64; MAX_SAMPLES]> = Mutex::new([0u64; MAX_SAMPLES]);

struct BenchResult {
    name: &'static str,
    iterations: usize,
    min_ns: u64,
    max_ns: u64,
    total_ns: u64,
    sample_count: usize,
}

impl BenchResult {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            iterations: 0,
            min_ns: u64::MAX,
            max_ns: 0,
            total_ns: 0,
            sample_count: 0,
        }
    }

    fn record(&mut self, ns: u64) {
        self.iterations += 1;
        self.total_ns += ns;
        if ns < self.min_ns {
            self.min_ns = ns;
        }
        if ns > self.max_ns {
            self.max_ns = ns;
        }
        if self.sample_count < MAX_SAMPLES {
            let mut buf = SAMPLE_BUF.lock();
            buf[self.sample_count] = ns;
            self.sample_count += 1;
        }
    }

    fn avg_ns(&self) -> u64 {
        if self.iterations == 0 {
            0
        } else {
            self.total_ns / self.iterations as u64
        }
    }

    fn avg_us(&self) -> u64 {
        self.avg_ns() / 1000
    }

    /// Whether the benchmark measured at least one iteration and its average
    /// is below `limit_us`. A run with no successful iteration has no
    /// average (`avg_ns` reports 0 for it), so it fails rather than passing
    /// on that 0.
    fn passes_below_us(&self, limit_us: u64) -> bool {
        self.iterations > 0 && self.avg_us() < limit_us
    }

    /// Compute p99 latency using in-place insertion sort on the static buffer.
    fn p99_ns(&self) -> u64 {
        if self.sample_count == 0 {
            return 0;
        }
        let mut buf = SAMPLE_BUF.lock();
        // Insertion sort in place (only the valid range).
        for i in 1..self.sample_count {
            let key = buf[i];
            let mut j = i;
            while j > 0 && buf[j - 1] > key {
                buf[j] = buf[j - 1];
                j -= 1;
            }
            buf[j] = key;
        }
        let idx = self.sample_count * 99 / 100;
        buf[idx]
    }

    fn p99_us(&self) -> u64 {
        self.p99_ns() / 1000
    }

    /// Reset the static sample buffer for the next benchmark.
    fn reset_samples(&self) {
        let mut buf = SAMPLE_BUF.lock();
        for v in buf[..self.sample_count].iter_mut() {
            *v = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// Time conversion
// ---------------------------------------------------------------------------

/// Convert counter ticks to nanoseconds.
/// Delegates to the shared crate's portable implementation.
#[inline(always)]
fn ticks_to_ns(ticks: u64) -> u64 {
    shared::ticks_to_ns(ticks, timer::read_cntfrq())
}

// ---------------------------------------------------------------------------
// Synchronization
// ---------------------------------------------------------------------------

/// Signal that the bench server is ready.
static BENCH_SERVER_READY: AtomicBool = AtomicBool::new(false);

/// Channel for bench IPC tests.
static BENCH_CHANNEL: AtomicU32 = AtomicU32::new(u32::MAX);

/// Signal to bench server to exit.
static BENCH_SERVER_EXIT: AtomicBool = AtomicBool::new(false);

/// Yield-partner ready for context switch benchmark.
static BENCH_YIELD_PARTNER_READY: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------
// Bench server thread
// ---------------------------------------------------------------------------

/// Bench IPC server: sits in ipc_recv loop, replies immediately.
/// Runs with IRQs unmasked throughout, like every other kernel thread, so
/// the timer can preempt it and the measured workload matches normal
/// scheduling.
fn bench_server_entry() -> ! {
    // SAFETY: DAIFClr #0x2 clears the IRQ mask bit. Safe at EL1.
    unsafe { core::arch::asm!("msr DAIFClr, #0x2") };

    // Wait for channel to be set (yield to let main thread run).
    let ch = loop {
        let val = BENCH_CHANNEL.load(Ordering::Acquire);
        if val != u32::MAX {
            break ChannelId::from_raw(val);
        }
        sched::thread_yield();
    };

    // Signal ready.
    BENCH_SERVER_READY.store(true, Ordering::Release);

    let mut recv_buf = [0u8; ipc::MAX_MESSAGE_SIZE];

    loop {
        if BENCH_SERVER_EXIT.load(Ordering::Acquire) {
            break;
        }

        match ipc::ipc_recv(ch, &mut recv_buf, 100) {
            Ok((len, _sender)) => {
                // Echo back the same data.
                let _ = ipc::ipc_reply(ch, &recv_buf[..len]);
            }
            Err(_) => {
                // Timeout or error — continue.
            }
        }
    }

    loop {
        // SAFETY: wfe is a hint instruction, safe at EL1.
        unsafe { core::arch::asm!("wfe") };
    }
}

/// Yield partner for context switch benchmark.
fn bench_yield_entry() -> ! {
    // SAFETY: DAIFClr #0x2 clears the IRQ mask bit. Safe at EL1.
    unsafe { core::arch::asm!("msr DAIFClr, #0x2") };

    BENCH_YIELD_PARTNER_READY.store(true, Ordering::Release);

    // Just keep yielding — the bench main thread measures the switch time.
    loop {
        sched::thread_yield();
    }
}

// ---------------------------------------------------------------------------
// Benchmark implementations
// ---------------------------------------------------------------------------

/// Benchmark IPC round-trip (same core).
fn bench_ipc_same_core(ch: ChannelId) -> BenchResult {
    let mut result = BenchResult::new("IPC round-trip (same core)");
    let send_buf = [0xABu8; 8];
    let mut recv_buf = [0u8; ipc::MAX_MESSAGE_SIZE];

    // Warm up.
    for _ in 0..100 {
        let _ = ipc::ipc_call(ch, &send_buf, &mut recv_buf, 1000);
    }

    // IRQs stay unmasked during measurement, so timer preemption is part
    // of the measured workload. Masking here would not hold anyway: the
    // IPC direct-switch path unmasks IRQs on return.
    for _i in 0..IPC_ITERATIONS {
        let start = timer::read_counter();
        let r = ipc::ipc_call(ch, &send_buf, &mut recv_buf, 1000);
        let end = timer::read_counter();
        if r >= 0 {
            let ns = ticks_to_ns(end.wrapping_sub(start));
            result.record(ns);
        }
    }

    result
}

/// Benchmark context switch via yield.
fn bench_context_switch() -> BenchResult {
    let mut result = BenchResult::new("Context switch");

    // Wait for yield partner to be ready.
    while !BENCH_YIELD_PARTNER_READY.load(Ordering::Acquire) {
        sched::thread_yield();
    }

    // Warm up.
    for _ in 0..50 {
        sched::thread_yield();
    }

    for _ in 0..CTX_SWITCH_ITERATIONS {
        let start = timer::read_counter();
        sched::thread_yield();
        let end = timer::read_counter();
        let ns = ticks_to_ns(end.wrapping_sub(start));
        result.record(ns);
    }
    result
}

/// Benchmark shared memory throughput.
fn bench_shmem_throughput() -> (u64, u64) {
    // Allocate a shared memory region.
    let pid = ProcessId(8);
    let flags = crate::mm::pgtable::VmFlags::READ | crate::mm::pgtable::VmFlags::WRITE;

    // The creator's minted SharedMemoryAccess authorises the map below.
    let region = match crate::ipc::shmem::shared_memory_create(pid, SHM_SIZE, flags) {
        Ok((id, _access)) => id,
        Err(_) => return (0, 0),
    };

    // Map the region (registers the mapping in the table).
    if crate::ipc::shmem::shared_memory_map(pid, region, flags).is_err() {
        let _ = crate::ipc::shmem::shared_memory_unmap(pid, region);
        return (0, 0);
    }

    // Phase 3: kernel threads access shared memory via the direct map, and
    // only under a borrow, which keeps the frames allocated even if the
    // region is destroyed during the loops.
    let borrow = match crate::ipc::shmem::region_borrow(pid, region) {
        Ok(b) if b.len() >= SHM_SIZE => b,
        Ok(b) => {
            crate::ipc::shmem::region_release(b);
            let _ = crate::ipc::shmem::shared_memory_unmap(pid, region);
            return (0, 0);
        }
        Err(_) => {
            let _ = crate::ipc::shmem::shared_memory_unmap(pid, region);
            return (0, 0);
        }
    };
    let dmap_va = borrow.addr();

    // Write benchmark.
    let start = timer::read_counter();
    // SAFETY: dmap_va is the direct-map address of the region's frames, and
    // `borrow` (from region_borrow, released only after both loops) keeps
    // those frames allocated: a region destroyed while borrowed drains
    // instead of being freed. The borrow's len is at least SHM_SIZE (checked
    // above), and the direct map covers all RAM read-write.
    // region_borrow/region_release maintain the borrow count under
    // SHARED_REGION_TABLE; kmap.rs maintains the direct map.
    // Without the borrow, a cascade during the loops could free the frames
    // and these writes would corrupt pages handed to another owner.
    unsafe {
        let ptr = dmap_va as *mut u8;
        for i in 0..SHM_SIZE {
            core::ptr::write_volatile(ptr.add(i), 0xAA);
        }
    }
    let end = timer::read_counter();
    let write_ns = ticks_to_ns(end.wrapping_sub(start));

    // Read benchmark.
    let start = timer::read_counter();
    // SAFETY: the same borrowed range as the write loop: `borrow` is still
    // held, so the region's frames stay allocated, and the range is at least
    // SHM_SIZE bytes.
    // region_borrow/region_release maintain the borrow count under
    // SHARED_REGION_TABLE; kmap.rs maintains the direct map.
    // Reading freed frames would return another owner's data.
    unsafe {
        let ptr = dmap_va as *const u8;
        let mut sum: u64 = 0;
        for i in 0..SHM_SIZE {
            sum += core::ptr::read_volatile(ptr.add(i)) as u64;
        }
        // Prevent optimization.
        core::hint::black_box(sum);
    }
    let end = timer::read_counter();
    let read_ns = ticks_to_ns(end.wrapping_sub(start));

    // Clean up: release the borrow, then unmap, which frees the region.
    crate::ipc::shmem::region_release(borrow);
    let _ = crate::ipc::shmem::shared_memory_unmap(pid, region);

    // Calculate MB/s: size_bytes / time_ns * 1000 = MB/s
    let write_mbs = (SHM_SIZE as u64 * 1000).checked_div(write_ns).unwrap_or(0);
    let read_mbs = (SHM_SIZE as u64 * 1000).checked_div(read_ns).unwrap_or(0);

    (write_mbs, read_mbs)
}

// ---------------------------------------------------------------------------
// Main entry
// ---------------------------------------------------------------------------

/// The bench's UART writer. Each `write!`/`writeln!` call goes out with this
/// CPU's IRQs masked, so a tick cannot preempt bench main in the middle of a
/// line and let another thread on the same CPU, or the heartbeat, print into
/// it. Mid-line interleaving split `=== Gate 1 Complete ===` in two 2026-12-15
/// soaks (#266 gpu run 13, #300 text run 7), and the soak classifier then
/// read a finished bench as a wedge. Other CPUs can still interleave, because
/// the UART has no lock; both observed cases came from this CPU.
struct LineWriter;

impl core::fmt::Write for LineWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        crate::arch::aarch64::daif::with_irqs_masked(|| UartWriter.write_str(s))
    }

    fn write_fmt(&mut self, args: core::fmt::Arguments<'_>) -> core::fmt::Result {
        crate::arch::aarch64::daif::with_irqs_masked(|| core::fmt::write(&mut UartWriter, args))
    }
}

/// Main benchmark entry point. Creates server threads, runs benchmarks,
/// prints Gate 1 results.
pub fn bench_main_entry() -> ! {
    // SAFETY: DAIFClr #0x2 clears the IRQ mask bit. Safe at EL1.
    unsafe { core::arch::asm!("msr DAIFClr, #0x2") };

    // Wait for system to settle (yield to let other threads run).
    {
        let start = timer::TICK_COUNT.load(Ordering::Relaxed);
        while timer::TICK_COUNT.load(Ordering::Relaxed) < start + 500 {
            sched::thread_yield();
        }
    }

    // The bench prints its block straight to the UART, which has no lock.
    // Hold CPU 0's tripwire lines back until the block is done, so the two
    // do not interleave byte by byte.
    tripwire::set_console_busy(true);

    let mut w = LineWriter;
    let _ = writeln!(w, "\n[bench] === Gate 1 Benchmark ===");

    // --- Setup: Create bench channel and server ---
    // A checked create from this pid-8 thread, under process 8's
    // ChannelCreate: it mints ChannelAccess(bench_ch) for process 8, which
    // covers both endpoints (bench main and the bench server).
    let created = ipc::current_thread_id()
        .ok_or(crate::syscall::IpcError::Eperm as i64)
        .and_then(ipc::channel_create);
    let bench_ch = match created {
        Ok((ch, _access)) => ch,
        Err(e) => {
            let _ = writeln!(w, "[bench] channel_create failed: {}", e);
            tripwire::set_console_busy(false);
            loop {
                // SAFETY: wfe is a hint instruction: it touches no memory and
                // no register state, and is always permitted at EL1, where
                // this kernel thread runs (the scheduler starts every kernel
                // thread at EL1). The worst case is a wakeup by an event,
                // after which the loop waits again.
                unsafe { core::arch::asm!("wfe") };
            }
        }
    };

    // Set peer for the channel.
    let _ = ipc::channel_set_peer(bench_ch, ProcessId(8));

    BENCH_CHANNEL.store(bench_ch.raw(), Ordering::Release);

    crate::kinfo!(
        Ipc,
        "Bench main: channel {} created, waiting for server",
        bench_ch
    );

    // Wait for server ready (yield to let server thread run).
    while !BENCH_SERVER_READY.load(Ordering::Acquire) {
        sched::thread_yield();
    }

    crate::kinfo!(Ipc, "Bench main: server ready, starting IPC benchmark");

    // --- Benchmark 1: IPC round-trip (same core) ---
    let ipc_result = bench_ipc_same_core(bench_ch);
    let ipc_avg_us = ipc_result.avg_us();
    let ipc_p99_us = ipc_result.p99_us();
    let _ = writeln!(
        w,
        "[bench] {}: avg={} us, p99={} us, min={} ns, max={} ns ({} iters)",
        ipc_result.name,
        ipc_avg_us,
        ipc_p99_us,
        ipc_result.min_ns,
        ipc_result.max_ns,
        ipc_result.iterations
    );
    ipc_result.reset_samples();

    // --- Benchmark 2: Context switch ---
    let ctx_result = bench_context_switch();
    let ctx_avg_us = ctx_result.avg_us();
    let ctx_p99_us = ctx_result.p99_us();
    let _ = writeln!(
        w,
        "[bench] {}: avg={} us, p99={} us, min={} ns, max={} ns ({} iters)",
        ctx_result.name,
        ctx_avg_us,
        ctx_p99_us,
        ctx_result.min_ns,
        ctx_result.max_ns,
        ctx_result.iterations
    );
    ctx_result.reset_samples();

    // --- Benchmark 3: Shared memory throughput ---
    let (write_mbs, read_mbs) = bench_shmem_throughput();
    let _ = writeln!(
        w,
        "[bench] Shared memory throughput: write={} MB/s, read={} MB/s",
        write_mbs, read_mbs
    );

    // --- Gate 1 verdict ---
    // A benchmark with no successful iteration fails: its printed avg of 0
    // is not a measurement.
    let ipc_pass = ipc_result.passes_below_us(10);
    let ctx_pass = ctx_result.passes_below_us(20);

    let _ = writeln!(
        w,
        "[bench] Gate 1: IPC < 10 us:           {}",
        if ipc_pass { "PASS" } else { "FAIL" }
    );
    let _ = writeln!(
        w,
        "[bench] Gate 1: Context switch < 20 us: {}",
        if ctx_pass { "PASS" } else { "FAIL" }
    );
    let _ = writeln!(w, "[bench] === Gate 1 Complete ===");

    // Ask CPU 0 for the full tripwire line, then free the console for it.
    tripwire::request_g1_line();
    tripwire::set_console_busy(false);

    // Signal server to exit.
    BENCH_SERVER_EXIT.store(true, Ordering::Release);

    loop {
        // SAFETY: wfe is a hint instruction, safe at EL1.
        unsafe { core::arch::asm!("wfe") };
    }
}

// ---------------------------------------------------------------------------
// Initialization
// ---------------------------------------------------------------------------

/// Create bench process, threads, and enqueue them.
pub fn init() {
    // Create Process 8: bench.
    process_install(ProcessId(8), None, b"bench", KernelResourceLimits::native())
        .expect("process 8 install");
    let _ = cap::grant_to_process(ProcessId(8), shared::Capability::ChannelCreate, true);
    let _ = cap::grant_to_process(ProcessId(8), shared::Capability::SharedMemoryCreate, true);
    let _ = cap::grant_to_process(ProcessId(8), shared::Capability::DebugPrint, false);

    // --- Bench server thread (same core as main for IPC direct switch) ---
    {
        let stack_phys = sched::alloc_kernel_stack();
        let stack_virt_top = sched::phys_to_virt(stack_phys) + sched::STACK_SIZE;

        let mut thread = Thread::new_kernel(
            ThreadId(0xB00),
            b"bench-server\0\0\0\0",
            bench_server_entry as *const () as usize,
            stack_phys,
        );
        thread.sched.class = SchedulerClass::Interactive;
        thread.sched.effective_class = SchedulerClass::Interactive;
        // Pinned to CPU 0: its last wake is a timeout, which check_timeouts
        // may deliver from any ticking CPU, and unblock queues it on the
        // waking CPU when affinity allows. Parked in its wfe loop there, an
        // Interactive thread would run ahead of every Normal thread on that
        // CPU for the rest of the boot.
        thread.sched.affinity = CpuSet::single(0);
        thread.context.sp = stack_virt_top as u64;
        thread.owner_pid = Some(ProcessId(8));

        let idx = sched::allocate_thread(thread).expect("thread table full for bench server");
        sched::enqueue_on_cpu(0, ThreadId(idx as u32), SchedulerClass::Interactive);
    }

    // --- Bench yield partner thread (for context switch benchmark) ---
    {
        let stack_phys = sched::alloc_kernel_stack();
        let stack_virt_top = sched::phys_to_virt(stack_phys) + sched::STACK_SIZE;

        let mut thread = Thread::new_kernel(
            ThreadId(0xB01),
            b"bench-yield\0\0\0\0\0",
            bench_yield_entry as *const () as usize,
            stack_phys,
        );
        thread.sched.class = SchedulerClass::Interactive;
        thread.sched.effective_class = SchedulerClass::Interactive;
        thread.sched.affinity = CpuSet::all();
        thread.context.sp = stack_virt_top as u64;
        thread.owner_pid = Some(ProcessId(8));

        let idx = sched::allocate_thread(thread).expect("thread table full for bench yield");
        sched::enqueue_on_cpu(0, ThreadId(idx as u32), SchedulerClass::Interactive);
    }

    // --- Bench main thread ---
    {
        let stack_phys = sched::alloc_kernel_stack();
        let stack_virt_top = sched::phys_to_virt(stack_phys) + sched::STACK_SIZE;

        let mut thread = Thread::new_kernel(
            ThreadId(0xB02),
            b"bench-main\0\0\0\0\0\0",
            bench_main_entry as *const () as usize,
            stack_phys,
        );
        thread.sched.class = SchedulerClass::Interactive;
        thread.sched.effective_class = SchedulerClass::Interactive;
        // Pinned to CPU 0, as the bench server and for the same reason: a
        // fired ipc_call timeout must not park it on another CPU.
        thread.sched.affinity = CpuSet::single(0);
        thread.context.sp = stack_virt_top as u64;
        thread.owner_pid = Some(ProcessId(8));

        let idx = sched::allocate_thread(thread).expect("thread table full for bench main");
        sched::enqueue_on_cpu(0, ThreadId(idx as u32), SchedulerClass::Interactive);
    }

    crate::kinfo!(Ipc, "Bench threads created");
}
