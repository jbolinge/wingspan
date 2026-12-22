//! `wingspan-devserver` — the dev-only HTTP binary.
//!
//! Not the product: the shipped app is the Tauri desktop build in
//! `web/src-tauri`. This exists so the SPA can be developed in a browser and
//! so `web/e2e` has a process to drive. It binds 127.0.0.1 and nothing else.

use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use chrono::NaiveDate;
use clap::{Args, Parser, Subcommand};

use wingspan_app::config::{self, Layers, Loaded};
use wingspan_app::demo::{demo_legs_csv, pin_to};
use wingspan_app::source::SourceRef;
use wingspan_app::state::{AppOptions, AppState};
use wingspan_devserver::serve;
use wingspan_marketdata::clock::system_clock;
use wingspan_marketdata::testing::thetadata::{
    FakeTerminalConfig, FakeThetaTerminal, IndicesTier, OptionsTier, StocksTier,
};
use wingspan_marketdata::MddsStatus;

/// The port `serve` listens on when `--port` is not given.
pub const DEFAULT_PORT: u16 = 8787;

#[derive(Debug, Parser)]
#[command(
    name = "wingspan-devserver",
    version,
    about = "Wingspan's dev-only HTTP server (the product is the desktop app)",
    long_about = None,
)]
struct Cli {
    /// Config file to merge last (before `WINGSPAN_*` environment overrides).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the API (and, with `embed-ui`, the SPA) on 127.0.0.1.
    Serve(ServeArgs),
    /// Dev only: serve a fake Theta Terminal on 127.0.0.1, so the app can be
    /// driven against it by hand (`[thetadata] base_url` = the URL it prints).
    FakeThetadata(FakeThetadataArgs),
}

/// The port the fake terminal listens on when `--port` is not given: next to
/// the real terminal's 25503 without ever being it.
pub const DEFAULT_FAKE_PORT: u16 = 25599;

#[derive(Debug, Args)]
struct FakeThetadataArgs {
    /// Port on 127.0.0.1 to serve on (0 picks a free one and prints it).
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_FAKE_PORT)]
    port: u16,
    /// Which Options subscription the fake terminal has.
    #[arg(long, value_name = "TIER", default_value = "standard")]
    options_tier: OptionsTier,
    /// Which Indices subscription the fake terminal has (`none` makes every
    /// index request a 471).
    #[arg(long, value_name = "TIER", default_value = "standard")]
    indices_tier: IndicesTier,
    /// Which Stocks subscription the fake terminal has (`value` prices are 15
    /// minutes late).
    #[arg(long, value_name = "TIER", default_value = "value")]
    stocks_tier: StocksTier,
    /// On Stocks Value, answer the real-time venue late instead of refusing it.
    #[arg(long)]
    delayed_nqb: bool,
    /// Refuse every request about this symbol (repeatable), e.g. `XSP`.
    #[arg(long = "refuse-symbol", value_name = "SYMBOL")]
    refused_symbols: Vec<String>,
    /// What `/v3/terminal/mdds/status` says. Anything but `connected` makes
    /// every data request a 474.
    #[arg(long, value_name = "STATUS", default_value = "connected", value_parser = parse_mdds)]
    mdds: MddsStatus,
    /// Delay every answer by this many milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 0)]
    latency_ms: u64,
}

fn parse_mdds(raw: &str) -> Result<MddsStatus, String> {
    match MddsStatus::parse(raw) {
        MddsStatus::Other(_) => {
            Err("expected connected, unverified, disconnected or error".to_string())
        }
        status => Ok(status),
    }
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// Serve the bundled, wholly synthetic demo book (`fixtures/demo`) with the
    /// synthetic price source: no network, no account data.
    #[arg(long)]
    demo: bool,
    /// Serve this Legs CSV instead of `[trades] csv_path` — or, with
    /// `--demo`, instead of the bundled demo book (how the e2e suite runs the
    /// anonymised test fixtures through the demo pin).
    #[arg(long, value_name = "CSV")]
    legs: Option<PathBuf>,
    /// Do not serve the SPA; Vite does that on :5173 and proxies `/api` here.
    #[arg(long)]
    dev: bool,
    /// Value the book on this date instead of today — DIT/DTE *and* the prices,
    /// which have to agree; `--demo` pins it to the fixtures' own date unless
    /// this says otherwise.
    #[arg(long, value_name = "YYYY-MM-DD")]
    as_of: Option<NaiveDate>,
    /// Port on 127.0.0.1 to serve on.
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_PORT)]
    port: u16,
}

