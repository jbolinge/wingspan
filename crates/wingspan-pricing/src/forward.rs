//! Per-expiry forward calibration from put-call parity.
//!
//! For a European pair struck at `K` on the same expiry,
//!
//! ```text
//! C - P = DF * (F - K)   =>   F = K + (C - P) / DF
//! ```
//!
//! so one ATM call/put pair pins the forward without knowing the index's
//! dividend stream. We store the result as a continuous **carry** `b` with
//! `F = S * exp(b * t)`, not as a fixed forward, because the risk graph
//! reprices at other spots and other dates: carry rescales correctly for both,
//! a frozen forward would not.
//!
//! A pair is priced from provider marks or two-sided mids only: a quote that
//! has nothing but a last trade (a `0 x 0` market after the close) is left
//! out, since two lasts traded hours and spot levels apart misstate `C - P`.
//! When an expiry has no usable pair we fall back to the configured
//! `risk_free_rate - dividend_yield` and emit a
//! [`PricingWarning::ForwardFallback`]. The discount factor always uses the
//! configured rate — parity alone cannot separate `r` from `q`.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use wingspan_core::contract::{index_proxy, is_index, OptionContract, Right, Settlement};
use wingspan_core::market::{MarketSnapshot, OptionQuote};

use crate::time::{DayCount, ACT_365};
use crate::{iv, PricingParams, PricingWarning};

/// Largest continuous carry we will accept from a parity solve; anything
/// beyond this is a data problem, not a rate.
const MAX_CARRY: f64 = 0.5;

/// A stock's parity forward is also accepted this close to its spot, `|ln(F /
/// S)|`, whatever annualised carry that implies. A stock price can be 15
/// minutes older than the live option quotes; on a one-day expiry a 0.5 % gap
/// annualises far past [`MAX_CARRY`], yet it is the forward that is right and
/// the spot that is stale. An index is quoted live, so it gets no such slack.
const MAX_EQUITY_BASIS: f64 = 0.03;

/// Whether `quote` belongs to the market of `symbol` itself rather than to a
/// product quoted as a fraction of an index (XSP quotes in an SPX snapshot
/// have strikes near 775, not 7750, and a market of their own).
pub(crate) fn is_main_quote(symbol: &str, quote: &OptionQuote) -> bool {
    let underlying = quote.contract.underlying.as_str();
    underlying == symbol || index_proxy(underlying).is_none()
}

/// Where an expiry's carry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardSource {
    /// Solved from an ATM call/put pair.
    Parity,
    /// Supplied ready-made on the snapshot.
    Provided,
    /// Configured `risk_free_rate - dividend_yield`.
    Configured,
}

/// One calibrated expiry.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CarryPoint {
    /// Continuous carry `b` such that `F = S * exp(b * t)`.
    pub carry: f64,
    pub source: ForwardSource,
    /// The forward at calibration time.
    pub forward: f64,
    /// Year fraction at calibration time.
    pub t: f64,
    /// Strike of the pair used (parity only).
    pub strike: Option<f64>,
}

/// Carry curve + the discount rate, i.e. everything BSM needs beyond vol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForwardCurve {
    /// Continuously compounded discount rate.
    pub rate: f64,
    /// Carry used for expiries that were not calibrated.
    pub default_carry: f64,
    pub points: BTreeMap<NaiveDate, CarryPoint>,
}

impl ForwardCurve {
    /// A curve with no calibrated expiries: everything uses `r - q`.
    #[must_use]
    pub fn flat(params: &PricingParams) -> Self {
        Self {
            rate: params.risk_free_rate,
            default_carry: params.default_carry(),
            points: BTreeMap::new(),
        }
    }

