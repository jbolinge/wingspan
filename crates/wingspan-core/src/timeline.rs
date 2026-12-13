//! The time-travel grid: which instants the app may be "looking at", and
//! where each step button lands.
//!
//! Time travel lets the trader pick a past moment and treat it as now (the
//! OptionNet Explorer model). The moments on offer are the **session grid**:
//! every 15 minutes of a trading day's regular session, counted from the
//! 09:30 New York open, through the close (16:00, or 13:00 on an early-close
//! day) — both ends included. 15 minutes divides both session lengths (390
//! and 210 minutes), so the close is always on the grid.
//!
//! Everything is computed in America/New_York wall-clock time and converted
//! to UTC at the edges, so a DST week steps exactly like any other: 10:00 New
//! York is 14:00 UTC in August and 15:00 UTC in December, and "the same time
//! tomorrow" across a DST change is still the same New York time.
//!
//! Pure: no clock is read here. The caller says what "now" is and refuses
//! targets in the future itself — the grid has no idea what the present is.
//! The holiday calendar is [`crate::calendar`]'s rule-based one, which exists
//! for this module (live pricing never consults it).

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::America::New_York;

use crate::calendar::{
    close_time, is_trading_day, market_date, next_trading_day, open_time, previous_trading_day,
};

/// The grid spacing, in minutes.
pub const GRID_MINUTES: i64 = 15;

/// One trading day's regular session, both ends inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub date: NaiveDate,
    pub open: DateTime<Utc>,
    pub close: DateTime<Utc>,
}

/// A New York wall-clock moment as a UTC instant. The session's times
/// (09:30-16:00) are never inside a DST gap or overlap (those are at 02:00),
/// so `earliest()` always has an answer for them; the UTC reading is only a
/// no-panic fallback for a time outside the session.
fn ny(local: NaiveDateTime) -> DateTime<Utc> {
    New_York
        .from_local_datetime(&local)
        .earliest()
        .map_or_else(|| Utc.from_utc_datetime(&local), |t| t.with_timezone(&Utc))
}

/// The New York wall-clock reading of an instant.
fn local(at: DateTime<Utc>) -> NaiveDateTime {
    at.with_timezone(&New_York).naive_local()
}

/// The regular session of `date`, or `None` when the market did not open.
#[must_use]
pub fn session(date: NaiveDate) -> Option<Session> {
    is_trading_day(date).then(|| Session {
        date,
        open: ny(date.and_time(open_time())),
        close: ny(date.and_time(close_time(date))),
    })
}

/// `at` floored onto the grid of `s`, assuming `open <= at <= close`.
fn floor_in(s: &Session, at: DateTime<Utc>) -> DateTime<Utc> {
    let seconds = (at - s.open).num_seconds();
    let step = GRID_MINUTES * 60;
    s.open + Duration::seconds(seconds.div_euclid(step) * step)
}

/// The close of the last trading day strictly before `date`.
fn previous_close(date: NaiveDate) -> DateTime<Utc> {
    let prev = previous_trading_day(date);
    ny(prev.and_time(close_time(prev)))
}

/// The latest session grid instant at or before `at`: inside a trading day's
/// session it is `at` floored to the grid; after that day's close it is the
/// close; before the open, or on a day the market was shut, it is the
/// previous trading day's close.
///
/// This is how a free-form instant (the present, an RFC 3339 `at` from the
/// UI) becomes a moment the app can look at — never later than asked for, so
/// the anchor of the present is never in the future.
#[must_use]
pub fn anchor(at: DateTime<Utc>) -> DateTime<Utc> {
    let date = market_date(at);
    match session(date) {
        Some(s) if at < s.open => previous_close(date),
        Some(s) if at > s.close => s.close,
        Some(s) => floor_in(&s, at),
        None => previous_close(date),
    }
}

/// Whether `at` is itself a session grid instant.
#[must_use]
pub fn is_grid_instant(at: DateTime<Utc>) -> bool {
    anchor(at) == at
}

