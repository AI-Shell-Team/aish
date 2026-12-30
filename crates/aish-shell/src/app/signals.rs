use super::*;

// ---------------------------------------------------------------------------
// SIGINT handler for AI operation cancellation
// ---------------------------------------------------------------------------

/// Raw pointer to the current CancellationToken, set before an AI call and
/// cleared afterwards. Only accessed from `ai_sigint_handler`.
pub(super) static CANCEL_TOKEN_PTR: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

/// POSIX signal handler for SIGINT during AI operations.
/// Sets the CancellationToken's atomic flag (async-signal-safe).
pub(super) extern "C" fn ai_sigint_handler(_: std::ffi::c_int) {
    let ptr = CANCEL_TOKEN_PTR.load(Ordering::SeqCst) as *const CancellationToken;
    if !ptr.is_null() {
        unsafe { &*ptr }.cancel_atomic();
    }
}

// ---------------------------------------------------------------------------
// SIGINT handler for skill install cancellation
// ---------------------------------------------------------------------------

/// Flag set by SIGINT during skill install. Checked by the install progress
/// loop to cancel gracefully without killing aish.
pub(super) static INSTALL_CANCELLED: AtomicBool = AtomicBool::new(false);

pub(super) extern "C" fn install_sigint_handler(_: std::ffi::c_int) {
    INSTALL_CANCELLED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Poll a CancellationToken until it is cancelled. Used inside `tokio::select!`
/// to race against the AI operation — when the token fires the AI future is
/// dropped, which aborts the in-flight HTTP stream.
///
/// # Safety
///
/// The caller must guarantee that `token` points to a live `CancellationToken`
/// that outlives this async task. This holds because the token lives inside
/// `AiHandler` which is owned by `AishShell`, and `poll_cancelled` is only
/// spawned as part of a `tokio::select!` block within `AishShell::run()`.
pub(super) async fn poll_cancelled(token: *const CancellationToken) {
    while !unsafe { &*token }.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Race an AI turn against Ctrl+C, but let cancellation-aware session and
/// sub-agent loops finish their partial-evidence commit before dropping the
/// future. Falls back to cancelling immediately after the grace window.
pub(super) async fn await_ai_with_cancel<F>(
    future: F,
    token: *const CancellationToken,
) -> aish_core::Result<String>
where
    F: Future<Output = aish_core::Result<String>>,
{
    tokio::pin!(future);
    tokio::select! {
        biased;
        result = &mut future => result,
        _ = poll_cancelled(token) => {
            match tokio::time::timeout(std::time::Duration::from_secs(5), &mut future).await {
                Ok(result) => result,
                Err(_) => Err(aish_core::AishError::Cancelled),
            }
        }
    }
}
