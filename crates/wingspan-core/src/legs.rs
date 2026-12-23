//! The source-agnostic leg intermediate every trade source funnels through.
//!
//! A Google-Sheet `Legs` tab, a CSV export of one, the TOS folder path (via
//! [`from_book`]), and — reserved, nothing produces it yet — a future manual
//! leg entry all reduce to the same [`LegRow`]. [`assemble`] turns a flat list
//! of them into the [`AssembledTrade`]s the rest of the app already knows how
//! to render, by grouping rows into trade instances and replaying each
//! instance's legs through the same [`CostBook`](crate::position) the folder
//! path uses.
//!
//! **`LegRow::mark` is a cross-check and a test input only. It is never used
//! for pricing** — a user decision, not an oversight: live marks come from
//! the market-data layer, and a stale sheet cell must never silently stand in
//! for one.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::book::Book;
use crate::contract::{group_of, Instrument, OptionContract};
use crate::order::{Fees, OrderStatus};
pub use crate::position::{LegEvent, Phase};
use crate::position::{MarkSource, MarkTable, TradePosition};
use crate::trade::{Trade, TradeStatus};
use crate::warning::Warning;
use crate::AssembledTrade;

/// Where one leg row came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegOrigin {
    Sheet {
        row: u64,
    },
    Csv {
        row: u64,
    },
    Folder,
    /// Reserved for the future manual-entry seam; nothing produces it yet.
    Manual,
}

impl LegOrigin {
    /// The source row number, when this origin carries one.
    #[must_use]
    pub fn row(self) -> Option<u64> {
        match self {
            LegOrigin::Sheet { row } | LegOrigin::Csv { row } => Some(row),
            LegOrigin::Folder | LegOrigin::Manual => None,
        }
    }
}

/// One leg of one trade, source-agnostic. `mark` is a cross-check and a
/// test input only — marks are NEVER used for pricing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegRow {
    pub trade: String,
    pub instance_no: Option<u32>,
    /// The `Key` column's ISO date — the trade instance's open date.
    pub instance: Option<NaiveDate>,
    /// An option contract, or units of the underlying itself.
    pub contract: Instrument,
    /// Signed: `+` bought to open, `-` sold to open.
    pub qty: i32,
    pub opened_on: Option<NaiveDate>,
    pub open_price: Option<Decimal>,
    pub closed_on: Option<NaiveDate>,
    pub close_price: Option<Decimal>,
    /// The sheet's own `Status` cell, kept for cross-checks only.
    pub status: Option<String>,
    /// Positive cost.
    pub fees: Decimal,
    pub mark: Option<Decimal>,
    pub structure: Option<String>,
    pub label: Option<String>,
    pub origin: LegOrigin,
    pub sheet_pnl: Option<Decimal>,
    /// The open's own clock time (the `Key`'s field 2), on the `[trades]`
    /// timezone's clock, when the source carries one.
    pub instant: Option<NaiveDateTime>,
    /// The close's own clock time (the `Key`'s field 4, written by a commit
    /// that closes the row), on the same clock as [`LegRow::instant`]. `None`
    /// keeps the close date-only: as of a cut-off, it applies from the day
    /// after `closed_on` (see [`assemble_as_of`]).
    pub closed_instant: Option<NaiveDateTime>,
}

/// A cut-off to assemble the book **as of**: time travel's "now".
///
/// Two readings of one instant, because the Legs table carries two kinds of
/// time: `date` is the valuation date — the **New York** calendar date, the
/// one `Opened`/`Closed` cells and expiries are compared with — and `local`
/// is the same instant on the `[trades] timezone` clock (Central by default),
/// the clock the `Key`'s instants are written in. Comparing a `Key` instant
/// with `local` and a date cell with `date` keeps each comparison on its own
/// clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AsOf {
    pub date: NaiveDate,
    pub local: NaiveDateTime,
}