/// Step `minutes` (signed: +/-15, +/-60) from `from` along the sessions.
///
/// Forward: `from + minutes` when that is still at or before the day's close;
/// else the close itself, when `from` was not already there; else (from the
/// close) the next trading day's **open**. Backward mirrors it: at or after
/// the open; else the open; else (from the open) the previous trading day's
/// close. So a step never skips the close or the open — the two prints a
/// trader most wants to see — and never lands outside a session.
///
/// `from` is anchored first, so an off-grid instant (the present at 10:07)
/// steps from 10:00.
#[must_use]
pub fn step_minutes(from: DateTime<Utc>, minutes: i64) -> DateTime<Utc> {
    let from = anchor(from);
    let Some(s) = session(market_date(from)) else {
        // `anchor` only ever returns session instants; unreachable in
        // practice, and harmless if not.
        return from;
    };
    let y = from + Duration::minutes(minutes);
    if minutes >= 0 {
        if y <= s.close {
            y
        } else if from < s.close {
            s.close
        } else {
            let next = next_trading_day(s.date);
            ny(next.and_time(open_time()))
        }
    } else if y >= s.open {
        y
    } else if from > s.open {
        s.open
    } else {
        previous_close(s.date)
    }
}

/// `time` clamped into `date`'s session (which must exist) and floored to
/// the grid.
fn clamp_into(s: &Session, time: NaiveTime) -> DateTime<Utc> {
    let at = ny(s.date.and_time(time)).clamp(s.open, s.close);
    floor_in(s, at)
}

/// The same New York wall-clock time `days` trading days later (negative:
/// earlier), clamped into that day's session — 15:30 onto an early-close day
/// is 13:00.
///
/// `from` is anchored first. Days are trading days: one day back from a
/// Monday is the Friday before (or the Thursday, over Good Friday).
#[must_use]
pub fn step_days(from: DateTime<Utc>, days: i64) -> DateTime<Utc> {
    let from = anchor(from);
    let time = local(from).time();
    let mut date = market_date(from);
    for _ in 0..days.unsigned_abs() {
        date = if days > 0 {
            next_trading_day(date)
        } else {
            previous_trading_day(date)
        };
    }
    match session(date) {
        Some(s) => clamp_into(&s, time),
        None => from,
    }
}

