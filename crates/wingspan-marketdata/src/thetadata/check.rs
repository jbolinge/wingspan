//! `wingspan-cli thetadata-check` — stub, replaced by marketdata-history.
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{Endpoint, ThetaData};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CheckOutcome {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EndpointCheck {
    pub name: String,
    pub endpoint: Endpoint,
    pub query: String,
    pub required: bool,
    pub outcome: CheckOutcome,
    pub status: Option<u16>,
    pub elapsed_ms: u64,
    pub rows: usize,
    pub sample: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GreekComparison {
    pub greek: &'static str,
    pub thetadata_raw: Option<f64>,
    pub thetadata: Option<f64>,
    pub wingspan: f64,
    pub ratio: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GreeksCrossCheck {
    pub contract: String,
    pub quoted_at: DateTime<Utc>,
    pub rows: Vec<GreekComparison>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SelfCheckReport {
    pub base_url: String,
    pub started_at: DateTime<Utc>,
    pub mdds: Option<String>,
    pub checks: Vec<EndpointCheck>,
    pub cross_check: Vec<GreeksCrossCheck>,
    pub cross_check_note: Option<String>,
}

impl SelfCheckReport {
    /// Every required check is Pass.
    pub fn passed(&self) -> bool {
        self.checks
            .iter()
            .filter(|c| c.required)
            .all(|c| c.outcome == CheckOutcome::Pass)
    }

    pub fn required_counts(&self) -> (usize, usize) {
        let required = self.checks.iter().filter(|c| c.required);
        let total = required.clone().count();
        let passed = required.filter(|c| c.outcome == CheckOutcome::Pass).count();
        (passed, total)
    }

    pub fn optional_failures(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| !c.required && c.outcome == CheckOutcome::Fail)
            .count()
    }
}

impl ThetaData {
    pub async fn self_check(&self) -> SelfCheckReport {
        SelfCheckReport {
            base_url: self.config().base_url.clone(),
            started_at: self.clock().now(),
            mdds: None,
            checks: Vec::new(),
            cross_check: Vec::new(),
            cross_check_note: Some("not implemented yet".to_string()),
        }
    }
}
