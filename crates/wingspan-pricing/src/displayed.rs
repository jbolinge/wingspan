//! The greeks the user *reads* now, with an opt-in provider override.
//!
//! Everything hypothetical (the risk graph, T+n lines, what-ifs) is modeled
//! and never sees this module. Only the "now" displays — positions table,
//! per-trade and portfolio totals, weighted vega, the option chain — may take
//! a provider's greeks, and only when the caller passes a [`ProviderGreeks`].
//! With `None` (or an empty set) every function here returns exactly what the
//! existing computed function returns, bit for bit.
//!
//! The rule is per greek, never per contract and never mixed inside one
//! greek: a provider value is used when it is present and finite, otherwise
//! that one greek is computed (gamma on an Options Standard subscription).
//! A settled or expired contract is never overridden: its greeks are cash
//! (zero) or intrinsic's slope, whatever a stale hint says.
//!
//! Hints are keyed by the QUOTED contract. An XSP contract priced off its own
//! quote takes its own hint, converted from XSP points to the SPX points every
//! greek is quoted in (delta × 0.1, gamma × 0.01, theta and vega as they are);
//! a greek its hint lacks is computed, never borrowed from the proxy. One
//! priced through its proxy takes the proxy's hint × the proxy scale (0.1),
//! the same homogeneity `contract_greeks` applies.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use wingspan_core::contract::OptionContract;
use wingspan_core::market::{GreeksHint, OptionQuote};

use crate::greeks::{self, Greeks};
use crate::position::PositionLeg;
use crate::valuation::Valuation;
use crate::weighted_vega::{self, WeightedVega, WeightedVegaParams};

/// Provider greeks per QUOTED contract, already in Wingspan units (delta,
/// gamma per point of the contract's own underlying; theta per calendar day; vega per vol point),
/// per contract (qty 1, multiplier not applied).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderGreeks {
    by_contract: BTreeMap<OptionContract, GreeksHint>,
}

fn finite(x: Option<f64>) -> Option<f64> {
    x.filter(|v| v.is_finite())
}

fn sanitize(hint: GreeksHint) -> GreeksHint {
    GreeksHint {
        delta: finite(hint.delta),
        gamma: finite(hint.gamma),
        theta: finite(hint.theta),
        vega: finite(hint.vega),
    }
}

fn has_any(hint: &GreeksHint) -> bool {
    hint.delta.is_some() || hint.gamma.is_some() || hint.theta.is_some() || hint.vega.is_some()
}

impl ProviderGreeks {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every quote whose `greeks_hint` has at least one finite value
    /// (non-finite values become `None`).
    #[must_use]
    pub fn from_quotes(quotes: &[OptionQuote]) -> Self {
        let mut out = Self::new();
        for quote in quotes {
            if let Some(hint) = quote.greeks_hint {
                out.insert(quote.contract.clone(), hint);
            }
        }
        out
    }

    /// Insert a hint; non-finite values are dropped, and a hint with nothing
    /// finite left is not stored at all.
    pub fn insert(&mut self, contract: OptionContract, hint: GreeksHint) {
        let hint = sanitize(hint);
        if has_any(&hint) {
            self.by_contract.insert(contract, hint);
        } else {
            self.by_contract.remove(&contract);
        }
    }

    #[must_use]
    pub fn get(&self, contract: &OptionContract) -> Option<&GreeksHint> {
        self.by_contract.get(contract)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_contract.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_contract.is_empty()
    }
}

/// Which of one contract's four greeks are the provider's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GreekFlags {
    pub delta: bool,
    pub gamma: bool,
    pub theta: bool,
    pub vega: bool,
}

impl GreekFlags {
    pub const NONE: Self = Self {
        delta: false,
        gamma: false,
        theta: false,
        vega: false,
    };

    #[must_use]
    pub const fn any(self) -> bool {
        self.delta || self.gamma || self.theta || self.vega
    }
}

/// One greek's origin over a set of contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GreekOrigin {
    Computed,
    Provider,
    Mixed,
}

impl GreekOrigin {
    #[must_use]
    pub const fn of(flag: bool) -> Self {
        if flag {
            Self::Provider
        } else {
            Self::Computed
        }
    }

    /// Equal origins stay; different ones are [`GreekOrigin::Mixed`].
    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Computed, Self::Computed) => Self::Computed,
            (Self::Provider, Self::Provider) => Self::Provider,
            _ => Self::Mixed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GreekOrigins {
    pub delta: GreekOrigin,
    pub gamma: GreekOrigin,
    pub theta: GreekOrigin,
    pub vega: GreekOrigin,
}

impl GreekOrigins {
    pub const COMPUTED: Self = Self {
        delta: GreekOrigin::Computed,
        gamma: GreekOrigin::Computed,
        theta: GreekOrigin::Computed,
        vega: GreekOrigin::Computed,
    };

    #[must_use]
    pub const fn of(flags: GreekFlags) -> Self {
        Self {
            delta: GreekOrigin::of(flags.delta),
            gamma: GreekOrigin::of(flags.gamma),
            theta: GreekOrigin::of(flags.theta),
            vega: GreekOrigin::of(flags.vega),
        }
    }

    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        Self {
            delta: self.delta.merge(other.delta),
            gamma: self.gamma.merge(other.gamma),
            theta: self.theta.merge(other.theta),
            vega: self.vega.merge(other.vega),
        }
    }
}