/// The grid instant for a picked `date` and New York `time_of_day`: `None`
/// when the market did not open that day; otherwise the time clamped into
/// the session (before the open is the open, after the close is the close)
/// and floored to the grid.
#[must_use]
pub fn at_date(date: NaiveDate, time_of_day: NaiveTime) -> Option<DateTime<Utc>> {
    session(date).map(|s| clamp_into(&s, time_of_day))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    /// A New York wall-clock instant.
    fn t(y: i32, m: u32, day: u32, h: u32, min: u32) -> DateTime<Utc> {
        ny(d(y, m, day).and_hms_opt(h, min, 0).unwrap())
    }

    /// An instant read back in New York, for readable assertions.
    fn show(at: DateTime<Utc>) -> String {
        local(at).format("%Y-%m-%d %H:%M").to_string()
    }

    #[test]
    fn a_session_is_open_to_close_in_new_york_and_none_on_a_shut_day() {
        let s = session(d(2026, 8, 31)).unwrap();
        assert_eq!(s.open.to_rfc3339(), "2026-08-31T13:30:00+00:00");
        assert_eq!(s.close.to_rfc3339(), "2026-08-31T20:00:00+00:00");
        // Winter: EST.
        let w = session(d(2026, 12, 14)).unwrap();
        assert_eq!(w.open.to_rfc3339(), "2026-12-14T14:30:00+00:00");
        // Early close.
        assert_eq!(
            show(session(d(2026, 11, 27)).unwrap().close),
            "2026-11-27 13:00"
        );
        assert!(session(d(2026, 8, 30)).is_none(), "Sunday");
        assert!(session(d(2026, 9, 7)).is_none(), "Labor Day");
    }

    #[test]
    fn anchor_floors_inside_the_session() {
        assert_eq!(show(anchor(t(2026, 8, 31, 10, 7))), "2026-08-31 10:00");
        assert_eq!(show(anchor(t(2026, 8, 31, 9, 30))), "2026-08-31 09:30");
        assert_eq!(show(anchor(t(2026, 8, 31, 15, 59))), "2026-08-31 15:45");
        assert_eq!(show(anchor(t(2026, 8, 31, 16, 0))), "2026-08-31 16:00");
        // Seconds floor too.
        let odd = t(2026, 8, 31, 11, 14) + Duration::seconds(59);
        assert_eq!(show(anchor(odd)), "2026-08-31 11:00");
    }

    #[test]
    fn anchor_outside_the_session_is_a_close() {
        // After the close: that day's close.
        assert_eq!(show(anchor(t(2026, 8, 31, 18, 0))), "2026-08-31 16:00");
        // Before the open: the previous trading day's close (Friday).
        assert_eq!(show(anchor(t(2026, 8, 31, 9, 29))), "2026-08-28 16:00");
        // Weekend.
        assert_eq!(show(anchor(t(2026, 8, 30, 12, 0))), "2026-08-28 16:00");
        // Holiday (Labor Day) -> Friday before.
        assert_eq!(show(anchor(t(2026, 9, 7, 12, 0))), "2026-09-04 16:00");
        // After an early close: 13:00.
        assert_eq!(show(anchor(t(2026, 11, 27, 14, 0))), "2026-11-27 13:00");
        // The morning after Thanksgiving's early close.
        assert_eq!(show(anchor(t(2026, 11, 30, 8, 0))), "2026-11-27 13:00");
        // Late evening New York is already the next UTC day: still that
        // New York day's close.
        assert_eq!(show(anchor(t(2026, 8, 31, 23, 0))), "2026-08-31 16:00");
    }

    #[test]
    fn grid_instants_anchor_to_themselves() {
        assert!(is_grid_instant(t(2026, 8, 31, 9, 45)));
        assert!(is_grid_instant(t(2026, 8, 31, 16, 0)));
        assert!(!is_grid_instant(t(2026, 8, 31, 9, 50)));
        assert!(!is_grid_instant(t(2026, 8, 30, 12, 0)));
    }

    #[test]
    fn minute_steps_move_along_the_grid_inside_a_session() {
        let ten = t(2026, 8, 31, 10, 0);
        assert_eq!(show(step_minutes(ten, 15)), "2026-08-31 10:15");
        assert_eq!(show(step_minutes(ten, -15)), "2026-08-31 09:45");
        assert_eq!(show(step_minutes(ten, 60)), "2026-08-31 11:00");
        assert_eq!(show(step_minutes(ten, -60)), "2026-08-31 09:30");
        // Off-grid: anchored first (the present at 10:07).
        assert_eq!(
            show(step_minutes(t(2026, 8, 31, 10, 7), -15)),
            "2026-08-31 09:45"
        );
    }

    #[test]
    fn a_step_past_the_close_stops_at_it_and_the_next_goes_to_the_next_open() {
        let late = t(2026, 8, 31, 15, 30);
        assert_eq!(show(step_minutes(late, 60)), "2026-08-31 16:00");
        assert_eq!(show(step_minutes(late, 15)), "2026-08-31 15:45");
        let close = t(2026, 8, 31, 16, 0);
        assert_eq!(show(step_minutes(close, 15)), "2026-09-01 09:30");
        assert_eq!(show(step_minutes(close, 60)), "2026-09-01 09:30");
        // Friday close -> Labor Day skipped -> Tuesday open.
        assert_eq!(
            show(step_minutes(t(2026, 9, 4, 16, 0), 15)),
            "2026-09-08 09:30"
        );
    }

    #[test]
    fn a_step_before_the_open_stops_at_it_and_the_next_goes_to_the_previous_close() {
        let early = t(2026, 8, 31, 9, 45);
        assert_eq!(show(step_minutes(early, -60)), "2026-08-31 09:30");
        let open = t(2026, 8, 31, 9, 30);
        assert_eq!(show(step_minutes(open, -15)), "2026-08-28 16:00");
        assert_eq!(show(step_minutes(open, -60)), "2026-08-28 16:00");
        // Monday after Thanksgiving's early close.
        assert_eq!(
            show(step_minutes(t(2026, 11, 30, 9, 30), -15)),
            "2026-11-27 13:00"
        );
    }

    #[test]
    fn early_close_days_end_at_one() {
        let s = t(2026, 11, 27, 12, 30);
        assert_eq!(show(step_minutes(s, 60)), "2026-11-27 13:00");
        assert_eq!(
            show(step_minutes(t(2026, 11, 27, 13, 0), 15)),
            "2026-11-30 09:30"
        );
    }

    #[test]
    fn day_steps_keep_the_new_york_time_on_the_neighbouring_trading_day() {
        let ten = t(2026, 8, 31, 10, 0);
        assert_eq!(show(step_days(ten, -1)), "2026-08-28 10:00");
        assert_eq!(show(step_days(ten, 1)), "2026-09-01 10:00");
        assert_eq!(
            show(step_days(t(2026, 9, 4, 11, 15), 1)),
            "2026-09-08 11:15"
        );
        assert_eq!(
            show(step_days(t(2026, 9, 8, 11, 15), -1)),
            "2026-09-04 11:15"
        );
        // Onto an early close: clamped to 13:00.
        assert_eq!(
            show(step_days(t(2026, 11, 25, 15, 30), 1)),
            "2026-11-27 13:00"
        );
        // Off an early close: the time is kept.
        assert_eq!(
            show(step_days(t(2026, 11, 27, 13, 0), 1)),
            "2026-11-30 13:00"
        );
        // Over Good Friday.
        assert_eq!(
            show(step_days(t(2026, 4, 6, 10, 0), -1)),
            "2026-04-02 10:00"
        );
    }

    #[test]
    fn dst_weeks_step_in_new_york_time() {
        // 2026 DST starts Sunday March 8 and ends Sunday November 1.
        let fri = t(2026, 3, 6, 10, 0);
        assert_eq!(fri.to_rfc3339(), "2026-03-06T15:00:00+00:00");
        let mon = step_days(fri, 1);
        assert_eq!(show(mon), "2026-03-09 10:00");
        assert_eq!(mon.to_rfc3339(), "2026-03-09T14:00:00+00:00");
        assert_eq!(
            show(step_minutes(t(2026, 3, 6, 16, 0), 15)),
            "2026-03-09 09:30"
        );
        assert_eq!(
            show(step_days(t(2026, 11, 2, 9, 30), -1)),
            "2026-10-30 09:30"
        );
        assert_eq!(
            show(step_minutes(t(2026, 11, 2, 9, 30), -15)),
            "2026-10-30 16:00"
        );
        assert_eq!(show(anchor(t(2026, 11, 2, 9, 40))), "2026-11-02 09:30");
    }

    #[test]
    fn a_picked_date_clamps_into_its_session_and_floors_to_the_grid() {
        let at = |date, h, m| at_date(date, NaiveTime::from_hms_opt(h, m, 0).unwrap()).map(show);
        assert_eq!(
            at(d(2026, 8, 25), 11, 0).as_deref(),
            Some("2026-08-25 11:00")
        );
        assert_eq!(
            at(d(2026, 8, 25), 11, 7).as_deref(),
            Some("2026-08-25 11:00")
        );
        assert_eq!(
            at(d(2026, 8, 25), 7, 0).as_deref(),
            Some("2026-08-25 09:30")
        );
        assert_eq!(
            at(d(2026, 8, 25), 20, 0).as_deref(),
            Some("2026-08-25 16:00")
        );
        assert_eq!(
            at(d(2026, 11, 27), 15, 0).as_deref(),
            Some("2026-11-27 13:00")
        );
        assert_eq!(at(d(2026, 8, 29), 11, 0), None, "Saturday");
        assert_eq!(at(d(2026, 7, 3), 11, 0), None, "observed Independence Day");
    }
}
