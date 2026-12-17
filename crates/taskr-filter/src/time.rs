//! Reading the times filters compare against (`2027-01-15`, `2027-01-15T09:30Z`, `now-3d`).

use crate::{DAY_MS, Time, TimeBase};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;

/// Parse a time value. A date or instant stands for its whole period: a day, a minute or a
/// second, depending on how much was written.
pub(crate) fn parse_time(s: &str) -> Result<Time, String> {
    for (word, base, width) in [
        ("now", TimeBase::Now, 1),
        ("today", TimeBase::Today, DAY_MS),
    ] {
        if let Some(rest) = s.strip_prefix(word) {
            let offset = if rest.is_empty() {
                0
            } else {
                parse_offset(rest)?
            };
            return Ok(Time {
                base,
                offset,
                width,
            });
        }
    }
    parse_absolute(s)
}

/// `+3d`, `-12h`, `+90m`, `+2w`.
fn parse_offset(s: &str) -> Result<i64, String> {
    let bad = || {
        format!("`{s}` is not an offset; write a sign, a number and a unit, like `+3d` or `-12h`")
    };
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'+') => (1, &s[1..]),
        Some(b'-') => (-1, &s[1..]),
        _ => return Err(bad()),
    };
    let unit_at = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
    let (digits, unit) = rest.split_at(unit_at);
    let n: i64 = digits.parse().map_err(|_| bad())?;
    let unit_ms = match unit {
        "m" => MINUTE_MS,
        "h" => HOUR_MS,
        "d" => DAY_MS,
        "w" => 7 * DAY_MS,
        _ => {
            return Err(format!(
                "unknown time unit `{unit}`; the units are m (minutes), h, d and w"
            ));
        }
    };
    n.checked_mul(unit_ms)
        .map(|ms| sign * ms)
        .ok_or_else(|| format!("the offset `{s}` is too large"))
}

/// `YYYY-MM-DD`, optionally followed by `THH:MM`, `:SS` and `Z`. Always UTC.
fn parse_absolute(s: &str) -> Result<Time, String> {
    let bad = || {
        format!(
            "`{s}` is not a time; write a date like 2027-01-15, an instant like \
             2027-01-15T09:30Z, or now/today with an optional offset like now-3d"
        )
    };
    let (date, clock) = match s.split_once('T') {
        Some((d, c)) => (d, Some(c.strip_suffix('Z').unwrap_or(c))),
        None => (s, None),
    };
    let mut parts = date.split('-');
    let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    if y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return Err(bad());
    }
    let year: i64 = y.parse().map_err(|_| bad())?;
    let month: i64 = m.parse().map_err(|_| bad())?;
    let day: i64 = d.parse().map_err(|_| bad())?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(format!("`{date}` is not a calendar date"));
    }
    let midnight = days_from_civil(year, month, day) * DAY_MS;
    let Some(clock) = clock else {
        return Ok(Time {
            base: TimeBase::Epoch,
            offset: midnight,
            width: DAY_MS,
        });
    };
    let fields: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&fields.len()) || fields.iter().any(|f| f.len() != 2) {
        return Err(bad());
    }
    let num = |f: &str| f.parse::<i64>().map_err(|_| bad());
    let (hour, minute) = (num(fields[0])?, num(fields[1])?);
    let second = fields.get(2).map(|f| num(f)).transpose()?;
    if hour > 23 || minute > 59 || second.is_some_and(|s| s > 59) {
        return Err(format!("`{clock}` is not a time of day"));
    }
    Ok(Time {
        base: TimeBase::Epoch,
        offset: midnight + hour * HOUR_MS + minute * MINUTE_MS + second.unwrap_or(0) * 1000,
        width: if second.is_some() { 1000 } else { MINUTE_MS },
    })
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_whole_utc_days() {
        let t = parse_time("1970-01-02").unwrap();
        assert_eq!(
            (t.base, t.offset, t.width),
            (TimeBase::Epoch, DAY_MS, DAY_MS)
        );
        // 2027-01-01T00:00:00Z
        assert_eq!(parse_time("2027-01-01").unwrap().offset, 1_798_761_600_000);
        assert_eq!(parse_time("2024-02-29").unwrap().offset, 1_709_164_800_000);
    }

    #[test]
    fn instants_have_their_precision_as_width() {
        let t = parse_time("1970-01-01T01:02Z").unwrap();
        assert_eq!((t.offset, t.width), (HOUR_MS + 2 * MINUTE_MS, MINUTE_MS));
        let t = parse_time("1970-01-01T00:00:03").unwrap();
        assert_eq!((t.offset, t.width), (3000, 1000));
    }

    #[test]
    fn relative_times() {
        let t = parse_time("now-3d").unwrap();
        assert_eq!((t.base, t.offset, t.width), (TimeBase::Now, -3 * DAY_MS, 1));
        assert_eq!(parse_time("today+1w").unwrap().offset, 7 * DAY_MS);
        assert!(
            parse_time("now+3y")
                .unwrap_err()
                .contains("unknown time unit")
        );
        assert!(parse_time("now3d").is_err());
    }

    #[test]
    fn rejects_non_dates() {
        for s in [
            "2027-13-01",
            "2027-02-30",
            "2023-02-29",
            "27-01-01",
            "2027-01-01T25:00",
            "x",
        ] {
            assert!(parse_time(s).is_err(), "{s}");
        }
    }
}
