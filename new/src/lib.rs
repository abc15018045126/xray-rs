pub mod config;
#[cfg(debug_assertions)]
pub mod debug_panel;
pub mod dns;
pub mod mesh;
pub mod pool;
pub mod route;
pub mod tun_windows;

use base64::Engine as _;
use futures_util::{Sink, SinkExt, Stream};
use rand::Rng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, BufWriter, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HOST, HeaderName, HeaderValue};

pub type RawWs = WebSocketStream<TlsStream<OutboundTcp>>;

pub struct OutboundTcp {
    inner: TcpStream,
    frag: Option<config::FragmentConfig>,
    writes: u64,
    pending: VecDeque<(Vec<u8>, usize, u64)>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl OutboundTcp {
    pub(crate) fn new(inner: TcpStream, frag: Option<config::FragmentConfig>) -> Self {
        Self {
            inner,
            frag,
            writes: 0,
            pending: VecDeque::new(),
            sleep: None,
        }
    }

    fn rand_range(lo: usize, hi: usize) -> usize {
        if lo >= hi {
            lo
        } else {
            rand::thread_rng().gen_range(lo..=hi)
        }
    }

    fn split_chunks(cfg: config::FragmentConfig, buf: &[u8], tls_record: bool) -> Vec<(Vec<u8>, u64)> {
        let mut out = Vec::new();
        let (header, data, tail) = if tls_record {
            let rec_len = 5 + u16::from_be_bytes([buf[3], buf[4]]) as usize;
            (&buf[..3], &buf[5..rec_len], &buf[rec_len..])
        } else {
            (&[][..], buf, &[][..])
        };
        let mut pos = 0;
        while pos < data.len() {
            let n = Self::rand_range(cfg.len_min, cfg.len_max).min(data.len() - pos);
            let delay = Self::rand_range(cfg.delay_min_ms as usize, cfg.delay_max_ms as usize) as u64;
            if tls_record {
                let mut rec = Vec::with_capacity(5 + n);
                rec.extend_from_slice(header);
                rec.extend_from_slice(&(n as u16).to_be_bytes());
                rec.extend_from_slice(&data[pos..pos + n]);
                out.push((rec, delay));
            } else {
                out.push((data[pos..pos + n].to_vec(), delay));
            }
            pos += n;
        }
        if !tail.is_empty() {
            out.push((tail.to_vec(), 0));
        }
        out
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Some(sl) = self.sleep.as_mut() {
                match sl.as_mut().poll(cx) {
                    Poll::Ready(()) => self.sleep = None,
                    Poll::Pending => return Poll::Pending,
                }
            }
            let Some((chunk, off, delay)) = self.pending.front_mut() else {
                return Poll::Ready(Ok(()));
            };
            while *off < chunk.len() {
                match Pin::new(&mut self.inner).poll_write(cx, &chunk[*off..]) {
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::Error::new(io::ErrorKind::WriteZero, "fragment write zero")));
                    }
                    Poll::Ready(Ok(n)) => *off += n,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                }
            }
            let d = *delay;
            self.pending.pop_front();
            if d > 0 && !self.pending.is_empty() {
                self.sleep = Some(Box::pin(tokio::time::sleep(Duration::from_millis(d))));
            }
        }
    }
}

impl AsyncRead for OutboundTcp {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for OutboundTcp {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let Some(cfg) = self.frag else {
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        };
        if !self.pending.is_empty() || self.sleep.is_some() {
            match self.poll_drain(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.writes += 1;
        let should_split_tls = cfg.tls_hello
            && self.writes == 1
            && buf.len() > 5
            && buf[0] == 22
            && buf.len() >= 5 + u16::from_be_bytes([buf[3], buf[4]]) as usize;
        let should_split_raw =
            !cfg.tls_hello && self.writes >= cfg.packets_from && self.writes <= cfg.packets_to;
        if !should_split_tls && !should_split_raw {
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        }
        for (chunk, delay) in Self::split_chunks(cfg, buf, should_split_tls) {
            self.pending.push_back((chunk, 0, delay));
        }
        let _ = self.poll_drain(cx)?;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.pending.is_empty() || self.sleep.is_some() {
            match self.poll_drain(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

static RESOLVED_SERVER_IPS: RwLock<Vec<IpAddr>> = RwLock::new(Vec::new());
static TLS_CONNECTOR: RwLock<Option<TlsConnector>> = RwLock::new(None);
static LOG_TX: OnceLock<std::sync::mpsc::SyncSender<String>> = OnceLock::new();
static START_TIME: OnceLock<Instant> = OnceLock::new();
static TRAFFIC_UP: AtomicU64 = AtomicU64::new(0);
static TRAFFIC_DOWN: AtomicU64 = AtomicU64::new(0);

fn init_async_logger(file: Option<File>) {
    let _ = LOG_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(4096);
        let _ = std::thread::Builder::new()
            .name("mini-vless-log".into())
            .spawn(move || {
                let mut writer = file.map(BufWriter::new);
                let stdout = io::stdout();
                while let Ok(first) = rx.recv() {
                    let mut out = stdout.lock();
                    let _ = writeln!(out, "{first}");
                    if let Some(ref mut w) = writer {
                        let _ = writeln!(w, "{first}");
                    }
                    while let Ok(next) = rx.try_recv() {
                        let _ = writeln!(out, "{next}");
                        if let Some(ref mut w) = writer {
                            let _ = writeln!(w, "{next}");
                        }
                    }
                    let _ = out.flush();
                    if let Some(ref mut w) = writer {
                        let _ = w.flush();
                    }
                }
            });
        tx
    });
}

pub fn take_traffic_stats() -> (u64, u64) {
    (
        TRAFFIC_UP.swap(0, Ordering::Relaxed),
        TRAFFIC_DOWN.swap(0, Ordering::Relaxed),
    )
}

pub fn log_line(msg: impl AsRef<str>) {
    let elapsed = START_TIME.get_or_init(Instant::now).elapsed().as_secs_f64();
    let line = format!("[{:7.3}s] {}", elapsed, msg.as_ref());
    #[cfg(debug_assertions)]
    debug_panel::record_log(&line);
    if let Some(tx) = LOG_TX.get() {
        let _ = tx.try_send(line);
    } else {
        println!("{line}");
    }
}

fn build_tls_connector(allow_insecure: bool) -> TlsConnector {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let builder = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("tls versions");
    let mut cfg = if allow_insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertVerify))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    TlsConnector::from(Arc::new(cfg))
}

fn tls_connector() -> TlsConnector {
    if let Ok(g) = TLS_CONNECTOR.read()
        && let Some(ref c) = *g
    {
        return c.clone();
    }
    let c = build_tls_connector(config::global().allow_insecure);
    if let Ok(mut g) = TLS_CONNECTOR.write() {
        *g = Some(c.clone());
    }
    c
}

#[derive(Debug)]
struct NoCertVerify;

impl ServerCertVerifier for NoCertVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

pub struct CoreHandle {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    tun: Option<tun_windows::TunHandle>,
}

impl CoreHandle {
    pub async fn shutdown(self) {
        for t in self.tasks {
            t.abort();
        }
        pool::clear().await;
        mesh::clear();
        if let Some(h) = self.tun {
            h.shutdown().await;
        }
    }
}

#[cfg(not(windows))]
pub async fn start_from_json<S>(json: &str, tun_stream: Option<S>) -> Result<CoreHandle, String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let parsed = config::parse_json_str(json, "android-config", None)?;
    let cfg = config::set_global(parsed);
    if let Ok(mut g) = TLS_CONNECTOR.write() {
        *g = Some(build_tls_connector(cfg.allow_insecure));
    }
    pool::clear().await;

    let mut listeners = Vec::new();
    for addr in &cfg.listen_addrs {
        let l = TcpListener::bind(addr)
            .await
            .map_err(|e| format!("Failed to listen {addr}: {e}"))?;
        listeners.push(l);
    }

    let resolved = resolve_server_ips(&cfg.server_addr, cfg.server_port)
        .await
        .map_err(|e| format!("Failed to resolve server {}: {e}", cfg.server_addr))?;
    if let Ok(mut g) = RESOLVED_SERVER_IPS.write() {
        *g = resolved;
    }

    let _ = route::global();
    pool::start();
    let mut tasks = mesh::start();
    #[cfg(debug_assertions)]
    let _ = debug_panel::start_debug_server();

