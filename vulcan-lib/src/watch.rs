//! Watch mode — live updates via WebSocket.
//!
//! When `--watch` is active, commands render once and then subscribe to a WS
//! stream. Frames arrive far faster than a terminal needs (every market-stats
//! tick, every trader-state delta), and each render re-reads REST, so frames
//! are coalesced: at most one render per [`MIN_RENDER_INTERVAL`], always
//! including the latest frame. Trader/margin watches use the high-level
//! [`PhoenixClient`] `all_subaccounts_margin` subscription, which reconnects
//! by itself; raw market and orderbook streams reconnect here with backoff.

use crate::context::AppContext;
use crate::error::VulcanError;
use phoenix_rise::api::{
    MarginTrigger, PhoenixClient, PhoenixClientEvent, PhoenixEnv, PhoenixSubscription,
    PhoenixWSClient,
};
use solana_pubkey::Pubkey;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

/// What WS channel to subscribe to for live updates.
pub enum WatchKind {
    /// Trader state and margin for every subaccount — requires authority.
    TraderState(Pubkey),
    /// Market stats (ticker) — requires symbol.
    Market(String),
    /// L2 orderbook — requires symbol.
    Orderbook(String),
}

/// Minimum spacing between renders.
pub const MIN_RENDER_INTERVAL: Duration = Duration::from_millis(750);
/// Consecutive failed (re)connects before a raw-stream watch gives up.
const MAX_RECONNECT_ATTEMPTS: u32 = 8;

/// How long to wait before rendering a pending frame: zero when the last
/// render is at least `min_interval` old, else the remainder.
pub fn render_delay(
    last_render: Option<Instant>,
    now: Instant,
    min_interval: Duration,
) -> Duration {
    match last_render {
        None => Duration::ZERO,
        Some(last) => min_interval.saturating_sub(now.saturating_duration_since(last)),
    }
}

/// Exponential reconnect backoff: 500ms doubling per attempt, capped at 30s.
pub fn reconnect_backoff(attempt: u32) -> Duration {
    let ms = 500u64.saturating_mul(1u64 << attempt.min(16));
    Duration::from_millis(ms.min(30_000))
}

/// Short label for the frame that triggered a render, shown in the footer.
pub fn event_label(event: &PhoenixClientEvent) -> &'static str {
    match event {
        PhoenixClientEvent::SubaccountMarginsUpdate { trigger, .. }
        | PhoenixClientEvent::MarginUpdate { trigger, .. } => match trigger {
            MarginTrigger::Trader(_) => "trader state",
            MarginTrigger::Market(_) | MarginTrigger::MarketStatsV2(_) => "market prices",
            MarginTrigger::SpotCollateralsUpdated => "spot collateral",
        },
        PhoenixClientEvent::TraderUpdate { .. } => "trader state",
        PhoenixClientEvent::MarketStatsV2Update { .. }
        | PhoenixClientEvent::MarketUpdate { .. } => "market prices",
        PhoenixClientEvent::SpotCollateralStatsUpdate { .. } => "spot collateral",
        _ => "update",
    }
}

/// Why a debounced stream loop returned.
enum StreamEnd {
    /// The sender side closed (disconnect).
    Closed { received_any: bool },
}

/// Render the latest frame at most once per [`MIN_RENDER_INTERVAL`] until
/// the stream closes. `label` names a frame for the footer.
async fn run_debounced<T, F, Fut>(
    rx: &mut UnboundedReceiver<T>,
    render: &F,
    label: impl Fn(&T) -> &'static str,
) -> Result<StreamEnd, VulcanError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), VulcanError>>,
{
    let mut last_render: Option<Instant> = None;
    let mut pending: Option<&'static str> = None;
    let mut received_any = false;
    loop {
        let delay = render_delay(last_render, Instant::now(), MIN_RENDER_INTERVAL);
        tokio::select! {
            msg = rx.recv() => match msg {
                Some(frame) => {
                    received_any = true;
                    pending = Some(label(&frame));
                }
                None => {
                    if let Some(source) = pending.take() {
                        redraw(render, source).await?;
                    }
                    return Ok(StreamEnd::Closed { received_any });
                }
            },
            _ = tokio::time::sleep(delay), if pending.is_some() => {
                let source = pending.take().unwrap_or("update");
                redraw(render, source).await?;
                last_render = Some(Instant::now());
            }
        }
    }
}

async fn redraw<F, Fut>(render: &F, source: &str) -> Result<(), VulcanError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), VulcanError>>,
{
    clear_screen();
    render().await?;
    eprintln!(
        "[watch] live via WebSocket · last update: {source} · {}",
        chrono::Local::now().format("%H:%M:%S")
    );
    Ok(())
}

