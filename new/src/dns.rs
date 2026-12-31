use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{Name, RData, Record, RecordType};
use pingora_pool::{ConnectionMeta, ConnectionPool};
use pingora_timeout::timeout;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

const DOH_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const DOH_QUERY_TIMEOUT: Duration = Duration::from_secs(4);
const GROUP_CN_DOH: u64 = 1;
const GROUP_LOCAL_CF_DOH: u64 = 2;
const GROUP_REMOTE_DOH: u64 = 3;

type PooledStream<S> = Arc<AsyncMutex<S>>;
type InflightTx = tokio::sync::broadcast::Sender<Result<Vec<u8>, String>>;

static NEXT_CONN_ID: AtomicUsize = AtomicUsize::new(1);
static DOH_TLS: OnceLock<TlsConnector> = OnceLock::new();
static DIRECT_DOH_POOL: OnceLock<Arc<ConnectionPool<PooledStream<TlsStream<TcpStream>>>>> = OnceLock::new();
static REMOTE_GOOGLE_POOL: OnceLock<Arc<ConnectionPool<PooledStream<TlsStream<crate::WsWrapper>>>>> = OnceLock::new();
static DNS_CACHE: OnceLock<Mutex<HashMap<Vec<u8>, (Vec<u8>, Instant)>>> = OnceLock::new();
static INFLIGHT_DNS: OnceLock<Mutex<HashMap<Vec<u8>, InflightTx>>> = OnceLock::new();

fn inflight_dns() -> &'static Mutex<HashMap<Vec<u8>, InflightTx>> {
    INFLIGHT_DNS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InflightGuard(Vec<u8>);
impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = inflight_dns().lock() {
            map.remove(&self.0);
        }
    }
}

fn patch_txid(mut resp: Vec<u8>, query: &[u8]) -> Vec<u8> {
    if resp.len() >= 2 && query.len() >= 2 {
        resp[0] = query[0];
        resp[1] = query[1];
    }
    resp
}

fn next_meta(group_key: u64) -> ConnectionMeta {
    let raw = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    #[cfg(unix)]
    let id = (raw & 0x7fff_ffff) as i32;
    #[cfg(windows)]
    let id = raw;
    ConnectionMeta::new(group_key, id)
}

fn doh_tls() -> &'static TlsConnector {
    DOH_TLS.get_or_init(|| {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        TlsConnector::from(Arc::new(cfg))
    })
}

fn direct_doh_pool() -> &'static Arc<ConnectionPool<PooledStream<TlsStream<TcpStream>>>> {
    DIRECT_DOH_POOL.get_or_init(|| Arc::new(ConnectionPool::new(16)))
}

fn remote_google_pool() -> &'static Arc<ConnectionPool<PooledStream<TlsStream<crate::WsWrapper>>>> {
    REMOTE_GOOGLE_POOL.get_or_init(|| Arc::new(ConnectionPool::new(8)))
}

fn release_to_pool<S>(
    pool: &Arc<ConnectionPool<PooledStream<S>>>,
    group_key: u64,
    conn: PooledStream<S>,
    guard: tokio::sync::OwnedMutexGuard<S>,
) where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let meta = next_meta(group_key);
    let (notify_evicted, watch_use) = pool.put(&meta, conn);
    let pool = pool.clone();
    tokio::spawn(async move {
        pool.idle_poll(guard, &meta, Some(DOH_IDLE_TIMEOUT), notify_evicted, watch_use)
            .await;
    });
}

fn dns_cache() -> &'static Mutex<HashMap<Vec<u8>, (Vec<u8>, Instant)>> {
    DNS_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub async fn resolve_domain_ip(domain: &str, prefer_v6: bool) -> io::Result<IpAddr> {
    let name = Name::from_utf8(domain)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad domain: {e}")))?;
    let mut req = Message::new(0x1234, MessageType::Query, OpCode::Query);
    req.metadata.recursion_desired = true;
    req.add_query(Query::query(
        name,
        if prefer_v6 { RecordType::AAAA } else { RecordType::A },
    ));
    let wire = req
        .to_vec()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("dns encode: {e}")))?;
    let resp = handle_dns_query(&wire).await?;
    let msg = Message::from_vec(&resp)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("dns decode: {e}")))?;
    for ans in &msg.answers {
        match &ans.data {
            RData::A(a) if !prefer_v6 => return Ok(IpAddr::V4(a.0)),
            RData::AAAA(aaaa) if prefer_v6 => return Ok(IpAddr::V6(aaaa.0)),
            _ => {}
        }
    }
    for ans in &msg.answers {
        match &ans.data {
            RData::A(a) => return Ok(IpAddr::V4(a.0)),
            RData::AAAA(aaaa) => return Ok(IpAddr::V6(aaaa.0)),
            _ => {}
        }
    }
    Err(io::Error::other(format!("DoH no answer for {domain}")))
}

