//! GMGN CLI response types.
//!
//! Every struct maps to `--raw` JSON output of a `gmgn-cli` sub-command.
//! We deserialize more fields than we strictly consume today so downstream
//! code can grow without revisiting every parser. Dead-code warnings are
//! silenced accordingly.

#![allow(dead_code)]

use serde::{Deserialize, Serialize};

/// Response wrapper shared by every gmgn-cli `--raw` output.
#[derive(Debug, Deserialize)]
pub struct CliEnvelope<T> {
    pub code: Option<i64>,
    pub msg: Option<String>,
    pub data: T,
}

/// A single smart-money trade record from `gmgn-cli track smartmoney --raw`
/// or `gmgn-cli track kol --raw` (same shape).
///
/// Upstream endpoints: `GET /v1/user/smartmoney`, `GET /v1/user/kol`.
#[derive(Debug, Clone, Deserialize)]
pub struct SmartMoneyTrade {
    pub transaction_hash: String,
    pub maker: String,
    pub side: Side,
    pub base_address: String,
    #[serde(default)]
    pub base_token: TokenMeta,
    #[serde(default)]
    pub amount_usd: f64,
    #[serde(default)]
    pub price_usd: f64,
    /// Ratio of current price vs price at trade time.
    /// `> 1.0` = trade aged well; `< 1.0` = underwater.
    #[serde(default = "default_one")]
    pub price_change: f64,
    /// For kol/smartmoney routes: `0` = position opened / added, `1` = position closed / reduced.
    #[serde(default)]
    pub is_open_or_close: i64,
    pub timestamp: i64,
    #[serde(default)]
    pub maker_info: MakerInfo,
}

fn default_one() -> f64 {
    1.0
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

/// Distinguishes whether a cached trade came from the smart-money or KOL feed.
/// Used by [`crate::cluster`] to apply different score weights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeSource {
    SmartMoney,
    Kol,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TokenMeta {
    #[serde(default)]
    pub symbol: String,
    #[serde(default)]
    pub launchpad: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MakerInfo {
    #[serde(default)]
    pub twitter_username: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Smart-money / KOL page response.
#[derive(Debug, Deserialize)]
pub struct SmartMoneyPage {
    #[serde(default)]
    pub list: Vec<SmartMoneyTrade>,
}

/// `gmgn-cli token security --raw` top-level response.
#[derive(Debug, Deserialize, Default)]
pub struct TokenSecurity {
    #[serde(default)]
    pub address: String,
    /// `"yes"` / `"no"` on EVM chains. Empty on SOL (concept doesn't apply).
    #[serde(default)]
    pub is_honeypot: String,
    /// 0.0–1.0 rug-pull risk score.
    #[serde(default)]
    pub rug_ratio: f64,
    /// Fraction of supply held by top-10 holders.
    #[serde(default)]
    pub top_10_holder_rate: f64,
    /// Fraction of volume from launch-bundled buys.
    #[serde(default)]
    pub bundler_rate: f64,
    /// Coordinated fake volume flag.
    #[serde(default)]
    pub is_wash_trading: bool,
    /// 1 = mint authority renounced (SOL only).
    #[serde(default)]
    pub renounced_mint: i64,
    /// 1 = freeze authority renounced (SOL only).
    #[serde(default)]
    pub renounced_freeze_account: i64,
}

/// `gmgn-cli token info --raw` top-level response.
///
/// We capture just the slice we read in sizing / dev-history checks.
#[derive(Debug, Deserialize, Default)]
pub struct TokenInfo {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub symbol: String,
    #[serde(default)]
    pub price: f64,
    #[serde(default)]
    pub liquidity: f64,
    #[serde(default)]
    pub holder_count: i64,
    #[serde(default)]
    pub pool: Pool,
    #[serde(default)]
    pub dev: DevInfo,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Pool {
    #[serde(default)]
    pub pool_address: String,
    #[serde(default)]
    pub exchange: String,
    #[serde(default)]
    pub liquidity: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DevInfo {
    #[serde(default)]
    pub creator_address: String,
    /// Creator holding status — `"hold"` still holding, `"sell"` exited.
    #[serde(default)]
    pub creator_token_status: String,
    /// How many tokens this creator has previously launched.
    #[serde(default)]
    pub creator_open_count: i64,
    /// `1` = token has been Community Takeover'd.
    #[serde(default)]
    pub cto_flag: i64,
    /// Optional record of creator's all-time-high prior token.
    #[serde(default)]
    pub ath_token_info: Option<DevAthToken>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DevAthToken {
    #[serde(default)]
    pub ath_token: String,
    /// All-time-high market cap of that token, as string USD.
    #[serde(default)]
    pub ath_mc: String,
    #[serde(default)]
    pub symbol: String,
}

/// `gmgn-cli swap --raw` / `gmgn-cli order get --raw` response.
#[derive(Debug, Deserialize)]
pub struct OrderResponse {
    #[serde(default)]
    pub order_id: String,
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub error_code: String,
    #[serde(default)]
    pub error_status: String,
    #[serde(default)]
    pub strategy_order_id: String,
}

/// Condition-order sub-order definition for `--condition-orders`.
#[derive(Debug, Clone, Serialize)]
pub struct ConditionOrder {
    pub order_type: &'static str,
    pub side: &'static str,
    pub price_scale: String,
    pub sell_ratio: String,
}

/// One candle from `gmgn-cli market kline --raw`.
#[derive(Debug, Clone, Deserialize)]
pub struct KlineCandle {
    /// Candle open time — Unix timestamp in **milliseconds**.
    pub time: i64,
    pub open: String,
    pub close: String,
    pub high: String,
    pub low: String,
    #[serde(default)]
    pub volume: String,
    #[serde(default)]
    pub amount: String,
}

impl KlineCandle {
    pub fn close_f(&self) -> f64 {
        self.close.parse().unwrap_or(0.0)
    }
    pub fn high_f(&self) -> f64 {
        self.high.parse().unwrap_or(0.0)
    }
    pub fn low_f(&self) -> f64 {
        self.low.parse().unwrap_or(0.0)
    }
    pub fn open_f(&self) -> f64 {
        self.open.parse().unwrap_or(0.0)
    }
    pub fn time_sec(&self) -> i64 {
        self.time / 1000
    }
}

#[derive(Debug, Deserialize)]
pub struct KlinePage {
    #[serde(default)]
    pub list: Vec<KlineCandle>,
}
