//! Shared-state primitives, built on nothing but `core`.
//!
//! [`SpinLock`] is deliberately minimal and deliberately not reentrant. Phase 5 introduces
//! interrupts, at which point taking one of these in a handler while the same
//! lock is held by the interrupted code deadlocks. The fix then is an
//! interrupt-disabling guard; until interrupts exist there is nothing to guard
//! against, and pretending otherwise would be cargo cult.

use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

pub struct SpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// Safe for the same reason `Mutex` is: the lock serialises access, so `T` only
// needs to be movable between threads.
unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Read-only spin while contended: the write in `compare_exchange`
            // takes the cache line exclusively every attempt, which is exactly
            // what you do not want in a tight loop.
            while self.locked.load(Ordering::Relaxed) {
                spin_loop();
            }
        }
        SpinLockGuard { lock: self }
    }

    /// Take the lock if it is free. Used by the panic path, which must never
    /// block on a lock the panicking code might already hold.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| SpinLockGuard { lock: self })
    }

    /// Break the lock open regardless of who holds it.
    ///
    /// # Safety
    /// Only for the panic path, where the alternative is a silent hang and the
    /// machine is going to halt anyway.
    pub unsafe fn force_unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// A `static` the hardware needs at a fixed address.
///
/// The GDT and IDT cannot live behind a [`SpinLock`]: `lgdt` and `lidt` take a
/// pointer that the CPU keeps referring to long after any guard would have been
/// dropped, and the tables are then read by hardware on every fault. They are
/// written exactly once during boot and never again, which is an invariant no
/// lock can express — so this is the honest wrapper: shared mutable state whose
/// discipline is documented rather than enforced.
pub struct Global<T> {
    value: UnsafeCell<T>,
}

unsafe impl<T> Sync for Global<T> {}

impl<T> Global<T> {
    pub const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
        }
    }

    pub const fn get(&self) -> *mut T {
        self.value.get()
    }

    /// # Safety
    /// The caller must ensure no other reference to the contents exists. In
    /// practice: only during single-threaded, interrupts-off initialisation.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get_mut(&self) -> &mut T {
        unsafe { &mut *self.value.get() }
    }
}