pub async fn handle_dns_query(query: &[u8]) -> io::Result<Vec<u8>> {
    let cache_key = (query.len() > 12).then(|| query[12..].to_vec());
    if let Some(ref key) = cache_key
        && let Ok(cache) = dns_cache().lock()
        && let Some((cached, exp)) = cache.get(key)
        && Instant::now() < *exp
    {
        return Ok(patch_txid(cached.clone(), query));
    }

    let domain = parse_query_domain(query);
    if let Some(ref d) = domain
        && let Some(v4) = crate::mesh::resolve_mesh_domain(d)
    {
        return Ok(build_local_dns_response(query, v4));
    }

    // Singleflight: 合并同一时刻对相同 DNS 问题的并发 DoH 请求
    let mut leader_tx: Option<InflightTx> = None;
    let mut _guard: Option<InflightGuard> = None;
    if let Some(ref key) = cache_key {
        let mut rx_opt = None;
        if let Ok(mut map) = inflight_dns().lock() {
            if let Some(tx) = map.get(key) {
                rx_opt = Some(tx.subscribe());
            } else {
                let (tx, _) = tokio::sync::broadcast::channel(1);
                map.insert(key.clone(), tx.clone());
                leader_tx = Some(tx);
                _guard = Some(InflightGuard(key.clone()));
            }
        }
        if let Some(mut rx) = rx_opt {
            return match rx.recv().await {
                Ok(Ok(resp)) => Ok(patch_txid(resp, query)),
                Ok(Err(msg)) => Err(io::Error::other(msg)),
                Err(_) => Err(io::Error::other("DNS singleflight canceled")),
            };
        }
    }

    let is_cn = domain
        .as_deref()
        .map(|d| crate::route::global().is_direct_domain(d))
        .unwrap_or(false);

    let cfg = crate::config::global();
    let res = if is_cn {
        let target = pick_direct_target(&cfg.cn_doh_target, &cfg.cn_doh_host);
        match query_direct_doh(GROUP_CN_DOH, target, &cfg.cn_doh_host, &cfg.cn_doh_path, query).await {
            Ok(r) => Ok(r),
            Err(_) => query_remote_doh(query).await,
        }
    } else if !cfg.overseas_doh_local {
        query_remote_doh(query).await
    } else {
        let target = pick_direct_target(&cfg.local_overseas_doh_target, &cfg.local_overseas_doh_host);
        match query_direct_doh(
            GROUP_LOCAL_CF_DOH,
            target,
            &cfg.local_overseas_doh_host,
            &cfg.local_overseas_doh_path,
            query,
        )
        .await
        {
            Ok(r) => Ok(r),
            Err(_) => query_remote_doh(query).await,
        }
    };

    match res {
        Ok(resp) => {
            cache_reply(cache_key, &resp);
            if let Some(tx) = leader_tx {
                let _ = tx.send(Ok(resp.clone()));
            }
            Ok(resp)
        }
        Err(e) => {
            if let Some(tx) = leader_tx {
                let _ = tx.send(Err(e.to_string()));
            }
            Err(e)
        }
    }
}

fn pick_direct_target<'a>(configured: &'a str, host: &'a str) -> &'a str {
    if !crate::tun_windows::is_ipv6_only() {
        return configured;
    }
    if configured.parse::<std::net::Ipv6Addr>().is_ok() {
        return configured;
    }
    match host.to_ascii_lowercase().as_str() {
        "dns.alidns.com" => "2400:3200::1",
        "cloudflare-dns.com" | "1dot1dot1dot1.cloudflare-dns.com" | "one.one.one.one" => "2606:4700:4700::1111",
        "dns.google" => "2001:4860:4860::8888",
        "dns.quad9.net" => "2620:fe::fe",
        _ => host,
    }
}

async fn query_pooled_doh<S, F, Fut>(
    pool: &'static Arc<ConnectionPool<PooledStream<S>>>,
    group_key: u64,
    host: &str,
    path: &str,
    query: &[u8],
    connect: F,
) -> io::Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = io::Result<S>>,
{
    if let Some(existing) = pool.get(&group_key) {
        let mut guard = existing.clone().lock_owned().await;
        match doh_roundtrip(&mut *guard, host, path, query).await {
            Ok(resp) => {
                release_to_pool(pool, group_key, existing, guard);
                return Ok(resp);
            }
            Err(_) => {
                let _ = guard.shutdown().await;
            }
        }
    }
    let conn = Arc::new(AsyncMutex::new(connect().await?));
    let mut guard = conn.clone().lock_owned().await;
    let resp = doh_roundtrip(&mut *guard, host, path, query).await?;
    release_to_pool(pool, group_key, conn, guard);
    Ok(resp)
}

