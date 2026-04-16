//! SmartSniffer — GMGN smart money copy-trader.
//!
//! Pipeline:
//!   poll /v1/user/smartmoney (+ optional /v1/user/kol) →
//!   rolling window → cluster score w/ wallet weights → security filter →
//!   liquidity-aware sizing → swap with TP/SL ladder →
//!   JSONL + SQLite + Telegram (+ exit-cluster advisories).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::signal;
use tokio::time::sleep;
use tracing::{error, info, warn};

mod backtest;
mod cluster;
mod config;
mod demo;
mod gmgn;
mod logger;
mod metrics;
mod scanner;
mod security;
mod trader;
mod types;

use crate::cluster::{ClusterParams, ClusterSignal, ClusterWindow};
use crate::config::Config;
use crate::logger::{
    format_alert, format_exit_alert, now_iso, now_unix, send_telegram, SignalRecord, Store,
};
use crate::metrics::Metrics;
use crate::scanner::Scanner;
use crate::security::{screen, Verdict};
use crate::trader::{build_plan, execute};
use crate::types::TradeSource;

#[derive(Parser, Debug)]
#[command(
    name = "smartsniffer",
    version,
    about = "GMGN smart money copy-trader",
    long_about = "Watches /v1/user/smartmoney (+ /v1/user/kol), clusters confirmed \
                  entries, filters security, and executes buys with a TP/SL ladder."
)]
struct Cli {
    /// Path to config.toml.
    #[arg(
        long,
        env = "SMARTSNIFFER_CONFIG",
        default_value = "config.toml",
        global = true
    )]
    config: PathBuf,

    #[command(subcommand)]
    cmd: Option<Command>,

    /// Force live mode (submits real transactions). Overrides config. (run subcommand only)
    #[arg(long, global = true)]
    live: bool,

    /// Force dry-run mode (logs signals only). Overrides config. (run subcommand only)
    #[arg(long, global = true, conflicts_with = "live")]
    dry_run: bool,

    /// Override chain from config (sol | bsc | base). (all subcommands)
    #[arg(long, env = "SMARTSNIFFER_CHAIN", global = true)]
    chain: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Live polling loop (default when no subcommand given).
    Run,
    /// Replay `signals.jsonl` against /v1/market/token_kline and score P&L.
    Backtest {
        /// Path to the signals log to replay.
        #[arg(long, default_value = "signals.jsonl")]
        signals: PathBuf,
        /// Markdown report output path.
        #[arg(long, default_value = "backtest.md")]
        report: PathBuf,
        /// JSON report output path.
        #[arg(long, default_value = "backtest.json")]
        report_json: PathBuf,
    },
    /// Offline self-contained demo — no network, no API key required.
    Demo {
        /// Signals log to write.
        #[arg(long, default_value = "demo_signals.jsonl")]
        signals: PathBuf,
        /// Sqlite path (a temp file is fine).
        #[arg(long, default_value = "demo.db")]
        db: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("smartsniffer=info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let mut cfg = Config::load(&cli.config)
        .with_context(|| format!("loading config {}", cli.config.display()))?;

    if let Some(c) = cli.chain.as_deref() {
        cfg.runtime.chain = c.to_string();
    }
    if cli.live {
        cfg.runtime.dry_run = false;
    }
    if cli.dry_run {
        cfg.runtime.dry_run = true;
    }

    match cli.cmd.unwrap_or(Command::Run) {
        Command::Run => run_loop(cfg).await,
        Command::Backtest {
            signals,
            report,
            report_json,
        } => {
            let chain_override = cli.chain.as_deref();
            backtest::run(&signals, &report, &report_json, chain_override).await?;
            Ok(())
        }
        Command::Demo { signals, db } => demo::run(&cfg, &signals, &db),
    }
}

async fn run_loop(cfg: Config) -> Result<()> {
    if !cfg.runtime.dry_run && cfg.trade.wallet.is_empty() {
        anyhow::bail!("live mode requires a wallet address in [trade].wallet (config.toml)");
    }

    scanner::health_check()
        .await
        .context("gmgn-cli probe failed — see error above for install instructions")?;

    let store = Store::open(
        PathBuf::from(&cfg.logging.db_path).as_path(),
        PathBuf::from(&cfg.logging.signals_path).as_path(),
    )
    .context("failed to open signal store")?;

    let scanner = Scanner::new(
        cfg.runtime.chain.clone(),
        cfg.runtime.fetch_limit,
        cfg.runtime.poll_interval_secs,
    );
    let mut window = ClusterWindow::new(cfg.runtime.window_secs);

    let metrics_handle = Metrics::new();
    if cfg.metrics.port > 0 {
        let port = cfg.metrics.port;
        let m = metrics_handle.clone();
        tokio::spawn(async move {
            metrics::serve(port, m).await;
        });
    }

    info!(
        chain = %scanner.chain(),
        dry_run = cfg.runtime.dry_run,
        kol_overlay = cfg.runtime.enable_kol_overlay,
        exit_alerts = cfg.runtime.enable_exit_alerts,
        metrics_port = cfg.metrics.port,
        poll_secs = cfg.runtime.poll_interval_secs,
        window_secs = cfg.runtime.window_secs,
        "SmartSniffer online"
    );

    let mut shutdown = Box::pin(shutdown_signal());

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received — draining and exiting");
                return Ok(());
            }
            _ = tick(&cfg, &scanner, &store, &mut window, &metrics_handle) => {}
        }

        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received during sleep — exiting");
                return Ok(());
            }
            _ = sleep(scanner.interval()) => {}
        }
    }
}

