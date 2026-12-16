//! The shared [`reqwest`] client every hand-rolled REST call goes through.
//!
//! One process-wide client, built with a connect and a total-request timeout so
//! no call can hang indefinitely, and sharing its connection pool across the
//! `OpenRouter` and `ElevenLabs` calls.

use core::time::Duration;
use reqwest::Client;
use std::sync::LazyLock;

/// How long to wait for a connection to be established before giving up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a whole request (connect, headers, body) may take before giving up.
///
/// Generous, since it also covers speech synthesis of a long reply, but finite:
/// no call may hang indefinitely.
const REQUEST_TIMEOUT: Duration = Duration::from_mins(2);

/// The shared client every REST call goes through, or why it could not be built.
static HTTP: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
});

/// Builds the shared HTTP client, so that a failure, such as a system without CA
/// certificates, stops the bot at startup instead of at the first request.
///
/// Exempt from mutation testing: building only fails on a broken system, so no
/// unit test can tell its result from `Ok`.
#[mutants::skip]
pub fn check() -> Result<(), &'static reqwest::Error> {
    HTTP.as_ref().map(|_client| ())
}

/// Returns the shared HTTP client.
///
/// # Panics
///
/// Panics when the client could not be built, which [`check`] rules out at startup.
#[expect(
    clippy::expect_used,
    reason = "main exits when check fails, so the client is always built here"
)]
pub fn http() -> &'static Client {
    HTTP.as_ref()
        .expect("the HTTP client is checked at startup")
}

/// Tests for the shared client.
#[cfg(test)]
mod tests {
    use super::http;
    use core::ptr;

    /// Every call returns the one configured client, with its timeouts and pool.
    #[test]
    fn the_client_is_shared() {
        assert!(ptr::eq(http(), http()), "the same client is returned");
    }
}
