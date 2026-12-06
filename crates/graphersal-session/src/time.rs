//! The one time form of the session's JSON answers: an instant is an RFC 3339 UTC string ending
//! in `Z` (a fraction of up to six digits only when it is not zero), a duration an integer with
//! its unit in the key name (`_ms`, `_us`).

use serde_json::Value;

/// Microseconds since the Unix epoch as an RFC 3339 UTC string ending in `Z`: the one
/// formatter of the session's instants (also behind `store::instant` and `store::format_time`).
/// A fraction of up to six digits is written only when `fraction` is set and it is not zero.
pub(crate) fn rfc3339(micros: i64, fraction: bool) -> String {
    let secs = micros.div_euclid(1_000_000);
    let sub = micros.rem_euclid(1_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let frac = if !fraction || sub == 0 {
        String::new()
    } else {
        format!(".{sub:06}").trim_end_matches('0').to_string()
    };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{frac}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// Microseconds since the Unix epoch as an RFC 3339 UTC string with its fraction.
pub(crate) fn instant_text(micros: i64) -> String {
    rfc3339(micros, true)
}

/// An instant as a JSON string (`null` for none).
pub(crate) fn instant(micros: Option<i64>) -> Value {
    micros.map_or(Value::Null, |m| Value::String(instant_text(m)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instants_are_rfc_3339_utc() {
        assert_eq!(instant_text(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            instant_text(1_700_000_000_500_000),
            "2023-11-14T22:13:20.5Z"
        );
        assert_eq!(instant(None), Value::Null);
    }
}
