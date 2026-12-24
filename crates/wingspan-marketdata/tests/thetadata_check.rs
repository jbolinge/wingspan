//! `ThetaData::self_check` — what `wingspan-cli thetadata-check` prints —
//! against the fake Theta Terminal: the check order and names, PASS/FAIL/SKIP
//! per subscription tier, the exact queries, the greeks unit cross-check, the
//! `list/contracts` comma fallback, and that a check never changes the
//! client's status or its sticky greeks tier.

use std::sync::Arc;
use std::time::Duration;

use wingspan_marketdata::testing::thetadata::{
    fake_now, Failure, FakeTerminalConfig, FakeThetaTerminal, IndicesTier, OptionsTier,
};
use wingspan_marketdata::thetadata::{CheckOutcome, SelfCheckReport};
use wingspan_marketdata::{
    Endpoint, FixedClock, GreeksMode, MddsStatus, ThetaData, ThetaDataConfig,
};

fn client(base_url: &str, mode: GreeksMode) -> ThetaData {
    ThetaData::with_clock(
        ThetaDataConfig::new(base_url)
            .unwrap()
            .with_greeks(mode)
            .with_retries(3, Duration::from_millis(1), Duration::from_millis(4)),
        Arc::new(FixedClock(fake_now())),
    )
}

async fn run(config: FakeTerminalConfig) -> (FakeThetaTerminal, SelfCheckReport) {
    let fake = FakeThetaTerminal::start_with(config).await;
    let report = client(&fake.base_url(), GreeksMode::Computed)
        .self_check()
        .await;
    (fake, report)
}

fn outcome(report: &SelfCheckReport, name: &str) -> CheckOutcome {
    report
        .checks
        .iter()
        .find(|c| c.name.starts_with(name))
        .unwrap_or_else(|| panic!("no check named {name:?}: {report:#?}"))
        .outcome
}

