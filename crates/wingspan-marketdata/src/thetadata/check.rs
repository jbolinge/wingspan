//! `wingspan-cli thetadata-check`: every endpoint the provider uses, asked
//! once, with what came back — the tool the user runs on the one machine
//! that has a Theta Terminal, to settle `docs/THETADATA.md`'s known unknowns.
//!
//! The dev box and CI never see a real terminal, so the wire facts this
//! provider is built on come from the vendor's documentation. This check is
//! where they meet the real thing: per endpoint it records PASS/FAIL/SKIP,
//! the HTTP status, how long it took, how many rows came back and one parsed
//! sample row, then lays Theta Data's greeks for a near-the-money call and
//! put beside Wingspan's own computed from the same two quotes — so a vega
//! off by 100 or a theta off by 365 is a ratio on the screen, not a silent
//! error in the positions table.
//!
//! It goes through the same request core, closed endpoint set and error
//! sentences as the provider ([`ThetaData::raw`]), but it asks for greeks
//! whatever `[thetadata] greeks` says and it **never** touches the client's
//! status or its sticky greeks tier: a check is not a refresh.
//!
//! Which session it asks about: the date of the terminal's latest SPX print
//! (the live index snapshot), falling back to the client's clock when the
//! index cannot be read. On a weekend or before the open that is the last
//! session the terminal has, which is also the one whose data exists; and
//! it is what lets the fake terminal, frozen at its own instant, be checked
//! end to end. `P` is the trading day before that session, `E` the first
//! SPXW expiration at least a week after it, `E'` the first SPXW expiration
//! at least a week after `P` among the contracts listed on `P`.
//!
//! After the eighteen core checks (fifteen of them required) come eleven
//! optional ones, for the wire paths the provider also takes and for the
//! known unknowns a pasted report can settle: historical `greeks/all`; the
//! `SPX` (AM monthly) root live and at a past minute; the 09:30:00 open, for
//! the index and the options; today's session at its last whole minute; and
//! two requests from before any Standard subscription's first date, which
//! are *recorded* (any HTTP answer passes; what it was is the point); and
//! two single-contract history requests whose point is their *time* (a
//! whole expiry at a past minute takes a real terminal about nine seconds —
//! whether one contract is quicker decides how time travel should ask).
//! Eleven more optional ones ask about the symbols beside SPX: XSP's own index
//! level, expirations and option quotes; and AAPL, for any stock — its quote
//! on both venues (recorded, with the row's age: whether a Stocks Value
//! terminal refuses the real-time venue or answers it late is not known), its
//! close and its noon quote on `P`, its option quotes, and its last trade on
//! the delayed venue (what the provider prices from off hours); and the day
//! range (open, high, low) of SPX and of XSP. Every
//! answer that is not a 2xx carries the terminal's own words — status,
//! content type and body — and a passing check says what its rows look like
//! (contracts, data rows per contract, `0 x 0` quotes, the index print).

use std::fmt::Write as _;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::Value;
use wingspan_core::calendar::{close_time, market_date, previous_trading_day};
use wingspan_core::contract::{OptionContract, Right};
use wingspan_core::market::{MarketSnapshot, OptionQuote, UnderlyingQuote};
use wingspan_pricing::{Market, PositionLeg};

use super::stock::{CONSOLIDATED_VENUE, REAL_TIME_VENUE};
use super::wire::{
    self, ContractRows, ExpirationRow, GreeksRow, ListContractRow, OhlcRow, PriceRow, QuoteRow,
};
use super::{Endpoint, MddsStatus, Query, ThetaData, VEGA_DIVISOR};
use crate::http::truncate;
use crate::provider::THETADATA;

/// The index, and the root whose expirations the check quotes.
const INDEX: &str = "SPX";
const WEEKLY: &str = "SPXW";
/// The index with options of its own beside SPX's.
const MINI: &str = "XSP";
/// The stock the stock endpoints are asked about.
const STOCK: &str = "AAPL";
/// A sample row is cut to this many characters: enough for a whole
/// `/greeks/all` row (40-odd fields), so no field a known unknown turns on
/// is cut off.
const SAMPLE_MAX: usize = 1_500;
/// The terminal's own words on a non-2xx answer are cut to this.
const ANSWER_MAX: usize = 200;
/// Before any Indices Standard first date (2022-01-01) and Pro's
/// (2017-01-01): a trading Friday.
const BEFORE_INDICES: (i32, u32, u32) = (2016, 12, 30);
/// Before Options Standard's first date (2016-01-01), and the SPXW weekly
/// that was listed then.
const BEFORE_OPTIONS: (i32, u32, u32) = (2015, 12, 31);
const BEFORE_OPTIONS_EXPIRY: (i32, u32, u32) = (2016, 1, 8);
/// How far out `E` and `E'` are: a week, so the option is not about to expire
/// (its greeks are then unstable, and an AM monthly has no data on its day).
const EXPIRY_OFFSET_DAYS: i64 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CheckOutcome {
    Pass,
    Fail,
    Skip,
}

/// One endpoint, asked once.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EndpointCheck {
    pub name: String,
    pub endpoint: Endpoint,
    /// Exactly as sent, `format=json` included; empty for the status
    /// endpoint and for a check that was skipped before anything was sent.
    pub query: String,
    pub required: bool,
    pub outcome: CheckOutcome,
    /// `None`: no HTTP answer (or nothing sent).
    pub status: Option<u16>,
    pub elapsed_ms: u64,
    pub rows: usize,
    /// One parsed row re-serialized as compact JSON (a contract entry keeps
    /// only its first data row), at most 1,500 characters.
    pub sample: Option<String>,
    /// The error sentence on Fail, the reason on Skip; on Pass, what the
    /// rows look like (contracts and data rows per contract, `0 x 0`
    /// quotes, the index print), or what a recorded check was answered.
    pub detail: Option<String>,
    /// The terminal's own words on a non-2xx answer: `HTTP {status},
    /// {content type}: {body}` (body cut to 200 characters). Wingspan's
    /// sentence in `detail` replaces the body for a known status; this keeps
    /// it, which is how the error bodies (a known unknown) get seen.
    pub answer: Option<String>,
}

