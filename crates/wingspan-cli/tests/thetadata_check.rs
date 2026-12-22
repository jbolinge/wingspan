//! `wingspan-cli thetadata-check` and the Theta Data half of `doctor`, as the
//! user runs them: the real binary against the fake Theta Terminal
//! (`wingspan_marketdata::testing::thetadata`) on a real socket. There is no
//! terminal on this machine or in CI, and nothing here may depend on one —
//! every run names its terminal with `--base-url` or a throwaway config, and
//! the environment says `[thetadata] enabled = false` for anything that does
//! not.

use std::path::PathBuf;
use std::process::Stdio;

use serde_json::Value;
use wingspan_marketdata::testing::thetadata::{
    FakeTerminalConfig, FakeThetaTerminal, IndicesTier, OptionsTier,
};
use wingspan_marketdata::thetadata::Endpoint;
use wingspan_marketdata::MddsStatus;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Run the binary with a hermetic environment. `tokio::process`, not
/// `std::process`: the fake terminal is served by this very runtime, and a
/// blocked test thread could not answer the binary.
async fn run(config: Option<&std::path::Path>, args: &[&str]) -> Run {
    let scratch = wingspan_app::demo::scratch_dir();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_wingspan-cli"));
    command.current_dir(workspace_root());
    for (key, _) in std::env::vars() {
        if key.starts_with("WINGSPAN_") {
            command.env_remove(key);
        }
    }
    command
        .env("XDG_CONFIG_HOME", scratch.join("config"))
        .env("XDG_STATE_HOME", scratch.join("state"))
        .stdin(Stdio::null());
    match config {
        // A config file says for itself what Theta Data does (and an
        // environment override would outrank it).
        Some(path) => {
            command.arg("--config").arg(path);
        }
        // No config: nothing may depend on a real terminal on :25503.
        None => {
            command.env("WINGSPAN_THETADATA__ENABLED", "false");
        }
    }
    let output = command
        .args(args)
        .output()
        .await
        .expect("wingspan-cli runs");
    Run {
        code: output.status.code().expect("an exit code"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

async fn check(base_url: &str) -> Run {
    run(None, &["thetadata-check", "--base-url", base_url]).await
}

fn line_with<'a>(text: &'a str, needle: &str) -> &'a str {
    text.lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"))
}

/// The numbers of one cross-check row: `(raw, thetadata, wingspan, ratio)`.
fn cross_row(text: &str, greek: &str, contract_prefix: &str) -> (f64, f64, f64, f64) {
    let line = text
        .lines()
        .find(|l| {
            l.trim_start().starts_with(contract_prefix)
                && l.split_whitespace().nth(1) == Some(greek)
        })
        .unwrap_or_else(|| panic!("no {greek} row for {contract_prefix} in:\n{text}"));
    let numbers: Vec<f64> = line
        .split_whitespace()
        .skip(2)
        .map(|n| n.parse().unwrap_or_else(|_| panic!("{n:?} in {line:?}")))
        .collect();
    assert_eq!(numbers.len(), 4, "{line}");
    (numbers[0], numbers[1], numbers[2], numbers[3])
}

fn unused_port() -> u16 {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    socket.local_addr().expect("an address").port()
}

// ------------------------------------------------------------ the happy path

#[tokio::test(flavor = "multi_thread")]
async fn a_standard_terminal_passes_every_required_endpoint() {
    let fake = FakeThetaTerminal::start().await;
    // The URL as a person would type it: no /v3.
    let run = check(&fake.uri()).await;
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);

    let text = &run.stdout;
    // The header names when the check ran (the real clock); the dates in the
    // check names are the terminal's session (the fake's 2026-08-31).
    let first = text.lines().next().unwrap();
    assert!(
        first.starts_with(&format!(
            "Theta Data self-check against {} at ",
            fake.base_url()
        )) && first.ends_with(" New York time"),
        "{first}"
    );
    assert!(
        line_with(text, "SPX close on").ends_with("SPX close on 2026-08-28"),
        "the prior session of the fake's Monday 2026-08-31 is Friday 2026-08-28:\n{text}"
    );
    assert!(text.contains("No secrets below; safe to paste."), "{text}");

    // Every required endpoint, by name, PASS with HTTP 200.
    for name in [
        "terminal status",
        "SPX live price",
        "SPX close on",
        "SPX expirations",
        "SPXW expirations",
        "option quotes, SPXW",
        "greeks first order, SPXW",
        "SPX at 10:00 on",
        "SPX at 12:00 on",
        "SPX at 16:00 on",
        "contracts listed on",
        "option quotes at 10:00 on",
        "option quotes at 12:00 on",
        "option quotes at 16:00 on",
        "historical greeks at 12:00 on",
    ] {
        let line = line_with(text, name);
        assert!(line.starts_with("PASS  200 "), "{line}");
    }
    assert!(
        line_with(text, "terminal status").ends_with("— CONNECTED"),
        "{text}"
    );
    // The request as sent, under the answer.
    assert!(
        text.contains("      GET /index/snapshot/price?symbol=SPX&format=json"),
        "{text}"
    );
    assert!(text.contains("      GET /terminal/mdds/status\n"), "{text}");
    // A parsed sample row, not the raw body.
    assert!(text.contains("      sample: {"), "{text}");

    // Options Standard has no gamma: the optional `greeks all` fails with the
    // subscription sentence, and that is not a failed run.
    let all = line_with(text, "greeks all (Options Pro)");
    assert!(all.starts_with("FAIL  403 "), "{all}");
    assert!(
        text.contains("your Theta Data subscription does not include gamma"),
        "{text}"
    );
    let result = line_with(text, "Result:");
    assert!(result.starts_with("Result: PASS — "), "{result}");
    assert!(result.contains(" optional checks failed"), "{result}");
}

