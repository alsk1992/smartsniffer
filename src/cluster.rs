//! Cluster detection over a rolling window of smart-money + KOL trades.
//!
//! Scoring (per wallet, best trade in window wins):
//!   base                = 2.0                                    (full open)
//!   track-record bonus  = clamp(price_change - 1.0, 0.0, 1.0)    up to +1.0
//!   source weight       = smart_money → 1.0, kol → kol_bonus     (config)
//!   wallet EMA weight   = clamp(avg_price_change, min, max)      (config)
//!
//! A signal fires when distinct wallets ≥ `min_wallets` AND summed score ≥ `min_score`.
//!
//! Exit clusters track the opposite direction — close/reduce events from smart
//! money. Used to emit advisory exit alerts; no execution side-effect here.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::types::{Side, SmartMoneyTrade, TradeSource};

/// Rolling-window state over both smart-money and KOL trade feeds.
#[derive(Debug)]
pub struct ClusterWindow {
    window_secs: i64,
    /// Every trade currently inside the window.
    trades: VecDeque<WindowTrade>,
    /// Shadow set of tx_hashes present in `trades`, for O(1) dedup on ingest.
    /// Kept in sync on push and eviction.
    seen_tx: HashSet<String>,
}

#[derive(Debug, Clone)]
struct WindowTrade {
    source: TradeSource,
    trade: SmartMoneyTrade,
}

/// One cluster signal — a candidate for a buy (or an exit advisory).
#[derive(Debug, Clone)]
pub struct ClusterSignal {
    pub base_address: String,
    pub symbol: String,
    pub launchpad: String,
    pub distinct_wallets: usize,
    pub score: f64,
    pub tier: Tier,
    #[allow(dead_code)]
    pub latest_ts: i64,
    pub wallets: Vec<String>,
    /// True iff at least one KOL wallet was part of the cluster.
    pub kol_joined: bool,
}

/// GMGN-doc canonical signal strengths. We implement exactly the same taxonomy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Weak,
    Medium,
    Strong,
    VeryStrong,
}

impl Tier {
    pub fn label(self) -> &'static str {
        match self {
            Tier::Weak => "Weak",
            Tier::Medium => "Medium",
            Tier::Strong => "Strong",
            Tier::VeryStrong => "Very Strong",
        }
    }
}

/// Per-wallet EMA track record, sourced from the logger's SQLite cache.
/// Clamped to `[weight_min, weight_max]` at apply time.
pub type WalletWeights = HashMap<String, f64>;

pub struct ClusterParams<'a> {
    pub min_wallets: usize,
    pub min_score: f64,
    pub kol_bonus: f64,
    pub exit_min_wallets: usize,
    pub weight_min: f64,
    pub weight_max: f64,
    pub weights: &'a WalletWeights,
}

impl ClusterWindow {
    pub fn new(window_secs: i64) -> Self {
        Self {
            window_secs,
            trades: VecDeque::with_capacity(512),
            seen_tx: HashSet::with_capacity(512),
        }
    }

    /// Add a batch of new trades and evict anything outside the rolling window.
    pub fn ingest(
        &mut self,
        source: TradeSource,
        trades: Vec<SmartMoneyTrade>,
        now: i64,
    ) {
        for t in trades {
            // Dedup by transaction_hash across sources — a single tx shouldn't
            // contribute twice even if both feeds surface it. O(1) via HashSet.
            if !self.seen_tx.insert(t.transaction_hash.clone()) {
                continue;
            }
            self.trades.push_back(WindowTrade { source, trade: t });
        }
        let cutoff = now - self.window_secs;
        while let Some(front) = self.trades.front() {
            if front.trade.timestamp < cutoff {
                let evicted = self.trades.pop_front().expect("front just matched");
                self.seen_tx.remove(&evicted.trade.transaction_hash);
            } else {
                break;
            }
        }
    }

    /// Evaluate the current window for buy-cluster signals.
    pub fn buy_signals(&self, p: &ClusterParams<'_>) -> Vec<ClusterSignal> {
        self.evaluate(p, SignalKind::Buy)
    }

    /// Evaluate the current window for exit advisories (smart money reducing).
    pub fn exit_signals(&self, p: &ClusterParams<'_>) -> Vec<ClusterSignal> {
        self.evaluate(p, SignalKind::Exit)
    }

