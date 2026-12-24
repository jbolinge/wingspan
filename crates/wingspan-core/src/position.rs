//! Netting a trade's orders into a position, and the P&L that follows.
//!
//! # The identity everything hangs off
//!
//! ```text
//! P&L(total)  = Σ mark·qty·mult  +  Σ order cash flows  −  fees
//! realized    = Σ (exit − entry)·closed qty·mult                    (pre-fee)
//!             + Σ (settlement − entry)·qty·mult over expired legs
//! P&L(open)   = P&L(total) − realized + fees
//! ```
//!
//! An expired leg has settled, so its result is banked: it counts in
//! `realized` and never in `open` (`TradePosition::realized` stays the
//! mark-independent closed-lot part; `Pnl::realized` adds the settlements).
//!
//! The P&L % denominator is `cost_basis`, and it is deliberately **not**
//! `|net_cash_flow|`: only the *opening* half of each fill counts as premium
//! committed, so closing a trade out — or rolling a leg — never rewrites the
//! denominator. (For a fully closed trade the residual cash simply *is* the
//! pre-fee P&L, which would make every such trade print about ±100%.)
//!
//! `realized` is deliberately **pre-fee**: it and `fees` are separate fields
//! on the wire (`docs/IPC.md`), and adding fees into both would double-count
//! them. `BSH` in the fixtures is the worked example: realized −$433 on the
//! rolled-out Sep put, −$177 unrealised on the surviving Oct put, $3.78 of
//! fees, total −$613.78.
//!
//! Entry prices come from the statement's per-leg fill prices, tracked as a
//! running weighted average per contract in execution-time order (a trade
//! file lists its orders out of order, so the clock — not the file — decides
//! what closed what).

use std::cmp::Reverse;
use std::collections::BTreeMap;

use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::contract::{unit_noun, Instrument, OptionContract, DEFAULT_UNDERLYING};
use crate::order::{Fees, Order, OrderSource, OrderStatus, QuarantineReason, Side};
use crate::strategy::Strategy;
use crate::trade::{Trade, TradeStatus};
use crate::warning::Warning;

/// One netted contract the trade still holds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PositionLeg {
    pub contract: OptionContract,
    /// Signed net quantity.
    pub qty: i32,
    /// Weighted-average entry price per contract; `None` when the only orders
    /// touching this contract were unmatched (no statement, no fill price).
    pub avg_cost: Option<Decimal>,
}

impl PositionLeg {
    /// Cost basis in dollars: `avg_cost × qty × multiplier`.
    #[must_use]
    pub fn cost_basis(&self) -> Option<Decimal> {
        self.avg_cost
            .map(|c| c * Decimal::from(self.qty) * Decimal::from(self.contract.multiplier))
    }
}

/// Net units of an underlying the trade still holds (shares, or index units).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitHolding {
    /// The product: `AAPL`, `SPX`, `XSP`.
    pub underlying: String,
    /// Signed net quantity.
    pub qty: i32,
    /// Weighted-average entry price per unit; `None` when unpriced.
    pub avg_cost: Option<Decimal>,
}

/// Which half of a leg's life an event is. `Open` sorts before `Close`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Open,
    Close,
}

/// One side of one leg row, replayed through the cost book.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegEvent {
    pub contract: Instrument,
    /// Signed; the closing event carries the negation of the opening qty.
    pub qty: i32,
    /// `None` = unpriced: quantity only, zero cost basis, nothing banked.
    pub price: Option<Decimal>,
    pub date: NaiveDate,
    pub phase: Phase,
    /// Clock time within the date, when the source carries one. A close with
    /// none of its own may carry its row's opening time.
    pub at: Option<NaiveDateTime>,
    /// Source row number, the last tiebreak in the replay order.
    pub row: u64,
}

/// A leg still on the books whose contract has already expired.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExpiredLeg {
    pub contract: OptionContract,
    pub qty: i32,
    pub avg_cost: Option<Decimal>,
}

/// An order excluded from the position, and why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuarantinedOrder {
    pub raw: String,
    pub source: Option<OrderSource>,
    pub reason: QuarantineReason,
}

/// A trade's orders, netted: what is held, what it cost, what is banked.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TradePosition {
    pub trade_id: String,
    /// Net legs that have not expired yet.
    pub legs: Vec<PositionLeg>,
    /// Net legs whose expiry has passed (valued at settlement, else 0).
    pub expired_legs: Vec<ExpiredLeg>,
    /// Signed cash: negative for a net debit.
    pub net_cash_flow: Decimal,
    pub fees: Fees,
    /// Mark-independent, **pre-fee** realised P&L.
    pub realized: Decimal,
    /// Contracts that were opened and closed again inside this trade.
    pub closed_contracts: i32,
    pub quarantined_orders: Vec<QuarantinedOrder>,
    pub opened_on: NaiveDate,
    pub closed_on: Option<NaiveDate>,
    /// `2x BF 7325/6975/6625 FEB27 · 1x DIAG 8200/8250 MAR/FEB27`
    pub structure: String,
    /// `|premium committed to open|` — the P&L % denominator. Only the
    /// *opening* portion of each fill counts, so closing a trade out (or
    /// rolling a leg) never shrinks the basis it is measured against.
    pub cost_basis: Decimal,
    /// Calendar days from `opened_on` to `closed_on`/today.
    pub dit: i64,
    /// Calendar days to the front expiry of the open legs.
    pub dte: Option<i64>,
    /// Net units of the underlying, sorted by symbol; zero nets are dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<UnitHolding>,
}

impl TradePosition {
    /// Net the trade's orders into a position as of `valuation_date`.
    ///
    /// Quarantined orders contribute nothing — not legs, not cash, not fees.
    #[must_use]
    pub fn build(trade: &Trade, valuation_date: NaiveDate) -> (Self, Vec<Warning>) {
        let mut book = CostBook::default();
        let mut net_cash_flow = Decimal::ZERO;
        let mut fees = Fees::default();

        // Matched orders, oldest fill first: the clock decides what closed
        // what, not the order of the lines in the file.
        let mut matched: Vec<&Order> = trade
            .orders
            .iter()
            .filter(|o| o.status == OrderStatus::Matched && o.execution.is_some())
            .collect();
        matched.sort_by_key(|o| o.execution.as_ref().map(|e| e.at));

        for order in matched {
            let execution = order.execution.as_ref().expect("filtered above");
            fees = fees + execution.fees;
            for fill in &execution.fills {
                let mult = Decimal::from(fill.contract.multiplier);
                net_cash_flow -= fill.price * Decimal::from(fill.qty) * mult;
                book.apply(&fill.contract.clone().into(), fill.qty, fill.price);
            }
        }

        for order in &trade.orders {
            if order.status != OrderStatus::Unmatched {
                continue;
            }
            let cash = order_cash_flow(order);
            net_cash_flow += cash;
            book.add_unpriced_order(&order.legs, cash);
        }

        let quarantined_orders: Vec<QuarantinedOrder> = trade
            .orders
            .iter()
            .filter_map(|o| match &o.status {
                OrderStatus::Quarantined(reason) => Some(QuarantinedOrder {
                    raw: o.raw.clone(),
                    source: o.source.clone(),
                    reason: reason.clone(),
                }),
                _ => None,
            })
            .collect();

        finish_position(
            trade,
            book,
            net_cash_flow,
            fees,
            quarantined_orders,
            structure_summary(&trade.orders),
            valuation_date,
        )
    }

