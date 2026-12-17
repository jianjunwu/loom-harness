use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;

use futures::FutureExt;

use crate::error::{ErrorKind, ErrorPhase, LoomError};

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

pub(crate) fn panic_error(
    phase: ErrorPhase,
    what: &str,
    payload: Box<dyn Any + Send>,
) -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        format!("{what} panicked: {}", panic_message(payload)),
    )
    .with_phase(phase)
}

/// Synchronous variant of [`guarded`] for host/tool callbacks invoked
/// outside a future (metadata, permission policy, broker construction).
pub(crate) fn guard_sync<T>(
    phase: ErrorPhase,
    what: &str,
    f: impl FnOnce() -> T,
) -> Result<T, LoomError> {
    std::panic::catch_unwind(AssertUnwindSafe(f))
        .map_err(|payload| panic_error(phase, what, payload))
}

/// Runs a future catching panics and turns them into an `Internal` error
/// tagged with the pipeline phase so a misbehaving extension cannot abort the
/// host process or leave the loop half-updated.
pub(crate) async fn guarded<T>(
    phase: ErrorPhase,
    what: &str,
    fut: impl Future<Output = T>,
) -> Result<T, LoomError> {
    AssertUnwindSafe(fut)
        .catch_unwind()
        .await
        .map_err(|payload| panic_error(phase, what, payload))
}

/// Hook variant of [`guarded`]: a returned `Err` passes through unchanged, a
/// panic becomes an `Internal` error with phase `Hook`.
pub(crate) async fn guard_hook<T>(
    fut: impl Future<Output = Result<T, LoomError>>,
) -> Result<T, LoomError> {
    match guarded(ErrorPhase::Hook, "hook", fut).await {
        Ok(result) => result,
        Err(e) => Err(e),
    }
}