    /// Calibrate every expiry in the snapshot.
    ///
    /// Forwards already present on the snapshot are trusted (source
    /// [`ForwardSource::Provided`]); the rest are solved from the ATM pair.
    /// Quotes on a proxied product of the snapshot's symbol (XSP) are left
    /// out: they have their own curve ([`crate::market::ProductMarket`]).
    #[must_use]
    pub fn calibrate(
        snapshot: &MarketSnapshot,
        params: &PricingParams,
        day_count: &dyn DayCount,
    ) -> (Self, Vec<PricingWarning>) {
        let Some(spot) = snapshot.spot.last.to_f64().filter(|s| *s > 0.0) else {
            return (Self::flat(params), Vec::new());
        };
        let symbol = snapshot.spot.symbol.as_str();
        let quotes: Vec<&OptionQuote> = snapshot
            .quotes
            .iter()
            .filter(|q| is_main_quote(symbol, q))
            .collect();
        let mut curve = Self::flat(params);
        for (expiry, forward) in &snapshot.forwards {
            let t = day_count.year_fraction(
                snapshot.as_of,
                expiry_instant(*expiry, quotes.iter().copied()),
            );
            if t > 0.0 && *forward > 0.0 {
                curve.points.insert(
                    *expiry,
                    CarryPoint {
                        carry: (forward / spot).ln() / t,
                        source: ForwardSource::Provided,
                        forward: *forward,
                        t,
                        strike: None,
                    },
                );
            }
        }

        let warnings = curve.fill_by_parity(snapshot.as_of, symbol, spot, quotes, day_count);
        (curve, warnings)
    }

    /// Solve every quoted expiry this curve has no point for from its ATM
    /// pair, warning about each one that has none.
    pub(crate) fn fill_by_parity<'q>(
        &mut self,
        now: DateTime<Utc>,
        symbol: &str,
        spot: f64,
        quotes: impl IntoIterator<Item = &'q OptionQuote>,
        day_count: &dyn DayCount,
    ) -> Vec<PricingWarning> {
        let mut warnings = Vec::new();
        for (expiry, pairs) in group_pairs(quotes) {
            if self.points.contains_key(&expiry) {
                continue;
            }
            match calibrate_expiry(&pairs, symbol, spot, now, day_count, self.rate) {
                Ok(point) => {
                    self.points.insert(expiry, point);
                }
                Err(reason) => warnings.push(PricingWarning::ForwardFallback { expiry, reason }),
            }
        }
        warnings
    }

    /// Take `base`'s carry for every expiry this curve has none for. `base`
    /// is the curve of an underlying quoted `ratio` times larger (SPX for
    /// XSP, 10): a carry is a rate, so it applies as is, and the point's
    /// forward and strike are rescaled to this curve's units.
    #[must_use]
    pub fn or_carry_from(mut self, base: &ForwardCurve, ratio: f64) -> Self {
        for (expiry, point) in &base.points {
            self.points.entry(*expiry).or_insert_with(|| CarryPoint {
                forward: point.forward / ratio,
                strike: point.strike.map(|k| k / ratio),
                ..*point
            });
        }
        self
    }

    /// Continuous carry for an expiry, falling back to the configured one.
    #[must_use]
    pub fn carry(&self, expiry: NaiveDate) -> f64 {
        self.points
            .get(&expiry)
            .map_or(self.default_carry, |p| p.carry)
    }

    /// Where [`Self::carry`] came from.
    #[must_use]
    pub fn source(&self, expiry: NaiveDate) -> ForwardSource {
        self.points
            .get(&expiry)
            .map_or(ForwardSource::Configured, |p| p.source)
    }

    /// Forward for `expiry` seen from `spot` with `t` years to run.
    #[must_use]
    pub fn forward(&self, expiry: NaiveDate, spot: f64, t: f64) -> f64 {
        crate::bsm::forward_from_spot(spot, self.carry(expiry), t)
    }

    /// Discount factor for `t` years.
    #[must_use]
    pub fn discount(&self, t: f64) -> f64 {
        crate::bsm::discount_factor(self.rate, t)
    }

    /// The calibrated forwards, ready to be written back onto
    /// [`MarketSnapshot::forwards`].
    #[must_use]
    pub fn forwards_at(&self, spot: f64) -> BTreeMap<NaiveDate, f64> {
        self.points
            .iter()
            .map(|(expiry, point)| {
                (
                    *expiry,
                    crate::bsm::forward_from_spot(spot, point.carry, point.t),
                )
            })
            .collect()
    }
}