async fn query_direct_doh(
    group_key: u64,
    target: &str,
    host: &str,
    path: &str,
    query: &[u8],
) -> io::Result<Vec<u8>> {
    query_pooled_doh(
        direct_doh_pool(),
        group_key,
        host,
        path,
        query,
        || connect_direct_doh(target, host),
    )
    .await
}

async fn connect_direct_doh(target: &str, host: &str) -> io::Result<TlsStream<TcpStream>> {
    let ip: IpAddr = crate::resolve_host_ip(target, 443).await?;
    let tcp = crate::dial_direct_addr_timeout(SocketAddr::new(ip, 443), Duration::from_secs(3)).await?;
    let sni = ServerName::try_from(host.to_string())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid DoH SNI"))?;
    timeout(Duration::from_secs(3), doh_tls().connect(sni, tcp))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Direct DoH TLS timeout"))?
}

async fn query_remote_doh(query: &[u8]) -> io::Result<Vec<u8>> {
    let cfg = crate::config::global();
    query_pooled_doh(
        remote_google_pool(),
        GROUP_REMOTE_DOH,
        &cfg.remote_doh_host,
        &cfg.remote_doh_path,
        query,
        connect_remote_doh,
    )
    .await
}

async fn connect_remote_doh() -> io::Result<TlsStream<crate::WsWrapper>> {
    let cfg = crate::config::global();
    let vless = crate::dial_vless(&cfg.remote_doh_target, 443).await?;
    let sni = ServerName::try_from(cfg.remote_doh_host.clone())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid remote DoH SNI"))?;
    timeout(DOH_QUERY_TIMEOUT, doh_tls().connect(sni, vless))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Remote DoH TLS timeout"))?
}

async fn doh_roundtrip<S: AsyncRead + AsyncWrite + Unpin>(
    tls: &mut S,
    host: &str,
    path: &str,
    query: &[u8],
) -> io::Result<Vec<u8>> {
    timeout(DOH_QUERY_TIMEOUT, doh_roundtrip_inner(tls, host, path, query))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "DoH roundtrip timeout"))?
}

const DOH_BUF_POOL_CAP: usize = 16;
const DOH_BUF_MAX_CAP: usize = 8192;
static DOH_BUF_POOL: OnceLock<Mutex<Vec<Vec<u8>>>> = OnceLock::new();

struct PooledDohBuf(Vec<u8>);

impl PooledDohBuf {
    fn take(min_cap: usize) -> Self {
        let pool = DOH_BUF_POOL.get_or_init(|| Mutex::new(Vec::with_capacity(DOH_BUF_POOL_CAP)));
        if let Ok(mut g) = pool.lock()
            && let Some(mut buf) = g.pop()
        {
            buf.clear();
            if buf.capacity() < min_cap {
                buf.reserve(min_cap - buf.capacity());
            }
            return Self(buf);
        }
        Self(Vec::with_capacity(min_cap))
    }
}

impl std::ops::Deref for PooledDohBuf {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.0
    }
}

impl std::ops::DerefMut for PooledDohBuf {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl Drop for PooledDohBuf {
    fn drop(&mut self) {
        if self.0.capacity() <= DOH_BUF_MAX_CAP
            && let Some(pool) = DOH_BUF_POOL.get()
            && let Ok(mut g) = pool.lock()
            && g.len() < DOH_BUF_POOL_CAP
        {
            let mut v = std::mem::take(&mut self.0);
            v.clear();
            g.push(v);
        }
    }
}

async fn doh_roundtrip_inner<S: AsyncRead + AsyncWrite + Unpin>(
    tls: &mut S,
    host: &str,
    path: &str,
    query: &[u8],
) -> io::Result<Vec<u8>> {
    let mut full = PooledDohBuf::take(200 + host.len() + path.len() + query.len());
    let _ = write!(
        *full,
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/dns-message\r\nAccept: application/dns-message\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        query.len()
    );
    full.extend_from_slice(query);
    tls.write_all(&full).await?;
    tls.flush().await?;
    drop(full);

    let mut raw = PooledDohBuf::take(2048);
    let mut tmp = [0u8; 2048];
    let mut hdr_end = None;
    let mut content_len: Option<usize> = None;
    let mut is_chunked = false;

    loop {
        let n = tls.read(&mut tmp).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "DoH EOF"));
        }
        raw.extend_from_slice(&tmp[..n]);
        if hdr_end.is_none() {
            let mut headers = [httparse::EMPTY_HEADER; 64];
            let mut resp = httparse::Response::new(&mut headers);
            match resp.parse(&raw) {
                Ok(httparse::Status::Complete(end)) => {
                    if resp.code != Some(200) {
                        return Err(io::Error::other(format!("DoH HTTP {:?}", resp.code)));
                    }
                    for h in resp.headers {
                        if h.name.eq_ignore_ascii_case("content-length") {
                            content_len = std::str::from_utf8(h.value).ok().and_then(|s| s.trim().parse().ok());
                        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
                            is_chunked = std::str::from_utf8(h.value)
                                .is_ok_and(|v| v.to_ascii_lowercase().contains("chunked"));
                        }
                    }
                    hdr_end = Some(end);
                }
                Ok(httparse::Status::Partial) => {}
                Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("DoH HTTP: {e}"))),
            }
        }
        if let Some(end) = hdr_end {
            let body = &raw[end..];
            if let Some(cl) = content_len
                && body.len() >= cl
            {
                return Ok(body[..cl].to_vec());
            }
            if is_chunked && let Some(decoded) = try_decode_chunked(body)? {
                return Ok(decoded);
            }
        }
        if raw.len() > 65536 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "DoH response too large"));
        }
    }
}

