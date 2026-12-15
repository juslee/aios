//! IRQ-shared spinlocks. Acquiring any IRQ lock masks local IRQs before
//! reading CPU-local state. The last guard released restores the incoming
//! DAIF value even when guards drop out of acquisition order.
//!
//! Each CPU tracks its held ranks. Acquisitions proceed in increasing rank
//! order, with array members ordered by CPU index. The check also runs in
//! release builds. Owner stamps and contention diagnostics remain available
//! to boot-soak tripwires. The path must remain free of SIMD instructions
//! until IRQ entry saves FP/SIMD state.

#![deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]

use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::panic::Location;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

use shared::lock::{
    classify, Contention, CpuView, LockClass, OwnerStamp, PreRelease, StampedGuard, StampedLock,
    SCALAR_INDEX, TID_NONE,
};
use shared::tripwire::{
    put_dec, write_reentry_msg, BufSink, Ctx, HolderSite, Key, ReentryReport, Sink,
    MAX_REENTRY_MSG_LEN,
};

use crate::arch::aarch64::daif::{mask_irqs, restore_daif};
use crate::arch::aarch64::mmu::{KERNEL_BASE, VIRT_PHYS_OFFSET};
use crate::arch::aarch64::timer;
use crate::observability::tripwire::{
    bump, bump_masked, cpu_here, cpu_tpidr, current_tid, irq_ctx, read_daif, switch_gen,
    switch_gen_masked, UartSink, DAIF_I,
};
use crate::smp::{self, MAX_CORES};

/// A `lock()` that has waited this many seconds counts `lkstk` and prints a
/// `kind=stuck` line, once.
const STUCK_SECS: u64 = 2;

/// The spin loop reads the counter once every `STUCK_CHECK_MASK + 1`
/// iterations.
const STUCK_CHECK_MASK: u32 = 1023;

/// `holder_running` value: the holder's thread id is unknown.
const RUNNING_UNKNOWN: u8 = 0xFF;
/// `holder_running` value: the holder is not current on another CPU.
const RUNNING_NONE: u8 = 0xFE;

/// `lock()` bookkeeping flags: what this call has already counted.
const NOTED_PREEMPTED: u8 = 1 << 0;
const NOTED_SWITCHED: u8 = 1 << 1;
const NOTED_STUCK: u8 = 1 << 2;

// ---------------------------------------------------------------------------
// The lock
// ---------------------------------------------------------------------------

/// A lock's identity in counters and messages: its static and its index in
/// a per-CPU array ([`SCALAR_INDEX`] for a scalar static).
#[derive(Clone, Copy)]
struct LockId {
    class: LockClass,
    index: u8,
}

impl LockId {
    #[allow(clippy::arithmetic_side_effects)]
    fn rank_bit(self) -> u32 {
        let rank = match self.class {
            LockClass::NotifyDeadlines => 0,
            LockClass::NotificationTable => 1,
            // Rank 2 is unused: SELECT_WAITERS is no longer an IRQ-class lock.
            LockClass::RunQueues => 3 + u32::from(self.index),
            LockClass::ThreadTable => 3 + MAX_CORES as u32,
            LockClass::CurrentThread => 4 + MAX_CORES as u32 + u32::from(self.index),
            LockClass::TimeoutQueue => 4 + 2 * MAX_CORES as u32,
            LockClass::WakeupErrors => 5 + 2 * MAX_CORES as u32,
            LockClass::BootLog => 6 + 2 * MAX_CORES as u32,
        };
        1_u32 << rank
    }
}

const _: () = assert!(6 + 2 * MAX_CORES < u32::BITS as usize);

// Only CPU n accesses entry n, with local IRQs masked. Atomic storage
// avoids creating mutable references to shared statics.
static HELD_RANKS: [AtomicU32; MAX_CORES] = [const { AtomicU32::new(0) }; MAX_CORES];
static OUTER_DAIF: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

struct LockAttempt {
    saved: Option<u64>,
    cpu: usize,
    rank_bit: u32,
    held: u32,
}

