//! Kernel synchronisation primitives.
//!
//! - [`irq_spin_lock`]: [`IrqSpinLock`], the ranked spinlock for the
//!   statics shared by timer IRQ and thread context.
//! - `selftest` (feature `tripwire-selftest` only): deliberately attempts a
//!   re-entry to test the PANIC-LOCK diagnostic end to end.

pub mod irq_spin_lock;
#[cfg(feature = "tripwire-selftest")]
pub mod selftest;

pub use irq_spin_lock::{held_by_own_stream, held_by_stream, note_restore, IrqSpinLock};