/// The curve a non-SPX chain is solved on: `book`'s parity/provided points,
/// then parity from the chain's own quotes for an expiry `book` lacks, then
/// the configured carry.
///
/// The book's point wins so that the chain and the positions table price one
/// expiry off one forward. `spot`, `quotes` and `book` are all in `symbol`'s
/// own units: for XSP that is SPX ÷ 10, XSP quotes, and the XSP product
/// market's curve ([`ForwardCurve::flat`] when there is none). Quotes on any
/// other underlying are ignored.
#[must_use]
pub fn chain_curve(
    as_of: DateTime<Utc>,
    symbol: &str,
    spot: f64,
    quotes: &[OptionQuote],
    book: &ForwardCurve,
    params: &PricingParams,
) -> ForwardCurve {
    let mut curve = ForwardCurve::flat(params);
    curve.points.extend(
        book.points
            .iter()
            .filter(|(_, p)| p.source != ForwardSource::Configured)
            .map(|(expiry, point)| (*expiry, *point)),
    );
    if spot.is_finite() && spot > 0.0 {
        // An expiry with no usable pair is on the configured carry, exactly
        // what `ForwardCurve::source` then reports.
        let _ = curve.fill_by_parity(
            as_of,
            symbol,
            spot,
            quotes.iter().filter(|q| q.contract.underlying == symbol),
            &ACT_365,
        );
    }
    curve
}

/// Key that keeps AM and PM contracts on the same date from being paired.
type PairKey = (String, Settlement, Decimal);

#[derive(Default, Clone, Copy)]
struct Pair {
    call: Option<f64>,
    put: Option<f64>,
    t_instant: Option<DateTime<Utc>>,
}

fn group_pairs<'q>(
    quotes: impl IntoIterator<Item = &'q OptionQuote>,
) -> BTreeMap<NaiveDate, BTreeMap<PairKey, Pair>> {
    let mut out: BTreeMap<NaiveDate, BTreeMap<PairKey, Pair>> = BTreeMap::new();
    for quote in quotes {
        let Ok((mark, basis)) = iv::mark_and_basis(quote) else {
            continue;
        };
        let c = &quote.contract;
        let slot = out
            .entry(c.expiry)
            .or_default()
            .entry((c.root.clone(), c.settlement, c.strike))
            .or_default();
        // Parity wants two prices of one instant: a provider mark or a
        // two-sided mid. A last trade (what a `0 x 0` market falls through
        // to in `iv::mark_and_basis`) can be hours stale and struck at
        // another spot, so it never
        // prices a side; the expiry is still listed, so with no other pair
        // it falls back with an honest `ForwardFallback`.
        if basis == iv::MarkBasis::Last {
            continue;
        }
        match c.right {
            Right::Call => slot.call = Some(mark),
            Right::Put => slot.put = Some(mark),
        }
        slot.t_instant = Some(crate::time::expiry_utc(c));
    }
    out
}

