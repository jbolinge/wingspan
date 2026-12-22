//! XSP on its own quotes: an XSP contract with a solved quote is priced in the
//! product's own market, drawn on the SPX axis; one without falls back to its
//! SPXW proxy, leg by leg; and the SPX side never notices either way.

mod common;

use std::collections::BTreeMap;

use approx::assert_relative_eq;
use chrono::{NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::{GreeksHint, MarketSnapshot, OptionQuote};
use wingspan_pricing::bsm::{self, BsmInputs};
use wingspan_pricing::displayed::{displayed_contract_greeks, GreekFlags};
use wingspan_pricing::forward::{chain_curve, ForwardCurve, ForwardSource};
use wingspan_pricing::position::{Position, PositionLeg};
use wingspan_pricing::risk_graph::{self, GraphDate, GraphKind, RiskGraphSpec};
use wingspan_pricing::surface::IvSource;
use wingspan_pricing::{
    chain_analytics_with, greeks, Market, PricingParams, PricingWarning, ProviderGreeks, Valuation,
};

/// The carry planted in the XSP quotes — not SPX's, so a leg on the wrong
/// curve is caught.
const XSP_CARRY: f64 = common::TRUE_CARRY + 0.004;
/// How far XSP's vols sit above the SPX surface's.
const XSP_VOL_LIFT: f64 = 0.01;
const XSP_SPOT: f64 = common::SPOT / 10.0;

fn xsp(strike: Decimal, right: Right) -> OptionContract {
    OptionContract {
        underlying: "XSP".into(),
        root: "XSP".into(),
        expiry: common::front_expiry(),
        settlement: Settlement::Pm,
        strike,
        right,
        multiplier: 100,
    }
}

fn f(k: Decimal) -> f64 {
    k.to_string().parse().unwrap()
}

/// What the XSP quote of `c` was built from.
fn planted(c: &OptionContract) -> BsmInputs {
    let t = common::t_of(c);
    let forward = bsm::forward_from_spot(XSP_SPOT, XSP_CARRY, t);
    BsmInputs {
        right: c.right,
        spot: XSP_SPOT,
        strike: f(c.strike),
        rate: common::RATE,
        carry: XSP_CARRY,
        vol: common::synthetic_vol(f(c.strike), forward, t) + XSP_VOL_LIFT,
        t,
    }
}

fn quote(c: OptionContract) -> OptionQuote {
    let p = planted(&c);
    let forward = bsm::forward_from_spot(p.spot, p.carry, p.t);
    let discount = bsm::discount_factor(p.rate, p.t);
    let px = bsm::price(p.right, forward, p.strike, discount, p.vol, p.t);
    OptionQuote {
        contract: c,
        bid: None,
        ask: None,
        last: None,
        mark: Decimal::from_f64_retain(px),
        iv_hint: None,
        greeks_hint: None,
        as_of: common::now(),
        volume: None,
        open_interest: None,
    }
}

const STRIKES: [Decimal; 5] = [dec!(610), dec!(640), dec!(650), dec!(652.5), dec!(700)];

/// The synthetic SPX snapshot plus XSP's own quotes on the front expiry.
fn snapshot() -> MarketSnapshot {
    let mut snapshot = common::snapshot();
    for k in STRIKES {
        for right in [Right::Call, Right::Put] {
            snapshot.quotes.push(quote(xsp(k, right)));
        }
    }
    snapshot
}

fn market_of(snapshot: &MarketSnapshot) -> Market {
    Market::from_snapshot(snapshot, PricingParams::default()).unwrap()
}

#[test]
fn an_own_priced_leg_is_worth_its_own_mark() {
    let snapshot = snapshot();
    let market = market_of(&snapshot);
    assert!(market.warnings.is_empty(), "{:?}", market.warnings);
    let v = market.valuation();
    let product = &market.products["XSP"];
    assert_eq!(product.ratio, 10.0);
    assert_eq!(product.surface.len(), 10);
    // The forward is XSP's own parity, not SPX's.
    let point = product.forwards.points[&common::front_expiry()];
    assert_eq!(point.source, ForwardSource::Parity);
    assert_eq!(point.strike, Some(650.0));
    assert_relative_eq!(point.carry, XSP_CARRY, max_relative = 1e-6);

    for q in snapshot.quotes.iter().filter(|q| q.contract.is_proxied()) {
        let c = &q.contract;
        let mark = f(q.mark.unwrap());
        assert!(v.own_product(c).is_some());
        assert_relative_eq!(v.mark(c).unwrap(), mark, max_relative = 1e-14);
        assert_relative_eq!(v.value_now(c), mark, max_relative = 1e-9);
        let (iv, source) = v.base_iv(c);
        assert_eq!(source, IvSource::Solved);
        assert_relative_eq!(iv, planted(c).vol, max_relative = 1e-6);
        // Visibly not the proxy's vol.
        assert!(iv - v.base_iv(&c.proxy_contract()).0 > 0.005);
        assert!(v.vol_warnings(&[PositionLeg::new(c.clone(), 1)]).is_empty());
    }
    // `own_product` is about XSP alone.
    let spx = common::contract(common::front_expiry(), 6500, Right::Put);
    assert!(v.own_product(&spx).is_none());
}

/// XSP quotes change nothing on the SPX side, bit for bit; without them there
/// is no product market at all.
#[test]
fn the_spx_market_never_notices_the_xsp_quotes() {
    let with = market_of(&snapshot());
    let without = market_of(&common::snapshot());
    assert!(without.products.is_empty());
    assert_eq!(with.forwards, without.forwards);
    assert_eq!(with.surface, without.surface);
    assert_eq!(with.warnings, without.warnings);
    // An SPX book draws the same graph.
    let spec = RiskGraphSpec::default();
    assert_eq!(
        risk_graph::compute(&common::book(), &with.valuation(), &spec).unwrap(),
        risk_graph::compute(&common::book(), &without.valuation(), &spec).unwrap()
    );
    // A forward the snapshot provides is dated by the SPX quotes only: the
    // back expiry is AM-settled, whatever XSP lists on the same day.
    let mut provided = common::snapshot();
    provided.forwards.insert(common::back_expiry(), 6600.0);
    let plain = market_of(&provided).forwards;
    let mut pm = xsp(dec!(650), Right::Put);
    pm.expiry = common::back_expiry();
    provided.quotes.push(quote(pm));
    assert_eq!(market_of(&provided).forwards, plain);
}

/// The rule is per leg: beside an own-priced contract, one with no quote is
/// exactly its proxy — even though XSP's smile could have interpolated it.
#[test]
fn a_leg_without_its_own_quote_is_priced_exactly_as_before() {
    let market = market_of(&snapshot());
    let before = market_of(&common::snapshot());
    let (v, old) = (market.valuation(), before.valuation());
    let own = xsp(dec!(650), Right::Put);
    let proxied = xsp(dec!(645), Right::Put);
    assert!(v.own_product(&own).is_some());
    assert!(v.own_product(&proxied).is_none());
    assert!(old.own_product(&own).is_none());

    let at = Valuation::shift_days(v.now, 5.0);
    for spot in [6000.0, 6500.0, 6800.0] {
        assert_eq!(
            v.value(&proxied, spot, at, 0.01),
            old.value(&proxied, spot, at, 0.01)
        );
    }
    assert_eq!(v.base_iv(&proxied), old.base_iv(&proxied));
    assert_eq!(
        greeks::contract_greeks(&v, &proxied, v.spot, v.now, 0.0),
        greeks::contract_greeks(&old, &proxied, v.spot, v.now, 0.0)
    );
    let leg = [PositionLeg::new(proxied, 1)];
    assert_eq!(v.vol_warnings(&leg), old.vol_warnings(&leg));

    // A quote that does not solve is no quote: back to the proxy, and said.
    let mut broken = common::snapshot();
    let mut crossed = quote(own.clone());
    crossed.bid = Some(dec!(12));
    crossed.ask = Some(dec!(9));
    broken.quotes.push(crossed);
    let broken = market_of(&broken);
    assert!(broken.valuation().own_product(&own).is_none());
    assert_eq!(broken.valuation().value_now(&own), old.value_now(&own));
    assert!(broken.warnings.iter().any(
        |w| matches!(w, PricingWarning::IvSolveFailed { contract, .. } if contract == "XSP260918P650")
    ));
}

/// A book with an SPX leg, an own-priced XSP leg and a proxy-priced one: T+0
/// at spot is the P&L from the same marks, and each XSP kink sits at 10 × K.
#[test]
fn the_risk_graph_keeps_its_invariants_with_own_priced_legs() {
    let market = market_of(&snapshot());
    let v = market.valuation();
    let half = xsp(dec!(652.5), Right::Put);
    let legs = vec![
        PositionLeg::with_cost(half.clone(), 10, dec!(12)),
        PositionLeg::with_cost(xsp(dec!(630), Right::Put), -4, dec!(6)),
        PositionLeg::with_cost(
            common::contract(common::front_expiry(), 6600, Right::Call),
            -1,
            dec!(80),
        ),
    ];
    let from_marks: f64 = legs
        .iter()
        .map(|l| l.scale() * (v.mark(&l.contract).unwrap() - l.avg_cost_f64()))
        .sum();
    let book = [Position::new("mixed", legs)];
    let spec = RiskGraphSpec {
        points: 301,
        dates: Some(vec![
            GraphDate::Today,
            GraphDate::Expiry(common::front_expiry()),
        ]),
        include_realized: false,
        ..RiskGraphSpec::default()
    };
    let graph = risk_graph::compute(&book, &v, &spec).unwrap();
    let t0 = graph.t0().unwrap();
    let at_spot = graph.interpolate(t0, common::SPOT).unwrap();
    assert_relative_eq!(at_spot, from_marks, epsilon = 1e-6);

    let expiry = graph
        .lines
        .iter()
        .find(|l| l.kind == GraphKind::Expiry)
        .unwrap();
    let node = graph.prices.iter().position(|p| *p == 6525.0).unwrap();
    let slope =
        |a: usize, b: usize| (expiry.pnl[b] - expiry.pnl[a]) / (graph.prices[b] - graph.prices[a]);
    // Ten XSP puts: −1000 $/XSP point = −100 $/SPX point below, 0 above.
    assert_relative_eq!(slope(node - 1, node), -100.0, epsilon = 1e-6);
    assert_relative_eq!(slope(node, node + 1), 0.0, epsilon = 1e-6);
    // Past the instant the own and proxy forms are the same number.
    let after = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
    assert_eq!(v.value(&half, 6425.0, after, 0.0), 10.0);
}

/// Provider greeks arrive per XSP point; the table quotes SPX points. Hints
/// built in closed form at the planted vols must meet the bumped greeks.
#[test]
fn provider_greeks_convert_to_spx_points() {
    let market = market_of(&snapshot());
    let v = market.valuation();
    let c = xsp(dec!(640), Right::Put);
    let (computed, flags) = displayed_contract_greeks(&v, &c, None);
    assert_eq!(flags, GreekFlags::NONE);

    let truth = bsm::analytic(&planted(&c));
    let mut provider = ProviderGreeks::new();
    provider.insert(
        c.clone(),
        GreeksHint {
            delta: Some(truth.delta),
            gamma: Some(truth.gamma),
            // Theta by the app's definition (one calendar day later).
            theta: Some(computed.theta),
            // Raw vega is per 1.00 of vol; a hint is per vol point.
            vega: Some(truth.vega * 0.01),
        },
    );
    let (shown, flags) = displayed_contract_greeks(&v, &c, Some(&provider));
    assert!(flags.delta && flags.gamma && flags.theta && flags.vega);
    assert_eq!(shown.delta, truth.delta * 0.1);
    assert_relative_eq!(shown.delta, computed.delta, max_relative = 1e-5);
    assert_relative_eq!(shown.gamma, computed.gamma, max_relative = 1e-3);
    assert_eq!(shown.theta, computed.theta);
    assert_relative_eq!(shown.vega, computed.vega, max_relative = 1e-5);
}

/// An own-priced leg whose hint lacks a greek shows the computed one, never
/// the proxy's; a proxy-priced leg still takes a tenth of the proxy's.
#[test]
fn a_missing_own_hint_never_borrows_the_proxys() {
    let market = market_of(&snapshot());
    let v = market.valuation();
    let own = xsp(dec!(640), Right::Put);
    let proxied = xsp(dec!(630), Right::Put);
    let hint = GreeksHint {
        delta: Some(-0.5),
        gamma: Some(0.002),
        theta: Some(-3.0),
        vega: Some(5.0),
    };
    let mut provider = ProviderGreeks::new();
    provider.insert(own.proxy_contract(), hint);
    provider.insert(proxied.proxy_contract(), hint);

    let (computed, _) = displayed_contract_greeks(&v, &own, None);
    assert_eq!(
        displayed_contract_greeks(&v, &own, Some(&provider)),
        (computed, GreekFlags::NONE)
    );
    let (shown, flags) = displayed_contract_greeks(&v, &proxied, Some(&provider));
    assert!(flags.any());
    assert_relative_eq!(shown.delta, -0.05);
    assert_relative_eq!(shown.gamma, 0.0002);
    assert_relative_eq!(shown.theta, -0.3);
    assert_relative_eq!(shown.vega, 0.5);

    // Gamma absent from the own hint alone: that one greek is computed.
    provider.insert(
        own.clone(),
        GreeksHint {
            gamma: None,
            ..hint
        },
    );
    let (shown, flags) = displayed_contract_greeks(&v, &own, Some(&provider));
    assert!(flags.delta && !flags.gamma);
    assert_eq!(shown.gamma, computed.gamma);
    assert_relative_eq!(shown.vega, 5.0);
}

/// An XSP expiry with no usable pair of its own takes SPX's carry (a rate, so
/// unscaled), and the SPX calibration speaks for it: no extra warning.
#[test]
fn an_xsp_expiry_without_a_pair_takes_the_spx_carry() {
    let mut snapshot = common::snapshot();
    let lone = xsp(dec!(640), Right::Put);
    snapshot.quotes.push(quote(lone.clone()));
    let market = market_of(&snapshot);
    assert!(market.warnings.is_empty(), "{:?}", market.warnings);
    let product = &market.products["XSP"];
    let front = common::front_expiry();
    assert_eq!(product.forwards.carry(front), market.forwards.carry(front));
    let (own, base) = (
        product.forwards.points[&front],
        market.forwards.points[&front],
    );
    assert_relative_eq!(own.forward, base.forward / 10.0);
    assert_eq!(own.strike, base.strike.map(|k| k / 10.0));
    let v = market.valuation();
    assert_relative_eq!(
        v.value_now(&lone),
        v.mark(&lone).unwrap(),
        max_relative = 1e-9
    );

    // An expiry neither market can calibrate is reported once.
    let odd = NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
    for c in [lone.clone(), lone.proxy_contract()] {
        let mut q = quote(xsp(dec!(640), Right::Put));
        q.contract = OptionContract { expiry: odd, ..c };
        snapshot.quotes.push(q);
    }
    let fallbacks = market_of(&snapshot)
        .warnings
        .iter()
        .filter(|w| matches!(w, PricingWarning::ForwardFallback { .. }))
        .count();
    assert_eq!(fallbacks, 1);
}

/// A settled XSP contract has no solved point, so it is settled as before:
/// from its own post-settlement quote when there is one.
#[test]
fn a_settled_xsp_contract_uses_its_own_settlement_quote() {
    let mut snapshot = snapshot();
    let after = Utc.with_ymd_and_hms(2026, 9, 18, 20, 30, 0).unwrap();
    snapshot.as_of = after;
    for q in &mut snapshot.quotes {
        if q.contract == xsp(dec!(700), Right::Put) {
            q.as_of = after;
            q.mark = Some(dec!(49.5));
        }
    }
    let market = market_of(&snapshot);
    let v = market.valuation();
    let quoted = xsp(dec!(700), Right::Put);
    assert!(v.own_product(&quoted).is_none());
    assert_eq!(v.value_now(&quoted), 49.5);
    // Intrinsic at the frozen spot otherwise.
    assert_relative_eq!(v.value_now(&xsp(dec!(652.5), Right::Put)), 2.5);
}

/// The XSP chain, solved on `chain_curve` at SPX ÷ 10, shows the numbers an
/// XSP leg shows: same vol, same mark, greeks per SPX point.
#[test]
fn the_xsp_chain_agrees_with_the_xsp_legs() {
    let market = market_of(&snapshot());
    let params = PricingParams::default();
    let quotes: Vec<OptionQuote> = STRIKES.iter().map(|k| quote(xsp(*k, Right::Put))).collect();
    let curve = chain_curve(
        market.as_of,
        "XSP",
        market.spot / 10.0,
        &quotes,
        &market.products["XSP"].forwards,
        &params,
    );
    assert_eq!(curve.points, market.products["XSP"].forwards.points);
    let mut provider = ProviderGreeks::new();
    provider.insert(
        quotes[0].contract.clone(),
        GreeksHint {
            delta: Some(-0.2),
            ..GreeksHint::default()
        },
    );
    let (rows, warnings) = chain_analytics_with(
        market.as_of,
        market.spot / 10.0,
        &curve,
        &params,
        &quotes,
        Some(&provider),
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    for row in &rows {
        let (leg, flags) =
            market.leg_analytics_with(&PositionLeg::new(row.contract.clone(), 1), Some(&provider));
        assert_eq!(row.iv, Some(leg.iv));
        assert_eq!(row.mark, leg.mark);
        assert_eq!(row.greeks_source, flags);
        let g = row.greeks.unwrap();
        assert_relative_eq!(g.delta, leg.greeks.delta, max_relative = 1e-8);
        assert_relative_eq!(g.vega, leg.greeks.vega, max_relative = 1e-8);
        assert_relative_eq!(row.forward, XSP_SPOT, max_relative = 0.01);
    }
    assert_relative_eq!(rows[0].greeks.unwrap().delta, -0.02);
}

fn stock(expiry: NaiveDate, strike: Decimal, right: Right) -> OptionContract {
    OptionContract {
        underlying: "ACME".into(),
        root: "ACME".into(),
        expiry,
        ..xsp(strike, right)
    }
}

/// A stock chain pairs up with the book's forward where the book has one,
/// parity from its own quotes where it does not, and the configured carry
/// where neither can say.
#[test]
fn a_chain_curve_prefers_the_book_then_the_chains_parity() {
    let params = PricingParams::default();
    let (near, far) = (common::front_expiry(), common::back_expiry());
    let spot = 187.5;
    let mut quotes = Vec::new();
    for expiry in [near, far] {
        let t = common::t_of(&stock(expiry, dec!(187.5), Right::Put));
        let forward = bsm::forward_from_spot(spot, 0.04, t);
        for right in [Right::Call, Right::Put] {
            let mut q = quote(xsp(dec!(650), right));
            q.contract = stock(expiry, dec!(187.5), right);
            let df = bsm::discount_factor(params.risk_free_rate, t);
            q.mark = Decimal::from_f64_retain(bsm::price(right, forward, 187.5, df, 0.4, t));
            quotes.push(q);
        }
    }
    // An SPX quote in the list must not be paired with anything.
    quotes.push(common::snapshot().quotes[0].clone());

    let mut book = ForwardCurve::flat(&params);
    let empty = chain_curve(common::now(), "ACME", spot, &quotes, &book, &params);
    assert_eq!(empty.points.len(), 2);
    assert_relative_eq!(empty.carry(near), 0.04, max_relative = 1e-6);

    let mut held = empty.points[&near];
    held.carry = 0.011;
    book.points.insert(near, held);
    let curve = chain_curve(common::now(), "ACME", spot, &quotes, &book, &params);
    assert_eq!(curve.carry(near), 0.011, "the book's point wins");
    assert_relative_eq!(curve.carry(far), 0.04, max_relative = 1e-6);

    let one_sided = &quotes[..1];
    let none = chain_curve(
        common::now(),
        "ACME",
        spot,
        one_sided,
        &ForwardCurve::flat(&params),
        &params,
    );
    assert_eq!(none.points, BTreeMap::new());
    assert_eq!(none.carry(near), params.default_carry());
}

/// American exercise is not modeled: a deep in-the-money stock put marked at
/// intrinsic sits above its European floor, so it solves to a vol that is too
/// high (`docs/DOMAIN.md`, "Other symbols") — and still reprices to its mark.
#[test]
fn a_deep_itm_american_put_at_intrinsic_solves_high() {
    let params = PricingParams::default();
    let c = stock(common::back_expiry(), dec!(250), Right::Put);
    let mut q = quote(xsp(dec!(650), Right::Put));
    q.contract = c.clone();
    q.mark = Some(dec!(70));
    let (rows, _) = chain_analytics_with(
        common::now(),
        180.0,
        &ForwardCurve::flat(&params),
        &params,
        &[q],
        None,
    );
    assert!(rows[0].iv.is_some_and(|iv| iv > 0.3), "{:?}", rows[0]);
}
