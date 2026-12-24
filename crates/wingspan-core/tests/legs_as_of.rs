//! `legs::assemble_as_of` — the book as it stood at a time-travel cut-off,
//! and the fully-expired-trade rule (which applies live too).
//!
//! The user's own two examples come first: a trade placed on February 6 is
//! not in the book viewed on February 5, and a position whose contract
//! expired on January 3 is no longer an open position viewed on January 4.

use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use wingspan_core::book::{self, LoadOptions};
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::legs::{self, AsOf, LegOrigin, LegRow, LegSourceInfo};
use wingspan_core::statement::DEFAULT_TIMEZONE;
use wingspan_core::{AssembledTrade, MarkTable, TradeStatus, Warning};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn dt(y: i32, m: u32, day: u32, h: u32, min: u32) -> NaiveDateTime {
    d(y, m, day).and_hms_opt(h, min, 0).unwrap()
}

fn info(as_of: NaiveDate) -> LegSourceInfo {
    LegSourceInfo {
        label: "as-of.csv".to_string(),
        as_of,
        timezone: DEFAULT_TIMEZONE,
    }
}

fn spx(strike: i64, right: Right, expiry: NaiveDate) -> OptionContract {
    OptionContract {
        underlying: "SPX".into(),
        root: "SPXW".into(),
        expiry,
        settlement: Settlement::Pm,
        strike: Decimal::from(strike),
        right,
        multiplier: 100,
    }
}

/// A bare row: trade name, sheet row number, contract, signed qty, opened
/// at `open_price` on `opened`, fees 1.26. Everything else absent.
fn row(trade: &str, n: u64, contract: OptionContract, qty: i32, opened: NaiveDate) -> LegRow {
    LegRow {
        trade: trade.to_string(),
        instance_no: None,
        instance: Some(opened),
        contract: contract.into(),
        qty,
        opened_on: Some(opened),
        open_price: Some(dec!(10)),
        closed_on: None,
        close_price: None,
        status: None,
        fees: dec!(1.26),
        mark: None,
        structure: None,
        label: None,
        origin: LegOrigin::Csv { row: n },
        sheet_pnl: None,
        instant: None,
        closed_instant: None,
    }
}

fn at(mut r: LegRow, instant: NaiveDateTime) -> LegRow {
    r.instant = Some(instant);
    r
}

fn closed(mut r: LegRow, on: NaiveDate, price: Decimal) -> LegRow {
    r.closed_on = Some(on);
    r.close_price = Some(price);
    r
}

fn closed_at(mut r: LegRow, instant: NaiveDateTime, price: Decimal) -> LegRow {
    r.closed_on = Some(instant.date());
    r.close_price = Some(price);
    r.closed_instant = Some(instant);
    r
}

/// A cut-off whose New York date is `date` and whose `[trades]`-clock
/// reading is `local` (the tests keep both on one clock for simplicity; the
/// app converts).
fn cut(local: NaiveDateTime) -> AsOf {
    AsOf {
        date: local.date(),
        local,
    }
}

/// Assemble as of `local`, valued on its date.
fn as_of(rows: &[LegRow], local: NaiveDateTime) -> (Vec<AssembledTrade>, Vec<Warning>) {
    let c = cut(local);
    legs::assemble_as_of(rows.to_vec(), &info(c.date), c.date, Some(&c))
}

fn live(rows: &[LegRow], valuation: NaiveDate) -> (Vec<AssembledTrade>, Vec<Warning>) {
    legs::assemble(rows.to_vec(), &info(valuation), valuation)
}

fn ids(trades: &[AssembledTrade]) -> Vec<&str> {
    trades.iter().map(|t| t.trade.id.as_str()).collect()
}

fn open_ids(trades: &[AssembledTrade]) -> Vec<&str> {
    trades
        .iter()
        .filter(|t| t.is_open())
        .map(|t| t.trade.id.as_str())
        .collect()
}

fn closed_ids(trades: &[AssembledTrade]) -> Vec<&str> {
    trades
        .iter()
        .filter(|t| !t.is_open())
        .map(|t| t.trade.id.as_str())
        .collect()
}

fn find<'a>(trades: &'a [AssembledTrade], id: &str) -> &'a AssembledTrade {
    trades
        .iter()
        .find(|t| t.trade.id == id)
        .unwrap_or_else(|| panic!("no trade {id} in {:?}", ids(trades)))
}

