//! Buy executor: translates a cluster signal into a `gmgn-cli swap` call
//! with a take-profit / stop-loss ladder. Sizes are capped by pool liquidity
//! and bonused when the developer has a prior all-time-high winner.

use anyhow::Result;
use tracing::{info, warn};

use crate::cluster::ClusterSignal;
use crate::config::{Config, ConditionConfig};
use crate::gmgn;
use crate::types::{ConditionOrder, OrderResponse, Pool, TokenInfo};

pub struct TradePlan {
    pub signal: ClusterSignal,
    pub amount_smallest: u64,
    pub multiplier: f64,
    pub liquidity_cap_applied: bool,
    pub dev_bonus_applied: bool,
    pub conditions: Vec<ConditionOrder>,
}

/// Build a plan using score-bucketed sizing plus optional dev bonus and
/// liquidity cap. `token_info` is optional — when absent the liquidity cap is skipped.
pub fn build_plan(
    cfg: &Config,
    signal: ClusterSignal,
    token_info: Option<&TokenInfo>,
) -> TradePlan {
    let mut multiplier = cfg.multiplier_for(signal.score);

    // Dev bonus — only if we have token_info and a prior ATH winner is recorded.
    let dev_bonus_applied = token_info
        .map(crate::security::dev_has_prior_winner)
        .unwrap_or(false);
    if dev_bonus_applied {
        multiplier *= cfg.trade.dev_winner_bonus;
    }

    let raw_amount = ((cfg.trade.base_amount as f64) * multiplier).round() as u64;

    // Liquidity cap — respect `max_liquidity_impact` relative to the pool USD depth.
    let (amount_smallest, liquidity_cap_applied) = match token_info.map(|i| &i.pool) {
        Some(pool) if pool.liquidity > 0.0 && cfg.trade.max_liquidity_impact > 0.0 => {
            cap_by_liquidity(raw_amount, pool, cfg)
        }
        _ => (raw_amount, false),
    };

    let conditions = build_conditions(&cfg.trade.condition_orders);
    TradePlan {
        signal,
        amount_smallest,
        multiplier,
        liquidity_cap_applied,
        dev_bonus_applied,
        conditions,
    }
}

fn cap_by_liquidity(raw: u64, pool: &Pool, cfg: &Config) -> (u64, bool) {
    let max_usd = pool.liquidity * cfg.trade.max_liquidity_impact;
    if cfg.trade.usd_per_base_unit <= 0.0 || max_usd <= 0.0 {
        return (raw, false);
    }
    let max_units = (max_usd / cfg.trade.usd_per_base_unit).floor() as u64;
    if raw <= max_units {
        (raw, false)
    } else {
        (max_units.max(1), true)
    }
}

fn build_conditions(c: &ConditionConfig) -> Vec<ConditionOrder> {
    vec![
        ConditionOrder {
            order_type: "profit_stop",
            side: "sell",
            price_scale: c.tp1_pct.to_string(),
            sell_ratio: c.tp1_sell.to_string(),
        },
        ConditionOrder {
            order_type: "profit_stop",
            side: "sell",
            price_scale: c.tp2_pct.to_string(),
            sell_ratio: c.tp2_sell.to_string(),
        },
        ConditionOrder {
            order_type: "loss_stop",
            side: "sell",
            price_scale: c.sl_pct.to_string(),
            sell_ratio: c.sl_sell.to_string(),
        },
    ]
}