/// The point of the command: unit mistakes are visible as ratios. The fake
/// synthesizes its greeks in the wire's units from the same surface Wingspan
/// computes from, so a 100x vega or 365x theta error would show here.
#[tokio::test(flavor = "multi_thread")]
async fn the_greeks_cross_check_puts_both_sets_of_units_side_by_side() {
    let fake = FakeThetaTerminal::start().await;
    let run = check(&fake.base_url()).await;
    assert_eq!(run.code, 0, "{}", run.stdout);
    let text = &run.stdout;

    assert!(
        text.contains(
            "Greeks unit cross-check (Wingspan units: per index point, per calendar day, per \
             vol point)"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "A ratio near 100 or 0.01 on vega, or near 365 on theta, means a unit is wrong."
        ),
        "{text}"
    );
    // A call and a put, same expiry and strike.
    let rows: Vec<&str> = text
        .lines()
        .skip_while(|l| !l.starts_with("  contract"))
        .skip(1)
        .take_while(|l| l.starts_with("  SPXW"))
        .collect();
    let call = rows[0].split_whitespace().next().unwrap().to_string();
    assert!(call.contains('C'), "{rows:?}");
    let put = rows
        .iter()
        .map(|r| r.split_whitespace().next().unwrap())
        .find(|c| c.contains('P') && !c.contains('C'))
        .unwrap_or_else(|| panic!("no put in {rows:?}"))
        .to_string();

    for contract in [&call, &put] {
        // Standard: delta, theta, vega (gamma is Pro).
        for greek in ["delta", "theta", "vega"] {
            let (raw, thetadata, wingspan, ratio) = cross_row(text, greek, contract);
            assert!(raw.is_finite() && thetadata.is_finite() && wingspan.is_finite());
            // Theta Data's vega on the wire is per 1.00 of vol, Wingspan's
            // per vol point: raw / 100 = the Wingspan-unit column.
            if greek == "vega" {
                assert!((raw / 100.0 - thetadata).abs() < 1e-3, "{raw} {thetadata}");
            } else {
                assert!((raw - thetadata).abs() < 1e-3, "{greek}: {raw} {thetadata}");
            }
            // The same surface on both sides: the units agree to within the
            // fake's rounding, nowhere near 100x or 365x.
            assert!(
                (0.5..2.0).contains(&ratio),
                "{contract} {greek}: ratio {ratio} — a unit is off\n{text}"
            );
        }
    }
    // Gamma is shown for Wingspan and absent for Theta Data (no Pro).
    let gamma = text
        .lines()
        .find(|l| l.trim_start().starts_with(&call) && l.split_whitespace().nth(1) == Some("gamma"))
        .unwrap_or_else(|| panic!("no gamma row:\n{text}"));
    assert!(gamma.contains('—'), "{gamma}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_options_pro_terminal_also_gives_gamma() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        options_tier: OptionsTier::Pro,
        ..FakeTerminalConfig::default()
    })
    .await;
    let run = check(&fake.base_url()).await;
    assert_eq!(run.code, 0, "{}", run.stdout);
    let text = &run.stdout;
    assert!(
        line_with(text, "greeks all (Options Pro)").starts_with("PASS  200 "),
        "{text}"
    );
    assert!(text.contains("Result: PASS — "), "{text}");
    assert!(
        text.trim_end().ends_with("0 of 22 optional checks failed"),
        "{text}"
    );
    let contract = text
        .lines()
        .find(|l| l.starts_with("  SPXW"))
        .and_then(|l| l.split_whitespace().next())
        .expect("a cross-check row");
    let (raw, thetadata, wingspan, ratio) = cross_row(text, "gamma", contract);
    assert!((raw - thetadata).abs() < 1e-3);
    assert!(
        (0.5..2.0).contains(&ratio),
        "gamma ratio {ratio} ({wingspan})"
    );
}

