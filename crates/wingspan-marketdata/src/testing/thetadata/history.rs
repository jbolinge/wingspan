//! The fake terminal's history half: index at-time prices, the dated
//! contract list, whole-expiry at-time quotes and history greeks.
//!
//! Everything is synthesized from the fixture at the instant asked for
//! (`fixture.history_spot(T')`, `fixture.quote_at_spot(c, S, T')`), so a
//! test computes its expectation from the same surface. The vendor's own
//! rules are kept, as a real terminal showed them (2026-12-14): a request
//! for a future instant or a non-trading day is 472; a date before the
//! tier's first one is 472 for the index and a 403 refusal for options; at
//! exactly 09:30:00 the index has not printed (472) and an option's quote is
//! its last pre-open one, stamped 09:25; an AM-settled contract has no data
//! on its own expiry date.

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use wingspan_core::calendar::{close_instant, is_trading_day, market_date, open_instant};
use wingspan_core::contract::{OptionContract, Right, Settlement};

use super::{
    before_first_date_options, contract_entry, first_date_indices, first_date_options,
    first_date_stocks, greeks_row, no_data, quote_row, render, round_cents, stock_quote_row,
    FakeState, Params,
};
use crate::thetadata::wire::ny_to_utc;
use crate::thetadata::Endpoint;

const OPEN: NaiveTime = match NaiveTime::from_hms_opt(9, 30, 0) {
    Some(t) => t,
    None => NaiveTime::MIN,
};

/// The most days one request may span (the vendor limits it to a month).
const MAX_DAYS: usize = 31;

pub(super) fn respond(
    state: &FakeState,
    endpoint: Endpoint,
    params: &Params,
) -> wiremock::ResponseTemplate {
    let answer = match endpoint {
        Endpoint::IndexAtTimePrice => index_at_time(state, params),
        Endpoint::StockAtTimeQuote => stock_at_time(state, params),
        Endpoint::OptionListContractsQuote => list_contracts(state, params),
        Endpoint::OptionAtTimeQuote => at_time_quote(state, params),
        Endpoint::OptionHistoryGreeksFirstOrder => history_greeks(state, params, false),
        Endpoint::OptionHistoryGreeksAll => history_greeks(state, params, true),
        _ => Err(no_data()),
    };
    match answer {
        Ok(rows) => render(params, rows),
        Err(template) => template,
    }
}

type Answer = Result<Vec<Value>, wiremock::ResponseTemplate>;

/// The days of `start..=end`, at most [`MAX_DAYS`].
fn days(start: NaiveDate, end: NaiveDate) -> Vec<NaiveDate> {
    let mut out = Vec::new();
    let mut day = start;
    while day <= end && out.len() < MAX_DAYS {
        out.push(day);
        let Some(next) = day.succ_opt() else { break };
        day = next;
    }
    out
}

/// `start_date`/`end_date`, or the single `date`.
fn day_range(params: &Params) -> Result<(NaiveDate, NaiveDate), wiremock::ResponseTemplate> {
    if params.get("date").is_some() {
        let d = params.date("date")?;
        return Ok((d, d));
    }
    Ok((params.date("start_date")?, params.date("end_date")?))
}

fn instant(day: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    ny_to_utc(day.and_time(time))
}

fn index_at_time(state: &FakeState, params: &Params) -> Answer {
    let symbol = params
        .get("symbol")
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let (start, end) = day_range(params)?;
    let tau = params.time("time_of_day")?;
    if !state.has_symbol(&symbol, true) {
        return Err(no_data());
    }
    let first = first_date_indices(state.indices_tier());
    let now = state.now();
    let mut rows = Vec::new();
    for day in days(start, end) {
        let at = instant(day, tau);
        // At the bell itself the index has not printed yet: no row.
        if !is_trading_day(day) || day < first || at > now || tau == OPEN {
            continue;
        }
        let price = round_cents(state.spot_of(&symbol, at));
        rows.push(json!({
            "sequence": 0, "condition": 0, "size": 0, "exchange": 5,
            "price": price,
            "timestamp": super::ny(at),
            "ext": 0,
        }));
    }
    if rows.is_empty() {
        return Err(no_data());
    }
    Ok(rows)
}

/// `/stock/at_time/quote`: the last consolidated quote at the time of day —
/// tight in the session, absurdly wide after it.
fn stock_at_time(state: &FakeState, params: &Params) -> Answer {
    let symbol = params
        .get("symbol")
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let (start, end) = day_range(params)?;
    let tau = params.time("time_of_day")?;
    params.venue()?;
    if start < first_date_stocks(state.stocks_tier(), false) {
        return Err(state.refusal(Endpoint::StockAtTimeQuote));
    }
    if !state.has_symbol(&symbol, false) {
        return Err(no_data());
    }
    let now = state.now();
    let mut rows = Vec::new();
    for day in days(start, end) {
        let at = instant(day, tau);
        if !is_trading_day(day) || at > now {
            continue;
        }
        let open = open_instant(day).with_timezone(&Utc);
        let close = close_instant(day).with_timezone(&Utc);
        let price = round_cents(state.spot_of(&symbol, at.min(close)));
        rows.push(stock_quote_row(price, at, at > open && at <= close));
    }
    if rows.is_empty() {
        return Err(no_data());
    }
    Ok(rows)
}

