//! Time travel through the Theta Terminal — stub, replaced by marketdata-history.
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use wingspan_core::contract::OptionContract;
use wingspan_core::market::{Health, OptionQuote, UnderlyingQuote};

use super::ThetaData;
use crate::error::{MarketDataError, Result};
use crate::history::HistorySource;
use crate::provider::THETADATA;
use crate::source::ChainExpiry;

fn todo() -> MarketDataError {
    MarketDataError::NoHistory {
        provider: THETADATA,
        detail: "not implemented yet".to_string(),
    }
}

#[async_trait]
impl HistorySource for ThetaData {
    fn name(&self) -> &'static str {
        THETADATA
    }
    fn health(&self) -> Health {
        self.status().health()
    }
    async fn spot_at(&self, _u: &str, _at: DateTime<Utc>) -> Result<UnderlyingQuote> {
        Err(todo())
    }
    async fn quotes_at(
        &self,
        _c: &[OptionContract],
        _at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        Err(todo())
    }
    async fn expirations_at(&self, _u: &str, _at: DateTime<Utc>) -> Result<Vec<ChainExpiry>> {
        Err(todo())
    }
    async fn chain_at(
        &self,
        _u: &str,
        _e: &ChainExpiry,
        _w: Option<(Decimal, Decimal)>,
        _at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        Err(todo())
    }
}
