use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::Either;

use crate::error::LoomError;
use crate::event::{ModelEvent, RetryOutcome};
use crate::middleware::{Middleware, ModelCallNext};
use crate::provider::{ModelRequest, ModelStream};

/// Retry policy for model calls: the single owner of retry decisions in the
/// harness so providers only classify errors and never retry internally.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryConfig {
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub jitter: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            jitter: true,
        }
    }
}

impl RetryConfig {
    pub fn new(max_retries: u32, initial_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            max_retries,
            initial_backoff,
            max_backoff,
            jitter: true,
        }
    }

    pub fn with_jitter(mut self, jitter: bool) -> Self {
        self.jitter = jitter;
        self
    }
}

/// Lifecycle notices that carry no model content. The retry loop looks past
/// them when deciding whether a call has emitted anything the client has seen.
fn is_metadata(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::CompactionStart { .. } | ModelEvent::CompactionEnd { .. }
    )
}

fn now_unix_secs() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

/// Parses a `Retry-After` header value: delta-seconds (integer or fractional)
/// or an HTTP-date (IMF-fixdate, RFC 850, or asctime). HTTP-dates are converted
/// to a duration relative to the current wall clock, saturating at zero for
/// dates in the past.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some(Duration::from_secs_f64(secs));
        }
        return None;
    }
    let target = parse_http_date(trimmed)?;
    let now = now_unix_secs()?;
    let delta = target - now;
    Some(if delta > 0 {
        Duration::from_secs(delta as u64)
    } else {
        Duration::ZERO
    })
}

fn month_number(token: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    MONTHS
        .iter()
        .position(|m| token.eq_ignore_ascii_case(m))
        .map(|i| i as i64 + 1)
}

fn parse_time_of_day(token: &str) -> Option<i64> {
    let mut parts = token.split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok()?;
    let seconds: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 60 {
        return None;
    }
    Some(hours * 3600 + minutes * 60 + seconds)
}

/// Days since the Unix epoch for a proleptic Gregorian civil date
/// (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_to_unix(year: i64, month: i64, day: i64, time: &str) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 1970 {
        return None;
    }
    let secs = parse_time_of_day(time)?;
    Some(days_from_civil(year, month, day) * 86_400 + secs)
}

/// Parses an HTTP-date into Unix seconds (UTC). Supports the three formats
/// servers actually send: IMF-fixdate, obsolete RFC 850, and asctime.
pub fn parse_http_date(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if let Some((_dow, rest)) = trimmed.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        // IMF-fixdate: "06 Nov 1994 08:49:37 GMT"
        if parts.len() == 5 && parts[4].eq_ignore_ascii_case("GMT") {
            let day: i64 = parts[0].parse().ok()?;
            let month = month_number(parts[1])?;
            let year: i64 = parts[2].parse().ok()?;
            return civil_to_unix(year, month, day, parts[3]);
        }
        // RFC 850: "06-Nov-94 08:49:37 GMT"
        if parts.len() == 3 && parts[2].eq_ignore_ascii_case("GMT") {
            let mut date = parts[0].split('-');
            let day: i64 = date.next()?.parse().ok()?;
            let month = month_number(date.next()?)?;
            let short_year: i64 = date.next()?.parse().ok()?;
            if date.next().is_some() {
                return None;
            }
            let year = if short_year < 70 {
                2000 + short_year
            } else {
                1900 + short_year
            };
            return civil_to_unix(year, month, day, parts[1]);
        }
        return None;
    }
    // asctime: "Sun Nov  6 08:49:37 1994" (dow has no comma)
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 5 {
        let month = month_number(parts[1])?;
        let day: i64 = parts[2].parse().ok()?;
        let year: i64 = parts[4].parse().ok()?;
        return civil_to_unix(year, month, day, parts[3]);
    }
    None
}

/// Random fraction in [0, 1) derived from the clock without a PRNG dependency.
fn jitter_fraction(attempt: u32) -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ (attempt as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x as f64) / (u64::MAX as f64)
}

