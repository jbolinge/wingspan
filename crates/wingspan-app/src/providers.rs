//! Turning `[thetadata]`, `[schwab]`, `[tastytrade]`, `[yfinance]` and
//! `[market]` into a live fallback chain — and, when `[thetadata]` is
//! enabled, a history ladder for time travel.
//!
//! Three rules shape this module:
//!
//! * **A provider that cannot run is still a rung.** If Schwab has no token
//!   path configured we register a source that fails with exactly that
//!   sentence rather than dropping the name, so the status pill can say
//!   `DELAYED · yfinance (Schwab: no token_path configured)` instead of
//!   silently pretending Schwab was never asked for.
//! * **The statement source is reloadable.** Its vols come from the newest
//!   account statement, which changes whenever the trades folder does — so the
//!   chain holds a stable handle whose contents the reload swaps.
//! * **A configured ladder is never rewritten.** Theta Data leads the default
//!   ladders, but an existing `wingspan.toml` that spells out `[market]
//!   spot_sources`/`option_sources` keeps its order; when it leaves
//!   `thetadata` out while `[thetadata]` is enabled, a note says so and names
//!   the lines to add ([`thetadata_ladder_note`]).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arc_swap::{ArcSwap, ArcSwapOption};
use async_trait::async_trait;
use rust_decimal::Decimal;
use wingspan_core::contract::OptionContract;
use wingspan_core::market::{Health, OptionQuote, UnderlyingQuote};
use wingspan_core::statement::Statement;
use wingspan_marketdata::error::{MarketDataError, Result as MarketResult};
use wingspan_marketdata::source::{ChainExpiry, OptionQuoteSource, SpotSource};
use wingspan_marketdata::{
    provider, CachedSnapshot, Clock, FixtureConfig, FixtureSource, HistorySource, ProviderRegistry,
    Schwab, SchwabConfig, StatementIv, Tastytrade, TastytradeConfig, ThetaData, ThetaDataConfig,
    YFinance, YFinanceConfig,
};
use wingspan_pricing::PricingParams;

use crate::closes::{self, Closes};
use crate::config::Config;

/// The reason the `thetadata` rung gives when `[thetadata] enabled = false`.
pub const THETADATA_DISABLED: &str = "disabled by [thetadata] enabled = false";

/// A provider that is configured but cannot run, and says why.
///
/// This is what keeps `[market] spot_sources = ["schwab", …]` honest on a
/// laptop with no token: the rung is present, it fails, and its reason lands
/// on the snapshot's `degraded` list.
#[derive(Debug)]
pub struct UnavailableSource {
    name: &'static str,
    reason: String,
}

impl UnavailableSource {
    #[must_use]
    pub fn new(name: &'static str, reason: impl Into<String>) -> Self {
        Self {
            name,
            reason: reason.into(),
        }
    }

    fn error(&self) -> MarketDataError {
        MarketDataError::NotConfigured {
            provider: self.name,
            reason: self.reason.clone(),
        }
    }
}

#[async_trait]
impl SpotSource for UnavailableSource {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn spot(&self, _underlying: &str) -> MarketResult<UnderlyingQuote> {
        Err(self.error())
    }

    fn health(&self) -> Health {
        Health::Unavailable(self.reason.clone())
    }
}

#[async_trait]
impl OptionQuoteSource for UnavailableSource {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn quotes(&self, _contracts: &[OptionContract]) -> MarketResult<Vec<OptionQuote>> {
        Err(self.error())
    }

    fn health(&self) -> Health {
        Health::Unavailable(self.reason.clone())
    }

    // Every rung that stands in for a live provider could list a chain once
    // configured, so the chain calls fail with the same "not configured"
    // reason as everything else. Inheriting the `Unsupported` default would
    // tell the Model tab "schwab: cannot list option chains" — true of the
    // cache, false of Schwab, and no hint that a token path is the fix.
    async fn expirations(&self, _underlying: &str) -> MarketResult<Vec<ChainExpiry>> {
        Err(self.error())
    }

    async fn chain(
        &self,
        _underlying: &str,
        _expiry: &ChainExpiry,
        _window: Option<(Decimal, Decimal)>,
    ) -> MarketResult<Vec<OptionQuote>> {
        Err(self.error())
    }
}

/// The `statement` rung, swappable in place.
///
/// The surface is solved from the newest statement's `Mark` column against the
/// index level that day, so both inputs change on reload — but the chain the
/// [`MarketService`](wingspan_marketdata::MarketService) holds must not. This
/// wrapper is that stable handle.
#[derive(Debug)]
pub struct ReloadableStatementIv {
    inner: ArcSwapOption<StatementIv>,
    reason: ArcSwap<String>,
}

impl Default for ReloadableStatementIv {
    fn default() -> Self {
        Self {
            inner: ArcSwapOption::empty(),
            reason: ArcSwap::from_pointee("no account statement has been read yet".to_string()),
        }
    }
}

