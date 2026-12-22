//! A tiny `date -> index close` ledger, persisted beside the snapshot cache.
//!
//! # Why this exists
//!
//! `docs/DOMAIN.md` says the statement rung solves its vols "with that day's
//! spot" — the index level **on the statement date**, not today's. Calibrating
//! at today's level instead is not a small error: the chain hands the same
//! number back to `observe_spot`, so sticky-strike repricing returns the
//! statement's own marks by construction and a 200-point move in SPX vanishes
//! from the dashboard entirely.
//!
//! A statement carries option marks but no index print, and
//! [`CachedSnapshot`](wingspan_marketdata::CachedSnapshot) only ever holds the
//! *latest* good snapshot — which, after any successful session, is today's.
//! So the levels we do see are written here, one entry per session, and the
//! statement day is looked up by date.
//!
//! Two details make the keying honest:
//!
//! * A print is filed under the session **it belongs to**, taken from the
//!   quote's own `as_of` — never under "now". Off-hours every provider reports
//!   the prior close, so a Saturday fetch of Friday's close is filed under
//!   Friday.
//! * Last write wins within a session, so an intraday print is replaced by
//!   every later one and the stored value converges on that day's close, which
//!   is the number the statement's marks were struck at.
//! * It converges only if the app is still running at the close, so every
//!   entry also says whether it is **final**: seen at or after that session's
//!   close instant (16:00 ET, 13:00 ET on an early close), which includes an
//!   off-hours replay of the prior close. A level filed mid-session by an app
//!   that was quit before the bell stays non-final, and an expired PM leg is
//!   not settled against it without a warning ([`ClosePrint::is_final`]).
//!   "Seen" is the later of the fetch time and the provider's stamp, except
//!   for a spot served by the cache rung: the chain stamps that snapshot
//!   "now", but the level is the old print replayed, so it counts at its
//!   own time and can never promote an intraday level to a close.
//!   A print made more than [`INDEX_LAG`] before the bell stays non-final
//!   however late it is fetched: a provider 15 minutes behind serves the
//!   15:50 level at 16:05.
//!   The old file format (a bare level per date) reads as non-final. The
//!   reverse does not hold: a build older than 0.5.1 cannot read the new
//!   entries and starts from an empty ledger after a downgrade.
//!
//! # Stocks
//!
//! None of the above is safe for a stock, which trades before the open and
//! after the close, and whose price may be a delayed one. Its prints are
//! judged by their **own** time alone:
//!
//! * filed only under the date they were made on, and only when made in the
//!   session or after it: a pre-market price says nothing about any close;
//! * final only when made within [`STOCK_CLOSE_WINDOW`] of the bell;
//! * the print nearest the bell is kept, so an after-hours price never
//!   replaces the close (and, with nothing better, is an estimate);
//! * the official close, once a history provider has given it, outranks even
//!   a final print of our own, and is asked for whatever we recorded
//!   ([`DailyCloses::needs_official`]).
//!
//! # Time travel
//!
//! Two additions keep the ledger honest about the past (since 0.7.0):
//!
//! * **Backfilled closes** ([`DailyCloses::backfill`]). Travelling to a date
//!   after an expiry the app never saw the close of, the history provider is
//!   asked for that session's close and the answer is held *beside* the
//!   ledger, in memory only: it is never written to `closes.json` (nothing
//!   about time travel is persisted), and it never replaces a final print
//!   the app recorded itself.
//! * **A cut-off** ([`DailyCloses::print_at`]). Looking at instant `T`, an
//!   entry seen after `T` is a fact from `T`'s future and is not served — the
//!   settlement ladder must never read ahead. An old-format entry, which
//!   carries no time, is served only for a date before `T`'s own.
//!
//! # One ledger per symbol
//!
//! [`Closes`] holds one [`DailyCloses`] per underlying, opened on first use:
//! SPX keeps `closes.json`, everything else — XSP's own level included — is
//! `closes-AAPL.json`, `closes-XSP.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use wingspan_core::calendar::market_date;
use wingspan_core::contract::{is_index, DEFAULT_UNDERLYING};
use wingspan_marketdata::{MarketCalendar, MarketSnapshot, Session, UnderlyingQuote};

/// The SPX ledger's file name inside the state dir. Every other symbol's is
/// `closes-<SYMBOL>.json` beside it.
pub const CLOSES_FILE: &str = "closes.json";

/// How many sessions to keep. A statement older than a couple of months is not
/// something anyone is pricing against, and the file stays a few kilobytes.
const KEEP: usize = 400;