    /// Net a trade's leg events into a position as of `valuation_date`.
    ///
    /// Events are replayed by date, and within a date by [`replay_order`]:
    /// the clock where both sides have one, else opens before closes.
    #[must_use]
    pub fn from_events(
        trade: &Trade,
        events: &[LegEvent],
        fees: Fees,
        valuation_date: NaiveDate,
    ) -> (Self, Vec<Warning>) {
        let mut ordered: Vec<&LegEvent> = events.iter().collect();
        let opened_at: BTreeMap<u64, Option<NaiveDateTime>> = events
            .iter()
            .filter(|e| e.phase == Phase::Open)
            .map(|e| (e.row, e.at))
            .collect();
        ordered.sort_by_key(|e| {
            let own_open = opened_at.get(&e.row).copied().flatten();
            (e.date, replay_order(e, own_open), e.at, e.phase, e.row)
        });

        let mut book = CostBook::default();
        let mut net_cash_flow = Decimal::ZERO;
        let mut opens: BTreeMap<Instrument, i32> = BTreeMap::new();

        for event in &ordered {
            let contract = &event.contract;
            if let Some(price) = event.price {
                net_cash_flow -=
                    price * Decimal::from(event.qty) * Decimal::from(contract.multiplier());
                book.apply(contract, event.qty, price);
            } else {
                book.add_unpriced(contract, event.qty);
            }
            if event.phase == Phase::Open {
                *opens.entry(contract.clone()).or_insert(0) += event.qty;
            }
        }

        let mut opened_legs: Vec<(OptionContract, i32)> = Vec::new();
        let mut opened_units: Vec<(String, i32)> = Vec::new();
        for (instrument, qty) in opens {
            match instrument {
                Instrument::Option(contract) => opened_legs.push((contract, qty)),
                Instrument::Units(symbol) => opened_units.push((symbol, qty)),
            }
        }
        let structure = structure_of(&opened_legs, &opened_units);

        finish_position(
            trade,
            book,
            net_cash_flow,
            fees,
            Vec::new(),
            structure,
            valuation_date,
        )
    }

    /// `Σ fees`, as a positive cost.
    #[must_use]
    pub fn fees_total(&self) -> Decimal {
        self.fees.total()
    }

    /// P&L against a set of marks. See the module docs for the identity.
    #[must_use]
    pub fn pnl(&self, marks: &dyn MarkSource) -> Pnl {
        let mut value = Decimal::ZERO;
        let mut unpriced = Vec::new();
        for leg in &self.legs {
            let mult = Decimal::from(leg.contract.multiplier);
            let mark = marks.mark(&leg.contract).or_else(|| {
                unpriced.push(leg.contract.to_tos_code());
                // No quote: assume unchanged since entry rather than zero, so
                // one missing mark cannot masquerade as a total loss.
                leg.avg_cost
            });
            value += mark.unwrap_or(Decimal::ZERO) * Decimal::from(leg.qty) * mult;
        }
        for holding in &self.units {
            let mark = marks.unit_mark(&holding.underlying).or_else(|| {
                unpriced.push(holding.underlying.clone());
                holding.avg_cost
            });
            value += mark.unwrap_or(Decimal::ZERO) * Decimal::from(holding.qty);
        }
        let mut warnings = Vec::new();
        // An expired leg has settled: its `(settlement − cost)` is banked,
        // not open, so it joins `realized` — the rule the risk graph follows
        // too (its open-only lines leave the leg out, its include-realized
        // lines carry the settlement as cash).
        let mut settled = Decimal::ZERO;
        for leg in &self.expired_legs {
            // Expired: the settlement the mark source knows, else zero and a
            // warning — never a guess from the calendar. An estimate (an AM
            // leg's close, the current level) is used and warned about.
            let mult = Decimal::from(leg.contract.multiplier);
            let settle = if let Some(settled) = marks.settlement(&leg.contract) {
                if let Some(basis) = settled.estimated_against {
                    warnings.push(Warning::ExpiredLegUnknownSettlement {
                        trade_id: self.trade_id.clone(),
                        contract: leg.contract.to_tos_code(),
                        valued_against: Some(basis),
                    });
                }
                settled.price
            } else {
                warnings.push(Warning::ExpiredLegUnknownSettlement {
                    trade_id: self.trade_id.clone(),
                    contract: leg.contract.to_tos_code(),
                    valued_against: None,
                });
                Decimal::ZERO
            };
            let qty = Decimal::from(leg.qty);
            value += settle * qty * mult;
            settled += (settle - leg.avg_cost.unwrap_or(Decimal::ZERO)) * qty * mult;
        }

        let fees = self.fees.total();
        let total = value + self.net_cash_flow - fees;
        let realized = self.realized + settled;
        let open = total - realized + fees;
        let pct = if self.cost_basis.is_zero() {
            None
        } else {
            Some((total / self.cost_basis * Decimal::ONE_HUNDRED).round_dp(4))
        };
        Pnl {
            value,
            open,
            realized,
            fees,
            total,
            cost_basis: self.cost_basis,
            pct,
            unpriced,
            warnings,
        }
    }
}

/// Where an event falls within its date: 0 for an open with no clock time, 1
/// for whatever has one (replayed by the clock), 2 for a close with none.
///
/// So a close at 10:00 comes before a re-open at 12:00, while a date-only
/// event keeps the old rule, opens before closes. A close that is not after
/// its own row's open says nothing usable about the clock and counts as
/// date-only: replayed first it would net against nothing and halve
/// `cost_basis`. A clock time of another date is no time on this one.
fn replay_order(event: &LegEvent, own_open: Option<NaiveDateTime>) -> u8 {
    let at = event.at.filter(|at| at.date() == event.date);
    match (event.phase, at) {
        (Phase::Open, None) => 0,
        (Phase::Close, Some(at)) if own_open.is_none_or(|open| at > open) => 1,
        (Phase::Close, _) => 2,
        (Phase::Open, Some(_)) => 1,
    }
}