impl ReloadableStatementIv {
    /// Solve a new surface from `statement` at `spot`; `None` clears it.
    ///
    /// Returns the sentence describing the outcome, which is also what the
    /// health reports.
    pub fn refresh(
        &self,
        statement: Option<&Statement>,
        spot: Option<f64>,
        params: &PricingParams,
        clock: &Arc<dyn Clock>,
    ) -> String {
        let outcome = match (statement, spot) {
            (None, _) => Err("no account statement to take marks from".to_string()),
            // Refusing is the point: substituting today's level here would
            // solve every vol at the wrong moneyness and then hand the same
            // number back to `observe_spot`, so sticky-strike repricing would
            // return the statement's own marks and the index move would vanish.
            (Some(statement), None) => Err(closes::no_level_reason(statement.as_of)),
            (Some(statement), Some(spot)) => StatementIv::from_statement(statement, spot, params)
                .map(|iv| iv.with_clock(clock.clone()))
                .map_err(|e| e.to_string()),
        };
        match outcome {
            Ok(iv) => {
                let reason = iv.reason();
                self.inner.store(Some(Arc::new(iv)));
                self.reason.store(Arc::new(reason.clone()));
                reason
            }
            Err(reason) => {
                self.inner.store(None);
                self.reason.store(Arc::new(reason.clone()));
                reason
            }
        }
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.inner.load().is_some()
    }

    /// The index level the current surface was solved against — the statement
    /// day's close, never today's.
    #[must_use]
    pub fn calibration_spot(&self) -> Option<f64> {
        self.inner.load_full().map(|iv| iv.calibration_spot())
    }

    #[must_use]
    pub fn reason(&self) -> String {
        (*self.reason.load_full()).clone()
    }
}

#[async_trait]
impl OptionQuoteSource for ReloadableStatementIv {
    fn name(&self) -> &'static str {
        provider::STATEMENT
    }

    async fn quotes(&self, contracts: &[OptionContract]) -> MarketResult<Vec<OptionQuote>> {
        let Some(inner) = self.inner.load_full() else {
            return Err(MarketDataError::NotConfigured {
                provider: provider::STATEMENT,
                reason: self.reason(),
            });
        };
        inner.quotes(contracts).await
    }

    fn health(&self) -> Health {
        match self.inner.load_full() {
            Some(inner) => OptionQuoteSource::health(&*inner),
            None => Health::Unavailable(self.reason()),
        }
    }

    fn observe_spot(&self, spot: &UnderlyingQuote) {
        if let Some(inner) = self.inner.load_full() {
            inner.observe_spot(spot);
        }
    }
}

/// Everything the app needs to keep talking to the providers after start-up.
pub struct Providers {
    pub registry: ProviderRegistry,
    pub spot_order: Vec<String>,
    pub option_order: Vec<String>,
    /// Present only when `[schwab] token_path` is set — `wingspan-cli doctor`
    /// and the Diagnostics card probe it directly.
    pub schwab: Option<Arc<Schwab>>,
    /// Present only when `[tastytrade] enabled` and both required credentials
    /// resolved — the Diagnostics card and `settings_read` read its status
    /// directly. There is deliberately no probe: see [`Tastytrade::status`].
    pub tastytrade: Option<Arc<Tastytrade>>,
    /// Present iff `[thetadata] enabled` (and its `base_url` normalizes) —
    /// Diagnostics, `settings_read` and the CLI read its status (no I/O) or
    /// probe it (explicitly).
    pub thetadata: Option<Arc<ThetaData>>,
    pub statement: Arc<ReloadableStatementIv>,
    pub cache: Arc<CachedSnapshot>,
    /// Closes we have seen, per underlying and session — the statement rung's
    /// only honest source for "that day's spot".
    pub closes: Arc<Closes>,
    /// The sources of historical market data, in the order they are also
    /// registered on `registry` (its history ladder). Kept here as well
    /// because time travel asks them directly for what the ladder cannot:
    /// an expired leg's settlement close ([`HistorySource::close_on`]).
    /// The fixture in the demo wiring; Theta Data when `[thetadata]` is
    /// enabled; otherwise empty — the date selection is disabled.
    pub history: Vec<Arc<dyn HistorySource>>,
    /// Configuration problems worth printing at start-up, each tagged with
    /// the provider that filed it.
    ///
    /// The tag is what lets `diagnostics` put a sentence in the row it
    /// belongs to: an untagged list made "Schwab has no credentials" and
    /// "tastytrade is not configured" interchangeable, and the first one in
    /// the list was printed under both headings. The UI's flat notes list
    /// drops the tag again.
    pub notes: Vec<(&'static str, String)>,
}

impl Providers {
    /// The first note `provider` filed, if any.
    ///
    /// Both renderers of a "credentials" row read this rather than picking a
    /// note out of the list by position or by prefix, so neither can print
    /// another provider's sentence.
    #[must_use]
    pub fn note_for(&self, provider: &str) -> Option<&str> {
        self.notes
            .iter()
            .find(|(name, _)| *name == provider)
            .map(|(_, note)| note.as_str())
    }
}

impl std::fmt::Debug for Providers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Providers")
            .field("spot_order", &self.spot_order)
            .field("option_order", &self.option_order)
            .field("schwab", &self.schwab.is_some())
            .field("tastytrade", &self.tastytrade.is_some())
            .field("thetadata", &self.thetadata.is_some())
            .field("notes", &self.notes)
            .finish_non_exhaustive()
    }
}

/// Build the provider set for `--demo`: one deterministic synthetic surface,
/// and nothing that can reach the network. [`demo_with`] with one clock for
/// both roles.
#[must_use]
pub fn demo(clock: &Arc<dyn Clock>, state_dir: &Path) -> Providers {
    demo_with(clock, clock, state_dir, DemoPrices::default())
}