impl LockAttempt {
    #[track_caller]
    fn new(id: LockId) -> Self {
        let saved = mask_irqs();
        let cpu = usize::from(cpu_tpidr());
        let rank_bit = id.rank_bit();
        let held = HELD_RANKS
            .get(cpu)
            .expect("CPU index")
            .load(Ordering::Relaxed);
        // Existing owner-stamp diagnostics report same-rank re-entry.
        if held & rank_bit == 0 && held > rank_bit {
            panic!(
                "IRQ lock rank inversion: {}[{}], held={held:#x}",
                id.class.name(),
                id.index
            );
        }
        Self {
            saved: Some(saved),
            cpu,
            rank_bit,
            held,
        }
    }

    fn acquire(mut self) -> HeldRank {
        let saved = self.saved.take().expect("saved DAIF");
        if self.held == 0 {
            OUTER_DAIF
                .get(self.cpu)
                .expect("CPU index")
                .store(saved, Ordering::Relaxed);
        }
        assert_eq!(self.held & self.rank_bit, 0);
        HELD_RANKS
            .get(self.cpu)
            .expect("CPU index")
            .store(self.held | self.rank_bit, Ordering::Relaxed);
        HeldRank {
            cpu: self.cpu,
            bit: self.rank_bit,
            _cpu_local: PhantomData,
        }
    }
}

impl Drop for LockAttempt {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            restore_daif(saved);
        }
    }
}

struct HeldRank {
    cpu: usize,
    bit: u32,
    _cpu_local: PhantomData<*mut ()>,
}

impl Drop for HeldRank {
    fn drop(&mut self) {
        let ranks = HELD_RANKS.get(self.cpu).expect("CPU index");
        let held = ranks.load(Ordering::Relaxed);
        assert_ne!(held & self.bit, 0);
        let remaining = held & !self.bit;
        ranks.store(remaining, Ordering::Relaxed);
        if remaining == 0 {
            let saved = OUTER_DAIF
                .get(self.cpu)
                .expect("CPU index")
                .load(Ordering::Relaxed);
            restore_daif(saved);
        }
    }
}

/// The holder's diagnostic fields, the [`PreRelease`] hook of the inner lock.
pub struct HolderFields {
    /// `Location::caller()` of the holder's `lock()`, as a kernel virtual
    /// address; null while no holder has stored it.
    site: AtomicPtr<Location<'static>>,
    /// The holder stream's thread slot (`CURRENT_TID`), or [`TID_NONE`].
    tid: AtomicU32,
}

impl HolderFields {
    const fn new() -> Self {
        Self {
            site: AtomicPtr::new(ptr::null_mut()),
            tid: AtomicU32::new(TID_NONE),
        }
    }
}

impl PreRelease for HolderFields {
    /// Clear the fields while the lock is still held, so that no reader sees
    /// them beside the next holder's stamp.
    #[inline(always)]
    fn pre_release(&self) {
        self.site.store(ptr::null_mut(), Ordering::Relaxed);
        self.tid.store(TID_NONE, Ordering::Relaxed);
    }
}

/// Exclusive access to an IRQ lock's data. Field drop order releases the
/// lock before the held rank can restore IRQs. The guard is CPU-local.
pub struct IrqSpinLockGuard<'a, T> {
    inner: StampedGuard<'a, T, HolderFields>,
    _rank: HeldRank,
}

impl<T> Deref for IrqSpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> DerefMut for IrqSpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

/// A ranked spinlock shared between thread and IRQ context.
pub struct IrqSpinLock<T> {
    inner: StampedLock<T, HolderFields>,
    id: LockId,
}

impl<T> IrqSpinLock<T> {
    /// A free lock of static `class`, with index [`SCALAR_INDEX`].
    pub const fn new(class: LockClass, data: T) -> Self {
        Self {
            inner: StampedLock::with_hook(data, HolderFields::new()),
            id: LockId {
                class,
                index: SCALAR_INDEX,
            },
        }
    }

    /// Set the per-CPU array index the lock reports. For the static
    /// initialisers of `[IrqSpinLock<T>; MAX_CORES]` arrays.
    pub const fn set_index(&mut self, index: u8) {
        self.id.index = index;
    }

    /// The lock word: 0 when free, otherwise the holder's owner stamp.
    /// `Relaxed`; it orders nothing.
    #[inline]
    pub fn owner_word(&self) -> u64 {
        self.inner.owner_word()
    }