#[tokio::test]
async fn options_standard_passes_every_required_check_and_fails_only_greeks_all() {
    let (_fake, report) = run(FakeTerminalConfig::default()).await;
    assert!(report.passed(), "{report:#?}");
    assert_eq!(report.mdds.as_deref(), Some("CONNECTED"));
    assert_eq!(report.started_at, fake_now());

    // The documented order and names: the fake's present is Monday
    // 2026-08-31, so P is Friday 2026-08-28; E is the first SPXW expiration
    // a week out (the fixture lists 2026-09-07 — it knows no holidays), E'
    // the first a week after P among the contracts listed on P.
    let names: Vec<&str> = report.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "terminal status",
            "SPX live price",
            "SPX close on 2026-08-28",
            "SPX expirations",
            "SPXW expirations",
            "option quotes, SPXW 2026-09-07",
            "option volume, SPXW 2026-09-07",
            "open interest, SPXW 2026-09-07",
            "greeks first order, SPXW 2026-09-07",
            "greeks all (Options Pro), SPXW 2026-09-07",
            "SPX at 10:00 on 2026-08-28",
            "SPX at 12:00 on 2026-08-28",
            "SPX at 16:00 on 2026-08-28",
            "contracts listed on 2026-08-28",
            "option quotes at 10:00 on 2026-08-28, SPXW 2026-09-04",
            "option quotes at 12:00 on 2026-08-28, SPXW 2026-09-04",
            "option quotes at 16:00 on 2026-08-28, SPXW 2026-09-04",
            "historical greeks at 12:00 on 2026-08-28, SPXW 2026-09-04",
            // 19–29, optional: the rest of the provider's wire paths and the
            // known unknowns a pasted report can settle.
            "historical greeks all (Options Pro) at 12:00 on 2026-08-28, SPXW 2026-09-04",
            "option quotes, SPX 2026-09-18 (AM monthly)",
            "option quotes at 12:00 on 2026-08-28, SPX 2026-09-18 (AM monthly)",
            "SPX at 09:30:00 on 2026-08-28 (the open, recorded)",
            "option quotes at 09:30:00 on 2026-08-28 (the open), SPXW 2026-09-04",
            "SPX at 11:59 on 2026-08-31 (today's session)",
            "option quotes at 11:59 on 2026-08-31 (today's session), SPXW 2026-09-07",
            "SPX at 12:00 on 2016-12-30, before Indices Pro's first date (recorded)",
            "option quotes at 12:00 on 2015-12-31, before Options Standard's first date, \
             SPXW 2016-01-08 (recorded)",
            "one contract's quote at 12:00 on 2026-08-28 (timing), SPXW 2026-09-04 7750 call",
            "one contract's historical greeks at 12:00 on 2026-08-28 (timing), SPXW 2026-09-04 \
             7750 call",
            // 30–40, optional: XSP on its own, a stock, and the day ranges.
            "XSP live price",
            "XSP expirations",
            "option quotes, XSP 2026-09-08",
            "AAPL quote, venue nqb, real time (recorded)",
            "AAPL quote, venue utp_cta, delayed (recorded)",
            "AAPL close on 2026-08-28",
            "AAPL quote at 12:00 on 2026-08-28",
            "option quotes, AAPL 2026-09-18",
            "AAPL last trade, venue utp_cta",
            "SPX day range",
            "XSP day range",
        ]
    );
    for (i, check) in report.checks.iter().enumerate() {
        let optional = i >= 18
            || matches!(
                check.endpoint,
                Endpoint::OptionSnapshotOhlc
                    | Endpoint::OptionSnapshotOpenInterest
                    | Endpoint::OptionSnapshotGreeksAll
            );
        assert_eq!(check.required, !optional, "{}", check.name);
        if check.name.ends_with("recorded)") && check.name.starts_with("option quotes") {
            // Options before the tier's first date: a real terminal refuses
            // with a 403 and a sentence of its own, and so does the fake —
            // recorded as answered, in the terminal's own words too.
            assert_eq!(check.outcome, CheckOutcome::Pass, "{check:#?}");
            assert_eq!(check.status, Some(403));
            assert_eq!(
                check.detail.as_deref(),
                Some(
                    "recorded: thetadata returned HTTP 403: your Theta Data subscription does \
                     not include historical option quotes (Options Value or better)"
                )
            );
            assert!(
                check.answer.as_deref().is_some_and(|a| a.starts_with(
                    "HTTP 403, application/json: Requesting options history requiring a \
                     PROFESSIONAL subscription, but you only have a STANDARD subscription"
                )),
                "{check:#?}"
            );
        } else if check.name.starts_with("AAPL quote, venue nqb") {
            // Stocks Value: the real-time venue is refused, in its own words
            // — HTTP 400 on a real terminal (seen 2026-12-22), not 403.
            assert_eq!(check.outcome, CheckOutcome::Pass, "{check:#?}");
            assert_eq!(check.status, Some(400));
            assert_eq!(check.query, "symbol=AAPL&venue=nqb&format=json");
            assert!(check.answer.as_deref().is_some_and(
                |a| a.contains("Real time data unavailable with current stock subscription")
            ));
        } else if check.name.starts_with("AAPL quote, venue utp_cta") {
            assert_eq!(check.status, Some(200));
            let detail = check.detail.as_deref().unwrap();
            assert!(
                detail.contains("stamped 2026-08-31 11:45:00, 15 min old"),
                "{detail}"
            );
        } else if check.name.ends_with("recorded)") {
            // The index before its first date, and at the bell itself: a
            // 472, recorded as answered.
            assert_eq!(check.outcome, CheckOutcome::Pass, "{check:#?}");
            assert_eq!(check.status, Some(472));
            assert_eq!(
                check.detail.as_deref(),
                Some(
                    "recorded: thetadata answered HTTP 472 with no rows: no data for this request"
                )
            );
            assert_eq!(
                check.answer.as_deref(),
                Some("HTTP 472, text/plain: NO_DATA")
            );
        } else if matches!(
            check.endpoint,
            Endpoint::OptionSnapshotGreeksAll | Endpoint::OptionHistoryGreeksAll
        ) {
            assert_eq!(check.outcome, CheckOutcome::Fail);
            assert_eq!(check.status, Some(403));
            assert!(
                check.detail.as_deref().is_some_and(|d| d.starts_with(
                    "thetadata returned HTTP 403: your Theta Data subscription does not include"
                )),
                "{check:#?}"
            );
            assert_eq!(
                check.answer.as_deref(),
                Some(
                    "HTTP 403, application/json: Requesting an option endpoint requiring a \
                     professional subscription, but you only have a STANDARD subscription. \
                     Please consider upgrading! ( https://www.thetadata.net/subscribe )"
                )
            );
        } else {
            assert_eq!(check.outcome, CheckOutcome::Pass, "{check:#?}");
            assert_eq!(check.status, Some(200), "{}", check.name);
            assert!(check.rows >= 1, "{}", check.name);
            assert_eq!(check.answer, None, "{check:#?}");
        }
        if check.endpoint != Endpoint::MddsStatus && check.status == Some(200) {
            let sample = check.sample.as_deref().expect("a sample row");
            assert!(
                sample.starts_with('{') && sample.chars().count() <= 1_500,
                "{sample}"
            );
        }
    }
    assert_eq!(report.required_counts(), (15, 15));
    assert_eq!(
        report.optional_failures(),
        2,
        "greeks all, live and historical"
    );
}