/// Shared tail of [`TradePosition::build`] and [`TradePosition::from_events`]:
/// slot the cost book into legs/expired legs/units, compute `dit`/`dte`, and raise
/// the closed-trade-with-open-legs warning.
fn finish_position(
    trade: &Trade,
    book: CostBook,
    net_cash_flow: Decimal,
    fees: Fees,
    quarantined_orders: Vec<QuarantinedOrder>,
    structure: String,
    valuation_date: NaiveDate,
) -> (TradePosition, Vec<Warning>) {
    let mut warnings = Vec::new();
    let (slots, realized, closed_contracts, opening_cash) = book.finish();
    let mut legs = Vec::new();
    let mut expired_legs = Vec::new();
    let mut units = Vec::new();
    for slot in slots {
        let Slot {
            instrument,
            qty,
            avg_cost,
            ..
        } = slot;
        if qty == 0 {
            continue;
        }
        match instrument {
            Instrument::Option(contract) if contract.expiry < valuation_date => {
                expired_legs.push(ExpiredLeg {
                    contract,
                    qty,
                    avg_cost,
                });
            }
            Instrument::Option(contract) => legs.push(PositionLeg {
                contract,
                qty,
                avg_cost,
            }),
            Instrument::Units(underlying) => units.push(UnitHolding {
                underlying,
                qty,
                avg_cost,
            }),
        }
    }

    if trade.status == TradeStatus::Closed && !(legs.is_empty() && units.is_empty()) {
        warnings.push(Warning::ClosedTradeHasOpenLegs {
            trade_id: trade.id.clone(),
            contracts: legs
                .iter()
                .map(|l| l.contract.to_tos_code())
                .chain(units.iter().map(|u| u.underlying.clone()))
                .collect(),
        });
    }

    // A closed trade whose orders never matched has no close date to
    // measure to; running it to the valuation date would let a long-closed
    // trade's days-in-trade climb with the calendar forever, so it stops
    // where the evidence does.
    let dit_end = trade.closed_on.unwrap_or(match trade.status {
        TradeStatus::Closed => trade.opened_on,
        TradeStatus::Open => valuation_date,
    });
    let dit = (dit_end - trade.opened_on).num_days();
    let dte = legs
        .iter()
        .map(|l| l.contract.expiry)
        .min()
        .map(|e| (e - valuation_date).num_days());

    let position = TradePosition {
        trade_id: trade.id.clone(),
        legs,
        expired_legs,
        net_cash_flow,
        fees,
        realized,
        closed_contracts,
        quarantined_orders,
        opened_on: trade.opened_on,
        closed_on: trade.closed_on,
        structure,
        cost_basis: opening_cash.abs(),
        dit,
        dte,
        units,
    };
    (position, warnings)
}

/// P&L for one trade (or one portfolio) at one set of marks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pnl {
    /// Σ mark value of the legs and units still held, plus Σ settlement value of the
    /// expired ones.
    pub value: Decimal,
    /// Unrealised: `Σ (mark − avg cost) × qty × mult` over the open legs and
    /// units.
    pub open: Decimal,
    /// Banked, pre-fee: closed lots, plus each expired leg's
    /// `(settlement − avg cost) × qty × mult`.
    pub realized: Decimal,
    pub fees: Decimal,
    /// `open + realized − fees`.
    pub total: Decimal,
    pub cost_basis: Decimal,
    /// `total ÷ cost_basis × 100`; `None` when the basis is zero.
    pub pct: Option<Decimal>,
    /// Contracts and unit symbols no mark was available for (valued at their
    /// entry price).
    pub unpriced: Vec<String>,
    /// Mark-dependent warnings — currently expired legs with no settlement
    /// print, valued at an estimate (or at zero when there is none).
    pub warnings: Vec<Warning>,
}

impl Pnl {
    /// Sum P&L across trades (for the portfolio cards).
    #[must_use]
    pub fn sum<'a>(parts: impl IntoIterator<Item = &'a Pnl>) -> Pnl {
        let mut out = Pnl {
            value: Decimal::ZERO,
            open: Decimal::ZERO,
            realized: Decimal::ZERO,
            fees: Decimal::ZERO,
            total: Decimal::ZERO,
            cost_basis: Decimal::ZERO,
            pct: None,
            unpriced: Vec::new(),
            warnings: Vec::new(),
        };
        for part in parts {
            out.value += part.value;
            out.open += part.open;
            out.realized += part.realized;
            out.fees += part.fees;
            out.total += part.total;
            out.cost_basis += part.cost_basis;
            out.unpriced.extend(part.unpriced.iter().cloned());
            out.warnings.extend(part.warnings.iter().cloned());
        }
        if !out.cost_basis.is_zero() {
            out.pct = Some((out.total / out.cost_basis * Decimal::ONE_HUNDRED).round_dp(4));
        }
        out
    }
}

/// Where a mark comes from. Implemented by the market-data layer; the
/// statement's own `Mark` column is the offline fallback.
pub trait MarkSource {
    fn mark(&self, contract: &OptionContract) -> Option<Decimal>;

    /// The price of one unit of `underlying` itself, in its own points.
    fn unit_mark(&self, _underlying: &str) -> Option<Decimal> {
        None
    }

    /// What an **expired** contract settled at, and on what evidence.
    ///
    /// The default treats this source's own mark as a settlement print —
    /// right for a statement's marks or a hand-built table. The app's model
    /// marks override it to fall back on the recorded index close and then
    /// the current level, saying so in [`Settled::estimated_against`].
    fn settlement(&self, contract: &OptionContract) -> Option<Settled> {
        self.mark(contract).map(|price| Settled {
            price,
            estimated_against: None,
        })
    }
}

/// An expired contract's value per unit, from [`MarkSource::settlement`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settled {
    pub price: Decimal,
    /// `None` when `price` is the settlement itself (a provider's print, or
    /// the SPX close that *is* a PM settlement); otherwise what the price
    /// was estimated against, as a phrase for the
    /// `expired_leg_unknown_settlement` warning ("the current SPX level
    /// 7750.00").
    pub estimated_against: Option<String>,
}

/// No quotes at all — every leg is valued at its entry price.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoMarks;

impl MarkSource for NoMarks {
    fn mark(&self, _contract: &OptionContract) -> Option<Decimal> {
        None
    }
}

/// Marks keyed by TOS option code (`SPXW260821P5875`), or by the bare symbol
/// for units.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MarkTable(pub BTreeMap<String, Decimal>);

impl MarkTable {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl MarkSource for MarkTable {
    fn mark(&self, contract: &OptionContract) -> Option<Decimal> {
        self.0.get(&contract.to_tos_code()).copied()
    }

