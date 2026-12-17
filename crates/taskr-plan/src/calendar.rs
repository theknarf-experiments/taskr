//! The planner's time axis: half-day slots on working days, counted from today.
//!
//! Slot 0 is the morning of the first working day on or after `today`, slot 1 its afternoon,
//! slot 2 the next working day's morning, and so on. Days that aren't working days have no
//! slots. Slot numbers may be negative for times before today (a deadline that has passed).

use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use taskr_model::{Timestamp, Weekday};

/// Morning or afternoon of a working day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Half {
    Am,
    Pm,
}

impl Half {
    pub fn as_str(self) -> &'static str {
        match self {
            Half::Am => "am",
            Half::Pm => "pm",
        }
    }
}

/// A half-day on a particular date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HalfDay {
    pub date: Date,
    pub half: Half,
}

impl std::fmt::Display for HalfDay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.date, self.half.as_str())
    }
}

/// Working days from `today`, and the conversions between dates and slots.
#[derive(Debug, Clone)]
pub struct Calendar {
    today: Date,
    /// Working days by days since Monday.
    workday: [bool; 7],
    time_zone: TimeZone,
}

impl Calendar {
    /// A calendar starting at `today`, with `workdays` as working days (at least one, or every
    /// slot lookup would never end: an empty list counts as every day) and `time_zone` for
    /// reading timestamps as local dates.
    pub fn new(today: Date, workdays: &[Weekday], time_zone: TimeZone) -> Self {
        let mut workday = [workdays.is_empty(); 7];
        for day in workdays {
            workday[usize::from(day.index())] = true;
        }
        Self {
            today,
            workday,
            time_zone,
        }
    }

    pub fn today(&self) -> Date {
        self.today
    }

    pub fn is_workday(&self, date: Date) -> bool {
        let index = date.weekday().to_monday_zero_offset();
        self.workday[usize::try_from(index).unwrap_or(0)]
    }

    /// Working days in `[from, to)` (0 if `to <= from`).
    fn workdays_between(&self, from: Date, to: Date) -> i64 {
        let mut count = 0;
        let mut day = from;
        while day < to {
            if self.is_workday(day) {
                count += 1;
            }
            day = day.tomorrow().unwrap_or(Date::MAX);
            if day == Date::MAX {
                break;
            }
        }
        count
    }

    /// The first slot on or after the start of `date`: negative before today.
    pub fn slot_at(&self, date: Date) -> i64 {
        if date >= self.today {
            2 * self.workdays_between(self.today, date)
        } else {
            -2 * self.workdays_between(date, self.today)
        }
    }

    /// The slot boundary at the end of `date`: work that ends at or before it is done that day.
    pub fn end_of(&self, date: Date) -> i64 {
        self.slot_at(date.tomorrow().unwrap_or(date))
    }

    /// The number of slots on the `days` calendar days from today on.
    pub fn slots_in_days(&self, days: u32) -> i64 {
        let end = self
            .today
            .checked_add(jiff::Span::new().days(i64::from(days)))
            .unwrap_or(Date::MAX);
        2 * self.workdays_between(self.today, end)
    }

    /// The half-day `slot` (`>= 0`) falls on.
    pub fn half_day(&self, slot: i64) -> HalfDay {
        let mut remaining = slot.max(0) / 2;
        let mut day = self.today;
        loop {
            if self.is_workday(day) {
                if remaining == 0 {
                    break;
                }
                remaining -= 1;
            }
            day = day.tomorrow().unwrap_or(Date::MAX);
            if day == Date::MAX {
                break;
            }
        }
        let half = if slot % 2 == 0 { Half::Am } else { Half::Pm };
        HalfDay { date: day, half }
    }

    /// The slot of a half-day: its date's first slot, plus one for the afternoon of a working
    /// day.
    pub fn slot_of(&self, at: HalfDay) -> i64 {
        let base = self.slot_at(at.date);
        if at.half == Half::Pm && self.is_workday(at.date) {
            base + 1
        } else {
            base
        }
    }

    /// The local date of `ts`.
    pub fn local_date(&self, ts: Timestamp) -> Date {
        self.local(ts).0
    }

    /// The half-day `ts` falls in: its local date, afternoon from 12:00 local time.
    pub fn local_half_day(&self, ts: Timestamp) -> HalfDay {
        let (date, time) = self.local(ts);
        let half = if time >= Time::constant(12, 0, 0, 0) {
            Half::Pm
        } else {
            Half::Am
        };
        HalfDay { date, half }
    }

    fn local(&self, ts: Timestamp) -> (Date, Time) {
        let t =
            jiff::Timestamp::from_millisecond(ts.as_millis()).unwrap_or(if ts.as_millis() < 0 {
                jiff::Timestamp::MIN
            } else {
                jiff::Timestamp::MAX
            });
        let local = t.to_zoned_datetime(self.time_zone.clone()).datetime();
        (local.date(), local.time())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn weekdays() -> Calendar {
        // 2027-01-04 is a Monday.
        Calendar::new(
            date(2027, 1, 4),
            &taskr_model::Planning::default().workdays,
            TimeZone::UTC,
        )
    }

    #[test]
    fn slots_skip_weekends() {
        let cal = weekdays();
        assert_eq!(cal.slot_at(date(2027, 1, 4)), 0);
        assert_eq!(cal.slot_at(date(2027, 1, 8)), 8); // Friday
        assert_eq!(cal.slot_at(date(2027, 1, 9)), 10); // Saturday: Monday's slot
        assert_eq!(cal.slot_at(date(2027, 1, 11)), 10); // Monday
        assert_eq!(cal.end_of(date(2027, 1, 4)), 2);
        assert_eq!(cal.end_of(date(2027, 1, 9)), 10);
        assert_eq!(cal.slots_in_days(7), 10);
        assert_eq!(cal.slots_in_days(14), 20);
    }

    #[test]
    fn the_past_is_negative() {
        let cal = weekdays();
        assert_eq!(cal.slot_at(date(2027, 1, 1)), -2); // Friday before
        assert_eq!(cal.end_of(date(2027, 1, 1)), 0);
        assert_eq!(cal.end_of(date(2026, 12, 31)), -2);
    }

    #[test]
    fn half_days_round_trip() {
        let cal = weekdays();
        for slot in 0..40 {
            let hd = cal.half_day(slot);
            assert!(cal.is_workday(hd.date));
            assert_eq!(cal.slot_of(hd), slot, "{hd}");
        }
        assert_eq!(
            cal.half_day(11),
            HalfDay {
                date: date(2027, 1, 11),
                half: Half::Pm
            }
        );
    }

    #[test]
    fn a_weekend_today_starts_on_monday() {
        let cal = Calendar::new(
            date(2027, 1, 2),
            &taskr_model::Planning::default().workdays,
            TimeZone::UTC,
        );
        assert_eq!(cal.half_day(0).date, date(2027, 1, 4));
        assert_eq!(cal.slot_at(date(2027, 1, 4)), 0);
    }

    #[test]
    fn timestamps_read_as_local_half_days() {
        let cal = weekdays();
        // 2027-01-05T13:00:00Z
        let ts = Timestamp(1_799_154_000_000);
        assert_eq!(
            cal.local_half_day(ts),
            HalfDay {
                date: date(2027, 1, 5),
                half: Half::Pm
            }
        );
    }
}
