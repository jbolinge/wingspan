//! Wall clock and market calendar.
//!
//! Both exist so that everything downstream is testable: a [`FixedClock`]
//! makes the fixture surface, the cache age and the refresh cadence
//! deterministic, and [`MarketCalendar`] decides whether the spot we just
//! fetched is a live print or yesterday's close — which is the difference
//! between an honest status banner and a lying one.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;

/// Where "now" comes from.
pub trait Clock: fmt::Debug + Send + Sync {
    /// The instant everything is *valued* at: the present, or — under
    /// [`TravelClock`] — the past moment the user travelled to.
    fn now(&self) -> DateTime<Utc>;

    /// The real present, whatever [`Clock::now`] has been pinned to.
    ///
    /// Only a [`TravelClock`] tells the two apart; every other clock is its
    /// own present. Anything that measures *elapsed* time against the world
    /// — the refresh loop's suspend detection, a token's expiry, a request
    /// budget — reads this, because a travelled `now` never moves and would
    /// make a resume from suspend look like no time had passed at all.
    fn wall(&self) -> DateTime<Utc> {
        self.now()
    }
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A clock pinned to one instant — every test in this crate uses one.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

/// A clock that can be pinned to a past instant — time travel.
///
/// `now()` is the pinned instant while one is set and the base clock's
/// otherwise; `wall()` is always the base clock's. The app wraps its base
/// clock (the system clock, or the demo's pinned present) in one of these and
/// hands it to everything that *values* — the fallback chain, the market
/// service, the cache and statement rungs — so pinning it is the single act
/// that makes "the current time" mean the selected one everywhere at once.
/// The network clients get the base clock instead: a token's expiry or a
/// request budget measured against a pinned past would never run out.
///
/// Lock-free ([`arc_swap`]): `now()` is read on every quote and every DTE.
#[derive(Debug)]
pub struct TravelClock {
    base: Arc<dyn Clock>,
    pinned: ArcSwapOption<DateTime<Utc>>,
}

impl TravelClock {
    /// Unpinned: indistinguishable from `base` until [`TravelClock::pin`].
    #[must_use]
    pub fn new(base: Arc<dyn Clock>) -> Self {
        Self {
            base,
            pinned: ArcSwapOption::empty(),
        }
    }

    /// The clock this one travels away from — "the present".
    #[must_use]
    pub fn base(&self) -> &Arc<dyn Clock> {
        &self.base
    }

    /// The instant `now()` is pinned to, or `None` when live.
    #[must_use]
    pub fn pinned(&self) -> Option<DateTime<Utc>> {
        self.pinned.load().as_deref().copied()
    }

    /// Pin `now()` to `at`, or (`None`) let it follow the base clock again.
    pub fn pin(&self, at: Option<DateTime<Utc>>) {
        self.pinned.store(at.map(Arc::new));
    }
}

impl Clock for TravelClock {
    fn now(&self) -> DateTime<Utc> {
        self.pinned().unwrap_or_else(|| self.base.now())
    }

    fn wall(&self) -> DateTime<Utc> {
        self.base.wall()
    }
}

/// The shared handle providers hold.
#[must_use]
pub fn system_clock() -> Arc<dyn Clock> {
    Arc::new(SystemClock)
}

/// Which part of the session we are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    /// Regular trading hours.
    Open,
    /// A trading day, before the open.
    PreMarket,
    /// A trading day, after the close.
    AfterHours,
    Weekend,
    Holiday,
}

impl Session {
    #[must_use]
    pub fn is_open(self) -> bool {
        matches!(self, Session::Open)
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Session::Open => "open",
            Session::PreMarket => "pre-market",
            Session::AfterHours => "after hours",
            Session::Weekend => "weekend",
            Session::Holiday => "holiday",
        }
    }
}

/// Regular trading hours for the underlying's exchange.
///
/// Holidays are a `BTreeSet` the caller can fill (the extension point — we
/// deliberately do not hard-code an exchange calendar that would silently rot;
/// an empty set simply means a holiday looks like a very quiet session, which
/// costs nothing but a few wasted quote requests).
#[derive(Debug, Clone)]
pub struct MarketCalendar {
    pub tz: Tz,
    pub open: NaiveTime,
    pub close: NaiveTime,
    pub holidays: BTreeSet<NaiveDate>,
}

