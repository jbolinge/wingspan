//! `wingspan-cli thetadata-check` — settle `docs/THETADATA.md`'s "Known
//! unknowns" on the one machine that has a Theta Terminal.
//!
//! The dev box and CI have no terminal and never will, so the wire facts in
//! `docs/THETADATA.md` come from the vendor's documentation, not from a live
//! answer. This is the tool the user runs once on the real machine: it asks
//! the terminal for every endpoint the provider uses and prints, per endpoint,
//! PASS/FAIL, the HTTP status, how long it took, how many rows came back and
//! one parsed sample row — then lays Theta Data's greeks for a near-ATM call
//! and put beside Wingspan's own computed greeks from the same quote, with
//! the ratio, so a 100x vega or a 365x theta mistake is obvious at a glance.
//!
//! What the checks *are* lives in `wingspan_marketdata::ThetaData::self_check`
//! (it uses the same request core, error mapping and closed endpoint set the
//! app does, and never changes the client's sticky greeks tier). This file is
//! the page they make, the `--base-url` override and the exit code:
//!
//! * `0` — every required check passed;
//! * `1` — at least one required check failed or was skipped;
//! * `2` — the base URL is not usable (nothing was asked).
//!
//! Plain text, safe to paste into an issue: a Theta Terminal has no secrets
//! on the wire (it holds the Theta Data login itself), and nothing here reads
//! a credential. `--json` prints the report as JSON and nothing else.

use std::fmt::Write as _;
use std::process::ExitCode;

use chrono_tz::America::New_York;
use wingspan_app::config::Config;
use wingspan_marketdata::thetadata::{
    CheckOutcome, EndpointCheck, GreekComparison, GreeksCrossCheck, SelfCheckReport,
};
use wingspan_marketdata::{ThetaData, ThetaDataConfig};

use crate::cli::ThetadataCheckArgs;

/// The exit code for a base URL that cannot be used.
const EXIT_BAD_URL: u8 = 2;

pub async fn run(config: &Config, args: &ThetadataCheckArgs) -> anyhow::Result<ExitCode> {
    let raw = args
        .base_url
        .as_deref()
        .unwrap_or(&config.thetadata.base_url);
    let client_config = match ThetaDataConfig::new(raw) {
        Ok(config) => config,
        Err(reason) => {
            eprintln!("wingspan-cli: [thetadata] base_url is not usable: {reason}");
            return Ok(ExitCode::from(EXIT_BAD_URL));
        }
    };
    // `--base-url` is the user pointing at a terminal on purpose, so only an
    // unflagged run reports that the app itself is not using Theta Data.
    let disabled = !config.thetadata.enabled && args.base_url.is_none();

    let report = ThetaData::new(client_config).self_check().await;

    if args.json {
        if disabled {
            eprintln!("{DISABLED_NOTE}");
        }
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_text(&report, disabled));
    }
    Ok(if report.passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

const DISABLED_NOTE: &str = "note: [thetadata] enabled = false, so the app is not using Theta \
                             Data; this check ran anyway.";

/// The whole text report, ending in a newline.
pub(crate) fn render_text(report: &SelfCheckReport, disabled: bool) -> String {
    let mut out = String::new();
    let at = report
        .started_at
        .with_timezone(&New_York)
        .format("%Y-%m-%d %H:%M");
    let _ = writeln!(
        out,
        "Theta Data self-check against {} at {at} New York time",
        report.base_url
    );
    let _ = writeln!(out, "No secrets below; safe to paste.");
    if disabled {
        let _ = writeln!(out, "{DISABLED_NOTE}");
    }
    out.push('\n');

    for check in &report.checks {
        write_check(&mut out, check, report.mdds.as_deref());
    }

    out.push('\n');
    write_cross_check(&mut out, report);
    out.push('\n');
    write_result(&mut out, report);
    out
}

fn outcome_label(outcome: CheckOutcome) -> &'static str {
    match outcome {
        CheckOutcome::Pass => "PASS",
        CheckOutcome::Fail => "FAIL",
        CheckOutcome::Skip => "SKIP",
    }
}

/// `PASS  200     41 ms       1 row   terminal status — CONNECTED`, then the
/// request as sent, then a parsed sample row or the reason.
fn write_check(out: &mut String, check: &EndpointCheck, mdds: Option<&str>) {
    let status = check
        .status
        .map_or_else(|| "—".to_string(), |status| status.to_string());
    let unit = if check.rows == 1 { "row " } else { "rows" };
    // The terminal's own status text is the answer to the first check.
    let name = match (mdds, check.endpoint) {
        (Some(text), wingspan_marketdata::Endpoint::MddsStatus) => {
            format!("{} — {text}", check.name)
        }
        _ => check.name.clone(),
    };
    let _ = writeln!(
        out,
        "{:<4}  {status:>3}  {:>5} ms  {:>6} {unit}  {name}",
        outcome_label(check.outcome),
        check.elapsed_ms,
        check.rows,
    );
    if check.outcome == CheckOutcome::Skip {
        // Nothing was sent, so there is no request line to show.
    } else if check.query.is_empty() {
        let _ = writeln!(out, "      GET {}", check.endpoint.path());
    } else {
        let _ = writeln!(out, "      GET {}?{}", check.endpoint.path(), check.query);
    }
    if let Some(detail) = &check.detail {
        let _ = writeln!(out, "      {detail}");
    }
    if let Some(answer) = &check.answer {
        let _ = writeln!(out, "      terminal said: {answer}");
    }
    if let Some(sample) = &check.sample {
        let _ = writeln!(out, "      sample: {sample}");
    }
}