/// `default_value_t` is clap's default, not Rust's: `ServeArgs::default()` —
/// which every test builds from — has to agree with the command line, or a
/// test would prove nothing about the real port.
impl Default for ServeArgs {
    fn default() -> Self {
        Self {
            demo: false,
            legs: None,
            dev: false,
            as_of: None,
            port: DEFAULT_PORT,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing();
    // The fake terminal needs no config, and a broken `wingspan.toml` is no
    // reason to refuse to start the tool you would use to debug it.
    let args = match cli.command {
        Command::FakeThetadata(args) => {
            return match fake_thetadata(args).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("wingspan-devserver: {err:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Serve(args) => args,
    };
    let loaded = match config::load(cli.config.as_deref(), Layers::all()) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("wingspan-devserver: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    match serve(loaded, args).await {
        Ok(code) => code,
        Err(err) => {
            // A failure here is a sentence, not a backtrace.
            eprintln!("wingspan-devserver: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Bind the port, start the fake terminal on it, print the one line a person
/// needs, and wait for Ctrl-C. A port in use is an error (exit 1), never a
/// silent move to another one — the URL the line prints is what the app is
/// told to use.
async fn fake_thetadata(args: FakeThetadataArgs) -> anyhow::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, args.port))
        .map_err(|err| anyhow::anyhow!("cannot listen on 127.0.0.1:{}: {err}", args.port))?;
    let config = FakeTerminalConfig {
        // The real clock: unlike the tests', this fake is for looking at.
        clock: system_clock(),
        history_anchor: None,
        options_tier: args.options_tier,
        indices_tier: args.indices_tier,
        stocks_tier: args.stocks_tier,
        delayed_nqb: args.delayed_nqb,
        refused_symbols: args.refused_symbols,
        mdds: args.mdds,
        latency: Duration::from_millis(args.latency_ms),
        ..FakeTerminalConfig::default()
    };
    let terminal = FakeThetaTerminal::start_on(listener, config).await;
    println!(
        "{}",
        fake_banner(
            &terminal.base_url(),
            args.options_tier,
            args.indices_tier,
            args.stocks_tier
        )
    );
    tokio::signal::ctrl_c().await?;
    drop(terminal);
    Ok(())
}

/// The one line the subcommand prints.
fn fake_banner(
    base_url: &str,
    options: OptionsTier,
    indices: IndicesTier,
    stocks: StocksTier,
) -> String {
    format!(
        "fake Theta Terminal on {base_url} (options {}, indices {}, stocks {}) — set [thetadata] base_url \
         to it; Ctrl-C stops it",
        options.as_str(),
        indices.as_str(),
        stocks.as_str()
    )
}

async fn serve(loaded: Loaded, args: ServeArgs) -> anyhow::Result<ExitCode> {
    let config = loaded.config;
    let (options, banner) = serve_options(&args)?;
    if let Some(banner) = banner {
        println!("{banner}");
    }
    if args.dev {
        println!(
            "--dev: this process serves /api only; run `npm run dev` in web/ and \
             browse http://localhost:5173"
        );
    }
    if !has_a_trade_source(&config, &options) {
        // Not an error: a fresh checkout has not been shown a source yet, so
        // this is the ordinary first run. Say what will happen rather than
        // refusing to start.
        println!(
            "no trades loaded: the dashboard is empty until you import a Legs sheet or CSV \
             from the status bar in the desktop app (or pass --legs <csv>, set [trades] \
             sheet_url or csv_path, or run `wingspan-devserver serve --demo`)."
        );
    }
    // `--dev` and a missing UI build are the same thing to the router.
    config.validate()?;
    let state = AppState::build(config, options).await?;
    serve::run(args.port, state).await?;
    Ok(ExitCode::SUCCESS)
}

/// The options `serve` starts the app with, and the one line `--demo` prints.
///
/// Split out of [`serve`] because the flags interact: `--demo` pins the
/// valuation day, `--as-of` outranks that pin, and both have to move the
/// pricing clock with them. Only a function that returns the options can be
/// tested on the *combination*; parsing the flags proves nothing about it.
fn serve_options(args: &ServeArgs) -> anyhow::Result<(AppOptions, Option<String>)> {
    let mut options = AppOptions {
        demo: args.demo,
        dev: args.dev,
        ..AppOptions::default()
    };
    let mut banner = None;
    if args.demo {
        // `--legs` replaces the *bundled* demo book but keeps the pin and the
        // demo wiring — this is how the e2e suite serves the anonymised
        // fixtures through the same pin a plain `--demo` uses.
        let path = match &args.legs {
            Some(legs) => absolute("--legs", legs)?,
            None => demo_legs_csv()?,
        };
        // The fixtures are a dated snapshot (see `pin_to`); an explicit
        // `--as-of` still outranks their own day, because the flag's whole
        // point is to ask "what did this look like on…".
        let as_of = args
            .as_of
            .unwrap_or_else(wingspan_app::demo::valuation_date);
        pin_to(&mut options, as_of);
        banner = Some(format!(
            "demo mode: fixtures at {}, valued as of {as_of}",
            path.display()
        ));
        options.source_override = Some(SourceRef::Csv { path });
    } else {
        if let Some(legs) = &args.legs {
            options.source_override = Some(SourceRef::Csv {
                path: absolute("--legs", legs)?,
            });
        }
        if let Some(as_of) = args.as_of {
            pin_to(&mut options, as_of);
        }
    }
    Ok((options, banner))
}

/// `--legs` as the app reports it: canonical, for the same reason as
/// `demo_legs_csv` — the SPA shows this path as the source in use, and it is
/// the same sentence the picker gives for a path it cannot open. `flag`
/// names whichever one was passed, so the error says which flag to fix.
fn absolute(flag: &str, path: &Path) -> anyhow::Result<PathBuf> {
    wingspan_app::paths::canonical(path).map_err(|msg| anyhow::anyhow!("{flag} {msg}"))
}

/// Is there a book to serve at all?
///
/// The sources `docs/CONFIG.md` lists, in any order: a configured
/// `[trades] sheet_url` or `csv_path`, the source the process was started
/// with (`--demo` or `--legs`), and whatever was chosen from the app and
/// saved to `trade_source.json`. That last one is why this is not a handful
/// of `is_none()` checks — after a source is chosen and the app restarted,
/// the record in the state directory is the *only* source, and
/// `AppState::build` boots on it happily. A saved source is trusted at face
/// value here — re-fetching a sheet or re-reading a CSV just to print a
/// banner would cost a round trip for no reason; that liveness check is
/// `AppState::build`'s job, not this one's.
fn has_a_trade_source(config: &wingspan_app::config::Config, options: &AppOptions) -> bool {
    if !config.trades.sheet_url.is_empty()
        || config.trades.resolved_csv_path().is_some()
        || options.source_override.is_some()
    {
        return true;
    }
    matches!(
        wingspan_app::saved_source::read(&config.market.resolved_state_dir()),
        Ok(Some(_))
    )
}

fn init_tracing() {
    use tracing_subscriber::{fmt, EnvFilter};

    let default = "wingspan_devserver=info,wingspan_app=info,wingspan_marketdata=info,warn";
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let _ = fmt().with_env_filter(filter).with_target(false).try_init();
}

#[cfg(test)]
mod tests {
    fn fake_args(argv: &[&str]) -> FakeThetadataArgs {
        let mut all = vec!["wingspan-devserver", "fake-thetadata"];
        all.extend_from_slice(argv);
        let Command::FakeThetadata(args) = Cli::try_parse_from(all).unwrap().command else {
            panic!("a fake-thetadata command")
        };
        args
    }

    #[test]
    fn fake_thetadata_defaults_to_a_standard_terminal_beside_the_real_port() {
        let args = fake_args(&[]);
        assert_eq!(args.port, 25599);
        assert_eq!(args.options_tier, OptionsTier::Standard);
        assert_eq!(args.indices_tier, IndicesTier::Standard);
        assert_eq!(args.stocks_tier, StocksTier::Value);
        assert!(!args.delayed_nqb);
        assert!(args.refused_symbols.is_empty());
        assert_eq!(args.mdds, MddsStatus::Connected);
        assert_eq!(args.latency_ms, 0);
    }

    #[test]
    fn fake_thetadata_takes_its_knobs() {
        let args = fake_args(&[
            "--port",
            "25600",
            "--options-tier",
            "pro",
            "--indices-tier",
            "none",
            "--stocks-tier",
            "standard",
            "--delayed-nqb",
            "--refuse-symbol",
            "XSP",
            "--mdds",
            "unverified",
            "--latency-ms",
            "250",
        ]);
        assert_eq!(args.port, 25600);
        assert_eq!(args.options_tier, OptionsTier::Pro);
        assert_eq!(args.indices_tier, IndicesTier::None);
        assert_eq!(args.stocks_tier, StocksTier::Standard);
        assert!(args.delayed_nqb);
        assert_eq!(args.refused_symbols, ["XSP"]);
        assert_eq!(args.mdds, MddsStatus::Unverified);
        assert_eq!(args.latency_ms, 250);
    }

    #[test]
    fn fake_thetadata_refuses_a_tier_it_does_not_know() {
        for bad in [
            ["--options-tier", "platinum"],
            ["--indices-tier", "gold"],
            ["--stocks-tier", "gold"],
            ["--mdds", "fine"],
        ] {
            let mut all = vec!["wingspan-devserver", "fake-thetadata"];
            all.extend_from_slice(&bad);
            assert!(Cli::try_parse_from(all).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_banner_is_the_one_line_documented() {
        assert_eq!(
            fake_banner(
                "http://127.0.0.1:25599/v3",
                OptionsTier::Standard,
                IndicesTier::Pro,
                StocksTier::Value
            ),
            "fake Theta Terminal on http://127.0.0.1:25599/v3 (options standard, indices pro, stocks \
             value) — set [thetadata] base_url to it; Ctrl-C stops it"
        );
    }

    /// A port somebody else holds is an error, not a silent move: the URL
    /// the banner prints is what the app is told to use.
    #[tokio::test]
    async fn fake_thetadata_on_a_taken_port_is_an_error() {
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let err = fake_thetadata(FakeThetadataArgs {
            port,
            ..fake_args(&[])
        })
        .await
        .expect_err("the port is in use");
        assert!(
            err.to_string().contains(&format!("127.0.0.1:{port}")),
            "{err}"
        );
    }

    use super::*;
    use clap::CommandFactory;
    use wingspan_app::demo;

    #[test]
    fn the_cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// The rot this pins: `serve --demo` used to value the fixtures at
    /// `Utc::now()`, so the demo the README and `web/e2e` run changed by
    /// itself as the calendar moved — and on 2026-09-18 BSH's near leg would
    /// have expired out of the trade entirely.
    #[tokio::test]
    async fn the_demo_is_valued_on_the_fixtures_own_day() {
        let as_of = demo::valuation_date();
        let (mut options, banner) = serve_options(&ServeArgs {
            demo: true,
            ..ServeArgs::default()
        })
        .expect("the fixtures are in the checkout");
        assert_eq!(options.valuation_date, Some(as_of));
        // The prices have to be solved on that same day, or a leg would be
        // counted as live by DTE and priced as expired by the surface.
        assert_eq!(options.clock.now().date_naive(), as_of);
        assert!(
            banner.is_some_and(|line| line.contains(&as_of.to_string())),
            "the pinned day is printed, so nobody wonders why the DTEs differ"
        );

        // And it is the day the fixtures are actually read against.
        let config = demo::demo_config(demo::scratch_dir());
        options.source_override = Some(SourceRef::Csv {
            path: demo::fixtures_root().join("legs.csv"),
        });
        let state = AppState::build(config, options)
            .await
            .expect("the fixture book builds");
        assert_eq!(state.valuation_date(), as_of);
        assert_eq!(state.book().book.open_trades().count(), 6);
    }

    /// What `--demo` serves is the made-up book, not the anonymised account
    /// data: the strangle and the condor, nothing from `fixtures/trades`.
    #[tokio::test]
    async fn the_demo_serves_the_synthetic_book() {
        let (options, banner) = serve_options(&ServeArgs {
            demo: true,
            ..ServeArgs::default()
        })
        .expect("the demo book is in the checkout");
        assert_eq!(
            options.source_override,
            Some(SourceRef::Csv {
                path: demo::demo_book_root().join("legs.csv")
            })
        );
        assert!(banner.is_some_and(|line| line.contains("fixtures/demo")));

        let config = demo::demo_config(demo::scratch_dir());
        let state = AppState::build(config, options)
            .await
            .expect("the demo book builds");
        let mut names: Vec<_> = state
            .book()
            .book
            .open_trades()
            .map(|trade| trade.trade.name.clone())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["ACME Put Spread", "Nov Condor", "Oct Strangle", "XSP Hedge"]
        );
    }

    #[test]
    fn serve_takes_legs() {
        let csv = demo::fixtures_root()
            .join("Open Trades")
            .join("BSH July 14 2026");
        let cli = Cli::try_parse_from([
            "wingspan-devserver",
            "serve",
            "--legs",
            csv.to_str().unwrap(),
        ])
        .unwrap();
        let Command::Serve(args) = cli.command else {
            panic!("a serve command")
        };
        assert_eq!(args.legs.as_deref(), Some(csv.as_path()));

        let (options, banner) = serve_options(&args).unwrap();
        assert_eq!(
            options.source_override,
            Some(SourceRef::Csv { path: csv.clone() })
        );
        assert!(banner.is_none(), "no --demo, no banner");

        // Under --demo, --legs replaces the bundled book but keeps the pin
        // and names the CSV in the banner.
        let (options, banner) = serve_options(&ServeArgs {
            demo: true,
            legs: Some(csv.clone()),
            ..ServeArgs::default()
        })
        .unwrap();
        assert_eq!(
            options.source_override,
            Some(SourceRef::Csv { path: csv.clone() })
        );
        assert_eq!(options.valuation_date, Some(demo::valuation_date()));
        assert!(
            banner.is_some_and(|line| line.contains(&csv.display().to_string())),
            "the CSV in use is named in the banner"
        );

        let missing = ServeArgs {
            legs: Some(demo::scratch_dir().join("no-such-file.csv")),
            ..ServeArgs::default()
        };
        let err = serve_options(&missing).unwrap_err().to_string();
        assert!(err.contains("--legs"), "{err}");
    }

    #[test]
    fn serve_takes_a_port_and_defaults_to_8787() {
        let cli = Cli::try_parse_from(["wingspan-devserver", "serve", "--port", "9001"]).unwrap();
        let Command::Serve(args) = cli.command else {
            panic!("a serve command")
        };
        assert_eq!(args.port, 9001);

        let plain = Cli::try_parse_from(["wingspan-devserver", "serve"]).unwrap();
        let Command::Serve(args) = plain.command else {
            panic!("a serve command")
        };
        assert_eq!(args.port, DEFAULT_PORT);
        // The struct default is the flag default: every test that builds
        // `ServeArgs::default()` must be talking about the real port.
        assert_eq!(ServeArgs::default().port, DEFAULT_PORT);
    }

    /// A plain `serve` is valued at whatever today is — the pin is `--demo`'s
    /// and `--as-of`'s, never the default.
    #[test]
    fn a_plain_serve_is_not_pinned_to_anything() {
        let (options, banner) = serve_options(&ServeArgs::default()).unwrap();
        assert_eq!(options.valuation_date, None, "the default is `now`");
        assert!(banner.is_none());
        assert!(options.source_override.is_none());
    }

    /// `--as-of` is the escape hatch, and it outranks the demo pin.
    ///
    /// The regression: it used to set `valuation_date` alone, leaving the
    /// clock on the fixture instant — so `serve --demo --as-of 2026-12-01`
    /// measured DTE from December while the surface still priced in August,
    /// which is exactly the disagreement `pin_to` exists to prevent.
    #[test]
    fn serve_takes_an_as_of() {
        let cli = Cli::try_parse_from([
            "wingspan-devserver",
            "serve",
            "--demo",
            "--as-of",
            "2026-08-20",
        ])
        .unwrap();
        let Command::Serve(args) = cli.command else {
            panic!("a serve command")
        };
        assert!(args.demo);
        assert_eq!(args.as_of, NaiveDate::from_ymd_opt(2026, 8, 20));

        let plain = Cli::try_parse_from(["wingspan-devserver", "serve"]).unwrap();
        let Command::Serve(args) = plain.command else {
            panic!("a serve command")
        };
        assert_eq!(args.as_of, None);

        // Well past the fixture pin, and in the other daylight-saving half of
        // the year, so a clock left behind would be obvious.
        let december = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        for demo in [true, false] {
            let (options, _) = serve_options(&ServeArgs {
                demo,
                as_of: Some(december),
                ..ServeArgs::default()
            })
            .expect("the fixtures are in the checkout");
            assert_eq!(options.valuation_date, Some(december), "demo={demo}");
            assert_eq!(
                options.clock.now().date_naive(),
                december,
                "demo={demo}: the clock stayed on the day the date left behind"
            );
        }
    }
}
