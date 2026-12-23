//! Units of the underlying (shares, index units) through the pricing engine,
//! and the constant-maturity ATM vol shown beside them.

mod common;

use std::collections::BTreeMap;

use approx::assert_relative_eq;
use chrono::{Days, NaiveDate};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::{OptionQuote, UnderlyingQuote};
use wingspan_pricing::forward::ForwardCurve;
use wingspan_pricing::greeks::{book_greeks, unit_greeks};
use wingspan_pricing::market::Market;
use wingspan_pricing::position::{Position, PositionLeg, UnitLeg};
use wingspan_pricing::risk_graph::{
    self, compute, GraphDate, PriceRange, RiskGraph, RiskGraphSpec,
};
use wingspan_pricing::surface::{constant_maturity_iv, VolSurface};
use wingspan_pricing::{PricingError, PricingParams, ACT_365};

const SPOT: f64 = common::SPOT;

fn unit(underlying: &str, qty: i32, avg_cost: Decimal) -> UnitLeg {
    UnitLeg {
        underlying: underlying.into(),
        qty,
        avg_cost: Some(avg_cost),
    }
}

/// A position entered at its units' average costs, with no fees.
fn position(legs: Vec<PositionLeg>, units: Vec<UnitLeg>) -> Position {
    let paid: Decimal = units
        .iter()
        .map(|u| u.avg_cost.unwrap() * Decimal::from(u.qty))
        .chain(legs.iter().map(|l| {
            l.avg_cost.unwrap_or_default() * Decimal::from(l.qty) * Decimal::from(l.multiplier)
        }))
        .sum();
    Position {
        units,
        net_cash_flow: -paid,
        ..Position::new("t", legs)
    }
}

fn close(a: &[f64], b: &[f64], epsilon: f64) {
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(b) {
        assert_relative_eq!(*x, *y, epsilon = epsilon);
    }
}

fn at_spot(graph: &RiskGraph, spot: f64) -> f64 {
    graph.interpolate(graph.t0().unwrap(), spot).unwrap()
}

#[test]
fn a_unit_is_one_line_at_every_date_and_vol_shift() {
    let (params, forwards, surface) = common::market();
    let v = common::valuation(&params, &forwards, &surface);
    let book = [position(vec![], vec![unit("SPX", 5, dec!(6400))])];
    let front = common::front_expiry();
    let graph = compute(
        &book,
        &v,
        &RiskGraphSpec {
            dates: Some(vec![
                GraphDate::Today,
                GraphDate::Offset(30),
                GraphDate::Expiry(front),
            ]),
            vol_shift: 0.07,
            vol_shift_by_expiry: BTreeMap::from([(front, 0.05)]),
            ..RiskGraphSpec::default()
        },
    )
    .unwrap();
    let want: Vec<f64> = graph.prices.iter().map(|p| 5.0 * (p - 6400.0)).collect();
    assert_eq!(graph.lines.len(), 3);
    for line in &graph.lines {
        close(&line.pnl, &want, 1e-6);
    }
    let later = common::now() + chrono::TimeDelta::days(90);
    let point = risk_graph::what_if(&book, &v, 7000.0, later, 0.1, true);
    assert_relative_eq!(point.pnl, 3000.0, epsilon = 1e-6);
    assert_eq!((point.greeks.delta, point.greeks.vega), (5.0, 0.0));
}