    /// Acquire the lock, spinning while another CPU holds it.
    #[inline(always)]
    #[track_caller]
    pub fn lock(&self) -> IrqSpinLockGuard<'_, T> {
        let attempt = LockAttempt::new(self.id);
        let (stamp, tid) = whoami();
        let inner = match self.inner.try_lock_weak(stamp) {
            Some(guard) => guard,
            None => self.lock_contended(stamp, tid),
        };
        self.hold(tid, Location::caller());
        IrqSpinLockGuard {
            inner,
            _rank: attempt.acquire(),
        }
    }

    /// Attempt acquisition without waiting or recording contention.
    #[inline(always)]
    #[track_caller]
    pub fn try_lock_quiet(&self) -> Option<IrqSpinLockGuard<'_, T>> {
        let attempt = LockAttempt::new(self.id);
        let (stamp, tid) = whoami();
        let inner = self.inner.try_lock(stamp)?;
        self.hold(tid, Location::caller());
        Some(IrqSpinLockGuard {
            inner,
            _rank: attempt.acquire(),
        })
    }

    /// Attempt acquisition without waiting and record diagnostic contention.
    #[inline(always)]
    #[track_caller]
    pub fn try_lock(&self) -> Option<IrqSpinLockGuard<'_, T>> {
        let attempt = LockAttempt::new(self.id);
        let (stamp, tid) = whoami();
        match self.inner.try_lock(stamp) {
            Some(inner) => {
                self.hold(tid, Location::caller());
                Some(IrqSpinLockGuard {
                    inner,
                    _rank: attempt.acquire(),
                })
            }
            None => {
                note_try_failed(self.id.class, stamp, self.inner.owner_word());
                None
            }
        }
    }

    #[inline(always)]
    fn hold(&self, tid: u32, site: &'static Location<'static>) {
        let fields = self.inner.hook();
        fields.tid.store(tid, Ordering::Release);
        fields.site.store(kva_of(site), Ordering::Release);
    }

    /// The holder fields of the holder whose word is `expect`, or
    /// `(TID_NONE, null)` if the lock changed hands or was free.
    #[inline(always)]
    fn holder_snapshot(&self, expect: u64) -> (u32, *const Location<'static>) {
        let snap = self.inner.consistent_snapshot(|stamp, fields| {
            (
                stamp.word(),
                fields.tid.load(Ordering::Relaxed),
                fields.site.load(Ordering::Relaxed),
            )
        });
        match snap {
            Some((word, tid, site)) if word == expect => (tid, site.cast_const()),
            _ => (TID_NONE, ptr::null()),
        }
    }

    /// The contended path of [`Self::lock`]: classify, count once per call,
    /// spin until the word is 0, and retry.
    ///
    /// `stamp` is the stamp the failed CAS used. Each round classifies the
    /// word loaded after that CAS failed, so the stamp was taken before the
    /// load, as `classify` requires; the word is 0 if the holder has released
    /// since or the weak CAS failed spuriously. IRQs stay masked throughout.
    #[inline(never)]
    #[track_caller]
    fn lock_contended(&self, stamp: OwnerStamp, tid: u32) -> StampedGuard<'_, T, HolderFields> {
        let start = timer::read_counter();
        let mut noted: u8 = 0;
        loop {
            let observed = self.inner.owner_word();
            if observed != 0 {
                match classify(observed, stamp, &KernelView) {
                    Contention::Reentry => {
                        let (holder_tid, site) = self.holder_snapshot(observed);
                        reentry_panic(self.id, stamp, observed, holder_tid, site);
                    }
                    Contention::PreemptedHolder if noted & NOTED_PREEMPTED == 0 => {
                        noted |= NOTED_PREEMPTED;
                        let (holder_tid, site) = self.holder_snapshot(observed);
                        note_preempted_holder(self.id, stamp, tid, observed, holder_tid, site);
                    }
                    Contention::OtherCpuSwitched if noted & NOTED_SWITCHED == 0 => {
                        noted |= NOTED_SWITCHED;
                        let (holder_tid, site) = self.holder_snapshot(observed);
                        note_other_cpu_switched(self.id, tid, observed, holder_tid, site);
                    }
                    Contention::Free
                    | Contention::OtherCpu
                    | Contention::PreemptedHolder
                    | Contention::OtherCpuSwitched => {}
                }
                let mut spins: u32 = 0;
                while self.inner.owner_word() != 0 {
                    core::hint::spin_loop();
                    spins = spins.wrapping_add(1);
                    if spins & STUCK_CHECK_MASK == 0
                        && noted & NOTED_STUCK == 0
                        && waited_too_long(start)
                    {
                        noted |= NOTED_STUCK;
                        let word = self.inner.owner_word();
                        let (holder_tid, site) = self.holder_snapshot(word);
                        note_stuck(self.id, tid, word, holder_tid, site);
                    }
                }
            }
            if let Some(guard) = self.inner.try_lock_weak(stamp) {
                return guard;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Stamps
// ---------------------------------------------------------------------------

/// The running kernel as `shared::lock` sees it.
///
/// `cpu()` is `tripwire::cpu_tpidr`, the MPIDR Aff0 copy boot.S keeps in
/// TPIDR_EL1 (rule (a)). Its `asm!` has none of `pure`, `nomem` or
/// `readonly`: a fresh read and a compiler barrier on every call. Under QEMU
/// TCG it is one inline load, where an MPIDR read is two helper calls, and a
/// stamp reads the CPU id twice per round. `switch_gen()` is a fresh
/// `Relaxed` load of `SWITCH_GEN[cpu]`. Both are what `CpuView` requires.
struct KernelView;

impl CpuView for KernelView {
    #[inline(always)]
    fn cpu(&self) -> u8 {
        cpu_tpidr()
    }

    #[inline(always)]
    fn switch_gen(&self, cpu: u8) -> u64 {
        switch_gen(cpu)
    }
}

/// The calling stream's owner stamp and thread slot.
///
/// Capture the current stream's identity after masking local IRQs.
#[inline(always)]
fn whoami() -> (OwnerStamp, u32) {
    let cpu = cpu_tpidr();
    (
        OwnerStamp::new(cpu, switch_gen_masked(cpu), false),
        current_tid(cpu),
    )
}

/// A holder's call site as a kernel virtual address.
///
/// `Location` statics live in the kernel image. Code at a physical-alias PC
/// (the IRQ path on CPUs 1-3) computes their physical address, which lies
/// below [`KERNEL_BASE`]; adding `VIRT_PHYS_OFFSET` gives the same object's
/// kernel virtual address.
#[inline(always)]
fn kva_of(site: &'static Location<'static>) -> *mut Location<'static> {
    let site: *const Location<'static> = site;
    site.cast_mut().map_addr(|addr| {
        if addr < KERNEL_BASE {
            addr.wrapping_add(VIRT_PHYS_OFFSET as usize)
        } else {
            addr
        }
    })
}

// ---------------------------------------------------------------------------
// Contention bookkeeping
// ---------------------------------------------------------------------------

/// A `try_lock()` found the lock held: count a re-entry (`lktry`) or a
/// holder switched out on this CPU (`lktph`). `observed` is the word loaded
/// after the failed CAS; 0 (released since) counts nothing.
#[inline(never)]
fn note_try_failed(class: LockClass, me: OwnerStamp, observed: u64) {
    let key = match classify(observed, me, &KernelView) {
        Contention::Reentry => Key::Lktry,
        Contention::PreemptedHolder => Key::Lktph,
        Contention::Free | Contention::OtherCpu | Contention::OtherCpuSwitched => return,
    };
    bump(key, class.index());
}

/// Whether the holder's thread is the waiter's own: then waiting cannot end
/// while the waiter spins, whatever the stamps say.
#[inline(always)]
fn is_self(holder_tid: u32, my_tid: u32) -> bool {
    holder_tid != TID_NONE && holder_tid == my_tid
}

/// The first online CPU other than `exclude` whose current thread is
/// `holder_tid`, [`RUNNING_NONE`] if there is none, or [`RUNNING_UNKNOWN`]
/// if the holder's thread is unknown.
#[inline(never)]
fn holder_running(holder_tid: u32, exclude: u8) -> u8 {
    if holder_tid == TID_NONE {
        return RUNNING_UNKNOWN;
    }
    let online = smp::online_cpus().min(MAX_CORES);
    let mut cpu: u8 = 0;
    while usize::from(cpu) < online {
        if cpu != exclude && current_tid(cpu) == holder_tid {
            return cpu;
        }
        cpu = cpu.wrapping_add(1);
    }
    RUNNING_NONE
}

/// `lock()` met a holder switched out on this CPU (once per call).
///
/// Counts `lkph` (IRQs masked) or `lkpho` (IRQs on). Then: the holder is the
/// waiter's own thread (`lkself`, and a `kind=self` line); or it is current
/// on another CPU (`lkphrun`, no line); or, with IRQs masked, a `kind=ph`
/// line. A `ph` line says only that the holder is not running now; it is
/// not by itself evidence of a wedge.
#[inline(never)]
fn note_preempted_holder(
    id: LockId,
    me: OwnerStamp,
    my_tid: u32,
    observed: u64,
    holder_tid: u32,
    site: *const Location<'static>,
) {
    let class = id.class.index();
    bump(if me.irqs_on() { Key::Lkpho } else { Key::Lkph }, class);
    let running = holder_running(holder_tid, me.cpu());
    if is_self(holder_tid, my_tid) {
        bump(Key::Lkself, class);
        print_event(
            EventKind::SelfHeld,
            id,
            observed,
            holder_tid,
            my_tid,
            running,
            site,
        );
    } else if usize::from(running) < MAX_CORES {
        bump(Key::Lkphrun, class);
    } else if !me.irqs_on() {
        print_event(
            EventKind::Preempted,
            id,
            observed,
            holder_tid,
            my_tid,
            running,
            site,
        );
    }
}

/// `lock()` met another CPU's holder that its CPU has switched out since
/// (once per call): counts `lkoxp`, and `lkself` with a `kind=self` line if
/// the holder is the waiter's own thread (a holder moved to this CPU).
#[inline(never)]
fn note_other_cpu_switched(
    id: LockId,
    my_tid: u32,
    observed: u64,
    holder_tid: u32,
    site: *const Location<'static>,
) {
    let class = id.class.index();
    bump(Key::Lkoxp, class);
    if is_self(holder_tid, my_tid) {
        bump(Key::Lkself, class);
        let running = holder_running(holder_tid, cpu_here());
        print_event(
            EventKind::SelfHeld,
            id,
            observed,
            holder_tid,
            my_tid,
            running,
            site,
        );
    }
}

/// `lock()` has waited more than [`STUCK_SECS`] (once per call): counts
/// `lkstk` and prints a `kind=stuck` line.
#[cold]
#[inline(never)]
fn note_stuck(
    id: LockId,
    my_tid: u32,
    owner: u64,
    holder_tid: u32,
    site: *const Location<'static>,
) {
    bump(Key::Lkstk, id.class.index());
    let running = holder_running(holder_tid, cpu_here());
    print_event(
        EventKind::Stuck,
        id,
        owner,
        holder_tid,
        my_tid,
        running,
        site,
    );
}

/// Whether more than [`STUCK_SECS`] have passed on the counter since `start`.
#[inline(never)]
fn waited_too_long(start: u64) -> bool {
    let limit = timer::read_cntfrq().saturating_mul(STUCK_SECS);
    timer::read_counter().wrapping_sub(start) > limit
}

// ---------------------------------------------------------------------------
// Event lines and the re-entry panic
// ---------------------------------------------------------------------------

/// The `kind=` of a `[tripwire-ev]` line.
#[derive(Clone, Copy)]
enum EventKind {
    /// A holder switched out on this CPU and not current elsewhere, met with
    /// IRQs masked.
    Preempted,
    /// A wait of more than [`STUCK_SECS`].
    Stuck,
    /// The holder is the waiter's own thread.
    SelfHeld,
}

impl EventKind {
    const fn name(self) -> &'static str {
        match self {
            EventKind::Preempted => "ph",
            EventKind::Stuck => "stuck",
            EventKind::SelfHeld => "self",
        }
    }
}