    fn evaluate(&self, p: &ClusterParams<'_>, kind: SignalKind) -> Vec<ClusterSignal> {
        // Group by base_address → per-wallet best score.
        let mut grouped: HashMap<String, HashMap<String, f64>> = HashMap::new();
        let mut kol_mark: HashMap<String, bool> = HashMap::new();
        let mut meta: HashMap<String, (String, String, i64)> = HashMap::new();

        for wt in &self.trades {
            let trade = &wt.trade;
            let source = wt.source;

            // Filter by direction + intent:
            //  * Buy cluster: side=buy AND is_open_or_close=0 (opened/added).
            //  * Exit cluster: smart-money only, is_open_or_close=1 (closed/reduced).
            let include = match kind {
                SignalKind::Buy => trade.side == Side::Buy && trade.is_open_or_close == 0,
                SignalKind::Exit => {
                    source == TradeSource::SmartMoney && trade.is_open_or_close == 1
                }
            };
            if !include {
                continue;
            }

            let base_score =
                2.0 + (trade.price_change - 1.0).clamp(0.0, 1.0);

            let src_weight = match source {
                TradeSource::SmartMoney => 1.0,
                TradeSource::Kol => p.kol_bonus,
            };

            // Wallet EMA weight — nudges up proven wallets, down weak ones.
            let wallet_weight = p
                .weights
                .get(&trade.maker)
                .copied()
                .unwrap_or(1.0)
                .clamp(p.weight_min, p.weight_max);

            let weighted = base_score * src_weight * wallet_weight;

            let per_wallet = grouped.entry(trade.base_address.clone()).or_default();
            let existing = per_wallet.entry(trade.maker.clone()).or_insert(0.0);
            if weighted > *existing {
                *existing = weighted;
            }

            if source == TradeSource::Kol {
                kol_mark.insert(trade.base_address.clone(), true);
            }

            let entry = meta.entry(trade.base_address.clone()).or_insert((
                trade.base_token.symbol.clone(),
                trade.base_token.launchpad.clone(),
                trade.timestamp,
            ));
            if trade.timestamp > entry.2 {
                entry.2 = trade.timestamp;
            }
        }

        let mut out = Vec::new();
        for (addr, wallets) in grouped {
            let distinct = wallets.len();
            let min_wallets = match kind {
                SignalKind::Buy => p.min_wallets,
                SignalKind::Exit => p.exit_min_wallets,
            };
            if distinct < min_wallets {
                continue;
            }
            let score: f64 = wallets.values().sum();
            // Exit advisories have no score gate — any cluster of N closes is relevant.
            if matches!(kind, SignalKind::Buy) && score < p.min_score {
                continue;
            }
            let (symbol, launchpad, latest_ts) = meta
                .get(&addr)
                .cloned()
                .unwrap_or_else(|| (String::new(), String::new(), 0));
            let kol_joined = *kol_mark.get(&addr).unwrap_or(&false);

            out.push(ClusterSignal {
                base_address: addr,
                symbol,
                launchpad,
                distinct_wallets: distinct,
                score,
                tier: classify(distinct, score, kol_joined),
                latest_ts,
                wallets: wallets.into_keys().collect(),
                kol_joined,
            });
        }

        // Stable ordering by descending score. `Equal` on NaN — scores are
        // computed from finite ingredients so NaN is unreachable, but never
        // panic a live loop over a sort ordering.
        out.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }
}

#[derive(Copy, Clone)]
enum SignalKind {
    Buy,
    Exit,
}