const CROSS_CHECK_HEADING: &str =
    "Greeks unit cross-check (Wingspan units: per index point, per calendar day, per vol point)";

fn write_cross_check(out: &mut String, report: &SelfCheckReport) {
    if report.cross_check.is_empty() {
        let _ = writeln!(
            out,
            "Greeks unit cross-check: not run — {}",
            report
                .cross_check_note
                .as_deref()
                .unwrap_or("no greeks were available to compare")
        );
        return;
    }
    let _ = writeln!(out, "{CROSS_CHECK_HEADING}");
    let _ = writeln!(
        out,
        "  {:<20}  {:<5}   {:>14}   {:>10}   {:>8} {:>8}",
        "contract", "greek", "Theta Data raw", "Theta Data", "Wingspan", "ratio"
    );
    for GreeksCrossCheck { contract, rows, .. } in &report.cross_check {
        for GreekComparison {
            greek,
            thetadata_raw,
            thetadata,
            wingspan,
            ratio,
        } in rows
        {
            let _ = writeln!(
                out,
                "  {contract:<20}  {greek:<5}   {:>14}   {:>10}   {:>8.4} {:>8}",
                number(*thetadata_raw, 4),
                number(*thetadata, 4),
                wingspan,
                number(*ratio, 3),
            );
        }
    }
    let _ = writeln!(
        out,
        "A ratio near 100 or 0.01 on vega, or near 365 on theta, means a unit is wrong."
    );
    if let Some(note) = &report.cross_check_note {
        let _ = writeln!(out, "{note}");
    }
}

/// `—` for a missing number, so a blank is never read as a zero.
fn number(value: Option<f64>, places: usize) -> String {
    value.map_or_else(|| "—".to_string(), |v| format!("{v:.places$}"))
}

