//! Shared-state primitives, built on nothing but `core`.
//!
//! [`SpinLock`] is deliberately minimal and deliberately not reentrant: taking
//! one in a handler while the interrupted code already holds it deadlocks, and
//! there is nothing a lock can do about that from the inside.
//!
//! [`IrqSpinLock`] is what can be done about it from the outside. It clears
//! `IF` for as long as it is held, so the interrupted code and the handler can
//! never both be inside — not because the handler waits, but because the
//! handler cannot arrive.
//!
//! # The rule
//!
//! **Every lock in this kernel is an [`IrqSpinLock`].** Phase 5 drew a narrower
//! line -- a lock a *handler* can take must be interrupt-safe -- and phase 6
//! rubbed it out, because preemption widened what a handler can reach. The
//! timer handler does not take the heap lock, but it switches to a task that
//! does, which is the same thing with an extra step.
//!
//! What the rule buys is one invariant, stated once:
//!
//! > A lock is held ⇒ `IF` is clear ⇒ the holder cannot be preempted ⇒ no lock
//! > is ever held across a context switch.
//!
//! The failure it forecloses is not subtle but it is silent. A task preempted
//! while holding a plain lock leaves the next task spinning on it; on one CPU
//! with round-robin that eventually resolves, so it presents as the machine
//! being mysteriously slow rather than as anything breaking. Add a second CPU,
//! or a scheduler that is not strictly round-robin, and it stops resolving.
//!
//! The cost is real and worth naming: a lock held is a window in which nothing
//! else runs. Every critical section in the tree is short except the console's,
//! which spans a framebuffer scroll -- and that one was already this way, and
//! is why `uptime()` reads the timestamp counter rather than counting ticks.
//!
//! [`SpinLock`] stays, because [`IrqSpinLock`] is built out of it. Nothing else
//! should use it directly.

use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::x86_64::cpu;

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

/// A [`SpinLock`] that also holds interrupts off.
///
/// The guard restores whatever `IF` was rather than setting it, which matters
/// the moment two of these nest: an unconditional `sti` at the inner release
/// would turn interrupts back on in the middle of the outer critical section,
/// and the bug that produces is a deadlock that only happens under load.
pub struct IrqSpinLock<T> {
    inner: SpinLock<T>,
}

impl<T> IrqSpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            inner: SpinLock::new(value),
        }
    }

    pub fn lock(&self) -> IrqSpinLockGuard<'_, T> {
        // Read the flag before clearing it, and clear it before contending for
        // the lock. Spinning with interrupts still on would let the handler
        // that is going to want this lock arrive while we are waiting for it.
        let reenable = cpu::interrupts_enabled();
        cpu::disable_interrupts();
        IrqSpinLockGuard {
            guard: ManuallyDrop::new(self.inner.lock()),
            reenable,
        }
    }

    pub fn try_lock(&self) -> Option<IrqSpinLockGuard<'_, T>> {
        let reenable = cpu::interrupts_enabled();
        cpu::disable_interrupts();
        match self.inner.try_lock() {
            Some(guard) => Some(IrqSpinLockGuard {
                guard: ManuallyDrop::new(guard),
                reenable,
            }),
            None => {
                // Put the flag back: this call is not taking the lock, so it has
                // no business holding interrupts off after it returns.
                if reenable {
                    unsafe { cpu::enable_interrupts() };
                }
                None
            }
        }
    }

    /// Break the lock open regardless of who holds it.
    ///
    /// Leaves `IF` alone, because the holder whose guard is being invalidated is
    /// the only one who knows what it was, and this is called from paths that
    /// are on their way to halting anyway.
    ///
    /// # Safety
    /// As [`SpinLock::force_unlock`].
    pub unsafe fn force_unlock(&self) {
        unsafe { self.inner.force_unlock() };
    }
}

pub struct IrqSpinLockGuard<'a, T> {
    guard: ManuallyDrop<SpinLockGuard<'a, T>>,
    /// What `IF` was before this guard cleared it -- not "should interrupts be
    /// on afterwards", which is a different and wrong question.
    reenable: bool,
}

impl<T> Deref for IrqSpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for IrqSpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T> Drop for IrqSpinLockGuard<'_, T> {
    fn drop(&mut self) {
        // Release, *then* restore. The other order opens a window where
        // interrupts are live and this still holds the lock -- which is exactly
        // the deadlock the type exists to prevent, reintroduced at the last
        // instruction. `ManuallyDrop` is here to make that order sayable at all:
        // `Drop::drop` runs before a struct's fields are dropped, so an ordinary
        // field would be released after this body, not during it.
        unsafe { ManuallyDrop::drop(&mut self.guard) };
        if self.reenable {
            unsafe { cpu::enable_interrupts() };
        }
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