fn check<'a>(
    report: &'a SelfCheckReport,
    name: &str,
) -> &'a wingspan_marketdata::thetadata::EndpointCheck {
    report
        .checks
        .iter()
        .find(|c| c.name.starts_with(name))
        .unwrap_or_else(|| panic!("no check named {name:?}"))
}

/// What the optional checks are for: a pasted report shows what the
/// terminal does at the open, on today's session, under the AM root, before
/// the subscription's first date, and how many rows a one-minute history
/// greeks window gives — not just PASS.
#[tokio::test]
async fn the_optional_checks_show_what_the_known_unknowns_turn_on() {
    let (fake, report) = run(FakeTerminalConfig {
        options_tier: OptionsTier::Pro,
        ..FakeTerminalConfig::default()
    })
    .await;
    // The open: the fake (like a real terminal) has no index print at
    // 09:30:00, and the quotes are the overnight session's last — the
    // premise of reading 09:30 at 09:31.
    assert_eq!(
        check(&report, "SPX at 09:30:00").detail.as_deref(),
        Some("recorded: thetadata answered HTTP 472 with no rows: no data for this request")
    );
    let open = check(&report, "option quotes at 09:30:00");
    let n = open.rows;
    assert_eq!(
        open.detail.clone().unwrap(),
        format!("{n} contracts, 1 data row each; 0 quoted 0 x 0")
    );
    assert!(
        open.sample
            .as_deref()
            .unwrap()
            .contains("\"timestamp\":\"2026-08-28T09:25:00.000\""),
        "{:?}",
        open.sample
    );
    // The timing checks ask for one contract, not the expiry.
    let one = check(&report, "one contract's quote at 12:00");
    assert_eq!(
        one.query,
        "symbol=SPXW&expiration=20260904&start_date=20260828&end_date=20260828&\
         time_of_day=12:00:00.000&strike=7750.000&right=call&format=json"
    );
    assert_eq!((one.outcome, one.rows), (CheckOutcome::Pass, 1));
    let one = check(&report, "one contract's historical greeks at 12:00");
    assert_eq!(
        one.query,
        "symbol=SPXW&expiration=20260904&strike=7750.000&right=call&date=20260828&\
         interval=1m&start_time=12:00:00.000&end_time=12:00:00.000&format=json"
    );
    assert_eq!((one.outcome, one.rows), (CheckOutcome::Pass, 1));
    assert!(check(&report, "option quotes at 12:00 on 2026-08-28, SPXW")
        .detail
        .as_deref()
        .unwrap()
        .ends_with("; 0 quoted 0 x 0"));
    // History greeks with start_time == end_time: one row per contract.
    assert!(check(&report, "historical greeks all")
        .detail
        .as_deref()
        .unwrap()
        .ends_with("contracts, 1 data row each"));
    // A whole /greeks/all row fits in the sample (gamma, vega, the stamps).
    let sample = check(&report, "greeks all (Options Pro), SPXW")
        .sample
        .clone()
        .unwrap();
    for field in [
        "\"gamma\"",
        "\"vega\"",
        "\"underlying_timestamp\"",
        "\"dual_gamma\"",
    ] {
        assert!(sample.contains(field), "{field} cut from {sample}");
    }
    // Today's session, at its last whole minute.
    assert_eq!(
        check(&report, "SPX at 11:59 on 2026-08-31").query,
        "symbol=SPX&start_date=20260831&end_date=20260831&time_of_day=11:59:00.000&format=json"
    );
    // The day range, as the terminal says it.
    let range = check(&report, "XSP day range");
    assert_eq!(range.query, "symbol=XSP&format=json");
    let detail = range.detail.as_deref().unwrap();
    assert!(
        detail.starts_with("the row says open 7")
            && detail.ends_with("stamped 2026-08-31 12:00:00"),
        "{detail}"
    );
    // The AM root, live and at P.
    assert_eq!(
        check(&report, "option quotes, SPX 2026-09-18").query,
        "symbol=SPX&expiration=20260918&format=json"
    );
    assert_eq!(
        check(&report, "option quotes at 12:00 on 2026-08-28, SPX 2026").query,
        "symbol=SPX&expiration=20260918&start_date=20260828&end_date=20260828&\
         time_of_day=12:00:00.000&format=json"
    );
    assert_eq!(
        check(&report, "historical greeks all").query,
        "symbol=SPXW&expiration=20260904&date=20260828&interval=1m&start_time=12:00:00.000&\
         end_time=12:00:00.000&format=json"
    );
    assert_eq!(fake.requests_to(Endpoint::OptionHistoryGreeksAll).len(), 1);
    assert!(report.passed());
    assert_eq!(report.optional_failures(), 0);
}