/// One greek of one contract, both ways.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GreekComparison {
    /// `"delta"` | `"gamma"` | `"theta"` | `"vega"`.
    pub greek: &'static str,
    /// As on the wire.
    pub thetadata_raw: Option<f64>,
    /// In Wingspan's units (vega / 100).
    pub thetadata: Option<f64>,
    /// Wingspan's own, per contract, from the same two quotes.
    pub wingspan: f64,
    /// `thetadata / wingspan`; `None` when either is zero or missing.
    pub ratio: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GreeksCrossCheck {
    /// TOS code.
    pub contract: String,
    pub quoted_at: DateTime<Utc>,
    pub rows: Vec<GreekComparison>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SelfCheckReport {
    pub base_url: String,
    pub started_at: DateTime<Utc>,
    /// `MddsStatus::as_wire` when the status endpoint answered.
    pub mdds: Option<String>,
    pub checks: Vec<EndpointCheck>,
    /// The near-the-money call and put, in that order.
    pub cross_check: Vec<GreeksCrossCheck>,
    /// Why the cross-check could not run (or a remark about it).
    pub cross_check_note: Option<String>,
}

impl SelfCheckReport {
    /// Every required check is Pass.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.checks
            .iter()
            .filter(|c| c.required)
            .all(|c| c.outcome == CheckOutcome::Pass)
    }

    #[must_use]
    pub fn required_counts(&self) -> (usize, usize) {
        let required = self.checks.iter().filter(|c| c.required);
        let total = required.clone().count();
        let passed = required.filter(|c| c.outcome == CheckOutcome::Pass).count();
        (passed, total)
    }

    #[must_use]
    pub fn optional_failures(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| !c.required && c.outcome == CheckOutcome::Fail)
            .count()
    }
}

/// The dates and expirations checks 19–40 are asked about.
struct Session {
    /// The session the check is about (the latest SPX print's date).
    today: NaiveDate,
    prior: NaiveDate,
    started_at: DateTime<Utc>,
    /// `E`, `E'`: SPXW a week after `today` (live list) / `prior` (P's list).
    expiry: Option<NaiveDate>,
    expiry_then: Option<NaiveDate>,
    /// The same for the SPX (AM monthly) root.
    monthly: Option<NaiveDate>,
    monthly_then: Option<NaiveDate>,
    /// The 25-point strike nearest the SPX level (the timing checks' one
    /// contract).
    strike: Option<Decimal>,
}

/// A check plus the rows it got (empty unless it passed).
struct Asked {
    check: EndpointCheck,
    rows: Vec<Value>,
}

impl Asked {
    fn passed(&self) -> bool {
        self.check.outcome == CheckOutcome::Pass
    }
}

fn skipped(name: String, endpoint: Endpoint, required: bool, reason: &str) -> EndpointCheck {
    EndpointCheck {
        name,
        endpoint,
        query: String::new(),
        required,
        outcome: CheckOutcome::Skip,
        status: None,
        elapsed_ms: 0,
        rows: 0,
        sample: None,
        detail: Some(format!("skipped: {reason}")),
        answer: None,
    }
}

/// One row, compact, a contract entry reduced to its first data row.
fn sample_of(rows: &[Value]) -> Option<String> {
    let mut row = rows.first()?.clone();
    if let Value::Object(map) = &mut row {
        if let Some(Value::Array(data)) = map.get_mut("data") {
            data.truncate(1);
        }
    }
    serde_json::to_string(&row)
        .ok()
        .map(|s| truncate(&s, SAMPLE_MAX - 1))
}

fn at(hour: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(hour, 0, 0).unwrap_or(NaiveTime::MIN)
}

fn open_bell() -> NaiveTime {
    NaiveTime::from_hms_opt(9, 30, 0).unwrap_or(NaiveTime::MIN)
}

fn ymd((y, m, d): (i32, u32, u32)) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap_or(NaiveDate::MIN)
}

/// `HTTP 471, text/plain: PERMISSION` — what the terminal itself said.
fn terminal_said(status: u16, content_type: Option<&str>, body: &str) -> String {
    format!(
        "HTTP {status}, {}: {}",
        content_type.unwrap_or("no content type"),
        truncate(body, ANSWER_MAX)
    )
}

/// What the rows of a passing check look like, for the known unknowns: the
/// index print (price and stamp), the index's day range, the stock quote (and,
/// for a live one, how old it is at `now`), or how many contracts came back,
/// how many data rows each had, and — for quotes — how many were `0 x 0`.
fn pass_note(endpoint: Endpoint, rows: &[Value], now: DateTime<Utc>) -> Option<String> {
    match endpoint {
        Endpoint::StockSnapshotQuote | Endpoint::StockAtTimeQuote => {
            let row = wire::flat_rows::<QuoteRow>(rows).into_iter().next()?;
            let side =
                |v: Option<Decimal>| v.map_or_else(|| "(none)".to_string(), |p| p.to_string());
            let mut note = format!(
                "the row says {} x {} stamped ",
                side(row.bid),
                side(row.ask)
            );
            match row.timestamp {
                None => note.push_str("(no timestamp)"),
                Some(t) => {
                    let _ = write!(note, "{t}");
                    if endpoint == Endpoint::StockSnapshotQuote {
                        let age = (now - wire::ny_to_utc(t)).num_minutes();
                        let _ = write!(note, ", {age} min old");
                    }
                }
            }
            Some(note)
        }
        Endpoint::IndexSnapshotPrice | Endpoint::IndexAtTimePrice => {
            let row = wire::flat_rows::<PriceRow>(rows).into_iter().next()?;
            Some(format!(
                "the row says price {} stamped {}",
                row.price
                    .map_or_else(|| "(none)".to_string(), |p| p.to_string()),
                row.timestamp
                    .map_or_else(|| "(no timestamp)".to_string(), |t| t.to_string())
            ))
        }
        Endpoint::IndexSnapshotOhlc => {
            let row = wire::flat_rows::<OhlcRow>(rows).into_iter().next()?;
            let price =
                |v: Option<Decimal>| v.map_or_else(|| "(none)".to_string(), |p| p.to_string());
            Some(format!(
                "the row says open {}, high {}, low {} stamped {}",
                price(row.open),
                price(row.high),
                price(row.low),
                row.timestamp
                    .map_or_else(|| "(no timestamp)".to_string(), |t| t.to_string())
            ))
        }
        Endpoint::OptionSnapshotQuote
        | Endpoint::OptionSnapshotOhlc
        | Endpoint::OptionSnapshotOpenInterest
        | Endpoint::OptionSnapshotGreeksFirstOrder
        | Endpoint::OptionSnapshotGreeksAll
        | Endpoint::OptionAtTimeQuote
        | Endpoint::OptionHistoryGreeksFirstOrder
        | Endpoint::OptionHistoryGreeksAll => {
            let lens: Vec<usize> = rows
                .iter()
                .filter_map(|r| r.get("data").and_then(Value::as_array).map(Vec::len))
                .collect();
            let (min, max) = (lens.iter().min()?, lens.iter().max()?);
            let per = if min == max {
                format!("{max} data row{} each", if *max == 1 { "" } else { "s" })
            } else {
                format!("{min} to {max} data rows each")
            };
            let mut note = format!("{} contracts, {per}", lens.len());
            if matches!(
                endpoint,
                Endpoint::OptionSnapshotQuote | Endpoint::OptionAtTimeQuote
            ) {
                let zero = wire::contract_rows::<QuoteRow>(rows)
                    .iter()
                    .filter(|e| {
                        e.data.last().is_some_and(|q| {
                            q.bid.is_none_or(|b| b.is_zero()) && q.ask.is_none_or(|a| a.is_zero())
                        })
                    })
                    .count();
                let _ = write!(note, "; {zero} quoted 0 x 0");
            }
            Some(note)
        }
        _ => None,
    }
}