// ------------------------------------------------- the user's examples

/// "If the trade was placed on February 6th and we go back in time to
/// February 5th, that trade should no longer be in our open positions."
#[test]
fn a_trade_placed_feb_6_is_not_in_the_book_viewed_feb_5() {
    let mar = d(2027, 3, 19);
    let rows = vec![
        at(
            row("Feb Fly", 2, spx(6000, Right::Put, mar), -2, d(2027, 2, 6)),
            dt(2027, 2, 6, 10, 30),
        ),
        at(
            row("Feb Fly", 3, spx(5900, Right::Put, mar), 1, d(2027, 2, 6)),
            dt(2027, 2, 6, 10, 30),
        ),
    ];
    let (before, warnings) = as_of(&rows, dt(2027, 2, 5, 15, 0));
    assert!(before.is_empty(), "{:?}", ids(&before));
    assert!(warnings.is_empty(), "{warnings:?}");

    // The morning of the 6th, before it was placed: still not there.
    let (morning, _) = as_of(&rows, dt(2027, 2, 6, 10, 0));
    assert!(morning.is_empty());

    // Once placed it is open, with both legs and their fees.
    let (after, _) = as_of(&rows, dt(2027, 2, 6, 10, 30));
    assert_eq!(open_ids(&after), ["feb-fly-2027-02-06"]);
    assert_eq!(after[0].position.legs.len(), 2);
    assert_eq!(after[0].position.fees_total(), dec!(2.52));
    assert_eq!(after[0].position.dit, 0);
}

/// "Say a contract expired on January 3rd and we are now January 4th: that
/// open position should no longer be there under Open positions."
#[test]
fn a_position_expired_jan_3_is_not_open_on_jan_4() {
    let jan3 = d(2025, 1, 3);
    let rows = vec![
        row(
            "Jan Spread",
            2,
            spx(5800, Right::Put, jan3),
            -1,
            d(2024, 12, 20),
        ),
        row(
            "Jan Spread",
            3,
            spx(5750, Right::Put, jan3),
            1,
            d(2024, 12, 20),
        ),
    ];

    // The expiry day itself: open, and it is the last day it is.
    let (on_the_day, _) = as_of(&rows, dt(2025, 1, 3, 12, 0));
    assert_eq!(open_ids(&on_the_day), ["jan-spread-2024-12-20"]);
    assert_eq!(on_the_day[0].position.dte, Some(0));

    // The day after: not open. It is closed on its expiry, its legs
    // expired (so they still settle), DIT measured to the expiry.
    let (next_day, warnings) = as_of(&rows, dt(2025, 1, 4, 12, 0));
    assert!(open_ids(&next_day).is_empty(), "{:?}", open_ids(&next_day));
    let t = find(&next_day, "jan-spread-2024-12-20");
    assert_eq!(t.trade.status, TradeStatus::Closed);
    assert_eq!(t.trade.closed_on, Some(jan3));
    assert_eq!(t.position.closed_on, Some(jan3));
    assert_eq!(t.position.dit, (jan3 - d(2024, 12, 20)).num_days());
    assert!(t.position.legs.is_empty());
    assert_eq!(t.position.expired_legs.len(), 2);
    assert!(
        !warnings
            .iter()
            .any(|w| w.code() == "closed_trade_has_open_legs"),
        "{warnings:?}"
    );

    // The same rule live: a live book valued on the 4th agrees.
    let (live_book, _) = live(&rows, d(2025, 1, 4));
    assert!(open_ids(&live_book).is_empty());
    assert_eq!(closed_ids(&live_book), ["jan-spread-2024-12-20"]);
}

// ------------------------------------------------ the fully-expired rule

