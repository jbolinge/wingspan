//! A deterministic synthetic market — `--demo`, unit tests, Playwright.
//!
//! The point of this source is that it must look like a real SPX surface, not
//! like a flat 20 % vol: the demo screenshots, the golden risk curves and the
//! e2e assertions are all only as convincing as the smile underneath them.
//!
//! The surface is a raw-SVI slice written in **standardised** moneyness, so a
//! single set of parameters produces a realistic shape at every expiry:
//!
//! ```text
//! v(t)   = atm_long + (atm_short - atm_long) * exp(-t / term_tau)   // ATM term structure
//! c      = -ln(K/F) / (v(t) * sqrt(t))                              // std. deviations OTM (puts positive)
//! iv     = v(t) * sqrt(1 + b * (-rho*c + sqrt(c^2 + s^2) - s))
//! ```
//!
//! `w(k) = t*iv^2` is then linear in `k` in both wings (no quadratic blow-up
//! that would put a 47-day 30 %-OTM put at 300 % vol) and exactly `t*v(t)^2` at
//! the money. With the defaults it reproduces the shape of the real 2026-08-28
//! statement marks: FEB-27 puts run ~22 % at 6500 down to ~15 % near the money,
//! calls flatten to ~14 % in the upper wing.
//!
//! # The listed chain
//!
//! The fixture also *lists* a chain, so the Model tab has something to show
//! in the demo and in e2e. It is a deterministic function of the clock's
//! market date `D` (see [`FixtureSource::listed_expirations`] and
//! [`FixtureSource::chain_strikes`]) that mimics SPX's real listing pattern
//! closely enough to look right — dailies up front, weeklies further out, AM
//! monthlies on the third Friday, PM quarterlies — and every strike on it is
//! priced by the very same [`FixtureSource::quote_at`] the snapshot uses, so a
//! demo leg's chain mark and its positions-table mark are one number.
//!
//! # More than one symbol
//!
//! A source holds one [`FixtureConfig`] per underlying and answers only for
//! those: [`FixtureSource::new`] of the default is SPX alone (the fixture
//! with no XSP quotes), [`FixtureSource::demo`] adds XSP on a surface of its
//! own and a made-up stock, ACME. Any other symbol is
//! [`MarketDataError::NoData`] — never SPX's numbers under another name.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc, Weekday};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use wingspan_core::calendar::is_trading_day;
use wingspan_core::contract::{is_index, weekly_root, OptionContract, Right, Settlement};
use wingspan_core::dates::is_monthly_expiry;
use wingspan_core::market::{GreeksHint, Health, OptionQuote, UnderlyingQuote};
use wingspan_pricing::time::{year_fraction_to_expiry, ACT_365};
use wingspan_pricing::{bsm, VOL_MAX, VOL_MIN};

use crate::chain::market_date;
use crate::clock::{system_clock, Clock, MarketCalendar};
use crate::error::{MarketDataError, Result};
use crate::history::HistorySource;
use crate::provider;
use crate::source::{ChainExpiry, DayRange, ExpiryKind, OptionQuoteSource, SpotSource};

/// The daily (PM) expirations run this many calendar days out.
const DAILY_HORIZON_DAYS: i64 = 35;
/// The Friday weeklies run this far.
const WEEKLY_HORIZON_DAYS: i64 = 180;
/// The AM monthlies run this far.
const MONTHLY_HORIZON_DAYS: i64 = 730;
/// The end-of-quarter PM expirations run this far.
const QUARTERLY_HORIZON_DAYS: i64 = 365;
/// Up to this DTE the chain adds a 5-point grid within ±2.5 % of spot.
const FINE_GRID_MAX_DTE: i64 = 21;
/// Up to this DTE (and past [`FINE_GRID_MAX_DTE`]) it adds a 10-point grid
/// within ±5 %.
const MEDIUM_GRID_MAX_DTE: i64 = 60;
/// A stock's Friday expirations run this far.
const EQUITY_WEEKLY_HORIZON_DAYS: i64 = 56;

/// Knobs for the synthetic surface. Every field has a documented, realistic
/// default; `--demo` uses them unchanged.
#[derive(Debug, Clone, PartialEq)]
pub struct FixtureConfig {
    pub underlying: String,
    /// Index level. The default sits where the fixture statement's marks put
    /// it (the FEB-27 put and call wings meet around 7 750).
    pub spot: f64,
    /// Day change reported alongside the spot.
    pub change: f64,
    /// ATM vol for a nearly-expired option.
    pub atm_short: f64,
    /// ATM vol far out on the curve.
    pub atm_long: f64,
    /// Years over which the term structure decays from short to long.
    pub term_tau: f64,
    /// SVI slope: how fast total variance grows through the wings.
    pub svi_b: f64,
    /// SVI asymmetry, negative for an equity index (puts bid over calls).
    pub svi_rho: f64,
    /// SVI curvature width, in standard deviations.
    pub svi_sigma: f64,
    /// Continuous carry `r - q` used for the forward.
    pub carry: f64,
    /// Continuous discount rate.
    pub rate: f64,
    /// Half-spread as a fraction of the mark.
    pub spread_frac: f64,
    /// Minimum half-spread in index points.
    pub min_half_spread: f64,
    /// Price increment every mark, bid and ask is rounded to.
    pub tick: f64,
    /// Whether quotes carry a (deterministic, made-up) volume and open
    /// interest. SPX's do not.
    pub liquidity: bool,
}

impl Default for FixtureConfig {
    fn default() -> Self {
        Self {
            underlying: "SPX".to_string(),
            spot: 7750.0,
            change: -12.5,
            atm_short: 0.185,
            atm_long: 0.130,
            term_tau: 0.60,
            svi_b: 0.60,
            svi_rho: -0.50,
            svi_sigma: 1.50,
            carry: 0.028,
            rate: 0.042,
            spread_frac: 0.004,
            min_half_spread: 0.05,
            tick: 0.05,
            liquidity: false,
        }
    }
}

impl FixtureConfig {
    /// XSP on a market of its own: not quite SPX ÷ 10, four tenths of a vol
    /// point over SPX's surface, quoted to the cent with volume and open
    /// interest — so an XSP number that came off SPXW is visibly not this one.
    #[must_use]
    pub fn xsp() -> Self {
        let spx = Self::default();
        Self {
            underlying: "XSP".to_string(),
            spot: 775.03,
            change: -1.25,
            atm_short: spx.atm_short + 0.004,
            atm_long: spx.atm_long + 0.004,
            min_half_spread: 0.01,
            tick: 0.01,
            liquidity: true,
            ..spx
        }
    }

    /// ACME, a made-up stock with listed options.
    #[must_use]
    pub fn acme() -> Self {
        Self {
            underlying: "ACME".to_string(),
            spot: 187.50,
            change: 1.85,
            atm_short: 0.42,
            atm_long: 0.34,
            svi_rho: -0.35,
            carry: 0.040,
            min_half_spread: 0.01,
            tick: 0.01,
            ..Self::default()
        }
    }

    /// `v` rounded to this surface's [`tick`](FixtureConfig::tick).
    fn round_to_tick(&self, v: f64) -> f64 {
        let per_point = (1.0 / self.tick).round();
        (v * per_point).round() / per_point
    }

    /// The expirations listed on `today`. An index with an AM root of its own
    /// (SPX) follows [`FixtureSource::listed_expirations`]; a single-PM-root
    /// underlying lists one entry per date, a standard monthly labelled so.
    fn listed_expirations(&self, today: NaiveDate, calendar: &MarketCalendar) -> Vec<ChainExpiry> {
        if weekly_root(&self.underlying) != self.underlying {
            return self.two_root_expirations(today, calendar);
        }
        let index = is_index(&self.underlying);
        let (daily, weekly, quarterly) = if index {
            (
                DAILY_HORIZON_DAYS,
                WEEKLY_HORIZON_DAYS,
                QUARTERLY_HORIZON_DAYS,
            )
        } else {
            (-1, EQUITY_WEEKLY_HORIZON_DAYS, -1)
        };
        let trades = |day: NaiveDate| is_trading_day(day) && !calendar.holidays.contains(&day);
        (0..=MONTHLY_HORIZON_DAYS)
            .filter_map(|offset| {
                let day = today + Duration::days(offset);
                if !trades(day) {
                    return None;
                }
                // The week's last expiration: its Friday, or the Thursday
                // before a Friday the exchange is shut.
                let week_end = day.weekday() == Weekday::Fri
                    || (day.weekday() == Weekday::Thu && !trades(day + Duration::days(1)));
                let kind = if is_monthly_expiry(day) {
                    ExpiryKind::Monthly
                } else if week_end && offset <= weekly {
                    ExpiryKind::Weekly
                } else if offset <= daily {
                    ExpiryKind::Daily
                } else if offset <= quarterly
                    && day.month().is_multiple_of(3)
                    && day == last_weekday_of_month(day)
                {
                    ExpiryKind::Quarterly
                } else {
                    return None;
                };
                Some(ChainExpiry {
                    expiry: day,
                    root: self.underlying.clone(),
                    settlement: Settlement::Pm,
                    kind,
                })
            })
            .collect()
    }