impl ThetaData {
    /// Ask one endpoint once, through the request core, and grade it: a 2xx
    /// with at least one row passes; no rows (a 472 or an empty `response`)
    /// fails with the reason; an error fails with its sentence.
    async fn ask(&self, name: String, endpoint: Endpoint, query: Query, required: bool) -> Asked {
        let sent = Self::sent_query(endpoint, &query);
        let answer = self.raw(endpoint, query).await;
        let elapsed_ms = u64::try_from(answer.elapsed.as_millis()).unwrap_or(u64::MAX);
        let mut check = EndpointCheck {
            name,
            endpoint,
            query: sent,
            required,
            outcome: CheckOutcome::Fail,
            status: answer.status,
            elapsed_ms,
            rows: 0,
            sample: None,
            detail: None,
            answer: None,
        };
        if let (Some(status), Some(text)) = (answer.status, answer.text.as_deref()) {
            if !(200..300).contains(&status) {
                check.answer = Some(terminal_said(status, answer.content_type.as_deref(), text));
            }
        }
        let rows = match answer.rows {
            Err(err) => {
                check.detail = Some(err.to_string());
                Vec::new()
            }
            Ok(rows) if rows.is_empty() => {
                check.detail = Some(format!(
                    "{THETADATA} answered HTTP {} with no rows: no data for this request",
                    answer.status.unwrap_or_default()
                ));
                rows
            }
            Ok(rows) => {
                check.outcome = CheckOutcome::Pass;
                check.rows = rows.len();
                check.sample = sample_of(&rows);
                check.detail = pass_note(endpoint, &rows, self.clock().now());
                rows
            }
        };
        Asked { check, rows }
    }

    /// A check whose point is the answer itself, whatever it is (a request
    /// from before the subscription's first date — RESEARCH §8.11): any HTTP
    /// answer passes and is described; only no answer at all fails. Always
    /// optional.
    async fn record(&self, name: String, endpoint: Endpoint, query: Query) -> EndpointCheck {
        let mut asked = self.ask(name, endpoint, query, false).await;
        let check = &mut asked.check;
        if let Some(status) = check.status {
            let what = match (check.outcome, check.detail.take()) {
                (CheckOutcome::Pass, note) => format!(
                    "recorded: HTTP {status} with {} row(s){}",
                    check.rows,
                    note.map(|n| format!(" ({n})")).unwrap_or_default()
                ),
                (_, Some(sentence)) => format!("recorded: {sentence}"),
                (_, None) => format!("recorded: HTTP {status}"),
            };
            check.outcome = CheckOutcome::Pass;
            check.detail = Some(what);
        }
        asked.check
    }

    /// Check 1: the terminal's own status; passes only on CONNECTED.
    async fn ask_status(&self) -> (EndpointCheck, Option<MddsStatus>) {
        let answer = self.raw(Endpoint::MddsStatus, Query::new()).await;
        let elapsed_ms = u64::try_from(answer.elapsed.as_millis()).unwrap_or(u64::MAX);
        let mut check = EndpointCheck {
            name: "terminal status".to_string(),
            endpoint: Endpoint::MddsStatus,
            query: String::new(),
            required: true,
            outcome: CheckOutcome::Fail,
            status: answer.status,
            elapsed_ms,
            rows: 0,
            sample: None,
            detail: None,
            answer: None,
        };
        let mdds = if let Err(err) = &answer.rows {
            check.detail = Some(err.to_string());
            None
        } else {
            let text = answer.text.unwrap_or_default();
            let status = MddsStatus::parse(&text);
            check.rows = usize::from(!text.trim().is_empty());
            if status == MddsStatus::Connected {
                check.outcome = CheckOutcome::Pass;
            } else {
                check.detail = Some(status.sentence());
            }
            Some(status)
        };
        (check, mdds)
    }

