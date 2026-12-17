//! Parsing `--due` and showing timestamps.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use taskr_model::Timestamp;

use crate::error::{CliError, Result};

/// `YYYY-MM-DD` (midnight, local time) or an RFC 3339 time (`2027-01-15T09:00:00+01:00`).
pub fn parse_due(input: &str) -> Result<Timestamp> {
    let input = input.trim();
    let invalid = || {
        CliError::user(
            "invalid_date",
            format!("invalid date `{input}`: use YYYY-MM-DD or an RFC 3339 time"),
        )
    };
    let ts = if input.len() == 10 {
        let date: Date = input.parse().map_err(|_| invalid())?;
        date.to_zoned_datetime(TimeZone::system())
            .map_err(|_| invalid())?
            .timestamp()
    } else {
        input.parse::<jiff::Timestamp>().map_err(|_| invalid())?
    };
    Ok(Timestamp(ts.as_millisecond()))
}

/// An estimate in working days, in half-day steps (`2`, `1.5`, `0.5d`), as half-days.
pub fn parse_estimate(input: &str) -> Result<u32> {
    let text = input.trim();
    let number = text.strip_suffix('d').unwrap_or(text).trim();
    let invalid = || {
        CliError::user(
            "invalid_estimate",
            format!("invalid estimate `{text}`: use working days in half-day steps, e.g. 2 or 1.5"),
        )
    };
    let (whole, half) = match number.split_once('.') {
        Some((whole, "5")) => (whole, 1),
        Some((whole, "0")) | Some((whole, "")) => (whole, 0),
        Some(_) => return Err(invalid()),
        None => (number, 0),
    };
    let whole: u32 = if whole.is_empty() && half == 1 {
        0
    } else {
        whole.parse().map_err(|_| invalid())?
    };
    let half_days = whole
        .checked_mul(2)
        .and_then(|n| n.checked_add(half))
        .ok_or_else(invalid)?;
    if half_days == 0 {
        return Err(invalid());
    }
    Ok(half_days)
}

/// Half-days as working days for people: `2d`, `1.5d`.
pub fn half_days(n: i64) -> String {
    if n % 2 == 0 {
        format!("{}d", n / 2)
    } else {
        format!("{}.5d", n / 2)
    }
}

fn to_jiff(ts: Timestamp) -> Option<jiff::Timestamp> {
    jiff::Timestamp::from_millisecond(ts.as_millis()).ok()
}

/// RFC 3339 in UTC, for JSON: `2027-01-14T23:00:00Z`.
pub fn rfc3339(ts: Timestamp) -> String {
    to_jiff(ts).map_or_else(|| ts.as_millis().to_string(), |t| t.to_string())
}

/// Local time for people: the date alone at local midnight, else date and minute.
pub fn human(ts: Timestamp) -> String {
    let Some(t) = to_jiff(ts) else {
        return ts.as_millis().to_string();
    };
    let local = t.to_zoned_datetime(TimeZone::system());
    if local.time() == jiff::civil::Time::midnight() {
        local.strftime("%Y-%m-%d").to_string()
    } else {
        local.strftime("%Y-%m-%d %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_round_trips() {
        let ts = parse_due("2027-01-15T09:30:00Z").unwrap();
        assert_eq!(rfc3339(ts), "2027-01-15T09:30:00Z");
    }

    #[test]
    fn plain_dates_are_local_midnight() {
        let ts = parse_due("2027-01-15").unwrap();
        assert_eq!(human(ts), "2027-01-15");
    }

    #[test]
    fn estimates_are_days_in_half_day_steps() {
        assert_eq!(parse_estimate("2").unwrap(), 4);
        assert_eq!(parse_estimate("1.5").unwrap(), 3);
        assert_eq!(parse_estimate("0.5d").unwrap(), 1);
        assert_eq!(parse_estimate(".5").unwrap(), 1);
        assert_eq!(parse_estimate("3.0").unwrap(), 6);
        for bad in ["0", "1.25", "-1", "two", "", "d"] {
            assert_eq!(
                parse_estimate(bad).unwrap_err().kind,
                "invalid_estimate",
                "{bad}"
            );
        }
        assert_eq!(half_days(3), "1.5d");
        assert_eq!(half_days(4), "2d");
    }

    #[test]
    fn garbage_is_refused() {
        assert_eq!(parse_due("tomorrow").unwrap_err().kind, "invalid_date");
        assert_eq!(parse_due("2027-13-01").unwrap_err().kind, "invalid_date");
    }
}