    fn unit_mark(&self, underlying: &str) -> Option<Decimal> {
        self.0.get(underlying).copied()
    }
}

impl FromIterator<(String, Decimal)> for MarkTable {
    fn from_iter<T: IntoIterator<Item = (String, Decimal)>>(iter: T) -> Self {
        MarkTable(iter.into_iter().collect())
    }
}

// ------------------------------------------------------------- cost engine

/// Running weighted-average cost for one contract, or one product's units.
#[derive(Debug, Clone)]
struct Slot {
    instrument: Instrument,
    /// Net quantity including legs from unmatched orders.
    qty: i32,
    /// Weighted-average entry price of the *priced* (statement-backed) part,
    /// derived from `priced_cost`. Three lots at two prices do not divide
    /// exactly, so this is for display and for marking unpriced legs — never
    /// for realised P&L, which comes off the running total instead.
    avg_cost: Option<Decimal>,
    /// The part of `qty` that has a price behind it.
    priced_qty: i32,
    /// Signed `Σ price × qty` of that part, carried exactly.
    priced_cost: Decimal,
}

/// The average behind a priced lot; `None` once nothing priced is left.
fn average(priced_cost: Decimal, priced_qty: i32) -> Option<Decimal> {
    (priced_qty != 0).then(|| priced_cost / Decimal::from(priced_qty))
}

/// The average-cost engine: fills in, netted legs plus realised P&L out.
#[derive(Debug, Default)]
struct CostBook {
    slots: Vec<Slot>,
    realized: Decimal,
    closed_contracts: i32,
    /// Signed cash from the *opening* portion of every fill — the premium the
    /// trade actually committed. Unlike `net_cash_flow` it ignores the closing
    /// side, so a buy-back or a roll cannot shrink (or inflate) the basis.
    opening_cash: Decimal,
}

impl CostBook {
    fn slot_index(&mut self, instrument: &Instrument) -> usize {
        if let Some(i) = self.slots.iter().position(|s| s.instrument == *instrument) {
            return i;
        }
        self.slots.push(Slot {
            instrument: instrument.clone(),
            qty: 0,
            avg_cost: None,
            priced_qty: 0,
            priced_cost: Decimal::ZERO,
        });
        self.slots.len() - 1
    }

    /// Net quantity currently on the books for one instrument.
    fn held(&self, instrument: &Instrument) -> i32 {
        self.slots
            .iter()
            .find(|s| s.instrument == *instrument)
            .map_or(0, |s| s.qty)
    }

    /// Apply one priced fill.
    ///
    /// A fill in the same direction as the priced position blends into the
    /// average; a fill in the opposite direction closes against it and banks
    /// `(exit − entry) × closed × direction`. A fill that crosses zero does
    /// both, in that order.
    fn apply(&mut self, instrument: &Instrument, qty: i32, price: Decimal) {
        if qty == 0 {
            return;
        }
        let mult = Decimal::from(instrument.multiplier());
        let i = self.slot_index(instrument);
        let mut remaining = qty;

        let priced = self.slots[i].priced_qty;
        if priced != 0 && priced.signum() != qty.signum() {
            let closing = remaining.abs().min(priced.abs());
            // What the closed part cost, taken off the running total rather
            // than off a divided average: closing a lot out in full — which is
            // every ordinary close — is then exact to the cent, however many
            // prices went into the blend.
            let priced_cost = self.slots[i].priced_cost;
            let consumed = if closing == priced.abs() {
                priced_cost
            } else {
                priced_cost * Decimal::from(closing) / Decimal::from(priced.abs())
            };
            let direction = Decimal::from(priced.signum());
            self.realized += (price * Decimal::from(closing) * direction - consumed) * mult;
            self.closed_contracts += closing;

            let slot = &mut self.slots[i];
            slot.priced_qty -= closing * priced.signum();
            slot.priced_cost -= consumed;
            slot.qty += closing * remaining.signum();
            remaining -= closing * remaining.signum();
            slot.avg_cost = average(slot.priced_cost, slot.priced_qty);
        }

        if remaining != 0 {
            self.opening_cash -= price * Decimal::from(remaining) * mult;
            let slot = &mut self.slots[i];
            slot.priced_cost += price * Decimal::from(remaining);
            slot.priced_qty += remaining;
            slot.qty += remaining;
            slot.avg_cost = average(slot.priced_cost, slot.priced_qty);
        }
    }

    /// Legs from an unmatched order: they count towards the position, but
    /// there is no per-leg price to average in.
    fn add_unpriced(&mut self, instrument: &Instrument, qty: i32) {
        let i = self.slot_index(instrument);
        self.slots[i].qty += qty;
    }

    /// One whole unmatched order: its legs, and the share of its cash that
    /// opened.
    ///
    /// There are no per-leg fill prices to split opening from closing, so the
    /// split is decided the way [`apply`](Self::apply) decides it — by the
    /// legs' signs against the position as it stands. That is the guarantee
    /// the P&L % denominator rests on: a *closing* order that failed to match
    /// (a typo'd price, a statement day that never arrived, an execution
    /// another trade already claimed) must not be allowed to shrink the basis
    /// to the residual cash, which for a closed trade simply *is* the pre-fee
    /// P&L and prints about ±100%.
    fn add_unpriced_order(&mut self, legs: &[(OptionContract, i32)], cash: Decimal) {
        let mut gross = 0;
        let mut opening = 0;
        for (contract, qty) in legs {
            let held = self.held(&contract.clone().into());
            let closing = if held != 0 && held.signum() != qty.signum() {
                qty.abs().min(held.abs())
            } else {
                0
            };
            gross += qty.abs();
            opening += qty.abs() - closing;
        }
        if opening == gross {
            self.opening_cash += cash;
        } else if opening != 0 {
            self.opening_cash += cash * Decimal::from(opening) / Decimal::from(gross);
        }
        for (contract, qty) in legs {
            self.add_unpriced(&contract.clone().into(), *qty);
        }
    }