    /// Ask the terminal for every endpoint the provider uses, in the order
    /// of `docs/THETADATA.md`, and compare its greeks with Wingspan's. Never
    /// fails: everything that goes wrong is a FAIL or SKIP line with its
    /// sentence. Never records into the status or the greeks tier.
    pub async fn self_check(&self) -> SelfCheckReport {
        let started_at = self.clock().now();
        let mut report = SelfCheckReport {
            base_url: self.config().base_url.clone(),
            started_at,
            mdds: None,
            checks: Vec::new(),
            cross_check: Vec::new(),
            cross_check_note: None,
        };

        // 1. The terminal at all.
        let (status, mdds) = self.ask_status().await;
        let answered = status.status.is_some();
        report.mdds = mdds.as_ref().map(|m| m.as_wire().to_string());
        report.checks.push(status);
        if !answered {
            // Nothing will answer if the status endpoint could not be
            // reached; one sentence says so, the rest are skipped.
            let reason = "the terminal did not answer";
            for (name, endpoint, required) in Self::remaining_names() {
                report
                    .checks
                    .push(skipped(name.to_string(), endpoint, required, reason));
            }
            report.cross_check_note = Some(format!("not run: {reason}"));
            return report;
        }

        // 2. Live SPX — and which session the rest of the check asks about.
        let spot = self
            .ask(
                "SPX live price".to_string(),
                Endpoint::IndexSnapshotPrice,
                Query::new().symbol(INDEX),
                true,
            )
            .await;
        let price_row = wire::flat_rows::<PriceRow>(&spot.rows)
            .into_iter()
            .find(|r| r.price.is_some_and(|p| p > Decimal::ZERO));
        let spot_level = price_row.as_ref().and_then(|r| r.price);
        let session_at = price_row
            .as_ref()
            .and_then(|r| r.timestamp)
            .map_or(started_at, wire::ny_to_utc);
        report.checks.push(spot.check);
        let today = market_date(session_at);
        let prior = previous_trading_day(today);

        // 3. The prior session's close.
        let eod = self
            .ask(
                format!("SPX close on {prior}"),
                Endpoint::IndexHistoryEod,
                Query::new()
                    .symbol(INDEX)
                    .date("start_date", prior)
                    .date("end_date", prior),
                true,
            )
            .await;
        report.checks.push(eod.check);

        // 4–5. Expirations of both roots.
        let am = self
            .ask(
                "SPX expirations".to_string(),
                Endpoint::OptionListExpirations,
                Query::new().symbol(INDEX),
                true,
            )
            .await;
        let monthly = wire::flat_rows::<ExpirationRow>(&am.rows)
            .into_iter()
            .map(|r| r.expiration)
            .filter(|e| *e >= today + Duration::days(EXPIRY_OFFSET_DAYS))
            .min();
        report.checks.push(am.check);
        let pm = self
            .ask(
                "SPXW expirations".to_string(),
                Endpoint::OptionListExpirations,
                Query::new().symbol(WEEKLY),
                true,
            )
            .await;
        let earliest = today + Duration::days(EXPIRY_OFFSET_DAYS);
        let expiry = wire::flat_rows::<ExpirationRow>(&pm.rows)
            .into_iter()
            .map(|r| r.expiration)
            .filter(|e| *e >= earliest)
            .min();
        let pm_passed = pm.passed();
        report.checks.push(pm.check);

        // 6–10. One whole expiry, live.
        let (quotes, greeks) = if let Some(expiry) = expiry {
            self.check_live_expiry(&mut report, expiry).await
        } else {
            let reason = if pm_passed {
                format!("no SPXW expiration on or after {earliest} is listed")
            } else {
                "the SPXW expiration list did not answer".to_string()
            };
            for (name, endpoint, required) in Self::live_expiry_names() {
                report.checks.push(skipped(
                    format!("{name}, SPXW"),
                    endpoint,
                    required,
                    &reason,
                ));
            }
            (Vec::new(), None)
        };

        // 11–13. SPX at three times of the prior session.
        for hour in [10, 12, 16] {
            let asked = self
                .ask(
                    format!("SPX at {hour}:00 on {prior}"),
                    Endpoint::IndexAtTimePrice,
                    Query::new()
                        .symbol(INDEX)
                        .date("start_date", prior)
                        .date("end_date", prior)
                        .time("time_of_day", at(hour)),
                    true,
                )
                .await;
            report.checks.push(asked.check);
        }

        // 14. What was listed on P.
        let listed = self.check_listed(&mut report, prior).await;
        let earliest_then = prior + Duration::days(EXPIRY_OFFSET_DAYS);
        let expiry_then = listed
            .iter()
            .filter(|r| r.symbol == WEEKLY && r.expiration >= earliest_then)
            .map(|r| r.expiration)
            .min();

        // 15–18. That expiry at three times of P, and its greeks at noon.
        if let Some(expiry) = expiry_then {
            for hour in [10, 12, 16] {
                let asked = self
                    .ask(
                        format!("option quotes at {hour}:00 on {prior}, SPXW {expiry}"),
                        Endpoint::OptionAtTimeQuote,
                        Query::new()
                            .symbol(WEEKLY)
                            .expiration(expiry)
                            .date("start_date", prior)
                            .date("end_date", prior)
                            .time("time_of_day", at(hour)),
                        true,
                    )
                    .await;
                report.checks.push(asked.check);
            }
            let asked = self
                .ask(
                    format!("historical greeks at 12:00 on {prior}, SPXW {expiry}"),
                    Endpoint::OptionHistoryGreeksFirstOrder,
                    Query::new()
                        .symbol(WEEKLY)
                        .expiration(expiry)
                        .date("date", prior)
                        .param("interval", "1m")
                        .time("start_time", at(12))
                        .time("end_time", at(12)),
                    true,
                )
                .await;
            report.checks.push(asked.check);
        } else {
            let reason = if listed.is_empty() {
                format!("no contract list for {prior} to pick an expiration from")
            } else {
                format!("no SPXW expiration on or after {earliest_then} was listed on {prior}")
            };
            for hour in [10, 12, 16] {
                report.checks.push(skipped(
                    format!("option quotes at {hour}:00 on {prior}, SPXW"),
                    Endpoint::OptionAtTimeQuote,
                    true,
                    &reason,
                ));
            }
            report.checks.push(skipped(
                format!("historical greeks at 12:00 on {prior}, SPXW"),
                Endpoint::OptionHistoryGreeksFirstOrder,
                true,
                &reason,
            ));
        }

        // 19–40: optional — the rest of what the provider sends, and the
        // known unknowns a pasted report can settle.
        let monthly_then = listed
            .iter()
            .filter(|r| r.symbol == INDEX && r.expiration >= earliest_then)
            .map(|r| r.expiration)
            .min();
        let symbols = (today, prior, monthly);
        self.check_unknowns(
            &mut report,
            Session {
                today,
                prior,
                started_at,
                expiry,
                expiry_then,
                monthly,
                monthly_then,
                strike: spot_level.map(|spot| {
                    let step = Decimal::from(25);
                    ((spot / step).round() * step).normalize()
                }),
            },
        )
        .await;
        self.check_other_symbols(&mut report, symbols).await;

        // The cross-check, from checks 2, 6 and 9/10.
        match greeks {
            None => {
                report.cross_check_note = Some(
                    "no greeks were available to compare (the greeks checks did not pass)"
                        .to_string(),
                );
            }
            Some((rows, all)) => match Self::cross_check(&quotes, &rows, all, spot_level) {
                Ok(pair) => report.cross_check = pair,
                Err(note) => report.cross_check_note = Some(note),
            },
        }
        report
    }