/// Connect to WS and run a watch loop.
///
/// `render` is called on each (debounced) update — it should re-render.
/// The initial render should happen *before* calling this function.
pub async fn watch_loop<F, Fut>(
    ctx: &AppContext,
    kind: WatchKind,
    render: F,
) -> Result<(), VulcanError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), VulcanError>>,
{
    let env = PhoenixEnv::from_api_url(ctx.config.network.api_url.clone())
        .map_err(|e| VulcanError::config("WS_URL_INVALID", e.to_string()))?;

    match kind {
        WatchKind::TraderState(authority) => {
            // The high-level client recomputes margin for every subaccount on
            // trader-state, market-stats and spot-collateral frames, and owns
            // reconnects.
            let client = PhoenixClient::from_env_with_http_client(env, ctx.http_client.clone())
                .await
                .map_err(|e| VulcanError::api("WS_CONNECT_FAILED", e.to_string()))?;
            let (mut rx, _handle) = client
                .subscribe(PhoenixSubscription::all_subaccounts_margin(authority, 0))
                .await
                .map_err(|e| VulcanError::api("WS_SUBSCRIBE_FAILED", e.to_string()))?;
            let result = run_debounced(&mut rx, &render, event_label).await;
            client.shutdown();
            result?;
            Err(VulcanError::network(
                "WS_STREAM_CLOSED",
                "trader watch stream closed",
            ))
        }
        WatchKind::Market(symbol) => {
            raw_stream_watch(&env.ws_url, &render, |client| {
                client
                    .subscribe_to_market_stats_v2(Some(vec![symbol.clone()]))
                    .map(|(rx, handle)| (map_rx(rx), Box::new(handle) as Box<dyn Send>))
                    .map_err(|e| e.to_string())
            })
            .await
        }
        WatchKind::Orderbook(symbol) => {
            raw_stream_watch(&env.ws_url, &render, |client| {
                client
                    .subscribe_to_l2_book(symbol.clone())
                    .map(|(rx, handle)| (map_rx(rx), Box::new(handle) as Box<dyn Send>))
                    .map_err(|e| e.to_string())
            })
            .await
        }
    }
}

/// Erase a raw stream's frame type; the watch only needs "something changed".
fn map_rx<T: Send + 'static>(mut rx: UnboundedReceiver<T>) -> UnboundedReceiver<()> {
    let (tx, out) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while rx.recv().await.is_some() {
            if tx.send(()).is_err() {
                break;
            }
        }
    });
    out
}

type RawSubscription = (UnboundedReceiver<()>, Box<dyn Send>);

/// Watch a raw `PhoenixWSClient` stream, reconnecting with backoff when it
/// closes. Gives up after [`MAX_RECONNECT_ATTEMPTS`] consecutive failures.
async fn raw_stream_watch<F, Fut, S>(
    ws_url: &str,
    render: &F,
    subscribe: S,
) -> Result<(), VulcanError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), VulcanError>>,
    S: Fn(&PhoenixWSClient) -> Result<RawSubscription, String>,
{
    let mut attempt = 0u32;
    loop {
        let outcome = match PhoenixWSClient::new(ws_url) {
            Ok(client) => match subscribe(&client) {
                Ok((mut rx, _handle)) => {
                    let end = run_debounced(&mut rx, render, |_| "market data").await?;
                    client.shutdown();
                    let StreamEnd::Closed { received_any } = end;
                    if received_any {
                        attempt = 0;
                    }
                    "stream closed".to_string()
                }
                Err(e) => e,
            },
            Err(e) => e.to_string(),
        };
        attempt += 1;
        if attempt > MAX_RECONNECT_ATTEMPTS {
            return Err(VulcanError::network(
                "WS_RECONNECT_FAILED",
                format!(
                    "WebSocket watch gave up after {MAX_RECONNECT_ATTEMPTS} attempts: {outcome}"
                ),
            ));
        }
        let wait = reconnect_backoff(attempt - 1);
        eprintln!(
            "[watch] {outcome}; reconnecting in {:.1}s (attempt {attempt}/{MAX_RECONNECT_ATTEMPTS})",
            wait.as_secs_f64()
        );
        tokio::time::sleep(wait).await;
    }
}

fn clear_screen() {
    // ANSI escape: move cursor to top-left and clear screen
    print!("\x1b[2J\x1b[H");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_delay_coalesces_bursts() {
        let now = Instant::now();
        assert_eq!(render_delay(None, now, MIN_RENDER_INTERVAL), Duration::ZERO);
        let recent = now - Duration::from_millis(250);
        assert_eq!(
            render_delay(Some(recent), now, MIN_RENDER_INTERVAL),
            Duration::from_millis(500)
        );
        let old = now - Duration::from_secs(5);
        assert_eq!(
            render_delay(Some(old), now, MIN_RENDER_INTERVAL),
            Duration::ZERO
        );
    }

    #[test]
    fn reconnect_backoff_doubles_and_caps() {
        assert_eq!(reconnect_backoff(0), Duration::from_millis(500));
        assert_eq!(reconnect_backoff(3), Duration::from_millis(4_000));
        assert_eq!(reconnect_backoff(30), Duration::from_secs(30));
    }

    /// A burst of frames inside one interval used to trigger one REST
    /// re-render per frame; it must produce one render of the latest state.
    #[tokio::test(start_paused = true)]
    async fn burst_of_frames_renders_once_per_interval() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
        let renders = Arc::new(AtomicUsize::new(0));
        let counter = renders.clone();
        let render = move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        let task = tokio::spawn(async move {
            run_debounced(&mut rx, &render, |_| "update")
                .await
                .map(|_| ())
        });
        for i in 0..50 {
            tx.send(i).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        for i in 0..50 {
            tx.send(i).unwrap();
        }
        tokio::time::sleep(MIN_RENDER_INTERVAL * 2).await;
        assert_eq!(renders.load(Ordering::SeqCst), 2);
        drop(tx);
        task.await.unwrap().unwrap();
        assert_eq!(renders.load(Ordering::SeqCst), 2);
    }
}
