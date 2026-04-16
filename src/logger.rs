//! Signal logging: SQLite for state + JSONL for the public transparent log
//! + optional Telegram webhook.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use time::OffsetDateTime;
use tracing::{debug, warn};

use crate::cluster::{ClusterSignal, WalletWeights};
use crate::trader::TradePlan;
use crate::types::OrderResponse;

#[derive(Debug, Serialize)]
pub struct SignalRecord<'a> {
    pub ts: String,
    pub chain: &'a str,
    /// "dry" | "live" | "reject" | "exit_alert"
    pub mode: &'a str,
    pub mint: &'a str,
    pub symbol: &'a str,
    pub launchpad: &'a str,
    pub score: f64,
    pub distinct_wallets: usize,
    pub multiplier: f64,
    pub amount_smallest: u64,
    pub wallets: &'a [String],
    /// Conviction tier ("Weak" / "Medium" / "Strong" / "Very Strong").
    pub tier: &'a str,
    /// True iff at least one KOL wallet participated in the cluster.
    pub kol_joined: bool,
    /// True iff the buy size was capped by `[trade].max_liquidity_impact`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub liquidity_capped: bool,
    /// True iff the dev has a prior ATH winner and the size bonus was applied.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dev_bonus: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reject_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<&'a str>,
}

pub struct Store {
    db: Connection,
    jsonl_path: PathBuf,
}

impl Store {
    pub fn open(db_path: &Path, jsonl_path: &Path) -> Result<Self> {
        let db = Connection::open(db_path)
            .with_context(|| format!("failed to open sqlite {}", db_path.display()))?;
        db.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS fired_signals (
                mint TEXT PRIMARY KEY,
                last_ts INTEGER NOT NULL,
                last_score REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS exit_alerts (
                mint TEXT PRIMARY KEY,
                last_ts INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS wallet_stats (
                wallet TEXT PRIMARY KEY,
                trades INTEGER NOT NULL DEFAULT 0,
                avg_price_change REAL NOT NULL DEFAULT 1.0,
                last_seen INTEGER NOT NULL DEFAULT 0
            );
            ",
        )?;
        Ok(Self {
            db,
            jsonl_path: jsonl_path.to_path_buf(),
        })
    }

    /// Returns true if the token is NOT in cooldown — i.e. safe to fire.
    pub fn cleared_cooldown(&self, mint: &str, now: i64, cooldown: i64) -> Result<bool> {
        let mut stmt = self
            .db
            .prepare("SELECT last_ts FROM fired_signals WHERE mint = ?1")?;
        let rows: Vec<i64> = stmt
            .query_map(params![mint], |r| r.get::<_, i64>(0))?
            .filter_map(|r| r.ok())
            .collect();
        match rows.first() {
            None => Ok(true),
            Some(&last) => Ok(now - last >= cooldown),
        }
    }

    pub fn mark_fired(&self, signal: &ClusterSignal, now: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO fired_signals (mint, last_ts, last_score) VALUES (?1, ?2, ?3)
             ON CONFLICT(mint) DO UPDATE SET last_ts = excluded.last_ts, last_score = excluded.last_score",
            params![signal.base_address, now, signal.score],
        )?;
        Ok(())
    }

    /// True if the exit alert cooldown has elapsed (or never fired).
    pub fn cleared_exit_cooldown(&self, mint: &str, now: i64, cooldown: i64) -> Result<bool> {
        let mut stmt = self
            .db
            .prepare("SELECT last_ts FROM exit_alerts WHERE mint = ?1")?;
        let rows: Vec<i64> = stmt
            .query_map(params![mint], |r| r.get::<_, i64>(0))?
            .filter_map(|r| r.ok())
            .collect();
        match rows.first() {
            None => Ok(true),
            Some(&last) => Ok(now - last >= cooldown),
        }
    }