    /// The names of checks 2–40 (for a terminal that did not answer).
    fn remaining_names() -> Vec<(&'static str, Endpoint, bool)> {
        let mut names = vec![
            ("SPX live price", Endpoint::IndexSnapshotPrice, true),
            (
                "SPX close on the prior session",
                Endpoint::IndexHistoryEod,
                true,
            ),
            ("SPX expirations", Endpoint::OptionListExpirations, true),
            ("SPXW expirations", Endpoint::OptionListExpirations, true),
        ];
        names.extend(Self::live_expiry_names());
        names.extend([
            (
                "SPX at 10:00 on the prior session",
                Endpoint::IndexAtTimePrice,
                true,
            ),
            (
                "SPX at 12:00 on the prior session",
                Endpoint::IndexAtTimePrice,
                true,
            ),
            (
                "SPX at 16:00 on the prior session",
                Endpoint::IndexAtTimePrice,
                true,
            ),
            (
                "contracts listed on the prior session",
                Endpoint::OptionListContractsQuote,
                true,
            ),
            (
                "option quotes at 10:00 on the prior session, SPXW",
                Endpoint::OptionAtTimeQuote,
                true,
            ),
            (
                "option quotes at 12:00 on the prior session, SPXW",
                Endpoint::OptionAtTimeQuote,
                true,
            ),
            (
                "option quotes at 16:00 on the prior session, SPXW",
                Endpoint::OptionAtTimeQuote,
                true,
            ),
            (
                "historical greeks at 12:00 on the prior session, SPXW",
                Endpoint::OptionHistoryGreeksFirstOrder,
                true,
            ),
        ]);
        names.extend(Self::unknown_names());
        names.extend(Self::other_symbol_names());
        names
    }

