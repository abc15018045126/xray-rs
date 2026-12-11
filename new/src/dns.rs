use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

const DOH_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const DOH_QUERY_TIMEOUT: Duration = Duration::from_secs(4);

static DOH_TLS: OnceLock<TlsConnector> = OnceLock::new();
static CN_DOH_POOL: OnceLock<Mutex<Vec<(TlsStream<TcpStream>, Instant)>>> = OnceLock::new();
static LOCAL_CF_POOL: OnceLock<Mutex<Vec<(TlsStream<TcpStream>, Instant)>>> = OnceLock::new();
static REMOTE_GOOGLE_POOL: OnceLock<Mutex<Vec<(TlsStream<crate::WsWrapper>, Instant)>>> = OnceLock::new();
static DNS_CACHE: OnceLock<Mutex<HashMap<Vec<u8>, (Vec<u8>, Instant)>>> = OnceLock::new();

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

fn cn_doh_pool() -> &'static Mutex<Vec<(TlsStream<TcpStream>, Instant)>> {
    CN_DOH_POOL.get_or_init(|| Mutex::new(Vec::with_capacity(8)))
}

fn local_cf_pool() -> &'static Mutex<Vec<(TlsStream<TcpStream>, Instant)>> {
    LOCAL_CF_POOL.get_or_init(|| Mutex::new(Vec::with_capacity(8)))
}

fn remote_google_pool() -> &'static Mutex<Vec<(TlsStream<crate::WsWrapper>, Instant)>> {
    REMOTE_GOOGLE_POOL.get_or_init(|| Mutex::new(Vec::with_capacity(8)))
}

fn pop_fresh<S: AsyncWrite + Send + Unpin + 'static>(pool: &'static Mutex<Vec<(S, Instant)>>) -> Option<S> {
    let mut expired = Vec::new();
    let mut fresh = None;
    if let Ok(mut p) = pool.lock() {
        while let Some((conn, last_used)) = p.pop() {
            if last_used.elapsed() < DOH_IDLE_TIMEOUT {
                fresh = Some(conn);
                break;
            }
            expired.push(conn);
        }
    }
    for mut conn in expired {
        tokio::spawn(async move {
            let _ = conn.shutdown().await;
        });
    }
    fresh
}

fn dns_cache() -> &'static Mutex<HashMap<Vec<u8>, (Vec<u8>, Instant)>> {
    DNS_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub async fn handle_dns_query(query: &[u8]) -> io::Result<Vec<u8>> {
    let cache_key = (query.len() > 12).then(|| query[12..].to_vec());
    if let Some(ref key) = cache_key
        && let Ok(cache) = dns_cache().lock()
        && let Some((cached, exp)) = cache.get(key)
        && Instant::now() < *exp
    {
        let mut resp = cached.clone();
        if resp.len() >= 2 && query.len() >= 2 {
            resp[0] = query[0];
            resp[1] = query[1];
        }
        return Ok(resp);
    }

    let domain = parse_query_domain(query);
    let is_cn = domain
        .as_deref()
        .map(|d| crate::route::global().is_direct_domain(d))
        .unwrap_or(false);

    let cfg = crate::config::global();
    let resp = if is_cn {
        let target = pick_direct_target(&cfg.cn_doh_target, &cfg.cn_doh_host);
        match query_direct_doh(cn_doh_pool(), target, &cfg.cn_doh_host, &cfg.cn_doh_path, query).await {
            Ok(r) => r,
            Err(_) => query_remote_doh(query).await?,
        }
    } else if !cfg.overseas_doh_local {
        query_remote_doh(query).await?
    } else {
        let target = pick_direct_target(&cfg.local_overseas_doh_target, &cfg.local_overseas_doh_host);
        match query_direct_doh(
            local_cf_pool(),
            target,
            &cfg.local_overseas_doh_host,
            &cfg.local_overseas_doh_path,
            query,
        )
        .await
        {
            Ok(r) => r,
            Err(_) => query_remote_doh(query).await?,
        }
    };

    cache_reply(cache_key, &resp);
    Ok(resp)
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

async fn query_direct_doh(
    pool: &'static Mutex<Vec<(TlsStream<TcpStream>, Instant)>>,
    target: &str,
    host: &str,
    path: &str,
    query: &[u8],
) -> io::Result<Vec<u8>> {
    let mut tls = if let Some(mut existing) = pop_fresh(pool) {
        match doh_roundtrip(&mut existing, host, path, query).await {
            Ok(resp) => {
                if let Ok(mut p) = pool.lock()
                    && p.len() < 8
                {
                    p.push((existing, Instant::now()));
                }
                return Ok(resp);
            }
            Err(_) => {
                let _ = existing.shutdown().await;
                connect_direct_doh(target, host).await?
            }
        }
    } else {
        connect_direct_doh(target, host).await?
    };

    let resp = doh_roundtrip(&mut tls, host, path, query).await?;
    if let Ok(mut p) = pool.lock()
        && p.len() < 8
    {
        p.push((tls, Instant::now()));
    }
    Ok(resp)
}

async fn connect_direct_doh(target: &str, host: &str) -> io::Result<TlsStream<TcpStream>> {
    let ip: IpAddr = crate::resolve_host_ip(target, 443).await?;
    let endpoint = SocketAddr::new(ip, 443);
    let domain = if endpoint.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::STREAM, None)?;
    crate::tun_windows::bind_physical_interface(&sock, domain)?;
    let _ = sock.set_nodelay(true);
    sock.set_nonblocking(true)?;
    let async_sock = TcpSocket::from_std_stream(sock.into());
    let tcp = tokio::time::timeout(Duration::from_secs(3), async_sock.connect(endpoint))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Direct DoH TCP timeout"))??;
    let _ = tcp.set_nodelay(true);
    let sni = ServerName::try_from(host.to_string())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid DoH SNI"))?;
    tokio::time::timeout(Duration::from_secs(3), doh_tls().connect(sni, tcp))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Direct DoH TLS timeout"))?
}