/// How long before the bell an index print may have been made and still be
/// that session's closing print once the session is over: past the last ticks
/// a provider stamps early, well short of a 15-minute delay.
pub const INDEX_LAG: Duration = Duration::minutes(5);

/// How far from the bell, either way, a stock print is still the close.
/// Narrow on purpose: after-hours trading starts at once.
pub const STOCK_CLOSE_WINDOW: Duration = Duration::seconds(10);

/// The session a print belongs to, given the calendar.
///
/// Intraday and after-hours prints are that day's; anything else (pre-market,
/// weekend, holiday) is a replay of the prior close and is filed there.
#[must_use]
pub fn session_date(calendar: &MarketCalendar, at: DateTime<Utc>) -> Option<NaiveDate> {
    match calendar.session(at) {
        Session::Open | Session::AfterHours => Some(at.with_timezone(&calendar.tz).date_naive()),
        Session::PreMarket | Session::Weekend | Session::Holiday => calendar.prior_close_date(at),
    }
}

/// One session's recorded index level, and whether it is that session's
/// close.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClosePrint {
    /// The index level.
    pub level: f64,
    /// When it was seen: the later of the snapshot's fetch time and the
    /// print's own `as_of` (only the latter for a cache-served spot). `None`
    /// for an entry from the old file format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<DateTime<Utc>>,
    /// Seen at or after the session's close instant, so it is the closing
    /// print rather than an intraday level.
    #[serde(rename = "final", default)]
    pub is_final: bool,
}

/// A ledger entry as stored: the current object, or the old bare level
/// (which carries no time and so reads as non-final).
#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Print(ClosePrint),
    Level(f64),
}

impl From<Stored> for ClosePrint {
    fn from(stored: Stored) -> Self {
        match stored {
            Stored::Print(print) => print,
            Stored::Level(level) => Self {
                level,
                seen: None,
                is_final: false,
            },
        }
    }
}

/// Every underlying's ledger, opened lazily — see the module docs.
#[derive(Debug)]
pub struct Closes {
    dir: PathBuf,
    ledgers: Mutex<BTreeMap<String, Arc<DailyCloses>>>,
}

impl Closes {
    /// The ledgers under `state_dir`. Nothing is read until one is asked for.
    #[must_use]
    pub fn open(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.to_path_buf(),
            ledgers: Mutex::new(BTreeMap::new()),
        }
    }

    /// `underlying`'s ledger (`SPX`, `XSP`, `AAPL`).
    #[must_use]
    pub fn for_underlying(&self, underlying: &str) -> Arc<DailyCloses> {
        let mut ledgers = self.ledgers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ledger) = ledgers.get(underlying) {
            return Arc::clone(ledger);
        }
        let ledger = Arc::new(DailyCloses::of(
            file_of(&self.dir, underlying),
            !is_index(underlying),
        ));
        ledgers.insert(underlying.to_string(), Arc::clone(&ledger));
        ledger
    }

    /// File a snapshot's level, and each proxied product's own level when a
    /// provider gave one, every one in its own symbol's ledger under its own
    /// session. Returns the session the snapshot's **spot** was filed under
    /// ([`DailyCloses::record`]).
    pub fn record(&self, snapshot: &MarketSnapshot) -> Option<NaiveDate> {
        for quote in &snapshot.product_spots {
            self.for_underlying(&quote.symbol)
                .record_quote(snapshot, quote);
        }
        self.for_underlying(&snapshot.spot.symbol).record(snapshot)
    }
}

/// `underlying`'s ledger file; `None` (a ledger held in memory only) for a
/// symbol that must not become part of a file name — a snapshot's symbol came
/// from a provider.
fn file_of(dir: &Path, underlying: &str) -> Option<PathBuf> {
    if underlying == DEFAULT_UNDERLYING {
        return Some(dir.join(CLOSES_FILE));
    }
    ((1..=6).contains(&underlying.len()) && underlying.bytes().all(|b| b.is_ascii_uppercase()))
        .then(|| dir.join(format!("closes-{underlying}.json")))
}

/// One underlying's closes we have actually seen, keyed by session date.
#[derive(Debug)]
pub struct DailyCloses {
    path: Option<PathBuf>,
    /// A stock's ledger, which files by the stricter rules of the module docs.
    stock: bool,
    calendar: MarketCalendar,
    closes: ArcSwap<BTreeMap<NaiveDate, ClosePrint>>,
    /// Closes a history provider supplied for time travel — see the module
    /// docs. In memory only: [`DailyCloses::record`] writes `closes` alone.
    backfilled: ArcSwap<BTreeMap<NaiveDate, ClosePrint>>,
}

