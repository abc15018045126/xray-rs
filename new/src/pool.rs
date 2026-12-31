use crate::RawWs;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

const POOL_CAP: usize = 6;
const CONN_TTL_SECS: u64 = 10;
const MAX_REFILL_CONCURRENCY: usize = 2;

struct PrePool {
    queue: Mutex<VecDeque<(RawWs, Instant)>>,
    wake: Notify,
    epoch: Instant,
    last_activity_ms: AtomicU64,
    in_flight: AtomicUsize,
}

static POOL: OnceLock<Arc<PrePool>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

fn close_ws_gracefully(mut ws: RawWs) {
    tokio::spawn(async move {
        let _ = pingora_timeout::timeout(Duration::from_secs(2), ws.close(None)).await;
    });
}

pub async fn clear() {
    if let Some(p) = POOL.get() {
        let mut q = p.queue.lock().await;
        while let Some((ws, _)) = q.pop_front() {
            close_ws_gracefully(ws);
        }
    }
}

pub fn start() {
    let p = POOL
        .get_or_init(|| {
            Arc::new(PrePool {
                queue: Mutex::new(VecDeque::with_capacity(POOL_CAP)),
                wake: Notify::new(),
                epoch: Instant::now(),
                last_activity_ms: AtomicU64::new(0),
                in_flight: AtomicUsize::new(0),
            })
        })
        .clone();
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    tokio::spawn(async move {
        let ttl = Duration::from_secs(CONN_TTL_SECS);
        loop {
            let len = {
                let mut q = p.queue.lock().await;
                while let Some((_, t)) = q.front() {
                    if t.elapsed() >= ttl {
                        if let Some((ws, _)) = q.pop_front() {
                            close_ws_gracefully(ws);
                        }
                    } else {
                        break;
                    }
                }
                q.len()
            };

            let idle_ms = (p.epoch.elapsed().as_millis() as u64)
                .saturating_sub(p.last_activity_ms.load(Ordering::Relaxed));
            if idle_ms >= CONN_TTL_SECS * 1000 {
                if len == 0 {
                    p.wake.notified().await;
                } else {
                    tokio::select! {
                        _ = p.wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
                continue;
            }

            let inflight = p.in_flight.load(Ordering::Relaxed);
            if len + inflight >= POOL_CAP || inflight >= MAX_REFILL_CONCURRENCY {
                tokio::select! {
                    _ = p.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }

            p.in_flight.fetch_add(1, Ordering::Relaxed);
            let p_clone = p.clone();
            tokio::spawn(async move {
                let res = crate::dial_raw_websocket().await;
                match res {
                    Ok(ws) => {
                        let mut q = p_clone.queue.lock().await;
                        if q.len() < POOL_CAP {
                            q.push_back((ws, Instant::now()));
                        } else {
                            close_ws_gracefully(ws);
                        }
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
                p_clone.in_flight.fetch_sub(1, Ordering::Relaxed);
                p_clone.wake.notify_one();
            });
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    });
}

pub async fn try_take() -> Option<RawWs> {
    let p = POOL.get()?;
    let now_ms = p.epoch.elapsed().as_millis() as u64;
    p.last_activity_ms.store(now_ms, Ordering::Relaxed);
    p.wake.notify_one();
    let ttl = Duration::from_secs(CONN_TTL_SECS);
    let mut q = p.queue.lock().await;
    while let Some((ws, created)) = q.pop_front() {
        if created.elapsed() < ttl {
            #[cfg(debug_assertions)]
            crate::debug_panel::metrics().record_pool_reuse(&crate::config::global().server_addr, "pool");
            return Some(ws);
        }
        close_ws_gracefully(ws);
    }
    None
}

pub async fn take_or_dial() -> io::Result<RawWs> {
    if let Some(ws) = try_take().await {
        return Ok(ws);
    }
    crate::dial_raw_websocket().await
}