    let tun = tun_stream.map(|s| tun_windows::start_tun_stream(s, cfg.tun_mtu));

    for listener in listeners {
        tasks.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((conn, _)) => {
                        tokio::spawn(async move {
                            handle_mixed(conn).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        }));
    }

    Ok(CoreHandle { tasks, tun })
}

pub async fn run_cli() {
    match config::init_from_args() {
        Ok(config::CliAction::Version) => {
            println!("Xray 25.1.1 (mini-vless)");
            return;
        }
        Ok(config::CliAction::TestOk(summary)) => {
            println!("Configuration OK.\n{summary}");
            return;
        }
        Ok(config::CliAction::Run) => {}
        Err(e) => {
            eprintln!("Config error: {e}");
            std::process::exit(1);
        }
    }

    let _ = START_TIME.set(Instant::now());
    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("mini-vless.txt")))
        .unwrap_or_else(|| std::path::PathBuf::from("mini-vless.txt"));
    let log_file = OpenOptions::new().create(true).write(true).truncate(true).open(&log_path).ok();
    init_async_logger(log_file);

    let cfg = config::global();
    log_line("== Mini VLESS v6.1 (Rust + Native TUN + Xray config.json) ==");
    log_line(format!(
        "== Config: {} | Log: {}",
        cfg.source,
        log_path.display()
    ));
    log_line(format!(
        "== Server: {}:{} | SNI: {} | WS: {} (Host={}) | Insecure: {}",
        cfg.server_addr, cfg.server_port, cfg.sni, cfg.ws_path, cfg.ws_host, cfg.allow_insecure
    ));

    let mut listeners = Vec::new();
    for addr in &cfg.listen_addrs {
        match TcpListener::bind(addr).await {
            Ok(l) => {
                log_line(format!("== SOCKS5/HTTP Listening: {addr}"));
                listeners.push(l);
            }
            Err(e) => {
                log_line(format!("Failed to listen {addr}: {e}"));
                std::process::exit(1);
            }
        }
    }

    tun_windows::init_physical_interface();

    let resolved = match resolve_server_ips(&cfg.server_addr, cfg.server_port).await {
        Ok(ips) => ips,
        Err(e) => {
            log_line(format!("Failed to resolve server {}: {e}", cfg.server_addr));
            std::process::exit(1);
        }
    };
    log_line(format!("Server {} resolved to {:?}", cfg.server_addr, resolved));
    if let Ok(mut g) = RESOLVED_SERVER_IPS.write() {
        *g = resolved;
    }

    let _ = route::global();
    pool::start();
    let _mesh_tasks = mesh::start();
    #[cfg(debug_assertions)]
    let _ = debug_panel::start_debug_server();

    let tun_handle = if cfg.tun_enabled {
        match tun_windows::start_tun().await {
            Ok(h) => Some(h),
            Err(e) => {
                log_line(format!("TUN Start Failed: {e}"));
                std::process::exit(1);
            }
        }
    } else {
        log_line("TUN: disabled (no tun inbound in config)");
        None
    };

    for listener in listeners {
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((conn, _)) => {
                        tokio::spawn(async move {
                            handle_mixed(conn).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        });
    }

    let _ = tokio::signal::ctrl_c().await;
    log_line("Shutting down and cleaning up TUN routes...");

    if let Some(h) = tun_handle {
        h.shutdown().await;
    }
}

async fn handle_mixed(mut conn: TcpStream) {
    let _ = conn.set_nodelay(true);
    let mut first = [0u8; 1];
    if conn.read_exact(&mut first).await.is_err() {
        return;
    }
    if first[0] == 0x05 {
        handle_socks5(conn).await;
    } else {
        handle_http(conn, first[0]).await;
    }
}

async fn handle_socks5(mut conn: TcpStream) {
    let mut nmethods = [0u8; 1];
    if conn.read_exact(&mut nmethods).await.is_err() {
        return;
    }
    let mut methods = vec![0u8; nmethods[0] as usize];
    if conn.read_exact(&mut methods).await.is_err() {
        return;
    }
    if conn.write_all(&[0x05, 0x00]).await.is_err() {
        return;
    }

    let mut head = [0u8; 4];
    if conn.read_exact(&mut head).await.is_err() {
        return;
    }
    if head[1] == 0x03 {
        handle_socks5_udp_associate(conn, head[3]).await;
        return;
    }
    if head[1] != 0x01 {
        return;
    }

    let host = match head[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            if conn.read_exact(&mut ip).await.is_err() {
                return;
            }
            Ipv4Addr::from(ip).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            if conn.read_exact(&mut len).await.is_err() {
                return;
            }
            let mut domain = vec![0u8; len[0] as usize];
            if conn.read_exact(&mut domain).await.is_err() {
                return;
            }
            match String::from_utf8(domain) {
                Ok(s) => s,
                Err(_) => return,
            }
        }
        0x04 => {
            let mut ip = [0u8; 16];
            if conn.read_exact(&mut ip).await.is_err() {
                return;
            }
            Ipv6Addr::from(ip).to_string()
        }
        _ => return,
    };

    let mut port_buf = [0u8; 2];
    if conn.read_exact(&mut port_buf).await.is_err() {
        return;
    }
    let port = u16::from_be_bytes(port_buf);

    match dial_outbound("SOCKS5", &host, port, true).await {
        Ok((remote, label, dial_ms)) => {
            if conn.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await.is_err() {
                return;
            }
            bridge(conn, remote, &label, dial_ms).await;
        }
        Err(_) => {
            let _ = conn.write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        }
    }
}

enum OutboundStream {
    Mesh(mesh::MeshStream),
    Direct(TcpStream),
    Proxy(WsWrapper),
}

