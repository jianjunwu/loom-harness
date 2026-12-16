use std::time::Duration;

use futures::future::Either;
use futures_timer::Delay;
use loom_core::{CancellationToken, LoomError};
use reqwest::StatusCode;

use crate::shared::provider_error_from_message;

#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
        }
    }
}

pub(crate) enum SendOutcome {
    Response(reqwest::Response),
    Error(LoomError),
    Cancelled,
}

pub(crate) fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

pub(crate) fn backoff_delay(
    config: &RetryConfig,
    attempt: u32,
    retry_after_secs: Option<u64>,
) -> Duration {
    if let Some(secs) = retry_after_secs {
        return Duration::from_secs(secs).min(config.max_backoff);
    }
    let factor = 2u32.checked_pow(attempt).unwrap_or(u32::MAX);
    config
        .initial_backoff
        .saturating_mul(factor)
        .min(config.max_backoff)
}

fn retry_after_seconds(response: &reqwest::Response) -> Option<u64> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Wait for `duration`, returning `false` if cancellation fired first.
pub(crate) async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    if duration.is_zero() {
        return true;
    }
    let delay = Box::pin(Delay::new(duration));
    let cancel_fut = Box::pin(cancel.cancelled());
    match futures::future::select(delay, cancel_fut).await {
        Either::Left(_) => true,
        Either::Right(_) => false,
    }
}

fn truncate_snippet(body: &str) -> String {
    const MAX_CHARS: usize = 500;
    if body.chars().count() <= MAX_CHARS {
        body.to_string()
    } else {
        let mut snippet: String = body.chars().take(MAX_CHARS).collect();
        snippet.push_str("...");
        snippet
    }
}

fn provider_error_detail(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = value.get("error");
    if let Some(message) = error
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
    {
        return Some(message.to_string());
    }
    if let Some(message) = error.and_then(|e| e.as_str()) {
        return Some(message.to_string());
    }
    value
        .get("message")
        .and_then(|m| m.as_str())
        .map(|m| m.to_string())
}

pub(crate) fn format_http_error(label: &str, status: StatusCode, body: &str) -> String {
    let detail = provider_error_detail(body).unwrap_or_else(|| truncate_snippet(body.trim()));
    format!("{label} API error (HTTP {status}): {detail}")
}

/// Send a request with the shared retry policy.
///
/// Retries on HTTP 429/5xx, network errors, and honours integer-seconds
/// `Retry-After`. Cancellation aborts both in-flight sends and backoff waits.
pub(crate) async fn send_with_retry<F>(
    label: &str,
    retry: &RetryConfig,
    cancel: &CancellationToken,
    mut build: F,
) -> SendOutcome
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut attempt: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return SendOutcome::Cancelled;
        }

        let request = build();
        let send_fut = Box::pin(request.send());
        let cancel_fut = Box::pin(cancel.cancelled());
        let result = match futures::future::select(send_fut, cancel_fut).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => return SendOutcome::Cancelled,
        };

        match result {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return SendOutcome::Response(response);
                }

                let retryable = is_retryable_status(status);
                if retryable && attempt < retry.max_retries {
                    let retry_after = retry_after_seconds(&response);
                    let delay = backoff_delay(retry, attempt, retry_after);
                    attempt += 1;
                    if !sleep_or_cancel(delay, cancel).await {
                        return SendOutcome::Cancelled;
                    }
                    continue;
                }

                let body = response.text().await.unwrap_or_default();
                let message = format_http_error(label, status, &body);
                return SendOutcome::Error(provider_error_from_message(message));
            }
            Err(error) => {
                if attempt < retry.max_retries {
                    let delay = backoff_delay(retry, attempt, None);
                    attempt += 1;
                    if !sleep_or_cancel(delay, cancel).await {
                        return SendOutcome::Cancelled;
                    }
                    continue;
                }
                return SendOutcome::Error(LoomError::provider(format!(
                    "{label} request failed: {error}"
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_exponential_clamped_and_retry_after() {
        let config = RetryConfig {
            max_retries: 5,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(500),
        };
        assert_eq!(backoff_delay(&config, 0, None), Duration::from_millis(100));
        assert_eq!(backoff_delay(&config, 1, None), Duration::from_millis(200));
        assert_eq!(backoff_delay(&config, 10, None), Duration::from_millis(500));
        assert_eq!(
            backoff_delay(&config, 0, Some(2)),
            Duration::from_millis(500)
        );
        assert_eq!(backoff_delay(&config, 0, Some(0)), Duration::ZERO);
    }
}
