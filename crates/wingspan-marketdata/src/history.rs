//! The history capability: market data *as of a past instant*.
//!
//! Time travel asks a different question from the live ladder. A live
//! provider answers "what is the market now?" and its answer changes every
//! few seconds; a history provider answers "what was the market at `at`?"
//! and its answer never changes. So it is its own trait rather than an extra
//! argument on [`SpotSource`]/[`OptionQuoteSource`]: no live provider can
//! answer it (Schwab, tastytrade and Yahoo keep no option history), and a
//! provider that can (the synthetic fixture today, a ThetaData client later)
//! says so by implementing [`HistorySource`] and being registered with
//! [`ProviderRegistry::history`](crate::ProviderRegistry::history).
//!
//! [`HistoryAt`] is the bridge back: one history source with its instant
//! fixed is an ordinary spot and option source, so the whole of the fallback
//! chain — calibration pairs, missing-quote counts, chain listing and dedup —
//! works on the past unchanged.
//! [`ProviderRegistry::history_chain_at`](crate::ProviderRegistry::history_chain_at)
//! builds that chain.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use wingspan_core::contract::OptionContract;
use wingspan_core::market::{Health, OptionQuote, UnderlyingQuote};

use crate::error::Result;
use crate::source::{ChainExpiry, OptionQuoteSource, SpotSource};

/// A provider that can say what the market was at a past instant.
///
/// Every answer is stamped `as_of = at` — the quote *is* the market at that
/// instant, not a quote fetched now — which is what keeps the snapshot's age
/// and the per-quote staleness honest while travelling. An instant the
/// provider cannot serve is
/// [`MarketDataError::NoHistory`](crate::MarketDataError::NoHistory) with a
/// sentence that names what it *can* serve; the app shows that sentence and
/// stays where it was.
#[async_trait]
pub trait HistorySource: std::fmt::Debug + Send + Sync {
    /// Stable provider name, as for the live capabilities.
    fn name(&self) -> &'static str;

    /// Never does I/O, as for the live capabilities.
    fn health(&self) -> Health;

    /// The first instant this provider has data for, when it knows one.
    /// `None` means it does not say — the app then lets the user ask and
    /// relays whatever
    /// [`MarketDataError::NoHistory`](crate::MarketDataError::NoHistory)
    /// comes back.
    fn earliest(&self) -> Option<DateTime<Utc>> {
        None
    }

    /// The underlying's level at `at`, stamped `as_of = at`.
    async fn spot_at(&self, underlying: &str, at: DateTime<Utc>) -> Result<UnderlyingQuote>;

    /// As many of `contracts` as the provider has quotes for at `at`.
    async fn quotes_at(
        &self,
        contracts: &[OptionContract],
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>>;

    /// [`HistorySource::quotes_at`], told which contracts need no greeks, as
    /// [`OptionQuoteSource::quotes_for`]. Default: no difference.
    async fn quotes_at_for(
        &self,
        contracts: &[OptionContract],
        parity_only: &BTreeSet<OptionContract>,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        let _ = parity_only;
        self.quotes_at(contracts, at).await
    }

    /// The expirations that were listed (and not yet expired) at `at`.
    async fn expirations_at(&self, underlying: &str, at: DateTime<Utc>)
        -> Result<Vec<ChainExpiry>>;

    /// One expiration's quotes at `at`, with the same window semantics as
    /// [`OptionQuoteSource::chain`].
    async fn chain_at(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        window: Option<(Decimal, Decimal)>,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>>;

    /// The underlying's official close of `date`'s session — what a
    /// PM-settled leg that expired that day settled at. `Ok(None)` when the
    /// provider does not know (or `date` did not trade). Default: `None`.
    async fn close_on(&self, underlying: &str, date: NaiveDate) -> Result<Option<f64>> {
        let _ = (underlying, date);
        Ok(None)
    }
}

/// One history source with its instant fixed: an ordinary [`SpotSource`]
/// and [`OptionQuoteSource`], so a [`FallbackChain`](crate::FallbackChain)
/// built from these resolves the past exactly as it resolves the present.
///
/// `name()` and `health()` are the source's own, so a snapshot taken through
/// it says `fixture` (or, later, `thetadata`) like any other.
#[derive(Debug, Clone)]
pub struct HistoryAt {
    source: Arc<dyn HistorySource>,
    at: DateTime<Utc>,
}

impl HistoryAt {
    #[must_use]
    pub fn new(source: Arc<dyn HistorySource>, at: DateTime<Utc>) -> Self {
        Self { source, at }
    }

    /// The instant every answer is taken at.
    #[must_use]
    pub fn at(&self) -> DateTime<Utc> {
        self.at
    }
}

#[async_trait]
impl SpotSource for HistoryAt {
    fn name(&self) -> &'static str {
        self.source.name()
    }

    async fn spot(&self, underlying: &str) -> Result<UnderlyingQuote> {
        self.source.spot_at(underlying, self.at).await
    }

    fn health(&self) -> Health {
        self.source.health()
    }
}

#[async_trait]
impl OptionQuoteSource for HistoryAt {
    fn name(&self) -> &'static str {
        self.source.name()
    }