/// The call site behind a holder-field value, `None` for null.
#[inline(always)]
fn site_ref(site: *const Location<'static>) -> Option<&'static Location<'static>> {
    // SAFETY: HolderFields::site is written only by IrqSpinLock::hold, with
    // `kva_of(Location::caller())` right after the CAS, and by pre_release,
    // with null. A non-null value is therefore the kernel virtual address of
    // a `'static Location` in the kernel image's .rodata, which TTBR1 maps
    // read-only on every CPU for the kernel's lifetime (kmap). A value from
    // anywhere else would make this read fault or print garbage.
    unsafe { site.as_ref() }
}

/// Emit `tid`, or `?` for [`TID_NONE`].
#[inline(always)]
fn put_tid(out: &mut UartSink, tid: u32) {
    if tid == TID_NONE {
        out.put(b'?');
    } else {
        put_dec(out, u64::from(tid));
    }
}

/// Print one `[tripwire-ev]` line straight to the UART, with IRQs masked so
/// that this CPU's own tick cannot split it:
///
/// ```text
/// [tripwire-ev] kind=ph cpu=0 lock=THREAD_TABLE idx=- ctx=irq owner_cpu=0 owner_gen=4711 holder_tid=12 cur_tid=3 holder_running=none holder=kernel/src/cap/mod.rs:39
/// ```
///
/// `idx` is `-` for a scalar static, `owner_*` come from `owner` (the word
/// the waiter saw), `cur_tid` is the waiter's thread, and `holder_running` is
/// a CPU, `none` or `?`. Unknown values print `?`. `putc` only.
#[cold]
#[inline(never)]
fn print_event(
    kind: EventKind,
    id: LockId,
    owner: u64,
    holder_tid: u32,
    cur_tid: u32,
    running: u8,
    site: *const Location<'static>,
) {
    let daif = read_daif();
    // SAFETY: DAIFSet #0x2 sets PSTATE.I at EL1, which only defers IRQs. The
    // asm is a compiler barrier, so the line below is written inside the
    // masked window. The mask is restored below; leaving it set would stall
    // this CPU's timer until the next unmask.
    unsafe { core::arch::asm!("msr DAIFSet, #0x2", options(nostack, preserves_flags)) };
    let cpu = cpu_here();
    let ctx = Ctx::from_raw(irq_ctx(usize::from(cpu)), daif & DAIF_I != 0);
    let owner = OwnerStamp::from_word(owner);
    let out = &mut UartSink;
    out.put_str("[tripwire-ev] kind=");
    out.put_str(kind.name());
    out.put_str(" cpu=");
    put_dec(out, u64::from(cpu));
    out.put_str(" lock=");
    out.put_str(id.class.name());
    out.put_str(" idx=");
    if id.index == SCALAR_INDEX {
        out.put(b'-');
    } else {
        put_dec(out, u64::from(id.index));
    }
    out.put_str(" ctx=");
    out.put_str(ctx.name());
    out.put_str(" owner_cpu=");
    match owner {
        Some(stamp) => put_dec(out, u64::from(stamp.cpu())),
        None => out.put(b'?'),
    }
    out.put_str(" owner_gen=");
    match owner {
        Some(stamp) => put_dec(out, stamp.gen()),
        None => out.put(b'?'),
    }
    out.put_str(" holder_tid=");
    put_tid(out, holder_tid);
    out.put_str(" cur_tid=");
    put_tid(out, cur_tid);
    out.put_str(" holder_running=");
    match running {
        RUNNING_UNKNOWN => out.put(b'?'),
        RUNNING_NONE => out.put_str("none"),
        cpu => put_dec(out, u64::from(cpu)),
    }
    out.put_str(" holder=");
    match site_ref(site) {
        Some(loc) => {
            out.put_str(loc.file());
            out.put(b':');
            put_dec(out, u64::from(loc.line()));
        }
        None => out.put(b'?'),
    }
    out.put(b'\n');
    if daif & DAIF_I == 0 {
        // SAFETY: IRQs were on when this function was entered, so clearing
        // PSTATE.I restores the caller's state. The asm is a compiler
        // barrier, so the line above stays before it. Clearing the mask of a
        // caller that had IRQs masked would break its critical section,
        // which the DAIF.I test above rules out.
        unsafe { core::arch::asm!("msr DAIFClr, #0x2", options(nostack, preserves_flags)) };
    }
}