impl AsyncRead for OutboundStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            OutboundStream::Mesh(s) => Pin::new(s).poll_read(cx, buf),
            OutboundStream::Direct(s) => Pin::new(s).poll_read(cx, buf),
            OutboundStream::Proxy(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for OutboundStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match &mut *self {
            OutboundStream::Mesh(s) => Pin::new(s).poll_write(cx, buf),
            OutboundStream::Direct(s) => Pin::new(s).poll_write(cx, buf),
            OutboundStream::Proxy(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            OutboundStream::Mesh(s) => Pin::new(s).poll_flush(cx),
            OutboundStream::Direct(s) => Pin::new(s).poll_flush(cx),
            OutboundStream::Proxy(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            OutboundStream::Mesh(s) => Pin::new(s).poll_shutdown(cx),
            OutboundStream::Direct(s) => Pin::new(s).poll_shutdown(cx),
            OutboundStream::Proxy(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

async fn dial_outbound(
    proto: &str,
    host: &str,
    port: u16,
    allow_direct: bool,
) -> io::Result<(OutboundStream, String, f64)> {
    let t_dial = Instant::now();
    if let Some(ip) = host
        .parse::<IpAddr>()
        .ok()
        .filter(|&ip| mesh::is_mesh_ip(ip))
        .or_else(|| mesh::resolve_mesh_domain(host).map(IpAddr::V4))
    {
        match mesh::dial_mesh(SocketAddr::new(ip, port)).await {
            Ok(s) => {
                let ms = t_dial.elapsed().as_secs_f64() * 1000.0;
                return Ok((OutboundStream::Mesh(s), format!("{proto}-MESH {ip}:{port}"), ms));
            }
            Err(e) => {
                log_line(format!("[{proto}-MESH] {ip}:{port} failed: {e}"));
                return Err(e);
            }
        }
    }
    if allow_direct && is_direct_host(host) {
        match dial_direct_host(host, port).await {
            Ok(s) => {
                let ms = t_dial.elapsed().as_secs_f64() * 1000.0;
                log_line(format!("[{proto}-DIRECT] -> {host}:{port}"));
                return Ok((OutboundStream::Direct(s), format!("{proto}-DIRECT {host}:{port}"), ms));
            }
            Err(e) => {
                log_line(format!("[{proto}-DIRECT] {host}:{port} failed: {e}"));
                return Err(e);
            }
        }
    }
    match dial_vless(host, port).await {
        Ok(s) => {
            let ms = t_dial.elapsed().as_secs_f64() * 1000.0;
            log_line(format!("[{proto}] connected -> {host}:{port}"));
            Ok((OutboundStream::Proxy(s), format!("{proto} {host}:{port}"), ms))
        }
        Err(e) => {
            log_line(format!("[{proto}] dial {host}:{port} failed: {e}"));
            Err(e)
        }
    }
}

async fn handle_socks5_udp_associate(mut conn: TcpStream, atyp: u8) {
    let skip_len = match atyp {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            if conn.read_exact(&mut l).await.is_err() {
                return;
            }
            l[0] as usize + 2
        }
        _ => return,
    };
    let mut discard = vec![0u8; skip_len];
    if conn.read_exact(&mut discard).await.is_err() {
        return;
    }

    let Ok(udp) = tokio::net::UdpSocket::bind("127.0.0.1:0").await else {
        let _ = conn.write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        return;
    };
    let Ok(local_addr) = udp.local_addr() else { return; };
    let port_b = local_addr.port().to_be_bytes();
    let reply = [0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, port_b[0], port_b[1]];
    if conn.write_all(&reply).await.is_err() {
        return;
    }

    let udp = Arc::new(udp);
    let mut buf = PooledSmallBuf::take();
    let mut tcp_buf = [0u8; 64];
    loop {
        tokio::select! {
            r = conn.read(&mut tcp_buf) => {
                if matches!(r, Ok(0) | Err(_)) {
                    break;
                }
            }
            r = udp.recv_from(&mut buf) => {
                let Ok((n, peer)) = r else { break; };
                if n < 10 || buf[2] != 0 {
                    continue;
                }
                let (hdr_len, dst_port) = match buf[3] {
                    0x01 if n >= 10 => (10usize, u16::from_be_bytes([buf[8], buf[9]])),
                    0x04 if n >= 22 => (22usize, u16::from_be_bytes([buf[20], buf[21]])),
                    0x03 if n >= 7 => {
                        let dlen = buf[4] as usize;
                        if n < 7 + dlen {
                            continue;
                        }
                        (7 + dlen, u16::from_be_bytes([buf[5 + dlen], buf[6 + dlen]]))
                    }
                    _ => continue,
                };
                if dst_port != 53 {
                    continue;
                }
                let hdr = buf[..hdr_len].to_vec();
                let query = buf[hdr_len..n].to_vec();
                let u = udp.clone();
                tokio::spawn(async move {
                    if let Ok(Ok(resp)) = pingora_timeout::timeout(
                        Duration::from_secs(6),
                        dns::handle_dns_query(&query),
                    )
                    .await
                        && !resp.is_empty()
                    {
                        let mut out = Vec::with_capacity(hdr.len() + resp.len());
                        out.extend_from_slice(&hdr);
                        out.extend_from_slice(&resp);
                        let _ = u.send_to(&out, peer).await;
                    }
                });
            }
        }
    }
}

async fn handle_http(mut conn: TcpStream, first_byte: u8) {
    let mut buf = PooledHdrBuf::take();
    buf.push(first_byte);
    let mut tmp = [0u8; 1024];
    let (hdr_end, method, target, host_hdr) = loop {
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Complete(end)) => {
                let method = req.method.unwrap_or("").to_string();
                let target = req.path.unwrap_or("").to_string();
                let host_hdr = req
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case("host"))
                    .and_then(|h| std::str::from_utf8(h.value).ok())
                    .map(|s| s.trim().to_string());
                break (end, method, target, host_hdr);
            }
            Ok(httparse::Status::Partial) => {}
            Err(_) => return,
        }
        if buf.len() > 16 * 1024 {
            return;
        }
        match conn.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = split_host_port(&target, 443) else {
            return;
        };
        let Ok((mut remote, label, dial_ms)) = dial_outbound("HTTP", &host, port, true).await else {
            let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            return;
        };
        if conn.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_err() {
            return;
        }
        if buf.len() > hdr_end && remote.write_all(&buf[hdr_end..]).await.is_err() {
            return;
        }
        drop(buf);
        bridge(conn, remote, &label, dial_ms).await;
    } else {
        let Some(host_val) = host_hdr else { return; };
        let Some((host, port)) = split_host_port(&host_val, 80) else {
            return;
        };
        let Ok((mut remote, label, dial_ms)) = dial_outbound("HTTP", &host, port, false).await else {
            let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            return;
        };
        let out_buf = strip_http_proxy_origin(&buf, &target);
        drop(buf);
        if remote.write_all(&out_buf).await.is_err() {
            return;
        }
        drop(out_buf);
        bridge(conn, remote, &label, dial_ms).await;
    }
}

fn strip_http_proxy_origin(raw: &[u8], target: &str) -> Vec<u8> {
    let Some(rest) = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("HTTP://"))
    else {
        return raw.to_vec();
    };
    let origin_path = match rest.find('/') {
        Some(idx) => &rest[idx..],
        None => "/",
    };
    let Some(line_end) = raw.windows(2).position(|w| w == b"\r\n") else {
        return raw.to_vec();
    };
    let first_line = String::from_utf8_lossy(&raw[..line_end]);
    let mut parts = first_line.splitn(3, ' ');
    let (Some(method), Some(_), Some(ver)) = (parts.next(), parts.next(), parts.next()) else {
        return raw.to_vec();
    };
    let mut out = Vec::with_capacity(raw.len());
    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(origin_path.as_bytes());
    out.push(b' ');
    out.extend_from_slice(ver.as_bytes());
    out.extend_from_slice(&raw[line_end..]);
    out
}

pub fn is_server_ip(ip: IpAddr) -> bool {
    RESOLVED_SERVER_IPS
        .read()
        .map(|ips| ips.contains(&ip))
        .unwrap_or(false)
}

pub async fn handle_tun_conn<S>(mut conn: S, dest_addr: SocketAddr)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if is_server_ip(dest_addr.ip()) {
        return;
    }
    if mesh::is_mesh_ip(dest_addr.ip()) {
        let t_dial = Instant::now();
        match mesh::dial_mesh(dest_addr).await {
            Ok(m) => {
                let dial_ms = t_dial.elapsed().as_secs_f64() * 1000.0;
                bridge(conn, m, &format!("TUN-MESH {dest_addr}"), dial_ms).await;
            }
            Err(e) => log_line(format!("[TUN-MESH] {dest_addr} failed: {e}")),
        }
        return;
    }
    if route::global().is_private_ip(dest_addr.ip()) {
        log_line(format!("[TUN-DIRECT] -> {dest_addr}"));
        let t_dial = Instant::now();
        match dial_direct_addr(dest_addr).await {
            Ok(direct) => {
                let dial_ms = t_dial.elapsed().as_secs_f64() * 1000.0;
                bridge(conn, direct, &format!("TUN-DIRECT {dest_addr}"), dial_ms).await;
            }
            Err(e) => log_line(format!("[TUN-DIRECT] {dest_addr} failed: {e}")),
        }
        return;
    }

    let mut initial = if is_server_first_port(dest_addr.port()) {
        None
    } else {
        let mut peek_buf = PooledSmallBuf::take();
        match pingora_timeout::timeout(Duration::from_millis(200), conn.read(&mut peek_buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return,
            Ok(Ok(n)) => Some((peek_buf, n)),
            Err(_) => None,
        }
    };
    let initial_slice: &[u8] = initial.as_ref().map_or(&[], |(b, n)| &b[..*n]);
    let sniffed = sniff_host(initial_slice);
    let action = {
        let base = route::global().decide(sniffed.as_deref(), Some(dest_addr.ip()), Some(dest_addr.port()));
        #[cfg(debug_assertions)]
        {
            if base == config::RouteAction::Proxy
                && (sniffed.as_deref().is_some_and(debug_panel::should_bypass_direct)
                    || debug_panel::should_bypass_direct(&dest_addr.ip().to_string()))
            {
                config::RouteAction::Direct
            } else {
                base
            }
        }
        #[cfg(not(debug_assertions))]
        {
            base
        }
    };
    match action {
        config::RouteAction::Block => {
            log_line(format!(
                "[TUN-BLOCK] -> {}",
                sniffed.as_deref().unwrap_or(&dest_addr.to_string())
            ));
            return;
        }
        config::RouteAction::Direct => {
            let label = sniffed
                .as_deref()
                .map(|h| format!("{h}:{}", dest_addr.port()))
                .unwrap_or_else(|| dest_addr.to_string());
            log_line(format!("[TUN-DIRECT] -> {label} ({dest_addr})"));
            let t_dial = Instant::now();
            match dial_direct_with_fallback(dest_addr, sniffed.as_deref()).await {
                Ok(mut direct) => {
                    let dial_ms = t_dial.elapsed().as_secs_f64() * 1000.0;
                    if let Some((buf, n)) = initial.take()
                        && n > 0
                        && direct.write_all(&buf[..n]).await.is_err()
                    {
                        return;
                    }
                    bridge(conn, direct, &format!("TUN-DIRECT {label}"), dial_ms).await;
                }
                Err(e) => log_line(format!("[TUN-DIRECT] {label} ({dest_addr}) failed: {e}")),
            }
            return;
        }
        config::RouteAction::Proxy => {}
    }

    let host = sniffed.unwrap_or_else(|| dest_addr.ip().to_string());
    let port = dest_addr.port();
    log_line(format!("[TUN-PROXY] -> {host}:{port}"));
    let t_dial = Instant::now();
    let mut remote = match dial_vless(&host, port).await {
        Ok(r) => r,
        Err(e) => {
            log_line(format!("[TUN-PROXY] Failed to dial VLESS for {host}:{port}: {e}"));
            return;
        }
    };
    let dial_ms = t_dial.elapsed().as_secs_f64() * 1000.0;
    if let Some((buf, n)) = initial.take()
        && n > 0
        && remote.write_all(&buf[..n]).await.is_err()
    {
        return;
    }
    bridge(conn, remote, &format!("TUN-PROXY {host}:{port}"), dial_ms).await;
}