async fn tick(
    cfg: &Config,
    scanner: &Scanner,
    store: &Store,
    window: &mut ClusterWindow,
    metrics_handle: &Arc<Metrics>,
) {
    let now = now_unix();
    metrics_handle.polls_total.fetch_add(1, Ordering::Relaxed);
    metrics_handle
        .last_poll_unix
        .store(now as u64, Ordering::Relaxed);

    // Poll both feeds in parallel.
    let (sm, kol) = if cfg.runtime.enable_kol_overlay {
        tokio::join!(scanner.poll_smart_money(), scanner.poll_kol())
    } else {
        (scanner.poll_smart_money().await, Vec::new())
    };

    metrics_handle
        .trades_seen_total
        .fetch_add((sm.len() + kol.len()) as u64, Ordering::Relaxed);
    metrics_handle
        .kol_trades_total
        .fetch_add(kol.len() as u64, Ordering::Relaxed);

    // Update wallet track-record cache from smart money only (KOL stats are
    // noisier and would dilute the EMA signal).
    for t in &sm {
        let _ = store.update_wallet(&t.maker, t.price_change, t.timestamp);
    }

    window.ingest(TradeSource::SmartMoney, sm, now);
    window.ingest(TradeSource::Kol, kol, now);

    let weights = store.wallet_weights().unwrap_or_default();
    let params = ClusterParams {
        min_wallets: cfg.cluster.min_wallets,
        min_score: cfg.cluster.min_score,
        kol_bonus: cfg.cluster.kol_bonus,
        exit_min_wallets: cfg.cluster.exit_min_wallets,
        weight_min: cfg.cluster.wallet_weight_min,
        weight_max: cfg.cluster.wallet_weight_max,
        weights: &weights,
    };

    let buys = window.buy_signals(&params);
    metrics_handle
        .buy_signals_total
        .fetch_add(buys.len() as u64, Ordering::Relaxed);

    for signal in buys {
        match store.cleared_cooldown(&signal.base_address, now, cfg.cluster.cooldown_secs) {
            Ok(true) => {}
            Ok(false) => {
                info!(mint = %signal.base_address, "in cooldown, skipping");
                continue;
            }
            Err(e) => {
                warn!(error = ?e, "cooldown check failed, proceeding");
            }
        }

        if let Err(e) = handle_signal(cfg, store, metrics_handle, signal).await {
            error!(error = ?e, "signal handling failed");
        }
    }

    if cfg.runtime.enable_exit_alerts {
        let exits = window.exit_signals(&params);
        metrics_handle
            .exit_signals_total
            .fetch_add(exits.len() as u64, Ordering::Relaxed);
        for signal in exits {
            // Exit cooldown reuses `cooldown_secs` so we don't spam the same
            // mint twice in a row.
            let clear = store
                .cleared_exit_cooldown(&signal.base_address, now, cfg.cluster.cooldown_secs)
                .unwrap_or(true);
            if !clear {
                continue;
            }
            if let Err(e) = handle_exit(cfg, store, &signal).await {
                warn!(error = ?e, "exit alert failed");
            }
        }
    }
}