/// Panic on a re-entry: the word holds the waiter's own stream's stamp, so
/// the wait could never end.
///
/// The message is the one line of `write_reentry_msg`, for example
/// `lock re-entry: THREAD_TABLE on CPU 0 ctx=irq-exit holder=kernel/src/cap/mod.rs:39 holder_irqs=on tid=12 gen=4711`.
/// The panic is located at the caller of `lock()`. Exempt from the IRQ-path
/// rules: it builds the message in a stack buffer and never returns.
#[cold]
#[inline(never)]
#[track_caller]
fn reentry_panic(
    id: LockId,
    me: OwnerStamp,
    observed: u64,
    holder_tid: u32,
    site: *const Location<'static>,
) -> ! {
    let cpu = me.cpu();
    let report = ReentryReport {
        class: id.class,
        index: id.index,
        cpu,
        ctx: Ctx::from_raw(irq_ctx(usize::from(cpu)), !me.irqs_on()),
        holder: site_ref(site).map(|loc| HolderSite {
            file: loc.file(),
            line: loc.line(),
        }),
        // A re-entry verdict implies a held word; `me` is its stamp apart
        // from the IRQS_ON bit.
        owner: OwnerStamp::from_word(observed).unwrap_or(me),
        tid: holder_tid,
    };
    let mut msg = BufSink::<MAX_REENTRY_MSG_LEN>::new();
    write_reentry_msg(&mut msg, &report);
    panic!("{}", msg.as_str());
}

