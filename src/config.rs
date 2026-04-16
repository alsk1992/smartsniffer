//! TOML configuration loading.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub runtime: Runtime,
    pub cluster: Cluster,
    pub security: Security,
    pub trade: Trade,
    pub logging: Logging,
    #[serde(default)]
    pub metrics: Metrics,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Runtime {
    pub chain: String,
    pub poll_interval_secs: u64,
    pub window_secs: i64,
    pub fetch_limit: u32,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    /// Enable parallel polling of `/v1/user/kol`.
    #[serde(default = "default_true")]
    pub enable_kol_overlay: bool,
    /// Enable exit-cluster alerts when ≥N smart money wallets close the same mint.
    #[serde(default = "default_true")]
    pub enable_exit_alerts: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct Cluster {
    pub min_wallets: usize,
    pub min_score: f64,
    pub cooldown_secs: i64,
    /// Additional score contributed per KOL wallet that opens the same mint.
    #[serde(default = "default_kol_bonus")]
    pub kol_bonus: f64,
    /// Exit cluster fires at ≥ this many smart-money closes within window.
    #[serde(default = "default_exit_wallets")]
    pub exit_min_wallets: usize,
    /// Wallet weight clamp — track-record EMA is multiplied into wallet score,
    /// clamped to `[weight_min, weight_max]`. `1.0, 1.0` disables weighting.
    #[serde(default = "default_weight_min")]
    pub wallet_weight_min: f64,
    #[serde(default = "default_weight_max")]
    pub wallet_weight_max: f64,
}

fn default_kol_bonus() -> f64 {
    1.0
}
fn default_exit_wallets() -> usize {
    3
}
fn default_weight_min() -> f64 {
    0.5
}
fn default_weight_max() -> f64 {
    2.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct Security {
    pub max_rug_ratio: f64,
    pub max_top10_holder_rate: f64,
    pub max_bundler_rate: f64,
    /// Reject if creator has launched more than N prior tokens (serial-launcher heuristic).
    /// Set to 0 to disable.
    #[serde(default = "default_creator_launches")]
    pub max_creator_open_count: i64,
}

fn default_creator_launches() -> i64 {
    50
}

#[derive(Debug, Clone, Deserialize)]
pub struct Trade {
    #[serde(default)]
    pub wallet: String,
    pub input_token: String,
    pub base_amount: u64,
    pub size_multipliers: Vec<SizeBucket>,
    pub condition_orders: ConditionConfig,
    pub slippage: f64,
    #[serde(default = "default_priority_fee")]
    pub priority_fee_sol: f64,
    #[serde(default = "default_tip_fee")]
    pub tip_fee_sol: f64,
    /// Hard cap on buy size as a fraction of pool liquidity.
    /// e.g. 0.01 = never spend more than 1% of the pool's USD liquidity.
    #[serde(default = "default_liquidity_impact")]
    pub max_liquidity_impact: f64,
    /// USD value per base-amount unit, used to convert `base_amount` → USD
    /// for the liquidity-impact check. Defaults to $180/SOL for lamports.
    /// Override on BSC/Base where base_amount is in native wei.
    #[serde(default = "default_usd_per_unit")]
    pub usd_per_base_unit: f64,
    /// Size multiplier applied when the dev has a prior ATH winner token.
    #[serde(default = "default_dev_boost")]
    pub dev_winner_bonus: f64,
}

fn default_priority_fee() -> f64 {
    0.00005
}
fn default_tip_fee() -> f64 {
    0.00005
}
fn default_liquidity_impact() -> f64 {
    0.01
}
fn default_usd_per_unit() -> f64 {
    // 0.01 SOL = 10_000_000 lamports. At $180/SOL that's $1.80 per lamport-million,
    // so $180 / 1_000_000_000 = 1.8e-7 USD per lamport.
    1.8e-7
}
fn default_dev_boost() -> f64 {
    1.25
}

#[derive(Debug, Clone, Deserialize)]
pub struct SizeBucket {
    pub min_score: f64,
    pub multiplier: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConditionConfig {
    pub tp1_pct: u32,
    pub tp1_sell: u32,
    pub tp2_pct: u32,
    pub tp2_sell: u32,
    pub sl_pct: u32,
    pub sl_sell: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Logging {
    pub signals_path: String,
    pub db_path: String,
    #[serde(default)]
    pub telegram_bot_token: String,
    #[serde(default)]
    pub telegram_chat_id: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Metrics {
    /// 0 disables the metrics server.
    #[serde(default)]
    pub port: u16,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config {}", path.display()))?;

        // Sort size buckets ascending so resolution becomes a simple linear scan.
        // NaN min_score would be a config bug, but never panic startup on one.
        cfg.trade.size_multipliers.sort_by(|a, b| {
            a.min_score
                .partial_cmp(&b.min_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Ok(cfg)
    }

    /// Resolve the size multiplier for a given cluster score.
    /// Returns 1.0 when no bucket matches.
    pub fn multiplier_for(&self, score: f64) -> f64 {
        self.trade
            .size_multipliers
            .iter()
            .rev()
            .find(|b| score >= b.min_score)
            .map(|b| b.multiplier)
            .unwrap_or(1.0)
    }
}