impl Default for MarketCalendar {
    fn default() -> Self {
        Self {
            tz: chrono_tz::America::New_York,
            open: NaiveTime::from_hms_opt(9, 30, 0).unwrap(),
            close: NaiveTime::from_hms_opt(16, 0, 0).unwrap(),
            holidays: BTreeSet::new(),
        }
    }
}

impl MarketCalendar {
    #[must_use]
    pub fn session(&self, at: DateTime<Utc>) -> Session {
        let local = at.with_timezone(&self.tz);
        let date = local.date_naive();
        if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
            return Session::Weekend;
        }
        if self.holidays.contains(&date) {
            return Session::Holiday;
        }
        let time = local.time();
        if time < self.open {
            Session::PreMarket
        } else if time >= self.close_on(date) {
            Session::AfterHours
        } else {
            Session::Open
        }
    }

    #[must_use]
    pub fn is_open(&self, at: DateTime<Utc>) -> bool {
        self.session(at).is_open()
    }

    /// The most recent date whose session has already closed.
    #[must_use]
    pub fn prior_close_date(&self, at: DateTime<Utc>) -> Option<NaiveDate> {
        let local = at.with_timezone(&self.tz);
        let mut date = local.date_naive();
        // Today only counts once today's close has passed.
        if self.session(at) != Session::AfterHours {
            date = date.pred_opt()?;
        }
        for _ in 0..14 {
            if !matches!(date.weekday(), Weekday::Sat | Weekday::Sun)
                && !self.holidays.contains(&date)
            {
                return Some(date);
            }
            date = date.pred_opt()?;
        }
        None
    }

    /// The user-facing sentence that rides on the snapshot when the market is
    /// shut, so the banner never implies a live print.
    #[must_use]
    pub fn closed_reason(&self, at: DateTime<Utc>) -> Option<String> {
        let session = self.session(at);
        if session.is_open() {
            return None;
        }
        let close = self
            .prior_close_date(at)
            .map_or_else(|| "the prior session".to_string(), |d| d.to_string());
        Some(format!(
            "market closed ({}) — spot is the {close} close",
            session.label()
        ))
    }

    /// Refresh cadence: fast in the session, slow outside it.
    #[must_use]
    pub fn refresh_interval(
        &self,
        at: DateTime<Utc>,
        open: Duration,
        closed: Duration,
    ) -> Duration {
        if self.is_open(at) {
            open
        } else {
            closed
        }
    }

    /// The time `date`'s session closes: [`Self::close`], brought forward
    /// to 13:00 on an early-close day. The early-close rule is
    /// [`wingspan_core::calendar`]'s — the same one PM settlement uses — so
    /// the session clock and the settlement instants never disagree.
    #[must_use]
    pub fn close_on(&self, date: NaiveDate) -> NaiveTime {
        if wingspan_core::calendar::is_early_close(date) {
            self.close.min(wingspan_core::calendar::early_close())
        } else {
            self.close
        }
    }

    /// The instant a session closes, in UTC — the `as_of` stamped on
    /// statement-derived quotes. Early-close aware (see [`Self::close_on`]).
    #[must_use]
    pub fn close_instant(&self, date: NaiveDate) -> DateTime<Utc> {
        let close = self.close_on(date);
        self.tz
            .from_local_datetime(&date.and_time(close))
            .single()
            .map_or_else(
                || {
                    DateTime::<Utc>::from_naive_utc_and_offset(
                        date.and_time(close) + chrono::Duration::hours(4),
                        Utc,
                    )
                },
                |dt| dt.with_timezone(&Utc),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ny(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        chrono_tz::America::New_York
            .with_ymd_and_hms(y, m, d, h, mi, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn sessions_split_the_day() {
        let cal = MarketCalendar::default();
        assert_eq!(cal.session(ny(2026, 8, 31, 9, 0)), Session::PreMarket);
        assert_eq!(cal.session(ny(2026, 8, 31, 9, 30)), Session::Open);
        assert_eq!(cal.session(ny(2026, 8, 31, 15, 59)), Session::Open);
        assert_eq!(cal.session(ny(2026, 8, 31, 16, 0)), Session::AfterHours);
        assert_eq!(cal.session(ny(2026, 8, 30, 12, 0)), Session::Weekend);
    }

    #[test]
    fn holidays_are_an_extension_point() {
        let mut cal = MarketCalendar::default();
        cal.holidays
            .insert(NaiveDate::from_ymd_opt(2026, 9, 7).unwrap());
        assert_eq!(cal.session(ny(2026, 9, 7, 12, 0)), Session::Holiday);
        assert!(!cal.is_open(ny(2026, 9, 7, 12, 0)));
    }

    #[test]
    fn prior_close_skips_the_weekend_and_names_itself() {
        let cal = MarketCalendar::default();
        // Monday pre-market -> Friday's close.
        assert_eq!(
            cal.prior_close_date(ny(2026, 8, 31, 8, 0)),
            NaiveDate::from_ymd_opt(2026, 8, 28)
        );
        // Monday after the close -> today.
        assert_eq!(
            cal.prior_close_date(ny(2026, 8, 31, 18, 0)),
            NaiveDate::from_ymd_opt(2026, 8, 31)
        );
        let reason = cal.closed_reason(ny(2026, 8, 31, 8, 0)).unwrap();
        assert!(reason.contains("pre-market"), "{reason}");
        assert!(reason.contains("2026-08-28"), "{reason}");
        assert!(cal.closed_reason(ny(2026, 8, 31, 12, 0)).is_none());
    }

    #[test]
    fn refresh_is_fast_only_in_the_session() {
        let cal = MarketCalendar::default();
        let (fast, slow) = (Duration::from_secs(15), Duration::from_secs(300));
        assert_eq!(
            cal.refresh_interval(ny(2026, 8, 31, 12, 0), fast, slow),
            fast
        );
        assert_eq!(
            cal.refresh_interval(ny(2026, 8, 31, 20, 0), fast, slow),
            slow
        );
    }

    #[test]
    fn early_closes_end_the_session_at_one() {
        let cal = MarketCalendar::default();
        let friday = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        assert_eq!(
            cal.close_instant(friday).to_rfc3339(),
            "2026-11-27T18:00:00+00:00"
        );
        assert_eq!(cal.session(ny(2026, 11, 27, 12, 59)), Session::Open);
        assert_eq!(cal.session(ny(2026, 11, 27, 13, 0)), Session::AfterHours);
        assert_eq!(cal.session(ny(2026, 12, 24, 14, 0)), Session::AfterHours);
        // An ordinary Friday keeps the regular close.
        assert_eq!(cal.session(ny(2026, 12, 18, 14, 0)), Session::Open);
        // Today's close counts once 13:00 has passed.
        assert_eq!(cal.prior_close_date(ny(2026, 11, 27, 14, 0)), Some(friday));
    }

    #[test]
    fn a_travel_clock_pins_now_but_never_the_wall() {
        let present = ny(2026, 8, 31, 12, 0);
        let past = ny(2026, 8, 24, 10, 15);
        let clock = TravelClock::new(Arc::new(FixedClock(present)));
        // Unpinned it is the base clock, in both senses.
        assert_eq!(clock.pinned(), None);
        assert_eq!(clock.now(), present);
        assert_eq!(clock.wall(), present);

        clock.pin(Some(past));
        assert_eq!(clock.pinned(), Some(past));
        assert_eq!(clock.now(), past);
        assert_eq!(clock.wall(), present, "the present never moves");
        assert_eq!(clock.base().now(), present);

        clock.pin(None);
        assert_eq!(clock.now(), present);
        // Every other clock is its own present.
        assert_eq!(FixedClock(past).wall(), past);
    }

    #[test]
    fn close_instant_is_four_pm_eastern() {
        let cal = MarketCalendar::default();
        let close = cal.close_instant(NaiveDate::from_ymd_opt(2026, 8, 28).unwrap());
        assert_eq!(close.to_rfc3339(), "2026-08-28T20:00:00+00:00");
    }
}