async fn query_remote_doh(query: &[u8]) -> io::Result<Vec<u8>> {
    let cfg = crate::config::global();
    let mut tls = if let Some(mut existing) = pop_fresh(remote_google_pool()) {
        match doh_roundtrip(&mut existing, &cfg.remote_doh_host, &cfg.remote_doh_path, query).await {
            Ok(resp) => {
                if let Ok(mut p) = remote_google_pool().lock()
                    && p.len() < 8
                {
                    p.push((existing, Instant::now()));
                }
                return Ok(resp);
            }
            Err(_) => {
                let _ = existing.shutdown().await;
                connect_remote_doh().await?
            }
        }
    } else {
        connect_remote_doh().await?
    };

    let resp = doh_roundtrip(&mut tls, &cfg.remote_doh_host, &cfg.remote_doh_path, query).await?;
    if let Ok(mut p) = remote_google_pool().lock()
        && p.len() < 8
    {
        p.push((tls, Instant::now()));
    }
    Ok(resp)
}

async fn connect_remote_doh() -> io::Result<TlsStream<crate::WsWrapper>> {
    let cfg = crate::config::global();
    let vless = crate::dial_vless(&cfg.remote_doh_target, 443).await?;
    let sni = ServerName::try_from(cfg.remote_doh_host.clone())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid remote DoH SNI"))?;
    doh_tls().connect(sni, vless).await
}

async fn doh_roundtrip<S: AsyncRead + AsyncWrite + Unpin>(
    tls: &mut S,
    host: &str,
    path: &str,
    query: &[u8],
) -> io::Result<Vec<u8>> {
    tokio::time::timeout(DOH_QUERY_TIMEOUT, doh_roundtrip_inner(tls, host, path, query))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "DoH roundtrip timeout"))?
}

async fn doh_roundtrip_inner<S: AsyncRead + AsyncWrite + Unpin>(
    tls: &mut S,
    host: &str,
    path: &str,
    query: &[u8],
) -> io::Result<Vec<u8>> {
    let req_hdr = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Content-Type: application/dns-message\r\n\
         Accept: application/dns-message\r\n\
         Content-Length: {}\r\n\
         Connection: keep-alive\r\n\r\n",
        query.len()
    );
    let mut full = Vec::with_capacity(req_hdr.len() + query.len());
    full.extend_from_slice(req_hdr.as_bytes());
    full.extend_from_slice(query);
    tls.write_all(&full).await?;
    tls.flush().await?;

    let mut raw = Vec::with_capacity(2048);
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
        if hdr_end.is_none()
            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
        {
            hdr_end = Some(pos + 4);
            let hdr = String::from_utf8_lossy(&raw[..pos]);
            if !hdr.lines().next().unwrap_or("").contains(" 200") {
                return Err(io::Error::other("DoH non-200 status"));
            }
            for line in hdr.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse::<usize>().ok();
                    } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                        && v.to_ascii_lowercase().contains("chunked")
                    {
                        is_chunked = true;
                    }
                }
            }
        }
        if let Some(end) = hdr_end {
            let body = &raw[end..];
            if let Some(cl) = content_len
                && body.len() >= cl
            {
                return Ok(body[..cl].to_vec());
            }
            if is_chunked && body.windows(5).any(|w| w == b"0\r\n\r\n") {
                return Ok(decode_chunked(body));
            }
            if raw.len() > 65536 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "DoH response too large"));
            }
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

fn parse_query_domain(pkt: &[u8]) -> Option<String> {
    if pkt.len() < 12 || u16::from_be_bytes([pkt[4], pkt[5]]) == 0 {
        return None;
    }
    let mut pos = 12usize;
    let mut labels = Vec::new();
    while pos < pkt.len() {
        let len = pkt[pos] as usize;
        if len == 0 {
            break;
        }
        if len & 0xc0 != 0 || pos + 1 + len > pkt.len() {
            return None;
        }
        labels.push(std::str::from_utf8(&pkt[pos + 1..pos + 1 + len]).ok()?);
        pos += 1 + len;
    }
    (!labels.is_empty()).then(|| labels.join("."))
}

fn decode_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let Some(crlf) = data[i..].windows(2).position(|w| w == b"\r\n") else { break; };
        let sz_str = std::str::from_utf8(&data[i..i + crlf])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let Ok(sz) = usize::from_str_radix(sz_str, 16) else { break; };
        i += crlf + 2;
        if sz == 0 {
            break;
        }
        let end = (i + sz).min(data.len());
        out.extend_from_slice(&data[i..end]);
        i = end;
        if data[i..].starts_with(b"\r\n") {
            i += 2;
        }
    }
    out
}