impl DailyCloses {
    /// Open (and eagerly load, if present) `<state_dir>/closes.json`.
    #[must_use]
    pub fn open(state_dir: &Path) -> Self {
        Self::of(file_of(state_dir, DEFAULT_UNDERLYING), false)
    }

    fn of(path: Option<PathBuf>, stock: bool) -> Self {
        // A missing or corrupt file is an empty ledger, never a start-up error:
        // the statement rung simply reports that it has no level for the day.
        let loaded = path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<BTreeMap<NaiveDate, Stored>>(&bytes).ok())
            .map(|stored| {
                stored
                    .into_iter()
                    .map(|(date, entry)| (date, ClosePrint::from(entry)))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            path,
            stock,
            calendar: MarketCalendar::default(),
            closes: ArcSwap::from_pointee(loaded),
            backfilled: ArcSwap::from_pointee(BTreeMap::new()),
        }
    }

    /// The print the settlement ladder may use for `date` when looking at
    /// `cutoff` (`None` = live, no cut-off).
    ///
    /// A print the app recorded itself wins when it is final and usable at
    /// the cut-off; otherwise a [backfilled](DailyCloses::backfill) close
    /// usable at the cut-off; otherwise the recorded print (non-final, an
    /// estimate the ladder says so about) when usable. "Usable at `T`": seen
    /// at or before `T`, or — for an old-format entry with no time — a date
    /// before `T`'s New York date.
    ///
    /// For a stock the backfilled (official) close comes first.
    #[must_use]
    pub fn print_at(&self, date: NaiveDate, cutoff: Option<DateTime<Utc>>) -> Option<ClosePrint> {
        let usable = |print: &ClosePrint| match (cutoff, print.seen) {
            (None, _) => true,
            (Some(cutoff), Some(seen)) => seen <= cutoff,
            (Some(cutoff), None) => date < market_date(cutoff),
        };
        let recorded = self.print(date).filter(usable);
        let official = self.official(date).filter(usable);
        if self.stock {
            return official.or(recorded);
        }
        match recorded {
            Some(print) if print.is_final => recorded,
            _ => official.or(recorded),
        }
    }

    /// The backfilled close of `date`.
    fn official(&self, date: NaiveDate) -> Option<ClosePrint> {
        self.backfilled
            .load()
            .get(&date)
            .copied()
            .filter(|p| p.level.is_finite() && p.level > 0.0)
    }

    /// Whether `date` has a **final** print usable at `cutoff` — recorded or
    /// backfilled.
    #[must_use]
    pub fn has_final_at(&self, date: NaiveDate, cutoff: Option<DateTime<Utc>>) -> bool {
        self.print_at(date, cutoff).is_some_and(|p| p.is_final)
    }

    /// Whether a history provider should be asked for `date`'s close, looking
    /// at `cutoff`: for an index, when no final print is usable; for a stock,
    /// until the official one is held, whatever the app recorded itself.
    #[must_use]
    pub fn needs_official(&self, date: NaiveDate, cutoff: Option<DateTime<Utc>>) -> bool {
        if self.stock {
            return self.official(date).is_none();
        }
        !self.has_final_at(date, cutoff)
    }

    /// Hold `date`'s official close, from a history provider, beside the
    /// ledger: a final print seen at that session's close instant. In memory
    /// only — never written to `closes.json` — and, for an index, never in
    /// place of a final print the app recorded itself (see [`DailyCloses::print_at`]). A level
    /// that is not a price is ignored.
    pub fn backfill(&self, date: NaiveDate, level: f64) {
        if !(level.is_finite() && level > 0.0) {
            return;
        }
        let print = ClosePrint {
            level,
            seen: Some(self.calendar.close_instant(date)),
            is_final: true,
        };
        let mut next = (**self.backfilled.load()).clone();
        next.insert(date, print);
        self.backfilled.store(Arc::new(next));
    }

    /// The close instant of `date`'s session (16:00 New York, 13:00 on an
    /// early close) — what a backfilled print is seen at.
    #[must_use]
    pub fn close_instant(&self, date: NaiveDate) -> DateTime<Utc> {
        self.calendar.close_instant(date)
    }

    /// The index level recorded for `date`, if we ever saw one.
    #[must_use]
    pub fn get(&self, date: NaiveDate) -> Option<f64> {
        self.print(date).map(|p| p.level)
    }