/// Today's checks need a session today that has reached 09:31.
#[tokio::test]
async fn todays_session_checks_are_skipped_without_a_session_today() {
    use chrono::TimeZone;
    for (now, reason) in [
        // Saturday: the latest print is Friday's.
        (
            chrono::Utc.with_ymd_and_hms(2026, 9, 5, 16, 0, 0).unwrap(),
            "skipped: no session today (the latest SPX print is from 2026-09-04)",
        ),
        // Monday 09:30:30 New York.
        (
            chrono::Utc
                .with_ymd_and_hms(2026, 8, 31, 13, 30, 30)
                .unwrap(),
            "skipped: today's session has not reached 09:31 yet",
        ),
    ] {
        let clock: Arc<dyn wingspan_marketdata::Clock> = Arc::new(FixedClock(now));
        let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
            clock: clock.clone(),
            ..FakeTerminalConfig::default()
        })
        .await;
        let theta = ThetaData::with_clock(ThetaDataConfig::new(&fake.base_url()).unwrap(), clock);
        let report = theta.self_check().await;
        for name in ["SPX earlier today", "option quotes earlier today"] {
            let c = check(&report, name);
            assert_eq!(c.outcome, CheckOutcome::Skip, "{now}: {c:#?}");
            assert_eq!(c.detail.as_deref(), Some(reason), "{now}");
        }
    }
}

/// A failing required check shows Wingspan's sentence *and* the terminal's
/// own body and content type (error bodies are a known unknown).
#[tokio::test]
async fn a_failure_keeps_the_terminals_own_words() {
    let fake = FakeThetaTerminal::start().await;
    fake.fail(
        Endpoint::OptionSnapshotQuote,
        Failure::StatusBody(475, "Could not parse expiration 'x'".into()),
    );
    let report = client(&fake.base_url(), GreeksMode::Computed)
        .self_check()
        .await;
    let quotes = check(&report, "option quotes, SPXW");
    assert_eq!(quotes.outcome, CheckOutcome::Fail);
    assert_eq!(
        quotes.answer.as_deref(),
        Some("HTTP 475, text/plain: Could not parse expiration 'x'")
    );
}

#[tokio::test]
async fn the_queries_are_exactly_what_the_provider_sends() {
    let (fake, report) = run(FakeTerminalConfig::default()).await;
    let query = |name: &str| {
        report
            .checks
            .iter()
            .find(|c| c.name.starts_with(name))
            .map(|c| c.query.clone())
            .unwrap()
    };
    assert_eq!(query("terminal status"), "");
    assert_eq!(query("SPX live price"), "symbol=SPX&format=json");
    assert_eq!(
        query("SPX close on"),
        "symbol=SPX&start_date=20260828&end_date=20260828&format=json"
    );
    assert_eq!(query("SPXW expirations"), "symbol=SPXW&format=json");
    assert_eq!(
        query("option quotes, SPXW"),
        "symbol=SPXW&expiration=20260907&format=json"
    );
    assert_eq!(
        query("SPX at 16:00"),
        "symbol=SPX&start_date=20260828&end_date=20260828&time_of_day=16:00:00.000&format=json"
    );
    assert_eq!(
        query("contracts listed on"),
        "symbol=SPX,SPXW&date=20260828&format=json"
    );
    assert_eq!(
        query("option quotes at 12:00"),
        "symbol=SPXW&expiration=20260904&start_date=20260828&end_date=20260828&\
         time_of_day=12:00:00.000&format=json"
    );
    assert_eq!(
        query("historical greeks"),
        "symbol=SPXW&expiration=20260904&date=20260828&interval=1m&start_time=12:00:00.000&\
         end_time=12:00:00.000&format=json"
    );
    // Every check's query is what the terminal received.
    let received: Vec<String> = fake
        .requests()
        .iter()
        .map(|r| r.raw_query.clone())
        .collect();
    for check in &report.checks {
        assert!(
            received.contains(&check.query),
            "{}: {}",
            check.name,
            check.query
        );
    }
    assert!(fake.requests().iter().all(|r| r.endpoint.is_some()));
}

