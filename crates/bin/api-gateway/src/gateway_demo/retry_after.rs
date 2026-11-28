use std::time::{Duration, SystemTime};

use reqwest::header::{HeaderMap, RETRY_AFTER};

const MAX_DELAY: Duration = Duration::from_secs(60);

pub(super) fn delay_ms(headers: &HeaderMap, now: SystemTime) -> i32 {
    let mut fields = headers.get_all(RETRY_AFTER).iter();
    match (fields.next(), fields.next()) {
        (Some(value), None) => value.to_str().map_or(0, |value| parse_delay_ms(value, now)),
        _ => 0,
    }
}

fn parse_delay_ms(value: &str, now: SystemTime) -> i32 {
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        Duration::from_secs(value.parse().unwrap_or(u64::MAX))
    } else {
        httpdate::parse_http_date(value)
            .ok()
            .and_then(|date| date.duration_since(now).ok())
            .unwrap_or_default()
    };
    delay.min(MAX_DELAY).as_nanos().div_ceil(1_000_000) as i32
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn accepts_both_retry_after_formats_and_bounds_the_delay() {
        let now = httpdate::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        assert_eq!(parse_delay_ms(" 4 ", now), 4_000);
        assert_eq!(parse_delay_ms("Sun, 06 Nov 1994 08:49:42 GMT", now), 5_000);
        assert_eq!(parse_delay_ms("Sun, 06 Nov 1994 08:49:36 GMT", now), 0);
        assert_eq!(parse_delay_ms("Sun, 06 Nov 1994 09:00:00 GMT", now), 60_000);
        assert_eq!(parse_delay_ms("18446744073709551615", now), 60_000);
        assert_eq!(parse_delay_ms("18446744073709551616", now), 60_000);
        assert_eq!(parse_delay_ms("+4", now), 0);
        assert_eq!(parse_delay_ms("invalid", now), 0);
    }

    #[test]
    fn requires_one_valid_retry_after_header() {
        let now = SystemTime::UNIX_EPOCH;
        let mut headers = HeaderMap::new();
        assert_eq!(delay_ms(&headers, now), 0);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("4"));
        assert_eq!(delay_ms(&headers, now), 4_000);
        headers.append(RETRY_AFTER, HeaderValue::from_static("6"));
        assert_eq!(delay_ms(&headers, now), 0);
    }
}