    /// The level recorded for `date` with when it was seen and whether it
    /// is that session's close.
    #[must_use]
    pub fn print(&self, date: NaiveDate) -> Option<ClosePrint> {
        self.closes
            .load()
            .get(&date)
            .copied()
            .filter(|p| p.level.is_finite() && p.level > 0.0)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.closes.load().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The session a snapshot's spot print belongs to.
    #[must_use]
    pub fn snapshot_date(&self, snapshot: &MarketSnapshot) -> Option<NaiveDate> {
        session_date(&self.calendar, snapshot.spot.as_of)
    }

    /// File a snapshot's spot under its own session, returning the date written.
    ///
    /// `None` means there was nothing worth filing — no usable price, or no
    /// session the print could be attributed to.
    pub fn record(&self, snapshot: &MarketSnapshot) -> Option<NaiveDate> {
        self.record_quote(snapshot, &snapshot.spot)
    }

    /// [`DailyCloses::record`] for any level `snapshot` carries: its spot, or
    /// a proxied product's own.
    fn record_quote(
        &self,
        snapshot: &MarketSnapshot,
        quote: &UnderlyingQuote,
    ) -> Option<NaiveDate> {
        let level = quote.last.to_f64().filter(|v| v.is_finite() && *v > 0.0)?;
        let (date, print) = if self.stock {
            self.stock_print(level, quote.as_of)?
        } else {
            self.index_print(level, snapshot, quote.as_of)?
        };
        if let Some(stored) = self.closes.load().get(&date) {
            let keeps = if self.stock {
                self.nearer_the_bell(date, stored, &print)
            } else {
                // A replayed older snapshot (the boot cache, say) must not
                // demote the session's closing print back to an intraday one.
                stored.is_final && !print.is_final
            };
            if keeps || (stored.level == level && stored.is_final == print.is_final) {
                return Some(date);
            }
        }
        let mut next = (**self.closes.load()).clone();
        next.insert(date, print);
        while next.len() > KEEP {
            let Some(oldest) = next.keys().next().copied() else {
                break;
            };
            next.remove(&oldest);
        }
        self.write(&next);
        self.closes.store(Arc::new(next));
        Some(date)
    }

    /// An index level as a ledger entry, under the session it belongs to.
    fn index_print(
        &self,
        level: f64,
        snapshot: &MarketSnapshot,
        made: DateTime<Utc>,
    ) -> Option<(NaiveDate, ClosePrint)> {
        let date = session_date(&self.calendar, made)?;
        let close = self.calendar.close_instant(date);
        // A cache-served spot is an old print the chain re-stamped "now", and
        // a delayed provider's is an intraday one still: the fetch time says
        // nothing about when either level was current.
        let own_time_only = snapshot.spot_source == wingspan_marketdata::provider::CACHE
            || made < close - INDEX_LAG;
        let seen = if own_time_only {
            made
        } else {
            snapshot.as_of.max(made)
        };
        let is_final = seen >= close;
        let print = ClosePrint {
            level,
            seen: Some(seen),
            is_final,
        };
        Some((date, print))
    }

    /// A stock price as a ledger entry, or `None` for one made outside the
    /// session and the hours after it.
    fn stock_print(&self, level: f64, made: DateTime<Utc>) -> Option<(NaiveDate, ClosePrint)> {
        if !matches!(
            self.calendar.session(made),
            Session::Open | Session::AfterHours
        ) {
            return None;
        }
        let date = made.with_timezone(&self.calendar.tz).date_naive();
        let from_bell = (made - self.calendar.close_instant(date)).abs();
        let print = ClosePrint {
            level,
            seen: Some(made),
            is_final: from_bell <= STOCK_CLOSE_WINDOW,
        };
        Some((date, print))
    }

    /// Whether `stored` was made strictly nearer `date`'s close than `new`.
    fn nearer_the_bell(&self, date: NaiveDate, stored: &ClosePrint, new: &ClosePrint) -> bool {
        let close = self.calendar.close_instant(date);
        let distance = |print: &ClosePrint| print.seen.map(|at| (at - close).abs());
        match (distance(stored), distance(new)) {
            (Some(stored), Some(new)) => stored < new,
            _ => false,
        }
    }

    fn write(&self, closes: &BTreeMap<NaiveDate, ClosePrint>) {
        // Losing the ledger costs a degraded statement rung, not a session, so
        // every failure here is a log line rather than an error path.
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            if let Err(err) = crate::paths::create_dir_private(dir) {
                tracing::debug!("cannot create {}: {err}", dir.display());
                return;
            }
        }
        match serde_json::to_vec_pretty(closes) {
            Ok(json) => {
                if let Err(err) = wingspan_marketdata::atomic::write(path, &json) {
                    tracing::debug!("cannot write {}: {err}", path.display());
                }
            }
            Err(err) => tracing::debug!("cannot encode daily closes: {err}"),
        }
    }
}