fn cache_reply(key: Option<Vec<u8>>, resp: &[u8]) {
    let Some(k) = key else { return; };
    if resp.len() < 12 || (resp[3] & 0x0F) != 0 {
        return;
    }
    if let Ok(mut cache) = dns_cache().lock() {
        if cache.len() > 2048 {
            let now = Instant::now();
            cache.retain(|_, (_, exp)| *exp > now);
        }
        cache.insert(k, (resp.to_vec(), Instant::now() + Duration::from_secs(120)));
    }
}

fn build_local_dns_response(query: &[u8], ip: std::net::Ipv4Addr) -> Vec<u8> {
    let Ok(req) = Message::from_vec(query) else {
        return Vec::new();
    };
    let mut resp = Message::response(req.metadata.id, req.metadata.op_code);
    resp.metadata.recursion_desired = req.metadata.recursion_desired;
    resp.metadata.recursion_available = true;
    resp.metadata.response_code = ResponseCode::NoError;
    if let Some(q) = req.queries.first() {
        resp.add_query(q.clone());
        if q.query_type() == RecordType::A {
            resp.add_answer(Record::from_rdata(q.name().clone(), 5, RData::A(A(ip))));
        }
    }
    resp.to_vec().unwrap_or_default()
}

fn parse_query_domain(pkt: &[u8]) -> Option<String> {
    let msg = Message::from_vec(pkt).ok()?;
    let name = msg.queries.first()?.name().to_utf8();
    let trimmed = name.trim_end_matches('.');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn try_decode_chunked(data: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        match httparse::parse_chunk_size(&data[i..]) {
            Ok(httparse::Status::Complete((off, 0))) => {
                return Ok(data[i + off..].starts_with(b"\r\n").then_some(out));
            }
            Ok(httparse::Status::Complete((off, sz))) => {
                let sz = sz as usize;
                let start = i + off;
                if start + sz + 2 > data.len() {
                    return Ok(None);
                }
                out.extend_from_slice(&data[start..start + sz]);
                i = start + sz + 2;
            }
            Ok(httparse::Status::Partial) => return Ok(None),
            Err(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid chunked body")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn hickory_dns_parse_and_local_response() {
        let mut req = Message::new(0x1234, MessageType::Query, OpCode::Query);
        req.metadata.recursion_desired = true;
        req.add_query(Query::query(Name::from_str("node1.mesh.").unwrap(), RecordType::A));
        let wire = req.to_vec().unwrap();

        assert_eq!(parse_query_domain(&wire).as_deref(), Some("node1.mesh"));
        let resp_wire = build_local_dns_response(&wire, std::net::Ipv4Addr::new(10, 66, 0, 2));
        let resp = Message::from_vec(&resp_wire).unwrap();
        assert_eq!(resp.metadata.id, 0x1234);
        assert_eq!(resp.answers.len(), 1);
        assert_eq!(
            &resp.answers[0].data,
            &RData::A(A(std::net::Ipv4Addr::new(10, 66, 0, 2)))
        );
    }

    #[test]
    fn httparse_chunked_decodes_complete_and_partial() {
        assert_eq!(try_decode_chunked(b"5\r\nhello\r\n0\r\n\r\n").unwrap(), Some(b"hello".to_vec()));
        assert_eq!(try_decode_chunked(b"5\r\nhel").unwrap(), None);
    }

    #[tokio::test]
    async fn pingora_pool_evicts_peer_closed_idle_conn() {
        let pool = Arc::new(ConnectionPool::<PooledStream<tokio::io::DuplexStream>>::new(4));
        let (client, server) = tokio::io::duplex(64);
        let conn = Arc::new(AsyncMutex::new(client));
        let guard = conn.clone().lock_owned().await;
        release_to_pool(&pool, 99, conn, guard);

        // 对端主动关闭，触发 idle_poll 主动剔除死连接
        drop(server);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(pool.get(&99).is_none());
    }
}