// ------------------------------------------------------------- what fails

/// Options Value has no greeks at all: the required first-order check fails
/// with the 471 sentence and the run exits 1 — and the report still tells the
/// user everything else that works.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_terminal_fails_the_greeks_check_and_exits_nonzero() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        options_tier: OptionsTier::Value,
        ..FakeTerminalConfig::default()
    })
    .await;
    let run = check(&fake.base_url()).await;
    assert_eq!(run.code, 1, "{}", run.stdout);
    let text = &run.stdout;
    let line = line_with(text, "greeks first order, SPXW");
    assert!(line.starts_with("FAIL  403 "), "{line}");
    assert!(
        text.contains(
            "your Theta Data subscription does not include option greeks (Options Standard or Pro)"
        ),
        "{text}"
    );
    // The quotes still work on Value, and say so.
    assert!(
        line_with(text, "option quotes, SPXW").starts_with("PASS  200 "),
        "{text}"
    );
    assert!(
        line_with(text, "SPX live price").starts_with("PASS  200 "),
        "{text}"
    );
    assert!(
        line_with(text, "Result:").starts_with("Result: FAIL — "),
        "{text}"
    );
    // No greeks to compare: the section says why instead of inventing zeros.
    assert!(
        text.contains("Greeks unit cross-check: not run — "),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_indices_subscription_fails_the_spot_and_skips_what_needs_it() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        indices_tier: IndicesTier::None,
        ..FakeTerminalConfig::default()
    })
    .await;
    let run = check(&fake.base_url()).await;
    assert_eq!(run.code, 1, "{}", run.stdout);
    let text = &run.stdout;
    let spot = line_with(text, "SPX live price");
    assert!(spot.starts_with("FAIL  403 "), "{spot}");
    assert!(
        text.contains("does not include real-time index data (Indices Standard or Pro)"),
        "{text}"
    );
}

/// A terminal that is not running is one sentence per request and exit 1 —
/// never a hang (the connect timeout is two seconds) and never a panic.
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_that_is_down_fails_with_the_not_running_sentence() {
    let url = format!("http://127.0.0.1:{}/v3", unused_port());
    let started = std::time::Instant::now();
    let run = check(&url).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    assert_eq!(run.code, 1, "{}\n{}", run.stdout, run.stderr);
    let text = &run.stdout;
    assert!(
        text.contains(&format!("Theta Terminal is not running at {url}")),
        "{text}"
    );
    let status = line_with(text, "terminal status");
    assert!(
        status.starts_with("FAIL    —"),
        "no HTTP status without an answer: {status}"
    );
    assert!(
        !text.contains("PASS "),
        "nothing can pass with no terminal:\n{text}"
    );
    assert!(
        line_with(text, "Result:").starts_with("Result: FAIL — 0 of "),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_that_lost_its_login_fails_the_status_check() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        mdds: MddsStatus::Unverified,
        ..FakeTerminalConfig::default()
    })
    .await;
    let run = check(&fake.base_url()).await;
    assert_eq!(run.code, 1, "{}", run.stdout);
    let line = line_with(&run.stdout, "terminal status");
    assert!(line.starts_with("FAIL"), "{line}");
    assert!(line.ends_with("UNVERIFIED"), "{line}");
}

// ---------------------------------------------------------------- the flags