    /// The strikes listed `dte` days out around a level of `spot`, ascending.
    fn strikes_around(&self, spot: f64, dte: i64) -> Vec<Decimal> {
        match self.underlying.as_str() {
            "XSP" => {
                let mut grids = vec![(50, 0.75, 1.15)];
                if dte <= MEDIUM_GRID_MAX_DTE {
                    grids.push((10, 0.95, 1.05));
                }
                strike_grid(spot, &grids)
            }
            symbol if !is_index(symbol) => {
                let mut grids = vec![(25, 0.65, 1.35)];
                if dte <= MEDIUM_GRID_MAX_DTE {
                    grids.push((10, 0.90, 1.10));
                }
                strike_grid(spot, &grids)
            }
            _ => FixtureSource::chain_strikes_around(spot, dte),
        }
    }

    /// ATM vol at `t` years.
    #[must_use]
    pub fn atm_vol(&self, t: f64) -> f64 {
        let t = t.max(0.0);
        self.atm_long + (self.atm_short - self.atm_long) * (-t / self.term_tau.max(1e-6)).exp()
    }

    /// Implied vol for log-moneyness `k = ln(K/F)` at `t` years.
    #[must_use]
    pub fn iv_at(&self, k: f64, t: f64) -> f64 {
        let t = t.max(1.0 / 365.0 / 8.0);
        let v = self.atm_vol(t);
        let c = -k / (v * t.sqrt());
        let s = self.svi_sigma;
        let factor = 1.0 + self.svi_b * (-self.svi_rho * c + (c * c + s * s).sqrt() - s);
        (v * factor.max(0.0).sqrt()).clamp(VOL_MIN, VOL_MAX)
    }

    /// Forward for `t` years.
    #[must_use]
    pub fn forward(&self, t: f64) -> f64 {
        self.forward_from(self.spot, t)
    }

    /// Forward for `t` years off an index level of `spot` — the historical
    /// surface's, which is the same surface carried from another level.
    #[must_use]
    pub fn forward_from(&self, spot: f64, t: f64) -> f64 {
        bsm::forward_from_spot(spot, self.carry, t)
    }

    /// Implied vol for one contract, seen from `now`.
    #[must_use]
    pub fn iv(&self, contract: &OptionContract, now: DateTime<Utc>) -> f64 {
        self.iv_from(contract, self.spot, now)
    }

    /// Implied vol for one contract, seen from `now` with the index at
    /// `spot`. The smile is written in moneyness, so it moves with the
    /// index: sticky-moneyness, which is what a synthetic history wants.
    #[must_use]
    pub fn iv_from(&self, contract: &OptionContract, spot: f64, now: DateTime<Utc>) -> f64 {
        let t = year_fraction_to_expiry(&ACT_365, now, contract);
        let strike = decimal_to_f64(contract.strike);
        let forward = self.forward_from(spot, t);
        if strike <= 0.0 || forward <= 0.0 {
            return self.atm_vol(t);
        }
        self.iv_at((strike / forward).ln(), t)
    }
}

/// Deterministic spot + option quotes from [`FixtureConfig`].
#[derive(Debug, Clone)]
pub struct FixtureSource {
    /// The surface [`FixtureSource::config`] and the symbol-less helpers mean.
    config: FixtureConfig,
    /// The other symbols this source answers for.
    others: Vec<FixtureConfig>,
    clock: Arc<dyn Clock>,
    /// Whose holidays the listed chain skips, and whose time zone `D` is in.
    calendar: MarketCalendar,
    /// Where the synthetic history meets the live fixture — see
    /// [`FixtureSource::with_history_anchor`]. `None`: the history is the
    /// live surface at a constant spot, with no first date.
    history_anchor: Option<DateTime<Utc>>,
}

impl Default for FixtureSource {
    fn default() -> Self {
        Self::new(FixtureConfig::default())
    }
}

impl FixtureSource {
    #[must_use]
    pub fn new(config: FixtureConfig) -> Self {
        Self {
            config,
            others: Vec::new(),
            clock: system_clock(),
            calendar: MarketCalendar::default(),
            history_anchor: None,
        }
    }

    /// The demo's market: SPX, XSP on its own quotes, and ACME, sharing one
    /// clock and one history anchor.
    #[must_use]
    pub fn demo() -> Self {
        Self::new(FixtureConfig::default())
            .with_symbol(FixtureConfig::xsp())
            .with_symbol(FixtureConfig::acme())
    }

    /// Also answer for `config.underlying` (replacing the surface that symbol
    /// already had).
    #[must_use]
    pub fn with_symbol(mut self, config: FixtureConfig) -> Self {
        if self.config.underlying == config.underlying {
            self.config = config;
        } else {
            self.others.retain(|c| c.underlying != config.underlying);
            self.others.push(config);
        }
        self
    }

    /// The surface of `underlying`, if this source has one.
    #[must_use]
    pub fn config_of(&self, underlying: &str) -> Option<&FixtureConfig> {
        std::iter::once(&self.config)
            .chain(&self.others)
            .find(|c| c.underlying == underlying)
    }

    /// [`FixtureSource::config_of`], or the sentence naming what there is.
    fn require(&self, underlying: &str) -> Result<&FixtureConfig> {
        self.config_of(underlying).ok_or_else(|| self.unknown())
    }

    fn unknown(&self) -> MarketDataError {
        let names: Vec<&str> = std::iter::once(&self.config)
            .chain(&self.others)
            .map(|c| c.underlying.as_str())
            .collect();
        let names = match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => names.concat(),
        };
        MarketDataError::NoData {
            provider: provider::FIXTURE,
            detail: format!("this symbol: the demo has prices for {names} only"),
        }
    }

    /// The contracts on a symbol this source knows, each priced by `quote`;
    /// an error when there are some and it knows none of them.
    fn known_quotes(
        &self,
        contracts: &[OptionContract],
        quote: impl Fn(&FixtureConfig, &OptionContract) -> OptionQuote,
    ) -> Result<Vec<OptionQuote>> {
        let quotes: Vec<OptionQuote> = contracts
            .iter()
            .filter_map(|c| Some(quote(self.config_of(&c.underlying)?, c)))
            .collect();
        if quotes.is_empty() && !contracts.is_empty() {
            return Err(self.unknown());
        }
        Ok(quotes)
    }

    /// Give the fixture a synthetic **history** that meets the live surface
    /// at `anchor` — the demo wiring passes the base clock's present.
    ///
    /// The index wanders either side of the anchor as
    ///
    /// ```text
    /// spot(at) = spot · (1 + 0.010·sin(1.7·d) + 0.004·sin(7.3·d)),  d = (at − anchor) in days
    /// ```
    ///
    /// rounded to cents: exactly the live spot at the anchor (so Live and
    /// "travelled to now" are the same number), a slow swing of about ±1 %
    /// over a few days with a faster ±0.4 % ripple on top, so stepping a day
    /// or an hour visibly moves the book. Every option is priced on the same
    /// surface as the live quotes at that spot and that instant. The history
    /// starts [`HISTORY_DAYS`] before the anchor; anything earlier is
    /// [`MarketDataError::NoHistory`] naming the first date.
    #[must_use]
    pub fn with_history_anchor(mut self, anchor: DateTime<Utc>) -> Self {
        self.history_anchor = Some(anchor);
        self
    }

    /// The instant the synthetic history meets the live fixture, if set.
    #[must_use]
    pub fn history_anchor(&self) -> Option<DateTime<Utc>> {
        self.history_anchor
    }

    /// The same surface listing its chain against `calendar` — holidays in it
    /// are never listed as expirations.
    #[must_use]
    pub fn with_calendar(mut self, calendar: MarketCalendar) -> Self {
        self.calendar = calendar;
        self
    }

    /// The same surface with a pinned clock — how every test uses it.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub fn with_spot(spot: f64) -> Self {
        Self::new(FixtureConfig {
            spot,
            ..FixtureConfig::default()
        })
    }

    #[must_use]
    pub fn config(&self) -> &FixtureConfig {
        &self.config
    }

    /// Theoretical price, mark (rounded to a nickel like a real SPX quote),
    /// bid and ask for one contract, at its underlying's configured (live)
    /// spot. A contract on a symbol this source does not hold is priced on
    /// the primary surface: the provider methods refuse one, this helper
    /// trusts its caller.
    #[must_use]
    pub fn quote_at(&self, contract: &OptionContract, now: DateTime<Utc>) -> OptionQuote {
        let config = self.config_of(&contract.underlying).unwrap_or(&self.config);
        config.quote(contract, config.spot, now)
    }

    /// [`FixtureSource::quote_at`] with its underlying at `spot` — the one pricing
    /// path for the live quotes (at the configured spot) and the historical
    /// ones (at [`FixtureSource::history_spot`]).
    #[must_use]
    pub fn quote_at_spot(
        &self,
        contract: &OptionContract,
        spot: f64,
        now: DateTime<Utc>,
    ) -> OptionQuote {
        self.config_of(&contract.underlying)
            .unwrap_or(&self.config)
            .quote(contract, spot, now)
    }
}

