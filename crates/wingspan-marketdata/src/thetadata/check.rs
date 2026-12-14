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

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::Value;
use wingspan_core::calendar::{market_date, previous_trading_day};
use wingspan_core::contract::{OptionContract, Right};
use wingspan_core::market::{MarketSnapshot, OptionQuote, UnderlyingQuote};
use wingspan_pricing::{Market, PositionLeg};

use super::wire::{
    self, ContractRows, ExpirationRow, GreeksRow, ListContractRow, PriceRow, QuoteRow,
};
use super::{Endpoint, MddsStatus, Query, ThetaData, VEGA_DIVISOR};
use crate::http::truncate;
use crate::provider::THETADATA;

/// The index, and the root whose expirations the check quotes.
const INDEX: &str = "SPX";
const WEEKLY: &str = "SPXW";
/// A sample row is cut to this many characters.
const SAMPLE_MAX: usize = 300;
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
    /// only its first data row), at most 300 characters.
    pub sample: Option<String>,
    /// The error sentence on Fail, the reason on Skip.
    pub detail: Option<String>,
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
        };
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
                rows
            }
        };
        Asked { check, rows }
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

    /// The names of checks 2–18 (for a terminal that did not answer).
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
        names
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