fn list_contracts(state: &FakeState, params: &Params) -> Answer {
    let date = params.date("date")?;
    let now = state.now();
    if date < first_date_options(state.options_tier()) {
        return Err(before_first_date_options(state.options_tier()));
    }
    if date > market_date(now) {
        return Err(no_data());
    }
    let fixture = state.fixture();
    let open = open_instant(date).with_timezone(&Utc);
    let near = |underlying: &str| -> Vec<Decimal> {
        let spot = state.spot_of(underlying, open);
        let (lo, hi) = (spot * 0.98, spot * 1.02);
        if underlying == "SPX" {
            let first = (lo / 25.0).ceil() as i64;
            let last = (hi / 25.0).floor() as i64;
            return (first..=last).map(|k| Decimal::from(k * 25)).collect();
        }
        fixture
            .strikes_of(underlying, spot, 0)
            .into_iter()
            .filter(|k| k.to_f64().is_some_and(|k| (lo..=hi).contains(&k)))
            .collect()
    };
    let mut rows = Vec::new();
    for root in params.symbols() {
        let Some((underlying, _)) = state.served(&root) else {
            continue;
        };
        let strikes = near(&underlying);
        let mut expiries: BTreeSet<NaiveDate> = fixture
            .listed_expirations_of(&underlying, date)
            .into_iter()
            .filter(|e| e.root == root)
            .map(|e| e.expiry)
            .collect();
        expiries.extend(
            state
                .registered_expiries(&root)
                .into_iter()
                .filter(|e| *e >= date),
        );
        for expiry in expiries {
            let mut all: BTreeSet<(Decimal, bool)> = BTreeSet::new();
            for k in &strikes {
                all.insert((*k, true));
                all.insert((*k, false));
            }
            for c in &state.inner().registered {
                if c.root == root && c.expiry == expiry {
                    all.insert((c.strike.normalize(), c.right == Right::Call));
                }
            }
            for (strike, call) in all {
                rows.push(json!({
                    "symbol": root,
                    "strike": strike.to_f64().unwrap_or(0.0),
                    "expiration": expiry.format("%Y-%m-%d").to_string(),
                    "right": if call { "CALL" } else { "PUT" },
                    "ext": 0,
                }));
            }
        }
    }
    if rows.is_empty() {
        return Err(no_data());
    }
    Ok(rows)
}

/// The contracts of one `(root, expiry)` that the terminal has data for at
/// `at`: none on an AM contract's expiry date.
fn contracts_at(
    state: &FakeState,
    params: &Params,
    root: &str,
    expiry: NaiveDate,
    at: DateTime<Utc>,
) -> Result<Vec<OptionContract>, wiremock::ResponseTemplate> {
    let day = market_date(at);
    if state.served(root).is_some_and(|(_, s)| s == Settlement::Am) && expiry == day {
        return Ok(Vec::new());
    }
    params.filter(state.contracts_for(root, expiry, at))
}

/// The level of the underlying `root` belongs to.
fn root_spot(state: &FakeState, root: &str, at: DateTime<Utc>) -> f64 {
    state
        .served(root)
        .map_or(0.0, |(underlying, _)| state.spot_of(&underlying, at))
}

fn at_time_quote(state: &FakeState, params: &Params) -> Answer {
    let root = params
        .get("symbol")
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let expiry = params.expiration()?;
    let (start, end) = day_range(params)?;
    let tau = params.time("time_of_day")?;
    let first = first_date_options(state.options_tier());
    if start < first {
        return Err(before_first_date_options(state.options_tier()));
    }
    let now = state.now();
    let mut entries: Vec<(OptionContract, Vec<Value>)> = Vec::new();
    for day in days(start, end) {
        let at = instant(day, tau);
        if !is_trading_day(day) || at > now {
            continue;
        }
        let spot = root_spot(state, &root, at);
        // "At or before": at the bell the latest quote is the last one of
        // the overnight session, five minutes old.
        let stamped = if tau == OPEN {
            at - Duration::minutes(5)
        } else {
            at
        };
        for contract in contracts_at(state, params, &root, expiry, at)? {
            let q = state.fixture().quote_at_spot(&contract, spot, at);
            let row = quote_row(&q, stamped);
            match entries.iter_mut().find(|(c, _)| *c == contract) {
                Some((_, data)) => data.push(row),
                None => entries.push((contract, vec![row])),
            }
        }
    }
    if entries.is_empty() {
        return Err(no_data());
    }
    Ok(entries
        .iter()
        .map(|(c, data)| contract_entry(c, data.clone()))
        .collect())
}

fn history_greeks(state: &FakeState, params: &Params, all: bool) -> Answer {
    let root = params
        .get("symbol")
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let expiry = params.expiration()?;
    let day = params.date("date")?;
    let from = params.time("start_time")?;
    let to = params.time("end_time")?;
    let first = first_date_options(state.options_tier());
    let now = state.now();
    if day < first {
        return Err(before_first_date_options(state.options_tier()));
    }
    if !is_trading_day(day) {
        return Err(no_data());
    }
    let mut entries: Vec<(OptionContract, Vec<Value>)> = Vec::new();
    let mut time = from;
    for _ in 0..400 {
        if time > to {
            break;
        }
        let at = instant(day, time);
        if at <= now {
            let spot = root_spot(state, &root, at);
            for contract in contracts_at(state, params, &root, expiry, at)? {
                let q = state.fixture().quote_at_spot(&contract, spot, at);
                let row = greeks_row(&q, spot, at, all);
                match entries.iter_mut().find(|(c, _)| *c == contract) {
                    Some((_, data)) => data.push(row),
                    None => entries.push((contract, vec![row])),
                }
            }
        }
        let next = time + Duration::minutes(1);
        if next < time {
            break;
        }
        time = next;
    }
    if entries.is_empty() {
        return Err(no_data());
    }
    Ok(entries
        .iter()
        .map(|(c, data)| contract_entry(c, data.clone()))
        .collect())
}
