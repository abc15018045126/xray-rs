use crate::RawWs;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

const POOL_CAP: usize = 2;
const CONN_TTL_SECS: u64 = 8;
const IDLE_SLEEP_SECS: u64 = 15;

struct PrePool {
    queue: Mutex<VecDeque<(RawWs, Instant)>>,
    wake: Notify,
    epoch: Instant,
    last_activity_ms: AtomicU64,
}

static POOL: OnceLock<Arc<PrePool>> = OnceLock::new();
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub async fn clear() {
    if let Some(p) = POOL.get() {
        p.queue.lock().await.clear();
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
            })
        })
        .clone();
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    tokio::spawn(async move {
        let ttl = Duration::from_secs(CONN_TTL_SECS);
        loop {
            let idle_ms = (p.epoch.elapsed().as_millis() as u64)
                .saturating_sub(p.last_activity_ms.load(Ordering::Relaxed));
            if idle_ms >= IDLE_SLEEP_SECS * 1000 {
                p.queue.lock().await.clear();
                p.wake.notified().await;
                continue;
            }
            let len = {
                let mut q = p.queue.lock().await;
                while let Some((_, t)) = q.front() {
                    if t.elapsed() >= ttl {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
                q.len()
            };
            if len >= POOL_CAP {
                tokio::select! {
                    _ = p.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }
            match crate::dial_raw_websocket().await {
                Ok(ws) => {
                    let mut q = p.queue.lock().await;
                    if q.len() < POOL_CAP {
                        q.push_back((ws, Instant::now()));
                    }
                    drop(q);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
}

pub async fn take_or_dial() -> io::Result<RawWs> {
    if let Some(p) = POOL.get() {
        let now_ms = p.epoch.elapsed().as_millis() as u64;
        p.last_activity_ms.store(now_ms, Ordering::Relaxed);
        p.wake.notify_one();
        let ttl = Duration::from_secs(CONN_TTL_SECS);
        let mut q = p.queue.lock().await;
        while let Some((ws, created)) = q.pop_front() {
            if created.elapsed() < ttl {
                #[cfg(debug_assertions)]
                crate::debug_panel::metrics().record_pool_reuse(&crate::config::global().server_addr, "pool");
                return Ok(ws);
            }
        }
    }
    crate::dial_raw_websocket().await
}