fn is_server_first_port(port: u16) -> bool {
    matches!(port, 21 | 22 | 25 | 110 | 143 | 587 | 3306 | 5432)
}

fn sniff_host(data: &[u8]) -> Option<String> {
    sniff_tls_sni(data).or_else(|| sniff_http_host(data))
}

fn sniff_http_host(data: &[u8]) -> Option<String> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    let _ = req.parse(&data[..data.len().min(2048)]).ok()?;
    let h = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("host"))
        .and_then(|h| std::str::from_utf8(h.value).ok())?
        .trim();
    let host = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.split(':').next().unwrap_or("")
    };
    (!host.is_empty() && host.parse::<IpAddr>().is_err()).then(|| host.to_string())
}

fn sniff_tls_sni(data: &[u8]) -> Option<String> {
    if data.len() < 43 || data[0] != 0x16 || data[1] != 0x03 || data[5] != 0x01 {
        return None;
    }
    let mut pos = 43usize;
    let sid_len = *data.get(pos)? as usize;
    pos = pos.checked_add(1 + sid_len)?;
    let cs_len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
    pos = pos.checked_add(2 + cs_len)?;
    let cm_len = *data.get(pos)? as usize;
    pos = pos.checked_add(1 + cm_len)?;
    let ext_total = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
    pos += 2;
    let end = pos.checked_add(ext_total)?.min(data.len());
    while pos + 4 <= end {
        let ext_type = u16::from_be_bytes([data[pos], data[pos + 1]]);
        let ext_len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > end {
            break;
        }
        if ext_type == 0x0000 && ext_len >= 5 {
            let name_type = data[pos + 2];
            let name_len = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize;
            if name_type == 0x00 && 5 + name_len <= ext_len {
                return std::str::from_utf8(&data[pos + 5..pos + 5 + name_len])
                    .ok()
                    .map(str::to_string);
            }
        }
        pos += ext_len;
    }
    None
}

async fn dial_direct_with_fallback(dest_addr: SocketAddr, sniffed_host: Option<&str>) -> io::Result<TcpStream> {
    match dial_direct_addr(dest_addr).await {
        Ok(s) => Ok(s),
        Err(first_err) => {
            let Some(host) = sniffed_host else {
                return Err(first_err);
            };
            let prefer_v6 = !dest_addr.is_ipv6();
            if let Some(bs_ip) = config::global().bootstrap_dns
                && let Ok(alt_ip) = query_bootstrap_udp(bs_ip, host, prefer_v6).await
                && alt_ip.is_ipv6() == prefer_v6
            {
                return dial_direct_addr(SocketAddr::new(alt_ip, dest_addr.port())).await;
            }
            if let Ok(addrs) = tokio::net::lookup_host((host, dest_addr.port())).await
                && let Some(alt) = addrs.into_iter().find(|a| a.is_ipv6() == prefer_v6)
            {
                return dial_direct_addr(alt).await;
            }
            Err(first_err)
        }
    }
}

async fn dial_direct_addr(endpoint: SocketAddr) -> io::Result<TcpStream> {
    dial_direct_addr_timeout(endpoint, Duration::from_secs(6)).await
}

pub(crate) async fn dial_direct_addr_timeout(endpoint: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let domain = if endpoint.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::STREAM, None)?;
    if !endpoint.ip().is_loopback() {
        tun_windows::bind_physical_interface(&sock, domain)?;
    }
    let _ = sock.set_nodelay(true);
    sock.set_nonblocking(true)?;
    let async_sock = TcpSocket::from_std_stream(sock.into());
    let tcp = pingora_timeout::timeout(timeout, async_sock.connect(endpoint))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "direct TCP connect timeout"))??;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

pub async fn resolve_host_ip(host: &str, port: u16) -> io::Result<IpAddr> {
    let clean = host.trim().trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return Ok(ip);
    }
    if let Some(&ip) = config::global().dns_hosts.get(&clean.to_ascii_lowercase()) {
        return Ok(ip);
    }
    if let Some(bs_ip) = config::global().bootstrap_dns
        && let Ok(ip) = query_bootstrap_udp(bs_ip, clean, tun_windows::is_ipv6_only()).await
    {
        return Ok(ip);
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((clean, port)).await?.collect();
    if tun_windows::is_ipv6_only()
        && let Some(v6) = addrs.iter().find(|a| a.is_ipv6())
    {
        return Ok(v6.ip());
    }
    addrs
        .into_iter()
        .next()
        .map(|a| a.ip())
        .ok_or_else(|| io::Error::other(format!("resolve {clean} empty")))
}

async fn query_bootstrap_udp(dns_ip: IpAddr, domain: &str, prefer_v6: bool) -> io::Result<IpAddr> {
    use hickory_proto::op::{Message, MessageType, OpCode, Query};
    use hickory_proto::rr::{Name, RData, RecordType};

    let qtype = if prefer_v6 { RecordType::AAAA } else { RecordType::A };
    let name = Name::from_utf8(domain)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad domain: {e}")))?;
    let mut req = Message::new(0x1234, MessageType::Query, OpCode::Query);
    req.metadata.recursion_desired = true;
    req.add_query(Query::query(name, qtype));
    let pkt = req
        .to_vec()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("dns encode: {e}")))?;

    let domain_fam = if dns_ip.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain_fam, socket2::Type::DGRAM, None)?;
    tun_windows::bind_physical_interface(&sock, domain_fam)?;
    sock.set_nonblocking(true)?;
    let udp = tokio::net::UdpSocket::from_std(sock.into())?;
    udp.send_to(&pkt, SocketAddr::new(dns_ip, 53)).await?;

    let mut resp = [0u8; 512];
    let n = pingora_timeout::timeout(Duration::from_secs(2), udp.recv(&mut resp))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "bootstrap DNS timeout"))??;
    let msg = Message::from_vec(&resp[..n])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bootstrap DNS parse: {e}")))?;
    for ans in &msg.answers {
        match &ans.data {
            RData::A(a) => return Ok(IpAddr::V4(a.0)),
            RData::AAAA(aaaa) => return Ok(IpAddr::V6(aaaa.0)),
            _ => {}
        }
    }
    Err(io::Error::other("bootstrap DNS no answer"))
}

async fn dial_direct_host(host: &str, port: u16) -> io::Result<TcpStream> {
    let clean = host.trim().trim_matches(|c| c == '[' || c == ']');
    let ip = if let Ok(ip) = clean.parse::<IpAddr>() {
        ip
    } else if let Ok(ip) = dns::resolve_domain_ip(clean, tun_windows::is_ipv6_only()).await {
        ip
    } else {
        resolve_host_ip(clean, port).await?
    };
    dial_direct_addr(SocketAddr::new(ip, port)).await
}

#[cfg(debug_assertions)]
fn is_direct_host(host: &str) -> bool {
    route::global().is_direct_host(host) || debug_panel::should_bypass_direct(host)
}

#[cfg(not(debug_assertions))]
fn is_direct_host(host: &str) -> bool {
    route::global().is_direct_host(host)
}