#[test]
fn a_fully_expired_trade_settles_exactly_as_it_did_while_open() {
    let jan3 = d(2025, 1, 3);
    let rows = vec![
        row("S", 2, spx(5800, Right::Put, jan3), -1, d(2024, 12, 20)),
        row("S", 3, spx(5750, Right::Put, jan3), 1, d(2024, 12, 20)),
    ];
    let (trades, _) = live(&rows, d(2025, 1, 6));
    let t = &trades[0];
    assert!(!t.is_open());
    let settlements: MarkTable = [
        ("SPXW250103P5800".to_string(), dec!(12)),
        ("SPXW250103P5750".to_string(), dec!(0)),
    ]
    .into_iter()
    .collect();
    let pnl = t.position.pnl(&settlements);
    // short 1 at 10 settled at 12: -200; long 1 at 10 settled at 0: -1000.
    assert_eq!(pnl.realized, dec!(-1200));
    assert_eq!(pnl.total, dec!(-1200) - dec!(2.52));
    assert!(pnl.warnings.is_empty(), "{:?}", pnl.warnings);
    // Unknown settlement still says so, closed or not.
    let blind = t.position.pnl(&wingspan_core::NoMarks);
    assert_eq!(blind.warnings.len(), 2);
}

#[test]
fn a_calendar_with_one_expired_leg_stays_open_with_it_banked() {
    let front = d(2026, 8, 21);
    let back = d(2026, 9, 18);
    let rows = vec![
        row("Cal", 2, spx(6400, Right::Put, front), -1, d(2026, 8, 3)),
        row("Cal", 3, spx(6400, Right::Put, back), 1, d(2026, 8, 3)),
    ];
    let (trades, _) = live(&rows, d(2026, 8, 31));
    let t = &trades[0];
    assert!(t.is_open());
    assert_eq!(t.trade.closed_on, None);
    assert_eq!(t.position.legs.len(), 1);
    assert_eq!(t.position.expired_legs.len(), 1);
    assert_eq!(t.position.dit, 28);
}

#[test]
fn a_fully_expired_trade_closes_on_the_later_of_its_expiries_and_its_closes() {
    let jan3 = d(2025, 1, 3);
    let feb = d(2025, 2, 21);
    // One leg expired Jan 3 untouched; the other closed Jan 10.
    let rows = vec![
        row("Mixed", 2, spx(5800, Right::Put, jan3), -1, d(2024, 12, 20)),
        closed(
            row("Mixed", 3, spx(5750, Right::Put, feb), 1, d(2024, 12, 20)),
            d(2025, 1, 10),
            dec!(4),
        ),
    ];
    let (trades, _) = live(&rows, d(2025, 1, 15));
    let t = &trades[0];
    assert_eq!(t.trade.status, TradeStatus::Closed);
    assert_eq!(t.trade.closed_on, Some(d(2025, 1, 10)));
    assert_eq!(t.position.dit, 21);

    // Between the expiry and the close: still open (the Feb leg is held).
    let (mid, _) = as_of(&rows, dt(2025, 1, 6, 12, 0));
    assert!(mid[0].is_open());
    assert_eq!(mid[0].position.expired_legs.len(), 1);
}

/// The rule is about *open* trades: a trade its rows already closed keeps
/// its own close date after its contracts expire, and raises nothing.
#[test]
fn a_trade_closed_by_its_rows_keeps_its_own_close_date() {
    let sep = d(2026, 9, 18);
    let rows = vec![
        closed(
            row("Done", 2, spx(6000, Right::Put, sep), -1, d(2026, 8, 3)),
            d(2026, 8, 10),
            dec!(11),
        ),
        closed(
            row("Done", 3, spx(5900, Right::Put, sep), 1, d(2026, 8, 3)),
            d(2026, 8, 12),
            dec!(2),
        ),
    ];
    let (trades, warnings) = live(&rows, d(2026, 10, 1));
    let t = &trades[0];
    assert_eq!(t.trade.status, TradeStatus::Closed);
    assert_eq!(t.trade.closed_on, Some(d(2026, 8, 12)));
    assert_eq!(t.position.dit, 9);
    assert!(t.position.expired_legs.is_empty());
    assert!(warnings.is_empty(), "{warnings:?}");
}

// ------------------------------------------------------- same-day opens

#[test]
fn a_same_day_open_is_visible_from_its_instant() {
    let oct = d(2026, 10, 16);
    let rows = vec![at(
        row(
            "Oct Strangle",
            2,
            spx(6000, Right::Put, oct),
            -1,
            d(2026, 8, 24),
        ),
        dt(2026, 8, 24, 10, 12),
    )];
    assert!(as_of(&rows, dt(2026, 8, 24, 10, 0)).0.is_empty());
    assert!(as_of(&rows, dt(2026, 8, 24, 10, 11)).0.is_empty());
    assert_eq!(as_of(&rows, dt(2026, 8, 24, 10, 12)).0.len(), 1);
    assert_eq!(as_of(&rows, dt(2026, 8, 24, 15, 0)).0.len(), 1);
    assert_eq!(as_of(&rows, dt(2026, 8, 25, 9, 30)).0.len(), 1);
}

