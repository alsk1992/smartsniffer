//! Polls the GMGN smart-money and KOL endpoints and feeds new trades into the
//! cluster window.
//!
//! Dedup is handled inside [`crate::cluster::ClusterWindow::ingest`] — this
//! module just owns the polling cadence and simple retry behaviour.

use std::time::Duration;

use anyhow::Result;
use tokio::time::sleep;
use tracing::{debug, warn};

use crate::gmgn;
use crate::types::SmartMoneyTrade;

pub struct Scanner {
    chain: String,
    fetch_limit: u32,
    poll_interval: Duration,
}

impl Scanner {
    pub fn new(chain: impl Into<String>, fetch_limit: u32, poll_interval_secs: u64) -> Self {
        Self {
            chain: chain.into(),
            fetch_limit,
            poll_interval: Duration::from_secs(poll_interval_secs.max(1)),
        }
    }

    /// Fetch one page of smart-money trades.
    ///
    /// Returns an empty vec on transient errors so the main loop stays healthy.
    pub async fn poll_smart_money(&self) -> Vec<SmartMoneyTrade> {
        match gmgn::fetch_smart_money(&self.chain, self.fetch_limit).await {
            Ok(list) => {
                debug!(count = list.len(), "smart money trades received");
                list
            }
            Err(e) => {
                warn!(error = ?e, "smart money fetch failed, backing off");
                sleep(Duration::from_secs(3)).await;
                Vec::new()
            }
        }
    }

    /// Fetch one page of KOL trades.
    pub async fn poll_kol(&self) -> Vec<SmartMoneyTrade> {
        match gmgn::fetch_kol(&self.chain, self.fetch_limit).await {
            Ok(list) => {
                debug!(count = list.len(), "kol trades received");
                list
            }
            Err(e) => {
                warn!(error = ?e, "kol fetch failed, backing off");
                sleep(Duration::from_secs(3)).await;
                Vec::new()
            }
        }
    }

    pub fn interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn chain(&self) -> &str {
        &self.chain
    }
}

/// Unit convenience — reachable from `main` without opening the struct.
pub async fn health_check() -> Result<()> {
    gmgn::probe().await
}