// ---------------------------------------------------------------------------
// Run-time check of rule (b)
// ---------------------------------------------------------------------------

/// Visit the words of the 22 IRQ-class locks: THREAD_TABLE, the 8
/// CURRENT_THREAD and 8 RUN_QUEUES entries, WAKEUP_ERRORS, TIMEOUT_QUEUE,
/// NOTIFY_DEADLINES, NOTIFICATION_TABLE and BOOT_LOG.
///
/// The statics are only dereferenced, never compared or published, so this
/// is correct at physical-alias PCs too.
#[inline(always)]
fn for_each_lock_word(mut f: impl FnMut(u64)) {
    f(crate::task::THREAD_TABLE.owner_word());
    for lock in crate::task::CURRENT_THREAD.iter() {
        f(lock.owner_word());
    }
    crate::sched::irq_lock_words(&mut f);
    crate::ipc::irq_lock_words(&mut f);
    crate::observability::irq_lock_words(&mut f);
}

/// Whether the stream now running on `cpu` holds an IRQ-class lock: a word
/// stamped with `cpu` and `SWITCH_GEN[cpu]`.
///
/// Meaningful for the caller's own CPU with IRQs masked, where no dispatch
/// can move the generation during the walk. A generation never recurs, so a
/// stale stamp never matches.
#[inline(never)]
pub fn held_by_stream(cpu: u8) -> bool {
    let gen = switch_gen(cpu);
    let mut held = false;
    for_each_lock_word(|word| {
        if is_stream_stamp(word, cpu, gen) {
            held = true;
        }
    });
    held
}