#[test]
fn a_units_only_graph_draws_today_and_reads_its_extremes_from_it() {
    let (params, forwards, surface) = common::market();
    let v = common::valuation(&params, &forwards, &surface);
    let book = [position(vec![], vec![unit("SPX", 5, dec!(6500))])];
    let graph = compute(&book, &v, &RiskGraphSpec::default()).unwrap();

    let keys: Vec<&str> = graph.lines.iter().map(|l| l.key.as_str()).collect();
    assert_eq!(keys, ["t0"]);
    assert_relative_eq!(graph.prices[0], SPOT * 0.9);
    assert_relative_eq!(*graph.prices.last().unwrap(), SPOT * 1.1);
    assert_relative_eq!(graph.max_profit_on_range, 3250.0, epsilon = 1e-6);
    assert_relative_eq!(graph.max_loss_on_range, -3250.0, epsilon = 1e-6);
    assert_eq!(graph.front_expiry, None);
    assert_eq!(graph.terminal, None);
    assert_eq!(graph.pop, None);
    assert_eq!(graph.front_atm_iv, None);
    assert_eq!(graph.sigma_bands, None);
    assert!(graph.warnings.is_empty(), "{:?}", graph.warnings);
    assert_eq!(graph.breakevens.keys().collect::<Vec<_>>(), ["t0"]);
    assert_eq!(graph.breakevens["t0"].len(), 1);
    assert_relative_eq!(graph.breakevens["t0"][0], SPOT, epsilon = 1e-6);

    // Explicit dates are drawn; the last one supplies the extremes.
    let spec = RiskGraphSpec {
        dates: Some(vec![GraphDate::Today, GraphDate::Offset(7)]),
        ..RiskGraphSpec::default()
    };
    let graph = compute(&book, &v, &spec).unwrap();
    assert_eq!(graph.lines[1].key, "t+7");
    assert_eq!(graph.max_profit_on_range, graph.lines[1].max_profit);

    // Neither legs nor units is still an error.
    assert_eq!(
        compute(&[position(vec![], vec![])], &v, &RiskGraphSpec::default()),
        Err(PricingError::NoLegs)
    );
}

#[test]
fn t0_at_spot_is_the_marks_pnl_with_an_xsp_level_of_its_own() {
    // XSP quoted 0.40 away from SPX / 10.
    let mut snapshot = common::snapshot();
    snapshot.product_spots = vec![UnderlyingQuote {
        symbol: "XSP".into(),
        last: dec!(650.40),
        change: None,
        as_of: common::now(),
    }];
    let market = Market::from_snapshot(&snapshot, PricingParams::default()).unwrap();
    let v = market.valuation();
    assert_relative_eq!(v.unit_value_now("XSP"), 650.40);
    assert_relative_eq!(v.unit_value_now("SPX"), SPOT);
    assert_relative_eq!(v.unit_value("XSP", SPOT + 10.0), 651.40, epsilon = 1e-9);

    let mut book = common::book();
    book[0].units = vec![unit("XSP", 30, dec!(645)), unit("SPX", -2, dec!(6450))];
    book[0].net_cash_flow += dec!(-19350) + dec!(12900);
    for include_realized in [true, false] {
        let spec = RiskGraphSpec {
            include_realized,
            ..RiskGraphSpec::default()
        };
        let graph = compute(&book, &v, &spec).unwrap();
        // The engine's cash and the units' own cost agree, so both modes add
        // the same `qty × (level − cost)` to the option legs' P&L.
        let options: Vec<Position> = book
            .iter()
            .cloned()
            .map(|p| Position { units: vec![], ..p })
            .collect();
        let mut want = common::pnl_from_marks(&options, &market.surface, include_realized)
            + 30.0 * 650.40
            - 2.0 * SPOT;
        if !include_realized {
            want -= 30.0 * 645.0 - 2.0 * 6450.0;
        }
        assert_relative_eq!(at_spot(&graph, SPOT), want, epsilon = 1e-6);
    }
}

#[test]
fn a_model_entered_at_the_unit_level_is_worth_nothing_today() {
    let (params, forwards, surface) = common::market();
    let v = common::valuation(&params, &forwards, &surface);
    // No XSP quote: a tenth of the index.
    assert_relative_eq!(v.unit_value_now("XSP"), 650.0);
    let book = [position(vec![], vec![unit("XSP", 10, dec!(650))])];
    let graph = compute(&book, &v, &RiskGraphSpec::default()).unwrap();
    assert_relative_eq!(at_spot(&graph, SPOT), 0.0, epsilon = 1e-9);
}

