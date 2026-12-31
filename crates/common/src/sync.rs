//! Locking that outlives a panic. A panic ends one connection's task, not the process
//! (`panic = "unwind"`), so a lock it poisoned still guards state the other tasks keep using.
#![allow(
    clippy::disallowed_methods,
    reason = "the one place that takes a std lock directly"
)]

use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// 32-bit MIPS has no 64-bit atomics, so every crate takes them from here.
#[cfg(not(target_has_atomic = "64"))]
pub use portable_atomic::{AtomicI64, AtomicU64};
#[cfg(target_has_atomic = "64")]
pub use std::sync::atomic::{AtomicI64, AtomicU64};

/// `AtomicU64::try_update`, which `portable-atomic` still calls `fetch_update`.
pub fn try_update(
    atomic: &AtomicU64,
    set: Ordering,
    fetch: Ordering,
    next: impl FnMut(u64) -> Option<u64>,
) -> Result<u64, u64> {
    #[cfg(target_has_atomic = "64")]
    return atomic.try_update(set, fetch, next);
    #[cfg(not(target_has_atomic = "64"))]
    return atomic.fetch_update(set, fetch, next);
}

/// Locks `mutex`, taking the guard back if a panicking holder poisoned it.
pub fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Read-locks `rwlock`, taking the guard back if a panicking writer poisoned it.
pub fn read<T: ?Sized>(rwlock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rwlock.read().unwrap_or_else(PoisonError::into_inner)
}

/// Write-locks `rwlock`, taking the guard back if a panicking writer poisoned it.
pub fn write<T: ?Sized>(rwlock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rwlock.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_a_panic_poisoned_still_guards_its_value() {
        let mutex = Mutex::new(1);
        concord_test_support::poison(&mutex);
        *lock(&mutex) = 2;
        assert_eq!(*lock(&mutex), 2);

        let rwlock = RwLock::new(1);
        concord_test_support::poison_rwlock(&rwlock);
        *write(&rwlock) = 2;
        assert_eq!(*read(&rwlock), 2);
    }
}