#[test]
fn a_same_day_open_with_no_instant_counts_from_the_start_of_the_day() {
    let oct = d(2026, 10, 16);
    let rows = vec![row(
        "Plain",
        2,
        spx(6000, Right::Put, oct),
        -1,
        d(2026, 8, 24),
    )];
    assert!(as_of(&rows, dt(2026, 8, 23, 23, 0)).0.is_empty());
    assert_eq!(as_of(&rows, dt(2026, 8, 24, 0, 0)).0.len(), 1);
    // An instant on another date says nothing about the Opened day.
    let stray = vec![at(rows[0].clone(), dt(2026, 8, 20, 16, 0))];
    assert_eq!(as_of(&stray, dt(2026, 8, 24, 9, 30)).0.len(), 1);
    let late = vec![at(rows[0].clone(), dt(2026, 8, 25, 16, 0))];
    assert_eq!(as_of(&late, dt(2026, 8, 24, 9, 30)).0.len(), 1);
}

#[test]
fn a_row_opened_later_in_a_trade_is_not_there_before_it() {
    // A roll: the trade opens with one leg; a second is added days later.
    let oct = d(2026, 10, 16);
    let nov = d(2026, 11, 20);
    let rows = vec![
        row("Roll", 2, spx(6000, Right::Put, oct), -1, d(2026, 8, 3)),
        LegRow {
            instance: Some(d(2026, 8, 3)),
            ..row("Roll", 3, spx(5900, Right::Put, nov), 1, d(2026, 8, 10))
        },
    ];
    let (early, _) = as_of(&rows, dt(2026, 8, 5, 12, 0));
    assert_eq!(early.len(), 1);
    assert_eq!(early[0].position.legs.len(), 1);
    // The later row's fees are not in yet either.
    assert_eq!(early[0].position.fees_total(), dec!(1.26));
    assert_eq!(early[0].position.cost_basis, dec!(1000));
    let (late, _) = as_of(&rows, dt(2026, 8, 10, 12, 0));
    assert_eq!(late[0].position.legs.len(), 2);
    assert_eq!(late[0].position.fees_total(), dec!(2.52));
    // Same id either way.
    assert_eq!(early[0].trade.id, late[0].trade.id);
}

// ------------------------------------------------------------- closes

#[test]
fn a_date_only_close_applies_from_the_next_day() {
    let oct = d(2026, 10, 16);
    let rows = vec![closed(
        row(
            "Sep Put Spread",
            2,
            spx(6000, Right::Put, oct),
            -1,
            d(2026, 8, 10),
        ),
        d(2026, 8, 21),
        dec!(4),
    )];
    // Before the close day, and all of the close day: open.
    for local in [
        dt(2026, 8, 20, 12, 0),
        dt(2026, 8, 21, 9, 30),
        dt(2026, 8, 21, 16, 0),
    ] {
        let (trades, _) = as_of(&rows, local);
        assert_eq!(open_ids(&trades), ["sep-put-spread-2026-08-10"], "{local}");
        assert_eq!(trades[0].position.legs.len(), 1);
        assert_eq!(trades[0].position.realized, Decimal::ZERO);
        // Its fees cell is kept whole.
        assert_eq!(trades[0].position.fees_total(), dec!(1.26));
    }
    // The next trading day: closed, on the 21st, with its realized P&L.
    let (trades, _) = as_of(&rows, dt(2026, 8, 24, 9, 30));
    assert_eq!(closed_ids(&trades), ["sep-put-spread-2026-08-10"]);
    let t = &trades[0];
    assert_eq!(t.trade.closed_on, Some(d(2026, 8, 21)));
    assert_eq!(t.position.realized, dec!(600));
    assert_eq!(t.position.dit, 11);
}

