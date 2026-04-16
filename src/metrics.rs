//! Tiny dependency-free Prometheus exporter.
//!
//! Exposes a single `/metrics` endpoint over HTTP/1.1 keep-alive off. Uses
//! atomic counters/gauges so the main event loop never blocks on instrumentation.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

/// Application-wide counters. `u64` bits holding f64 for gauges we want
/// fractional precision on (price, score, etc.).
#[derive(Debug, Default)]
pub struct Metrics {
    pub polls_total: AtomicU64,
    pub trades_seen_total: AtomicU64,
    pub buy_signals_total: AtomicU64,
    pub exit_signals_total: AtomicU64,
    pub security_rejects_total: AtomicU64,
    pub orders_submitted_total: AtomicU64,
    pub orders_failed_total: AtomicU64,
    pub kol_trades_total: AtomicU64,
    pub last_poll_unix: AtomicU64,
    pub tracked_wallets: AtomicU64,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn render(&self) -> String {
        fn c(name: &str, help: &str, value: u64) -> String {
            format!(
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}\n",
                name = name,
                help = help,
                value = value,
            )
        }
        fn g(name: &str, help: &str, value: u64) -> String {
            format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n",
                name = name,
                help = help,
                value = value,
            )
        }
        let mut s = String::new();
        s.push_str(&c(
            "smartsniffer_polls_total",
            "Number of smartmoney+kol poll cycles completed.",
            self.polls_total.load(Ordering::Relaxed),
        ));
        s.push_str(&c(
            "smartsniffer_trades_seen_total",
            "Total trades received (smartmoney + kol, pre-dedup).",
            self.trades_seen_total.load(Ordering::Relaxed),
        ));
        s.push_str(&c(
            "smartsniffer_kol_trades_total",
            "Trades received from the KOL feed.",
            self.kol_trades_total.load(Ordering::Relaxed),
        ));
        s.push_str(&c(
            "smartsniffer_buy_signals_total",
            "Cluster buy signals evaluated (before cooldown).",
            self.buy_signals_total.load(Ordering::Relaxed),
        ));
        s.push_str(&c(
            "smartsniffer_exit_signals_total",
            "Exit advisories emitted (≥ exit_min_wallets closing).",
            self.exit_signals_total.load(Ordering::Relaxed),
        ));
        s.push_str(&c(
            "smartsniffer_security_rejects_total",
            "Signals rejected by pre-buy safety filter.",
            self.security_rejects_total.load(Ordering::Relaxed),
        ));
        s.push_str(&c(
            "smartsniffer_orders_submitted_total",
            "Live swap orders submitted to gmgn-cli.",
            self.orders_submitted_total.load(Ordering::Relaxed),
        ));
        s.push_str(&c(
            "smartsniffer_orders_failed_total",
            "Swap submissions that returned a non-empty error_status.",
            self.orders_failed_total.load(Ordering::Relaxed),
        ));
        s.push_str(&g(
            "smartsniffer_last_poll_unix_seconds",
            "Unix timestamp of the last successful poll.",
            self.last_poll_unix.load(Ordering::Relaxed),
        ));
        s.push_str(&g(
            "smartsniffer_tracked_wallets",
            "Distinct wallets seen in the cluster window this cycle.",
            self.tracked_wallets.load(Ordering::Relaxed),
        ));
        s
    }
}

/// Spawn the exporter on `0.0.0.0:port`. Returns immediately; caller holds the
/// `Arc<Metrics>` and increments fields on the hot path.
pub async fn serve(port: u16, metrics: Arc<Metrics>) {
    let addr: SocketAddr = ([0, 0, 0, 0], port).into();
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            warn!(?e, %addr, "metrics bind failed; exporter disabled");
            return;
        }
    };
    info!(%addr, "metrics exporter listening");
    loop {
        match listener.accept().await {
            Ok((sock, _)) => {
                let m = metrics.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle(sock, m).await {
                        debug!(?e, "metrics connection error");
                    }
                });
            }
            Err(e) => {
                warn!(?e, "metrics accept error");
            }
        }
    }
}

async fn handle(mut sock: TcpStream, metrics: Arc<Metrics>) -> io::Result<()> {
    let mut buf = [0u8; 1024];
    let _ = sock.read(&mut buf).await?; // we don't parse the path — any GET works.
    let body = metrics.render();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body,
    );
    sock.write_all(response.as_bytes()).await?;
    sock.shutdown().await?;
    Ok(())
}