const CONN_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const UPLINK_ONLY_TIMEOUT: Duration = Duration::from_secs(2);
const DOWNLINK_ONLY_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_BUF_LEN: usize = 32 * 1024;
const BRIDGE_BUF_POOL_CAP: usize = 64;
const SMALL_BUF_LEN: usize = 4096;
const SMALL_BUF_POOL_CAP: usize = 64;
const HDR_BUF_INIT_CAP: usize = 1024;
const HDR_BUF_MAX_CAP: usize = 16 * 1024;
const HDR_BUF_POOL_CAP: usize = 64;

static BRIDGE_BUF_POOL: OnceLock<std::sync::Mutex<Vec<Vec<u8>>>> = OnceLock::new();
static SMALL_BUF_POOL: OnceLock<std::sync::Mutex<Vec<Vec<u8>>>> = OnceLock::new();
static HDR_BUF_POOL: OnceLock<std::sync::Mutex<Vec<Vec<u8>>>> = OnceLock::new();

struct PooledFixedBuf<const LEN: usize, const CAP: usize> {
    buf: Vec<u8>,
    pool: &'static OnceLock<std::sync::Mutex<Vec<Vec<u8>>>>,
}

impl<const LEN: usize, const CAP: usize> PooledFixedBuf<LEN, CAP> {
    fn take_from(pool: &'static OnceLock<std::sync::Mutex<Vec<Vec<u8>>>>) -> Self {
        let m = pool.get_or_init(|| std::sync::Mutex::new(Vec::with_capacity(CAP)));
        let buf = m
            .lock()
            .ok()
            .and_then(|mut g| g.pop())
            .unwrap_or_else(|| vec![0u8; LEN]);
        Self { buf, pool }
    }
}

impl<const LEN: usize, const CAP: usize> std::ops::Deref for PooledFixedBuf<LEN, CAP> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf
    }
}

impl<const LEN: usize, const CAP: usize> std::ops::DerefMut for PooledFixedBuf<LEN, CAP> {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }
}

impl<const LEN: usize, const CAP: usize> Drop for PooledFixedBuf<LEN, CAP> {
    fn drop(&mut self) {
        if self.buf.len() == LEN
            && let Some(m) = self.pool.get()
            && let Ok(mut g) = m.lock()
            && g.len() < CAP
        {
            g.push(std::mem::take(&mut self.buf));
        }
    }
}

type PooledSmallBuf = PooledFixedBuf<SMALL_BUF_LEN, SMALL_BUF_POOL_CAP>;
type PooledBridgeBuf = PooledFixedBuf<BRIDGE_BUF_LEN, BRIDGE_BUF_POOL_CAP>;

impl PooledSmallBuf {
    fn take() -> Self {
        Self::take_from(&SMALL_BUF_POOL)
    }
}

impl PooledBridgeBuf {
    fn take() -> Self {
        Self::take_from(&BRIDGE_BUF_POOL)
    }
}

struct PooledHdrBuf(Vec<u8>);

impl PooledHdrBuf {
    fn take() -> Self {
        let pool = HDR_BUF_POOL.get_or_init(|| std::sync::Mutex::new(Vec::with_capacity(HDR_BUF_POOL_CAP)));
        if let Ok(mut g) = pool.lock()
            && let Some(mut buf) = g.pop()
        {
            buf.clear();
            return Self(buf);
        }
        Self(Vec::with_capacity(HDR_BUF_INIT_CAP))
    }
}

impl std::ops::Deref for PooledHdrBuf {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.0
    }
}