#[test]
fn a_covered_call_at_expiry_is_a_short_put_plus_a_constant() {
    let (params, forwards, surface) = common::market();
    let v = common::valuation(&params, &forwards, &surface);
    let front = common::front_expiry();
    let short = |right| PositionLeg::new(common::contract(front, 6500, right), -1);
    let covered = [position(
        vec![short(Right::Call)],
        vec![unit("SPX", 100, dec!(6500))],
    )];
    let put = [position(vec![short(Right::Put)], vec![])];
    let line = |book: &[Position]| {
        let graph = compute(book, &v, &RiskGraphSpec::default()).unwrap();
        assert_eq!(graph.front_expiry, Some(front));
        assert!(graph.pop.is_some());
        graph.drawn_terminal().unwrap().pnl.clone()
    };
    let (covered, put) = (line(&covered), line(&put));
    let gap: Vec<f64> = covered.iter().zip(&put).map(|(c, p)| c - p).collect();
    close(&gap, &vec![gap[0]; gap.len()], 1e-6);
}

#[test]
fn units_shift_the_greek_strip_by_their_delta_alone() {
    let (params, forwards, surface) = common::market();
    let v = common::valuation(&params, &forwards, &surface);
    let plain = common::book();
    let mut with = common::book();
    with[1].units = vec![unit("XSP", 5, dec!(650)), unit("SPX", -3, dec!(6500))];
    assert_relative_eq!(unit_greeks(&with[1].units).delta, -2.5);
    assert_relative_eq!(
        book_greeks(&v, &with).delta,
        book_greeks(&v, &plain).delta - 2.5,
        epsilon = 1e-9
    );

    let strip = |book: &[Position]| {
        compute(book, &v, &RiskGraphSpec::default())
            .unwrap()
            .t0_greeks
            .unwrap()
    };
    let (a, b) = (strip(&plain), strip(&with));
    let shifted: Vec<f64> = a.delta.iter().map(|d| d - 2.5).collect();
    close(&b.delta, &shifted, 1e-9);
    assert_eq!(a.gamma, b.gamma);
    assert_eq!(a.theta, b.theta);
    assert_eq!(a.vega, b.vega);
    assert_eq!(a.weighted_vega, b.weighted_vega);
    assert_eq!(a.weighted_vega_reference, b.weighted_vega_reference);
}

#[test]
fn a_spot_override_does_not_move_the_unit_line() {
    let (params, forwards, surface) = common::market();
    let v = common::valuation(&params, &forwards, &surface);
    let book = [position(vec![], vec![unit("SPX", 5, dec!(6500))])];
    let spec = RiskGraphSpec {
        spot_override: Some(6000.0),
        price_range: Some(PriceRange::Absolute {
            min: 5500.0,
            max: 7000.0,
        }),
        ..RiskGraphSpec::default()
    };
    let graph = compute(&book, &v, &spec).unwrap();
    assert_relative_eq!(at_spot(&graph, 6000.0), -2500.0, epsilon = 1e-6);
    assert_relative_eq!(at_spot(&graph, SPOT), 0.0, epsilon = 1e-6);
}

// ------------------------------------------------- constant-maturity ATM IV

/// 30 days out from the synthetic now, 2026-08-31.
const DAYS: u32 = 30;

fn out(days: u64) -> NaiveDate {
    wingspan_core::calendar::market_date(common::now()) + Days::new(days)
}