impl Default for GreekOrigins {
    fn default() -> Self {
        Self::COMPUTED
    }
}

/// Whether the contract is still exposed now (neither settled nor at its
/// settlement instant) — the only contracts a provider hint may speak for.
fn is_live(v: &Valuation<'_>, contract: &OptionContract) -> bool {
    !(v.is_settled(contract) || v.t_at(contract, v.now) <= 0.0)
}

/// THE per-greek rule, per contract, now (`v.spot`, `v.now`, no vol shift).
#[must_use]
pub fn displayed_contract_greeks(
    v: &Valuation<'_>,
    contract: &OptionContract,
    provider: Option<&ProviderGreeks>,
) -> (Greeks, GreekFlags) {
    let computed = greeks::contract_greeks(v, contract, v.spot, v.now, 0.0);
    let Some(provider) = provider else {
        return (computed, GreekFlags::NONE);
    };
    if !is_live(v, contract) {
        return (computed, GreekFlags::NONE);
    }
    // The factor per greek from the hint's contract to this one, in SPX points.
    let (hint, scale) = if let Some(product) = v.own_product(contract) {
        let per_point = 1.0 / product.ratio;
        let scale = Greeks {
            delta: per_point,
            gamma: per_point * per_point,
            theta: 1.0,
            vega: 1.0,
        };
        (provider.get(contract), scale)
    } else {
        let (proxy, scale) = contract.pricing_proxy();
        let scale = Greeks {
            delta: scale,
            gamma: scale,
            theta: scale,
            vega: scale,
        };
        (provider.get(&proxy), scale)
    };
    let Some(hint) = hint else {
        return (computed, GreekFlags::NONE);
    };
    let pick = |hint: Option<f64>, scale: f64, computed: f64| match finite(hint) {
        Some(x) => (x * scale, true),
        None => (computed, false),
    };
    let (delta, d) = pick(hint.delta, scale.delta, computed.delta);
    let (gamma, g) = pick(hint.gamma, scale.gamma, computed.gamma);
    let (theta, t) = pick(hint.theta, scale.theta, computed.theta);
    let (vega, ve) = pick(hint.vega, scale.vega, computed.vega);
    (
        Greeks {
            delta,
            gamma,
            theta,
            vega,
        },
        GreekFlags {
            delta: d,
            gamma: g,
            theta: t,
            vega: ve,
        },
    )
}

/// `displayed_contract_greeks(...).0.scaled(leg.scale())`.
#[must_use]
pub fn displayed_leg_greeks(
    v: &Valuation<'_>,
    leg: &PositionLeg,
    provider: Option<&ProviderGreeks>,
) -> (Greeks, GreekFlags) {
    let (g, flags) = displayed_contract_greeks(v, &leg.contract, provider);
    (g.scaled(leg.scale()), flags)
}

/// Sum of the displayed leg greeks in leg order. Origins are merged over LIVE
/// legs only; with no live leg they are all computed.
#[must_use]
pub fn displayed_position_greeks(
    v: &Valuation<'_>,
    legs: &[PositionLeg],
    provider: Option<&ProviderGreeks>,
) -> (Greeks, GreekOrigins) {
    let mut origins: Option<GreekOrigins> = None;
    let total = legs
        .iter()
        .map(|leg| {
            let (g, flags) = displayed_leg_greeks(v, leg, provider);
            if is_live(v, &leg.contract) {
                let o = GreekOrigins::of(flags);
                origins = Some(origins.map_or(o, |acc| acc.merge(o)));
            }
            g
        })
        .sum();
    (total, origins.unwrap_or(GreekOrigins::COMPUTED))
}

/// `Σ displayed leg vega × leg_vega_weight`, same order and arithmetic as
/// [`weighted_vega::weighted_vega_with_reference`]; the origin is the vega
/// origin over live legs.
#[must_use]
pub fn displayed_weighted_vega_with_reference(
    v: &Valuation<'_>,
    legs: &[PositionLeg],
    reference_dte: f64,
    exponent: f64,
    provider: Option<&ProviderGreeks>,
) -> (f64, GreekOrigin) {
    let mut origin: Option<GreekOrigin> = None;
    let value = legs
        .iter()
        .map(|leg| {
            let (g, flags) = displayed_leg_greeks(v, leg, provider);
            if is_live(v, &leg.contract) {
                let o = GreekOrigin::of(flags.vega);
                origin = Some(origin.map_or(o, |acc| acc.merge(o)));
            }
            g.vega * weighted_vega::leg_vega_weight(leg, v.now, reference_dte, exponent)
        })
        .sum();
    (value, origin.unwrap_or(GreekOrigin::Computed))
}

/// As [`weighted_vega::weighted_vega`] (reference resolved over `legs`), but
/// displayed.
#[must_use]
pub fn displayed_weighted_vega(
    v: &Valuation<'_>,
    legs: &[PositionLeg],
    params: &WeightedVegaParams,
    provider: Option<&ProviderGreeks>,
) -> (WeightedVega, GreekOrigin) {
    let (reference_dte, reference_label) =
        weighted_vega::resolve_reference(legs, v.now, params.reference);
    let (value, origin) =
        displayed_weighted_vega_with_reference(v, legs, reference_dte, params.exponent, provider);
    (
        WeightedVega {
            value,
            reference_dte,
            reference_label,
            exponent: params.exponent,
        },
        origin,
    )
}
