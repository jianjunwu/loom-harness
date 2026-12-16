use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};

#[derive(Default)]
struct State {
    cancelled: bool,
    wakers: Vec<Waker>,
    children: Vec<Weak<Inner>>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("Inner")
            .field("cancelled", &state.cancelled)
            .field("wakers", &state.wakers.len())
            .field("children", &state.children.len())
            .finish()
    }
}

impl Inner {
    fn cancel(&self) {
        let (wakers, children) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.cancelled {
                return;
            }
            state.cancelled = true;
            let wakers = std::mem::take(&mut state.wakers);
            let children = std::mem::take(&mut state.children);
            (wakers, children)
        };
        for waker in wakers {
            waker.wake();
        }
        for child in children {
            if let Some(child) = child.upgrade() {
                child.cancel();
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    inner: Arc<Inner>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    pub fn cancelled(&self) -> Cancelled<'_> {
        Cancelled { inner: &self.inner }
    }

    pub fn child_token(&self) -> CancellationToken {
        let child = CancellationToken::new();
        let parent_cancelled = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.cancelled {
                true
            } else {
                state.children.push(Arc::downgrade(&child.inner));
                false
            }
        };
        if parent_cancelled {
            child.cancel();
        }
        child
    }
}

pub struct Cancelled<'a> {
    inner: &'a Inner,
}

impl Unpin for Cancelled<'_> {}

impl fmt::Debug for Cancelled<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cancelled").finish()
    }
}

impl Future for Cancelled<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancelled {
            return Poll::Ready(());
        }
        if !state.wakers.iter().any(|w| w.will_wake(cx.waker())) {
            state.wakers.push(cx.waker().clone());
        }
        Poll::Pending
    }
}