#[tokio::test]
async fn options_pro_passes_everything_and_compares_gamma_too() {
    let (_fake, report) = run(FakeTerminalConfig {
        options_tier: OptionsTier::Pro,
        ..FakeTerminalConfig::default()
    })
    .await;
    assert!(report.passed());
    assert_eq!(report.optional_failures(), 0);
    let gamma = report.cross_check[0]
        .rows
        .iter()
        .find(|r| r.greek == "gamma")
        .unwrap();
    assert!(gamma.thetadata.is_some(), "{gamma:?}");
    let ratio = gamma.ratio.unwrap();
    assert!((0.9..1.1).contains(&ratio), "gamma ratio {ratio}");
}

/// The point of the cross-check: the fake writes greeks in the wire's units
/// (vega per 1.00 of vol, theta per day) from the same surface Wingspan
/// prices on, so the converted numbers agree with Wingspan's own and a unit
/// slip would be a ratio of 100 or 365.
#[tokio::test]
async fn the_cross_check_converts_units_and_agrees_with_wingspan() {
    let (_fake, report) = run(FakeTerminalConfig::default()).await;
    assert_eq!(report.cross_check.len(), 2, "{report:#?}");
    assert!(report.cross_check_note.is_none());
    let call = &report.cross_check[0];
    let put = &report.cross_check[1];
    assert!(
        call.contract.starts_with("SPXW260907C"),
        "{}",
        call.contract
    );
    assert!(put.contract.starts_with("SPXW260907P"), "{}", put.contract);
    assert_eq!(call.contract[11..], put.contract[11..], "same strike");
    for side in [call, put] {
        let greeks: Vec<&str> = side.rows.iter().map(|r| r.greek).collect();
        assert_eq!(greeks, ["delta", "gamma", "theta", "vega"]);
        for row in &side.rows {
            match row.greek {
                // Options Standard: no gamma from Theta Data.
                "gamma" => {
                    assert_eq!(row.thetadata_raw, None);
                    assert_eq!(row.ratio, None);
                    assert!(row.wingspan > 0.0);
                }
                "vega" => {
                    let raw = row.thetadata_raw.unwrap();
                    assert!((raw / 100.0 - row.thetadata.unwrap()).abs() < 1e-12);
                    let ratio = row.ratio.unwrap();
                    assert!(
                        (0.99..1.01).contains(&ratio),
                        "{} vega {ratio}",
                        side.contract
                    );
                }
                "delta" => {
                    assert_eq!(row.thetadata_raw, row.thetadata);
                    let ratio = row.ratio.unwrap();
                    assert!(
                        (0.95..1.05).contains(&ratio),
                        "{} delta {ratio}",
                        side.contract
                    );
                }
                _ => {
                    assert_eq!(row.thetadata_raw, row.thetadata);
                    let ratio = row.ratio.unwrap();
                    assert!(
                        (0.8..1.25).contains(&ratio),
                        "{} theta {ratio}",
                        side.contract
                    );
                }
            }
        }
    }
    let delta =
        |side: &wingspan_marketdata::thetadata::GreeksCrossCheck| side.rows[0].thetadata.unwrap();
    assert!(delta(call) > 0.0 && delta(put) < 0.0);
}

#[tokio::test]
async fn options_value_fails_the_greeks_check_and_says_why_there_is_no_cross_check() {
    let (_fake, report) = run(FakeTerminalConfig {
        options_tier: OptionsTier::Value,
        ..FakeTerminalConfig::default()
    })
    .await;
    assert!(!report.passed());
    assert_eq!(outcome(&report, "greeks first order"), CheckOutcome::Fail);
    assert_eq!(outcome(&report, "historical greeks"), CheckOutcome::Fail);
    assert_eq!(outcome(&report, "option quotes, SPXW"), CheckOutcome::Pass);
    assert!(report.cross_check.is_empty());
    assert!(report
        .cross_check_note
        .as_deref()
        .unwrap()
        .contains("no greeks were available"));
}