#[test]
fn a_close_with_an_instant_applies_from_that_instant() {
    let oct = d(2026, 10, 16);
    let rows = vec![closed_at(
        at(
            row("Timed", 2, spx(6000, Right::Put, oct), -1, d(2026, 8, 10)),
            dt(2026, 8, 10, 10, 0),
        ),
        dt(2026, 8, 27, 14, 30),
        dec!(4),
    )];
    let (before, _) = as_of(&rows, dt(2026, 8, 27, 14, 15));
    assert!(before[0].is_open());
    assert_eq!(before[0].trade.closed_on, None);
    let (after, _) = as_of(&rows, dt(2026, 8, 27, 14, 30));
    assert!(!after[0].is_open());
    assert_eq!(after[0].trade.closed_on, Some(d(2026, 8, 27)));
    assert_eq!(after[0].position.realized, dec!(600));
    // A close instant on another date than Closed is ignored: date-only.
    let mut odd = rows[0].clone();
    odd.closed_instant = Some(dt(2026, 8, 26, 9, 0));
    let (same_day, _) = as_of(&[odd.clone()], dt(2026, 8, 27, 15, 0));
    assert!(same_day[0].is_open());
    let (next, _) = as_of(&[odd], dt(2026, 8, 28, 9, 30));
    assert!(!next[0].is_open());
}

#[test]
fn a_trade_is_closed_as_of_only_when_every_visible_close_has_happened() {
    let oct = d(2026, 10, 16);
    let rows = vec![
        closed(
            row("Two", 2, spx(6000, Right::Put, oct), -1, d(2026, 8, 3)),
            d(2026, 8, 10),
            dec!(5),
        ),
        closed(
            row("Two", 3, spx(5900, Right::Put, oct), 1, d(2026, 8, 3)),
            d(2026, 8, 20),
            dec!(3),
        ),
    ];
    let (mid, _) = as_of(&rows, dt(2026, 8, 15, 12, 0));
    let t = &mid[0];
    assert!(t.is_open());
    assert_eq!(t.trade.closed_on, None);
    assert_eq!(t.position.legs.len(), 1);
    assert_eq!(t.position.realized, dec!(500));
    let (end, _) = as_of(&rows, dt(2026, 8, 21, 12, 0));
    assert_eq!(end[0].trade.closed_on, Some(d(2026, 8, 20)));
    assert_eq!(end[0].trade.status, TradeStatus::Closed);
}

// ---------------------------------------------------- ids and warnings

#[test]
fn ids_are_the_same_whatever_the_cut_off() {
    let oct = d(2026, 10, 16);
    // Two instances of "Dup" open the same day: the second is `-2` — and
    // stays `-2` even when the first is not visible yet.
    let rows = vec![
        LegRow {
            instance_no: Some(1),
            ..at(
                row("Dup", 2, spx(6000, Right::Put, oct), -1, d(2026, 8, 24)),
                dt(2026, 8, 24, 14, 0),
            )
        },
        LegRow {
            instance_no: Some(2),
            ..at(
                row("Dup", 3, spx(5900, Right::Put, oct), -1, d(2026, 8, 24)),
                dt(2026, 8, 24, 10, 0),
            )
        },
    ];
    let (all, _) = live(&rows, d(2026, 8, 31));
    let mut live_ids = ids(&all);
    live_ids.sort_unstable();
    assert_eq!(live_ids, ["dup-2026-08-24", "dup-2026-08-24-2"]);

    let (morning, warnings) = as_of(&rows, dt(2026, 8, 24, 11, 0));
    assert_eq!(ids(&morning), ["dup-2026-08-24-2"]);
    // The duplicate warning names both trades; with the first not open yet
    // it would point at a trade the book does not hold: dropped.
    assert!(
        !warnings.iter().any(|w| w.code() == "duplicate_trade_id"),
        "{warnings:?}"
    );

    let (afternoon, warnings) = as_of(&rows, dt(2026, 8, 24, 15, 0));
    let mut both = ids(&afternoon);
    both.sort_unstable();
    assert_eq!(both, live_ids);
    // Both exist: the warning is back, exactly as live.
    assert!(warnings.iter().any(|w| w.code() == "duplicate_trade_id"));
}