impl std::ops::DerefMut for PooledHdrBuf {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl Drop for PooledHdrBuf {
    fn drop(&mut self) {
        if self.0.capacity() <= HDR_BUF_MAX_CAP
            && let Some(pool) = HDR_BUF_POOL.get()
            && let Ok(mut g) = pool.lock()
            && g.len() < HDR_BUF_POOL_CAP
        {
            let mut v = std::mem::take(&mut self.0);
            v.clear();
            g.push(v);
        }
    }
}

async fn bridge<L, R>(local: L, remote: R, label: &str, connect_ms: f64)
where
    L: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + AsyncWrite + Unpin,
{
    #[cfg(not(debug_assertions))]
    let _ = connect_ms;
    #[cfg(debug_assertions)]
    let (outbound, target, host, is_direct, t0, cid) = {
        let mut parts = label.split_whitespace();
        let outbound = parts.next().unwrap_or("proxy");
        let target = parts.next().unwrap_or("unknown");
        let host = target.rsplit_once(':').map(|(a, _)| a).unwrap_or(target);
        let is_direct = outbound.contains("DIRECT");
        let t0 = Instant::now();
        let cid = if debug_panel::capture().is_enabled() {
            Some(debug_panel::capture().next_conn_id())
        } else {
            None
        };
        (outbound, target, host, is_direct, t0, cid)
    };

    let (mut lr, mut lw) = tokio::io::split(local);
    let (mut rr, mut rw) = tokio::io::split(remote);
    let epoch = Instant::now();
    let last_activity_ms = AtomicU64::new(0);
    let up_done = AtomicBool::new(false);
    let down_done = AtomicBool::new(false);
    let aborted = AtomicBool::new(false);
    let state_notify = tokio::sync::Notify::new();
    #[cfg(debug_assertions)]
    let started = AtomicBool::new(false);

    let up_fut = async {
        let mut up = 0u64;
        let mut buf = PooledBridgeBuf::take();
        loop {
            if aborted.load(Ordering::Acquire) {
                break;
            }
            let wait = if down_done.load(Ordering::Acquire) {
                UPLINK_ONLY_TIMEOUT
            } else {
                let elapsed_ms = epoch.elapsed().as_millis() as u64;
                let idle_ms = elapsed_ms.saturating_sub(last_activity_ms.load(Ordering::Relaxed));
                let total_ms = CONN_IDLE_TIMEOUT.as_millis() as u64;
                if idle_ms >= total_ms {
                    break;
                }
                Duration::from_millis(total_ms - idle_ms)
            };
            let read_res = tokio::select! {
                r = pingora_timeout::timeout(wait, lr.read(&mut buf)) => match r {
                    Ok(res) => Some(res),
                    Err(_) => {
                        if down_done.load(Ordering::Acquire) || aborted.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                },
                _ = state_notify.notified(), if !down_done.load(Ordering::Acquire) || aborted.load(Ordering::Acquire) => None,
            };
            let Some(res) = read_res else { continue; };
            match res {
                Ok(0) | Err(_) => {
                    #[cfg(debug_assertions)]
                    if !started.swap(true, Ordering::AcqRel) {
                        debug_panel::metrics().record_connect_start(host, outbound, is_direct, false, connect_ms, None);
                    }
                    let _ = rw.shutdown().await;
                    break;
                }
                Ok(n) => {
                    last_activity_ms.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                    #[cfg(debug_assertions)]
                    {
                        if !started.swap(true, Ordering::AcqRel) {
                            let feat = debug_panel::inspect_initial_payload(&buf[..n]);
                            debug_panel::metrics().record_connect_start(host, outbound, is_direct, false, connect_ms, Some(feat));
                        }
                        if let Some(id) = cid {
                            debug_panel::capture().record_chunk(
                                id,
                                host,
                                "local",
                                target,
                                debug_panel::Direction::ClientToServer,
                                outbound,
                                is_direct,
                                &buf[..n],
                            );
                        }
                    }
                    if rw.write_all(&buf[..n]).await.is_err() {
                        aborted.store(true, Ordering::Release);
                        break;
                    }
                    up += n as u64;
                }
            }
        }
        up_done.store(true, Ordering::Release);
        state_notify.notify_waiters();
        up
    };

    let down_fut = async {
        let mut down = 0u64;
        let mut buf = PooledBridgeBuf::take();
        #[cfg(debug_assertions)]
        let mut first_down = true;
        loop {
            if aborted.load(Ordering::Acquire) {
                break;
            }
            let wait = if up_done.load(Ordering::Acquire) {
                DOWNLINK_ONLY_TIMEOUT
            } else {
                let elapsed_ms = epoch.elapsed().as_millis() as u64;
                let idle_ms = elapsed_ms.saturating_sub(last_activity_ms.load(Ordering::Relaxed));
                let total_ms = CONN_IDLE_TIMEOUT.as_millis() as u64;
                if idle_ms >= total_ms {
                    break;
                }
                Duration::from_millis(total_ms - idle_ms)
            };
            let read_res = tokio::select! {
                r = pingora_timeout::timeout(wait, rr.read(&mut buf)) => match r {
                    Ok(res) => Some(res),
                    Err(_) => {
                        if up_done.load(Ordering::Acquire) || aborted.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                },
                _ = state_notify.notified(), if !up_done.load(Ordering::Acquire) || aborted.load(Ordering::Acquire) => None,
            };
            let Some(res) = read_res else { continue; };
            match res {
                Ok(0) | Err(_) => {
                    let _ = lw.shutdown().await;
                    break;
                }
                Ok(n) => {
                    last_activity_ms.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                    #[cfg(debug_assertions)]
                    {
                        if first_down {
                            first_down = false;
                            debug_panel::metrics().record_ttfb(host, is_direct, t0.elapsed().as_secs_f64() * 1000.0);
                        }
                        if let Some(id) = cid {
                            debug_panel::capture().record_chunk(
                                id,
                                host,
                                "local",
                                target,
                                debug_panel::Direction::ServerToClient,
                                outbound,
                                is_direct,
                                &buf[..n],
                            );
                        }
                    }
                    if lw.write_all(&buf[..n]).await.is_err() {
                        aborted.store(true, Ordering::Release);
                        break;
                    }
                    down += n as u64;
                }
            }
        }
        down_done.store(true, Ordering::Release);
        state_notify.notify_waiters();
        down
    };

    let (up, down) = tokio::join!(up_fut, down_fut);
    TRAFFIC_UP.fetch_add(up, Ordering::Relaxed);
    TRAFFIC_DOWN.fetch_add(down, Ordering::Relaxed);
    #[cfg(debug_assertions)]
    {
        if !started.load(Ordering::Acquire) {
            debug_panel::metrics().record_connect_start(host, outbound, is_direct, false, connect_ms, None);
        }
        let flow = cid.and_then(|id| debug_panel::capture().flow_snapshot(id));
        let dur_ms = t0.elapsed().as_secs_f64() * 1000.0;
        debug_panel::metrics().record_connect_end(host, is_direct, up, down, dur_ms, flow);
    }
    log_line(format!("[{label}] closed up={up}B down={down}B"));
}

async fn resolve_server_ips(host: &str, port: u16) -> io::Result<Vec<IpAddr>> {
    let clean = host.trim().trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    if let Some(&ip) = config::global().dns_hosts.get(&clean.to_ascii_lowercase()) {
        return Ok(vec![ip]);
    }
    let mut v4 = None;
    let mut v6 = None;
    if let Ok(addrs) = tokio::net::lookup_host((clean, port)).await {
        for a in addrs {
            if a.is_ipv4() && v4.is_none() {
                v4 = Some(a.ip());
            } else if a.is_ipv6() && v6.is_none() {
                v6 = Some(a.ip());
            }
        }
    }
    if v4.is_none()
        && let Some(bs) = config::global().bootstrap_dns
        && let Ok(ip) = query_bootstrap_udp(bs, clean, false).await
    {
        v4 = Some(ip);
    }
    if v6.is_none()
        && let Some(bs) = config::global().bootstrap_dns
        && let Ok(ip) = query_bootstrap_udp(bs, clean, true).await
    {
        v6 = Some(ip);
    }
    let mut out = Vec::new();
    if tun_windows::is_ipv6_only() {
        if let Some(ip) = v6 { out.push(ip); }
        if let Some(ip) = v4 { out.push(ip); }
    } else {
        if let Some(ip) = v4 { out.push(ip); }
        if let Some(ip) = v6 { out.push(ip); }
    }
    if out.is_empty() {
        return Err(io::Error::other(format!("resolve {clean} empty")));
    }
    Ok(out)
}

pub async fn dial_raw_websocket() -> io::Result<RawWs> {
    dial_raw_websocket_ed(None).await
}

async fn dial_raw_websocket_ed(early_data_b64: Option<&str>) -> io::Result<RawWs> {
    let cfg = config::global();
    let ips = RESOLVED_SERVER_IPS
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    if ips.is_empty() {
        return Err(io::Error::other("server IP not resolved"));
    }
    dial_raw_websocket_with(&cfg, &ips, &tls_connector(), early_data_b64).await
}

pub async fn dial_vless_with_config(cfg: &config::AppConfig, host: &str, port: u16) -> io::Result<WsWrapper> {
    let ips = resolve_server_ips(&cfg.server_addr, cfg.server_port).await?;
    let tls = build_tls_connector(cfg.allow_insecure);
    let ws = dial_raw_websocket_with(cfg, &ips, &tls, None).await?;
    Ok(wrap_vless(ws, &cfg.uuid, host, port))
}

async fn connect_tcp_endpoint(ip: IpAddr, port: u16) -> io::Result<TcpStream> {
    let endpoint = SocketAddr::new(ip, port);
    let domain = if endpoint.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::STREAM, None)?;
    if !ip.is_loopback() {
        tun_windows::bind_physical_interface(&sock, domain)?;
    }
    let _ = sock.set_nodelay(true);
    sock.set_nonblocking(true)?;
    let async_sock = TcpSocket::from_std_stream(sock.into());
    let tcp = pingora_timeout::timeout(Duration::from_secs(5), async_sock.connect(endpoint))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP connect timeout"))??;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

async fn connect_happy_eyeballs(ips: &[IpAddr], port: u16) -> io::Result<TcpStream> {
    let Some(&first) = ips.first() else {
        return Err(io::Error::other("no server IP"));
    };
    if ips.len() == 1 {
        return connect_tcp_endpoint(first, port).await;
    }
    let second = ips[1];
    let mut f1 = Box::pin(connect_tcp_endpoint(first, port));
    tokio::select! {
        res = &mut f1 => match res {
            Ok(tcp) => Ok(tcp),
            Err(_) => connect_tcp_endpoint(second, port).await,
        },
        _ = tokio::time::sleep(Duration::from_millis(300)) => {
            let mut f2 = Box::pin(connect_tcp_endpoint(second, port));
            tokio::select! {
                res = &mut f1 => match res {
                    Ok(tcp) => Ok(tcp),
                    Err(_) => {
                        let tcp = f2.await?;
                        promote_preferred_server_ip(second);
                        Ok(tcp)
                    }
                },
                res = &mut f2 => match res {
                    Ok(tcp) => {
                        promote_preferred_server_ip(second);
                        Ok(tcp)
                    }
                    Err(_) => f1.await,
                },
            }
        }
    }
}

fn promote_preferred_server_ip(winner: IpAddr) {
    if let Ok(mut ips) = RESOLVED_SERVER_IPS.write()
        && let Some(pos) = ips.iter().position(|&ip| ip == winner)
        && pos > 0
    {
        ips.swap(0, pos);
    }
}

async fn dial_ws_with_path(
    cfg: &config::AppConfig,
    ips: &[IpAddr],
    tls_conn: &TlsConnector,
    ws_path: &str,
    early_data_b64: Option<&str>,
    record_metrics: bool,
) -> io::Result<(RawWs, tokio_tungstenite::tungstenite::handshake::client::Response)> {
    #[cfg(not(debug_assertions))]
    let _ = record_metrics;
    #[cfg(debug_assertions)]
    let t_tcp0 = Instant::now();
    let tcp = match connect_happy_eyeballs(ips, cfg.server_port).await {
        Ok(t) => t,
        Err(e) => {
            #[cfg(debug_assertions)]
            if record_metrics {
                debug_panel::metrics().record_upstream_dial(
                    t_tcp0.elapsed().as_secs_f64() * 1000.0,
                    0.0,
                    0.0,
                    e.kind() == io::ErrorKind::TimedOut,
                    false,
                );
            }
            return Err(e);
        }
    };
    #[cfg(debug_assertions)]
    let (tcp_ms, t_tls0) = (t_tcp0.elapsed().as_secs_f64() * 1000.0, Instant::now());

    let sni = ServerName::try_from(cfg.sni.clone())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid SNI"))?;
    let tcp = OutboundTcp::new(tcp, cfg.fragment);
    let tls = match pingora_timeout::timeout(Duration::from_secs(5), tls_conn.connect(sni, tcp)).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            #[cfg(debug_assertions)]
            if record_metrics {
                debug_panel::metrics().record_upstream_dial(tcp_ms, t_tls0.elapsed().as_secs_f64() * 1000.0, 0.0, false, false);
            }
            return Err(e);
        }
        Err(_) => {
            #[cfg(debug_assertions)]
            if record_metrics {
                debug_panel::metrics().record_upstream_dial(tcp_ms, t_tls0.elapsed().as_secs_f64() * 1000.0, 0.0, false, true);
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timeout"));
        }
    };
    #[cfg(debug_assertions)]
    let (tls_ms, t_ws0) = (t_tls0.elapsed().as_secs_f64() * 1000.0, Instant::now());

    if let Some(ed_b64) = early_data_b64 {
        let mut tls = tls;
        let ws_key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
        let mut raw_req = format!(
            "GET {ws_path} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: {ed_b64}\r\n",
            cfg.ws_host
        );
        for (k, v) in &cfg.ws_headers {
            if !k.contains(['\r', '\n']) && !v.contains(['\r', '\n']) {
                raw_req.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        raw_req.push_str("\r\n");
        pingora_timeout::timeout(Duration::from_secs(5), async {
            tls.write_all(raw_req.as_bytes()).await?;
            tls.flush().await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "WS early-data write timeout"))??;

        let mut resp_buf = PooledHdrBuf::take();
        let mut tmp = [0u8; 1024];
        let hdr_end = pingora_timeout::timeout(Duration::from_secs(5), async {
            loop {
                let n = tls.read(&mut tmp).await?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "WS early-data EOF"));
                }
                resp_buf.extend_from_slice(&tmp[..n]);
                let mut headers = [httparse::EMPTY_HEADER; 64];
                let mut parsed = httparse::Response::new(&mut headers);
                match parsed.parse(&resp_buf) {
                    Ok(httparse::Status::Complete(end)) => {
                        if parsed.code != Some(101) {
                            return Err(io::Error::other(format!(
                                "WS early-data rejected: HTTP {:?}",
                                parsed.code
                            )));
                        }
                        return Ok(end);
                    }
                    Ok(httparse::Status::Partial) => {}
                    Err(e) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("WS early-data bad HTTP: {e}"),
                        ));
                    }
                }
                if resp_buf.len() > 16 * 1024 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "WS response too large"));
                }
            }
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "WS early-data handshake timeout"))??;

        let leftover = if hdr_end < resp_buf.len() {
            resp_buf[hdr_end..].to_vec()
        } else {
            Vec::new()
        };
        drop(resp_buf);
        let ws = WebSocketStream::from_partially_read(
            tls,
            leftover,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        #[cfg(debug_assertions)]
        if record_metrics {
            debug_panel::metrics().record_upstream_dial(tcp_ms, tls_ms, t_ws0.elapsed().as_secs_f64() * 1000.0, false, false);
        }
        return Ok((
            ws,
            tokio_tungstenite::tungstenite::handshake::client::Response::new(None),
        ));
    }

    let ws_url = format!("wss://{}{}", cfg.ws_host, ws_path);
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid WS URL: {e}")))?;
    let host_val = HeaderValue::from_str(&cfg.ws_host)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid Host: {e}")))?;
    req.headers_mut().insert(HOST, host_val);
    for (k, v) in &cfg.ws_headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            req.headers_mut().insert(name, val);
        }
    }

    let pair = match pingora_timeout::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::client_async(req, tls),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            #[cfg(debug_assertions)]
            if record_metrics {
                debug_panel::metrics().record_upstream_dial(tcp_ms, tls_ms, t_ws0.elapsed().as_secs_f64() * 1000.0, false, false);
            }
            return Err(io::Error::other(format!("WS handshake failed: {e}")));
        }
        Err(_) => {
            #[cfg(debug_assertions)]
            if record_metrics {
                debug_panel::metrics().record_upstream_dial(tcp_ms, tls_ms, t_ws0.elapsed().as_secs_f64() * 1000.0, false, true);
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, "WS handshake timeout"));
        }
    };
    #[cfg(debug_assertions)]
    if record_metrics {
        debug_panel::metrics().record_upstream_dial(tcp_ms, tls_ms, t_ws0.elapsed().as_secs_f64() * 1000.0, false, false);
    }

    Ok(pair)
}

