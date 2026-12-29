#![no_std]

#[cfg(feature = "std")]
extern crate std;

extern crate alloc;

pub mod arena;
pub mod barrier;
pub mod zst_cache;
#[macro_use]
pub mod collect;
mod collect_impl;
mod context;
pub mod dynamic_roots;
mod gc;
mod gc_weak;
pub mod lock;
pub mod metrics;
mod no_drop;
mod static_wrapper;
mod types;
mod unsize;

#[cfg(feature = "enum-map")]
mod enum_map;

#[cfg(feature = "hashbrown")]
mod hashbrown;

#[cfg(feature = "indexmap")]
mod indexmap;

#[cfg(feature = "slotmap")]
mod slotmap;

#[cfg(feature = "smallvec")]
mod smallvec;

#[doc(hidden)]
pub use gc_arena_derive::__unelide_lifetimes;

#[doc(hidden)]
pub use self::{arena::__DynRootable, no_drop::__MustNotImplDrop, unsize::__CoercePtrInternal};

pub use self::{
    arena::{Arena, Rootable},
    collect::Collect,
    context::{Finalization, Mutation},
    dynamic_roots::{DynamicRoot, DynamicRootSet},
    gc::Gc,
    gc_weak::GcWeak,
    lock::{GcLock, GcRefLock, Lock, RefLock},
    static_wrapper::Static,
};

#[cfg(all(feature = "sidetable", feature = "color-bitmap"))]
compile_error!("features `sidetable` and `color-bitmap` are two layouts of the same state: enable at most one");

#[cfg(feature = "sidetable")]
pub use self::context::{SideTableStats, last_sidetable_stats};

#[cfg(feature = "color-bitmap")]
pub use self::context::{ColorBitmapStats, last_color_bitmap_stats};

#[cfg(feature = "cycle-stats")]
pub use self::metrics::{CycleStats, last_cycle_stats};

#[cfg(feature = "weak-diag")]
pub use self::context::{WeakDiagFrame, take_weak_diag_frame};