/// What the rows came from, for the book's provenance line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegSourceInfo {
    /// Masked, human-readable; NEVER a full spreadsheet id.
    pub label: String,
    /// When the rows were read; the fallback open date for a row with none.
    pub as_of: NaiveDate,
    pub timezone: chrono_tz::Tz,
}

/// Groups rows into one trade instance: `#` beats `Key`'s date beats the
/// trade name alone. No gap heuristics — a trade that rolls weeks later is
/// still one trade.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum InstanceKey {
    No(u32),
    Date(NaiveDate),
    Name,
}

fn instance_key(row: &LegRow) -> InstanceKey {
    if let Some(n) = row.instance_no {
        InstanceKey::No(n)
    } else if let Some(d) = row.instance {
        InstanceKey::Date(d)
    } else {
        InstanceKey::Name
    }
}

/// One trade instance's worth of rows on one underlying group: the group's
/// key, the indices of its rows in the input slice (file order), and the
/// [`Trade`] they make.
struct Group {
    /// The source's name, or `<name> (AAPL)` for a split-off group.
    name: String,
    /// `Some((source name, underlying group))` when split off (see
    /// [`group_rows`]).
    split: Option<(String, String)>,
    key: InstanceKey,
    rows: Vec<usize>,
    trade: Trade,
}

/// A grouping warning, tagged with the group(s) it is about, so an as-of
/// assembly can drop the warnings of a group that does not exist yet.
struct GroupWarning {
    group: usize,
    /// A second group the warning names (`DuplicateTradeId`'s original):
    /// the warning holds only while **both** exist, or it would point at a
    /// trade the as-of book does not hold.
    other: Option<usize>,
    warning: Warning,
}

