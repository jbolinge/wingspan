//! The one rule-based fact the domain needs about the exchange calendar:
//! **when a PM-settled option stops being exposed to the market**.
//!
//! SPXW and XSP settle on the closing print — 16:00 ET on a regular day, and
//! 13:00 ET on the three early-close days the US equity market keeps every
//! year:
//!
//! * the day after Thanksgiving (the Friday after the fourth Thursday of
//!   November);
//! * December 24, when it falls Monday-Thursday (a Friday December 24 is the
//!   observed Christmas holiday, so the market is shut, not shortened);
//! * July 3, when it and July 4 are both weekdays (a Friday July 3 is the
//!   observed Independence Day holiday).
//!
//! Rule-based on purpose: there is no year list here to rot. This decides
//! only the *instant* of a PM settlement — settlement **type** still comes
//! from OPRA codes and order tokens, never from the calendar.
//! [`OptionContract::expiry_instant`](crate::contract::OptionContract::expiry_instant),
//! the risk graph's expiration-line instant and the market-data session clock
//! all read [`close_time`], so there is one source of truth.
//!
//! # Full-day holidays: for time travel only
//!
//! [`is_holiday`], [`is_trading_day`], [`previous_trading_day`],
//! [`next_trading_day`] and [`open_instant`] are a port of the SPA's
//! `web/src/lib/tradingDays.ts` (the T+60 shortcut's calendar), tested with the
//! same vectors so the two can never drift. They exist for **time travel** —
//! which past sessions the date picker offers and where the step buttons
//! land ([`crate::timeline`]) — and for nothing else: the live market-data
//! session clock keeps its own `MarketCalendar`, and pricing never asks
//! whether a day was a holiday.

use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::America::New_York;
use chrono_tz::Tz;

/// The market's calendar date at `at`: the date in New York, where every
/// SPX/XSP expiry instant is set. What "today" means for DIT, DTE and "is
/// this leg expired" — a leg expiring today stays open until New York's
/// midnight, not UTC's.
#[must_use]
pub fn market_date(at: DateTime<Utc>) -> NaiveDate {
    at.with_timezone(&New_York).date_naive()
}

/// The regular close, America/New_York.
#[must_use]
pub fn regular_close() -> NaiveTime {
    NaiveTime::from_hms_opt(16, 0, 0).expect("16:00 is a valid time")
}

/// The early close, America/New_York.
#[must_use]
pub fn early_close() -> NaiveTime {
    NaiveTime::from_hms_opt(13, 0, 0).expect("13:00 is a valid time")
}

/// The AM settlement instant's wall-clock time (the open), America/New_York.
#[must_use]
pub fn am_settlement() -> NaiveTime {
    NaiveTime::from_hms_opt(9, 30, 0).expect("09:30 is a valid time")
}

/// Whether `date` is a 13:00 ET early-close day under the rules above.
#[must_use]
pub fn is_early_close(date: NaiveDate) -> bool {
    let weekday = date.weekday();
    let mon_to_thu = matches!(
        weekday,
        Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu
    );
    match (date.month(), date.day()) {
        // The fourth Thursday of November falls on the 22nd-28th, so the
        // Friday after it on the 23rd-29th.
        (11, 23..=29) => weekday == Weekday::Fri,
        // Dec 24 Mon-Thu; Jul 3 Mon-Thu (then Jul 4 is Tue-Fri, a weekday).
        (12, 24) | (7, 3) => mon_to_thu,
        _ => false,
    }
}

/// The closing time of `date`'s session, America/New_York.
#[must_use]
pub fn close_time(date: NaiveDate) -> NaiveTime {
    if is_early_close(date) {
        early_close()
    } else {
        regular_close()
    }
}

/// The closing instant of `date`'s session — the PM settlement instant.
#[must_use]
pub fn close_instant(date: NaiveDate) -> DateTime<Tz> {
    New_York
        .from_local_datetime(&date.and_time(close_time(date)))
        .single()
        .expect("13:00 and 16:00 ET are never ambiguous")
}

/// The regular open, America/New_York: 09:30, every trading day (there are
/// no late opens).
#[must_use]
pub fn open_time() -> NaiveTime {
    am_settlement()
}

/// The opening instant of `date`'s session (09:30 New York). Says nothing
/// about whether `date` traded — ask [`is_trading_day`].
#[must_use]
pub fn open_instant(date: NaiveDate) -> DateTime<Tz> {
    New_York
        .from_local_datetime(&date.and_time(open_time()))
        .single()
        .expect("09:30 ET is never ambiguous")
}

/// `n` days after (or, negative, before) `date`, saturating at chrono's
/// range instead of panicking.
fn shift(date: NaiveDate, n: i64) -> NaiveDate {
    let days = Days::new(n.unsigned_abs());
    if n >= 0 {
        date.checked_add_days(days).unwrap_or(date)
    } else {
        date.checked_sub_days(days).unwrap_or(date)
    }
}

