//! Compile-time safe per-CPU data access.
//!
//! Per-CPU data must only be accessed while pinned to the current CPU;
//! migration mid-access would corrupt it. `CpuLocal<T>` therefore offers no
//! direct access — `get()` hands back a `CpuPinned<T>` holding a
//! `PreemptGuard` for its lifetime.
//!
//! # Example
//!
//! ```ignore
//! cpu_local! {
//!     static MY_COUNTER: AtomicU64 = AtomicU64::new(0);
//! }
//!
//! fn increment() {
//!     let pinned = MY_COUNTER.get();
//!     pinned.fetch_add(1, Ordering::Relaxed);
//! }
//! ```

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::Deref;

use crate::cpu::preempt::PreemptGuard;
use crate::cpu::x86_64::pcr::{MAX_CPUS, current_cpu_id};

#[repr(C, align(64))]
pub struct CacheAligned<T>(pub T);

impl<T: Copy> Copy for CacheAligned<T> {}
impl<T: Clone> Clone for CacheAligned<T> {
    fn clone(&self) -> Self {
        CacheAligned(self.0.clone())
    }
}

pub struct CpuLocal<T> {
    data: UnsafeCell<[CacheAligned<T>; MAX_CPUS]>,
}

// SAFETY: each CPU accesses only its own slot, and the CpuPinned guard keeps
// it from migrating while it does.
unsafe impl<T: Send> Sync for CpuLocal<T> {}

impl<T> CpuLocal<T> {
    pub const fn new_with(init: [CacheAligned<T>; MAX_CPUS]) -> Self {
        Self {
            data: UnsafeCell::new(init),
        }
    }

    #[inline]
    pub fn get(&self) -> CpuPinned<'_, T> {
        let guard = PreemptGuard::new();
        let cpu_id = current_cpu_id();
        // SAFETY: the PreemptGuard prevents migration, and cpu_id < MAX_CPUS.
        let ptr = unsafe { (*self.data.get()).get_unchecked(cpu_id) };
        CpuPinned {
            data: &ptr.0,
            _guard: guard,
            _marker: PhantomData,
        }
    }

    #[inline]
    pub fn get_mut(&self) -> CpuPinnedMut<'_, T> {
        let guard = PreemptGuard::new();
        let cpu_id = current_cpu_id();
        // SAFETY: the PreemptGuard prevents migration, cpu_id < MAX_CPUS, and
        // each CPU reaches only its own slot while pinned.
        let ptr = unsafe { (*self.data.get()).get_unchecked_mut(cpu_id) };
        CpuPinnedMut {
            data: &mut ptr.0,
            _guard: guard,
            _marker: PhantomData,
        }
    }

    /// Mutable slot access for a caller that already holds a `PreemptGuard`.
    /// `cpu` must equal the current CPU — debug-asserted at entry.
    ///
    /// Cheaper than `get_mut()` for a hot path that pins once and then
    /// dispatches through the same cache repeatedly: no per-call guard.
    #[inline]
    #[expect(
        clippy::mut_from_ref,
        reason = "a per-CPU slot reached by its own CPU under a held PreemptGuard has no other accessor"
    )]
    pub fn get_pinned_mut(&self, cpu: usize) -> &mut T {
        debug_assert!(
            PreemptGuard::is_active(),
            "CpuLocal::get_pinned_mut requires a held PreemptGuard"
        );
        debug_assert!(cpu < MAX_CPUS);
        debug_assert_eq!(
            cpu,
            current_cpu_id(),
            "CpuLocal::get_pinned_mut: cpu argument must match current CPU"
        );
        // SAFETY: the PreemptGuard pins this thread to `cpu`, so no other
        // thread can hold a borrow of the same slot.
        unsafe { &mut (*self.data.get()).get_unchecked_mut(cpu).0 }
    }

    /// Read-only slot access for any CPU, for cross-CPU diagnostic snapshots.
    /// `T` is responsible for its own atomicity.
    #[inline]
    pub fn snapshot_for_cpu(&self, cpu: usize) -> Option<&T> {
        if cpu >= MAX_CPUS {
            return None;
        }
        // SAFETY: read-only borrow, so no mutation is possible through it; the
        // caller tolerates benign races on non-atomic fields.
        Some(unsafe { &(*self.data.get()).get_unchecked(cpu).0 })
    }
}

pub struct CpuPinned<'a, T> {
    data: &'a T,
    _guard: PreemptGuard,
    _marker: PhantomData<*mut ()>,
}

impl<T> Deref for CpuPinned<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.data
    }
}

impl<T> CpuPinned<'_, T> {
    #[inline]
    pub fn cpu_id(&self) -> usize {
        current_cpu_id()
    }
}

pub struct CpuPinnedMut<'a, T> {
    data: &'a mut T,
    _guard: PreemptGuard,
    _marker: PhantomData<*mut ()>,
}

impl<T> Deref for CpuPinnedMut<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.data
    }
}

impl<T> core::ops::DerefMut for CpuPinnedMut<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.data
    }
}

impl<T> CpuPinnedMut<'_, T> {
    #[inline]
    pub fn cpu_id(&self) -> usize {
        current_cpu_id()
    }
}

#[macro_export]
macro_rules! cpu_local {
    ($vis:vis static $NAME:ident: $ty:ty = $init:expr;) => {
        $vis static $NAME: $crate::sync::cpu_local::CpuLocal<$ty> = {
            const INIT: $crate::sync::cpu_local::CacheAligned<$ty> =
                $crate::sync::cpu_local::CacheAligned($init);
            $crate::sync::cpu_local::CpuLocal::new_with([INIT; ::slopos_ostd::cpu::x86_64::pcr::MAX_CPUS])
        };
    };
}