/// Whether lock word `word` is stamped by the stream now running on `cpu`
/// (generation `gen`, that CPU's `SWITCH_GEN`).
#[inline(always)]
fn is_stream_stamp(word: u64, cpu: u8, gen: u64) -> bool {
    OwnerStamp::from_word(word).is_some_and(|stamp| stamp.cpu() == cpu && stamp.gen_matches(gen))
}

/// Whether `word`, a lock word a failed `try_lock_quiet` just met, is stamped
/// by the stream now running on this CPU: the heartbeat scans count such a
/// skip apart (`skipaself`). Diagnostic only: the word may have changed
/// since the failure. IRQs masked, so the generation cannot move.
#[inline(never)]
pub fn held_by_own_stream(word: u64) -> bool {
    let cpu = cpu_here();
    is_stream_stamp(word, cpu, switch_gen(cpu))
}

/// Called right before each of the 5 `restore_context` calls, with IRQs
/// masked: counts `rsthold` if the dispatching stream still holds a lock it
/// took after its dispatch bumped this CPU's generation, which breaks rule
/// (b). The resumed thread would inherit that stamp as its own. Expected 0.
/// A counter, not an assertion, so it adds no panic.
#[inline(never)]
pub fn note_restore() {
    if held_by_stream(cpu_here()) {
        bump_masked(Key::Rsthold, 0);
    }
}