/// The `n`th (1-based) `weekday` of `month`; `n = -1` for the last one.
fn nth_weekday(year: i32, month: u32, weekday: Weekday, n: i32) -> Option<NaiveDate> {
    if n > 0 {
        let first = NaiveDate::from_ymd_opt(year, month, 1)?;
        let offset = (7 + i64::from(weekday.num_days_from_sunday())
            - i64::from(first.weekday().num_days_from_sunday()))
            % 7;
        Some(shift(first, offset + i64::from(n - 1) * 7))
    } else {
        let (next_year, next_month) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        let last = shift(NaiveDate::from_ymd_opt(next_year, next_month, 1)?, -1);
        let back = (7 + i64::from(last.weekday().num_days_from_sunday())
            - i64::from(weekday.num_days_from_sunday()))
            % 7;
        Some(shift(last, -back))
    }
}

/// A fixed-date holiday as the exchange observes it: a Saturday moves to the
/// Friday before (unless `friday_before` is false — New Year's Day), a Sunday
/// to the Monday after.
fn observed(year: i32, month: u32, day: u32, friday_before: bool) -> Option<NaiveDate> {
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    match date.weekday() {
        Weekday::Sat => friday_before.then(|| shift(date, -1)),
        Weekday::Sun => Some(shift(date, 1)),
        _ => Some(date),
    }
}

/// Western Easter Sunday (the Meeus/Jones/Butcher algorithm, as the SPA has it).
fn easter(year: i32) -> Option<NaiveDate> {
    let a = year.rem_euclid(19);
    let b = year.div_euclid(100);
    let c = year.rem_euclid(100);
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15).rem_euclid(30);
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k).rem_euclid(7);
    let m = (a + 11 * h + 22 * l) / 451;
    let month = (h + l - 7 * m + 114) / 31;
    let day = (h + l - 7 * m + 114) % 31 + 1;
    NaiveDate::from_ymd_opt(year, u32::try_from(month).ok()?, u32::try_from(day).ok()?)
}