fn calibrate_expiry(
    pairs: &BTreeMap<PairKey, Pair>,
    symbol: &str,
    spot: f64,
    now: DateTime<Utc>,
    day_count: &dyn DayCount,
    rate: f64,
) -> Result<CarryPoint, String> {
    // (distance, strike, C-P, instant, t). A pair whose settlement has passed
    // is skipped *before* choosing: after 09:30 ET on a date holding SPX AM
    // and SPXW PM pairs the settled AM pair must not displace the live PM
    // one. On an exact tie in distance the later settlement (the PM pair)
    // wins, whatever order the map iterates in.
    let mut best: Option<(f64, f64, f64, DateTime<Utc>, f64)> = None;
    let mut any_pair = false;
    for ((_, _, strike), pair) in pairs {
        let (Some(call), Some(put), Some(instant)) = (pair.call, pair.put, pair.t_instant) else {
            continue;
        };
        let Some(k) = strike.to_f64() else { continue };
        any_pair = true;
        let t = day_count.year_fraction(now, instant);
        if t <= 0.0 {
            continue;
        }
        let distance = (k - spot).abs();
        let better = best.is_none_or(|(d, _, _, best_instant, _)| {
            distance < d || (distance == d && instant > best_instant)
        });
        if better {
            best = Some((distance, k, call - put, instant, t));
        }
    }
    let Some((_, strike, call_minus_put, _, t)) = best else {
        return Err(if any_pair {
            "expiry is in the past".to_string()
        } else {
            "no two-sided call/put pair at any strike".to_string()
        });
    };
    let forward = strike + call_minus_put / crate::bsm::discount_factor(rate, t);
    if !forward.is_finite() || forward <= 0.0 {
        return Err(format!("parity forward {forward} is not a usable price"));
    }
    let basis = (forward / spot).ln();
    let carry = basis / t;
    let stale_spot = !is_index(symbol) && basis.abs() <= MAX_EQUITY_BASIS;
    if !carry.is_finite() || (carry.abs() > MAX_CARRY && !stale_spot) {
        return Err(format!("implied carry {carry:.4} is out of range"));
    }
    Ok(CarryPoint {
        carry,
        source: ForwardSource::Parity,
        forward,
        t,
        strike: Some(strike),
    })
}

/// The settlement instant for an expiry date: the **latest** settlement
/// among the quoted contracts on that date (AM vs PM matters, and taking the
/// latest — the rule [`crate::time::settlement_instant`] applies to legs —
/// makes it independent of quote order), and otherwise the PM close (16:00
/// ET, 13:00 ET on an early-close day).
fn expiry_instant<'q>(
    expiry: NaiveDate,
    quotes: impl IntoIterator<Item = &'q OptionQuote>,
) -> DateTime<Utc> {
    quotes
        .into_iter()
        .filter(|q| q.contract.expiry == expiry)
        .map(|q| crate::time::expiry_utc(&q.contract))
        .max()
        .unwrap_or_else(|| crate::time::close_utc(expiry))
}

/// The extra contracts a provider should quote **alongside the book** so that
/// every expiry the book touches can be calibrated by put-call parity: the
/// ATM call and put on each distinct (expiry, root) the legs use.
///
/// The strike is spot rounded to `strike_increment` (SPX lists 25-point
/// strikes around the money), and root/settlement/multiplier are copied from a
/// real leg so the OPRA code is right — settlement is never inferred here.
/// A proxied leg (XSP) contributes its pricing proxy's (expiry, root) — the
/// SPXW pair — since `spot` is the proxy's, and that pair prices the leg
/// when XSP itself has no quote. XSP's own pairs come from
/// [`calibration_candidates`].
#[must_use]
pub fn calibration_contracts(
    legs: &[crate::position::PositionLeg],
    spot: f64,
    strike_increment: Decimal,
) -> Vec<OptionContract> {
    let Some(atm) = round_to_increment(spot, strike_increment) else {
        return Vec::new();
    };
    let mut seen: BTreeMap<(NaiveDate, String), OptionContract> = BTreeMap::new();
    for leg in legs {
        let c = leg.contract.proxy_contract();
        seen.entry((c.expiry, c.root.clone()))
            .or_insert_with(|| OptionContract { strike: atm, ..c });
    }
    seen.into_values()
        .flat_map(|c| [Right::Call, Right::Put].map(|right| OptionContract { right, ..c.clone() }))
        .collect()
}