impl FixtureConfig {
    /// One contract priced on this surface with the underlying at `spot`.
    fn quote(&self, contract: &OptionContract, spot: f64, now: DateTime<Utc>) -> OptionQuote {
        let t = year_fraction_to_expiry(&ACT_365, now, contract);
        let strike = decimal_to_f64(contract.strike);
        let forward = self.forward_from(spot, t);
        let discount = bsm::discount_factor(self.rate, t);
        let (value, iv) = if t <= 0.0 {
            (bsm::intrinsic(contract.right, spot, strike), None)
        } else {
            let iv = self.iv_from(contract, spot, now);
            (
                bsm::price(contract.right, forward, strike, discount, iv, t),
                Some(iv),
            )
        };
        let mark = self.round_to_tick(value.max(0.0));
        let half = self.round_to_tick((mark * self.spread_frac).max(self.min_half_spread));
        let bid = self.round_to_tick((mark - half).max(0.0));
        let ask = self.round_to_tick(mark + half);
        OptionQuote {
            contract: contract.clone(),
            bid: f64_to_decimal(bid),
            ask: f64_to_decimal(ask),
            last: f64_to_decimal(mark),
            mark: f64_to_decimal(mark),
            iv_hint: iv,
            greeks_hint: iv.map(|iv| {
                let g = bsm::analytic(&bsm::BsmInputs {
                    right: contract.right,
                    spot,
                    strike,
                    rate: self.rate,
                    carry: self.carry,
                    vol: iv,
                    t,
                });
                GreeksHint {
                    delta: Some(g.delta),
                    gamma: Some(g.gamma),
                    theta: Some(g.theta),
                    vega: Some(g.vega),
                }
            }),
            as_of: now,
            volume: self.liquidity.then(|| made_up_interest(contract, 3)),
            open_interest: self.liquidity.then(|| made_up_interest(contract, 17)),
        }
    }
}

impl FixtureSource {
    /// Every expiration the fixture lists, seen from market date `today`.
    ///
    /// * every weekday up to [`DAILY_HORIZON_DAYS`] out: `SPXW`/PM, `daily`
    ///   (`weekly` on a Friday);
    /// * every Friday after that up to [`WEEKLY_HORIZON_DAYS`]: `SPXW`/PM
    ///   `weekly`;
    /// * the third Friday of every month up to [`MONTHLY_HORIZON_DAYS`]:
    ///   `SPX`/AM `monthly`, alongside whatever `SPXW` entry the date already
    ///   has;
    /// * the last weekday of Mar/Jun/Sep/Dec up to
    ///   [`QUARTERLY_HORIZON_DAYS`]: `SPXW`/PM `quarterly`, unless that date
    ///   already lists an `SPXW`.
    ///
    /// Calendar holidays are skipped. Sorted by `(expiry, root)`.
    #[must_use]
    pub fn listed_expirations(&self, today: NaiveDate) -> Vec<ChainExpiry> {
        self.config.listed_expirations(today, &self.calendar)
    }

    /// [`FixtureSource::listed_expirations`] of any symbol this source holds
    /// (none for one it does not) — what the fake Theta Terminal lists.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn listed_expirations_of(
        &self,
        underlying: &str,
        today: NaiveDate,
    ) -> Vec<ChainExpiry> {
        self.config_of(underlying)
            .map(|config| config.listed_expirations(today, &self.calendar))
            .unwrap_or_default()
    }

    /// The strikes `underlying` lists `dte` days out around a level of `spot`.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn strikes_of(&self, underlying: &str, spot: f64, dte: i64) -> Vec<Decimal> {
        self.config_of(underlying)
            .map(|config| config.strikes_around(spot, dte))
            .unwrap_or_default()
    }
}

impl FixtureConfig {
    /// The listing of an index with an AM root and a PM root; see
    /// [`FixtureSource::listed_expirations`].
    fn two_root_expirations(
        &self,
        today: NaiveDate,
        calendar: &MarketCalendar,
    ) -> Vec<ChainExpiry> {
        // `SPXW` for `SPX`: the PM-settled root every non-monthly lists under.
        let weekly = weekly_root(&self.underlying);
        let entry = |expiry, root: &str, settlement, kind| ChainExpiry {
            expiry,
            root: root.to_string(),
            settlement,
            kind,
        };
        let mut out = Vec::new();
        for offset in 0..=MONTHLY_HORIZON_DAYS {
            let day = today + Duration::days(offset);
            let friday = day.weekday() == Weekday::Fri;
            if matches!(day.weekday(), Weekday::Sat | Weekday::Sun)
                || calendar.holidays.contains(&day)
            {
                continue;
            }
            let mut pm_listed = true;
            if offset <= DAILY_HORIZON_DAYS {
                let kind = if friday {
                    ExpiryKind::Weekly
                } else {
                    ExpiryKind::Daily
                };
                out.push(entry(day, &weekly, Settlement::Pm, kind));
            } else if friday && offset <= WEEKLY_HORIZON_DAYS {
                out.push(entry(day, &weekly, Settlement::Pm, ExpiryKind::Weekly));
            } else {
                pm_listed = false;
            }
            if friday && (15..=21).contains(&day.day()) {
                out.push(entry(
                    day,
                    &self.underlying,
                    Settlement::Am,
                    ExpiryKind::Monthly,
                ));
            }
            if !pm_listed
                && offset <= QUARTERLY_HORIZON_DAYS
                && day.month().is_multiple_of(3)
                && day == last_weekday_of_month(day)
            {
                out.push(entry(day, &weekly, Settlement::Pm, ExpiryKind::Quarterly));
            }
        }
        out.sort();
        out.dedup_by(|a, b| a.expiry == b.expiry && a.root == b.root);
        out
    }
}

impl FixtureSource {
    /// The strikes listed for an expiry `dte` calendar days out: a 25-point
    /// grid over `[0.75·S, 1.15·S]`, plus a 5-point grid within ±2.5 % of
    /// spot up to [`FINE_GRID_MAX_DTE`], or a 10-point grid within ±5 % up to
    /// [`MEDIUM_GRID_MAX_DTE`] — the way the real chain gets denser near the
    /// money as expiry approaches. Ascending, no duplicates.
    #[must_use]
    pub fn chain_strikes(&self, dte: i64) -> Vec<Decimal> {
        self.config.strikes_around(self.config.spot, dte)
    }

    /// SPX's strike grid around an index level of `spot` — the
    /// historical chain lists its strikes around the historical spot, as the
    /// real chain did on that day.
    #[must_use]
    pub fn chain_strikes_around(spot: f64, dte: i64) -> Vec<Decimal> {
        let mut grids = vec![(250, 0.75, 1.15)];
        if dte <= FINE_GRID_MAX_DTE {
            grids.push((50, 0.975, 1.025));
        } else if dte <= MEDIUM_GRID_MAX_DTE {
            grids.push((100, 0.95, 1.05));
        }
        strike_grid(spot, &grids)
    }
}

/// Every multiple of each step (in tenths of a point) between its two
/// fractions of `spot`, merged and ascending. Whole multiples, so a 7750 spot
/// gives 7560..=7940 on the 5-point grid rather than 7556.25 + 5k.
fn strike_grid(spot: f64, grids: &[(i32, f64, f64)]) -> Vec<Decimal> {
    let mut tenths = BTreeSet::new();
    for (step, low, high) in grids {
        let points = f64::from(*step) / 10.0;
        let (low, high) = (low * spot, high * spot);
        if !(low.is_finite() && high.is_finite()) {
            continue;
        }
        let first = (low / points).ceil() as i64;
        let last = (high / points).floor() as i64;
        tenths.extend((first.max(1)..=last).map(|k| k * i64::from(*step)));
    }
    tenths
        .into_iter()
        .map(|k| Decimal::new(k, 1).normalize())
        .collect()
}

/// A plausible, wholly made-up count (volume, open interest): a function of
/// the contract alone, so it is the same at every spot and instant.
fn made_up_interest(contract: &OptionContract, salt: u64) -> u64 {
    let strike = (contract.strike * Decimal::TEN)
        .trunc()
        .to_u64()
        .unwrap_or_default();
    let day = u64::from(contract.expiry.num_days_from_ce().unsigned_abs());
    let side = u64::from(contract.right == Right::Put);
    let mixed = (strike * 31 + day * 7 + side)
        .wrapping_mul(salt)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // Round-dollar strikes trade more, as they do.
    let popular = if strike.is_multiple_of(100) { 5 } else { 1 };
    popular * (5 + (mixed >> 48) % 900)
}