/// What the demo's synthetic market lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DemoPrices {
    /// SPX, XSP on its own quotes, and the made-up stock ACME.
    #[default]
    Full,
    /// SPX alone: a provider with no XSP data, so every XSP number is the
    /// SPXW ÷ 10 fallback. For tests of that path.
    SpxOnly,
    /// [`DemoPrices::SpxOnly`] with no history provider either: a close the
    /// app did not record stays unknown, and there is no time travel.
    SpxOnlyNoHistory,
}

/// The demo provider set with its two clocks told apart.
///
/// `valuation` is the clock everything that *values* reads — the app's
/// travel clock, pinned to the selected instant while travelling — and
/// `base` is the present it travels away from. The fixture is registered
/// twice over: as the live spot/option rung, and as the **history source**
/// (the only one there is today), its synthetic history anchored at the
/// base clock's now so the past meets the live fixture exactly at the
/// present.
#[must_use]
pub fn demo_with(
    base: &Arc<dyn Clock>,
    valuation: &Arc<dyn Clock>,
    state_dir: &Path,
    prices: DemoPrices,
) -> Providers {
    let mut registry = ProviderRegistry::new();
    // One source for both roles: the history methods never read the
    // source's own clock, they are told the instant.
    let source = match prices {
        DemoPrices::Full => FixtureSource::demo(),
        DemoPrices::SpxOnly | DemoPrices::SpxOnlyNoHistory => {
            FixtureSource::new(FixtureConfig::default())
        }
    };
    let fixture = Arc::new(
        source
            .with_clock(valuation.clone())
            .with_history_anchor(base.now()),
    );
    registry.both(fixture.clone());
    let mut history: Vec<Arc<dyn HistorySource>> = Vec::new();
    if prices != DemoPrices::SpxOnlyNoHistory {
        registry.history(fixture.clone());
        history.push(fixture);
    }
    let clock = valuation;
    Providers {
        registry,
        spot_order: vec![provider::FIXTURE.to_string()],
        option_order: vec![provider::FIXTURE.to_string()],
        schwab: None,
        tastytrade: None,
        // Demo prices are the fixture's alone: nothing here reaches a
        // terminal, whatever `[thetadata]` says.
        thetadata: None,
        statement: Arc::new(ReloadableStatementIv::default()),
        cache: Arc::new(CachedSnapshot::open(state_dir).with_clock(clock.clone())),
        closes: Arc::new(Closes::open(state_dir)),
        history,
        notes: vec![(
            provider::FIXTURE,
            "demo mode: prices are synthetic, not market data".to_string(),
        )],
    }
}

/// Build the provider set from config, with no credentials of our own.
///
/// Never fails: a provider that cannot be constructed becomes an
/// [`UnavailableSource`] carrying the reason, which is strictly more useful
/// than an absent rung.
#[must_use]
pub fn build(config: &Config, clock: &Arc<dyn Clock>) -> Providers {
    build_with(config, clock, &BTreeMap::new())
}

/// The same, plus credentials the caller parsed for itself.
///
/// `secrets` is the desktop's parsed `[schwab]` and `[tastytrade]`
/// `env_file`s, merged. The CLI exports those files into the environment
/// instead and passes an empty map; the desktop must not, so the values
/// travel as values. The **real environment still wins** either way, so
/// nothing about the CLI's behaviour moves.
#[must_use]
pub fn build_with(
    config: &Config,
    clock: &Arc<dyn Clock>,
    secrets: &BTreeMap<String, String>,
) -> Providers {
    build_with_clocks(config, clock, clock, secrets)
}