#[tokio::test(flavor = "multi_thread")]
async fn json_prints_the_report_and_nothing_else() {
    let fake = FakeThetaTerminal::start().await;
    let run = run(
        None,
        &["thetadata-check", "--json", "--base-url", &fake.base_url()],
    )
    .await;
    assert_eq!(run.code, 0, "{}", run.stderr);
    let report: Value = serde_json::from_str(&run.stdout)
        .unwrap_or_else(|e| panic!("stdout is not just JSON ({e}):\n{}", run.stdout));
    assert_eq!(report["base_url"], fake.base_url());
    assert_eq!(report["mdds"], "CONNECTED");
    let checks = report["checks"].as_array().expect("checks");
    assert!(checks.len() >= 15, "{}", checks.len());
    assert!(checks.iter().all(|c| c["outcome"].is_string()));
    assert!(checks.iter().any(|c| c["outcome"] == "PASS"));
    assert_eq!(
        report["cross_check"].as_array().expect("cross_check").len(),
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn json_keeps_the_exit_code() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        options_tier: OptionsTier::Value,
        ..FakeTerminalConfig::default()
    })
    .await;
    let run = run(
        None,
        &["thetadata-check", "--json", "--base-url", &fake.base_url()],
    )
    .await;
    assert_eq!(run.code, 1);
    assert!(
        serde_json::from_str::<Value>(&run.stdout).is_ok(),
        "{}",
        run.stdout
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_url_that_is_not_usable_exits_two_before_asking_anything() {
    for (bad, reason) in [
        (
            "ftp://127.0.0.1:25503",
            "it must start with http:// or https://",
        ),
        ("", "it is empty"),
        (
            "http://127.0.0.1:25503/v3/terminal/shutdown",
            "no path other than /v3",
        ),
        ("http://user:pw@127.0.0.1:25503", "user name or password"),
    ] {
        let run = check(bad).await;
        assert_eq!(run.code, 2, "{bad:?}: {}", run.stdout);
        assert!(
            run.stderr
                .contains("wingspan-cli: [thetadata] base_url is not usable: "),
            "{bad:?}: {}",
            run.stderr
        );
        assert!(run.stderr.contains(reason), "{bad:?}: {}", run.stderr);
        assert!(run.stdout.is_empty(), "{bad:?}: {}", run.stdout);
    }
}

/// Without `--base-url` the config's `[thetadata] base_url` is used — and a
/// config that disables Theta Data does not stop the check, it only says so.
#[tokio::test(flavor = "multi_thread")]
async fn the_config_names_the_terminal_and_a_disabled_provider_is_noted() {
    let fake = FakeThetaTerminal::start().await;
    let scratch = wingspan_app::demo::scratch_dir();
    let config = scratch.join("thetadata-check.toml");
    std::fs::write(
        &config,
        format!(
            "[market]\nstate_dir = {:?}\n\n[thetadata]\nenabled = false\nbase_url = {:?}\n",
            scratch.join("state").to_string_lossy(),
            fake.base_url()
        ),
    )
    .unwrap();

    let run = run(Some(&config), &["thetadata-check"]).await;
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout
            .contains(&format!("against {} at ", fake.base_url())),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("[thetadata] enabled = false, so the app is not using Theta Data"),
        "{}",
        run.stdout
    );
}

// ------------------------------------------------------------ what it asks

/// The check uses the same closed set of paths the app does: nothing it sends
/// can be `/terminal/shutdown`, a v2 path or anything unlisted, and every data
/// request asks for JSON.
#[tokio::test(flavor = "multi_thread")]
async fn the_check_only_asks_for_read_endpoints_and_always_as_json() {
    let fake = FakeThetaTerminal::start().await;
    let run = check(&fake.base_url()).await;
    assert_eq!(run.code, 0, "{}", run.stdout);

    let requests = fake.requests();
    assert!(!requests.is_empty());
    for request in &requests {
        assert!(
            request.endpoint.is_some(),
            "an unlisted request: {}",
            request.path
        );
        assert!(!request.path.contains("shutdown"), "{}", request.path);
        assert!(!request.path.starts_with("/v2"), "{}", request.path);
        if request.endpoint != Some(Endpoint::MddsStatus) {
            assert!(
                request.raw_query.ends_with("format=json"),
                "{}?{}",
                request.path,
                request.raw_query
            );
        }
    }
    // Every endpoint the provider can send is asked at least once — but the
    // one the self-check has no line for yet: a stock's last trade, which the
    // provider falls back to when its quote is unusable.
    for endpoint in Endpoint::ALL {
        if endpoint == Endpoint::StockSnapshotOhlc {
            continue;
        }
        assert!(
            requests.iter().any(|r| r.endpoint == Some(endpoint)),
            "{endpoint:?} was never asked"
        );
    }
    // The index at 10:00, 12:00, 16:00 and 09:30 on the previous day and
    // before Indices Pro's first date; the options at the same three times,
    // under the AM root, at 09:30, before Options Standard's first date, and
    // once more for the single-contract timing check.
    // (Today's-session checks are skipped here: the CLI runs on the real
    // clock while the fake's latest print is from its own frozen Monday.)
    assert_eq!(fake.requests_to(Endpoint::IndexAtTimePrice).len(), 5);
    assert_eq!(fake.requests_to(Endpoint::OptionAtTimeQuote).len(), 7);
    assert!(
        line_with(&run.stdout, "SPX earlier today").starts_with("SKIP"),
        "{}",
        run.stdout
    );
    // The SPX (AM) root is asked live and at a past minute, as for a leg.
    assert!(fake
        .requests_to(Endpoint::OptionSnapshotQuote)
        .iter()
        .any(|r| r.raw_query.starts_with("symbol=SPX&")));
    assert!(fake
        .requests_to(Endpoint::OptionAtTimeQuote)
        .iter()
        .any(|r| r.raw_query.starts_with("symbol=SPX&")));
}

