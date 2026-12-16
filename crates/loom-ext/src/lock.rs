//! Minimal async mutex for extension lifecycle callbacks.
//!
//! `loom-ext` stays executor-agnostic and dependency-light. Extension methods
//! take `&mut self` while snapshots are shared behind `Arc`, so callback
//! dispatch needs a lock that can be held across an await without blocking the
//! executor thread. The value lives outside the bookkeeping lock so a guard
//! does not carry a `std::sync::MutexGuard` (which is not `Send`) across await
//! points.

use std::cell::UnsafeCell;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

pub(crate) struct AsyncMutex<T> {
    state: Mutex<State>,
    value: UnsafeCell<T>,
}

struct State {
    locked: bool,
    waiters: Vec<Waker>,
}

// SAFETY: `value` is accessed only while `locked` is true, and `locked` is
// toggled only under `state`; at most one guard exists at a time, so access is
// exclusive. Sending the mutex needs `T: Send`; sharing it needs `T: Sync`
// because a guard exposes `&T` and guards are `Sync` only when `T` is.
unsafe impl<T: Send> Send for AsyncMutex<T> {}
unsafe impl<T: Send + Sync> Sync for AsyncMutex<T> {}

pub(crate) struct AsyncMutexGuard<'a, T> {
    mutex: &'a AsyncMutex<T>,
}

impl<T> AsyncMutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            state: Mutex::new(State {
                locked: false,
                waiters: Vec::new(),
            }),
            value: UnsafeCell::new(value),
        }
    }

    pub(crate) fn lock(&self) -> AsyncMutexLock<'_, T> {
        AsyncMutexLock { mutex: self }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl<T> Deref for AsyncMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard holds the lock; no other guard or mutable access
        // exists while this guard is alive.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> DerefMut for AsyncMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard holds the lock exclusively; see `Deref`.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T> Drop for AsyncMutexGuard<'_, T> {
    fn drop(&mut self) {
        let mut state = self.mutex.state();
        state.locked = false;
        let waiters = std::mem::take(&mut state.waiters);
        drop(state);
        for waker in waiters {
            waker.wake();
        }
    }
}

pub(crate) struct AsyncMutexLock<'a, T> {
    mutex: &'a AsyncMutex<T>,
}

impl<'a, T> Future for AsyncMutexLock<'a, T> {
    type Output = AsyncMutexGuard<'a, T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.mutex.state();
        if !state.locked {
            state.locked = true;
            drop(state);
            return Poll::Ready(AsyncMutexGuard { mutex: self.mutex });
        }
        state.waiters.push(cx.waker().clone());
        Poll::Pending
    }
}