/// [`build_with`] with its two clocks told apart, as [`demo_with`] does.
///
/// The network clients (Theta Data, Schwab, tastytrade, yfinance) get
/// `base`, the present: their token expiries, request budgets, cooldowns and
/// "which market date is today" are facts about real time and must never
/// move because the trader is looking at a past date — a history request is
/// always told its instant. The cache rung gets `valuation`, like everything
/// else that values. Theta Data, when enabled, is also the history source
/// (registered on the registry's history ladder and pushed on
/// [`Providers::history`]), which is what enables time travel on a real
/// configuration; with it disabled there is none and the date bar says so.
#[must_use]
pub fn build_with_clocks(
    config: &Config,
    base: &Arc<dyn Clock>,
    valuation: &Arc<dyn Clock>,
    secrets: &BTreeMap<String, String>,
) -> Providers {
    let clock = base;
    let state_dir = config.market.resolved_state_dir();
    let mut registry = ProviderRegistry::new();
    let mut notes = Vec::new();
    let mut history: Vec<Arc<dyn HistorySource>> = Vec::new();

    // ---- Theta Data: first in the default hierarchy. Constructing the client
    // does no I/O; the first refresh is its first request.
    let thetadata = if config.thetadata.enabled {
        match ThetaDataConfig::new(&config.thetadata.base_url) {
            Ok(cfg) => {
                let client = Arc::new(ThetaData::with_clock(
                    cfg.with_greeks(config.thetadata.greeks),
                    clock.clone(),
                ));
                registry.both(client.clone());
                let source: Arc<dyn HistorySource> = client.clone();
                registry.history(source.clone());
                history.push(source);
                Some(client)
            }
            Err(reason) => {
                // Only reachable for a `Config` built in code: `config::load`
                // and the settings patch both refuse this URL first.
                let reason = format!("[thetadata] base_url is not usable: {reason}");
                notes.push((provider::THETADATA, reason.clone()));
                registry.both(Arc::new(UnavailableSource::new(
                    provider::THETADATA,
                    reason,
                )));
                None
            }
        }
    } else {
        registry.both(Arc::new(UnavailableSource::new(
            provider::THETADATA,
            THETADATA_DISABLED,
        )));
        None
    };
    if let Some(note) = thetadata_ladder_note(config) {
        notes.push((provider::THETADATA, note));
    }

    // ---- Schwab
    let schwab = match config.schwab.resolve_token_path() {
        Ok(None) => {
            registry.both(Arc::new(UnavailableSource::new(
                provider::SCHWAB,
                "no [schwab] token_path or token_config is configured",
            )));
            None
        }
        Err(reason) => {
            registry.both(Arc::new(UnavailableSource::new(
                provider::SCHWAB,
                reason.as_str(),
            )));
            None
        }
        Ok(Some(token_path)) => {
            // The blank filter is the same one tastytrade applies below, and
            // for the same reason: a variable that is set but empty is a
            // half-finished env file, not a credential. Without it we send
            // `Authorization: Basic <base64(":")>` to the token endpoint and
            // show the user Schwab's rejection instead of the name of the
            // variable they still have to fill in. It sits *after* the
            // `or_else` on purpose — a blank real variable stops the lookup,
            // because the real environment always wins.
            let credential = |name: &str| {
                std::env::var(name)
                    .ok()
                    .or_else(|| secrets.get(name).cloned())
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| MarketDataError::NotConfigured {
                        provider: provider::SCHWAB,
                        reason: format!("${name} is not set"),
                    })
            };
            match credential(&config.schwab.app_key_env)
                .and_then(|key| Ok((key, credential(&config.schwab.app_secret_env)?)))
            {
                Ok((key, secret)) => {
                    let schwab_config =
                        SchwabConfig::from_values(token_path, key, secret, config.schwab.refresh);
                    let client = Arc::new(Schwab::with_clock(schwab_config, clock.clone()));
                    registry.both(client.clone());
                    Some(client)
                }
                Err(err) => {
                    notes.push((provider::SCHWAB, err.to_string()));
                    registry.both(Arc::new(UnavailableSource::new(
                        provider::SCHWAB,
                        err.to_string(),
                    )));
                    None
                }
            }
        }
    };

    // ---- tastytrade
    //
    // No token file: the refresh token is a static string tastytrade neither
    // rotates nor expires, so there is nothing on disk to point at and
    // nothing for us to promise not to write.
    let tastytrade = if config.tastytrade.enabled {
        // A variable that is set but blank is a half-finished env file, not a
        // credential — treating it as one would send a blank client secret to
        // the token endpoint and earn a failed login we then have to cool down
        // from.
        let credential = |name: &str| {
            std::env::var(name)
                .ok()
                .or_else(|| secrets.get(name).cloned())
                .filter(|value| !value.trim().is_empty())
        };
        let secret = credential(&config.tastytrade.client_secret_env);
        let refresh = credential(&config.tastytrade.refresh_token_env);
        match (secret, refresh) {
            (Some(secret), Some(refresh)) => {
                let tt = TastytradeConfig::from_values(
                    secret,
                    refresh,
                    credential(&config.tastytrade.client_id_env),
                )
                .with_sandbox(config.tastytrade.sandbox)
                .with_api_version(config.tastytrade.api_version.clone())
                .with_delayed(config.tastytrade.delayed);
                let client = Arc::new(Tastytrade::with_clock(tt, clock.clone()));
                registry.both(client.clone());
                Some(client)
            }
            (secret, refresh) => {
                let mut missing = Vec::new();
                if secret.is_none() {
                    missing.push(format!("${}", config.tastytrade.client_secret_env));
                }
                if refresh.is_none() {
                    missing.push(format!("${}", config.tastytrade.refresh_token_env));
                }
                let verb = if missing.len() > 1 { "are" } else { "is" };
                let reason = format!("{} {verb} not set", missing.join(" and "));
                notes.push((
                    provider::TASTYTRADE,
                    format!("tastytrade is not configured: {reason}"),
                ));
                registry.both(Arc::new(UnavailableSource::new(
                    provider::TASTYTRADE,
                    reason.as_str(),
                )));
                None
            }
        }
    } else {
        registry.both(Arc::new(UnavailableSource::new(
            provider::TASTYTRADE,
            "disabled by [tastytrade] enabled = false",
        )));
        None
    };

    // ---- yfinance
    if config.yfinance.enabled {
        let mut yfinance_config = YFinanceConfig::new(&state_dir)
            .with_python(config.yfinance.resolved_python())
            // The sidecar talks to Yahoo and nothing else; both providers'
            // credentials are scrubbed from its environment by name.
            .with_credential_env_names([
                config.schwab.app_key_env.clone(),
                config.schwab.app_secret_env.clone(),
                config.tastytrade.client_id_env.clone(),
                config.tastytrade.client_secret_env.clone(),
                config.tastytrade.refresh_token_env.clone(),
            ]);
        if let Some(script) = config.yfinance.resolved_script() {
            yfinance_config = yfinance_config.with_script(script);
        }
        registry.both(Arc::new(
            YFinance::new(yfinance_config).with_clock(clock.clone()),
        ));
    } else {
        registry.both(Arc::new(UnavailableSource::new(
            provider::YFINANCE,
            "disabled by [yfinance] enabled = false",
        )));
    }

    // ---- cached snapshot (its vols are re-solved and repriced with the
    // app's own `[pricing]`, so the engine re-solving a served mark lands on
    // the cached vol)
    let cache = Arc::new(
        CachedSnapshot::open(&state_dir)
            .with_clock(valuation.clone())
            .with_pricing(config.pricing.params()),
    );
    registry.both(cache.clone());

    // ---- the index-close ledger the statement rung calibrates from
    let closes = Arc::new(Closes::open(&state_dir));

    // ---- statement marks
    let statement = Arc::new(ReloadableStatementIv::default());
    registry.options(statement.clone());

    Providers {
        registry,
        spot_order: config.market.spot_sources.clone(),
        option_order: config.market.option_sources.clone(),
        schwab,
        tastytrade,
        thetadata,
        statement,
        cache,
        closes,
        history,
        notes,
    }
}