/// The reverse of the case above: the trade that kept the original id is
/// visible and the renumbered one is not yet. No warning names a trade the
/// as-of book does not hold, either way round.
#[test]
fn a_duplicate_id_warning_needs_both_trades_to_exist() {
    let oct = d(2026, 10, 16);
    let rows = vec![
        LegRow {
            instance_no: Some(1),
            ..at(
                row("A", 2, spx(6000, Right::Put, oct), -1, d(2026, 8, 20)),
                dt(2026, 8, 20, 9, 0),
            )
        },
        LegRow {
            instance_no: Some(2),
            ..at(
                row("A", 3, spx(5900, Right::Put, oct), -1, d(2026, 8, 20)),
                dt(2026, 8, 20, 13, 0),
            )
        },
    ];
    let (all, live_warnings) = live(&rows, d(2026, 8, 31));
    let mut live_ids = ids(&all);
    live_ids.sort_unstable();
    assert_eq!(live_ids, ["a-2026-08-20", "a-2026-08-20-2"]);
    assert!(live_warnings
        .iter()
        .any(|w| w.code() == "duplicate_trade_id"));

    let (morning, warnings) = as_of(&rows, dt(2026, 8, 20, 10, 0));
    assert_eq!(ids(&morning), ["a-2026-08-20"]);
    assert!(
        !warnings.iter().any(|w| w.code() == "duplicate_trade_id"),
        "{warnings:?}"
    );
    for w in &warnings {
        if let Some(id) = w.trade_id() {
            assert!(ids(&morning).contains(&id), "{w:?}");
        }
    }
}

#[test]
fn a_trade_that_does_not_exist_yet_has_no_warnings() {
    let oct = d(2026, 10, 16);
    // Two rows of one name with no instance marker: the unverified-instance
    // warning — but only once the trade exists.
    let mut a = row("Bare", 2, spx(6000, Right::Put, oct), -1, d(2026, 8, 24));
    let mut b = row("Bare", 3, spx(5900, Right::Put, oct), 1, d(2026, 8, 24));
    a.instance = None;
    b.instance = None;
    let rows = vec![a, b];
    let (none, warnings) = as_of(&rows, dt(2026, 8, 21, 12, 0));
    assert!(none.is_empty());
    assert!(warnings.is_empty(), "{warnings:?}");
    let (some, warnings) = as_of(&rows, dt(2026, 8, 24, 12, 0));
    assert_eq!(some.len(), 1);
    assert!(warnings
        .iter()
        .any(|w| w.code() == "sheet_trade_instance_unverified"));
}

#[test]
fn open_trades_sort_before_closed_as_of_a_cut_off() {
    let oct = d(2026, 10, 16);
    let rows = vec![
        closed(
            row("Early", 2, spx(6000, Right::Put, oct), -1, d(2026, 8, 3)),
            d(2026, 8, 5),
            dec!(5),
        ),
        row("Later", 3, spx(5900, Right::Put, oct), -1, d(2026, 8, 10)),
    ];
    let (trades, _) = as_of(&rows, dt(2026, 8, 12, 12, 0));
    assert_eq!(ids(&trades), ["later-2026-08-10", "early-2026-08-03"]);
}

// ---------------------------------------------------- live is unchanged

/// The golden Legs fixture assembled live, and as of a cut-off after
/// everything in it, are the same book — and `from_legs` with no `as_of` is
/// the live assembly.
#[test]
fn a_cut_off_after_everything_is_the_live_book() {
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/trades/legs.csv"),
    )
    .expect("fixture legs.csv");
    let (rows, _, _) = wingspan_core::sheet::parse_csv(&text, wingspan_core::sheet::RowOrigin::Csv);
    assert!(!rows.is_empty());
    let valuation = d(2026, 8, 31);
    let (live_trades, live_warnings) = live(&rows, valuation);
    let c = AsOf {
        date: valuation,
        local: dt(2026, 8, 31, 23, 59),
    };
    // Every close in the fixture is before the valuation date.
    assert!(rows
        .iter()
        .all(|r| r.closed_on.is_none_or(|c| c < valuation)));
    let (cut_trades, cut_warnings) =
        legs::assemble_as_of(rows.clone(), &info(valuation), valuation, Some(&c));
    assert_eq!(cut_trades, live_trades);
    assert_eq!(cut_warnings, live_warnings);

    let options = LoadOptions {
        valuation_date: Some(valuation),
        ..LoadOptions::default()
    };
    let book = book::from_legs(rows.clone(), info(valuation), &options);
    assert_eq!(book.trades, live_trades);

    // And with `as_of` on the options, `from_legs` is the as-of assembly.
    let early = LoadOptions {
        valuation_date: Some(d(2026, 7, 1)),
        as_of: Some(AsOf {
            date: d(2026, 7, 1),
            local: dt(2026, 7, 1, 12, 0),
        }),
        ..LoadOptions::default()
    };
    let early_book = book::from_legs(rows, info(valuation), &early);
    assert!(early_book.trades.len() < live_trades.len());
    for t in &early_book.trades {
        assert!(
            live_trades.iter().any(|l| l.trade.id == t.trade.id),
            "{} is not a live id",
            t.trade.id
        );
        assert!(t.trade.opened_on <= d(2026, 7, 1));
    }
}

