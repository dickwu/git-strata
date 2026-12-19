//! Local cutoff time (§4.10) and the clock the engine runs on.
//!
//! A step under a cutoff may start only while the local hour and minute are
//! before the cutoff, and only on the run's `day_anchor`: the local date of
//! the latest `flow run` or `flow resume`. Local time comes from
//! `localtime_r` in the system time zone; nothing does calendar arithmetic
//! across days, so a daylight saving change needs no special case.

use std::fmt;
use std::str::FromStr;
use std::thread;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use strata_types::{Code, StrataError};

use crate::{Flow, Reason, Result, Step, StepCutoff};

/// A broken-down local time, as far as the engine needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    /// 1–12.
    pub month: u8,
    /// 1–31.
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

impl LocalTime {
    pub fn date(&self) -> LocalDate {
        LocalDate {
            year: self.year,
            month: self.month,
            day: self.day,
        }
    }

    pub fn minutes(&self) -> u16 {
        u16::from(self.hour) * 60 + u16::from(self.minute)
    }
}

/// A local calendar date, written `YYYY-MM-DD` (the run's `day_anchor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl fmt::Display for LocalDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl FromStr for LocalDate {
    type Err = StrataError;

    fn from_str(text: &str) -> Result<Self> {
        let bad = || StrataError::new(Code::InvalidInput, "expected a local date YYYY-MM-DD");
        let bytes = text.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return Err(bad());
        }
        let number = |range: std::ops::Range<usize>| {
            let part = &text[range];
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            part.parse::<u16>().map_err(|_| bad())
        };
        let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return Err(bad());
        }
        Ok(Self {
            year: i32::from(year),
            month: month as u8,
            day: day as u8,
        })
    }
}

impl Serialize for LocalDate {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LocalDate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|_| serde::de::Error::custom("invalid local date"))
    }
}

/// Break `at` down in the system's local time zone with `localtime_r`.
pub fn local_time(at: SystemTime) -> Result<LocalTime> {
    let failed = || StrataError::new(Code::Unknown, "cannot read the local time");
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| failed())?
        .as_secs();
    let time = libc::time_t::try_from(secs).map_err(|_| failed())?;
    // SAFETY: an all-zero `tm` is a valid value of the plain C struct, and
    // localtime_r only writes into the buffer it is given.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers refer to live locals for the whole call.
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return Err(failed());
    }
    let field = |value: libc::c_int| u8::try_from(value).map_err(|_| failed());
    Ok(LocalTime {
        year: tm.tm_year.checked_add(1900).ok_or_else(failed)?,
        month: field(tm.tm_mon + 1)?,
        day: field(tm.tm_mday)?,
        hour: field(tm.tm_hour)?,
        minute: field(tm.tm_min)?,
    })
}

/// Wall time, local time and sleeping, injectable for tests.
pub trait Clock {
    fn now(&self) -> SystemTime;

    fn local(&self, at: SystemTime) -> Result<LocalTime> {
        local_time(at)
    }

    /// Used for retry delays, in slices of at most 100 ms so that an
    /// interrupt is noticed.
    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// The real clock and the system time zone.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// A validated `"HH:MM"` cutoff (F9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cutoff {
    hour: u8,
    minute: u8,
}

impl Cutoff {
    pub fn parse(text: &str) -> Option<Self> {
        let (hour, minute) = text.split_once(':')?;
        let two_digits = |s: &str| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit());
        if !two_digits(hour) || !two_digits(minute) {
            return None;
        }
        let (hour, minute) = (hour.parse().ok()?, minute.parse().ok()?);
        (hour < 24 && minute < 60).then_some(Self { hour, minute })
    }

    pub fn minutes(self) -> u16 {
        u16::from(self.hour) * 60 + u16::from(self.minute)
    }
}

impl fmt::Display for Cutoff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

/// The cutoff a step runs under: its own, none for `"cutoff": false`, or
/// else the flow's. A malformed value (static validation rejects it) is
/// `InvalidInput`, never silently "no cutoff".
pub fn step_cutoff(flow: &Flow, step: &Step) -> Result<Option<Cutoff>> {
    let text = match &step.cutoff {
        Some(StepCutoff::Disabled) => return Ok(None),
        Some(StepCutoff::At(text)) => text,
        None => match &flow.cutoff {
            Some(text) => text,
            None => return Ok(None),
        },
    };
    Cutoff::parse(text).map(Some).ok_or_else(|| {
        StrataError::new(Code::InvalidInput, "cutoff must be HH:MM")
            .with_detail(serde_json::json!({"reason": "flow_invalid", "rule": "F9"}))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CutoffCheck {
    /// The step may start.
    Open,
    /// Same day as the anchor, at or after the cutoff.
    Passed,
    /// The local date is no longer the anchor, whatever the time.
    DayRolled,
}

impl CutoffCheck {
    pub fn reason(self) -> Option<Reason> {
        match self {
            Self::Open => None,
            Self::Passed => Some(Reason::CutoffPassed),
            Self::DayRolled => Some(Reason::CutoffDayRolled),
        }
    }
}

/// §4.10: the date is checked first, so a step reached after midnight is
/// `DayRolled` even when it is also past the cutoff. "Before the cutoff" is
/// strict: at exactly `HH:MM` the cutoff has passed.
pub fn check_cutoff(cutoff: Cutoff, now: &LocalTime, day_anchor: LocalDate) -> CutoffCheck {
    if now.date() != day_anchor {
        CutoffCheck::DayRolled
    } else if now.minutes() >= cutoff.minutes() {
        CutoffCheck::Passed
    } else {
        CutoffCheck::Open
    }
}