/// Quotes either side of `spot` on each `(expiry, vol)`, off the configured
/// carry.
fn quotes(underlying: &str, spot: f64, expiries: &[(NaiveDate, f64)]) -> Vec<OptionQuote> {
    let params = PricingParams::default();
    let curve = ForwardCurve::flat(&params);
    let atm = Decimal::from(spot as i64);
    let mut quotes = Vec::new();
    for (expiry, vol) in expiries {
        for strike in [atm - dec!(5), atm, atm + dec!(5)] {
            for right in [Right::Call, Right::Put] {
                let contract = OptionContract {
                    underlying: underlying.into(),
                    root: underlying.into(),
                    expiry: *expiry,
                    settlement: Settlement::Pm,
                    strike,
                    right,
                    multiplier: 100,
                };
                let t = common::t_of(&contract);
                let price = wingspan_pricing::bsm::price(
                    right,
                    curve.forward(*expiry, spot, t),
                    strike.to_f64().unwrap(),
                    curve.discount(t),
                    *vol,
                    t,
                );
                quotes.push(OptionQuote {
                    contract,
                    bid: None,
                    ask: None,
                    last: None,
                    mark: Decimal::from_f64_retain(price),
                    iv_hint: None,
                    greeks_hint: None,
                    as_of: common::now(),
                    volume: None,
                    open_interest: None,
                });
            }
        }
    }
    quotes
}

fn iv_of(product: &str, spot: f64, quotes: &[OptionQuote]) -> Option<(f64, Vec<NaiveDate>)> {
    let params = PricingParams::default();
    constant_maturity_iv(common::now(), product, spot, quotes, &params, DAYS)
        .map(|c| (c.iv, c.expiries))
}

#[test]
fn a_flat_surface_returns_its_own_vol() {
    let (near, far) = (out(18), out(46));
    let (iv, expiries) = iv_of(
        "AAPL",
        340.0,
        &quotes("AAPL", 340.0, &[(near, 0.27), (far, 0.27)]),
    )
    .unwrap();
    assert_relative_eq!(iv, 0.27, epsilon = 1e-3);
    assert_eq!(expiries, [near, far]);
}

#[test]
fn an_expiry_exactly_on_the_day_is_used_alone() {
    let chain = quotes(
        "AAPL",
        340.0,
        &[(out(18), 0.20), (out(30), 0.31), (out(46), 0.40)],
    );
    let (iv, expiries) = iv_of("AAPL", 340.0, &chain).unwrap();
    assert_relative_eq!(iv, 0.31, epsilon = 1e-4);
    assert_eq!(expiries, [out(30)]);
}

#[test]
fn between_two_expiries_it_is_the_term_structures_interpolation() {
    let (near, far) = (out(18), out(46));
    let chain = quotes("AAPL", 340.0, &[(near, 0.20), (far, 0.30)]);
    let (iv, expiries) = iv_of("AAPL", 340.0, &chain).unwrap();

    let params = PricingParams::default();
    let curve = wingspan_pricing::forward::chain_curve(
        common::now(),
        "AAPL",
        340.0,
        &chain,
        &ForwardCurve::flat(&params),
        &params,
    );
    let (surface, _) = VolSurface::solve_quotes(common::now(), 340.0, &chain, &curve, &ACT_365);
    let (want, from) = surface.term_atm_iv(out(30), 340.0, 30.0 / 365.0).unwrap();
    assert_relative_eq!(iv, want);
    assert_eq!(expiries, from);
    assert_eq!(expiries, [near, far]);
    assert!(iv > 0.20 && iv < 0.30, "{iv}");
}

#[test]
fn one_side_only_is_flat_and_nothing_usable_is_none() {
    for days in [18, 46] {
        let chain = quotes("XSP", 650.0, &[(out(days), 0.22)]);
        let (iv, expiries) = iv_of("XSP", 650.0, &chain).unwrap();
        assert_relative_eq!(iv, 0.22, epsilon = 1e-4);
        assert_eq!(expiries, [out(days)]);
        // Another underlying's quotes answer for nobody else.
        assert_eq!(iv_of("SPX", 650.0, &chain), None);
        assert_eq!(iv_of("XSP", f64::NAN, &chain), None);
    }
    assert_eq!(iv_of("AAPL", 340.0, &[]), None);
}