/// Group rows into trade instances and mint each trade's id — the one
/// implementation [`assemble`] and [`trade_ids`] share, so the id a commit
/// names a trade by can never drift from the one the book gives it.
///
/// **A trade never spans underlying groups.** Rows of one instance are keyed
/// additionally by [`group_of`] their underlying: one position has one net
/// cash flow and one fee total, so a shared trade would double-count or omit
/// legs in every per-symbol view. The group of the instance's *first row*
/// keeps the name (and so the id); each other group becomes a trade named
/// `<name> (AAPL)` with one [`Warning::TradeSplitByUnderlying`]. SPX and XSP
/// are one group and never split.
///
/// Grouping is linear: a `HashMap<(trade, instance key, group), index>` indexes into
/// a first-seen-order `Vec` so a 10k-row sheet never scans previously-seen
/// groups per row.
fn group_rows(
    rows: &[LegRow],
    info: &LegSourceInfo,
    warnings: &mut Vec<GroupWarning>,
) -> Vec<Group> {
    let mut index: HashMap<(String, InstanceKey, String), usize> = HashMap::new();
    let mut instances: HashSet<(String, InstanceKey)> = HashSet::new();
    let mut groups: Vec<Group> = Vec::new();

    for (at, row) in rows.iter().enumerate() {
        let key = (
            row.trade.clone(),
            instance_key(row),
            group_of(row.contract.underlying()).to_string(),
        );
        if let Some(&i) = index.get(&key) {
            groups[i].rows.push(at);
        } else {
            let i = groups.len();
            index.insert(key.clone(), i);
            let (name, instance, underlying) = key;
            // The instance's first row decides which group keeps the name.
            let first = instances.insert((name.clone(), instance.clone()));
            let (name, split) = if first {
                (name, None)
            } else {
                (format!("{name} ({underlying})"), Some((name, underlying)))
            };
            groups.push(Group {
                name,
                split,
                key: instance,
                rows: vec![at],
                // Filled in below, once every row is in.
                trade: Trade {
                    id: String::new(),
                    name: String::new(),
                    opened_on: info.as_of,
                    closed_on: None,
                    status: TradeStatus::Open,
                    source_path: PathBuf::new(),
                    orders: Vec::new(),
                },
            });
        }
    }

    for (i, group) in groups.iter().enumerate() {
        if group.key == InstanceKey::Name && group.rows.len() >= 2 {
            warnings.push(GroupWarning {
                group: i,
                other: None,
                warning: Warning::SheetTradeInstanceUnverified {
                    trade: group.name.clone(),
                    rows: group.rows.len(),
                },
            });
        }
    }

    for group in &mut groups {
        let members: Vec<&LegRow> = group.rows.iter().map(|&i| &rows[i]).collect();
        let opened_on = members[0]
            .instance
            .or_else(|| members.iter().filter_map(|r| r.opened_on).min())
            .unwrap_or(info.as_of);
        let closed_on = members
            .iter()
            .all(|r| r.closed_on.is_some())
            .then(|| members.iter().filter_map(|r| r.closed_on).max())
            .flatten();
        let status = if closed_on.is_some() {
            TradeStatus::Closed
        } else {
            TradeStatus::Open
        };
        let row_nums: Vec<u64> = members
            .iter()
            .map(|r| r.origin.row().unwrap_or(0))
            .collect();
        let first = row_nums.iter().min().copied().unwrap_or(0);
        let last = row_nums.iter().max().copied().unwrap_or(0);
        group.trade = Trade {
            id: Trade::slug(&group.name, opened_on),
            name: group.name.clone(),
            opened_on,
            closed_on,
            status,
            source_path: PathBuf::from(format!("{}!Legs:rows {first}-{last}", info.label)),
            orders: Vec::new(),
        };
    }

    // Make every id unique before anything is keyed on one.
    let mut trades: Vec<Trade> = groups.iter().map(|g| g.trade.clone()).collect();
    let mut duplicates = Vec::new();
    crate::book::disambiguate_trade_ids(&mut trades, &mut duplicates);
    for (group, trade) in groups.iter_mut().zip(trades) {
        group.trade = trade;
    }
    // Each duplicate warning names the renumbered trade by its new id, and
    // the trade that kept the original id.
    let position_of = |id: &str| groups.iter().position(|g| g.trade.id == id);
    for warning in duplicates {
        let group = warning.trade_id().and_then(position_of).unwrap_or_default();
        let other = match &warning {
            Warning::DuplicateTradeId { original, .. } => position_of(original),
            _ => None,
        };
        warnings.push(GroupWarning {
            group,
            other,
            warning,
        });
    }
    for (i, group) in groups.iter().enumerate() {
        if let Some((trade, underlying)) = &group.split {
            warnings.push(GroupWarning {
                group: i,
                other: None,
                warning: Warning::TradeSplitByUnderlying {
                    trade_id: group.trade.id.clone(),
                    trade: trade.clone(),
                    underlying: underlying.clone(),
                },
            });
        }
    }
    groups
}

