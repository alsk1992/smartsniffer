//! Deterministic offline demo.
//!
//! Feeds the full pipeline — cluster → security → trade plan → JSONL — with
//! synthetic trades so reviewers can see a working end-to-end run without a
//! GMGN API key or network access.
//!
//! Invoked by `smartsniffer demo --signals demo_signals.jsonl`.

use std::path::Path;

use anyhow::{Context, Result};
use tracing::info;

use crate::cluster::{ClusterParams, ClusterWindow, WalletWeights};
use crate::config::Config;
use crate::logger::{now_iso, SignalRecord, Store};
use crate::security::{screen, Verdict};
use crate::trader::build_plan;
use crate::types::{MakerInfo, Side, SmartMoneyTrade, TokenMeta, TokenSecurity, TradeSource};

/// Run a self-contained simulation. Writes a `signals.jsonl` that reviewers
/// can `cat` to see what a live run would produce.
pub fn run(cfg: &Config, signals_path: &Path, db_path: &Path) -> Result<()> {
    info!("demo mode — generating synthetic cluster against a clean token");

    // Point the store at the caller-specified paths so the real DB isn't touched.
    let store = Store::open(db_path, signals_path).context("opening demo store")?;

    let mut window = ClusterWindow::new(cfg.runtime.window_secs);
    let now: i64 = 1_700_000_000;

    // Four smart-money wallets entering the same mint within 60s, two with 2x
    // prior track record → classifies as Strong.
    let trades = vec![
        mk_trade("h1", "wA", "DEMOMINT", now, 0, 2.4, Side::Buy, "PEPECAT"),
        mk_trade(
            "h2",
            "wB",
            "DEMOMINT",
            now + 10,
            0,
            1.6,
            Side::Buy,
            "PEPECAT",
        ),
        mk_trade(
            "h3",
            "wC",
            "DEMOMINT",
            now + 30,
            0,
            1.2,
            Side::Buy,
            "PEPECAT",
        ),
        mk_trade(
            "h4",
            "wD",
            "DEMOMINT",
            now + 55,
            0,
            1.8,
            Side::Buy,
            "PEPECAT",
        ),
    ];
    window.ingest(TradeSource::SmartMoney, trades, now + 60);

    // One KOL joins — should upgrade the tier to Very Strong.
    let kol = vec![mk_trade(
        "hK",
        "kol-alpha",
        "DEMOMINT",
        now + 40,
        0,
        1.5,
        Side::Buy,
        "PEPECAT",
    )];
    window.ingest(TradeSource::Kol, kol, now + 60);

    let mut weights = WalletWeights::new();
    weights.insert("wA".into(), 1.7);
    weights.insert("wB".into(), 1.3);

    let params = ClusterParams {
        min_wallets: cfg.cluster.min_wallets,
        min_score: cfg.cluster.min_score,
        kol_bonus: cfg.cluster.kol_bonus,
        exit_min_wallets: cfg.cluster.exit_min_wallets,
        weight_min: cfg.cluster.wallet_weight_min,
        weight_max: cfg.cluster.wallet_weight_max,
        weights: &weights,
    };

    let signals = window.buy_signals(&params);
    info!(count = signals.len(), "buy signals produced");

    for signal in signals {
        let sec = TokenSecurity {
            address: signal.base_address.clone(),
            is_honeypot: "no".into(),
            rug_ratio: 0.05,
            top_10_holder_rate: 0.22,
            bundler_rate: 0.10,
            is_wash_trading: false,
            renounced_mint: 1,
            renounced_freeze_account: 1,
        };

        match screen(&sec, None, &cfg.runtime.chain, &cfg.security) {
            Verdict::Reject { reason } => {
                let wallets = signal.wallets.clone();
                let record = SignalRecord {
                    ts: now_iso(),
                    chain: &cfg.runtime.chain,
                    mode: "reject",
                    mint: &signal.base_address,
                    symbol: &signal.symbol,
                    launchpad: &signal.launchpad,
                    score: signal.score,
                    distinct_wallets: signal.distinct_wallets,
                    multiplier: 0.0,
                    amount_smallest: 0,
                    wallets: &wallets,
                    tier: signal.tier.label(),
                    kol_joined: signal.kol_joined,
                    liquidity_capped: false,
                    dev_bonus: false,
                    reject_reason: Some(&reason),
                    order_id: None,
                    tx_hash: None,
                };
                store.append_jsonl(&record)?;
            }
            Verdict::Pass => {
                let plan = build_plan(cfg, signal, None);
                let wallets = plan.signal.wallets.clone();
                let record = SignalRecord {
                    ts: now_iso(),
                    chain: &cfg.runtime.chain,
                    mode: "dry",
                    mint: &plan.signal.base_address,
                    symbol: &plan.signal.symbol,
                    launchpad: &plan.signal.launchpad,
                    score: plan.signal.score,
                    distinct_wallets: plan.signal.distinct_wallets,
                    multiplier: plan.multiplier,
                    amount_smallest: plan.amount_smallest,
                    wallets: &wallets,
                    tier: plan.signal.tier.label(),
                    kol_joined: plan.signal.kol_joined,
                    liquidity_capped: plan.liquidity_cap_applied,
                    dev_bonus: plan.dev_bonus_applied,
                    reject_reason: None,
                    order_id: None,
                    tx_hash: None,
                };
                store.append_jsonl(&record)?;
                info!(
                    tier = plan.signal.tier.label(),
                    score = plan.signal.score,
                    size = plan.amount_smallest,
                    "demo signal fired (dry) → wrote JSONL record"
                );
            }
        }
    }
    info!(path = %signals_path.display(), "demo complete");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn mk_trade(
    tx: &str,
    wallet: &str,
    mint: &str,
    ts: i64,
    is_open: i64,
    price_change: f64,
    side: Side,
    symbol: &str,
) -> SmartMoneyTrade {
    SmartMoneyTrade {
        transaction_hash: tx.into(),
        maker: wallet.into(),
        side,
        base_address: mint.into(),
        base_token: TokenMeta {
            symbol: symbol.into(),
            launchpad: "Pump.fun".into(),
        },
        amount_usd: 500.0,
        price_usd: 0.00012,
        price_change,
        is_open_or_close: is_open,
        timestamp: ts,
        maker_info: MakerInfo::default(),
    }
}
