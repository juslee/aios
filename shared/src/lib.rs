#![no_std]

extern crate alloc;

pub mod boot;
pub mod cache;
pub mod cap;
pub mod collections;
pub mod compositor;
pub mod font;
pub mod gic;
pub mod gpu;
pub mod input;
pub mod ipc;
pub mod kaslr;
pub mod kits;
pub mod lock;
pub mod memory;
pub mod observability;
pub mod sched;
pub mod storage;
pub mod syscall;
pub mod tripwire;

/// Physical address type alias.
pub type PhysAddr = u64;

/// Virtual address type alias.
pub type VirtAddr = u64;

/// Magic number for BootInfo validation: "AIOSBOOT" as u64.
pub const BOOTINFO_MAGIC: u64 = 0x41494F53_424F4F54;

// Re-export commonly used types at crate root for ergonomic imports.
pub use boot::{BootInfo, EarlyBootPhase, MemoryDescriptor, MemoryType, PixelFormat};
pub use cache::CacheType;
pub use cap::{
    Capability, CapabilityHandle, CapabilityTable, CapabilityToken, CapabilityTokenId,
    MAX_CAPS_PER_PROCESS,
};
pub use collections::{FixedQueue, RingBuffer};
pub use ipc::{
    deadline_after, next_generation, validate_user_va, ChannelId, EndpointState, NotificationId,
    RawMessage, RawSelectEntry, SelectEntry, SelectKind, ServiceName, ServiceState, SharedMemoryId,
    DEFAULT_TIMEOUT_TICKS, ID_GEN_FIRST, ID_GEN_MAX, ID_GEN_RETIRED, ID_SLOT_BITS, ID_SLOT_MASK,
    MAX_CHANNELS, MAX_INHERITANCE_DEPTH, MAX_MESSAGE_SIZE, MAX_NOTIFICATIONS, MAX_SELECT_ENTRIES,
    MAX_SERVICES, MAX_SERVICE_NAME_LEN, MAX_SHARED_MAPPINGS, MAX_SHARED_REGIONS,
    MAX_WAITERS_PER_NOTIFICATION, RING_CAPACITY, USER_VA_LIMIT, USER_VA_MIN,
};
pub use kaslr::{compute_slide_from_entropy, KaslrConfig};
pub use memory::{
    buddy_of, order_for_pages, ticks_to_ns, BenchStats, MemoryPressure, Pool, PoolConfig,
};
pub use observability::{timestamp_to_secs_micros, LogEntry, LogLevel, Subsystem};
pub use sched::{
    block_action, default_slice, process_wait_action, wake_action, BlockAction, CpuSet,
    KernelResourceLimits, ProcessId, ProcessState, ProcessWaitAction, SchedulerClass, ThreadId,
    ThreadState, WaitState, WakeAction, IDLE_SLICE_NS, INTERACTIVE_SLICE_NS, MAX_PROCESSES,
    NORMAL_SLICE_NS, RT_SLICE_NS,
};
pub use storage::{
    BlockId, BlockLocation, ContentHash, ContentType, SecurityZone, SpaceId, StorageError,
    StorageTier, Timestamp, BLOCK_SIZE, SECTOR_SIZE, SUPERBLOCK_MAGIC,
};
pub use syscall::{IpcError, Syscall, SYSCALL_COUNT};

// Kit trait re-exports for ergonomic imports.
pub use kits::capability as capability_kit;
pub use kits::compute as compute_kit;
pub use kits::ipc as ipc_kit;
pub use kits::memory as memory_kit;
pub use kits::storage as storage_kit;