// ------------------------------------------------------------------ doctor

fn doctor_config(base_url: &str, enabled: bool) -> PathBuf {
    let scratch = wingspan_app::demo::scratch_dir();
    let path = scratch.join(format!("doctor-{}.toml", rand_suffix()));
    std::fs::write(
        &path,
        format!(
            "[trades]\ncsv_path = {csv:?}\n\n[market]\nstate_dir = {state:?}\n\n\
             [yfinance]\nenabled = false\n\n[thetadata]\nenabled = {enabled}\n\
             base_url = {base_url:?}\n",
            csv = workspace_root()
                .join("fixtures/trades/legs.csv")
                .to_string_lossy(),
            state = scratch.join("state").to_string_lossy(),
        ),
    )
    .unwrap();
    path
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// The lines under one `doctor` heading, up to the next blank line.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = text
        .find(&format!("\n{heading}\n"))
        .unwrap_or_else(|| panic!("no {heading} section:\n{text}"))
        + 1;
    let rest = &text[start..];
    &rest[..rest.find("\n\n").unwrap_or(rest.len())]
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_prints_the_theta_data_section_without_touching_the_terminal() {
    let fake = FakeThetaTerminal::start().await;
    let config = doctor_config(&fake.base_url(), true);
    let run = run(Some(&config), &["doctor"]).await;
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);

    let theta = section(&run.stdout, "Theta Data");
    assert!(
        line_with(theta, "base URL").contains(&fake.base_url()),
        "{theta}"
    );
    assert!(
        line_with(theta, "greeks").contains("computed by Wingspan"),
        "{theta}"
    );
    assert!(
        line_with(theta, "terminal").contains("not checked"),
        "{theta}"
    );
    assert!(
        line_with(theta, "spot ladder").contains("position 1 of"),
        "{theta}"
    );
    assert!(
        line_with(theta, "option ladder").contains("position 1 of"),
        "{theta}"
    );
    assert!(
        line_with(theta, "time travel").contains("Theta Data is the history source"),
        "{theta}"
    );
    // Without --probe the terminal is never contacted.
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_probe_reaches_the_terminal_and_reports_the_subscriptions() {
    let fake = FakeThetaTerminal::start().await;
    let config = doctor_config(&fake.base_url(), true);
    let run = run(Some(&config), &["doctor", "--probe"]).await;
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);

    let theta = section(&run.stdout, "Theta Data");
    assert!(
        line_with(theta, "terminal").contains("MDDS CONNECTED"),
        "{theta}"
    );
    assert!(
        line_with(theta, "index data").contains("real-time SPX index data"),
        "{theta}"
    );
    assert!(
        line_with(theta, "greeks data").contains("Options Standard"),
        "{theta}"
    );
    assert!(!fake.requests().is_empty());
    assert!(fake.requests().iter().all(|r| r.endpoint.is_some()));
}

/// A default-on provider whose terminal is not running is a warning, not a
/// broken install: `doctor` must not exit non-zero for every Schwab-only user.
#[tokio::test(flavor = "multi_thread")]
async fn doctor_probe_with_no_terminal_warns_and_does_not_fail() {
    let url = format!("http://127.0.0.1:{}/v3", unused_port());
    let config = doctor_config(&url, true);
    let run = run(Some(&config), &["doctor", "--probe"]).await;
    let theta = section(&run.stdout, "Theta Data");
    let terminal = line_with(theta, "terminal");
    assert!(terminal.contains("[warn]"), "{terminal}");
    assert!(
        terminal.contains("Theta Terminal is not running at"),
        "{terminal}"
    );
    assert!(!theta.contains("[fail]"), "{theta}");
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_says_when_theta_data_is_off() {
    let config = doctor_config("http://127.0.0.1:25503/v3", false);
    let run = run(Some(&config), &["doctor"]).await;
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
    let theta = section(&run.stdout, "Theta Data");
    assert!(
        theta.contains("not enabled ([thetadata] enabled = false)"),
        "{theta}"
    );
}