/// Candidate ATM strikes for a group without a known strike grid, and for
/// XSP (pass `spot / 10`).
///
/// `legs` must all be on **one** underlying and `spot` in its own units; a
/// proxied contract is not mapped to its proxy. For every distinct (expiry,
/// root), a call and a put at spot rounded to each plausible strike step —
/// which of them are listed is for the provider to say, so an unquoted
/// candidate is not a missing quote:
///
/// | spot | steps |
/// |---|---|
/// | < 25 | 0.5, 1, 2.5 |
/// | 25–200 | 1, 2.5, 5 |
/// | 200–1000 | 1, 2.5, 5, 10 |
/// | >= 1000 | 5, 10, 25, 50, 100 |
///
/// Deduplicated and sorted; no strike at or below zero, and nothing at all
/// for an unusable spot.
#[must_use]
pub fn calibration_candidates(
    legs: &[crate::position::PositionLeg],
    spot: f64,
) -> Vec<OptionContract> {
    if !spot.is_finite() || spot <= 0.0 {
        return Vec::new();
    }
    // Strike steps in tenths.
    let steps: &[i64] = if spot < 25.0 {
        &[5, 10, 25]
    } else if spot < 200.0 {
        &[10, 25, 50]
    } else if spot < 1000.0 {
        &[10, 25, 50, 100]
    } else {
        &[50, 100, 250, 500, 1000]
    };
    let strikes: BTreeSet<Decimal> = steps
        .iter()
        .filter_map(|tenths| round_to_increment(spot, Decimal::new(*tenths, 1)))
        .filter(|k| *k > Decimal::ZERO)
        .collect();
    let mut out: BTreeSet<OptionContract> = BTreeSet::new();
    for leg in legs {
        for strike in &strikes {
            for right in [Right::Call, Right::Put] {
                out.insert(OptionContract {
                    strike: *strike,
                    right,
                    ..leg.contract.clone()
                });
            }
        }
    }
    out.into_iter().collect()
}

