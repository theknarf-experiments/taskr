//! A project's planning settings (design §15): how many tasks run at once, which days are
//! working days, and how far ahead to plan. Only the settings are stored; plans are computed.

use autosurgeon::{Hydrate, Reconcile};

use crate::Error;

/// The largest [`Planning::capacity`]: more parallel lanes than this is not a team's backlog.
pub const MAX_CAPACITY: u32 = 64;
/// The longest [`Planning::horizon_days`]: two years.
pub const MAX_HORIZON_DAYS: u32 = 730;

/// How a project's work is planned. A project without settings uses [`Planning::default`].
#[derive(Debug, Clone, PartialEq, Eq, Reconcile, Hydrate)]
pub struct Planning {
    /// How many tasks can be worked on at the same time (one shared pool, not per assignee).
    pub capacity: u32,
    /// The working days of the week, in week order (Monday first), without repeats.
    pub workdays: Vec<Weekday>,
    /// How many calendar days ahead, from today, the planner places tasks.
    pub horizon_days: u32,
}

impl Default for Planning {
    /// One task at a time, Monday to Friday, 60 days ahead.
    fn default() -> Self {
        Self {
            capacity: 1,
            workdays: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
            horizon_days: 60,
        }
    }
}

impl Planning {
    /// Check the ranges: capacity `1..=`[`MAX_CAPACITY`], at least one workday, horizon
    /// `1..=`[`MAX_HORIZON_DAYS`]. Workdays are sorted and deduplicated rather than refused.
    pub fn normalized(mut self) -> Result<Self, Error> {
        if !(1..=MAX_CAPACITY).contains(&self.capacity) {
            return Err(Error::InvalidPlanning(format!(
                "capacity must be 1 to {MAX_CAPACITY}, not {}",
                self.capacity
            )));
        }
        if !(1..=MAX_HORIZON_DAYS).contains(&self.horizon_days) {
            return Err(Error::InvalidPlanning(format!(
                "horizon must be 1 to {MAX_HORIZON_DAYS} days, not {}",
                self.horizon_days
            )));
        }
        self.workdays.sort();
        self.workdays.dedup();
        if self.workdays.is_empty() {
            return Err(Error::InvalidPlanning(
                "at least one workday is needed".to_owned(),
            ));
        }
        Ok(self)
    }
}

/// A day of the week, stored as its lowercase three-letter name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Reconcile, Hydrate)]
pub enum Weekday {
    #[autosurgeon(rename = "mon")]
    Mon,
    #[autosurgeon(rename = "tue")]
    Tue,
    #[autosurgeon(rename = "wed")]
    Wed,
    #[autosurgeon(rename = "thu")]
    Thu,
    #[autosurgeon(rename = "fri")]
    Fri,
    #[autosurgeon(rename = "sat")]
    Sat,
    #[autosurgeon(rename = "sun")]
    Sun,
}

impl Weekday {
    /// Monday to Sunday.
    pub const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];

    /// `mon`, `tue`, …: the stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Weekday::Mon => "mon",
            Weekday::Tue => "tue",
            Weekday::Wed => "wed",
            Weekday::Thu => "thu",
            Weekday::Fri => "fri",
            Weekday::Sat => "sat",
            Weekday::Sun => "sun",
        }
    }

    /// Days since Monday (Monday = 0).
    pub fn index(self) -> u8 {
        self as u8
    }
}

impl std::fmt::Display for Weekday {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Weekday {
    type Err = Error;

    /// The three-letter name or the full English name, any case.
    fn from_str(s: &str) -> Result<Self, Error> {
        let lower = s.trim().to_ascii_lowercase();
        Weekday::ALL
            .into_iter()
            .find(|d| {
                let full = match d {
                    Weekday::Mon => "monday",
                    Weekday::Tue => "tuesday",
                    Weekday::Wed => "wednesday",
                    Weekday::Thu => "thursday",
                    Weekday::Fri => "friday",
                    Weekday::Sat => "saturday",
                    Weekday::Sun => "sunday",
                };
                lower == d.as_str() || lower == full
            })
            .ok_or_else(|| Error::InvalidPlanning(format!("unknown weekday `{}`", s.trim())))
    }
}