fn write_result(out: &mut String, report: &SelfCheckReport) {
    let (passed, total) = report.required_counts();
    let optional = report.checks.iter().filter(|c| !c.required).count();
    let _ = writeln!(
        out,
        "Result: {} — {passed} of {total} required checks passed; {} of {optional} optional \
         checks failed",
        if report.passed() { "PASS" } else { "FAIL" },
        report.optional_failures(),
    );
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use wingspan_marketdata::Endpoint;

    use super::*;

    fn check(
        name: &str,
        endpoint: Endpoint,
        outcome: CheckOutcome,
        status: Option<u16>,
        elapsed_ms: u64,
        rows: usize,
    ) -> EndpointCheck {
        EndpointCheck {
            name: name.to_string(),
            endpoint,
            query: if endpoint == Endpoint::MddsStatus {
                String::new()
            } else {
                "symbol=SPX&format=json".to_string()
            },
            required: true,
            outcome,
            status,
            elapsed_ms,
            rows,
            sample: None,
            detail: None,
            answer: None,
        }
    }

    fn report() -> SelfCheckReport {
        let mut price = check(
            "SPX live price",
            Endpoint::IndexSnapshotPrice,
            CheckOutcome::Pass,
            Some(200),
            85,
            1,
        );
        price.sample = Some(r#"{"price":6395.78,"symbol":"SPX"}"#.to_string());
        let mut gamma = check(
            "greeks all (Options Pro), SPXW 2026-12-24",
            Endpoint::OptionSnapshotGreeksAll,
            CheckOutcome::Fail,
            Some(471),
            12,
            0,
        );
        gamma.required = false;
        gamma.query = "symbol=SPXW&expiration=20261224&format=json".to_string();
        gamma.detail = Some(
            "thetadata returned HTTP 471: your Theta Data subscription does not include gamma"
                .to_string(),
        );
        gamma.answer = Some("HTTP 471, text/plain: PERMISSION".to_string());
        let mut skipped = check(
            "historical greeks at 12:00 on P",
            Endpoint::OptionHistoryGreeksFirstOrder,
            CheckOutcome::Skip,
            None,
            0,
            0,
        );
        skipped.detail = Some("skipped: no contract list to pick from".to_string());
        SelfCheckReport {
            base_url: "http://127.0.0.1:25503/v3".to_string(),
            // 15:31 UTC on a December day is 10:31 in New York.
            started_at: Utc.with_ymd_and_hms(2026, 12, 14, 15, 31, 0).unwrap(),
            mdds: Some("CONNECTED".to_string()),
            checks: vec![
                check(
                    "terminal status",
                    Endpoint::MddsStatus,
                    CheckOutcome::Pass,
                    Some(200),
                    41,
                    1,
                ),
                price,
                gamma,
                skipped,
            ],
            cross_check: vec![GreeksCrossCheck {
                contract: "SPXW261224C6400".to_string(),
                quoted_at: Utc.with_ymd_and_hms(2026, 12, 14, 15, 30, 0).unwrap(),
                rows: vec![
                    GreekComparison {
                        greek: "delta",
                        thetadata_raw: Some(0.5123),
                        thetadata: Some(0.5123),
                        wingspan: 0.5101,
                        ratio: Some(1.0043),
                    },
                    GreekComparison {
                        greek: "vega",
                        thetadata_raw: Some(512.34),
                        thetadata: Some(5.1234),
                        wingspan: 5.1101,
                        ratio: Some(1.0026),
                    },
                    GreekComparison {
                        greek: "gamma",
                        thetadata_raw: None,
                        thetadata: None,
                        wingspan: 0.0021,
                        ratio: None,
                    },
                ],
            }],
            cross_check_note: None,
        }
    }

    /// The layout `docs/THETADATA.md` shows, character for character.
    #[test]
    fn the_report_has_the_documented_layout() {
        let text = render_text(&report(), false);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "Theta Data self-check against http://127.0.0.1:25503/v3 at 2026-12-14 10:31 New \
             York time"
        );
        assert_eq!(lines[1], "No secrets below; safe to paste.");
        assert_eq!(lines[2], "");
        assert_eq!(
            lines[3],
            "PASS  200     41 ms       1 row   terminal status — CONNECTED"
        );
        assert_eq!(lines[4], "      GET /terminal/mdds/status");
        assert_eq!(lines[5], "PASS  200     85 ms       1 row   SPX live price");
        assert_eq!(
            lines[6],
            "      GET /index/snapshot/price?symbol=SPX&format=json"
        );
        assert_eq!(
            lines[7],
            r#"      sample: {"price":6395.78,"symbol":"SPX"}"#
        );
        assert_eq!(
            lines[8],
            "FAIL  471     12 ms       0 rows  greeks all (Options Pro), SPXW 2026-12-24"
        );
        assert_eq!(
            lines[9],
            "      GET /option/snapshot/greeks/all?symbol=SPXW&expiration=20261224&format=json"
        );
        assert!(
            lines[10].starts_with("      thetadata returned HTTP 471: your Theta Data"),
            "{}",
            lines[10]
        );
        // Then the terminal's own words, which Wingspan's sentence replaced.
        assert_eq!(
            lines[11],
            "      terminal said: HTTP 471, text/plain: PERMISSION"
        );
    }

    #[test]
    fn a_check_with_no_answer_shows_a_dash_and_no_request() {
        let text = render_text(&report(), false);
        let skipped = text
            .lines()
            .position(|l| l.starts_with("SKIP"))
            .expect("a SKIP line");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[skipped],
            "SKIP    —      0 ms       0 rows  historical greeks at 12:00 on P"
        );
        // Nothing was sent, so the next line is the reason, not a request.
        assert_eq!(
            lines[skipped + 1],
            "      skipped: no contract list to pick from"
        );
    }

    #[test]
    fn the_cross_check_lines_up_and_a_missing_number_is_a_dash() {
        let text = render_text(&report(), false);
        let table: Vec<&str> = text
            .lines()
            .skip_while(|l| !l.starts_with("Greeks unit cross-check"))
            .collect();
        assert_eq!(table[0], CROSS_CHECK_HEADING);
        assert_eq!(
            table[1],
            "  contract              greek   Theta Data raw   Theta Data   Wingspan    ratio"
        );
        assert_eq!(
            table[2],
            "  SPXW261224C6400       delta           0.5123       0.5123     0.5101    1.004"
        );
        assert_eq!(
            table[3],
            "  SPXW261224C6400       vega          512.3400       5.1234     5.1101    1.003"
        );
        assert_eq!(
            table[4],
            "  SPXW261224C6400       gamma                —            —     0.0021        —"
        );
        assert_eq!(
            table[5],
            "A ratio near 100 or 0.01 on vega, or near 365 on theta, means a unit is wrong."
        );
    }

    #[test]
    fn the_result_line_counts_required_and_optional() {
        let text = render_text(&report(), false);
        // Three required (status, price, the skipped history greeks) of which
        // one is skipped; one optional, and it failed.
        assert!(
            text.trim_end().ends_with(
                "Result: FAIL — 2 of 3 required checks passed; 1 of 1 optional checks failed"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_cross_check_that_could_not_run_says_why() {
        let mut report = report();
        report.cross_check.clear();
        report.cross_check_note = Some("no SPX level to pick a strike".to_string());
        let text = render_text(&report, false);
        assert!(
            text.contains("Greeks unit cross-check: not run — no SPX level to pick a strike"),
            "{text}"
        );
    }

    #[test]
    fn a_disabled_provider_is_noted_but_the_check_still_runs() {
        let text = render_text(&report(), true);
        assert_eq!(
            text.lines().nth(2),
            Some(DISABLED_NOTE),
            "the note sits under the header, before the first check"
        );
        assert!(!render_text(&report(), false).contains("enabled = false"));
    }
}