    /// Checks 19–29, generically named (for a terminal that did not answer).
    fn unknown_names() -> [(&'static str, Endpoint, bool); 11] {
        [
            (
                "historical greeks all (Options Pro) at 12:00 on the prior session, SPXW",
                Endpoint::OptionHistoryGreeksAll,
                false,
            ),
            (
                "option quotes, SPX (AM monthly)",
                Endpoint::OptionSnapshotQuote,
                false,
            ),
            (
                "option quotes at 12:00 on the prior session, SPX (AM monthly)",
                Endpoint::OptionAtTimeQuote,
                false,
            ),
            (
                "SPX at 09:30:00 on the prior session (the open, recorded)",
                Endpoint::IndexAtTimePrice,
                false,
            ),
            (
                "option quotes at 09:30:00 on the prior session (the open), SPXW",
                Endpoint::OptionAtTimeQuote,
                false,
            ),
            (
                "SPX earlier today (today's session)",
                Endpoint::IndexAtTimePrice,
                false,
            ),
            (
                "option quotes earlier today (today's session), SPXW",
                Endpoint::OptionAtTimeQuote,
                false,
            ),
            (
                "SPX before Indices Pro's first date (recorded)",
                Endpoint::IndexAtTimePrice,
                false,
            ),
            (
                "option quotes before Options Standard's first date (recorded)",
                Endpoint::OptionAtTimeQuote,
                false,
            ),
            (
                "one contract's quote at 12:00 on the prior session (timing), SPXW",
                Endpoint::OptionAtTimeQuote,
                false,
            ),
            (
                "one contract's historical greeks at 12:00 on the prior session (timing), SPXW",
                Endpoint::OptionHistoryGreeksFirstOrder,
                false,
            ),
        ]
    }

    /// Checks 30–40, generically named (for a terminal that did not answer).
    fn other_symbol_names() -> [(&'static str, Endpoint, bool); 11] {
        [
            ("XSP live price", Endpoint::IndexSnapshotPrice, false),
            ("XSP expirations", Endpoint::OptionListExpirations, false),
            ("option quotes, XSP", Endpoint::OptionSnapshotQuote, false),
            (
                "AAPL quote, venue nqb, real time (recorded)",
                Endpoint::StockSnapshotQuote,
                false,
            ),
            (
                "AAPL quote, venue utp_cta, delayed (recorded)",
                Endpoint::StockSnapshotQuote,
                false,
            ),
            (
                "AAPL close on the prior session",
                Endpoint::StockHistoryEod,
                false,
            ),
            (
                "AAPL quote at 12:00 on the prior session",
                Endpoint::StockAtTimeQuote,
                false,
            ),
            ("option quotes, AAPL", Endpoint::OptionSnapshotQuote, false),
            (
                "AAPL last trade, venue utp_cta",
                Endpoint::StockSnapshotOhlc,
                false,
            ),
            ("SPX day range", Endpoint::IndexSnapshotOhlc, false),
            ("XSP day range", Endpoint::IndexSnapshotOhlc, false),
        ]
    }

    /// Checks 30–40: XSP on its own, a stock, and the two day ranges. All
    /// optional. `session` is
    /// the check's day, the one before it, and the SPX monthly expiration a
    /// week out (every optionable stock lists that date too).
    async fn check_other_symbols(
        &self,
        report: &mut SelfCheckReport,
        session: (NaiveDate, NaiveDate, Option<NaiveDate>),
    ) {
        let (today, prior, monthly) = session;
        // 30–32. Is there an index level called XSP, and does the root quote?
        let level = self
            .ask(
                "XSP live price".to_string(),
                Endpoint::IndexSnapshotPrice,
                Query::new().symbol(MINI),
                false,
            )
            .await;
        report.checks.push(level.check);
        let listed = self
            .ask(
                "XSP expirations".to_string(),
                Endpoint::OptionListExpirations,
                Query::new().symbol(MINI),
                false,
            )
            .await;
        let expiry = wire::flat_rows::<ExpirationRow>(&listed.rows)
            .into_iter()
            .map(|r| r.expiration)
            .filter(|e| *e >= today + Duration::days(EXPIRY_OFFSET_DAYS))
            .min();
        report.checks.push(listed.check);
        report.checks.push(
            self.ask_expiry(MINI, expiry, "no XSP expiration a week out is listed")
                .await,
        );

        // 33–34. Both venues, as answered: refused, late, or real time.
        for (venue, what) in [
            (REAL_TIME_VENUE, "real time"),
            (CONSOLIDATED_VENUE, "delayed"),
        ] {
            report.checks.push(
                self.record(
                    format!("AAPL quote, venue {venue}, {what} (recorded)"),
                    Endpoint::StockSnapshotQuote,
                    Query::new().symbol(STOCK).param("venue", venue),
                )
                .await,
            );
        }

        // 35–36. The prior session: its close, and its noon quote.
        let on_prior = |query: Query| query.date("start_date", prior).date("end_date", prior);
        for (name, endpoint, query) in [
            (
                format!("AAPL close on {prior}"),
                Endpoint::StockHistoryEod,
                on_prior(Query::new().symbol(STOCK)),
            ),
            (
                format!("AAPL quote at 12:00 on {prior}"),
                Endpoint::StockAtTimeQuote,
                on_prior(
                    Query::new()
                        .symbol(STOCK)
                        .param("venue", CONSOLIDATED_VENUE),
                )
                .time("time_of_day", at(12)),
            ),
        ] {
            report
                .checks
                .push(self.ask(name, endpoint, query, false).await.check);
        }

        // 37. A stock's option quotes.
        report.checks.push(
            self.ask_expiry(
                STOCK,
                monthly,
                "no SPX monthly expiration a week out is listed to ask AAPL about",
            )
            .await,
        );

        // 38. The last trade: the price when the quote is unusable (off hours).
        report.checks.push(
            self.ask(
                format!("AAPL last trade, venue {CONSOLIDATED_VENUE}"),
                Endpoint::StockSnapshotOhlc,
                Query::new()
                    .symbol(STOCK)
                    .param("venue", CONSOLIDATED_VENUE),
                false,
            )
            .await
            .check,
        );

        // 39–40. The Model tab's open, high and low.
        for symbol in [INDEX, MINI] {
            report.checks.push(
                self.ask(
                    format!("{symbol} day range"),
                    Endpoint::IndexSnapshotOhlc,
                    Query::new().symbol(symbol),
                    false,
                )
                .await
                .check,
            );
        }
    }

    /// The live quotes of `root`'s whole `expiry`, optional; `reason` says why
    /// there is no expiry to ask about.
    async fn ask_expiry(
        &self,
        root: &str,
        expiry: Option<NaiveDate>,
        reason: &str,
    ) -> EndpointCheck {
        let endpoint = Endpoint::OptionSnapshotQuote;
        match expiry {
            Some(e) => {
                self.ask(
                    format!("option quotes, {root} {e}"),
                    endpoint,
                    Query::new().symbol(root).expiration(e),
                    false,
                )
                .await
                .check
            }
            None => skipped(format!("option quotes, {root}"), endpoint, false, reason),
        }
    }

    /// Checks 19–29. All optional; a missing input is a SKIP with its reason.
    async fn check_unknowns(&self, report: &mut SelfCheckReport, s: Session) {
        let Session {
            today,
            prior,
            started_at,
            expiry,
            expiry_then,
            monthly,
            monthly_then,
            strike,
        } = s;
        let at_time = |root: &str, expiry: NaiveDate, date: NaiveDate, time: NaiveTime| {
            Query::new()
                .symbol(root)
                .expiration(expiry)
                .date("start_date", date)
                .date("end_date", date)
                .time("time_of_day", time)
        };
        let index_at = |date: NaiveDate, time: NaiveTime| {
            Query::new()
                .symbol(INDEX)
                .date("start_date", date)
                .date("end_date", date)
                .time("time_of_day", time)
        };
        let no_e_then = format!("no SPXW expiration a week after {prior} was listed on {prior}");

        // 19. History greeks/all — the provider asks it before first_order.
        let name = "historical greeks all (Options Pro) at 12:00";
        report.checks.push(match expiry_then {
            Some(e) => {
                self.ask(
                    format!("{name} on {prior}, SPXW {e}"),
                    Endpoint::OptionHistoryGreeksAll,
                    Query::new()
                        .symbol(WEEKLY)
                        .expiration(e)
                        .date("date", prior)
                        .param("interval", "1m")
                        .time("start_time", at(12))
                        .time("end_time", at(12)),
                    false,
                )
                .await
                .check
            }
            None => skipped(
                format!("{name} on {prior}, SPXW"),
                Endpoint::OptionHistoryGreeksAll,
                false,
                &no_e_then,
            ),
        });

        // 20–21. The AM root, which every SPX monthly leg is asked under.
        report.checks.push(match monthly {
            Some(m) => {
                self.ask(
                    format!("option quotes, SPX {m} (AM monthly)"),
                    Endpoint::OptionSnapshotQuote,
                    Query::new().symbol(INDEX).expiration(m),
                    false,
                )
                .await
                .check
            }
            None => skipped(
                "option quotes, SPX (AM monthly)".to_string(),
                Endpoint::OptionSnapshotQuote,
                false,
                "no SPX monthly expiration a week out is listed",
            ),
        });
        report.checks.push(match monthly_then {
            Some(m) => {
                self.ask(
                    format!("option quotes at 12:00 on {prior}, SPX {m} (AM monthly)"),
                    Endpoint::OptionAtTimeQuote,
                    at_time(INDEX, m, prior, at(12)),
                    false,
                )
                .await
                .check
            }
            None => skipped(
                format!("option quotes at 12:00 on {prior}, SPX (AM monthly)"),
                Endpoint::OptionAtTimeQuote,
                false,
                &format!("no SPX monthly a week after {prior} was listed on {prior}"),
            ),
        });

        // 22–23. Exactly the open. The index has not printed at the bell (a
        // real terminal answers 472, which is why Wingspan reads 09:30 at
        // 09:31), so its answer is recorded rather than graded; the quotes
        // are the overnight session's last.
        report.checks.push(
            self.record(
                format!("SPX at 09:30:00 on {prior} (the open, recorded)"),
                Endpoint::IndexAtTimePrice,
                index_at(prior, open_bell()),
            )
            .await,
        );
        report.checks.push(match expiry_then {
            Some(e) => {
                self.ask(
                    format!("option quotes at 09:30:00 on {prior} (the open), SPXW {e}"),
                    Endpoint::OptionAtTimeQuote,
                    at_time(WEEKLY, e, prior, open_bell()),
                    false,
                )
                .await
                .check
            }
            None => skipped(
                format!("option quotes at 09:30:00 on {prior} (the open), SPXW"),
                Endpoint::OptionAtTimeQuote,
                false,
                &no_e_then,
            ),
        });

        // 24–25. Today's session: do the history endpoints serve it?
        let now = wire::utc_to_ny(started_at);
        let close = close_time(today);
        let minute = NaiveTime::from_hms_opt(now.time().hour(), now.time().minute(), 0)
            .unwrap_or(NaiveTime::MIN)
            - Duration::minutes(1);
        let first = open_bell() + Duration::minutes(1);
        let when = minute.min(close);
        let today_reason = if now.date() != today {
            Some(format!(
                "no session today (the latest SPX print is from {today})"
            ))
        } else if when < first {
            Some("today's session has not reached 09:31 yet".to_string())
        } else {
            None
        };
        let hhmm = when.format("%H:%M");
        report.checks.push(match &today_reason {
            None => {
                self.ask(
                    format!("SPX at {hhmm} on {today} (today's session)"),
                    Endpoint::IndexAtTimePrice,
                    index_at(today, when),
                    false,
                )
                .await
                .check
            }
            Some(reason) => skipped(
                "SPX earlier today (today's session)".to_string(),
                Endpoint::IndexAtTimePrice,
                false,
                reason,
            ),
        });
        report.checks.push(match (&today_reason, expiry) {
            (None, Some(e)) => {
                self.ask(
                    format!("option quotes at {hhmm} on {today} (today's session), SPXW {e}"),
                    Endpoint::OptionAtTimeQuote,
                    at_time(WEEKLY, e, today, when),
                    false,
                )
                .await
                .check
            }
            (Some(reason), _) => skipped(
                "option quotes earlier today (today's session), SPXW".to_string(),
                Endpoint::OptionAtTimeQuote,
                false,
                reason,
            ),
            (None, None) => skipped(
                "option quotes earlier today (today's session), SPXW".to_string(),
                Endpoint::OptionAtTimeQuote,
                false,
                "no SPXW expiration a week out is listed",
            ),
        });

        // 26–27. Before the subscription's first date: recorded as answered.
        let day = ymd(BEFORE_INDICES);
        report.checks.push(
            self.record(
                format!("SPX at 12:00 on {day}, before Indices Pro's first date (recorded)"),
                Endpoint::IndexAtTimePrice,
                index_at(day, at(12)),
            )
            .await,
        );
        let (day, e) = (ymd(BEFORE_OPTIONS), ymd(BEFORE_OPTIONS_EXPIRY));
        report.checks.push(
            self.record(
                format!(
                    "option quotes at 12:00 on {day}, before Options Standard's first date, \
                     SPXW {e} (recorded)"
                ),
                Endpoint::OptionAtTimeQuote,
                at_time(WEEKLY, e, day, at(12)),
            )
            .await,
        );

        // 28–29. One contract at a past minute: how long, against the whole
        // expiry of checks 16 and 18? (The elapsed column is the answer.)
        let quote_name = "one contract's quote at 12:00";
        let greeks_name = "one contract's historical greeks at 12:00";
        match (expiry_then, strike) {
            (Some(e), Some(k)) => {
                report.checks.push(
                    self.ask(
                        format!("{quote_name} on {prior} (timing), SPXW {e} {k} call"),
                        Endpoint::OptionAtTimeQuote,
                        at_time(WEEKLY, e, prior, at(12))
                            .strike(k)
                            .right(Right::Call),
                        false,
                    )
                    .await
                    .check,
                );
                report.checks.push(
                    self.ask(
                        format!("{greeks_name} on {prior} (timing), SPXW {e} {k} call"),
                        Endpoint::OptionHistoryGreeksFirstOrder,
                        Query::new()
                            .symbol(WEEKLY)
                            .expiration(e)
                            .strike(k)
                            .right(Right::Call)
                            .date("date", prior)
                            .param("interval", "1m")
                            .time("start_time", at(12))
                            .time("end_time", at(12)),
                        false,
                    )
                    .await
                    .check,
                );
            }
            (e, _) => {
                let reason = if e.is_none() {
                    no_e_then.as_str()
                } else {
                    "no SPX level to pick a strike"
                };
                report.checks.push(skipped(
                    format!("{quote_name} on {prior} (timing), SPXW"),
                    Endpoint::OptionAtTimeQuote,
                    false,
                    reason,
                ));
                report.checks.push(skipped(
                    format!("{greeks_name} on {prior} (timing), SPXW"),
                    Endpoint::OptionHistoryGreeksFirstOrder,
                    false,
                    reason,
                ));
            }
        }
    }

    /// Checks 6–10, without their `, SPXW E` suffix.
    fn live_expiry_names() -> [(&'static str, Endpoint, bool); 5] {
        [
            ("option quotes", Endpoint::OptionSnapshotQuote, true),
            ("option volume", Endpoint::OptionSnapshotOhlc, false),
            ("open interest", Endpoint::OptionSnapshotOpenInterest, false),
            (
                "greeks first order",
                Endpoint::OptionSnapshotGreeksFirstOrder,
                true,
            ),
            (
                "greeks all (Options Pro)",
                Endpoint::OptionSnapshotGreeksAll,
                false,
            ),
        ]
    }

    /// Checks 6–10 on SPXW `expiry`: the quote rows, and the greeks rows of
    /// the best greeks endpoint that passed (`all` before `first_order`)
    /// with whether they carry gamma.
    #[allow(clippy::type_complexity)]
    async fn check_live_expiry(
        &self,
        report: &mut SelfCheckReport,
        expiry: NaiveDate,
    ) -> (
        Vec<ContractRows<QuoteRow>>,
        Option<(Vec<ContractRows<GreeksRow>>, bool)>,
    ) {
        let query = || Query::new().symbol(WEEKLY).expiration(expiry);
        let mut quotes = Vec::new();
        let mut first_order = None;
        let mut all = None;
        for (name, endpoint, required) in Self::live_expiry_names() {
            let asked = self
                .ask(
                    format!("{name}, SPXW {expiry}"),
                    endpoint,
                    query(),
                    required,
                )
                .await;
            if asked.passed() {
                match endpoint {
                    Endpoint::OptionSnapshotQuote => quotes = wire::contract_rows(&asked.rows),
                    Endpoint::OptionSnapshotGreeksFirstOrder => {
                        first_order = Some(wire::contract_rows(&asked.rows));
                    }
                    Endpoint::OptionSnapshotGreeksAll => {
                        all = Some(wire::contract_rows(&asked.rows));
                    }
                    _ => {}
                }
            }
            report.checks.push(asked.check);
        }
        let greeks = match (all, first_order) {
            (Some(rows), _) => Some((rows, true)),
            (None, Some(rows)) => Some((rows, false)),
            (None, None) => None,
        };
        (quotes, greeks)
    }

    /// Check 14: the contracts listed on `prior`, both roots in one request.
    /// If the terminal refuses the comma form (473/475) the root that
    /// matters, SPXW, is asked alone — what the provider does too — and the
    /// check says so.
    async fn check_listed(
        &self,
        report: &mut SelfCheckReport,
        prior: NaiveDate,
    ) -> Vec<ListContractRow> {
        let name = format!("contracts listed on {prior}");
        let asked = self
            .ask(
                name.clone(),
                Endpoint::OptionListContractsQuote,
                Query::new().symbols(&[INDEX, WEEKLY]).date("date", prior),
                true,
            )
            .await;
        if matches!(asked.check.status, Some(473 | 475)) {
            let refused = asked.check.status.unwrap_or_default();
            let mut alone = self
                .ask(
                    name,
                    Endpoint::OptionListContractsQuote,
                    Query::new().symbol(WEEKLY).date("date", prior),
                    true,
                )
                .await;
            let note = format!(
                "the terminal refused symbol=SPX,SPXW (HTTP {refused}); asked SPXW alone, as \
                 the app does"
            );
            alone.check.detail = Some(match alone.check.detail.take() {
                Some(detail) => format!("{note}; {detail}"),
                None => note,
            });
            let rows = wire::flat_rows(&alone.rows);
            report.checks.push(alone.check);
            return rows;
        }
        let rows = wire::flat_rows(&asked.rows);
        report.checks.push(asked.check);
        rows
    }

    /// The call and the put at the strike nearest SPX that both have a
    /// two-sided quote and a greeks row, priced by Wingspan from those two
    /// quotes alone; `Err` is the sentence saying why it could not run.
    fn cross_check(
        quotes: &[ContractRows<QuoteRow>],
        greeks: &[ContractRows<GreeksRow>],
        gamma: bool,
        spot: Option<Decimal>,
    ) -> std::result::Result<Vec<GreeksCrossCheck>, String> {
        let spot = spot
            .and_then(|s| s.to_f64())
            .or_else(|| {
                greeks
                    .iter()
                    .flat_map(|e| e.data.iter())
                    .find_map(|r| r.underlying_price.filter(|p| p.is_finite() && *p > 0.0))
            })
            .filter(|s| *s > 0.0)
            .ok_or_else(|| "no SPX level to pick a strike".to_string())?;

        // Every strike with both rights quoted two-sided and with greeks.
        let quote_of = |strike: Decimal, right: Right| -> Option<(OptionQuote, GreeksRow)> {
            let entry = quotes
                .iter()
                .find(|e| e.contract.strike.normalize() == strike && e.contract.right == right)?;
            let (row, as_of) = entry
                .data
                .iter()
                .filter_map(|r| r.timestamp.map(|t| (r, wire::ny_to_utc(t))))
                .max_by_key(|(_, t)| *t)?;
            let contract = Self::contract_of(INDEX, &entry.contract)?;
            let quote = Self::quote_from_row(&contract, row, as_of);
            quote.bid.zip(quote.ask)?;
            let greeks_row = greeks
                .iter()
                .find(|e| e.contract.strike.normalize() == strike && e.contract.right == right)?
                .data
                .last()?
                .clone();
            Some((quote, greeks_row))
        };
        let mut strikes: Vec<Decimal> = quotes
            .iter()
            .map(|e| e.contract.strike.normalize())
            .collect();
        strikes.sort();
        strikes.dedup();
        strikes.sort_by(|a, b| {
            let distance = |k: &Decimal| (k.to_f64().unwrap_or(f64::MAX) - spot).abs();
            distance(a).total_cmp(&distance(b))
        });
        let (call, put) = strikes
            .iter()
            .find_map(|k| Some((quote_of(*k, Right::Call)?, quote_of(*k, Right::Put)?)))
            .ok_or_else(|| {
                "no strike has both a call and a put with a two-sided quote and a greeks row"
                    .to_string()
            })?;

        let as_of = call.0.as_of.max(put.0.as_of);
        let snapshot = MarketSnapshot {
            as_of,
            spot_source: THETADATA.to_string(),
            option_source: THETADATA.to_string(),
            degraded: Vec::new(),
            spot: UnderlyingQuote {
                symbol: INDEX.to_string(),
                last: Decimal::try_from(spot).unwrap_or_default(),
                change: None,
                as_of,
            },
            quotes: vec![call.0.clone(), put.0.clone()],
            forwards: std::collections::BTreeMap::new(),
            product_spots: Vec::new(),
        };
        let market = Market::from_snapshot(&snapshot, wingspan_pricing::PricingParams::default())
            .map_err(|err| format!("Wingspan could not price the two quotes: {err}"))?;
        Ok([call, put]
            .into_iter()
            .map(|(quote, row)| Self::compare(&market, &quote.contract, &row, gamma, as_of))
            .collect())
    }

    fn compare(
        market: &Market,
        contract: &OptionContract,
        row: &GreeksRow,
        gamma: bool,
        as_of: DateTime<Utc>,
    ) -> GreeksCrossCheck {
        let ours = market
            .leg_analytics(&PositionLeg::new(contract.clone(), 1))
            .greeks;
        let finite = |v: Option<f64>| v.filter(|x| x.is_finite());
        let line = |greek: &'static str, raw: Option<f64>, divisor: f64, wingspan: f64| {
            let thetadata = raw.map(|v| v / divisor);
            let ratio = thetadata
                .filter(|t| *t != 0.0 && wingspan != 0.0 && wingspan.is_finite())
                .map(|t| t / wingspan);
            GreekComparison {
                greek,
                thetadata_raw: raw,
                thetadata,
                wingspan,
                ratio,
            }
        };
        GreeksCrossCheck {
            contract: contract.to_tos_code(),
            quoted_at: as_of,
            rows: vec![
                line("delta", finite(row.delta), 1.0, ours.delta),
                line(
                    "gamma",
                    if gamma { finite(row.gamma) } else { None },
                    1.0,
                    ours.gamma,
                ),
                line("theta", finite(row.theta), 1.0, ours.theta),
                line("vega", finite(row.vega), VEGA_DIVISOR, ours.vega),
            ],
        }
    }
}
