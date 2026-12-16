use std::time::Duration;

use loom_providers::{parse_http_date, parse_retry_after};

#[test]
fn parse_retry_after_handles_delta_seconds_and_invalid_values() {
    assert_eq!(parse_retry_after("3"), Some(Duration::from_secs(3)));
    assert_eq!(
        parse_retry_after(" 1.5 "),
        Some(Duration::from_millis(1500))
    );
    assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
    assert_eq!(parse_retry_after("-1"), None);
    assert_eq!(parse_retry_after(""), None);
    assert_eq!(parse_retry_after("   "), None);
    assert_eq!(parse_retry_after("soon"), None);
    assert_eq!(parse_retry_after("NaN"), None);
    assert_eq!(parse_retry_after("inf"), None);
    // A finite float too large for `Duration` must not panic.
    assert_eq!(parse_retry_after("1e300"), None);
    assert_eq!(parse_retry_after("99999999999999999999999999"), None);
}

#[test]
fn parse_http_date_supports_standard_formats() {
    assert_eq!(
        parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(784_111_777)
    );
    assert_eq!(
        parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
        Some(784_111_777)
    );
    assert_eq!(
        parse_http_date("Sun Nov  6 08:49:37 1994"),
        Some(784_111_777)
    );
    assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 UTC"), None);
    assert_eq!(parse_http_date("Sun, 06 Foo 1994 08:49:37 GMT"), None);
    assert_eq!(parse_http_date("Sun, 06 Nov 1994 25:49:37 GMT"), None);
    assert_eq!(parse_http_date("Sun, 06 Nov 1994 -1:49:37 GMT"), None);
    assert_eq!(parse_http_date("garbage"), None);
    // Out-of-range years must be rejected instead of overflowing.
    assert_eq!(
        parse_http_date("Fri, 01 Jan 999999999999999999 00:00:00 GMT"),
        None
    );
    assert_eq!(parse_http_date("Fri, 01 Jan 999999 00:00:00 GMT"), None);
    // Impossible calendar dates must be rejected rather than rolled over.
    assert_eq!(parse_http_date("Sun, 31 Feb 2030 00:00:00 GMT"), None);
    assert_eq!(parse_http_date("Sun, 31 Apr 2030 00:00:00 GMT"), None);
    assert_eq!(parse_http_date("Thu, 29 Feb 2030 00:00:00 GMT"), None);
    assert!(parse_http_date("Thu, 29 Feb 2028 00:00:00 GMT").is_some());
    assert_eq!(parse_retry_after("Sun, 31 Feb 2030 00:00:00 GMT"), None);

    // Past HTTP-dates saturate to zero; far-future dates yield a large delay.
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(Duration::ZERO)
    );
    let future = parse_retry_after("Fri, 01 Jan 2999 00:00:00 GMT").unwrap();
    assert!(future > Duration::from_secs(86_400));
}
