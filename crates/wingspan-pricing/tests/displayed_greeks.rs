//! The opt-in provider-greeks override on the "now" displays, over the shared
//! synthetic market. Per greek, never per contract; settled legs never
//! overridden; XSP through its SPXW proxy; and with no override every number
//! is bit-for-bit the old one.

mod common;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::GreeksHint;
use wingspan_pricing::chain::{chain_analytics, chain_analytics_with};
use wingspan_pricing::displayed::{
    displayed_contract_greeks, displayed_leg_greeks, displayed_position_greeks,
    displayed_weighted_vega, displayed_weighted_vega_with_reference,
};
use wingspan_pricing::greeks::{self, Greeks};
use wingspan_pricing::market::Market;
use wingspan_pricing::position::PositionLeg;
use wingspan_pricing::weighted_vega::{self, VegaReference, WeightedVegaParams};
use wingspan_pricing::{
    GreekFlags, GreekOrigin, GreekOrigins, PricingParams, ProviderGreeks, ACT_365,
};

fn market() -> Market {
    Market::from_snapshot(&common::snapshot(), PricingParams::default()).unwrap()
}

fn spxw(strike: i64, right: Right) -> OptionContract {
    common::contract(common::front_expiry(), strike, right)
}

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

/// An AM contract that settled this morning (09:30 ET, "now" is 13:00 ET).
fn settled() -> OptionContract {
    OptionContract {
        expiry: NaiveDate::from_ymd_opt(2026, 8, 31).unwrap(),
        ..common::contract(common::back_expiry(), 6500, Right::Put)
    }
}

/// delta/theta/vega only, as on Options Standard.
fn first_order() -> GreeksHint {
    GreeksHint {
        delta: Some(-0.31),
        gamma: None,
        theta: Some(-1.7),
        vega: Some(4.2),
    }
}

fn provider_with(c: &OptionContract, hint: GreeksHint) -> ProviderGreeks {
    let mut p = ProviderGreeks::new();
    p.insert(c.clone(), hint);
    p
}

#[test]
fn per_greek_override_with_computed_gamma() {
    let m = market();
    let v = m.valuation();
    let c = spxw(6100, Right::Put);
    let p = provider_with(&c, first_order());
    let computed = greeks::contract_greeks(&v, &c, v.spot, v.now, 0.0);
    let (g, flags) = displayed_contract_greeks(&v, &c, Some(&p));
    assert_eq!(g.delta, -0.31);
    assert_eq!(g.theta, -1.7);
    assert_eq!(g.vega, 4.2);
    assert_eq!(g.gamma, computed.gamma, "gamma stays ours");
    assert_eq!(
        flags,
        GreekFlags {
            delta: true,
            gamma: false,
            theta: true,
            vega: true
        }
    );
}

#[test]
fn provider_gamma_is_used_when_present() {
    let m = market();
    let v = m.valuation();
    let c = spxw(6100, Right::Put);
    let p = provider_with(
        &c,
        GreeksHint {
            gamma: Some(0.0007),
            ..first_order()
        },
    );
    let (g, flags) = displayed_contract_greeks(&v, &c, Some(&p));
    assert_eq!(g.gamma, 0.0007);
    assert!(flags.gamma && flags.delta && flags.theta && flags.vega);
}

#[test]
fn a_missing_or_non_finite_hint_falls_back_per_greek() {
    let m = market();
    let v = m.valuation();
    let c = spxw(6100, Right::Put);
    let computed = greeks::contract_greeks(&v, &c, v.spot, v.now, 0.0);

    // No hint for the contract at all.
    let other = provider_with(&spxw(6200, Right::Put), first_order());
    assert_eq!(
        displayed_contract_greeks(&v, &c, Some(&other)),
        (computed, GreekFlags::NONE)
    );

    // A non-finite value is dropped by the container; the rest still count.
    let p = provider_with(
        &c,
        GreeksHint {
            delta: Some(f64::NAN),
            gamma: None,
            theta: Some(f64::INFINITY),
            vega: Some(3.0),
        },
    );
    let (g, flags) = displayed_contract_greeks(&v, &c, Some(&p));
    assert_eq!(g.delta, computed.delta);
    assert_eq!(g.theta, computed.theta);
    assert_eq!(g.vega, 3.0);
    assert!(!flags.delta && !flags.theta && flags.vega);

    // Nothing finite: not stored.
    let mut empty = ProviderGreeks::new();
    empty.insert(
        c.clone(),
        GreeksHint {
            delta: Some(f64::NAN),
            ..GreeksHint::default()
        },
    );
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
}