/// The boot / Diagnostics note for an enabled Theta Data that a configured
/// `[market]` ladder leaves out, or `None`.
///
/// The default ladders lead with `thetadata`, so this only ever fires for a
/// `wingspan.toml` that spells its own order out — which is never rewritten
/// silently. The sentence names the line(s) to add, built from the
/// configured list with `thetadata` put first.
#[must_use]
pub fn thetadata_ladder_note(config: &Config) -> Option<String> {
    if !config.thetadata.enabled {
        return None;
    }
    let missing: Vec<(&str, &[String])> = [
        ("spot_sources", config.market.spot_sources.as_slice()),
        ("option_sources", config.market.option_sources.as_slice()),
    ]
    .into_iter()
    .filter(|(_, list)| !list.iter().any(|name| name == provider::THETADATA))
    .collect();
    if missing.is_empty() {
        return None;
    }
    let which = missing
        .iter()
        .map(|(key, _)| *key)
        .collect::<Vec<_>>()
        .join(" and ");
    let verb = if missing.len() > 1 { "do" } else { "does" };
    let lines = missing
        .iter()
        .map(|(key, list)| {
            let names = std::iter::once(provider::THETADATA)
                .chain(list.iter().map(String::as_str))
                .map(|name| format!("{name:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{key} = [{names}]")
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(format!(
        "[thetadata] is enabled, but [market] {which} in wingspan.toml {verb} not name it, so \
         live prices never come from Theta Data (it is still the time-travel source). To use \
         it first, set: {lines}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use wingspan_marketdata::clock::FixedClock;

    fn clock() -> Arc<dyn Clock> {
        Arc::new(FixedClock(
            Utc.with_ymd_and_hms(2026, 8, 31, 16, 0, 0).unwrap(),
        ))
    }

    fn latest_fixture_statement() -> Statement {
        let path = crate::demo::fixtures_root()
            .join("Daily Trade Statement")
            .join("2026-08-28-AccountStatement.csv");
        wingspan_core::statement::parse(&path).expect("the fixture statement parses")
    }

    #[tokio::test]
    async fn an_unconfigured_provider_still_answers_with_its_reason() {
        let source = UnavailableSource::new(provider::SCHWAB, "no token");
        let err = SpotSource::spot(&source, "SPX").await.unwrap_err();
        assert!(err.to_string().contains("no token"), "{err}");
        assert_eq!(
            SpotSource::health(&source),
            Health::Unavailable("no token".into())
        );
    }

    /// The Model tab names the missing configuration, not a missing
    /// capability: an unconfigured live provider is "not configured" on the
    /// chain calls too, and never `Unsupported` (which the ladder reads as
    /// "this kind of source can never do it").
    #[tokio::test]
    async fn an_unconfigured_provider_explains_itself_on_the_chain_calls_too() {
        let source = UnavailableSource::new(provider::SCHWAB, "no token");
        let err = source.expirations("SPX").await.unwrap_err();
        assert!(!err.is_unsupported(), "{err}");
        assert!(err.to_string().contains("no token"), "{err}");

        let expiry = ChainExpiry {
            expiry: chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
            root: "SPX".into(),
            settlement: wingspan_core::contract::Settlement::Am,
            kind: wingspan_marketdata::source::ExpiryKind::Monthly,
        };
        let err = source.chain("SPX", &expiry, None).await.unwrap_err();
        assert!(!err.is_unsupported(), "{err}");
        assert!(err.to_string().contains("no token"), "{err}");
    }

    #[tokio::test]
    async fn an_empty_statement_rung_is_a_reason_not_a_hole() {
        let source = ReloadableStatementIv::default();
        assert!(!source.is_ready());
        let err = source.quotes(&[]).await.unwrap_err();
        assert!(err.to_string().contains("no account statement"), "{err}");
    }

    #[test]
    fn a_book_with_no_spot_leaves_the_statement_rung_explained() {
        let source = ReloadableStatementIv::default();
        let reason = source.refresh(None, None, &PricingParams::default(), &clock());
        assert!(reason.contains("no account statement"), "{reason}");
        assert!(!source.is_ready());
        assert!(source.calibration_spot().is_none());
    }

    /// The critical one: with a statement but no level *for its own date*, the
    /// rung must go dark and say so. Falling back on today's spot would solve
    /// every vol at the wrong moneyness and, because the chain hands the same
    /// spot to `observe_spot`, hand the statement's marks straight back.
    #[test]
    fn a_statement_with_no_level_for_its_own_date_refuses_rather_than_guessing() {
        let statement = latest_fixture_statement();
        let source = ReloadableStatementIv::default();
        let reason = source.refresh(Some(&statement), None, &PricingParams::default(), &clock());
        assert!(reason.contains("2026-08-28"), "{reason}");
        assert!(reason.contains("no index level"), "{reason}");
        assert!(!source.is_ready());
    }

    /// The regression `state.rs` used to carry: calibration spot and observed
    /// spot come apart, and the statement's marks must move with the index
    /// rather than only decay. A 200-point rally has to reprice a long put by
    /// far more than three days of theta.
    #[tokio::test]
    async fn an_index_move_since_the_statement_shows_up_in_the_marks() {
        use rust_decimal::Decimal;
        use rust_decimal_macros::dec;
        use wingspan_core::contract::Right;

        fn quote(level: Decimal) -> UnderlyingQuote {
            UnderlyingQuote {
                symbol: "SPX".into(),
                last: level,
                change: None,
                as_of: Utc::now(),
            }
        }

        let statement = latest_fixture_statement();
        let source = ReloadableStatementIv::default();
        source.refresh(
            Some(&statement),
            Some(7800.0),
            &PricingParams::default(),
            &clock(),
        );
        assert_eq!(source.calibration_spot(), Some(7800.0));

        let position = statement
            .option_positions
            .iter()
            .find(|p| p.contract.right == Right::Put && p.contract.strike == dec!(7325))
            .expect("the FEB-27 7325 put is on the statement");
        let contract = position.contract.clone();
        let mark = position.mark.unwrap();

        // Told the index is still where it was, only three days of decay have
        // happened, so the mark comes back essentially unchanged.
        source.observe_spot(&quote(dec!(7800)));
        let flat = source
            .quotes(std::slice::from_ref(&contract))
            .await
            .unwrap()[0]
            .mark
            .unwrap();
        assert!(
            (flat - mark).abs() < dec!(10),
            "decay alone should barely move it: {mark} -> {flat}"
        );

        // Now the index is 200 points higher than it was on statement day. A
        // long put has to give up far more than decay.
        source.observe_spot(&quote(dec!(8000)));
        let rallied = source
            .quotes(std::slice::from_ref(&contract))
            .await
            .unwrap()[0]
            .mark
            .unwrap();
        assert!(
            rallied < flat - dec!(30),
            "a 200-point rally must reprice the put: {flat} -> {rallied}"
        );
    }

    #[test]
    fn demo_mode_registers_only_the_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let providers = demo(&clock(), dir.path());
        assert_eq!(providers.spot_order, ["fixture"]);
        assert_eq!(providers.registry.spot_names(), ["fixture"]);
        assert!(providers.schwab.is_none());
    }

    /// The desktop hands the parsed `[schwab] env_file` straight to the
    /// builder rather than exporting it, so the rung has to come up from
    /// values alone.
    #[test]
    fn credentials_can_come_from_values_rather_than_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.schwab.token_path = Some(dir.path().join("token.json"));

        let secrets: BTreeMap<String, String> = [
            (config.schwab.app_key_env.clone(), "key".to_string()),
            (config.schwab.app_secret_env.clone(), "secret".to_string()),
        ]
        .into_iter()
        .collect();
        let providers = build_with(&config, &clock(), &secrets);
        assert!(providers.schwab.is_some());
        assert!(providers.notes.is_empty(), "{:?}", providers.notes);

        // Without them — and with nothing in the real environment — the rung
        // is present and says exactly which variable is missing.
        if std::env::var_os(&config.schwab.app_key_env).is_none() {
            let providers = build(&config, &clock());
            assert!(providers.schwab.is_none());
            let note = providers
                .note_for(provider::SCHWAB)
                .expect("the missing variable is filed under schwab");
            assert!(
                note.contains(&format!("${} is not set", config.schwab.app_key_env)),
                "{note}"
            );
        }
    }

    /// The Schwab twin of `a_blank_tastytrade_variable_counts_as_unset`.
    ///
    /// A half-finished `secrets.env` with `SCHWAB_APP_KEY=` used to build a
    /// client with an empty key, which turns the actionable "$… is not set"
    /// note into whatever 4xx the token endpoint answers with — on every
    /// refresh tick. Both variables are covered: the arm short-circuits on
    /// the first failure, so a blank *secret* behind a good key has to fail
    /// too.
    #[test]
    fn a_blank_schwab_variable_counts_as_unset() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.schwab.token_path = Some(dir.path().join("token.json"));
        // Names no real environment can be carrying.
        config.schwab.app_key_env = "WINGSPAN_TEST_SCHWAB_KEY_BLANK".to_string();
        config.schwab.app_secret_env = "WINGSPAN_TEST_SCHWAB_SECRET_BLANK".to_string();

        for (key, secret, blank) in [
            ("   ", "secret", "WINGSPAN_TEST_SCHWAB_KEY_BLANK"),
            ("key", "", "WINGSPAN_TEST_SCHWAB_SECRET_BLANK"),
        ] {
            let secrets: BTreeMap<String, String> = [
                (config.schwab.app_key_env.clone(), key.to_string()),
                (config.schwab.app_secret_env.clone(), secret.to_string()),
            ]
            .into_iter()
            .collect();
            let providers = build_with(&config, &clock(), &secrets);
            assert!(
                providers.schwab.is_none(),
                "a blank {blank} built a client anyway"
            );
            let note = providers
                .note_for(provider::SCHWAB)
                .expect("a blank value is not a credential");
            assert!(note.contains(&format!("${blank} is not set")), "{note}");
        }
    }

    /// Off by default, but never a hole: an install that names `tastytrade`
    /// in `[market]` without enabling it must see the reason on the pill
    /// rather than a rung that silently vanished.
    #[test]
    fn a_disabled_tastytrade_is_still_a_rung_that_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        assert!(!config.tastytrade.enabled);

        let providers = build(&config, &clock());
        assert!(providers.tastytrade.is_none());
        assert!(providers.registry.spot_names().contains(&"tastytrade"));
        assert!(providers.registry.option_names().contains(&"tastytrade"));
        // A provider nobody asked for must not put a warning on an existing
        // install's Diagnostics card.
        assert!(
            !providers
                .notes
                .iter()
                .any(|(_, note)| note.contains("tastytrade")),
            "{:?}",
            providers.notes
        );
    }

    #[test]
    fn tastytrade_without_credentials_names_the_variables_that_are_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.tastytrade.enabled = true;
        // Names no real environment can be carrying.
        config.tastytrade.client_secret_env = "WINGSPAN_TEST_TT_SECRET_UNSET".to_string();
        config.tastytrade.refresh_token_env = "WINGSPAN_TEST_TT_REFRESH_UNSET".to_string();

        let providers = build(&config, &clock());
        assert!(providers.tastytrade.is_none());
        let note = providers
            .note_for(provider::TASTYTRADE)
            .expect("an enabled but unconfigured provider says so");
        assert!(note.contains("$WINGSPAN_TEST_TT_SECRET_UNSET"), "{note}");
        assert!(note.contains("$WINGSPAN_TEST_TT_REFRESH_UNSET"), "{note}");
        assert!(note.contains("are not set"), "{note}");
    }

    /// The desktop hands the parsed `env_file`s straight to the builder
    /// rather than exporting them, so the rung has to come up from values
    /// alone — and a variable that is set but blank is a half-finished file,
    /// not a credential to send to the token endpoint.
    #[test]
    fn tastytrade_credentials_can_come_from_values_rather_than_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.tastytrade.enabled = true;
        config.tastytrade.client_secret_env = "WINGSPAN_TEST_TT_SECRET_VALUES".to_string();
        config.tastytrade.refresh_token_env = "WINGSPAN_TEST_TT_REFRESH_VALUES".to_string();
        config.tastytrade.client_id_env = "WINGSPAN_TEST_TT_CLIENT_ID_VALUES".to_string();

        let secrets: BTreeMap<String, String> = [
            (config.tastytrade.client_secret_env.clone(), "s".to_string()),
            (config.tastytrade.refresh_token_env.clone(), "r".to_string()),
        ]
        .into_iter()
        .collect();
        let providers = build_with(&config, &clock(), &secrets);
        let client = providers.tastytrade.expect("both credentials resolved");
        let status = client.status();
        assert!(!status.client_id_configured, "no client id was supplied");
        assert!(providers.notes.is_empty(), "{:?}", providers.notes);
        // Never a probe: constructing the client must not have reached the
        // network, so nothing has been authorized yet.
        assert!(!status.authorized);
    }

    #[test]
    fn a_blank_tastytrade_variable_counts_as_unset() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.tastytrade.enabled = true;
        config.tastytrade.client_secret_env = "WINGSPAN_TEST_TT_SECRET_BLANK".to_string();
        config.tastytrade.refresh_token_env = "WINGSPAN_TEST_TT_REFRESH_BLANK".to_string();

        let secrets: BTreeMap<String, String> = [
            (
                config.tastytrade.client_secret_env.clone(),
                "   ".to_string(),
            ),
            (config.tastytrade.refresh_token_env.clone(), "r".to_string()),
        ]
        .into_iter()
        .collect();
        let providers = build_with(&config, &clock(), &secrets);
        assert!(providers.tastytrade.is_none());
        let note = providers
            .note_for(provider::TASTYTRADE)
            .expect("a blank value is not a credential");
        assert!(note.contains("$WINGSPAN_TEST_TT_SECRET_BLANK"), "{note}");
        // Only the blank one is named, and the sentence stays singular.
        assert!(!note.contains("$WINGSPAN_TEST_TT_REFRESH_BLANK"), "{note}");
        assert!(note.ends_with("is not set"), "{note}");
    }

    /// tastytrade is not in the default chain, so leading the ladder is one
    /// line in `[market] spot_sources` — this is that line working.
    #[test]
    fn tastytrade_can_lead_the_ladder() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.market.spot_sources = vec![
            "tastytrade".to_string(),
            "schwab".to_string(),
            "cache".to_string(),
        ];
        let providers = build(&config, &clock());
        assert_eq!(
            providers.spot_order,
            ["tastytrade".to_string(), "schwab".into(), "cache".into()]
        );
        let chain = providers
            .registry
            .chain(&providers.spot_order, &providers.option_order);
        assert!(chain.unknown().is_empty(), "{:?}", chain.unknown());
    }

    fn health_of(providers: &Providers, name: &str) -> Health {
        let order = vec![name.to_string()];
        providers
            .registry
            .chain(&order, &order)
            .provider_health()
            .into_iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("no {name} row"))
            .health
    }

    /// Enabled by default: a client on both ladders and the only history
    /// source. Building it reaches nothing (the first refresh does).
    #[test]
    fn thetadata_is_built_first_and_registered_for_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        let providers = build(&config, &clock());
        assert!(providers.thetadata.is_some());
        assert_eq!(providers.spot_order[0], provider::THETADATA);
        assert_eq!(providers.option_order[0], provider::THETADATA);
        assert!(providers
            .registry
            .spot_names()
            .contains(&provider::THETADATA));
        assert!(providers
            .registry
            .option_names()
            .contains(&provider::THETADATA));
        assert_eq!(providers.registry.history_names(), [provider::THETADATA]);
        assert_eq!(providers.history.len(), 1);
        assert!(
            providers.note_for(provider::THETADATA).is_none(),
            "{:?}",
            providers.notes
        );
    }

    /// Disabled: still a rung that says why, no history, no note.
    #[test]
    fn a_disabled_thetadata_is_a_rung_that_says_why_and_no_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.thetadata.enabled = false;
        let providers = build(&config, &clock());
        assert!(providers.thetadata.is_none());
        assert!(providers.registry.history_names().is_empty());
        assert!(providers.history.is_empty());
        assert_eq!(
            health_of(&providers, provider::THETADATA),
            Health::Unavailable(THETADATA_DISABLED.to_string())
        );
        assert!(providers.note_for(provider::THETADATA).is_none());
    }

    /// A `Config` built in code can carry a URL `config::load` would refuse:
    /// the rung is unavailable with the reason, and the reason is a note.
    #[test]
    fn an_unusable_base_url_is_an_unavailable_rung_and_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        config.thetadata.base_url = "ftp://127.0.0.1:25503/v3".to_string();
        let providers = build(&config, &clock());
        assert!(providers.thetadata.is_none());
        assert!(providers.registry.history_names().is_empty());
        let note = providers.note_for(provider::THETADATA).expect("a note");
        assert!(
            note.starts_with("[thetadata] base_url is not usable: "),
            "{note}"
        );
        assert_eq!(
            health_of(&providers, provider::THETADATA),
            Health::Unavailable(note.to_string())
        );
    }

    /// The note names exactly the lists that leave Theta Data out, with the
    /// line to paste; a list that names it is fine, and a disabled provider
    /// has nothing to say.
    #[test]
    fn the_ladder_note_names_the_lists_that_leave_thetadata_out() {
        let mut config = Config::default();
        assert_eq!(thetadata_ladder_note(&config), None);

        config.market.option_sources = vec!["schwab".into(), "cache".into()];
        assert_eq!(
            thetadata_ladder_note(&config).as_deref(),
            Some(
                "[thetadata] is enabled, but [market] option_sources in wingspan.toml does \
                 not name it, so live prices never come from Theta Data (it is still the \
                 time-travel source). To use it first, set: \
                 option_sources = [\"thetadata\", \"schwab\", \"cache\"]"
            )
        );

        config.market.spot_sources = vec![];
        assert_eq!(
            thetadata_ladder_note(&config).as_deref(),
            Some(
                "[thetadata] is enabled, but [market] spot_sources and option_sources in \
                 wingspan.toml do not name it, so live prices never come from Theta Data (it \
                 is still the time-travel source). To use it first, set: spot_sources = [\"thetadata\"]; option_sources = [\"thetadata\", \
                 \"schwab\", \"cache\"]"
            )
        );

        // The order is never rewritten: the configured ladder is the ladder.
        let dir = tempfile::tempdir().unwrap();
        config.market.state_dir = Some(dir.path().to_path_buf());
        let providers = build(&config, &clock());
        assert!(providers.spot_order.is_empty());
        assert_eq!(providers.option_order, ["schwab", "cache"]);
        assert_eq!(
            providers.note_for(provider::THETADATA),
            thetadata_ladder_note(&config).as_deref()
        );

        config.thetadata.enabled = false;
        assert_eq!(thetadata_ladder_note(&config), None);
    }

    #[test]
    fn demo_mode_has_no_thetadata() {
        let dir = tempfile::tempdir().unwrap();
        let providers = demo(&clock(), dir.path());
        assert!(providers.thetadata.is_none());
        assert!(providers.note_for(provider::THETADATA).is_none());
    }

    #[test]
    fn without_a_token_path_schwab_is_registered_as_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.market.state_dir = Some(dir.path().to_path_buf());
        let providers = build(&config, &clock());
        assert!(providers.schwab.is_none());
        assert!(providers.registry.spot_names().contains(&"schwab"));
        assert!(providers.registry.option_names().contains(&"statement"));
        assert!(providers.closes.for_underlying("SPX").is_empty());
    }
}
