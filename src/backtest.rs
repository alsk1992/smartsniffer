//! Replay `signals.jsonl` against `/v1/market/token_kline` and compute
//! realised returns per signal. Outputs a markdown report and a JSON summary.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::time::sleep;
use tracing::{info, warn};

use crate::gmgn;
use crate::types::KlineCandle;

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct StoredSignal {
    ts: String,
    chain: String,
    mode: String,
    mint: String,
    symbol: String,
    #[serde(default)]
    launchpad: String,
    #[serde(default)]
    score: f64,
    #[serde(default)]
    distinct_wallets: usize,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    kol_joined: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignalResult {
    pub ts: String,
    pub mint: String,
    pub symbol: String,
    pub tier: String,
    pub score: f64,
    pub wallets: usize,
    pub kol_joined: bool,
    pub entry_price: f64,
    pub ret_5m: Option<f64>,
    pub ret_15m: Option<f64>,
    pub ret_30m: Option<f64>,
    pub ret_1h: Option<f64>,
    pub max_ret_1h: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct BacktestReport {
    pub chain: String,
    pub n_signals: usize,
    pub skipped: usize,
    pub per_signal: Vec<SignalResult>,
    pub aggregate: AggregateStats,
    pub by_tier: BTreeMap<String, AggregateStats>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AggregateStats {
    pub n: usize,
    pub avg_ret_5m: f64,
    pub avg_ret_15m: f64,
    pub avg_ret_30m: f64,
    pub avg_ret_1h: f64,
    pub avg_max_1h: f64,
    /// Fraction of signals where the max 1h price exceeded entry * 1.5.
    pub hit_1_5x_rate: f64,
    /// Fraction where max 1h exceeded entry * 2.
    pub hit_2x_rate: f64,
}

pub async fn run(
    signals_path: &Path,
    report_md_path: &Path,
    report_json_path: &Path,
    chain_override: Option<&str>,
) -> Result<BacktestReport> {
    let file = File::open(signals_path)
        .with_context(|| format!("opening {}", signals_path.display()))?;
    let reader = BufReader::new(file);

    let mut per_signal: Vec<SignalResult> = Vec::new();
    let mut skipped = 0usize;
    let mut chains_seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for (lineno, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("reading line {}", lineno + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        let raw: StoredSignal = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                warn!(line = lineno + 1, error = ?e, "skipping malformed signal line");
                skipped += 1;
                continue;
            }
        };
        // Only fired signals are replayable — rejects and exit_alerts are meta events.
        if raw.mode != "dry" && raw.mode != "live" {
            continue;
        }

        let signal_chain: String = match chain_override {
            Some(c) => c.to_string(),
            None => raw.chain.clone(),
        };
        chains_seen.insert(signal_chain.clone());

        let entry_ts = match parse_ts(&raw.ts) {
            Some(t) => t,
            None => {
                warn!(line = lineno + 1, ts = %raw.ts, "unparseable RFC3339 timestamp; skipping");
                skipped += 1;
                continue;
            }
        };

        // Fetch 1m candles from entry to entry+1h; GMGN returns chronological order.
        let from = entry_ts;
        let to = entry_ts + 3600;

        let candles = match gmgn::fetch_kline(&signal_chain, &raw.mint, "1m", from, to).await {
            Ok(c) => c,
            Err(e) => {
                warn!(mint = %raw.mint, error = ?e, "kline fetch failed; skipping");
                skipped += 1;
                // Gentle backoff respecting kline weight=2 in GMGN's leaky bucket.
                sleep(Duration::from_millis(300)).await;
                continue;
            }
        };

        if candles.is_empty() {
            skipped += 1;
            continue;
        }

        let entry_price = find_entry_price(&candles, entry_ts).unwrap_or(0.0);
        if entry_price <= 0.0 {
            skipped += 1;
            continue;
        }

        let ret_5m = price_at(&candles, entry_ts + 300).map(|p| p / entry_price);
        let ret_15m = price_at(&candles, entry_ts + 900).map(|p| p / entry_price);
        let ret_30m = price_at(&candles, entry_ts + 1800).map(|p| p / entry_price);
        let ret_1h = price_at(&candles, entry_ts + 3600).map(|p| p / entry_price);
        let max_ret_1h = max_high(&candles, entry_ts, entry_ts + 3600).map(|p| p / entry_price);

        per_signal.push(SignalResult {
            ts: raw.ts,
            mint: raw.mint,
            symbol: raw.symbol,
            tier: raw.tier.unwrap_or_else(|| "Unknown".into()),
            score: raw.score,
            wallets: raw.distinct_wallets,
            kol_joined: raw.kol_joined.unwrap_or(false),
            entry_price,
            ret_5m,
            ret_15m,
            ret_30m,
            ret_1h,
            max_ret_1h,
        });

        // Gentle pacing — kline is weight=2, default bucket allows ~5 req/s sustained.
        sleep(Duration::from_millis(250)).await;
    }

    let aggregate = aggregate_stats(&per_signal);
    let mut by_tier: BTreeMap<String, AggregateStats> = BTreeMap::new();
    let tiers: Vec<String> = per_signal.iter().map(|s| s.tier.clone()).collect();
    for tier in tiers.iter().collect::<std::collections::HashSet<_>>() {
        let subset: Vec<SignalResult> = per_signal
            .iter()
            .filter(|s| &s.tier == tier)
            .cloned()
            .collect();
        by_tier.insert(tier.clone(), aggregate_stats(&subset));
    }

    // Display empty chain as "—" rather than hardcoding "sol" so multi-chain
    // backtests render honestly (e.g. "bsc,sol") and empty inputs don't lie.
    let chain = if chains_seen.is_empty() {
        "—".to_string()
    } else {
        chains_seen.into_iter().collect::<Vec<_>>().join(",")
    };

    let report = BacktestReport {
        chain,
        n_signals: per_signal.len(),
        skipped,
        per_signal,
        aggregate,
        by_tier,
    };

    std::fs::write(report_json_path, serde_json::to_string_pretty(&report)?)
        .with_context(|| format!("writing {}", report_json_path.display()))?;
    std::fs::write(report_md_path, render_markdown(&report))
        .with_context(|| format!("writing {}", report_md_path.display()))?;

    info!(
        n = report.n_signals,
        skipped = report.skipped,
        avg_max_1h = report.aggregate.avg_max_1h,
        "backtest complete"
    );
    Ok(report)
}

fn parse_ts(s: &str) -> Option<i64> {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|t| t.unix_timestamp())
}

fn find_entry_price(candles: &[KlineCandle], ts: i64) -> Option<f64> {
    // Prefer the first candle whose open time is >= ts, else the last candle before ts.
    candles
        .iter()
        .find(|c| c.time_sec() >= ts)
        .map(|c| c.open_f())
        .or_else(|| candles.last().map(|c| c.close_f()))
}

fn price_at(candles: &[KlineCandle], ts: i64) -> Option<f64> {
    candles
        .iter()
        .rev()
        .find(|c| c.time_sec() <= ts)
        .map(|c| c.close_f())
}

fn max_high(candles: &[KlineCandle], from: i64, to: i64) -> Option<f64> {
    candles
        .iter()
        .filter(|c| c.time_sec() >= from && c.time_sec() <= to)
        .map(|c| c.high_f())
        .fold(None, |acc, x| Some(acc.map_or(x, |a| a.max(x))))
}

fn aggregate_stats(sigs: &[SignalResult]) -> AggregateStats {
    if sigs.is_empty() {
        return AggregateStats::default();
    }
    let n = sigs.len();
    let avg = |f: fn(&SignalResult) -> Option<f64>| -> f64 {
        let values: Vec<f64> = sigs.iter().filter_map(f).collect();
        if values.is_empty() {
            0.0
        } else {
            values.iter().sum::<f64>() / values.len() as f64
        }
    };

    let hit = |threshold: f64| -> f64 {
        let with_max: Vec<f64> = sigs.iter().filter_map(|s| s.max_ret_1h).collect();
        if with_max.is_empty() {
            0.0
        } else {
            (with_max.iter().filter(|&&r| r >= threshold).count() as f64)
                / with_max.len() as f64
        }
    };

    AggregateStats {
        n,
        avg_ret_5m: avg(|s| s.ret_5m),
        avg_ret_15m: avg(|s| s.ret_15m),
        avg_ret_30m: avg(|s| s.ret_30m),
        avg_ret_1h: avg(|s| s.ret_1h),
        avg_max_1h: avg(|s| s.max_ret_1h),
        hit_1_5x_rate: hit(1.5),
        hit_2x_rate: hit(2.0),
    }
}

fn render_markdown(r: &BacktestReport) -> String {
    let mut s = String::new();
    s.push_str("# SmartSniffer Backtest\n\n");
    s.push_str(&format!(
        "Chain: `{}`  ·  Signals: {}  ·  Skipped: {}\n\n",
        r.chain, r.n_signals, r.skipped
    ));
    s.push_str("## Aggregate\n\n");
    s.push_str(&render_aggregate_table(&r.aggregate));
    if !r.by_tier.is_empty() {
        s.push_str("\n## By Tier\n\n");
        for (tier, stats) in &r.by_tier {
            s.push_str(&format!("### {}\n\n", tier));
            s.push_str(&render_aggregate_table(stats));
            s.push('\n');
        }
    }
    s.push_str("\n## Per-Signal Detail\n\n");
    s.push_str(
        "| ts | symbol | tier | score | wallets | KOL | entry | 5m | 15m | 30m | 1h | max1h |\n",
    );
    s.push_str(
        "|----|--------|------|-------|---------|-----|-------|------|------|------|------|-------|\n",
    );
    for sig in &r.per_signal {
        s.push_str(&format!(
            "| {} | {} | {} | {:.1} | {} | {} | {:.6} | {} | {} | {} | {} | {} |\n",
            sig.ts,
            sig.symbol,
            sig.tier,
            sig.score,
            sig.wallets,
            if sig.kol_joined { "✓" } else { "" },
            sig.entry_price,
            fmt_x(sig.ret_5m),
            fmt_x(sig.ret_15m),
            fmt_x(sig.ret_30m),
            fmt_x(sig.ret_1h),
            fmt_x(sig.max_ret_1h),
        ));
    }
    s
}

fn render_aggregate_table(a: &AggregateStats) -> String {
    format!(
        "| n | avg 5m | avg 15m | avg 30m | avg 1h | avg max 1h | ≥1.5× | ≥2× |\n\
         |---|--------|---------|---------|--------|------------|-------|------|\n\
         | {} | {:.3}× | {:.3}× | {:.3}× | {:.3}× | {:.3}× | {:.1}% | {:.1}% |\n",
        a.n,
        a.avg_ret_5m,
        a.avg_ret_15m,
        a.avg_ret_30m,
        a.avg_ret_1h,
        a.avg_max_1h,
        a.hit_1_5x_rate * 100.0,
        a.hit_2x_rate * 100.0,
    )
}

fn fmt_x(r: Option<f64>) -> String {
    match r {
        Some(v) => format!("{:.2}×", v),
        None => "—".into(),
    }
}