#[test]
fn from_quotes_keeps_only_quotes_with_a_usable_hint() {
    let snap = common::snapshot();
    let mut quotes = snap.quotes;
    quotes.truncate(3);
    quotes[0].greeks_hint = Some(first_order());
    quotes[1].greeks_hint = Some(GreeksHint {
        vega: Some(f64::NAN),
        ..GreeksHint::default()
    });
    let p = ProviderGreeks::from_quotes(&quotes);
    assert_eq!(p.len(), 1);
    assert_eq!(p.get(&quotes[0].contract), Some(&first_order()));
    assert!(p.get(&quotes[2].contract).is_none());
}

#[test]
fn settled_contracts_ignore_hints() {
    let m = market();
    let v = m.valuation();
    let c = settled();
    assert!(v.is_settled(&c));
    let p = provider_with(&c, first_order());
    let (g, flags) = displayed_contract_greeks(&v, &c, Some(&p));
    assert_eq!(g, Greeks::ZERO);
    assert_eq!(flags, GreekFlags::NONE);
    // And a settled leg does not colour the origin of a position.
    let live = PositionLeg::new(spxw(6100, Right::Put), -1);
    let legs = [PositionLeg::new(c.clone(), 1), live.clone()];
    let mut p2 = p.clone();
    p2.insert(live.contract.clone(), first_order());
    let (_, origins) = displayed_position_greeks(&v, &legs, Some(&p2));
    assert_eq!(origins.delta, GreekOrigin::Provider);
    assert_eq!(origins.gamma, GreekOrigin::Computed);
    // All settled: computed.
    let (g, origins) = displayed_position_greeks(&v, &legs[..1], Some(&p));
    assert_eq!(g, Greeks::ZERO);
    assert_eq!(origins, GreekOrigins::COMPUTED);
}

#[test]
fn leg_scaling_matches_the_model_path() {
    let m = market();
    let v = m.valuation();
    let c = spxw(6100, Right::Put);
    let leg = PositionLeg::new(c.clone(), -3);
    let p = provider_with(&c, first_order());
    let (per, flags) = displayed_contract_greeks(&v, &c, Some(&p));
    let (scaled, flags2) = displayed_leg_greeks(&v, &leg, Some(&p));
    assert_eq!(scaled, per.scaled(-300.0));
    assert_eq!(flags, flags2);
    assert_eq!(scaled.delta, -0.31 * -300.0);
}

#[test]
fn xsp_takes_its_spxw_proxys_hint_scaled_by_a_tenth() {
    let m = market();
    let v = m.valuation();
    // XSP 610 put == SPXW 6100 put.
    let x = xsp(dec!(610), Right::Put);
    let proxy = spxw(6100, Right::Put);
    assert_eq!(x.proxy_contract(), proxy);
    let p = provider_with(&proxy, first_order());
    let computed = greeks::contract_greeks(&v, &x, v.spot, v.now, 0.0);
    let (g, flags) = displayed_contract_greeks(&v, &x, Some(&p));
    assert_eq!(g.delta, -0.31 * 0.1);
    assert_eq!(g.theta, -1.7 * 0.1);
    assert_eq!(g.vega, 4.2 * 0.1);
    assert_eq!(g.gamma, computed.gamma);
    assert!(flags.delta && !flags.gamma);
    // Ten XSP == one SPXW in dollars-per-SPX-point terms.
    let ten = PositionLeg::new(x.clone(), 10);
    let one = PositionLeg::new(proxy.clone(), 1);
    let (gx, _) = displayed_leg_greeks(&v, &ten, Some(&p));
    let (gs, _) = displayed_leg_greeks(&v, &one, Some(&p));
    approx::assert_relative_eq!(gx.delta, gs.delta, max_relative = 1e-12);
    approx::assert_relative_eq!(gx.vega, gs.vega, max_relative = 1e-12);
    // A hint keyed by the XSP contract itself is never consulted.
    let by_xsp = provider_with(&x, first_order());
    assert_eq!(
        displayed_contract_greeks(&v, &x, Some(&by_xsp)),
        (computed, GreekFlags::NONE)
    );
}