fn round_to_increment(spot: f64, increment: Decimal) -> Option<Decimal> {
    if increment <= Decimal::ZERO {
        return None;
    }
    let spot = Decimal::from_f64_retain(spot)?;
    let steps = (spot / increment).round();
    Some((steps * increment).normalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use approx::assert_relative_eq;
    use chrono::TimeZone;
    use rust_decimal_macros::dec;
    use wingspan_core::market::UnderlyingQuote;

    fn contract(strike: Decimal, right: Right, expiry: NaiveDate) -> OptionContract {
        OptionContract {
            underlying: "SPX".into(),
            root: "SPXW".into(),
            expiry,
            settlement: Settlement::Pm,
            strike,
            right,
            multiplier: 100,
        }
    }

    fn quote(c: OptionContract, mark: f64, as_of: DateTime<Utc>) -> OptionQuote {
        OptionQuote {
            contract: c,
            bid: None,
            ask: None,
            last: None,
            mark: Decimal::from_f64_retain(mark),
            iv_hint: None,
            greeks_hint: None,
            as_of,
            volume: None,
            open_interest: None,
        }
    }

    fn snapshot(quotes: Vec<OptionQuote>, spot: f64, as_of: DateTime<Utc>) -> MarketSnapshot {
        MarketSnapshot {
            as_of,
            spot_source: "fixture".into(),
            option_source: "fixture".into(),
            degraded: vec![],
            spot: UnderlyingQuote {
                symbol: "SPX".into(),
                last: Decimal::from_f64_retain(spot).unwrap(),
                change: None,
                as_of,
            },
            quotes,
            forwards: BTreeMap::new(),
            product_spots: Vec::new(),
        }
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 31, 17, 0, 0).unwrap()
    }

    #[test]
    fn parity_recovers_the_planted_forward() {
        let params = PricingParams::default();
        let expiry = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let spot = 6500.0;
        let true_carry = 0.031;
        let t = crate::ACT_365.year_fraction(now(), expiry_instant(expiry, []));
        let fwd = crate::bsm::forward_from_spot(spot, true_carry, t);
        let df = crate::bsm::discount_factor(params.risk_free_rate, t);
        let mut quotes = vec![];
        for k in [6400.0, 6500.0, 6600.0] {
            for right in [Right::Call, Right::Put] {
                let px = crate::bsm::price(right, fwd, k, df, 0.18, t);
                quotes.push(quote(
                    contract(Decimal::from_f64_retain(k).unwrap(), right, expiry),
                    px,
                    now(),
                ));
            }
        }
        let (curve, warnings) =
            ForwardCurve::calibrate(&snapshot(quotes, spot, now()), &params, &crate::ACT_365);
        assert!(warnings.is_empty());
        assert_eq!(curve.source(expiry), ForwardSource::Parity);
        assert_relative_eq!(curve.carry(expiry), true_carry, max_relative = 1e-9);
        assert_relative_eq!(curve.forward(expiry, spot, t), fwd, max_relative = 1e-9);
        // The ATM strike is the one used.
        assert_eq!(curve.points[&expiry].strike, Some(6500.0));
        assert_relative_eq!(curve.forwards_at(spot)[&expiry], fwd, max_relative = 1e-9);
    }

    #[test]
    fn falls_back_to_configured_carry_without_a_pair() {
        let params = PricingParams::default();
        let expiry = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let quotes = vec![quote(
            contract(dec!(6500), Right::Call, expiry),
            200.0,
            now(),
        )];
        let (curve, warnings) =
            ForwardCurve::calibrate(&snapshot(quotes, 6500.0, now()), &params, &crate::ACT_365);
        assert_eq!(warnings.len(), 1);
        assert!(matches!(
            &warnings[0],
            PricingWarning::ForwardFallback { expiry: e, .. } if *e == expiry
        ));
        assert_relative_eq!(curve.carry(expiry), params.default_carry());
        assert_eq!(curve.source(expiry), ForwardSource::Configured);
    }

    #[test]
    fn provided_forwards_win() {
        let params = PricingParams::default();
        let expiry = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let mut snap = snapshot(vec![], 6500.0, now());
        snap.forwards.insert(expiry, 6600.0);
        let (curve, _) = ForwardCurve::calibrate(&snap, &params, &crate::ACT_365);
        assert_eq!(curve.source(expiry), ForwardSource::Provided);
        let t = curve.points[&expiry].t;
        assert_relative_eq!(
            curve.forward(expiry, 6500.0, t),
            6600.0,
            max_relative = 1e-9
        );
    }

    #[test]
    fn absurd_pairs_are_rejected() {
        let params = PricingParams::default();
        let expiry = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
        let quotes = vec![
            quote(contract(dec!(6500), Right::Call, expiry), 900.0, now()),
            quote(contract(dec!(6500), Right::Put, expiry), 1.0, now()),
        ];
        let (curve, warnings) =
            ForwardCurve::calibrate(&snapshot(quotes, 6500.0, now()), &params, &crate::ACT_365);
        assert_eq!(warnings.len(), 1);
        assert_eq!(curve.source(expiry), ForwardSource::Configured);
    }

    #[test]
    fn calibration_contracts_cover_every_expiry_and_root() {
        use crate::position::PositionLeg;
        let near = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
        let far = NaiveDate::from_ymd_opt(2027, 2, 19).unwrap();
        let mut am = contract(dec!(6300), Right::Put, far);
        am.root = "SPX".to_string();
        am.settlement = Settlement::Am;
        let legs = vec![
            PositionLeg::new(contract(dec!(6100), Right::Put, near), -1),
            PositionLeg::new(contract(dec!(6000), Right::Call, near), 1),
            PositionLeg::new(am.clone(), 2),
        ];
        let wanted = calibration_contracts(&legs, 6512.0, dec!(25));
        assert_eq!(wanted.len(), 4, "two expiries x call+put");
        assert!(wanted.iter().all(|c| c.strike == dec!(6500)));
        assert_eq!(wanted.iter().filter(|c| c.right == Right::Call).count(), 2);
        // Root and settlement are copied from the real legs, never inferred.
        let far_contract = wanted.iter().find(|c| c.expiry == far).unwrap();
        assert_eq!(far_contract.root, "SPX");
        assert_eq!(far_contract.settlement, Settlement::Am);
        let near_contract = wanted.iter().find(|c| c.expiry == near).unwrap();
        assert_eq!(near_contract.settlement, Settlement::Pm);

        assert!(calibration_contracts(&legs, 6512.0, Decimal::ZERO).is_empty());
        assert!(calibration_contracts(&[], 6512.0, dec!(25)).is_empty());
    }

    /// A stock price 0.5 % stale against live one-day options: the implied
    /// carry annualises past any sane rate, but the forward is right, so a
    /// stock takes it; an index, quoted live, still refuses. Past 3 % even a
    /// stock's pair is a data problem.
    #[test]
    fn a_stale_stock_price_does_not_refuse_a_good_parity_forward() {
        let params = PricingParams::default();
        let expiry = NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
        let calibrated = |symbol: &str, staleness: f64| {
            let stale_spot = 200.0;
            let live = stale_spot * (1.0 + staleness);
            let quotes: Vec<OptionQuote> = [Right::Call, Right::Put]
                .into_iter()
                .map(|right| {
                    let mut c = contract(dec!(200), right, expiry);
                    c.underlying = symbol.into();
                    c.root = symbol.into();
                    let t = crate::time::year_fraction_to_expiry(&crate::ACT_365, now(), &c);
                    let fwd = crate::bsm::forward_from_spot(live, 0.03, t);
                    let df = crate::bsm::discount_factor(params.risk_free_rate, t);
                    let px = crate::bsm::price(right, fwd, 200.0, df, 0.4, t);
                    quote(c, px, now())
                })
                .collect();
            let mut snap = snapshot(quotes, stale_spot, now());
            snap.spot.symbol = symbol.into();
            let (curve, warnings) = ForwardCurve::calibrate(&snap, &params, &crate::ACT_365);
            (curve.points.get(&expiry).copied(), warnings.len())
        };
        let (point, warnings) = calibrated("ACME", 0.005);
        let point = point.unwrap();
        assert_eq!(warnings, 0);
        assert!(point.carry > MAX_CARRY, "{}", point.carry);
        assert_relative_eq!(point.forward, 201.0, max_relative = 1e-3);
        assert_eq!(calibrated("RUT", 0.005), (None, 1));
        assert_eq!(calibrated("ACME", 0.05), (None, 1));
    }

    #[test]
    fn calibration_candidates_cover_each_plausible_strike_step() {
        use crate::position::PositionLeg;
        let near = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
        let far = NaiveDate::from_ymd_opt(2027, 2, 19).unwrap();
        let on = |symbol: &str, expiry| {
            let mut c = contract(dec!(1), Right::Put, expiry);
            c.underlying = symbol.into();
            c.root = symbol.into();
            PositionLeg::new(c, 1)
        };
        let strikes = |spot: f64| -> Vec<Decimal> {
            let wanted = calibration_candidates(&[on("ACME", near)], spot);
            let calls: Vec<_> = wanted.iter().filter(|c| c.right == Right::Call).collect();
            assert_eq!(calls.len() * 2, wanted.len());
            calls.iter().map(|c| c.strike).collect()
        };
        assert_eq!(strikes(12.3), [dec!(12), dec!(12.5)]);
        assert_eq!(strikes(187.6), [dec!(187.5), dec!(188), dec!(190)]);
        assert_eq!(strikes(775.03), [dec!(775), dec!(780)]);
        assert_eq!(strikes(4321.0), [dec!(4300), dec!(4320), dec!(4325)]);
        // Never a strike of zero.
        assert_eq!(strikes(0.3), [dec!(0.5)]);
        for bad in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            assert!(calibration_candidates(&[on("ACME", near)], bad).is_empty());
        }

        // One set per (expiry, root), and XSP stays XSP.
        let legs = [on("XSP", near), on("XSP", near), on("XSP", far)];
        let wanted = calibration_candidates(&legs, 775.03);
        assert_eq!(wanted.len(), 8);
        assert!(wanted
            .iter()
            .all(|c| c.root == "XSP" && c.underlying == "XSP"));
    }
}