#[tokio::test]
async fn an_unverified_terminal_fails_the_status_check_and_every_data_request_says_474() {
    let (_fake, report) = run(FakeTerminalConfig {
        mdds: MddsStatus::Unverified,
        ..FakeTerminalConfig::default()
    })
    .await;
    assert!(!report.passed());
    assert_eq!(report.mdds.as_deref(), Some("UNVERIFIED"));
    let status = &report.checks[0];
    assert_eq!(status.outcome, CheckOutcome::Fail);
    assert_eq!(status.status, Some(200));
    assert!(status
        .detail
        .as_deref()
        .unwrap()
        .contains("restart the Theta Terminal"));
    let spot = &report.checks[1];
    assert_eq!(spot.status, Some(474));
    assert!(spot
        .detail
        .as_deref()
        .unwrap()
        .ends_with("Theta Terminal has lost its connection to Theta Data"));
}

#[tokio::test]
async fn no_terminal_is_one_sentence_and_every_other_check_skipped() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/v3");
    let report = client(&url, GreeksMode::Computed).self_check().await;
    assert!(!report.passed());
    assert_eq!(report.mdds, None);
    assert_eq!(report.checks.len(), 40);
    assert_eq!(report.checks[0].status, None);
    assert_eq!(
        report.checks[0].detail.as_deref(),
        Some(format!("thetadata is unreachable: Theta Terminal is not running at {url}").as_str())
    );
    assert!(report.checks[1..]
        .iter()
        .all(|c| c.outcome == CheckOutcome::Skip && c.query.is_empty()));
    assert_eq!(report.required_counts(), (0, 15));
}

#[tokio::test]
async fn no_indices_subscription_still_checks_the_options_and_cross_checks_off_the_greeks() {
    let (_fake, report) = run(FakeTerminalConfig {
        indices_tier: IndicesTier::None,
        ..FakeTerminalConfig::default()
    })
    .await;
    assert!(!report.passed());
    assert_eq!(outcome(&report, "SPX live price"), CheckOutcome::Fail);
    // The session falls back to the client's clock — the same fake present.
    assert_eq!(
        outcome(&report, "option quotes, SPXW 2026-09-07"),
        CheckOutcome::Pass
    );
    assert_eq!(outcome(&report, "greeks first order"), CheckOutcome::Pass);
    // No index level: the strike is picked off the greeks rows' underlying.
    assert_eq!(report.cross_check.len(), 2, "{:?}", report.cross_check_note);
}

#[tokio::test]
async fn a_refused_comma_list_is_asked_again_for_spxw_alone() {
    let fake = FakeThetaTerminal::start().await;
    fake.fail_times(Endpoint::OptionListContractsQuote, Failure::Status(473), 1);
    let report = client(&fake.base_url(), GreeksMode::Computed)
        .self_check()
        .await;
    assert!(report.passed(), "{report:#?}");
    let listed = report
        .checks
        .iter()
        .find(|c| c.name.starts_with("contracts listed on"))
        .unwrap();
    assert_eq!(listed.query, "symbol=SPXW&date=20260828&format=json");
    assert!(listed
        .detail
        .as_deref()
        .unwrap()
        .starts_with("the terminal refused symbol=SPX,SPXW (HTTP 473)"));
    let sent: Vec<String> = fake
        .requests_to(Endpoint::OptionListContractsQuote)
        .iter()
        .map(|r| r.raw_query.clone())
        .collect();
    assert_eq!(
        sent,
        [
            "symbol=SPX,SPXW&date=20260828&format=json",
            "symbol=SPXW&date=20260828&format=json"
        ]
    );
}

/// A check is not a refresh: it asks greeks in `computed` mode too, and the
/// status and sticky tier the app reads are exactly as before.
#[tokio::test]
async fn a_check_never_changes_the_status_or_the_greeks_tier() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        options_tier: OptionsTier::Value,
        ..FakeTerminalConfig::default()
    })
    .await;
    let client = client(&fake.base_url(), GreeksMode::Computed);
    let before = client.status();
    let report = client.self_check().await;
    assert!(!report.passed());
    assert_eq!(*client.status(), *before);
    assert_eq!(client.status().greeks_tier, None);
    assert!(!fake
        .requests_to(Endpoint::OptionSnapshotGreeksFirstOrder)
        .is_empty());
}