/// The last Monday-to-Friday of `day`'s month.
fn last_weekday_of_month(day: NaiveDate) -> NaiveDate {
    let (year, month) = if day.month() == 12 {
        (day.year() + 1, 1)
    } else {
        (day.year(), day.month() + 1)
    };
    let mut last = NaiveDate::from_ymd_opt(year, month, 1)
        .and_then(|d| d.pred_opt())
        .unwrap_or(day);
    while matches!(last.weekday(), Weekday::Sat | Weekday::Sun) {
        last = last.pred_opt().unwrap_or(last);
    }
    last
}

#[async_trait]
impl SpotSource for FixtureSource {
    fn name(&self) -> &'static str {
        provider::FIXTURE
    }

    async fn spot(&self, underlying: &str) -> Result<UnderlyingQuote> {
        let config = self.require(underlying)?;
        Ok(UnderlyingQuote {
            symbol: underlying.to_string(),
            last: f64_to_decimal(round_to_cent(config.spot)).unwrap_or_default(),
            change: f64_to_decimal(round_to_cent(config.change)),
            as_of: self.clock.now(),
        })
    }

    /// Made up from the configuration alone: the open a quarter of the way
    /// from the previous close to the spot, the high and low 0.4 % of the spot
    /// beyond the two. The session is today's, or the last one there was.
    async fn day_range(&self, underlying: &str) -> Result<DayRange> {
        let config = self.require(underlying)?;
        let spot = config.spot;
        let open = spot - config.change + 0.25 * config.change;
        let cents = |v: f64| f64_to_decimal(round_to_cent(v));
        let now = self.clock.now();
        let today = market_date(&self.calendar, now);
        let session = if self.calendar.is_open(now) {
            today
        } else {
            self.calendar.prior_close_date(now).unwrap_or(today)
        };
        Ok(DayRange {
            open: cents(open),
            high: cents(open.max(spot) + 0.004 * spot),
            low: cents(open.min(spot) - 0.004 * spot),
            session,
        })
    }

    fn health(&self) -> Health {
        Health::Degraded(FIXTURE_REASON.to_string())
    }
}

#[async_trait]
impl OptionQuoteSource for FixtureSource {
    fn name(&self) -> &'static str {
        provider::FIXTURE
    }

    async fn quotes(&self, contracts: &[OptionContract]) -> Result<Vec<OptionQuote>> {
        let now = self.clock.now();
        self.known_quotes(contracts, |config, c| config.quote(c, config.spot, now))
    }

    fn health(&self) -> Health {
        Health::Degraded(FIXTURE_REASON.to_string())
    }

    async fn expirations(&self, underlying: &str) -> Result<Vec<ChainExpiry>> {
        let today = market_date(&self.calendar, self.clock.now());
        Ok(self
            .require(underlying)?
            .listed_expirations(today, &self.calendar))
    }

    /// The whole expiry, whatever the window: pricing a strike costs nothing
    /// here, so there is no reason to behave like a per-symbol provider.
    async fn chain(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        _window: Option<(Decimal, Decimal)>,
    ) -> Result<Vec<OptionQuote>> {
        let now = self.clock.now();
        let config = self.require(underlying)?;
        self.chain_quotes(config, expiry, config.spot, now)
    }
}

impl FixtureSource {
    /// Every strike of one listed expiry, both rights, priced at `spot` and
    /// `now` — the live chain and the historical one are this one function.
    fn chain_quotes(
        &self,
        config: &FixtureConfig,
        expiry: &ChainExpiry,
        spot: f64,
        now: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        let today = market_date(&self.calendar, now);
        let underlying = &config.underlying;
        let Some(listed) = config
            .listed_expirations(today, &self.calendar)
            .into_iter()
            .find(|e| e.expiry == expiry.expiry && e.root == expiry.root)
        else {
            return Err(MarketDataError::NoData {
                provider: provider::FIXTURE,
                detail: format!("{underlying} {} {}", expiry.root, expiry.expiry),
            });
        };
        let mut quotes = Vec::new();
        for strike in config.strikes_around(spot, listed.dte(today)) {
            for right in [Right::Call, Right::Put] {
                let contract = OptionContract {
                    underlying: underlying.clone(),
                    root: listed.root.clone(),
                    expiry: listed.expiry,
                    settlement: listed.settlement,
                    strike,
                    right,
                    multiplier: 100,
                };
                quotes.push(config.quote(&contract, spot, now));
            }
        }
        Ok(quotes)
    }

    /// The synthetic index level at `at`, rounded to cents (see
    /// [`FixtureSource::with_history_anchor`]): the configured spot exactly
    /// at the anchor, or always when there is no anchor.
    #[must_use]
    pub fn history_spot(&self, at: DateTime<Utc>) -> f64 {
        self.history_level(&self.config, at)
    }

    /// [`FixtureSource::history_spot`] for any symbol this source holds:
    /// every one moves by the same fraction, so XSP keeps its distance from
    /// SPX ÷ 10.
    #[must_use]
    pub fn history_spot_of(&self, underlying: &str, at: DateTime<Utc>) -> Option<f64> {
        Some(self.history_level(self.config_of(underlying)?, at))
    }

    fn history_level(&self, config: &FixtureConfig, at: DateTime<Utc>) -> f64 {
        let base = config.spot;
        let Some(anchor) = self.history_anchor else {
            return round_to_cent(base);
        };
        // Milliseconds rather than whole seconds so two instants a fraction
        // apart are not the same level; exact at the anchor (d = 0).
        #[allow(clippy::cast_precision_loss)]
        let days = (at - anchor).num_milliseconds() as f64 / 86_400_000.0;
        round_to_cent(base * (1.0 + 0.010 * (1.7 * days).sin() + 0.004 * (7.3 * days).sin()))
    }

    /// Refuse an instant before the history starts, naming where it does.
    fn check_history(&self, at: DateTime<Utc>) -> Result<()> {
        match HistorySource::earliest(self) {
            Some(earliest) if at < earliest => {
                let first = earliest.with_timezone(&self.calendar.tz);
                Err(MarketDataError::NoHistory {
                    provider: provider::FIXTURE,
                    detail: format!(
                        "the synthetic history starts on {} at {} New York time",
                        first.format("%Y-%m-%d"),
                        first.format("%H:%M")
                    ),
                })
            }
            _ => Ok(()),
        }
    }
}

/// How far back the fixture's synthetic history reaches from its anchor: a
/// year and a day, so a whole year of the demo book's past is reachable.
pub const HISTORY_DAYS: i64 = 366;

#[async_trait]
impl HistorySource for FixtureSource {
    fn name(&self) -> &'static str {
        provider::FIXTURE
    }

    fn health(&self) -> Health {
        Health::Degraded(FIXTURE_REASON.to_string())
    }

    fn earliest(&self) -> Option<DateTime<Utc>> {
        self.history_anchor
            .map(|anchor| anchor - Duration::days(HISTORY_DAYS))
    }

    /// `change` is measured from the close of the trading day before `at`'s
    /// market date — the day's change a feed would have shown at `at`.
    async fn spot_at(&self, underlying: &str, at: DateTime<Utc>) -> Result<UnderlyingQuote> {
        self.check_history(at)?;
        let config = self.require(underlying)?;
        let spot = self.history_level(config, at);
        let previous =
            wingspan_core::calendar::previous_trading_day(market_date(&self.calendar, at));
        let prior_close = self.history_level(
            config,
            wingspan_core::calendar::close_instant(previous).with_timezone(&Utc),
        );
        Ok(UnderlyingQuote {
            symbol: underlying.to_string(),
            last: f64_to_decimal(spot).unwrap_or_default(),
            change: f64_to_decimal(round_to_cent(spot - prior_close)),
            as_of: at,
        })
    }

    async fn quotes_at(
        &self,
        contracts: &[OptionContract],
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        self.check_history(at)?;
        self.known_quotes(contracts, |config, c| {
            config.quote(c, self.history_level(config, at), at)
        })
    }

    async fn expirations_at(
        &self,
        underlying: &str,
        at: DateTime<Utc>,
    ) -> Result<Vec<ChainExpiry>> {
        self.check_history(at)?;
        Ok(self
            .require(underlying)?
            .listed_expirations(market_date(&self.calendar, at), &self.calendar))
    }

    async fn chain_at(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        _window: Option<(Decimal, Decimal)>,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        self.check_history(at)?;
        let config = self.require(underlying)?;
        self.chain_quotes(config, expiry, self.history_level(config, at), at)
    }

    /// The synthetic level at `date`'s closing instant (13:00 New York on an
    /// early-close day); `None` for a day the market did not trade.
    async fn close_on(&self, underlying: &str, date: NaiveDate) -> Result<Option<f64>> {
        let config = self.require(underlying)?;
        if !is_trading_day(date) {
            return Ok(None);
        }
        let close = wingspan_core::calendar::close_instant(date).with_timezone(&Utc);
        self.check_history(close)?;
        Ok(Some(self.history_level(config, close)))
    }
}