async fn dial_raw_websocket_with(
    cfg: &config::AppConfig,
    ips: &[IpAddr],
    tls_conn: &TlsConnector,
    early_data_b64: Option<&str>,
) -> io::Result<RawWs> {
    dial_ws_with_path(cfg, ips, tls_conn, &cfg.ws_path, early_data_b64, true)
        .await
        .map(|(ws, _)| ws)
}

pub(crate) async fn dial_ws_custom_path(path_and_query: &str) -> io::Result<(RawWs, bool)> {
    let cfg = config::global();
    let ips = RESOLVED_SERVER_IPS
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    if ips.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "server IPs not resolved"));
    }
    let tls_conn = tls_connector();
    let (ws, resp) = dial_ws_with_path(&cfg, &ips, &tls_conn, path_and_query, None, false).await?;
    let has_mesh = resp
        .headers()
        .get("x-mesh")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    Ok((ws, has_mesh))
}

pub(crate) fn build_vless_header(uuid: &[u8; 16], host: &str, port: u16) -> Vec<u8> {
    let mut header = Vec::with_capacity(64);
    header.push(0x00);
    header.extend_from_slice(uuid);
    header.push(0x00);
    header.push(0x01);
    header.extend_from_slice(&port.to_be_bytes());

    let clean = host.trim_matches(|c| c == '[' || c == ']');
    match clean.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            header.push(0x01);
            header.extend_from_slice(&v4.octets());
        }
        Ok(IpAddr::V6(v6)) => {
            header.push(0x03);
            header.extend_from_slice(&v6.octets());
        }
        Err(_) => {
            let b = clean.as_bytes();
            header.push(0x02);
            header.push(b.len() as u8);
            header.extend_from_slice(b);
        }
    }
    header
}

fn wrap_vless(ws: RawWs, uuid: &[u8; 16], host: &str, port: u16) -> WsWrapper {
    WsWrapper::new(ws, build_vless_header(uuid, host, port))
}

pub async fn dial_vless(host: &str, port: u16) -> io::Result<WsWrapper> {
    let cfg = config::global();
    let header = build_vless_header(&cfg.uuid, host, port);
    if let Some(ws) = pool::try_take().await {
        return Ok(WsWrapper::new(ws, header));
    }
    if cfg.ws_ed > 0 {
        return Ok(WsWrapper::new_early_data(header, cfg.ws_ed));
    }

    #[cfg(debug_assertions)]
    let (tid, t0) = {
        let target = format!("{host}:{port}");
        let tid = debug_panel::metrics().start_trace(host, &target, "vless");
        debug_panel::metrics().update_trace_meta(tid, Some(host), Some("proxy"), Some("proxy"), None);
        (tid, Instant::now())
    };
    let ws = match pool::take_or_dial().await {
        Ok(ws) => {
            #[cfg(debug_assertions)]
            {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                debug_panel::metrics().add_trace_step(tid, "WS/TLS 建连或复用", 0.0, ms, "ready");
                debug_panel::metrics().finish_trace(tid, ms, None);
            }
            ws
        }
        Err(e) => {
            #[cfg(debug_assertions)]
            {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let msg = e.to_string();
                debug_panel::metrics().finish_trace(tid, ms, Some(&msg));
                debug_panel::metrics().record_connect_failed(host, "proxy", false, ms, &msg);
            }
            return Err(e);
        }
    };
    Ok(WsWrapper::new(ws, header))
}

pub struct DirectWsStream {
    ws: RawWs,
    pending_header: Option<Vec<u8>>,
    header_parsed: bool,
    header_buf: Vec<u8>,
    read_buf: Vec<u8>,
    read_pos: usize,
    flushing_len: Option<usize>,
    pending_pong: Option<Vec<u8>>,
}

impl DirectWsStream {
    pub(crate) fn new(ws: RawWs, pending_header: Option<Vec<u8>>, strip_vless_resp: bool) -> Self {
        Self {
            ws,
            pending_header,
            header_parsed: !strip_vless_resp,
            header_buf: Vec::new(),
            read_buf: Vec::new(),
            read_pos: 0,
            flushing_len: None,
            pending_pong: None,
        }
    }
}

impl AsyncRead for DirectWsStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.read_pos < self.read_buf.len() {
            let avail = &self.read_buf[self.read_pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.read_pos += n;
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }

        loop {
            if self.pending_pong.is_some()
                && let Poll::Ready(Ok(())) = Pin::new(&mut self.ws).poll_ready(cx)
                && let Some(p) = self.pending_pong.take()
            {
                let _ = Pin::new(&mut self.ws).start_send(Message::Pong(p));
                let _ = Pin::new(&mut self.ws).poll_flush(cx);
            }

            match Pin::new(&mut self.ws).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) | Poll::Ready(Some(Ok(Message::Close(_)))) => {
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Err(io::Error::other(e.to_string())));
                }
                Poll::Ready(Some(Ok(Message::Ping(p)))) => {
                    if let Poll::Ready(Ok(())) = Pin::new(&mut self.ws).poll_ready(cx) {
                        let _ = Pin::new(&mut self.ws).start_send(Message::Pong(p));
                        let _ = Pin::new(&mut self.ws).poll_flush(cx);
                    } else {
                        self.pending_pong = Some(p);
                    }
                }
                Poll::Ready(Some(Ok(Message::Binary(bin)))) => {
                    if self.header_parsed {
                        if bin.is_empty() {
                            continue;
                        }
                        let n = bin.len().min(buf.remaining());
                        buf.put_slice(&bin[..n]);
                        if n < bin.len() {
                            self.read_buf = bin;
                            self.read_pos = n;
                        }
                        return Poll::Ready(Ok(()));
                    }

                    if self.header_buf.is_empty() && bin.len() >= 2 {
                        let hdr_len = 2 + bin[1] as usize;
                        if bin.len() >= hdr_len {
                            self.header_parsed = true;
                            if bin.len() == hdr_len {
                                continue;
                            }
                            let payload = &bin[hdr_len..];
                            let n = payload.len().min(buf.remaining());
                            buf.put_slice(&payload[..n]);
                            if n < payload.len() {
                                self.read_buf = bin;
                                self.read_pos = hdr_len + n;
                            }
                            return Poll::Ready(Ok(()));
                        }
                    }

                    self.header_buf.extend_from_slice(&bin);
                    if self.header_buf.len() >= 2 {
                        let hdr_len = 2 + self.header_buf[1] as usize;
                        if self.header_buf.len() >= hdr_len {
                            self.header_parsed = true;
                            let total = self.header_buf.len();
                            if total == hdr_len {
                                self.header_buf.clear();
                                continue;
                            }
                            let payload = &self.header_buf[hdr_len..];
                            let n = payload.len().min(buf.remaining());
                            buf.put_slice(&payload[..n]);
                            if n < payload.len() {
                                self.read_buf = std::mem::take(&mut self.header_buf);
                                self.read_pos = hdr_len + n;
                            } else {
                                self.header_buf.clear();
                            }
                            return Poll::Ready(Ok(()));
                        }
                    }
                }
                Poll::Ready(Some(Ok(_))) => {}
            }
        }
    }
}

impl AsyncWrite for DirectWsStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if let Some(n) = self.flushing_len {
            return match Pin::new(&mut self.ws).poll_flush(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(e)) => {
                    self.flushing_len = None;
                    Poll::Ready(Err(io::Error::other(e.to_string())))
                }
                Poll::Ready(Ok(())) => {
                    self.flushing_len = None;
                    Poll::Ready(Ok(n))
                }
            };
        }

        if self.pending_pong.is_some() {
            match Pin::new(&mut self.ws).poll_ready(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(io::Error::other(e.to_string()))),
                Poll::Ready(Ok(())) => {
                    if let Some(p) = self.pending_pong.take()
                        && let Err(e) = Pin::new(&mut self.ws).start_send(Message::Pong(p))
                    {
                        return Poll::Ready(Err(io::Error::other(e.to_string())));
                    }
                }
            }
        }

        match Pin::new(&mut self.ws).poll_ready(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(io::Error::other(e.to_string()))),
            Poll::Ready(Ok(())) => {}
        }

        let frame = if let Some(mut hdr) = self.pending_header.take() {
            hdr.extend_from_slice(buf);
            hdr
        } else {
            buf.to_vec()
        };
        if let Err(e) = Pin::new(&mut self.ws).start_send(Message::Binary(frame)) {
            return Poll::Ready(Err(io::Error::other(e.to_string())));
        }

        match Pin::new(&mut self.ws).poll_flush(cx) {
            Poll::Pending => {
                self.flushing_len = Some(buf.len());
                Poll::Pending
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(io::Error::other(e.to_string()))),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(buf.len())),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_flush(cx)
            .map_err(|e| io::Error::other(e.to_string()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_close(cx)
            .map_err(|e| io::Error::other(e.to_string()))
    }
}

type EarlyDataDialFut = Pin<Box<dyn Future<Output = io::Result<RawWs>> + Send>>;

pub enum WsWrapper {
    Direct(Box<DirectWsStream>),
    PendingEarlyData {
        vless_header: Vec<u8>,
        max_ed: usize,
        read_waker: Option<std::task::Waker>,
    },
    DialingEarlyData {
        fut: EarlyDataDialFut,
        pending_len: usize,
        read_waker: Option<std::task::Waker>,
    },
}

impl WsWrapper {
    fn new(ws: RawWs, vless_header: Vec<u8>) -> Self {
        Self::Direct(Box::new(DirectWsStream::new(ws, Some(vless_header), true)))
    }

    fn new_early_data(vless_header: Vec<u8>, max_ed: usize) -> Self {
        Self::PendingEarlyData {
            vless_header,
            max_ed,
            read_waker: None,
        }
    }

    fn poll_early_data_dial(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Self::DialingEarlyData {
            fut,
            pending_len,
            read_waker,
        } = self
        else {
            return Poll::Ready(Ok(0));
        };
        match fut.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(ws)) => {
                let n = *pending_len;
                let waker = read_waker.take();
                *self = Self::Direct(Box::new(DirectWsStream::new(ws, None, true)));
                if let Some(w) = waker {
                    w.wake();
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => {
                if let Some(w) = read_waker.take() {
                    w.wake();
                }
                Poll::Ready(Err(e))
            }
        }
    }
}

impl AsyncRead for WsWrapper {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            WsWrapper::Direct(s) => Pin::new(&mut **s).poll_read(cx, buf),
            WsWrapper::PendingEarlyData { read_waker, .. }
            | WsWrapper::DialingEarlyData { read_waker, .. } => {
                *read_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl AsyncWrite for WsWrapper {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match &mut *self {
            WsWrapper::Direct(s) => Pin::new(&mut **s).poll_write(cx, buf),
            WsWrapper::PendingEarlyData {
                vless_header,
                max_ed,
                read_waker,
            } => {
                let mut combined = Vec::with_capacity(vless_header.len() + buf.len());
                combined.extend_from_slice(vless_header);
                combined.extend_from_slice(buf);
                let ed_len = combined.len().min(*max_ed);
                let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&combined[..ed_len]);
                let overflow = combined[ed_len..].to_vec();
                let waker = read_waker.take();
                let fut: EarlyDataDialFut = Box::pin(async move {
                    let mut ws = dial_raw_websocket_ed(Some(&b64)).await?;
                    if !overflow.is_empty() {
                        ws.send(Message::Binary(overflow))
                            .await
                            .map_err(|e| io::Error::other(e.to_string()))?;
                    }
                    Ok(ws)
                });
                *self = WsWrapper::DialingEarlyData {
                    fut,
                    pending_len: buf.len(),
                    read_waker: waker,
                };
                self.poll_early_data_dial(cx)
            }
            WsWrapper::DialingEarlyData { .. } => self.poll_early_data_dial(cx),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            WsWrapper::Direct(s) => Pin::new(&mut **s).poll_flush(cx),
            WsWrapper::PendingEarlyData { .. } => Poll::Ready(Ok(())),
            WsWrapper::DialingEarlyData { .. } => self.poll_early_data_dial(cx).map_ok(|_| ()),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            WsWrapper::Direct(s) => Pin::new(&mut **s).poll_shutdown(cx),
            WsWrapper::PendingEarlyData { .. } | WsWrapper::DialingEarlyData { .. } => Poll::Ready(Ok(())),
        }
    }
}

fn split_host_port(raw: &str, default_port: u16) -> Option<(String, u16)> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return Some((host.to_string(), port));
    }
    if let Some((h, p)) = raw.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
    {
        return Some((h.to_string(), port));
    }
    (!raw.is_empty()).then(|| (raw.to_string(), default_port))
}