/// Every NYSE full-day closure of `year`, as observed, in calendar order:
/// New Year's Day (a Saturday one is not observed on December 31), Martin
/// Luther King Jr. Day (third Monday of January), Presidents' Day (third
/// Monday of February), Good Friday, Memorial Day (last Monday of May),
/// Juneteenth, Independence Day, Labor Day (first Monday of September),
/// Thanksgiving (fourth Thursday of November) and Christmas.
#[must_use]
pub fn market_holidays(year: i32) -> Vec<NaiveDate> {
    [
        observed(year, 1, 1, false),
        nth_weekday(year, 1, Weekday::Mon, 3),
        nth_weekday(year, 2, Weekday::Mon, 3),
        easter(year).map(|e| shift(e, -2)),
        nth_weekday(year, 5, Weekday::Mon, -1),
        observed(year, 6, 19, true),
        observed(year, 7, 4, true),
        nth_weekday(year, 9, Weekday::Mon, 1),
        nth_weekday(year, 11, Weekday::Thu, 4),
        observed(year, 12, 25, true),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Whether the market was shut all day on `date` for a holiday (weekends are
/// not holidays; see [`is_trading_day`]).
#[must_use]
pub fn is_holiday(date: NaiveDate) -> bool {
    market_holidays(date.year()).contains(&date)
}

/// A weekday that is not a market holiday.
#[must_use]
pub fn is_trading_day(date: NaiveDate) -> bool {
    !matches!(date.weekday(), Weekday::Sat | Weekday::Sun) && !is_holiday(date)
}

/// The last trading day strictly before `date`. A trading day is never more
/// than four calendar days from the next, so the search is bounded; the
/// bound only matters at chrono's range limits, where `date` comes back.
#[must_use]
pub fn previous_trading_day(date: NaiveDate) -> NaiveDate {
    (1..=10)
        .map(|n| shift(date, -n))
        .find(|d| *d != date && is_trading_day(*d))
        .unwrap_or(date)
}

/// The first trading day strictly after `date`. See [`previous_trading_day`].
#[must_use]
pub fn next_trading_day(date: NaiveDate) -> NaiveDate {
    (1..=10)
        .map(|n| shift(date, n))
        .find(|d| *d != date && is_trading_day(*d))
        .unwrap_or(date)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn the_three_early_closes_follow_their_rules() {
        // Day after Thanksgiving.
        assert!(is_early_close(d(2026, 11, 27)));
        assert!(is_early_close(d(2027, 11, 26)));
        assert!(is_early_close(d(2025, 11, 28)));
        assert!(!is_early_close(d(2026, 11, 26)), "Thanksgiving itself");
        assert!(!is_early_close(d(2026, 11, 20)));
        // Dec 24 on a weekday that is not the observed holiday.
        assert!(is_early_close(d(2026, 12, 24)), "Thursday");
        assert!(is_early_close(d(2025, 12, 24)), "Wednesday");
        assert!(!is_early_close(d(2027, 12, 24)), "Friday: the holiday");
        assert!(!is_early_close(d(2022, 12, 24)), "Saturday");
        // Jul 3 when it and Jul 4 are weekdays.
        assert!(is_early_close(d(2025, 7, 3)), "Thursday");
        assert!(is_early_close(d(2029, 7, 3)), "Tuesday");
        assert!(!is_early_close(d(2026, 7, 3)), "Friday: the holiday");
        assert!(!is_early_close(d(2027, 7, 3)), "Saturday");
        // An ordinary monthly expiry.
        assert!(!is_early_close(d(2026, 12, 18)));
    }

    #[test]
    fn close_instant_is_one_pm_on_an_early_close_and_four_otherwise() {
        let hm = |date| close_instant(date).format("%H:%M").to_string();
        assert_eq!(hm(d(2026, 11, 27)), "13:00");
        assert_eq!(hm(d(2026, 12, 24)), "13:00");
        assert_eq!(hm(d(2026, 12, 18)), "16:00");
        assert_eq!(close_time(d(2026, 8, 31)), regular_close());
    }

    /// The same vectors as `web/src/lib/tradingDays.test.ts`: if one side
    /// changes a rule, the other's test is the one that says so.
    #[test]
    fn the_ten_nyse_closures_match_the_spa_calendar() {
        let iso =
            |v: Vec<NaiveDate>| -> Vec<String> { v.iter().map(ToString::to_string).collect() };
        assert_eq!(
            iso(market_holidays(2026)),
            [
                "2026-01-01",
                "2026-01-19",
                "2026-02-16",
                "2026-04-03",
                "2026-05-25",
                "2026-06-19",
                "2026-07-03",
                "2026-09-07",
                "2026-11-26",
                "2026-12-25",
            ]
        );
        assert_eq!(
            iso(market_holidays(2027)),
            [
                "2027-01-01",
                "2027-01-18",
                "2027-02-15",
                "2027-03-26",
                "2027-05-31",
                "2027-06-18",
                "2027-07-05",
                "2027-09-06",
                "2027-11-25",
                "2027-12-24",
            ]
        );
    }

    #[test]
    fn a_saturday_new_years_day_is_not_observed_on_the_friday_before() {
        assert_eq!(market_holidays(2028)[0], d(2028, 1, 17));
        assert!(is_trading_day(d(2027, 12, 31)));
        assert_eq!(market_holidays(2023)[0], d(2023, 1, 2), "Sunday: Monday");
    }

    #[test]
    fn weekends_and_holidays_are_not_trading_days() {
        assert!(is_trading_day(d(2026, 10, 30)));
        assert!(!is_trading_day(d(2026, 10, 31)));
        assert!(!is_trading_day(d(2026, 11, 1)));
        assert!(!is_trading_day(d(2026, 11, 26)));
        assert!(is_trading_day(d(2026, 11, 27)));
        assert!(is_holiday(d(2026, 11, 26)));
        assert!(!is_holiday(d(2026, 10, 31)), "a weekend is not a holiday");
    }

    #[test]
    fn neighbouring_trading_days_skip_weekends_and_holidays() {
        // Friday Sep 4 -> Labor Day Monday Sep 7 -> Tuesday Sep 8.
        assert_eq!(next_trading_day(d(2026, 9, 4)), d(2026, 9, 8));
        assert_eq!(previous_trading_day(d(2026, 9, 8)), d(2026, 9, 4));
        // Good Friday 2026-04-03.
        assert_eq!(previous_trading_day(d(2026, 4, 6)), d(2026, 4, 2));
        // Strictly before/after, from a non-trading day too.
        assert_eq!(next_trading_day(d(2026, 8, 31)), d(2026, 9, 1));
        assert_eq!(previous_trading_day(d(2026, 8, 30)), d(2026, 8, 28));
        // Christmas Friday 2026 and the New Year.
        assert_eq!(next_trading_day(d(2026, 12, 24)), d(2026, 12, 28));
        assert_eq!(next_trading_day(d(2026, 12, 31)), d(2027, 1, 4));
    }

    #[test]
    fn the_open_is_half_past_nine_new_york_in_either_dst_regime() {
        assert_eq!(
            open_instant(d(2026, 8, 31))
                .with_timezone(&Utc)
                .to_rfc3339(),
            "2026-08-31T13:30:00+00:00"
        );
        assert_eq!(
            open_instant(d(2026, 12, 14))
                .with_timezone(&Utc)
                .to_rfc3339(),
            "2026-12-14T14:30:00+00:00"
        );
    }
}