    /// Netted slots (sorted), realised P&L, the closed-contract count and the
    /// signed opening cash.
    fn finish(self) -> (Vec<Slot>, Decimal, i32, Decimal) {
        let mut slots = self.slots;
        slots.sort_by(|a, b| a.instrument.cmp(&b.instrument));
        (
            slots,
            self.realized,
            self.closed_contracts,
            self.opening_cash,
        )
    }
}

// ------------------------------------------------------------- cash & text

/// An order's cash flow when no statement backs it: `−side × |qty| × price`.
///
/// `unsigned_abs` rather than `abs`: `i32::MIN.abs()` panics in debug, and
/// malformed input is never allowed to panic.
fn order_cash_flow(order: &Order) -> Decimal {
    let sign = Decimal::from(-order.side.sign());
    sign * Decimal::from(order.qty.unsigned_abs())
        * order.net_price
        * Decimal::from(order.multiplier)
}

/// `2x BF 7325/6975/6625 FEB27 · 1x DIAG 8200/8250 MAR/FEB27`, in the order
/// the user wrote the lines; an XSP order reads `10x XSP 650P DEC26` or
/// `-1x XSP VERT 660/650 DEC26`. Quarantined orders are left out — they are not
/// part of the position.
fn structure_summary(orders: &[Order]) -> String {
    orders
        .iter()
        .filter(|o| !matches!(o.status, OrderStatus::Quarantined(_)))
        .map(one_order_summary)
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The symbol and a space for anything but SPX (`XSP `, `AAPL `): a bare
/// strike always reads as an SPX one.
fn product_prefix(contract: &OptionContract) -> String {
    if contract.underlying == DEFAULT_UNDERLYING {
        String::new()
    } else {
        format!("{} ", contract.underlying)
    }
}

fn one_order_summary(order: &Order) -> String {
    let qty = order.qty.unsigned_abs();
    let sign = if order.side == Side::Sell { "-" } else { "" };
    let strikes = dedup(
        order
            .legs
            .iter()
            .map(|(c, _)| c.strike.normalize().to_string()),
    );
    let expiries = expiry_summary(order);
    let name = abbrev(order.strategy);
    // An order never mixes underlyings.
    let product = order
        .legs
        .first()
        .map_or_else(String::new, |(c, _)| product_prefix(c));
    if order.strategy == Strategy::Single {
        let right = order.legs.first().map_or(' ', |(c, _)| c.right.code());
        format!(
            "{sign}{qty}x {product}{}{right} {expiries}",
            strikes.join("/")
        )
    } else {
        format!(
            "{sign}{qty}x {product}{name} {} {expiries}",
            strikes.join("/")
        )
    }
}

/// `FEB27`, or `MAR/FEB27` when the legs share a year, else `MAR27/FEB28`.
fn expiry_summary(order: &Order) -> String {
    expiry_summary_of(&order.legs.iter().map(|(c, _)| c.expiry).collect::<Vec<_>>())
}

/// `FEB27`, or `MAR/FEB27` when the dates share a year, else `MAR27/FEB28`.
/// Consecutive duplicates collapse; order is the caller's.
#[must_use]
pub fn expiry_summary_of(dates: &[NaiveDate]) -> String {
    let dates = dedup_dates(dates.iter().copied());
    let Some(first) = dates.first() else {
        return String::new();
    };
    let same_year = dates
        .iter()
        .all(|d| d.format("%y").to_string() == first.format("%y").to_string());
    if same_year {
        let months = dates
            .iter()
            .map(|d| d.format("%b").to_string().to_uppercase())
            .collect::<Vec<_>>()
            .join("/");
        format!("{months}{}", first.format("%y"))
    } else {
        dates
            .iter()
            .map(|d| d.format("%b%y").to_string().to_uppercase())
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// `100x AAPL shares · -1x AAPL 200C JAN27`: units first, then
/// [`structure_from_legs`]. Zero quantities are dropped.
#[must_use]
pub fn structure_of(legs: &[(OptionContract, i32)], units: &[(String, i32)]) -> String {
    units
        .iter()
        .filter(|(_, qty)| *qty != 0)
        .map(|(symbol, qty)| format!("{qty}x {symbol} {}", unit_noun(symbol, i64::from(*qty))))
        .chain(Some(structure_from_legs(legs)).filter(|text| !text.is_empty()))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// `-1x 8200C/7200P OCT26 · +2x 6625P FEB27` — a strike/expiry summary
/// with no strategy names, for a source that has no `Structure` column.
///
/// Deterministic rendering, pinned by a test:
/// 1. legs with `qty == 0` are dropped; empty input renders empty.
/// 2. legs are sorted by `(expiry, Reverse(strike), right)`.
/// 3. consecutive legs are grouped by expiry and underlying, so an XSP leg
///    never shares a group with an SPX one (legs sort SPX first within an
///    expiry).
/// 4. within a group, strikes render `{strike}{right}` joined by `/`.
/// 5. a uniform-quantity group (same `|qty|` and sign throughout) renders
///    `{sign}{n}x {strikes} {expiry}`; a ragged group renders each leg's own
///    signed quantity instead. A group on anything but SPX names it before
///    its strikes: `10x XSP 650P DEC26`, `XSP +1x 660P -2x 650P DEC26`,
///    `10x AAPL 200C JAN27` — a bare strike always reads as an SPX one.
/// 6. groups are joined by " · ".
#[must_use]
pub fn structure_from_legs(legs: &[(OptionContract, i32)]) -> String {
    let mut legs: Vec<(OptionContract, i32)> =
        legs.iter().filter(|(_, qty)| *qty != 0).cloned().collect();
    if legs.is_empty() {
        return String::new();
    }
    legs.sort_by(|(a, _), (b, _)| {
        a.expiry
            .cmp(&b.expiry)
            .then(a.underlying.cmp(&b.underlying))
            .then(Reverse(a.strike).cmp(&Reverse(b.strike)))
            .then(a.right.cmp(&b.right))
    });

    let mut groups: Vec<Vec<(OptionContract, i32)>> = Vec::new();
    for leg in legs {
        match groups.last_mut() {
            Some(group)
                if group[0].0.expiry == leg.0.expiry
                    && group[0].0.underlying == leg.0.underlying =>
            {
                group.push(leg);
            }
            _ => groups.push(vec![leg]),
        }
    }

    groups
        .into_iter()
        .map(|group| {
            let tag = expiry_summary_of(&[group[0].0.expiry]);
            let product = product_prefix(&group[0].0);
            let strikes = group
                .iter()
                .map(|(c, _)| format!("{}{}", c.strike.normalize(), c.right.code()))
                .collect::<Vec<_>>()
                .join("/");
            let uniform = group
                .iter()
                .all(|(_, qty)| qty.unsigned_abs() == group[0].1.unsigned_abs())
                && group
                    .iter()
                    .all(|(_, qty)| qty.signum() == group[0].1.signum());
            if uniform {
                let n = group[0].1.unsigned_abs();
                let sign = if group[0].1 < 0 { "-" } else { "" };
                format!("{sign}{n}x {product}{strikes} {tag}")
            } else {
                let parts = group
                    .iter()
                    .map(|(c, qty)| format!("{qty:+}x {}{}", c.strike.normalize(), c.right.code()))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{product}{parts} {tag}")
            }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn dedup(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if out.last() != Some(&item) {
            out.push(item);
        }
    }
    out
}

fn dedup_dates(items: impl Iterator<Item = NaiveDate>) -> Vec<NaiveDate> {
    let mut out: Vec<NaiveDate> = Vec::new();
    for item in items {
        if out.last() != Some(&item) {
            out.push(item);
        }
    }
    out
}

/// Short names for the positions table. Exhaustive on purpose: a new strategy
/// row will not compile until it has one.
const fn abbrev(strategy: Strategy) -> &'static str {
    match strategy {
        Strategy::Single => "",
        Strategy::Vertical => "VERT",
        Strategy::Calendar => "CAL",
        Strategy::Diagonal => "DIAG",
        Strategy::Butterfly => "BF",
        Strategy::RatioButterfly => "~BF",
        Strategy::BackRatio => "BKRT",
        Strategy::Straddle => "STRD",
        Strategy::Strangle => "STRG",
        Strategy::Condor => "COND",
        Strategy::IronCondor => "IC",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::contract::{Right, Settlement};
    use rust_decimal_macros::dec;

    fn c(strike: i64) -> OptionContract {
        OptionContract {
            underlying: "SPX".into(),
            root: "SPX".into(),
            expiry: NaiveDate::from_ymd_opt(2027, 2, 19).unwrap(),
            settlement: Settlement::Am,
            strike: Decimal::from(strike),
            right: Right::Put,
            multiplier: 100,
        }
    }

    /// A contract at an arbitrary strike/expiry/right, for tests that need
    /// more than one distinct contract.
    fn cc(strike: i64, expiry: NaiveDate, right: Right) -> OptionContract {
        OptionContract {
            underlying: "SPX".into(),
            root: "SPX".into(),
            expiry,
            settlement: Settlement::Am,
            strike: Decimal::from(strike),
            right,
            multiplier: 100,
        }
    }

    fn trade_fixture(
        name: &str,
        opened: NaiveDate,
        status: TradeStatus,
        closed: Option<NaiveDate>,
    ) -> Trade {
        Trade {
            id: Trade::slug(name, opened),
            name: name.to_string(),
            opened_on: opened,
            closed_on: closed,
            status,
            source_path: PathBuf::from("sheet!Legs:rows 2-3"),
            orders: vec![],
        }
    }

    #[test]
    fn buys_blend_into_a_weighted_average() {
        let mut book = CostBook::default();
        book.apply(&c(6800).into(), 1, dec!(100));
        book.apply(&c(6800).into(), 3, dec!(120));
        let (slots, realized, closed, _) = book.finish();
        assert_eq!(slots[0].qty, 4);
        assert_eq!(slots[0].avg_cost, Some(dec!(115)));
        assert_eq!(realized, Decimal::ZERO);
        assert_eq!(closed, 0);
    }

    /// A long closed out banks `(exit − entry)`; BSH's Sep put is exactly
    /// this: 4.90 in, 0.57 out, −$433.
    #[test]
    fn closing_a_long_banks_exit_minus_entry() {
        let mut book = CostBook::default();
        book.apply(&c(5050).into(), 1, dec!(4.90));
        book.apply(&c(5050).into(), -1, dec!(0.57));
        let (slots, realized, closed, _) = book.finish();
        assert_eq!(slots[0].qty, 0);
        assert_eq!(slots[0].avg_cost, None);
        assert_eq!(realized, dec!(-433));
        assert_eq!(closed, 1);
    }

    /// A short closed out banks `(entry − exit)` — the sign flip is the bug
    /// this test exists to prevent.
    #[test]
    fn closing_a_short_banks_entry_minus_exit() {
        let mut book = CostBook::default();
        book.apply(&c(6800).into(), -1, dec!(104.15));
        book.apply(&c(6800).into(), 1, dec!(89.62));
        let (_, realized, closed, _) = book.finish();
        assert_eq!(realized, dec!(1453));
        assert_eq!(closed, 1);
    }

    /// Selling through zero closes what was there and opens the rest at the
    /// new price.
    #[test]
    fn a_fill_that_crosses_zero_closes_then_opens() {
        let mut book = CostBook::default();
        book.apply(&c(6800).into(), 2, dec!(10));
        book.apply(&c(6800).into(), -5, dec!(12));
        let (slots, realized, closed, _) = book.finish();
        assert_eq!(slots[0].qty, -3);
        assert_eq!(slots[0].avg_cost, Some(dec!(12)));
        assert_eq!(realized, dec!(400)); // (12 − 10) × 2 × 100
        assert_eq!(closed, 2);
    }

    /// Legs with no statement behind them still count towards the position,
    /// but they carry no cost.
    #[test]
    fn unpriced_legs_have_no_average_cost() {
        let mut book = CostBook::default();
        book.add_unpriced(&c(9000).into(), 1);
        let (slots, realized, _, _) = book.finish();
        assert_eq!(slots[0].qty, 1);
        assert_eq!(slots[0].avg_cost, None);
        assert_eq!(realized, Decimal::ZERO);
    }

    /// The premium committed is the *opening* half of the fills only: buying a
    /// long back out again leaves the basis at what it cost to get in, not at
    /// the residual cash (which for a closed trade is just the P&L).
    #[test]
    fn only_the_opening_half_of_a_fill_is_premium_committed() {
        let mut book = CostBook::default();
        book.apply(&c(5875).into(), 1, dec!(4.50));
        book.apply(&c(5875).into(), -1, dec!(2.90));
        let (_, _, _, opening_cash) = book.finish();
        assert_eq!(opening_cash, dec!(-450));
    }

    /// A credit trade's basis is the credit it took in, positive.
    #[test]
    fn a_credit_trades_basis_is_the_credit_taken_in() {
        let mut book = CostBook::default();
        book.apply(&c(6800).into(), -1, dec!(9.90));
        book.apply(&c(6800).into(), 1, dec!(8.50));
        let (_, _, _, opening_cash) = book.finish();
        assert_eq!(opening_cash, dec!(990));
    }

    /// Crossing zero opens only the part past zero.
    #[test]
    fn crossing_zero_commits_only_the_part_that_opens() {
        let mut book = CostBook::default();
        book.apply(&c(6800).into(), 2, dec!(10)); // −2000 committed
        book.apply(&c(6800).into(), -5, dec!(12)); // closes 2, opens 3 short: +3600
        let (_, _, _, opening_cash) = book.finish();
        assert_eq!(opening_cash, dec!(1600));
    }

    /// An unmatched order that opens against what is held has nothing to
    /// close, so its cash counts in full.
    #[test]
    fn an_unmatched_opening_order_counts_in_full() {
        let mut book = CostBook::default();
        book.add_unpriced_order(&[(c(9000), 1)], dec!(-300));
        let (_, _, _, opening_cash) = book.finish();
        assert_eq!(opening_cash, dec!(-300));
    }

    /// The regression the P&L % denominator exists to prevent: a *closing*
    /// order that never matched must not rewrite the basis down to the
    /// residual cash. Bought at 4.50, sold back at an unmatched 2.91 — the
    /// premium committed is still $450, not the $159 left over.
    #[test]
    fn an_unmatched_closing_order_does_not_shrink_the_basis() {
        let mut book = CostBook::default();
        book.apply(&c(5875).into(), 1, dec!(4.50));
        book.add_unpriced_order(&[(c(5875), -1)], dec!(291));
        let (slots, _, _, opening_cash) = book.finish();
        assert_eq!(opening_cash, dec!(-450));
        assert_eq!(slots[0].qty, 0, "the leg is still netted off");
    }

    /// A single order can do both. Long 1, sell 3 unmatched: one contract
    /// closes and two open, so a third of the credit is premium committed.
    #[test]
    fn an_unmatched_order_that_crosses_zero_commits_only_the_part_that_opens() {
        let mut book = CostBook::default();
        book.apply(&c(6800).into(), 1, dec!(10));
        book.add_unpriced_order(&[(c(6800), -3)], dec!(3600));
        let (slots, _, _, opening_cash) = book.finish();
        assert_eq!(opening_cash, dec!(-1000) + dec!(2400));
        assert_eq!(slots[0].qty, -2);
    }

    /// Realised P&L comes off the running cost total, not off a divided
    /// average: two lots at 10.00 and one at 10.05 average to a
    /// non-terminating decimal, and the banked number must still be exact.
    #[test]
    fn realized_is_exact_when_the_average_does_not_divide() {
        let mut book = CostBook::default();
        book.apply(&c(6800).into(), 2, dec!(10.00));
        book.apply(&c(6800).into(), 1, dec!(10.05));
        book.apply(&c(6800).into(), -3, dec!(12.00));
        let (_, realized, closed, _) = book.finish();
        assert_eq!(realized, dec!(595.00));
        assert_eq!(closed, 3);
    }

    #[test]
    fn marks_come_from_the_table_by_tos_code() {
        let table: MarkTable = [("SPX270219P6800".to_string(), dec!(89.25))]
            .into_iter()
            .collect();
        assert_eq!(table.len(), 1);
        assert_eq!(table.mark(&c(6800)), Some(dec!(89.25)));
        assert_eq!(table.mark(&c(6700)), None);
        assert_eq!(NoMarks.mark(&c(6800)), None);
    }

    #[test]
    fn strategy_abbreviations_are_short_and_total() {
        assert_eq!(abbrev(Strategy::Butterfly), "BF");
        assert_eq!(abbrev(Strategy::Diagonal), "DIAG");
        assert_eq!(abbrev(Strategy::Single), "");
    }

    /// A row's own open replays before its own close whatever their clock
    /// times say, or the
    /// close is netted against nothing and `cost_basis` is halved.
    #[test]
    fn a_same_date_open_and_close_replays_open_first() {
        let d = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let trade = trade_fixture("IB", d, TradeStatus::Closed, Some(d));
        let events = vec![
            LegEvent {
                contract: c(6800).into(),
                qty: 1,
                price: Some(dec!(4.50)),
                date: d,
                phase: Phase::Open,
                at: Some(d.and_hms_opt(15, 0, 0).unwrap()),
                row: 1,
            },
            LegEvent {
                contract: c(6800).into(),
                qty: -1,
                price: Some(dec!(6.00)),
                date: d,
                phase: Phase::Close,
                at: Some(d.and_hms_opt(9, 30, 0).unwrap()),
                row: 1,
            },
        ];
        let (pos, _) = TradePosition::from_events(&trade, &events, Fees::default(), d);
        assert_eq!(pos.cost_basis, dec!(450));
        assert_eq!(pos.realized, dec!(150));
        assert!(pos.legs.is_empty());
    }

    /// Long 100 closed at 10:00, 50 sold short at 12:00 the same day: the
    /// clock decides, so the short is held at its own price.
    #[test]
    fn a_same_day_reopen_after_a_timed_close_keeps_its_own_price() {
        let bought = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let at = |h| d.and_hms_opt(h, 0, 0);
        let event = |qty, price, date, phase, at, row| LegEvent {
            contract: Instrument::units("AAPL").unwrap(),
            qty,
            price: Some(price),
            date,
            phase,
            at,
            row,
        };
        let held = |close_at, reopen_at| {
            let events = [
                event(100, dec!(340), bought, Phase::Open, None, 1),
                event(-100, dec!(345), d, Phase::Close, close_at, 1),
                event(-50, dec!(350), d, Phase::Open, reopen_at, 2),
            ];
            let trade = trade_fixture("CC", bought, TradeStatus::Open, None);
            let (pos, _) = TradePosition::from_events(&trade, &events, Fees::default(), d);
            (pos.units[0].qty, pos.units[0].avg_cost, pos.realized)
        };
        let by_the_clock = (-50, Some(dec!(350)), dec!(500));
        assert_eq!(held(at(10), at(12)), by_the_clock);
        // The short sold before the long was closed, or either one date-only:
        // opens first, as ever.
        let opens_first = (-50, Some(dec!(345)), dec!(750));
        assert_eq!(held(at(14), at(12)), opens_first);
        assert_eq!(held(None, at(12)), opens_first);
        assert_eq!(held(at(10), None), opens_first);
    }

    #[test]
    fn an_unpriced_open_event_contributes_quantity_and_no_basis() {
        let d = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let trade = trade_fixture("IB", d, TradeStatus::Open, None);
        let events = vec![LegEvent {
            contract: c(6800).into(),
            qty: 2,
            price: None,
            date: d,
            phase: Phase::Open,
            at: None,
            row: 1,
        }];
        let (pos, _) = TradePosition::from_events(&trade, &events, Fees::default(), d);
        assert_eq!(pos.cost_basis, Decimal::ZERO);
        assert_eq!(pos.legs.len(), 1);
        assert_eq!(pos.legs[0].qty, 2);
        assert_eq!(pos.legs[0].avg_cost, None);
        assert_eq!(pos.realized, Decimal::ZERO);
        assert_eq!(pos.net_cash_flow, Decimal::ZERO);
    }

    #[test]
    fn a_close_with_no_price_removes_the_leg_and_banks_nothing() {
        let d1 = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 8, 15).unwrap();
        let trade = trade_fixture("IB", d1, TradeStatus::Closed, Some(d2));
        let events = vec![
            LegEvent {
                contract: c(6800).into(),
                qty: 1,
                price: Some(dec!(4.50)),
                date: d1,
                phase: Phase::Open,
                at: None,
                row: 1,
            },
            LegEvent {
                contract: c(6800).into(),
                qty: -1,
                price: None,
                date: d2,
                phase: Phase::Close,
                at: None,
                row: 2,
            },
        ];
        let (pos, _) = TradePosition::from_events(&trade, &events, Fees::default(), d2);
        assert!(pos.legs.is_empty());
        assert_eq!(pos.realized, Decimal::ZERO);
        assert_eq!(pos.cost_basis, dec!(450));
    }

    /// BSH's shape: a leg rolled out banks `exit − entry` on the closed
    /// contract while the new contract stays open and untouched.
    #[test]
    fn a_rolled_leg_banks_exit_minus_entry() {
        let opened = NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        let rolled = NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let valuation = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        let trade = trade_fixture("BSH", opened, TradeStatus::Open, None);
        let events = vec![
            LegEvent {
                contract: c(5050).into(),
                qty: 1,
                price: Some(dec!(4.90)),
                date: opened,
                phase: Phase::Open,
                at: None,
                row: 1,
            },
            LegEvent {
                contract: c(5050).into(),
                qty: -1,
                price: Some(dec!(0.57)),
                date: rolled,
                phase: Phase::Close,
                at: None,
                row: 2,
            },
            LegEvent {
                contract: c(6800).into(),
                qty: 1,
                price: Some(dec!(12.00)),
                date: rolled,
                phase: Phase::Open,
                at: None,
                row: 3,
            },
        ];
        let (pos, _) = TradePosition::from_events(&trade, &events, Fees::default(), valuation);
        assert_eq!(pos.realized, dec!(-433));
        assert_eq!(pos.legs.len(), 1);
        assert_eq!(pos.closed_contracts, 1);
    }

    #[test]
    fn the_same_contract_twice_nets_into_one_leg() {
        let d = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let trade = trade_fixture("IB", d, TradeStatus::Open, None);
        let events = vec![
            LegEvent {
                contract: c(6800).into(),
                qty: 1,
                price: Some(dec!(10)),
                date: d,
                phase: Phase::Open,
                at: None,
                row: 1,
            },
            LegEvent {
                contract: c(6800).into(),
                qty: 3,
                price: Some(dec!(12)),
                date: d,
                phase: Phase::Open,
                at: None,
                row: 2,
            },
        ];
        let (pos, _) = TradePosition::from_events(&trade, &events, Fees::default(), d);
        assert_eq!(pos.legs.len(), 1);
        assert_eq!(pos.legs[0].qty, 4);
        assert_eq!(pos.legs[0].avg_cost, Some(dec!(11.5)));
    }

    #[test]
    fn dit_and_dte_come_off_the_trade_and_the_front_expiry() {
        let opened = NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        let valuation = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        let trade = trade_fixture("IB", opened, TradeStatus::Open, None);
        let events = vec![LegEvent {
            contract: c(6800).into(), // expiry 2027-02-19
            qty: 1,
            price: Some(dec!(5.00)),
            date: opened,
            phase: Phase::Open,
            at: None,
            row: 1,
        }];
        let (pos, _) = TradePosition::from_events(&trade, &events, Fees::default(), valuation);
        assert_eq!(pos.dit, 48);
        assert_eq!(pos.dte, Some(172));
    }

    #[test]
    fn a_closed_trade_with_surviving_legs_warns() {
        let opened = NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        let closed = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let trade = trade_fixture("IB", opened, TradeStatus::Closed, Some(closed));
        let events = vec![LegEvent {
            contract: c(6800).into(),
            qty: 1,
            price: Some(dec!(5.00)),
            date: opened,
            phase: Phase::Open,
            at: None,
            row: 1,
        }];
        let (_, warnings) = TradePosition::from_events(&trade, &events, Fees::default(), closed);
        assert_eq!(
            warnings
                .iter()
                .filter(|w| matches!(w, Warning::ClosedTradeHasOpenLegs { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn structure_from_legs_names_strikes_and_expiries_not_strategies() {
        let e1 = NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
        let strangle = vec![
            (cc(8200, e1, Right::Call), -1),
            (cc(7200, e1, Right::Put), -1),
        ];
        assert_eq!(structure_from_legs(&strangle), "-1x 8200C/7200P OCT26");

        let e2 = NaiveDate::from_ymd_opt(2027, 2, 19).unwrap();
        let mut two_groups = strangle.clone();
        two_groups.push((cc(6625, e2, Right::Put), 2));
        assert_eq!(
            structure_from_legs(&two_groups),
            "-1x 8200C/7200P OCT26 · 2x 6625P FEB27"
        );

        let ragged = vec![
            (cc(8200, e1, Right::Call), -1),
            (cc(7200, e1, Right::Put), -2),
        ];
        assert_eq!(structure_from_legs(&ragged), "-1x 8200C -2x 7200P OCT26");

        assert_eq!(structure_from_legs(&[]), "");
    }

    #[test]
    fn structure_from_legs_names_an_xsp_group_and_never_mixes_it_with_spx() {
        let dec = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let xsp = |strike: i64, right| OptionContract {
            underlying: "XSP".into(),
            root: "XSP".into(),
            settlement: Settlement::Pm,
            ..cc(strike, dec, right)
        };
        assert_eq!(
            structure_from_legs(&[(xsp(650, Right::Put), 10)]),
            "10x XSP 650P DEC26"
        );
        assert_eq!(
            structure_from_legs(&[(xsp(650, Right::Put), -2), (xsp(660, Right::Put), 1)]),
            "XSP +1x 660P -2x 650P DEC26"
        );
        let aapl = OptionContract {
            underlying: "AAPL".into(),
            root: "AAPL".into(),
            settlement: Settlement::Pm,
            ..cc(
                200,
                NaiveDate::from_ymd_opt(2027, 1, 15).unwrap(),
                Right::Call,
            )
        };
        assert_eq!(structure_from_legs(&[(aapl, 10)]), "10x AAPL 200C JAN27");
        assert_eq!(
            structure_from_legs(&[(xsp(650, Right::Put), 10), (cc(6500, dec, Right::Put), -1),]),
            "-1x 6500P DEC26 · 10x XSP 650P DEC26"
        );
    }

    #[test]
    fn expiry_summary_of_folds_a_shared_year() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        assert_eq!(expiry_summary_of(&[d(2027, 2, 19)]), "FEB27");
        assert_eq!(
            expiry_summary_of(&[d(2027, 3, 19), d(2027, 2, 19)]),
            "MAR/FEB27"
        );
        assert_eq!(
            expiry_summary_of(&[d(2027, 3, 19), d(2028, 2, 18)]),
            "MAR27/FEB28"
        );
        assert_eq!(expiry_summary_of(&[]), "");
    }
}