    async fn quotes(&self, contracts: &[OptionContract]) -> Result<Vec<OptionQuote>> {
        self.source.quotes_at(contracts, self.at).await
    }

    async fn quotes_for(
        &self,
        contracts: &[OptionContract],
        parity_only: &BTreeSet<OptionContract>,
    ) -> Result<Vec<OptionQuote>> {
        self.source
            .quotes_at_for(contracts, parity_only, self.at)
            .await
    }

    fn health(&self) -> Health {
        self.source.health()
    }

    async fn expirations(&self, underlying: &str) -> Result<Vec<ChainExpiry>> {
        self.source.expirations_at(underlying, self.at).await
    }

    async fn chain(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        window: Option<(Decimal, Decimal)>,
    ) -> Result<Vec<OptionQuote>> {
        self.source
            .chain_at(underlying, expiry, window, self.at)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::MarketDataError;
    use crate::FixtureSource;
    use chrono::TimeZone;

    fn ny(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        chrono_tz::America::New_York
            .with_ymd_and_hms(y, m, d, h, mi, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[tokio::test]
    async fn history_at_answers_with_its_fixed_instant_and_the_sources_name() {
        let anchor = ny(2026, 8, 31, 12, 0);
        let source: Arc<dyn HistorySource> =
            Arc::new(FixtureSource::default().with_history_anchor(anchor));
        let at = ny(2026, 8, 24, 11, 15);
        let adapter = HistoryAt::new(source.clone(), at);
        assert_eq!(adapter.at(), at);
        assert_eq!(SpotSource::name(&adapter), "fixture");
        assert_eq!(OptionQuoteSource::name(&adapter), "fixture");
        assert_eq!(SpotSource::health(&adapter), source.health());

        let spot = adapter.spot("SPX").await.unwrap();
        assert_eq!(spot, source.spot_at("SPX", at).await.unwrap());
        assert_eq!(spot.as_of, at);

        let contract = crate::testing::contract(7325, wingspan_core::contract::Right::Put);
        let quotes = adapter
            .quotes(std::slice::from_ref(&contract))
            .await
            .unwrap();
        assert_eq!(
            quotes,
            source
                .quotes_at(std::slice::from_ref(&contract), at)
                .await
                .unwrap()
        );
        assert!(quotes.iter().all(|q| q.as_of == at));

        let listed = adapter.expirations("SPX").await.unwrap();
        assert_eq!(listed, source.expirations_at("SPX", at).await.unwrap());
        let first = &listed[0];
        assert_eq!(
            adapter.chain("SPX", first, None).await.unwrap(),
            source.chain_at("SPX", first, None, at).await.unwrap()
        );
    }

    /// A history source that implements only what it must.
    #[derive(Debug)]
    struct Minimal;

    #[async_trait]
    impl HistorySource for Minimal {
        fn name(&self) -> &'static str {
            "minimal"
        }

        fn health(&self) -> Health {
            Health::Ready
        }

        async fn spot_at(&self, _underlying: &str, at: DateTime<Utc>) -> Result<UnderlyingQuote> {
            Err(MarketDataError::NoHistory {
                provider: "minimal",
                detail: format!("nothing at {at}"),
            })
        }

        async fn quotes_at(
            &self,
            _contracts: &[OptionContract],
            _at: DateTime<Utc>,
        ) -> Result<Vec<OptionQuote>> {
            Ok(Vec::new())
        }

        async fn expirations_at(
            &self,
            _underlying: &str,
            _at: DateTime<Utc>,
        ) -> Result<Vec<ChainExpiry>> {
            Ok(Vec::new())
        }

        async fn chain_at(
            &self,
            _underlying: &str,
            _expiry: &ChainExpiry,
            _window: Option<(Decimal, Decimal)>,
            _at: DateTime<Utc>,
        ) -> Result<Vec<OptionQuote>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn the_defaults_know_no_earliest_and_no_close() {
        assert_eq!(Minimal.earliest(), None);
        let date = NaiveDate::from_ymd_opt(2026, 8, 28).unwrap();
        assert_eq!(Minimal.close_on("SPX", date).await.unwrap(), None);
        let err = Minimal
            .spot_at("SPX", ny(2026, 8, 28, 12, 0))
            .await
            .unwrap_err();
        assert!(err.is_no_history());
        assert_eq!(err.provider(), "minimal");
        assert!(
            err.to_string().starts_with("minimal: no historical data: "),
            "{err}"
        );
    }
}