pub async fn execute(cfg: &Config, plan: &TradePlan) -> Result<OrderResponse> {
    info!(
        mint = %plan.signal.base_address,
        symbol = %plan.signal.symbol,
        tier = plan.signal.tier.label(),
        score = plan.signal.score,
        wallets = plan.signal.distinct_wallets,
        amount = plan.amount_smallest,
        liquidity_capped = plan.liquidity_cap_applied,
        dev_boost = plan.dev_bonus_applied,
        "submitting buy"
    );

    let resp = gmgn::submit_buy(
        &cfg.runtime.chain,
        &cfg.trade.wallet,
        &cfg.trade.input_token,
        &plan.signal.base_address,
        plan.amount_smallest,
        cfg.trade.slippage,
        &plan.conditions,
        cfg.trade.priority_fee_sol,
        cfg.trade.tip_fee_sol,
    )
    .await?;

    if !resp.error_status.is_empty() {
        warn!(
            order_id = %resp.order_id,
            code = %resp.error_code,
            err = %resp.error_status,
            "gmgn-cli returned error on swap"
        );
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::Tier;
    use crate::config::{
        Cluster, ConditionConfig, Logging, Metrics, Runtime, Security, SizeBucket, Trade,
    };
    use crate::types::{DevAthToken, DevInfo};

    fn base_cfg() -> Config {
        Config {
            runtime: Runtime {
                chain: "sol".into(),
                poll_interval_secs: 10,
                window_secs: 300,
                fetch_limit: 100,
                dry_run: true,
                enable_kol_overlay: true,
                enable_exit_alerts: true,
            },
            cluster: Cluster {
                min_wallets: 2,
                min_score: 4.0,
                cooldown_secs: 3600,
                kol_bonus: 1.0,
                exit_min_wallets: 3,
                wallet_weight_min: 0.5,
                wallet_weight_max: 2.0,
            },
            security: Security {
                max_rug_ratio: 0.3,
                max_top10_holder_rate: 0.8,
                max_bundler_rate: 0.4,
                max_creator_open_count: 50,
            },
            trade: Trade {
                wallet: String::new(),
                input_token: "So11111111111111111111111111111111111111112".into(),
                base_amount: 10_000_000,
                size_multipliers: vec![SizeBucket {
                    min_score: 4.0,
                    multiplier: 1.0,
                }],
                condition_orders: ConditionConfig {
                    tp1_pct: 80,
                    tp1_sell: 50,
                    tp2_pct: 200,
                    tp2_sell: 100,
                    sl_pct: 40,
                    sl_sell: 100,
                },
                slippage: 0.3,
                priority_fee_sol: 0.00005,
                tip_fee_sol: 0.00005,
                max_liquidity_impact: 0.01,
                usd_per_base_unit: 1.8e-7,
                dev_winner_bonus: 1.25,
            },
            logging: Logging {
                signals_path: "signals.jsonl".into(),
                db_path: "smartsniffer.db".into(),
                telegram_bot_token: String::new(),
                telegram_chat_id: String::new(),
            },
            metrics: Metrics { port: 0 },
        }
    }

    fn mock_signal(score: f64) -> ClusterSignal {
        ClusterSignal {
            base_address: "MINT".into(),
            symbol: "MEME".into(),
            launchpad: "Pump.fun".into(),
            distinct_wallets: 2,
            score,
            tier: Tier::Medium,
            latest_ts: 0,
            wallets: vec!["wA".into(), "wB".into()],
            kol_joined: false,
        }
    }

    #[test]
    fn liquidity_cap_triggers_on_thin_pool() {
        let cfg = base_cfg();
        // Pool liquidity $100 × 1% = $1 max. At 1.8e-7 USD/lamport = ~5.5M lamports.
        let info = TokenInfo {
            pool: Pool {
                pool_address: "P".into(),
                exchange: "pump_amm".into(),
                liquidity: 100.0,
            },
            ..Default::default()
        };
        let plan = build_plan(&cfg, mock_signal(4.0), Some(&info));
        assert!(plan.liquidity_cap_applied);
        assert!(plan.amount_smallest < cfg.trade.base_amount);
    }

    #[test]
    fn liquidity_cap_noop_on_deep_pool() {
        let cfg = base_cfg();
        let info = TokenInfo {
            pool: Pool {
                pool_address: "P".into(),
                exchange: "pump_amm".into(),
                liquidity: 10_000_000.0,
            },
            ..Default::default()
        };
        let plan = build_plan(&cfg, mock_signal(4.0), Some(&info));
        assert!(!plan.liquidity_cap_applied);
        assert_eq!(plan.amount_smallest, cfg.trade.base_amount);
    }

    #[test]
    fn dev_winner_bonus_multiplies_size() {
        let cfg = base_cfg();
        let info = TokenInfo {
            pool: Pool {
                pool_address: "P".into(),
                exchange: "pump_amm".into(),
                liquidity: 10_000_000.0,
            },
            dev: DevInfo {
                ath_token_info: Some(DevAthToken {
                    ath_token: "PRIOR".into(),
                    ath_mc: "1000000".into(),
                    symbol: "WIN".into(),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let plan = build_plan(&cfg, mock_signal(4.0), Some(&info));
        assert!(plan.dev_bonus_applied);
        assert!((plan.multiplier - 1.25).abs() < 1e-9);
        assert_eq!(plan.amount_smallest, 12_500_000);
    }
}