/// The trade id [`assemble`] gives each row's trade — one entry per input
/// row, in input order. The commit writer names trades by these ids, so it
/// has to ask the same grouping the book is built with.
#[must_use]
pub fn trade_ids(rows: &[LegRow], as_of: NaiveDate) -> Vec<String> {
    trade_names(rows, as_of)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// [`trade_ids`] with each trade's name beside it: `(id, name)` per row. The
/// name is the book's (`Hedge (AAPL)` for a split-off group), not the cell's.
pub(crate) fn trade_names(rows: &[LegRow], as_of: NaiveDate) -> Vec<(String, String)> {
    let info = LegSourceInfo {
        label: String::new(),
        as_of,
        timezone: chrono_tz::UTC,
    };
    let mut ignored: Vec<GroupWarning> = Vec::new();
    let mut out = vec![(String::new(), String::new()); rows.len()];
    for group in group_rows(rows, &info, &mut ignored) {
        for &i in &group.rows {
            out[i] = (group.trade.id.clone(), group.trade.name.clone());
        }
    }
    out
}

/// Turn flat leg rows into assembled trades — live: every row as the source
/// has it. [`assemble_as_of`] with no cut-off.
#[must_use]
pub fn assemble(
    rows: Vec<LegRow>,
    info: &LegSourceInfo,
    valuation_date: NaiveDate,
) -> (Vec<AssembledTrade>, Vec<Warning>) {
    assemble_as_of(rows, info, valuation_date, None)
}

/// Whether a row's **open** had happened by the cut-off: opened before its
/// date, or on it at or before its clock time. A same-day open with no clock
/// time (or one whose `Key` instant is not on the `Opened` date, which says
/// nothing about that day) counts from the start of the day — the book shows
/// a leg on every day it was held for any part of.
fn open_visible(row: &LegRow, opened: NaiveDate, cut: &AsOf) -> bool {
    opened < cut.date
        || (opened == cut.date
            && row
                .instant
                .is_none_or(|at| at.date() != opened || at <= cut.local))
}

/// Whether a row's **close** had happened by the cut-off: closed before its
/// date, or on it with a recorded close instant (on that date) at or before
/// its clock time. A date-only close on the cut-off date has **not** happened
/// yet — it applies from the next day — so a leg closed on day D is still
/// shown open all of D, the same "every day it was held" rule as
/// [`open_visible`] from the other side.
fn close_applied(row: &LegRow, cut: &AsOf) -> bool {
    row.closed_on.is_some_and(|closed| {
        closed < cut.date
            || (closed == cut.date
                && row
                    .closed_instant
                    .is_some_and(|at| at.date() == closed && at <= cut.local))
    })
}

/// Turn flat leg rows into assembled trades **as of** a cut-off (`None` =
/// live, every row as the source has it).
///
/// Rows are grouped and every trade's id minted over **all** rows first, so a
/// trade's id — and a `-2` disambiguation suffix — is the same whatever the
/// cut-off: the SPA keys its selection on ids, and moving through time must
/// not reshuffle them. Then, per trade, the cut-off is applied row by row:
///
/// * a row whose open had not happened ([`open_visible`]) is dropped
///   entirely: no leg, no cash, no fees;
/// * a visible row whose close had not happened ([`close_applied`]) is
///   replayed as still open — as if it had no `Closed`/`Close Price`. Its
///   `Fees` cell is kept whole: a closing fee already in the cell is counted
///   early, a documented approximation (the cell does not say which part of
///   it was the close);
/// * a trade with no visible row does not exist yet: no trade and none of
///   its warnings;
/// * the trade's status and close date come from the rows as they stood:
///   closed only when every visible row's close had happened.
///
/// And always, live too: a trade whose every remaining leg has expired
/// before the valuation date (it holds no live leg, no units of the
/// underlying and at least one expired leg) is **closed** — on the latest of those expiries and any close it
/// recorded, with days-in-trade measured to that date. Nothing is written
/// anywhere: its expired legs settle exactly as before
/// ([`TradePosition::pnl`]); it simply stops being an open position the day
/// after its last contract settled. A trade that still holds a live leg stays
/// open with its expired legs banked.
#[must_use]
pub fn assemble_as_of(
    rows: Vec<LegRow>,
    info: &LegSourceInfo,
    valuation_date: NaiveDate,
    as_of: Option<&AsOf>,
) -> (Vec<AssembledTrade>, Vec<Warning>) {
    let mut group_warnings = Vec::new();
    let groups = group_rows(&rows, info, &mut group_warnings);
    let mut rows: Vec<Option<LegRow>> = rows.into_iter().map(Some).collect();

    // Apply the cut-off: what each group held as of it. Live, every row is
    // kept exactly as the source has it.
    let mut kept: Vec<(Trade, Vec<LegRow>)> = Vec::with_capacity(groups.len());
    let mut visible = vec![false; groups.len()];
    for (g, group) in groups.into_iter().enumerate() {
        let trade = group.trade;
        let mut members: Vec<LegRow> = Vec::with_capacity(group.rows.len());
        for &i in &group.rows {
            let Some(mut row) = rows[i].take() else {
                continue;
            };
            if let Some(cut) = as_of {
                let opened = row.opened_on.unwrap_or(trade.opened_on);
                if !open_visible(&row, opened, cut) {
                    continue;
                }
                if !close_applied(&row, cut) {
                    row.closed_on = None;
                    row.close_price = None;
                    row.closed_instant = None;
                }
            }
            members.push(row);
        }
        if members.is_empty() {
            // Not opened yet as of the cut-off (a live group always has a row).
            continue;
        }
        visible[g] = true;
        kept.push((trade, members));
    }

    let mut warnings: Vec<Warning> = group_warnings
        .into_iter()
        .filter(|w| {
            let shown = |g: usize| visible.get(g).copied().unwrap_or(true);
            shown(w.group) && w.other.is_none_or(shown)
        })
        .map(|w| w.warning)
        .collect();

    let mut assembled: Vec<AssembledTrade> = Vec::with_capacity(kept.len());
    for (mut trade, group_rows) in kept {
        // Status from the rows as they stood — live this is exactly the
        // grouping's own answer.
        let closed_on = group_rows
            .iter()
            .all(|r| r.closed_on.is_some())
            .then(|| group_rows.iter().filter_map(|r| r.closed_on).max())
            .flatten();
        trade.closed_on = closed_on;
        trade.status = if closed_on.is_some() {
            TradeStatus::Closed
        } else {
            TradeStatus::Open
        };

        let mut events: Vec<LegEvent> = Vec::with_capacity(group_rows.len() * 2);
        let mut commission = Decimal::ZERO;
        for row in &group_rows {
            let row_no = row.origin.row().unwrap_or(0);
            events.push(LegEvent {
                contract: row.contract.clone(),
                qty: row.qty,
                price: row.open_price,
                date: row.opened_on.unwrap_or(trade.opened_on),
                phase: Phase::Open,
                at: row.instant,
                row: row_no,
            });
            if let Some(close_date) = row.closed_on {
                events.push(LegEvent {
                    contract: row.contract.clone(),
                    qty: row.qty.checked_neg().unwrap_or(0),
                    price: row.close_price,
                    date: close_date,
                    phase: Phase::Close,
                    // The close's own clock time when one was recorded; else
                    // the open's, as it always was.
                    at: row.closed_instant.or(row.instant),
                    row: row_no,
                });
            }
            commission += row.fees;
        }
        let fees = Fees {
            commission,
            misc: Decimal::ZERO,
        };
        let (mut position, position_warnings) =
            TradePosition::from_events(&trade, &events, fees, valuation_date);

        if let Some(structure) = group_rows.iter().find_map(|r| {
            r.structure
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        }) {
            position.structure = structure.to_string();
        }

        close_if_fully_expired(&mut trade, &mut position, &group_rows);

        warnings.extend(position_warnings.iter().cloned());
        assembled.push(AssembledTrade {
            trade,
            position,
            warnings: position_warnings,
        });
    }

    // Open trades first by open date, then closed — matching `Book`'s
    // documented order. Stable, so equal keys keep their group order.
    assembled.sort_by(|a, b| {
        let ak = (
            a.trade.status == TradeStatus::Closed,
            a.trade.opened_on,
            &a.trade.id,
        );
        let bk = (
            b.trade.status == TradeStatus::Closed,
            b.trade.opened_on,
            &b.trade.id,
        );
        ak.cmp(&bk)
    });

    (assembled, warnings)
}

/// The fully-expired-trade rule (see [`assemble_as_of`]): an open trade that
/// holds no live leg, no units and at least one expired leg is closed on the
/// latest of those expiries and its applied row closes, with DIT measured to
/// it. A covered call whose call expired still holds its shares, so it stays
/// open.
///
/// The position's legs, expired legs, cash and fees are untouched, so its
/// P&L (settlements included) is exactly what it was as an open trade; and
/// with nothing left, `ClosedTradeHasOpenLegs` cannot fire for it.
fn close_if_fully_expired(trade: &mut Trade, position: &mut TradePosition, rows: &[LegRow]) {
    if trade.status != TradeStatus::Open
        || !position.legs.is_empty()
        || !position.units.is_empty()
        || position.expired_legs.is_empty()
    {
        return;
    }
    let Some(closed_on) = position
        .expired_legs
        .iter()
        .map(|l| l.contract.expiry)
        .chain(rows.iter().filter_map(|r| r.closed_on))
        .max()
    else {
        return;
    };
    trade.status = TradeStatus::Closed;
    trade.closed_on = Some(closed_on);
    position.closed_on = Some(closed_on);
    position.dit = (closed_on - trade.opened_on).num_days();
}

/// Marks off the `Mark` column — cross-checks and tests only, never pricing.
#[must_use]
pub fn mark_table(rows: &[LegRow]) -> MarkTable {
    let mut map: BTreeMap<String, Decimal> = BTreeMap::new();
    for row in rows {
        if let Some(mark) = row.mark {
            map.insert(row.contract.code(), mark);
        }
    }
    MarkTable(map)
}

/// One still-open or already-closed lot in the FIFO queue [`from_book`]
/// replays fills through.
struct OpenLot {
    /// Signed, remaining.
    qty: i32,
    opened_on: NaiveDate,
    open_price: Option<Decimal>,
    instant: Option<NaiveDateTime>,
}

/// Sort key for one fill: instant, then order index, then fill index within
/// the order — the tiebreak for two fills at the same instant.
type FillOrder = (chrono::DateTime<chrono_tz::Tz>, usize, usize);

/// One tape entry: a priced fill or an unmatched order's leg.
struct TapeEntry {
    at: Option<NaiveDateTime>,
    date: NaiveDate,
    contract: OptionContract,
    qty: i32,
    price: Option<Decimal>,
}

/// `min(|a|, |b|)`, via `i64` so an `i32::MIN` input can never panic.
fn abs_min(a: i32, b: i32) -> i32 {
    let m = i64::from(a).unsigned_abs().min(i64::from(b).unsigned_abs());
    i32::try_from(m).unwrap_or(i32::MAX)
}

/// The execution-tape replay `wingspan-cli export-legs` (step 4) uses.
///
/// Fees are a deliberate exception to "one row, one fact": the trade's whole
/// fee total lands on the first emitted row (sorted `(opened_on, contract,
/// qty)`) and every other row of the trade carries zero, because that is the
/// only split that round-trips the total exactly back through [`assemble`] —
/// `realized`/`cost_basis` never read a leg's `fees` field, so no per-leg
/// number is lost by not splitting it.
#[must_use]
pub fn from_book(book: &Book) -> Vec<LegRow> {
    let marks = book.statement_marks();
    let mut out = Vec::new();

    for (i, t) in book.trades.iter().enumerate() {
        let instance_no = u32::try_from(i).unwrap_or(u32::MAX).saturating_add(1);

        // Priced fills, oldest first: the clock decides what closed what.
        let mut priced: Vec<(FillOrder, TapeEntry)> = Vec::new();
        for (oi, order) in t.trade.orders.iter().enumerate() {
            if order.status != OrderStatus::Matched {
                continue;
            }
            let Some(execution) = &order.execution else {
                continue;
            };
            for (fi, fill) in execution.fills.iter().enumerate() {
                priced.push((
                    (execution.at, oi, fi),
                    TapeEntry {
                        at: Some(execution.at.naive_local()),
                        date: execution.at.date_naive(),
                        contract: fill.contract.clone(),
                        qty: fill.qty,
                        price: Some(fill.price),
                    },
                ));
            }
        }
        priced.sort_by_key(|(order, _)| *order);
        let mut tape: Vec<TapeEntry> = priced.into_iter().map(|(_, entry)| entry).collect();

        // Unmatched orders' legs, dated the trade's own open date, appended
        // after every priced fill.
        for order in &t.trade.orders {
            if order.status != OrderStatus::Unmatched {
                continue;
            }
            for (contract, qty) in &order.legs {
                tape.push(TapeEntry {
                    at: None,
                    date: t.trade.opened_on,
                    contract: contract.clone(),
                    qty: *qty,
                    price: None,
                });
            }
        }
        // Quarantined orders are skipped entirely: `TradePosition::build`
        // excludes them from the cost book, so including them here would
        // break the round-trip.

        let mut open_lots: BTreeMap<OptionContract, VecDeque<OpenLot>> = BTreeMap::new();
        let mut rows: Vec<LegRow> = Vec::new();

        for entry in tape {
            if entry.qty == 0 {
                continue;
            }
            let mut remaining = entry.qty;
            let queue = open_lots.entry(entry.contract.clone()).or_default();
            while remaining != 0 {
                let opposite = queue.front().is_some_and(|lot| {
                    lot.qty.signum() != 0 && lot.qty.signum() != remaining.signum()
                });
                if !opposite {
                    break;
                }
                let mut lot = queue.pop_front().expect("front checked above");
                let closing = abs_min(remaining, lot.qty);
                let closed_signed = closing * lot.qty.signum();
                rows.push(LegRow {
                    trade: t.trade.name.clone(),
                    instance_no: Some(instance_no),
                    instance: Some(t.trade.opened_on),
                    contract: entry.contract.clone().into(),
                    qty: closed_signed,
                    opened_on: Some(lot.opened_on),
                    open_price: lot.open_price,
                    closed_on: Some(entry.date),
                    close_price: entry.price,
                    status: Some("Closed".to_string()),
                    fees: Decimal::ZERO,
                    mark: None,
                    structure: Some(t.position.structure.clone()),
                    label: None,
                    origin: LegOrigin::Folder,
                    sheet_pnl: None,
                    instant: lot.instant,
                    closed_instant: None,
                });
                remaining = remaining
                    .checked_sub(closing * remaining.signum())
                    .unwrap_or(0);
                let lot_left = lot.qty.checked_sub(closed_signed).unwrap_or(0);
                if lot_left != 0 {
                    lot.qty = lot_left;
                    queue.push_front(lot);
                }
            }
            if remaining != 0 {
                queue.push_back(OpenLot {
                    qty: remaining,
                    opened_on: entry.date,
                    open_price: entry.price,
                    instant: entry.at,
                });
            }
        }

        for (contract, mut queue) in open_lots {
            for lot in queue.drain(..) {
                rows.push(LegRow {
                    trade: t.trade.name.clone(),
                    instance_no: Some(instance_no),
                    instance: Some(t.trade.opened_on),
                    contract: contract.clone().into(),
                    qty: lot.qty,
                    opened_on: Some(lot.opened_on),
                    open_price: lot.open_price,
                    closed_on: None,
                    close_price: None,
                    status: Some("Open".to_string()),
                    fees: Decimal::ZERO,
                    mark: marks.mark(&contract),
                    structure: Some(t.position.structure.clone()),
                    label: None,
                    origin: LegOrigin::Folder,
                    sheet_pnl: None,
                    instant: lot.instant,
                    closed_instant: None,
                });
            }
        }

        rows.sort_by(|a, b| {
            (a.opened_on, &a.contract, a.qty).cmp(&(b.opened_on, &b.contract, b.qty))
        });
        if let Some(first) = rows.first_mut() {
            first.fees = t.position.fees_total();
        }
        out.extend(rows);
    }

    out
}