/// Exact mapping to GMGN's documented signal tiers.
///
///   Weak         1 KOL buys
///   Medium       2–3 smart-money buys (or 1 full open)
///   Strong       ≥3 smart money wallets same direction in window
///   Very Strong  Strong + KOL joining
fn classify(distinct: usize, score: f64, kol_joined: bool) -> Tier {
    if distinct >= 3 && kol_joined {
        Tier::VeryStrong
    } else if distinct >= 3 {
        Tier::Strong
    } else if distinct >= 2 || score >= 3.0 {
        Tier::Medium
    } else {
        Tier::Weak
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MakerInfo, Side, SmartMoneyTrade, TokenMeta};

    fn trade(
        tx: &str,
        wallet: &str,
        mint: &str,
        ts: i64,
        is_open: i64,
        price_change: f64,
        side: Side,
    ) -> SmartMoneyTrade {
        SmartMoneyTrade {
            transaction_hash: tx.into(),
            maker: wallet.into(),
            side,
            base_address: mint.into(),
            base_token: TokenMeta {
                symbol: "MEME".into(),
                launchpad: "Pump.fun".into(),
            },
            amount_usd: 100.0,
            price_usd: 0.001,
            price_change,
            is_open_or_close: is_open,
            timestamp: ts,
            maker_info: MakerInfo::default(),
        }
    }

    fn default_params<'a>(weights: &'a WalletWeights) -> ClusterParams<'a> {
        ClusterParams {
            min_wallets: 2,
            min_score: 4.0,
            kol_bonus: 1.0,
            exit_min_wallets: 3,
            weight_min: 1.0,
            weight_max: 1.0,
            weights,
        }
    }

    #[test]
    fn fires_on_two_full_opens() {
        let mut w = ClusterWindow::new(300);
        w.ingest(
            TradeSource::SmartMoney,
            vec![
                trade("h1", "wA", "MINT", 1000, 0, 1.0, Side::Buy),
                trade("h2", "wB", "MINT", 1010, 0, 1.0, Side::Buy),
            ],
            1020,
        );
        let weights = WalletWeights::new();
        let sigs = w.buy_signals(&default_params(&weights));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].distinct_wallets, 2);
        assert_eq!(sigs[0].tier, Tier::Medium);
    }

    #[test]
    fn single_wallet_spam_does_not_inflate_cluster() {
        let mut w = ClusterWindow::new(300);
        w.ingest(
            TradeSource::SmartMoney,
            vec![
                trade("h1", "wA", "MINT", 1000, 0, 1.0, Side::Buy),
                trade("h2", "wA", "MINT", 1001, 0, 1.0, Side::Buy),
                trade("h3", "wA", "MINT", 1002, 0, 1.0, Side::Buy),
            ],
            1010,
        );
        let weights = WalletWeights::new();
        assert!(w.buy_signals(&default_params(&weights)).is_empty());
    }

    #[test]
    fn track_record_bonus_and_weighting_compound() {
        let mut w = ClusterWindow::new(300);
        w.ingest(
            TradeSource::SmartMoney,
            vec![
                trade("h1", "wA", "MINT", 1000, 0, 3.0, Side::Buy),
                trade("h2", "wB", "MINT", 1010, 0, 3.0, Side::Buy),
            ],
            1020,
        );
        let mut weights = WalletWeights::new();
        weights.insert("wA".into(), 2.0);
        weights.insert("wB".into(), 2.0);
        let params = ClusterParams {
            min_wallets: 2,
            min_score: 8.0,
            kol_bonus: 1.0,
            exit_min_wallets: 3,
            weight_min: 0.5,
            weight_max: 2.0,
            weights: &weights,
        };
        let sigs = w.buy_signals(&params);
        assert_eq!(sigs.len(), 1);
        // base=3.0 each (2 + clamp(3-1, 0, 1) = 3.0), * wallet_weight=2.0 = 6.0 each, sum=12.
        assert!((sigs[0].score - 12.0).abs() < 1e-9);
    }

    #[test]
    fn closes_do_not_count_as_buys() {
        let mut w = ClusterWindow::new(300);
        w.ingest(
            TradeSource::SmartMoney,
            vec![
                trade("h1", "wA", "MINT", 1000, 0, 1.0, Side::Buy),
                trade("h2", "wB", "MINT", 1010, 1, 1.0, Side::Buy),
            ],
            1020,
        );
        let weights = WalletWeights::new();
        assert!(w.buy_signals(&default_params(&weights)).is_empty());
    }

    #[test]
    fn evicts_trades_outside_window() {
        let mut w = ClusterWindow::new(60);
        w.ingest(
            TradeSource::SmartMoney,
            vec![trade("h1", "wA", "MINT", 100, 0, 1.0, Side::Buy)],
            100,
        );
        w.ingest(
            TradeSource::SmartMoney,
            vec![trade("h2", "wB", "MINT", 200, 0, 1.0, Side::Buy)],
            200,
        );
        let weights = WalletWeights::new();
        assert!(w.buy_signals(&default_params(&weights)).is_empty());
    }

    #[test]
    fn kol_joins_upgrades_to_very_strong() {
        let mut w = ClusterWindow::new(300);
        w.ingest(
            TradeSource::SmartMoney,
            vec![
                trade("h1", "wA", "MINT", 1000, 0, 1.0, Side::Buy),
                trade("h2", "wB", "MINT", 1010, 0, 1.0, Side::Buy),
                trade("h3", "wC", "MINT", 1012, 0, 1.0, Side::Buy),
            ],
            1020,
        );
        w.ingest(
            TradeSource::Kol,
            vec![trade("h4", "kol1", "MINT", 1015, 0, 1.0, Side::Buy)],
            1020,
        );
        let weights = WalletWeights::new();
        let params = ClusterParams {
            min_wallets: 2,
            min_score: 4.0,
            kol_bonus: 1.0,
            exit_min_wallets: 3,
            weight_min: 1.0,
            weight_max: 1.0,
            weights: &weights,
        };
        let sigs = w.buy_signals(&params);
        assert_eq!(sigs.len(), 1);
        assert!(sigs[0].kol_joined);
        assert_eq!(sigs[0].tier, Tier::VeryStrong);
    }

    #[test]
    fn exit_cluster_fires_on_three_closes() {
        let mut w = ClusterWindow::new(300);
        w.ingest(
            TradeSource::SmartMoney,
            vec![
                trade("h1", "wA", "MINT", 1000, 1, 1.0, Side::Sell),
                trade("h2", "wB", "MINT", 1005, 1, 1.0, Side::Sell),
                trade("h3", "wC", "MINT", 1010, 1, 1.0, Side::Sell),
            ],
            1020,
        );
        let weights = WalletWeights::new();
        let sigs = w.exit_signals(&default_params(&weights));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].distinct_wallets, 3);
    }
}