/// Computes the delay before retry `attempt` (1-based). A server-provided
/// `retry_after` wins (clamped to `max_backoff`) and never gets jitter;
/// otherwise exponential backoff `initial * 2^(attempt-1)` clamped to
/// `max_backoff`, with ±25% jitter when enabled.
pub fn backoff_delay(
    config: &RetryConfig,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Duration {
    if let Some(retry_after) = retry_after {
        return retry_after.min(config.max_backoff);
    }
    let shift = attempt.saturating_sub(1).min(31);
    let base = config
        .initial_backoff
        .saturating_mul(1u32 << shift)
        .min(config.max_backoff);
    if !config.jitter {
        return base;
    }
    let factor = 0.75 + 0.5 * jitter_fraction(attempt);
    let delay_ms = (base.as_secs_f64() * 1000.0 * factor).max(0.0);
    let jittered = Duration::from_millis(delay_ms.round() as u64);
    jittered.min(config.max_backoff)
}

/// Middleware that retries model calls on retryable errors and surfaces
/// `RetryStart`/`RetryEnd` events for streaming consumers. Never retries once
/// the downstream stream has emitted content.
pub struct RetryMiddleware {
    config: RetryConfig,
}

impl RetryMiddleware {
    pub fn new(config: RetryConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &RetryConfig {
        &self.config
    }
}

impl Default for RetryMiddleware {
    fn default() -> Self {
        Self::new(RetryConfig::default())
    }
}

#[async_trait]
impl Middleware for RetryMiddleware {
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        let config = self.config.clone();
        Box::pin(
            async_stream::stream! {
                let max_retries = config.max_retries;
                let cancel = request.cancel.clone();
                let mut attempt: u32 = 0;
                loop {
                    let mut stream = next(request.clone()).await;
                    // Compaction lifecycle notices can precede the provider's
                    // first event when CompactionMiddleware runs inside this
                    // one. They are metadata, not content: buffer them so a
                    // retryable leading error is still retried, and discard the
                    // failed attempt's notices instead of replaying them.
                    let mut leading = Vec::new();
                    let first = loop {
                        match stream.next().await {
                            Some(event) if is_metadata(&event) => leading.push(event),
                            other => break other,
                        }
                    };
                    let Some(first) = first else {
                        for event in leading {
                            yield event;
                        }
                        if attempt > 0 {
                            yield ModelEvent::RetryEnd {
                                attempt,
                                outcome: RetryOutcome::Exhausted,
                            };
                        }
                        break;
                    };
                    match first {
                        ModelEvent::Error(err) => {
                            let can_retry = err.retryable
                                && attempt < max_retries
                                && !cancel.is_cancelled();
                            if can_retry {
                                attempt += 1;
                                let retry_after =
                                    err.retry_after_ms.map(Duration::from_millis);
                                let delay = backoff_delay(&config, attempt, retry_after);
                                let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                                yield ModelEvent::RetryStart {
                                    attempt,
                                    delay_ms,
                                    reason: err.clone(),
                                };
                                let sleep = futures_timer::Delay::new(delay);
                                futures::pin_mut!(sleep);
                                let cancel_fut = cancel.cancelled();
                                futures::pin_mut!(cancel_fut);
                                match futures::future::select(sleep, cancel_fut).await {
                                    Either::Right(_) => {
                                        yield ModelEvent::RetryEnd {
                                            attempt,
                                            outcome: RetryOutcome::Cancelled,
                                        };
                                        yield ModelEvent::Error(LoomError::cancel());
                                        break;
                                    }
                                    Either::Left(_) => continue,
                                }
                            }
                            for event in leading {
                                yield event;
                            }
                            if attempt > 0 {
                                yield ModelEvent::RetryEnd {
                                    attempt,
                                    outcome: RetryOutcome::Exhausted,
                                };
                            }
                            yield ModelEvent::Error(err);
                            break;
                        }
                        other => {
                            for event in leading {
                                yield event;
                            }
                            if attempt > 0 {
                                yield ModelEvent::RetryEnd {
                                    attempt,
                                    outcome: RetryOutcome::Succeeded,
                                };
                            }
                            yield other;
                            while let Some(event) = stream.next().await {
                                yield event;
                            }
                            break;
                        }
                    }
                }
            }
            .boxed(),
        )
    }
}