/// A human sentence for "we have no level for that day", used in the statement
/// rung's health so the pill explains itself.
#[must_use]
pub fn no_level_reason(date: NaiveDate) -> String {
    format!(
        "no index level for the {date} statement date; no close has been \
         recorded for that session, so the marks would be calibrated at the \
         wrong level"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rust_decimal_macros::dec;
    use wingspan_marketdata::UnderlyingQuote;

    fn snapshot(last: rust_decimal::Decimal, as_of: DateTime<Utc>) -> MarketSnapshot {
        MarketSnapshot {
            as_of,
            spot_source: "fixture".into(),
            option_source: "fixture".into(),
            degraded: Vec::new(),
            spot: UnderlyingQuote {
                symbol: "SPX".into(),
                last,
                change: None,
                as_of,
            },
            quotes: Vec::new(),
            forwards: BTreeMap::new(),
            product_spots: Vec::new(),
        }
    }

    /// SPX keeps its file; XSP's own level and a stock's each get their own,
    /// and nothing is written for a symbol that is not one.
    #[test]
    fn every_symbol_has_its_own_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let closes = Closes::open(dir.path());
        let at = close_of((2026, 8, 28));
        let mut spx = snapshot(dec!(7800), at);
        spx.product_spots = vec![UnderlyingQuote {
            symbol: "XSP".into(),
            last: dec!(780.04),
            change: None,
            as_of: at,
        }];
        assert_eq!(closes.record(&spx), Some(day((2026, 8, 28))));
        let mut stock = snapshot(dec!(187.5), at);
        stock.spot.symbol = "ACME".into();
        closes.record(&stock);
        stock.spot.symbol = "../x".into();
        closes.record(&stock);
        let mut files: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        assert_eq!(
            files,
            ["closes-ACME.json", "closes-XSP.json", "closes.json"]
        );
        let reopened = Closes::open(dir.path());
        for (symbol, level) in [("SPX", 7800.0), ("XSP", 780.04), ("ACME", 187.5)] {
            let print = reopened
                .for_underlying(symbol)
                .print(day((2026, 8, 28)))
                .unwrap();
            assert_eq!((print.level, print.is_final), (level, true), "{symbol}");
        }
    }

    /// 16:00 New York on `date`, i.e. that session's close.
    fn close_of(date: (i32, u32, u32)) -> DateTime<Utc> {
        MarketCalendar::default()
            .close_instant(NaiveDate::from_ymd_opt(date.0, date.1, date.2).unwrap())
    }

    fn day(date: (i32, u32, u32)) -> NaiveDate {
        NaiveDate::from_ymd_opt(date.0, date.1, date.2).unwrap()
    }

    #[test]
    fn a_close_survives_the_process_that_recorded_it() {
        let dir = tempfile::tempdir().unwrap();
        {
            let closes = DailyCloses::open(dir.path());
            assert!(closes.is_empty());
            assert_eq!(
                closes.record(&snapshot(dec!(7800), close_of((2026, 8, 28)))),
                Some(day((2026, 8, 28)))
            );
        }
        let reopened = DailyCloses::open(dir.path());
        assert_eq!(reopened.get(day((2026, 8, 28))), Some(7800.0));
        assert_eq!(reopened.get(day((2026, 8, 27))), None);
    }

    #[test]
    fn an_off_hours_print_is_filed_under_the_session_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        // Saturday noon: every provider reports Friday's close, and that is
        // the day it must be filed under -- not Saturday, which never traded.
        let saturday = Utc.with_ymd_and_hms(2026, 8, 29, 16, 0, 0).unwrap();
        assert_eq!(
            closes.record(&snapshot(dec!(7800), saturday)),
            Some(day((2026, 8, 28)))
        );
        assert_eq!(closes.get(day((2026, 8, 28))), Some(7800.0));
        assert_eq!(closes.get(day((2026, 8, 29))), None);
    }

    #[test]
    fn the_last_print_of_a_session_is_the_one_that_sticks() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        // 10:00 New York, then 15:59: the same session, so the later print
        // (the one nearest the close the statement was struck at) wins.
        let morning = Utc.with_ymd_and_hms(2026, 8, 28, 14, 0, 0).unwrap();
        closes.record(&snapshot(dec!(7700), morning));
        assert_eq!(closes.get(day((2026, 8, 28))), Some(7700.0));
        closes.record(&snapshot(dec!(7800), close_of((2026, 8, 28))));
        assert_eq!(closes.get(day((2026, 8, 28))), Some(7800.0));
        assert_eq!(closes.len(), 1);
    }

    #[test]
    fn a_price_that_is_not_a_price_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        assert_eq!(
            closes.record(&snapshot(dec!(0), close_of((2026, 8, 28)))),
            None
        );
        assert!(closes.is_empty());
    }

    #[test]
    fn a_corrupt_ledger_is_an_empty_ledger_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CLOSES_FILE), b"{not json").unwrap();
        let closes = DailyCloses::open(dir.path());
        assert!(closes.is_empty());
        // ...and it heals on the next good print.
        closes.record(&snapshot(dec!(7800), close_of((2026, 8, 28))));
        assert_eq!(
            DailyCloses::open(dir.path()).get(day((2026, 8, 28))),
            Some(7800.0)
        );
    }

    #[test]
    fn only_a_print_seen_at_or_after_the_close_is_final() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        // 14:00 New York on an expiry Friday: an intraday level, not the close.
        let afternoon = Utc.with_ymd_and_hms(2026, 8, 28, 18, 0, 0).unwrap();
        closes.record(&snapshot(dec!(7700), afternoon));
        let print = closes.print(day((2026, 8, 28))).unwrap();
        assert_eq!(print.level, 7700.0);
        assert_eq!(print.seen, Some(afternoon));
        assert!(!print.is_final);
        // The 16:00 print replaces it and is final...
        closes.record(&snapshot(dec!(7800), close_of((2026, 8, 28))));
        assert!(closes.print(day((2026, 8, 28))).unwrap().is_final);
        // ...and the flag survives a reopen.
        let reopened = DailyCloses::open(dir.path());
        let print = reopened.print(day((2026, 8, 28))).unwrap();
        assert_eq!((print.level, print.is_final), (7800.0, true));
    }

    #[test]
    fn an_off_hours_replay_of_the_prior_close_is_final() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        let saturday = Utc.with_ymd_and_hms(2026, 8, 29, 16, 0, 0).unwrap();
        closes.record(&snapshot(dec!(7800), saturday));
        assert!(closes.print(day((2026, 8, 28))).unwrap().is_final);
    }

    #[test]
    fn a_print_fetched_after_the_close_is_final_whatever_its_own_time() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        // Fetched Friday 16:05, stamped 15:59:59 by the provider: still the
        // closing print, and filed under Friday.
        let mut snap = snapshot(
            dec!(7800),
            Utc.with_ymd_and_hms(2026, 8, 28, 20, 5, 0).unwrap(),
        );
        snap.spot.as_of = Utc.with_ymd_and_hms(2026, 8, 28, 19, 59, 59).unwrap();
        assert_eq!(closes.record(&snap), Some(day((2026, 8, 28))));
        assert!(closes.print(day((2026, 8, 28))).unwrap().is_final);
    }

    fn stock_snapshot(
        last: rust_decimal::Decimal,
        made: DateTime<Utc>,
        fetched: DateTime<Utc>,
    ) -> MarketSnapshot {
        let mut snap = snapshot(last, fetched);
        snap.spot.symbol = "ACME".into();
        snap.spot.as_of = made;
        snap
    }

    fn utc(d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, d, h, mi, 0).unwrap()
    }

    /// Friday 2026-09-18, 16:00 New York = 20:00 UTC.
    #[test]
    fn a_delayed_stock_price_fetched_after_the_bell_is_not_the_close() {
        let dir = tempfile::tempdir().unwrap();
        let closes = Closes::open(dir.path());
        let friday = day((2026, 9, 18));
        closes.record(&stock_snapshot(dec!(190), utc(18, 19, 50), utc(18, 20, 5)));
        let ledger = closes.for_underlying("ACME");
        let print = ledger.print_at(friday, None).unwrap();
        assert_eq!(
            (print.level, print.seen, print.is_final),
            (190.0, Some(utc(18, 19, 50)), false)
        );
        assert!(ledger.needs_official(friday, None));
        ledger.backfill(friday, 187.0);
        let print = ledger.print_at(friday, None).unwrap();
        assert_eq!((print.level, print.is_final), (187.0, true));
        assert!(!ledger.needs_official(friday, None));
    }

    #[test]
    fn no_extended_hours_stock_price_replaces_the_close() {
        let dir = tempfile::tempdir().unwrap();
        let closes = Closes::open(dir.path());
        let friday = day((2026, 9, 18));
        let level = || {
            let print = closes.for_underlying("ACME").print(friday).unwrap();
            (print.level, print.is_final)
        };
        // Intraday, then the close, then 18:00, then Monday 08:00.
        closes.record(&stock_snapshot(dec!(180), utc(18, 18, 0), utc(18, 18, 0)));
        assert_eq!(level(), (180.0, false));
        closes.record(&stock_snapshot(dec!(187), utc(18, 20, 0), utc(18, 20, 0)));
        assert_eq!(level(), (187.0, true));
        closes.record(&stock_snapshot(dec!(171), utc(18, 22, 0), utc(18, 22, 0)));
        assert_eq!(level(), (187.0, true));
        let pre_market = stock_snapshot(dec!(171), utc(21, 12, 0), utc(21, 12, 0));
        assert_eq!(closes.record(&pre_market), None);
        assert_eq!(level(), (187.0, true));
        assert_eq!(closes.for_underlying("ACME").len(), 1);
    }

    #[test]
    fn an_after_hours_stock_price_alone_is_an_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let closes = Closes::open(dir.path());
        closes.record(&stock_snapshot(dec!(171), utc(18, 22, 0), utc(18, 22, 0)));
        let print = closes
            .for_underlying("ACME")
            .print(day((2026, 9, 18)))
            .unwrap();
        assert_eq!((print.level, print.is_final), (171.0, false));
    }

    /// Our own 16:00 stock print is a trade; the report is the close.
    #[test]
    fn the_official_close_outranks_a_recorded_stock_print() {
        let dir = tempfile::tempdir().unwrap();
        let closes = Closes::open(dir.path());
        let friday = day((2026, 9, 18));
        closes.record(&stock_snapshot(
            dec!(187.02),
            utc(18, 20, 0),
            utc(18, 20, 0),
        ));
        let ledger = closes.for_underlying("ACME");
        assert!(ledger.needs_official(friday, None));
        ledger.backfill(friday, 187.0);
        assert_eq!(ledger.print_at(friday, None).unwrap().level, 187.0);
    }

    /// The delay rule for an index: XSP (or SPX) from a provider 15 minutes
    /// behind is still an intraday level at 16:05, and final at 16:20.
    #[test]
    fn a_delayed_index_level_fetched_after_the_bell_is_not_the_close() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        let friday = day((2026, 9, 18));
        let mut snap = snapshot(dec!(7700), utc(18, 20, 5));
        snap.spot.as_of = utc(18, 19, 50);
        closes.record(&snap);
        let print = closes.print(friday).unwrap();
        assert_eq!((print.seen, print.is_final), (Some(utc(18, 19, 50)), false));
        let mut snap = snapshot(dec!(7710), utc(18, 20, 20));
        snap.spot.as_of = utc(18, 20, 5);
        closes.record(&snap);
        let print = closes.print(friday).unwrap();
        assert_eq!((print.level, print.is_final), (7710.0, true));
    }

    /// Quit at 14:00 on an expiry Friday, reopened Monday with no live spot
    /// provider: the cache rung replays Friday's 14:00 level inside a
    /// snapshot stamped Monday. That is not the close.
    #[test]
    fn a_cache_served_spot_counts_at_its_own_time_not_the_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        let afternoon = Utc.with_ymd_and_hms(2026, 8, 28, 18, 0, 0).unwrap();
        closes.record(&snapshot(dec!(7700), afternoon));
        let monday = Utc.with_ymd_and_hms(2026, 8, 31, 14, 0, 0).unwrap();
        let mut replay = snapshot(dec!(7700), monday);
        replay.spot_source = wingspan_marketdata::provider::CACHE.into();
        replay.spot.as_of = afternoon;
        assert_eq!(closes.record(&replay), Some(day((2026, 8, 28))));
        let print = closes.print(day((2026, 8, 28))).unwrap();
        assert_eq!(
            (print.level, print.seen, print.is_final),
            (7700.0, Some(afternoon), false)
        );
        // A close already on file stays final under the same replay.
        closes.record(&snapshot(dec!(7800), close_of((2026, 8, 28))));
        closes.record(&replay);
        let print = closes.print(day((2026, 8, 28))).unwrap();
        assert_eq!((print.level, print.is_final), (7800.0, true));
    }

    #[test]
    fn an_older_intraday_replay_does_not_demote_the_close() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        closes.record(&snapshot(dec!(7800), close_of((2026, 8, 28))));
        let afternoon = Utc.with_ymd_and_hms(2026, 8, 28, 18, 0, 0).unwrap();
        closes.record(&snapshot(dec!(7700), afternoon));
        let print = closes.print(day((2026, 8, 28))).unwrap();
        assert_eq!((print.level, print.is_final), (7800.0, true));
    }

    /// Time travel's cut-off: nothing seen after the instant is served, and
    /// an old-format entry (no time) only for a date before the instant's.
    #[test]
    fn a_cut_off_never_serves_a_print_from_its_future() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(CLOSES_FILE),
            br#"{"2026-08-20": 7650.0,
                 "2026-08-21": {"level": 7700.0, "seen": "2026-08-21T20:00:00Z", "final": true}}"#,
        )
        .unwrap();
        let closes = DailyCloses::open(dir.path());
        let before_close = Utc.with_ymd_and_hms(2026, 8, 21, 19, 0, 0).unwrap();
        let at_close = close_of((2026, 8, 21));
        // Live: everything.
        assert_eq!(
            closes.print_at(day((2026, 8, 21)), None).unwrap().level,
            7700.0
        );
        // 15:00 on the 21st: the 16:00 close has not happened yet.
        assert_eq!(
            closes.print_at(day((2026, 8, 21)), Some(before_close)),
            None
        );
        assert!(closes
            .print_at(day((2026, 8, 21)), Some(at_close))
            .is_some());
        // The undated entry is for the 20th: served on the 21st, not on the 20th.
        assert!(closes
            .print_at(day((2026, 8, 20)), Some(before_close))
            .is_some());
        let on_the_20th = Utc.with_ymd_and_hms(2026, 8, 20, 21, 0, 0).unwrap();
        assert_eq!(closes.print_at(day((2026, 8, 20)), Some(on_the_20th)), None);
    }

    /// A backfilled close is held in memory, never written, never in place
    /// of a final print the app recorded — and is itself subject to the
    /// cut-off (it is seen at its session's close).
    #[test]
    fn a_backfilled_close_stays_in_memory_and_yields_to_a_recorded_final() {
        let dir = tempfile::tempdir().unwrap();
        let closes = DailyCloses::open(dir.path());
        closes.backfill(day((2026, 8, 21)), 7612.5);
        closes.backfill(day((2026, 8, 24)), f64::NAN);
        assert!(
            !dir.path().join(CLOSES_FILE).exists(),
            "nothing was written"
        );
        assert!(closes.is_empty(), "the ledger itself is untouched");
        let print = closes.print_at(day((2026, 8, 21)), None).unwrap();
        assert_eq!(
            (print.level, print.seen, print.is_final),
            (7612.5, Some(close_of((2026, 8, 21))), true)
        );
        assert!(closes.has_final_at(day((2026, 8, 21)), Some(close_of((2026, 8, 21)))));
        assert!(!closes.has_final_at(
            day((2026, 8, 21)),
            Some(Utc.with_ymd_and_hms(2026, 8, 21, 19, 0, 0).unwrap())
        ));
        assert_eq!(
            closes.print_at(day((2026, 8, 24)), None),
            None,
            "not a price"
        );
        // A non-final recorded level gives way to the backfill...
        let afternoon = Utc.with_ymd_and_hms(2026, 8, 21, 18, 0, 0).unwrap();
        closes.record(&snapshot(dec!(7700), afternoon));
        assert_eq!(
            closes.print_at(day((2026, 8, 21)), None).unwrap().level,
            7612.5
        );
        // ...a final one does not.
        closes.record(&snapshot(dec!(7620), close_of((2026, 8, 21))));
        assert_eq!(
            closes.print_at(day((2026, 8, 21)), None).unwrap().level,
            7620.0
        );
        let written = std::fs::read_to_string(dir.path().join(CLOSES_FILE)).unwrap();
        assert!(!written.contains("7612.5"), "{written}");
    }

    #[test]
    fn an_old_bare_level_reads_as_a_non_final_print() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(CLOSES_FILE),
            br#"{"2026-08-27": 7750.0, "2026-08-28": {"level": 7800.0, "final": true}}"#,
        )
        .unwrap();
        let closes = DailyCloses::open(dir.path());
        let old = closes.print(day((2026, 8, 27))).unwrap();
        assert_eq!((old.level, old.seen, old.is_final), (7750.0, None, false));
        assert_eq!(closes.get(day((2026, 8, 27))), Some(7750.0));
        assert!(closes.print(day((2026, 8, 28))).unwrap().is_final);
    }
}