#[test]
fn weighted_vega_uses_displayed_vega_with_unchanged_weights() {
    let m = market();
    let v = m.valuation();
    let near = spxw(6100, Right::Put);
    let far = common::contract(common::back_expiry(), 6000, Right::Put);
    let legs = [
        PositionLeg::new(near.clone(), -2),
        PositionLeg::new(far.clone(), 1),
    ];
    let mut p = ProviderGreeks::new();
    p.insert(near.clone(), first_order());
    p.insert(
        far.clone(),
        GreeksHint {
            vega: Some(9.0),
            ..GreeksHint::default()
        },
    );
    let (r, k) = (30.0, 0.5);
    let (value, origin) = displayed_weighted_vega_with_reference(&v, &legs, r, k, Some(&p));
    let expect: f64 = legs
        .iter()
        .map(|l| {
            let vega = if l.contract == near { 4.2 } else { 9.0 };
            vega * l.scale() * weighted_vega::leg_vega_weight(l, v.now, r, k)
        })
        .sum();
    assert_eq!(value, expect);
    assert_eq!(origin, GreekOrigin::Provider);

    // One leg without a hint: mixed.
    let mut half = ProviderGreeks::new();
    half.insert(near, first_order());
    let (_, origin) = displayed_weighted_vega_with_reference(&v, &legs, r, k, Some(&half));
    assert_eq!(origin, GreekOrigin::Mixed);

    // The resolving wrapper reports the same reference as the old one.
    let params = WeightedVegaParams {
        reference: VegaReference::FrontExpiry,
        exponent: 0.5,
    };
    let (wv, _) = displayed_weighted_vega(&v, &legs, &params, Some(&p));
    let old = weighted_vega::weighted_vega(&v, &legs, &params);
    assert_eq!(wv.reference_dte, old.reference_dte);
    assert_eq!(wv.reference_label, old.reference_label);
    assert_eq!(wv.exponent, old.exponent);
}

#[test]
fn market_entry_points_apply_the_override() {
    let m = market();
    let c = spxw(6100, Right::Put);
    let leg = PositionLeg::new(c.clone(), -2);
    let p = provider_with(&c, first_order());
    let (a, flags) = m.leg_analytics_with(&leg, Some(&p));
    assert_eq!(a.greeks.delta, -0.31);
    assert_eq!(a.position_greeks.delta, -0.31 * -200.0);
    assert!(flags.delta && !flags.gamma);
    // IV/mark/model value are never touched.
    let base = m.leg_analytics(&leg);
    assert_eq!(a.iv, base.iv);
    assert_eq!(a.mark, base.mark);
    assert_eq!(a.model_value, base.model_value);
    let (total, origins) = m.position_greeks_with(&[leg], Some(&p));
    assert_eq!(total, a.position_greeks);
    assert_eq!(origins.vega, GreekOrigin::Provider);
    assert_eq!(origins.gamma, GreekOrigin::Computed);
}