    pub fn mark_exit_alert(&self, mint: &str, now: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO exit_alerts (mint, last_ts) VALUES (?1, ?2)
             ON CONFLICT(mint) DO UPDATE SET last_ts = excluded.last_ts",
            params![mint, now],
        )?;
        Ok(())
    }

    pub fn update_wallet(&self, wallet: &str, price_change: f64, ts: i64) -> Result<()> {
        // EMA over wallet track record — newer trades weigh ~0.3.
        self.db.execute(
            "INSERT INTO wallet_stats (wallet, trades, avg_price_change, last_seen)
             VALUES (?1, 1, ?2, ?3)
             ON CONFLICT(wallet) DO UPDATE SET
                trades = trades + 1,
                avg_price_change = (avg_price_change * 0.7) + (?2 * 0.3),
                last_seen = excluded.last_seen",
            params![wallet, price_change, ts],
        )?;
        Ok(())
    }

    /// Snapshot of every tracked wallet's EMA price_change. Fed into cluster
    /// scoring as a weighting coefficient.
    pub fn wallet_weights(&self) -> Result<WalletWeights> {
        let mut stmt = self
            .db
            .prepare("SELECT wallet, avg_price_change FROM wallet_stats WHERE trades >= 1")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))?
            .filter_map(|r| r.ok());
        let mut map = HashMap::new();
        for (w, v) in rows {
            map.insert(w, v);
        }
        Ok(map)
    }

    pub fn append_jsonl(&self, record: &SignalRecord<'_>) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.jsonl_path)
            .with_context(|| format!("opening {}", self.jsonl_path.display()))?;
        let line = serde_json::to_string(record)?;
        writeln!(file, "{}", line)?;
        Ok(())
    }
}

pub fn now_iso() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

pub fn now_unix() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

pub async fn send_telegram(bot_token: &str, chat_id: &str, text: &str) -> Result<()> {
    if bot_token.is_empty() || chat_id.is_empty() {
        debug!("telegram not configured, skipping alert");
        return Ok(());
    }
    let url = format!("https://api.telegram.org/bot{}/sendMessage", bot_token);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let resp = client
        .post(&url)
        .json(&serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "Markdown",
            "disable_web_page_preview": true,
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        warn!(status = %resp.status(), "telegram send failed");
    }
    Ok(())
}

/// Human-friendly Telegram line for a fired signal.
pub fn format_alert(
    chain: &str,
    mode: &str,
    plan: &TradePlan,
    order: Option<&OrderResponse>,
) -> String {
    let kol = if plan.signal.kol_joined {
        " · KOL ✓"
    } else {
        ""
    };
    let cap = if plan.liquidity_cap_applied {
        " · liq-capped"
    } else {
        ""
    };
    let boost = if plan.dev_bonus_applied {
        " · dev-boost"
    } else {
        ""
    };
    let mut s = format!(
        "*SmartSniffer* [{}] `{}`\n*{}* ({}) — *{}*{}{}{}\nscore {:.1} · {} wallets · size × {:.2}\n→ {} (smallest unit)\n`{}`",
        chain,
        mode,
        plan.signal.symbol,
        plan.signal.launchpad,
        plan.signal.tier.label(),
        kol,
        cap,
        boost,
        plan.signal.score,
        plan.signal.distinct_wallets,
        plan.multiplier,
        plan.amount_smallest,
        plan.signal.base_address,
    );
    if let Some(o) = order {
        if !o.hash.is_empty() {
            let explorer = match chain {
                "sol" => format!("https://solscan.io/tx/{}", o.hash),
                "bsc" => format!("https://bscscan.com/tx/{}", o.hash),
                "base" => format!("https://basescan.org/tx/{}", o.hash),
                _ => o.hash.clone(),
            };
            s.push_str(&format!("\ntx: {}", explorer));
        }
        if !o.status.is_empty() {
            s.push_str(&format!("\nstatus: `{}`", o.status));
        }
    }
    s
}

/// Human-friendly exit-cluster advisory.
pub fn format_exit_alert(chain: &str, signal: &ClusterSignal) -> String {
    format!(
        "*SmartSniffer · EXIT ADVISORY* [{}]\n*{}* — {} smart-money wallets closing within window\n`{}`",
        chain,
        signal.symbol,
        signal.distinct_wallets,
        signal.base_address,
    )
}