async fn handle_signal(
    cfg: &Config,
    store: &Store,
    metrics_handle: &Arc<Metrics>,
    signal: ClusterSignal,
) -> Result<()> {
    // 1. Security screen — fetch security + info in parallel.
    let (sec_res, info_res) = tokio::join!(
        gmgn::fetch_security(&cfg.runtime.chain, &signal.base_address),
        gmgn::fetch_token_info(&cfg.runtime.chain, &signal.base_address),
    );

    let sec = match sec_res {
        Ok(s) => s,
        Err(e) => {
            warn!(error = ?e, mint = %signal.base_address, "security fetch failed, rejecting");
            metrics_handle
                .security_rejects_total
                .fetch_add(1, Ordering::Relaxed);
            log_reject(cfg, store, &signal, "security_fetch_failed")?;
            return Ok(());
        }
    };
    // token_info is optional — we still trade if it fails (just no liquidity cap / dev bonus).
    let info_opt = match info_res {
        Ok(i) => Some(i),
        Err(e) => {
            warn!(error = ?e, mint = %signal.base_address, "token_info fetch failed, proceeding without liquidity cap");
            None
        }
    };

    if let Verdict::Reject { reason } =
        screen(&sec, info_opt.as_ref(), &cfg.runtime.chain, &cfg.security)
    {
        info!(mint = %signal.base_address, reason, "rejected by security filter");
        metrics_handle
            .security_rejects_total
            .fetch_add(1, Ordering::Relaxed);
        log_reject(cfg, store, &signal, &reason)?;
        return Ok(());
    }

    // 2. Build plan, log, execute.
    let plan = build_plan(cfg, signal, info_opt.as_ref());
    let mode = if cfg.runtime.dry_run { "dry" } else { "live" };

    store.mark_fired(&plan.signal, now_unix())?;

    let mut order: Option<types::OrderResponse> = None;
    if !cfg.runtime.dry_run {
        metrics_handle
            .orders_submitted_total
            .fetch_add(1, Ordering::Relaxed);
        match execute(cfg, &plan).await {
            Ok(o) => {
                if !o.error_status.is_empty() {
                    metrics_handle
                        .orders_failed_total
                        .fetch_add(1, Ordering::Relaxed);
                }
                order = Some(o);
            }
            Err(e) => {
                metrics_handle
                    .orders_failed_total
                    .fetch_add(1, Ordering::Relaxed);
                error!(error = ?e, "swap execution failed");
            }
        }
    }

    let wallets = plan.signal.wallets.clone();
    let order_id = order.as_ref().map(|o| o.order_id.as_str());
    let tx_hash = order.as_ref().map(|o| o.hash.as_str());
    let record = SignalRecord {
        ts: now_iso(),
        chain: &cfg.runtime.chain,
        mode,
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
        order_id,
        tx_hash,
    };
    store.append_jsonl(&record)?;

    let alert = format_alert(&cfg.runtime.chain, mode, &plan, order.as_ref());
    if let Err(e) = send_telegram(
        &cfg.logging.telegram_bot_token,
        &cfg.logging.telegram_chat_id,
        &alert,
    )
    .await
    {
        warn!(error = ?e, "telegram alert failed");
    }

    info!(
        mint = %plan.signal.base_address,
        symbol = %plan.signal.symbol,
        tier = plan.signal.tier.label(),
        score = plan.signal.score,
        wallets = plan.signal.distinct_wallets,
        kol_joined = plan.signal.kol_joined,
        liquidity_capped = plan.liquidity_cap_applied,
        dev_bonus = plan.dev_bonus_applied,
        mode,
        "signal fired"
    );

    Ok(())
}

async fn handle_exit(cfg: &Config, store: &Store, signal: &ClusterSignal) -> Result<()> {
    store.mark_exit_alert(&signal.base_address, now_unix())?;
    let wallets = signal.wallets.clone();
    let record = SignalRecord {
        ts: now_iso(),
        chain: &cfg.runtime.chain,
        mode: "exit_alert",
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
        reject_reason: None,
        order_id: None,
        tx_hash: None,
    };
    store.append_jsonl(&record)?;

    let alert = format_exit_alert(&cfg.runtime.chain, signal);
    if let Err(e) = send_telegram(
        &cfg.logging.telegram_bot_token,
        &cfg.logging.telegram_chat_id,
        &alert,
    )
    .await
    {
        warn!(error = ?e, "exit alert telegram failed");
    }
    info!(
        mint = %signal.base_address,
        wallets = signal.distinct_wallets,
        "exit advisory emitted"
    );
    Ok(())
}

fn log_reject(cfg: &Config, store: &Store, signal: &ClusterSignal, reason: &str) -> Result<()> {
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
        reject_reason: Some(reason),
        order_id: None,
        tx_hash: None,
    };
    store.append_jsonl(&record)?;
    Ok(())
}

/// Completes when either SIGINT (Ctrl-C) or SIGTERM arrives. On Windows we
/// only wait for Ctrl-C — `signal::unix` isn't available there.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                warn!(?e, "failed to install SIGTERM handler");
                let _ = signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
    }
}
