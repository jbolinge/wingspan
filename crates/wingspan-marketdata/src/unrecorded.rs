//! Requests whose outcome is not news about a provider.
//!
//! Quotes fetched only to show an extra figure (the 30-day IV beside the
//! underlying) must not touch a provider's health: a failure would mark the
//! next snapshot of a healthy book degraded, and a success would clear the
//! error the book's own quotes had just earned. The caller wraps the request
//! in [`scope`]; every provider's outcome recording asks [`is_on`] first.
//!
//! The flag is task-local, so it follows the request through any provider
//! and leaves a refresh running at the same time alone. It does not cross a
//! `tokio::spawn`, and no provider spawns a request.

tokio::task_local! {
    static UNRECORDED: ();
}

/// Run `request` with its outcome kept out of every provider's health.
pub(crate) async fn scope<F: std::future::Future>(request: F) -> F::Output {
    UNRECORDED.scope((), request).await
}

/// Whether the current request's outcome is to be kept out of health.
pub(crate) fn is_on() -> bool {
    UNRECORDED.try_with(|()| ()).is_ok()
}