/// Never let a demo pretend to be live.
const FIXTURE_REASON: &str = "synthetic fixture prices (demo mode), not live market data";

fn decimal_to_f64(d: Decimal) -> f64 {
    d.to_f64().unwrap_or_default()
}

pub(crate) fn f64_to_decimal(v: f64) -> Option<Decimal> {
    Decimal::from_f64(v).map(|d| d.round_dp(4).normalize())
}

fn round_to_cent(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rust_decimal_macros::dec;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 31, 17, 0, 0).unwrap()
    }

    fn contract(strike: Decimal, right: Right, expiry: (i32, u32, u32)) -> OptionContract {
        OptionContract {
            underlying: "SPX".into(),
            root: "SPX".into(),
            expiry: NaiveDate::from_ymd_opt(expiry.0, expiry.1, expiry.2).unwrap(),
            settlement: Settlement::Am,
            strike,
            right,
            multiplier: 100,
        }
    }

    #[test]
    fn atm_vol_decays_from_short_to_long() {
        let c = FixtureConfig::default();
        assert!(c.atm_vol(0.01) > c.atm_vol(0.5));
        assert!(c.atm_vol(0.5) > c.atm_vol(3.0));
        approx::assert_relative_eq!(c.atm_vol(0.0), c.atm_short, epsilon = 1e-12);
        approx::assert_relative_eq!(c.atm_vol(50.0), c.atm_long, epsilon = 1e-6);
    }

    #[test]
    fn the_smile_is_skewed_and_never_degenerate() {
        let c = FixtureConfig::default();
        let t = 1.0;
        let atm = c.iv_at(0.0, t);
        approx::assert_relative_eq!(atm, c.atm_vol(t), epsilon = 1e-12);
        // Downside is bid over the upside at equal log-distance.
        assert!(c.iv_at(-0.2, t) > c.iv_at(0.2, t));
        // Monotone through the put wing, and both wings eventually rise.
        let mut prev = atm;
        for i in 1..=20 {
            let iv = c.iv_at(-0.02 * f64::from(i), t);
            assert!(iv > prev, "put wing not monotone at {i}");
            prev = iv;
        }
        assert!(c.iv_at(0.6, t) > c.iv_at(0.1, t), "call wing must turn up");
        for k in [-1.5, -0.3, 0.0, 0.3, 1.5] {
            for t in [0.02, 0.25, 1.5, 3.0] {
                let iv = c.iv_at(k, t);
                assert!(iv > VOL_MIN && iv < VOL_MAX, "iv {iv} out of bounds");
            }
        }
    }

    #[test]
    fn shape_matches_the_real_statement_ballpark() {
        // Solving the real 2026-08-28 statement's FEB-27 marks gives roughly
        // 23 % at 6500, 15 % near the money and 14-15 % in the upper call
        // wing. The fixture has to land in that neighbourhood or the demo
        // screenshots and golden curves are quietly unrealistic.
        let c = FixtureConfig::default();
        let iv = |strike: i64, right| {
            c.iv(
                &contract(Decimal::from(strike), right, (2027, 2, 19)),
                now(),
            )
        };
        let p6500 = iv(6500, Right::Put);
        let p7500 = iv(7500, Right::Put);
        let c8375 = iv(8375, Right::Call);
        assert!((0.19..0.26).contains(&p6500), "6500 put iv {p6500}");
        assert!((0.14..0.19).contains(&p7500), "7500 put iv {p7500}");
        assert!((0.12..0.17).contains(&c8375), "8375 call iv {c8375}");
        assert!(p6500 > p7500 && p7500 > c8375);

        // A near-dated far-OTM put is rich, not absurd: linear wings in total
        // variance are what keep this out of the hundreds of percent.
        let short_wing = c.iv(&contract(dec!(5450), Right::Put, (2026, 10, 16)), now());
        assert!(
            (0.30..0.60).contains(&short_wing),
            "OCT 5450 put iv {short_wing}"
        );
    }

    #[tokio::test]
    async fn quotes_are_deterministic_two_sided_and_nickel_quoted() {
        let src = FixtureSource::default().with_clock(Arc::new(crate::clock::FixedClock(now())));
        let legs = vec![
            contract(dec!(7325), Right::Put, (2027, 2, 19)),
            contract(dec!(8200), Right::Call, (2027, 2, 19)),
        ];
        let a = src.quotes(&legs).await.unwrap();
        let b = src.quotes(&legs).await.unwrap();
        assert_eq!(a, b, "the fixture must be deterministic");
        assert_eq!(a.len(), 2);
        for q in &a {
            let (bid, ask, mark) = (q.bid.unwrap(), q.ask.unwrap(), q.mark.unwrap());
            assert!(bid <= mark && mark <= ask, "{bid} {mark} {ask}");
            assert!(q.iv_hint.unwrap() > 0.0);
            assert!(q.greeks_hint.unwrap().delta.is_some());
            // A nickel grid: 20 * price is a whole number.
            let twenty = mark * dec!(20);
            assert_eq!(twenty, twenty.round(), "mark {mark} is off the nickel grid");
        }
        // The put is worth more than the call struck the same distance away.
        assert!(a[0].mark.unwrap() > dec!(100));
    }

    #[tokio::test]
    async fn an_expired_contract_is_worth_its_intrinsic() {
        let src = FixtureSource::default().with_clock(Arc::new(crate::clock::FixedClock(now())));
        let expired = contract(dec!(8000), Right::Put, (2026, 8, 21));
        let q = &src.quotes(std::slice::from_ref(&expired)).await.unwrap()[0];
        assert!(q.iv_hint.is_none());
        approx::assert_relative_eq!(
            q.mark.unwrap().to_f64().unwrap(),
            8000.0 - 7750.0,
            epsilon = 0.05
        );
    }

    /// The demo clock: `wingspan_app::demo` pins 2026-08-31 12:00 New York.
    fn demo_source() -> FixtureSource {
        FixtureSource::default().with_clock(Arc::new(crate::clock::FixedClock(
            Utc.with_ymd_and_hms(2026, 8, 31, 16, 0, 0).unwrap(),
        )))
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    /// Every contract in the demo book (`fixtures/demo/legs.csv`, written by
    /// `scripts/make_demo_book.py`), open and closed — read from the file
    /// itself so a regenerated book cannot drift off the chain unnoticed.
    fn demo_book() -> Vec<OptionContract> {
        let csv = include_str!("../../../fixtures/demo/legs.csv");
        let mut lines = csv.lines();
        let header: Vec<&str> = lines.next().unwrap().split(',').collect();
        let column = header.iter().position(|h| *h == "OCC Symbol").unwrap();
        lines
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let code = l.split(',').nth(column).unwrap();
                OptionContract::from_tos_code_any(code, 100).unwrap()
            })
            .collect()
    }

    /// The demo book's SPX group, each contract as its pricing proxy: the XSP
    /// hedge is the SPXW put at ten times its strike.
    fn demo_contracts() -> Vec<OptionContract> {
        let contracts: Vec<OptionContract> = demo_book()
            .iter()
            .map(OptionContract::proxy_contract)
            .filter(|c| c.underlying == "SPX")
            .collect();
        assert!(contracts.len() >= 7, "the demo book shrank: {contracts:?}");
        assert!(
            contracts.iter().any(|c| c.root == "SPXW"),
            "the XSP hedge is quoted as its SPXW proxy: {contracts:?}"
        );
        contracts
    }

    #[tokio::test]
    async fn the_demo_books_expiries_are_listed_as_am_monthlies() {
        let src = demo_source();
        let listed = src.expirations("SPX").await.unwrap();
        for date in [day(2026, 9, 18), day(2026, 10, 16), day(2026, 11, 20)] {
            let monthly = listed
                .iter()
                .find(|e| e.expiry == date && e.root == "SPX")
                .unwrap_or_else(|| panic!("{date} SPX is not listed"));
            assert_eq!(monthly.settlement, Settlement::Am);
            assert_eq!(monthly.kind, ExpiryKind::Monthly);
            // And the PM weekly on the same third Friday, listed after it.
            let weekly = listed
                .iter()
                .position(|e| e.expiry == date && e.root == "SPXW")
                .unwrap();
            let am = listed.iter().position(|e| e == monthly).unwrap();
            assert!(am < weekly, "SPX sorts before SPXW on {date}");
            assert_eq!(listed[weekly].kind, ExpiryKind::Weekly);
            assert_eq!(listed[weekly].settlement, Settlement::Pm);
        }
        // Every demo contract's own expiry is among them.
        for c in demo_contracts() {
            assert!(
                listed.iter().any(|e| e.contains(&c)),
                "{} has no listed expiry",
                c.to_tos_code()
            );
        }
    }

    #[test]
    fn the_listing_follows_the_spx_pattern() {
        let src = demo_source();
        let today = day(2026, 8, 31);
        let listed = src.listed_expirations(today);
        assert!(
            listed.windows(2).all(|w| w[0] < w[1]),
            "sorted, no duplicates"
        );
        let find = |d: NaiveDate, root: &str| {
            listed
                .iter()
                .find(|e| e.expiry == d && e.root == root)
                .map(|e| e.kind)
        };
        // Today itself is listed (0 DTE), a Tuesday is a daily, a Friday a
        // weekly, and weekends never.
        assert_eq!(find(today, "SPXW"), Some(ExpiryKind::Daily));
        assert_eq!(find(day(2026, 9, 1), "SPXW"), Some(ExpiryKind::Daily));
        assert_eq!(find(day(2026, 9, 4), "SPXW"), Some(ExpiryKind::Weekly));
        assert_eq!(find(day(2026, 9, 5), "SPXW"), None);
        // Past the daily horizon only Fridays...
        assert_eq!(find(day(2026, 10, 14), "SPXW"), None);
        assert_eq!(find(day(2026, 10, 23), "SPXW"), Some(ExpiryKind::Weekly));
        // ...and past the weekly horizon only the monthlies and quarterlies.
        assert_eq!(find(day(2027, 3, 5), "SPXW"), None);
        assert_eq!(find(day(2027, 3, 19), "SPX"), Some(ExpiryKind::Monthly));
        assert_eq!(find(day(2028, 8, 18), "SPX"), Some(ExpiryKind::Monthly));
        assert_eq!(find(day(2028, 9, 15), "SPX"), None, "past two years");
        // Quarter ends: Sep 30 is already a daily; Dec 31 and Mar 31 are
        // quarterlies; Sep 30 2027 is beyond a year.
        assert_eq!(find(day(2026, 9, 30), "SPXW"), Some(ExpiryKind::Daily));
        assert_eq!(find(day(2026, 12, 31), "SPXW"), Some(ExpiryKind::Quarterly));
        assert_eq!(find(day(2027, 3, 31), "SPXW"), Some(ExpiryKind::Quarterly));
        assert_eq!(find(day(2027, 9, 30), "SPXW"), None);
        // Nothing before today.
        assert!(listed.iter().all(|e| e.expiry >= today));
    }

    #[test]
    fn calendar_holidays_are_never_listed() {
        let mut calendar = MarketCalendar::default();
        calendar.holidays.insert(day(2026, 9, 7)); // Labor Day
        let src = demo_source().with_calendar(calendar);
        let listed = src.listed_expirations(day(2026, 8, 31));
        assert!(listed.iter().all(|e| e.expiry != day(2026, 9, 7)));
        assert!(demo_source()
            .listed_expirations(day(2026, 8, 31))
            .iter()
            .any(|e| e.expiry == day(2026, 9, 7)));
    }

    #[test]
    fn the_strike_grid_gets_denser_near_the_money_as_expiry_nears() {
        let src = demo_source();
        let far = src.chain_strikes(200);
        assert_eq!(far.first(), Some(&dec!(5825)), "0.75 x 7750 = 5812.5");
        assert_eq!(far.last(), Some(&dec!(8900)), "1.15 x 7750 = 8912.5");
        assert!(far.iter().all(|k| (k % dec!(25)).is_zero()));
        assert!(far.windows(2).all(|w| w[0] < w[1]));

        let near = src.chain_strikes(18);
        assert!(near.contains(&dec!(7755)) && near.contains(&dec!(7560)));
        assert!(near.contains(&dec!(7940)) && !near.contains(&dec!(7945)));
        assert!(!near.contains(&dec!(7555)));

        let mid = src.chain_strikes(46);
        assert!(mid.contains(&dec!(7370)) && mid.contains(&dec!(8130)));
        assert!(!mid.contains(&dec!(7755)) && !mid.contains(&dec!(8140)));
        assert_eq!(src.chain_strikes(61), far);
    }

    #[tokio::test]
    async fn every_demo_leg_is_on_its_chain_at_the_snapshot_mark() {
        let src = demo_source();
        let listed = src.expirations("SPX").await.unwrap();
        let book = demo_contracts();
        let snapshot_quotes = src.quotes(&book).await.unwrap();
        for (contract, quote) in book.iter().zip(&snapshot_quotes) {
            let expiry = listed.iter().find(|e| e.contains(contract)).unwrap();
            let chain = src.chain("SPX", expiry, None).await.unwrap();
            let on_chain = chain
                .iter()
                .find(|q| q.contract == *contract)
                .unwrap_or_else(|| panic!("{} is not on its chain", contract.to_tos_code()));
            // One pricing path: the chain and the positions table agree.
            assert_eq!(on_chain, quote);
            assert_eq!(on_chain.volume, None);
            assert_eq!(on_chain.open_interest, None);
        }
    }

    /// The same on every contract's own symbol: the XSP hedge on XSP's chain,
    /// a stock's legs on the stock's.
    #[tokio::test]
    async fn every_demo_leg_is_on_the_chain_of_its_own_symbol() {
        let src = FixtureSource::demo().with_clock(demo_source().clock);
        for contract in demo_book() {
            let symbol = contract.underlying.as_str();
            let listed = src.expirations(symbol).await.unwrap();
            let expiry = listed
                .iter()
                .find(|e| e.contains(&contract))
                .unwrap_or_else(|| panic!("{} has no listed expiry", contract.to_tos_code()));
            let chain = src.chain(symbol, expiry, None).await.unwrap();
            let quotes = src.quotes(std::slice::from_ref(&contract)).await.unwrap();
            assert!(chain.contains(&quotes[0]), "{}", contract.to_tos_code());
        }
    }

    #[tokio::test]
    async fn a_chain_is_both_rights_on_every_strike_and_deterministic() {
        let src = demo_source();
        let oct = ChainExpiry {
            expiry: day(2026, 10, 16),
            root: "SPX".into(),
            settlement: Settlement::Am,
            kind: ExpiryKind::Monthly,
        };
        let a = src.chain("SPX", &oct, None).await.unwrap();
        let b = src.chain("SPX", &oct, None).await.unwrap();
        assert_eq!(a, b, "the fixture chain must be deterministic");
        assert_eq!(a.len(), 2 * src.chain_strikes(46).len());
        assert!(a.iter().all(|q| oct.contains(&q.contract)
            && q.contract.settlement == Settlement::Am
            && q.mark.is_some()));
        let first = src.expirations("SPX").await.unwrap();
        assert_eq!(first, src.expirations("SPX").await.unwrap());
    }

    #[tokio::test]
    async fn an_unlisted_expiry_has_no_chain() {
        let src = demo_source();
        // A Saturday, and an AM root on a date with only a PM listing.
        for (date, root) in [(day(2026, 9, 19), "SPXW"), (day(2026, 9, 25), "SPX")] {
            let expiry = ChainExpiry {
                expiry: date,
                root: root.into(),
                settlement: Settlement::Pm,
                kind: ExpiryKind::Weekly,
            };
            let err = src.chain("SPX", &expiry, None).await.unwrap_err();
            assert!(matches!(err, MarketDataError::NoData { .. }), "{err}");
        }
    }

    /// All three demo symbols, on the demo clock.
    fn demo_symbols() -> FixtureSource {
        FixtureSource::demo()
            .with_clock(Arc::new(crate::clock::FixedClock(ny(2026, 8, 31, 12, 0))))
            .with_history_anchor(ny(2026, 8, 31, 12, 0))
    }

    fn code(tos: &str) -> OptionContract {
        OptionContract::from_tos_code_any(tos, 100).unwrap()
    }

    #[tokio::test]
    async fn adding_symbols_changes_nothing_about_spx() {
        let (alone, demo) = (anchored(), demo_symbols());
        assert_eq!(
            alone.spot("SPX").await.unwrap(),
            demo.spot("SPX").await.unwrap()
        );
        let listed = alone.expirations("SPX").await.unwrap();
        assert_eq!(listed, demo.expirations("SPX").await.unwrap());
        for expiry in listed.iter().step_by(9) {
            assert_eq!(
                alone.chain("SPX", expiry, None).await.unwrap(),
                demo.chain("SPX", expiry, None).await.unwrap()
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_symbol_is_refused_by_every_method_and_never_priced_off_spx() {
        let demo = demo_symbols();
        let at = ny(2026, 8, 24, 11, 15);
        let expiry = demo.expirations("SPX").await.unwrap().remove(0);
        let aapl = [code("AAPL261016C200")];
        let errors = [
            demo.spot("AAPL").await.unwrap_err(),
            demo.quotes(&aapl).await.unwrap_err(),
            demo.expirations("AAPL").await.unwrap_err(),
            demo.chain("AAPL", &expiry, None).await.unwrap_err(),
            demo.spot_at("AAPL", at).await.unwrap_err(),
            demo.quotes_at(&aapl, at).await.unwrap_err(),
            demo.expirations_at("AAPL", at).await.unwrap_err(),
            demo.chain_at("AAPL", &expiry, None, at).await.unwrap_err(),
            demo.close_on("AAPL", day(2026, 8, 21)).await.unwrap_err(),
        ];
        for err in errors {
            assert!(matches!(err, MarketDataError::NoData { .. }), "{err}");
            assert!(
                err.to_string()
                    .contains("the demo has prices for SPX, XSP and ACME only"),
                "{err}"
            );
        }
        // Among known contracts it is simply not quoted.
        let mixed = [aapl[0].clone(), code("ACME261016P175")];
        assert_eq!(demo.quotes(&mixed).await.unwrap().len(), 1);
        assert!(demo.quotes(&[]).await.unwrap().is_empty());
        // The default fixture is SPX alone: no XSP either.
        let err = anchored().spot("XSP").await.unwrap_err();
        assert!(
            err.to_string().contains("the demo has prices for SPX only"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn xsp_lists_one_pm_root_and_quotes_its_own_market_to_the_cent() {
        let demo = demo_symbols();
        let spot = demo.spot("XSP").await.unwrap();
        assert_eq!((spot.last, spot.change), (dec!(775.03), Some(dec!(-1.25))));
        let listed = demo.expirations("XSP").await.unwrap();
        assert!(listed.windows(2).all(|w| w[0].expiry < w[1].expiry));
        assert!(listed
            .iter()
            .all(|e| e.root == "XSP" && e.settlement == Settlement::Pm));
        let kind = |date| listed.iter().find(|e| e.expiry == date).map(|e| e.kind);
        assert_eq!(kind(day(2026, 9, 1)), Some(ExpiryKind::Daily));
        assert_eq!(kind(day(2026, 9, 4)), Some(ExpiryKind::Weekly));
        assert_eq!(kind(day(2026, 9, 18)), Some(ExpiryKind::Monthly));
        assert_eq!(kind(day(2027, 3, 31)), Some(ExpiryKind::Quarterly));
        // Friday 2027-01-01 is a holiday, so its week ends on the Thursday.
        assert_eq!(kind(day(2026, 12, 31)), Some(ExpiryKind::Weekly));
        // Juneteenth 2027 closes the third Friday: the Thursday is the monthly.
        assert_eq!(kind(day(2027, 6, 17)), Some(ExpiryKind::Monthly));
        assert_eq!(kind(day(2027, 6, 18)), None);

        let expiry = listed
            .iter()
            .find(|e| e.expiry == day(2026, 10, 16))
            .unwrap();
        let chain = demo.chain("XSP", expiry, None).await.unwrap();
        let find = |strike| chain.iter().find(|q| q.contract.strike == strike);
        assert!(find(dec!(750)).is_some() && find(dec!(741)).is_some());
        assert!(find(dec!(731)).is_none() && find(dec!(730)).is_some());
        assert!(chain
            .iter()
            .all(|q| q.volume.is_some_and(|v| v > 0) && q.open_interest.is_some_and(|v| v > 0)));
        // Not SPXW ÷ 10: dearer by the extra vol, and to the cent.
        let own = &demo.quotes(&[code("XSP261016P750")]).await.unwrap()[0];
        let proxy = &demo.quotes(&[code("SPXW261016P7500")]).await.unwrap()[0];
        assert!(own.mark.unwrap() * dec!(10) > proxy.mark.unwrap());
        assert_eq!(own.mark.unwrap(), own.mark.unwrap().round_dp(2));
        assert!(proxy.volume.is_none());
        // The demo book's hedge is on its chain.
        let hedge = code("XSP261218P650");
        let december = listed.iter().find(|e| e.contains(&hedge)).unwrap();
        let chain = demo.chain("XSP", december, None).await.unwrap();
        assert!(chain.iter().any(|q| q.contract == hedge));
    }

    #[tokio::test]
    async fn acme_is_a_stock_with_friday_expirations_and_its_own_grid() {
        let demo = demo_symbols();
        let spot = demo.spot("ACME").await.unwrap();
        assert_eq!((spot.last, spot.change), (dec!(187.5), Some(dec!(1.85))));
        let listed = demo.expirations("ACME").await.unwrap();
        assert!(listed
            .iter()
            .all(|e| e.root == "ACME" && e.settlement == Settlement::Pm));
        let near: Vec<NaiveDate> = listed
            .iter()
            .map(|e| e.expiry)
            .take_while(|e| *e <= day(2026, 10, 26))
            .collect();
        assert_eq!(near.len(), 8, "every Friday to 56 days: {near:?}");
        assert!(listed
            .iter()
            .filter(|e| e.expiry > day(2026, 10, 26))
            .all(|e| e.kind == ExpiryKind::Monthly));

        let october = listed
            .iter()
            .find(|e| e.expiry == day(2026, 10, 16))
            .unwrap();
        assert_eq!(october.kind, ExpiryKind::Monthly);
        let chain = demo.chain("ACME", october, None).await.unwrap();
        let strikes: BTreeSet<Decimal> = chain.iter().map(|q| q.contract.strike).collect();
        for held in [dec!(175), dec!(165), dec!(192.5), dec!(186)] {
            assert!(strikes.contains(&held), "{held}");
        }
        assert!(!strikes.contains(&dec!(164)), "outside the 1-point band");
        assert_eq!(strikes.first(), Some(&dec!(122.5)));
        assert_eq!(strikes.last(), Some(&dec!(252.5)));
    }

    #[tokio::test]
    async fn every_symbols_history_shares_the_anchor() {
        let demo = demo_symbols();
        let at = ny(2026, 8, 24, 11, 15);
        for symbol in ["SPX", "XSP", "ACME"] {
            let live = demo.spot(symbol).await.unwrap().last;
            let anchor = demo.spot_at(symbol, present_at()).await.unwrap().last;
            assert_eq!(live, anchor, "{symbol}");
            let then = demo.spot_at(symbol, at).await.unwrap().last;
            assert_eq!(
                then.to_f64().unwrap(),
                demo.history_spot_of(symbol, at).unwrap()
            );
            let close = demo.close_on(symbol, day(2026, 8, 21)).await.unwrap();
            assert_eq!(
                close,
                demo.history_spot_of(symbol, ny(2026, 8, 21, 16, 0)),
                "{symbol}"
            );
        }
        let ratio = demo.history_spot_of("XSP", at).unwrap() / demo.history_spot(at);
        assert!((ratio - 0.1).abs() < 1e-4, "{ratio}");
        assert_eq!(demo.history_spot_of("AAPL", at), None);
    }

    fn present_at() -> DateTime<Utc> {
        ny(2026, 8, 31, 12, 0)
    }

    fn ny(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        chrono_tz::America::New_York
            .with_ymd_and_hms(y, m, d, h, mi, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// The demo present, 2026-08-31 12:00 New York, as the history anchor.
    fn anchored() -> FixtureSource {
        demo_source().with_history_anchor(ny(2026, 8, 31, 12, 0))
    }

    /// The refactor that gave the pricing path a spot argument must not move
    /// a single live number: the goldens and the contract dump depend on it.
    #[test]
    fn the_live_quote_is_the_spot_aware_quote_at_the_configured_spot() {
        let src = demo_source();
        for c in demo_contracts() {
            for at in [now(), ny(2026, 9, 18, 9, 30), ny(2026, 12, 1, 15, 0)] {
                assert_eq!(src.quote_at(&c, at), src.quote_at_spot(&c, 7750.0, at));
            }
        }
        let config = FixtureConfig::default();
        let c = contract(dec!(7325), Right::Put, (2027, 2, 19));
        assert_eq!(
            config.iv(&c, now()).to_bits(),
            config.iv_from(&c, config.spot, now()).to_bits()
        );
        assert_eq!(
            src.chain_strikes(18),
            FixtureSource::chain_strikes_around(7750.0, 18)
        );
    }

    #[test]
    fn the_history_meets_the_live_spot_at_the_anchor_and_wanders_either_side() {
        let src = anchored();
        let anchor = ny(2026, 8, 31, 12, 0);
        assert_eq!(src.history_anchor(), Some(anchor));
        assert_eq!(
            src.history_spot(anchor),
            7750.0,
            "exactly live at the anchor"
        );
        let mut levels = BTreeSet::new();
        for days in -30..=0 {
            for hour in [10, 12, 15] {
                let at = ny(2026, 8, 31, hour, 0) + Duration::days(days);
                let level = src.history_spot(at);
                assert!(
                    (7750.0 * 0.985..=7750.0 * 1.015).contains(&level),
                    "{at}: {level}"
                );
                assert_eq!(level, round_to_cent(level), "cents");
                levels.insert((level * 100.0) as i64);
            }
        }
        assert!(
            levels.len() > 80,
            "a wander, not a constant: {}",
            levels.len()
        );
        // An hour and a day both visibly move it.
        assert_ne!(
            src.history_spot(anchor),
            src.history_spot(anchor - Duration::hours(1))
        );
        assert_ne!(
            src.history_spot(anchor),
            src.history_spot(anchor - Duration::days(1))
        );
        // Deterministic.
        let at = ny(2026, 8, 24, 11, 15);
        assert_eq!(src.history_spot(at), anchored().history_spot(at));
        // With no anchor the history is the constant base spot.
        assert_eq!(demo_source().history_spot(at), 7750.0);
        assert_eq!(HistorySource::earliest(&demo_source()), None);
    }

    #[tokio::test]
    async fn spot_at_is_stamped_at_its_instant_with_the_change_since_the_prior_close() {
        let src = anchored();
        // Monday 2026-08-24 11:15 New York: the prior close is Friday's.
        let at = ny(2026, 8, 24, 11, 15);
        let quote = src.spot_at("SPX", at).await.unwrap();
        assert_eq!(quote.symbol, "SPX");
        assert_eq!(quote.as_of, at);
        assert_eq!(quote.last, f64_to_decimal(src.history_spot(at)).unwrap());
        let friday_close = src.history_spot(ny(2026, 8, 21, 16, 0));
        assert_eq!(
            quote.change,
            f64_to_decimal(round_to_cent(src.history_spot(at) - friday_close))
        );
        // At the anchor the level is the live one.
        let live = src.spot("SPX").await.unwrap();
        let travelled = src.spot_at("SPX", ny(2026, 8, 31, 12, 0)).await.unwrap();
        assert_eq!(travelled.last, live.last);
    }

    #[tokio::test]
    async fn historical_quotes_are_the_live_surface_at_the_historical_spot_and_instant() {
        let src = anchored();
        let book = demo_contracts();
        let at = ny(2026, 8, 24, 11, 15);
        let quotes = src.quotes_at(&book, at).await.unwrap();
        assert_eq!(quotes.len(), book.len());
        let spot = src.history_spot(at);
        for (c, q) in book.iter().zip(&quotes) {
            assert_eq!(*q, src.quote_at_spot(c, spot, at));
            assert_eq!(q.as_of, at);
        }
        // Different from live, and identical to live at the anchor.
        assert_ne!(quotes, src.quotes(&book).await.unwrap());
        assert_eq!(
            src.quotes_at(&book, ny(2026, 8, 31, 12, 0)).await.unwrap(),
            src.quotes(&book).await.unwrap(),
            "travelling to the present is Live"
        );
    }

    #[tokio::test]
    async fn the_historical_chain_is_listed_and_struck_as_of_its_day() {
        let src = anchored();
        let at = ny(2026, 8, 24, 11, 15);
        let listed = src.expirations_at("SPX", at).await.unwrap();
        assert_eq!(listed, src.listed_expirations(day(2026, 8, 24)));
        assert!(
            listed.iter().any(|e| e.expiry == day(2026, 8, 24)),
            "0 DTE that day"
        );
        assert!(listed.iter().all(|e| e.expiry >= day(2026, 8, 24)));

        let oct = listed
            .iter()
            .find(|e| e.expiry == day(2026, 10, 16) && e.root == "SPX")
            .unwrap()
            .clone();
        let chain = src.chain_at("SPX", &oct, None, at).await.unwrap();
        let spot = src.history_spot(at);
        let strikes = FixtureSource::chain_strikes_around(spot, oct.dte(day(2026, 8, 24)));
        assert_eq!(chain.len(), 2 * strikes.len());
        assert!(chain
            .iter()
            .all(|q| q.as_of == at && oct.contains(&q.contract)));
        let held = chain
            .iter()
            .find(|q| q.contract.strike == dec!(7500) && q.contract.right == Right::Put)
            .unwrap();
        assert_eq!(*held, src.quote_at_spot(&held.contract, spot, at));
        // An expiry that was not listed yet (or any more) has no chain.
        let gone = ChainExpiry {
            expiry: day(2026, 8, 21),
            root: "SPXW".into(),
            settlement: Settlement::Pm,
            kind: ExpiryKind::Weekly,
        };
        assert!(matches!(
            src.chain_at("SPX", &gone, None, at).await,
            Err(MarketDataError::NoData { .. })
        ));
    }

    #[tokio::test]
    async fn closes_are_the_history_at_each_sessions_closing_instant() {
        let src = anchored();
        assert_eq!(
            src.close_on("SPX", day(2026, 8, 21)).await.unwrap(),
            Some(src.history_spot(ny(2026, 8, 21, 16, 0)))
        );
        // An early close settles at 13:00.
        assert_eq!(
            src.close_on("SPX", day(2025, 11, 28)).await.unwrap(),
            Some(src.history_spot(ny(2025, 11, 28, 13, 0)))
        );
        // No session, no close: a Saturday and Labor Day.
        assert_eq!(src.close_on("SPX", day(2026, 8, 22)).await.unwrap(), None);
        assert_eq!(src.close_on("SPX", day(2025, 9, 1)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn before_the_first_date_there_is_no_history_and_it_says_where_it_starts() {
        let src = anchored();
        let earliest = HistorySource::earliest(&src).unwrap();
        assert_eq!(
            earliest,
            ny(2026, 8, 31, 12, 0) - Duration::days(HISTORY_DAYS)
        );
        assert_eq!(earliest, ny(2025, 8, 30, 12, 0));
        let before = earliest - Duration::minutes(1);
        let err = src.spot_at("SPX", before).await.unwrap_err();
        assert!(err.is_no_history());
        assert_eq!(err.provider(), provider::FIXTURE);
        assert_eq!(
            err.to_string(),
            "fixture: no historical data: the synthetic history starts on 2025-08-30 \
             at 12:00 New York time"
        );
        assert!(src
            .quotes_at(&demo_contracts(), before)
            .await
            .unwrap_err()
            .is_no_history());
        assert!(src
            .expirations_at("SPX", before)
            .await
            .unwrap_err()
            .is_no_history());
        let oct = src.listed_expirations(day(2025, 8, 29))[0].clone();
        assert!(src
            .chain_at("SPX", &oct, None, before)
            .await
            .unwrap_err()
            .is_no_history());
        assert!(src
            .close_on("SPX", day(2025, 8, 29))
            .await
            .unwrap_err()
            .is_no_history());
        // The first instant itself is served.
        assert!(src.spot_at("SPX", earliest).await.is_ok());
        assert!(matches!(HistorySource::health(&src), Health::Degraded(_)));
        assert_eq!(HistorySource::name(&src), provider::FIXTURE);
    }

    #[tokio::test]
    async fn the_day_range_brackets_the_spot_and_names_the_last_session() {
        let range = |at: DateTime<Utc>, symbol: &'static str| async move {
            let source = FixtureSource::demo().with_clock(Arc::new(crate::FixedClock(at)));
            source.day_range(symbol).await
        };
        let monday = day(2026, 8, 31);
        let spx = range(ny(2026, 8, 31, 12, 0), "SPX").await.unwrap();
        // Previous close 7762.50, spot 7750.
        assert_eq!(
            spx,
            DayRange {
                open: Some(dec!(7759.38)),
                high: Some(dec!(7790.38)),
                low: Some(dec!(7719)),
                session: monday,
            }
        );
        let acme = range(ny(2026, 8, 31, 12, 0), "ACME").await.unwrap();
        assert_eq!(
            (acme.open, acme.high, acme.low),
            (Some(dec!(186.11)), Some(dec!(188.25)), Some(dec!(185.36)))
        );
        for (at, session) in [
            (ny(2026, 8, 31, 18, 0), monday),
            (ny(2026, 8, 31, 8, 0), day(2026, 8, 28)),
            (ny(2026, 8, 30, 12, 0), day(2026, 8, 28)),
        ] {
            assert_eq!(range(at, "XSP").await.unwrap().session, session, "{at}");
        }
        assert!(range(ny(2026, 8, 31, 12, 0), "ZZZZ").await.is_err());
    }

    #[tokio::test]
    async fn the_fixture_never_claims_to_be_live() {
        let src = FixtureSource::default();
        assert!(matches!(SpotSource::health(&src), Health::Degraded(_)));
        let spot = src.spot("SPX").await.unwrap();
        assert_eq!(spot.symbol, "SPX");
        assert_eq!(spot.last, dec!(7750));
        assert_eq!(spot.change, Some(dec!(-12.5)));
    }
}