// ------------------------------------------------------------ properties

mod properties {
    use super::*;
    use proptest::prelude::*;

    /// `(instance 0..3, day offset 0..20, hour 9..16, closed after days
    /// 0..12 or never, close hour)` rows of one trade name.
    fn rows_strategy() -> impl Strategy<Value = Vec<LegRow>> {
        proptest::collection::vec(
            (
                0u32..3,
                0u32..20,
                9u32..16,
                proptest::option::of((0u32..12, 9u32..16, any::<bool>())),
                any::<bool>(),
            ),
            1..10,
        )
        .prop_map(|specs| {
            let oct = d(2026, 10, 16);
            specs
                .into_iter()
                .enumerate()
                .map(|(i, (inst, day, hour, close, timed_open))| {
                    let n = u64::try_from(i).unwrap() + 2;
                    let opened = d(2026, 8, 1 + day);
                    let strike = 6000 + i64::try_from(i).unwrap() * 25;
                    let mut r = row("P", n, spx(strike, Right::Put, oct), -1, opened);
                    r.instance = Some(d(2026, 8, 1 + inst));
                    if timed_open {
                        r.instant = Some(opened.and_hms_opt(hour, 0, 0).unwrap());
                    }
                    if let Some((after, close_hour, timed)) = close {
                        let on = d(2026, 8, 1 + day + after);
                        r.closed_on = Some(on);
                        r.close_price = Some(dec!(3));
                        if timed {
                            r.closed_instant = Some(on.and_hms_opt(close_hour, 0, 0).unwrap());
                        }
                    }
                    r
                })
                .collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        /// Whatever the cut-off: every trade in the as-of book has an id the
        /// live book has too; the trades visible at an earlier cut-off are a
        /// subset of those at a later one; nothing is held before it opened;
        /// and a cut-off after everything is the live book.
        #[test]
        fn as_of_books_nest_and_keep_live_ids(
            rows in rows_strategy(),
            early in (0u32..34, 0u32..24),
            gap in (0u32..34, 0u32..24),
        ) {
            let valuation = d(2026, 9, 30);
            let (live_trades, _) = live(&rows, valuation);
            let live_ids: Vec<&str> = ids(&live_trades);

            let base = dt(2026, 8, 1, 0, 0);
            let first = base + chrono::Duration::hours(i64::from(early.0 * 24 + early.1));
            let second = first + chrono::Duration::hours(i64::from(gap.0 * 24 + gap.1));
            let (a, _) = as_of(&rows, first);
            let (b, _) = as_of(&rows, second);
            for t in a.iter().chain(&b) {
                prop_assert!(live_ids.contains(&t.trade.id.as_str()), "{}", t.trade.id);
            }
            for t in &a {
                prop_assert!(b.iter().any(|u| u.trade.id == t.trade.id));
            }
            // Rows held as of `first` were all opened by then.
            let held: usize = a.iter().map(|t| t.position.legs.len()).sum();
            let opened_by = rows.iter().filter(|r| {
                let o = r.opened_on.unwrap();
                o < first.date() || (o == first.date() && r.instant.is_none_or(|i| i <= first))
            }).count();
            prop_assert!(held <= opened_by);

            let after = dt(2026, 9, 30, 23, 0);
            let c = AsOf { date: valuation, local: after };
            let (all, _) = legs::assemble_as_of(rows.clone(), &info(valuation), valuation, Some(&c));
            prop_assert_eq!(all, live_trades);
        }
    }
}