#[test]
fn no_override_is_bit_for_bit_the_old_path() {
    let m = market();
    let v = m.valuation();
    let empty = ProviderGreeks::new();
    let book = common::book();
    for position in &book {
        for leg in &position.legs {
            let old = m.leg_analytics(leg);
            for p in [None, Some(&empty)] {
                let (new, flags) = m.leg_analytics_with(leg, p);
                assert_eq!(new, old);
                assert_eq!(flags, GreekFlags::NONE);
                assert_eq!(
                    new.greeks,
                    greeks::contract_greeks(&v, &leg.contract, v.spot, v.now, 0.0)
                );
                assert_eq!(
                    new.position_greeks,
                    greeks::leg_greeks(&v, leg, v.spot, v.now, 0.0)
                );
            }
        }
        for p in [None, Some(&empty)] {
            let (g, o) = m.position_greeks_with(&position.legs, p);
            assert_eq!(g, m.position_greeks(&position.legs));
            assert_eq!(o, GreekOrigins::COMPUTED);
        }
    }
    let legs: Vec<PositionLeg> = book.iter().flat_map(|p| p.legs.clone()).collect();
    let params = WeightedVegaParams::default();
    for p in [None, Some(&empty)] {
        let (g, _) = displayed_position_greeks(&v, &legs, p);
        assert_eq!(g, greeks::position_greeks_now(&v, &legs));
        let (wv, origin) = displayed_weighted_vega(&v, &legs, &params, p);
        assert_eq!(wv, weighted_vega::weighted_vega(&v, &legs, &params));
        assert_eq!(origin, GreekOrigin::Computed);
    }
}

#[test]
fn chain_rows_take_the_override_only_where_an_iv_solved() {
    let params = PricingParams::default();
    let snap = common::snapshot();
    let (_, forwards, _) = common::market();
    let mut quotes: Vec<_> = snap
        .quotes
        .iter()
        .filter(|q| q.contract.expiry == common::front_expiry())
        .cloned()
        .collect();
    let hinted = spxw(6100, Right::Put);
    let unsolved = spxw(6200, Right::Put);
    // Cross the 6200 put so its IV cannot be solved.
    for q in &mut quotes {
        if q.contract == unsolved {
            q.bid = Some(dec!(500));
            q.ask = Some(dec!(1));
            q.mark = Some(dec!(120));
        }
    }
    let mut p = ProviderGreeks::new();
    p.insert(hinted.clone(), first_order());
    p.insert(unsolved.clone(), first_order());

    let (old, w_old) = chain_analytics(common::now(), common::SPOT, &forwards, &params, &quotes);
    let (none, w_none) = chain_analytics_with(
        common::now(),
        common::SPOT,
        &forwards,
        &params,
        &quotes,
        None,
    );
    assert_eq!(old, none);
    assert_eq!(w_old, w_none);
    assert!(old.iter().all(|r| r.greeks_source == GreekFlags::NONE));

    let (rows, w) = chain_analytics_with(
        common::now(),
        common::SPOT,
        &forwards,
        &params,
        &quotes,
        Some(&p),
    );
    assert_eq!(w, w_old, "warnings are the solver's, unchanged");
    for (row, base) in rows.iter().zip(&old) {
        assert_eq!(row.iv, base.iv);
        assert_eq!(row.mark, base.mark);
        if row.contract == hinted {
            let g = row.greeks.unwrap();
            assert_eq!((g.delta, g.theta, g.vega), (-0.31, -1.7, 4.2));
            assert_eq!(g.gamma, base.greeks.unwrap().gamma);
            assert!(row.greeks_source.delta && !row.greeks_source.gamma);
        } else if row.contract == unsolved {
            assert!(row.greeks.is_none(), "no IV, no greeks, even with a hint");
            assert_eq!(row.greeks_source, GreekFlags::NONE);
        } else {
            assert_eq!(row, base);
        }
    }
}

#[test]
fn greeks_source_deserializes_when_absent() {
    let (_, forwards, _) = common::market();
    let params = PricingParams::default();
    let quotes: Vec<_> = common::snapshot().quotes.into_iter().take(2).collect();
    let (rows, _) = chain_analytics(common::now(), common::SPOT, &forwards, &params, &quotes);
    let mut json = serde_json::to_value(&rows[0]).unwrap();
    json.as_object_mut().unwrap().remove("greeks_source");
    let back: wingspan_pricing::ContractAnalytics = serde_json::from_value(json).unwrap();
    assert_eq!(back.greeks_source, GreekFlags::NONE);
    let _ = ACT_365;
}
