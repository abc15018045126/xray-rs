use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, ServerConfig, SignatureScheme};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::Message;

use crate::{RawWs, build_vless_header, config, dial_direct_addr_timeout, dial_ws_custom_path, log_line};

const HUB_HEARTBEAT: Duration = Duration::from_secs(90);
const HUB_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const HUB_RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
const DIRECT_PROBE_TIMEOUT: Duration = Duration::from_millis(350);
const DIRECT_BLACKLIST_TTL: Duration = Duration::from_secs(300);
const PIPE_READY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PeerInfo {
    pub id: String,
    pub name: String,
    pub vip: Ipv4Addr,
    pub port: u16,
    #[serde(default)]
    pub addrs: Vec<IpAddr>,
    #[serde(default)]
    pub fp: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "t")]
enum HubMsg {
    #[serde(rename = "hello")]
    Hello {
        id: String,
        name: String,
        vip: Ipv4Addr,
        port: u16,
        addrs: Vec<IpAddr>,
        fp: String,
    },
    #[serde(rename = "sync")]
    Sync { from: String },
    #[serde(rename = "pipe")]
    Pipe {
        from: String,
        to: String,
        sid: String,
    },
}

#[derive(Debug, Clone)]
enum DirectState {
    Unknown,
    Reachable(SocketAddr),
    FailedUntil(Instant),
}

#[derive(Debug, Clone)]
struct PeerState {
    info: PeerInfo,
    direct: DirectState,
    direct_ms: Option<f64>,
    cf_relay_ms: Option<f64>,
    last_seen: Instant,
}

struct LocalTlsIdentity {
    acceptor: TlsAcceptor,
    fp_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshPeerSnapshot {
    pub id: String,
    pub name: String,
    pub vip: Ipv4Addr,
    pub port: u16,
    pub addrs: Vec<IpAddr>,
    pub active_path: String,
    pub direct_state: String,
    pub direct_ms: Option<f64>,
    pub cf_relay_ms: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshRouteMode {
    Auto = 0,
    DirectOnly = 1,
    CfRelayOnly = 2,
}

impl MeshRouteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::DirectOnly => "direct",
            Self::CfRelayOnly => "cf",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "adaptive" => Some(Self::Auto),
            "direct" | "direct_only" | "p2p" => Some(Self::DirectOnly),
            "cf" | "relay" | "cf_only" | "cf-relay" => Some(Self::CfRelayOnly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshSnapshot {
    pub hub_connected: bool,
    pub hub_rtt_ms: Option<f64>,
    pub route_mode: String,
    pub id: String,
    pub name: String,
    pub vip: Ipv4Addr,
    pub listen_port: u16,
    pub local_addrs: Vec<IpAddr>,
    pub peers: Vec<MeshPeerSnapshot>,
}

static PEERS: OnceLock<RwLock<HashMap<Ipv4Addr, PeerState>>> = OnceLock::new();
static CTRL_TX: OnceLock<RwLock<Option<mpsc::UnboundedSender<String>>>> = OnceLock::new();
static LOCAL_PORT: AtomicU16 = AtomicU16::new(0);
static HUB_RTT_MS_BITS: AtomicU64 = AtomicU64::new(0);
static MESH_ROUTE_MODE: AtomicU8 = AtomicU8::new(0);

pub fn route_mode() -> MeshRouteMode {
    match MESH_ROUTE_MODE.load(Ordering::Relaxed) {
        1 => MeshRouteMode::DirectOnly,
        2 => MeshRouteMode::CfRelayOnly,
        _ => MeshRouteMode::Auto,
    }
}

pub fn set_route_mode(mode: MeshRouteMode) {
    MESH_ROUTE_MODE.store(mode as u8, Ordering::Relaxed);
    log_line(format!("[MESH] route mode switched to {}", mode.as_str()));
}
static LISTENER_TASK: OnceLock<RwLock<Option<tokio::task::JoinHandle<()>>>> = OnceLock::new();
static MESH_PREFIX_SLOT: OnceLock<AtomicU32> = OnceLock::new();
static MY_VIP: OnceLock<AtomicU32> = OnceLock::new();
static LOCAL_TLS: OnceLock<LocalTlsIdentity> = OnceLock::new();

fn pack_prefix(p: [u8; 3]) -> u32 {
    u32::from_be_bytes([p[0], p[1], p[2], 0])
}

fn unpack_prefix(v: u32) -> [u8; 3] {
    let b = v.to_be_bytes();
    [b[0], b[1], b[2]]
}

fn listener_task_slot() -> &'static RwLock<Option<tokio::task::JoinHandle<()>>> {
    LISTENER_TASK.get_or_init(|| RwLock::new(None))
}

fn peers_map() -> &'static RwLock<HashMap<Ipv4Addr, PeerState>> {
    PEERS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn ctrl_tx_slot() -> &'static RwLock<Option<mpsc::UnboundedSender<String>>> {
    CTRL_TX.get_or_init(|| RwLock::new(None))
}

fn mesh_prefix_atomic() -> &'static AtomicU32 {
    MESH_PREFIX_SLOT.get_or_init(|| {
        AtomicU32::new(pack_prefix(choose_adaptive_prefix(
            &crate::tun_windows::detect_used_v4_prefixes(),
        )))
    })
}

pub fn mesh_prefix() -> [u8; 3] {
    unpack_prefix(mesh_prefix_atomic().load(Ordering::Relaxed))
}

fn choose_adaptive_prefix(used: &[[u8; 3]]) -> [u8; 3] {
    if let Ok(val) = std::env::var("MINI_VLESS_MESH_IP")
        && let Ok(v4) = val.trim().parse::<Ipv4Addr>()
    {
        let o = v4.octets();
        return [o[0], o[1], o[2]];
    }
    let seed = fnv1a_64(room_id_hex().as_bytes());
    let base = 64u8 + (seed % 190) as u8; // 100.64.64..=253.0/24 (RFC 6598 CGNAT)
    for offset in 0u8..190 {
        let third = 64u8 + ((base - 64 + offset) % 190);
        let cand = [100, 64, third];
        if !used.contains(&cand) {
            return cand;
        }
    }
    let b2 = 65u8 + ((seed >> 8) % 63) as u8; // 100.65..=127.x.0/24
    for offset in 0u8..190 {
        let third = 1u8 + (((seed >> 16) as u8).wrapping_add(offset) % 253);
        let cand = [100, b2, third];
        if !used.contains(&cand) {
            return cand;
        }
    }
    [100, 64, base]
}

fn my_vip_atomic() -> &'static AtomicU32 {
    MY_VIP.get_or_init(|| AtomicU32::new(u32::from(default_my_vip())))
}

fn local_tls() -> &'static LocalTlsIdentity {
    LOCAL_TLS.get_or_init(|| {
        let ck = rcgen::generate_simple_self_signed(vec!["mesh.local".to_string()])
            .expect("generate self-signed mesh cert");
        let cert_der = ck.cert.der().clone();
        let fp_hex = hex_slice(&sha256(cert_der.as_ref()));
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let cfg = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("mesh tls server versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .expect("mesh tls server cert");
        LocalTlsIdentity {
            acceptor: TlsAcceptor::from(Arc::new(cfg)),
            fp_hex,
        }
    })
}

#[derive(Debug)]
struct PinnedCertVerifier {
    expected_fp: [u8; 32],
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if sha256(end_entity.as_ref()) == self.expected_fp {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

static PINNED_TLS_CACHE: OnceLock<std::sync::Mutex<HashMap<[u8; 32], TlsConnector>>> = OnceLock::new();

fn build_pinned_tls_connector(fp_hex: &str) -> io::Result<TlsConnector> {
    let expected_fp = parse_hex_32(fp_hex)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid peer cert fingerprint"))?;
    let cache = PINNED_TLS_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Ok(g) = cache.lock()
        && let Some(conn) = g.get(&expected_fp)
    {
        return Ok(conn.clone());
    }
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let cfg = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier { expected_fp }))
        .with_no_client_auth();
    let conn = TlsConnector::from(Arc::new(cfg));
    if let Ok(mut g) = cache.lock() {
        if g.len() >= 64 {
            g.clear();
        }
        g.insert(expected_fp, conn.clone());
    }
    Ok(conn)
}

pub fn is_mesh_ip(ip: IpAddr) -> bool {
    let IpAddr::V4(v4) = ip else {
        return false;
    };
    let p = mesh_prefix();
    let o = v4.octets();
    o[0] == p[0] && o[1] == p[1] && o[2] == p[2] && o[3] != 0 && o[3] != 255
}

pub fn is_reachable_mesh_ip(ip: IpAddr) -> bool {
    let IpAddr::V4(v4) = ip else {
        return false;
    };
    if !is_mesh_ip(IpAddr::V4(v4)) {
        return false;
    }
    if v4 == my_vip() {
        return true;
    }
    peers_map().read().ok().is_some_and(|g| g.contains_key(&v4))
}

pub fn my_vip() -> Ipv4Addr {
    Ipv4Addr::from(my_vip_atomic().load(Ordering::Relaxed))
}

fn default_my_vip() -> Ipv4Addr {
    if let Ok(val) = std::env::var("MINI_VLESS_MESH_IP")
        && let Ok(v4) = val.trim().parse::<Ipv4Addr>()
    {
        let o = v4.octets();
        if o[3] != 0 && o[3] != 255 {
            return v4;
        }
    }
    let p = mesh_prefix();
    let h = fnv1a_64(my_device_id().as_bytes());
    let octet = ((h % 254) as u8) + 1;
    Ipv4Addr::new(p[0], p[1], p[2], octet)
}

pub fn snapshot() -> MeshSnapshot {
    let hub_connected = ctrl_tx_slot()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|tx| !tx.is_closed()))
        .unwrap_or(false);
    let listen_port = LOCAL_PORT.load(Ordering::Relaxed);
    let local_addrs = crate::tun_windows::detect_physical_direct_ips();
    let now = Instant::now();
    let mut peers = Vec::new();
    if let Ok(guard) = peers_map().read() {
        for st in guard.values() {
            let (active_path, direct_state) = match st.direct {
                DirectState::Unknown => ("unknown".to_string(), "unknown".to_string()),
                DirectState::Reachable(ep) => ("direct".to_string(), format!("direct({ep})")),
                DirectState::FailedUntil(until) => {
                    if until > now {
                        ("cf-relay".to_string(), format!("cf-fallback({}s)", (until - now).as_secs()))
                    } else {
                        ("unknown".to_string(), "unknown".to_string())
                    }
                }
            };
            peers.push(MeshPeerSnapshot {
                id: st.info.id.clone(),
                name: st.info.name.clone(),
                vip: st.info.vip,
                port: st.info.port,
                addrs: st.info.addrs.clone(),
                active_path,
                direct_state,
                direct_ms: st.direct_ms,
                cf_relay_ms: st.cf_relay_ms,
            });
        }
    }
    peers.sort_by_key(|p| p.vip);
    let hub_bits = HUB_RTT_MS_BITS.load(Ordering::Relaxed);
    let hub_rtt_ms = (hub_bits != 0).then(|| f64::from_bits(hub_bits));
    MeshSnapshot {
        hub_connected,
        hub_rtt_ms,
        route_mode: route_mode().as_str().to_string(),
        id: my_device_id(),
        name: my_device_name(),
        vip: my_vip(),
        listen_port,
        local_addrs,
        peers,
    }
}

fn my_device_name() -> String {
    if let Ok(name) = std::env::var("MINI_VLESS_MESH_NAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows".to_string())
    }
    #[cfg(not(windows))]
    {
        if let Ok(prop) = std::fs::read_to_string("/system/build.prop") {
            for prefix in ["ro.product.model=", "ro.product.device="] {
                if let Some(line) = prop.lines().find(|l| l.starts_with(prefix)) {
                    let val = line.trim_start_matches(prefix).trim();
                    if !val.is_empty() {
                        return val.to_string();
                    }
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        if let Ok(host) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            let h = host.trim();
            if !h.is_empty() && h != "localhost" {
                return h.to_string();
            }
        }
        "android".to_string()
    }
}

fn my_device_id() -> String {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let mut seed = my_device_name();
        #[cfg(windows)]
        {
            if let Ok(user) = std::env::var("USERNAME") {
                seed.push(':');
                seed.push_str(&user);
            }
        }
        #[cfg(not(windows))]
        {
            let mut got_fp = false;
            if let Ok(prop) = std::fs::read_to_string("/system/build.prop")
                && let Some(line) = prop.lines().find(|l| l.starts_with("ro.build.fingerprint="))
            {
                seed.push(':');
                seed.push_str(line.trim());
                got_fp = true;
            }
            if !got_fp {
                let rnd: u64 = rand::thread_rng().r#gen();
                seed.push_str(&format!(":{rnd:016x}"));
            }
        }
        let d = sha256(seed.as_bytes());
        hex_slice(&d[..8])
    })
    .clone()
}

fn room_id_hex() -> String {
    let mut input = Vec::with_capacity(26);
    input.extend_from_slice(b"mesh-room:");
    input.extend_from_slice(&config::global().uuid);
    let d = sha256(&input);
    hex_slice(&d[..16])
}

pub fn resolve_mesh_domain(host: &str) -> Option<Ipv4Addr> {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let label = lower.strip_suffix(".mesh")?;
    if label.is_empty() {
        return None;
    }
    if label == my_device_name().to_ascii_lowercase() {
        return Some(my_vip());
    }
    let guard = peers_map().read().ok()?;
    for (vip, st) in guard.iter() {
        if st.info.name.eq_ignore_ascii_case(label) || st.info.id.eq_ignore_ascii_case(label) {
            return Some(*vip);
        }
    }
    None
}

pub fn clear() {
    if let Ok(mut map) = peers_map().write() {
        map.clear();
    }
    if let Ok(mut slot) = ctrl_tx_slot().write() {
        *slot = None;
    }
    if let Ok(mut t) = listener_task_slot().write()
        && let Some(h) = t.take()
    {
        h.abort();
    }
    LOCAL_PORT.store(0, Ordering::Relaxed);
}

pub fn start() -> Vec<tokio::task::JoinHandle<()>> {
    if std::env::var("MINI_VLESS_MESH_DISABLE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return Vec::new();
    }
    if let Ok(val) = std::env::var("MINI_VLESS_MESH_MODE")
        && let Some(m) = MeshRouteMode::parse(&val)
    {
        MESH_ROUTE_MODE.store(m as u8, Ordering::Relaxed);
    }
    let used = crate::tun_windows::detect_used_v4_prefixes();
    let chosen = choose_adaptive_prefix(&used);
    mesh_prefix_atomic().store(pack_prefix(chosen), Ordering::Relaxed);
    my_vip_atomic().store(u32::from(default_my_vip()), Ordering::Relaxed);
    let hub_task = tokio::spawn(async {
        hub_loop().await;
    });
    vec![hub_task]
}

fn bind_dual_stack_listener() -> io::Result<TcpListener> {
    if let Ok(sock) = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)
        && sock.set_only_v6(false).is_ok()
        && sock.set_reuse_address(true).is_ok()
        && sock.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0).into()).is_ok()
        && sock.listen(128).is_ok()
        && sock.set_nonblocking(true).is_ok()
        && let Ok(listener) = TcpListener::from_std(sock.into())
    {
        return Ok(listener);
    }
    let std_l = std::net::TcpListener::bind("0.0.0.0:0")?;
    std_l.set_nonblocking(true)?;
    TcpListener::from_std(std_l)
}

fn ensure_direct_listener_started() {
    if LOCAL_PORT.load(Ordering::Relaxed) != 0 {
        return;
    }
    let listener = match bind_dual_stack_listener() {
        Ok(l) => l,
        Err(e) => {
            log_line(format!("[MESH] direct listener bind failed: {e}"));
            return;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    LOCAL_PORT.store(port, Ordering::Relaxed);
    let acceptor = local_tls().acceptor.clone();
    log_line(format!(
        "[MESH] direct TLS+VLESS dual-stack listener on :{port} (vip={} name={})",
        my_vip(),
        my_device_name()
    ));
    let handle = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer_addr)) => {
                    let _ = stream.set_nodelay(true);
                    let acc = acceptor.clone();
                    tokio::spawn(async move {
                        let tls = match pingora_timeout::timeout(Duration::from_secs(5), acc.accept(stream)).await {
                            Ok(Ok(t)) => t,
                            _ => return,
                        };
                        handle_vless_server_stream(tls, format!("MESH-IN-DIRECT {peer_addr}")).await;
                    });
                }
                Err(_) => break,
            }
        }
    });
    if let Ok(mut slot) = listener_task_slot().write() {
        if let Some(prev) = slot.replace(handle) {
            prev.abort();
        }
    }
}

async fn hub_loop() {
    loop {
        let room = room_id_hex();
        let path = format!("/mesh/hub?room={room}");
        let t_hub = Instant::now();
        match dial_ws_custom_path(&path).await {
            Ok((mut ws, has_mesh)) => {
                if !has_mesh {
                    let _ = ws.close(None).await;
                    log_line("[MESH] Server does not advertise X-Mesh: 1, mesh disabled for this node");
                    return;
                }
                let hub_ms = (t_hub.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                HUB_RTT_MS_BITS.store(hub_ms.to_bits(), Ordering::Relaxed);
                ensure_direct_listener_started();
                log_line(format!(
                    "[MESH] Hub connected in {hub_ms:.1}ms (vip={} id={} name={})",
                    my_vip(),
                    my_device_id(),
                    my_device_name()
                ));
                run_hub_session(ws, &room).await;
                if let Ok(mut slot) = ctrl_tx_slot().write() {
                    *slot = None;
                }
                if let Ok(mut map) = peers_map().write() {
                    map.clear();
                }
                log_line("[MESH] Hub disconnected, reconnecting...");
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("HTTP error: 200")
                    || msg.contains("HTTP error: 400")
                    || msg.contains("HTTP error: 404")
                    || msg.contains("HTTP error: 500")
                {
                    log_line(format!("[MESH] Server does not support /mesh/hub ({msg}), mesh disabled"));
                    return;
                }
                log_line(format!("[MESH] Hub connect failed: {msg}"));
            }
        }
        tokio::time::sleep(HUB_RECONNECT_INTERVAL).await;
    }
}

fn build_hello_json() -> String {
    let port = LOCAL_PORT.load(Ordering::Relaxed);
    let addrs = crate::tun_windows::detect_physical_direct_ips();
    serde_json::to_string(&HubMsg::Hello {
        id: my_device_id(),
        name: my_device_name(),
        vip: my_vip(),
        port,
        addrs,
        fp: local_tls().fp_hex.clone(),
    })
    .unwrap_or_default()
}

fn send_hub_text(txt: String) -> bool {
    ctrl_tx_slot()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|tx| tx.send(txt).is_ok()))
        .unwrap_or(false)
}

async fn run_hub_session(ws: RawWs, room: &str) {
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    if let Ok(mut slot) = ctrl_tx_slot().write() {
        *slot = Some(tx);
    }

    let mut hb = tokio::time::interval(HUB_HEARTBEAT);
    hb.tick().await;
    let mut awaiting_pong: Option<Instant> = None;

    loop {
        let idle_deadline = awaiting_pong.map(|t| t + HUB_IDLE_TIMEOUT);
        tokio::select! {
            _ = hb.tick() => {
                if sink.send(Message::Text("ping".into())).await.is_err() {
                    break;
                }
                if awaiting_pong.is_none() {
                    awaiting_pong = Some(Instant::now());
                }
            }
            _ = async {
                if let Some(dl) = idle_deadline {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(dl)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                log_line("[MESH] Hub ping timeout (60s), reconnecting");
                break;
            }
            Some(out_txt) = rx.recv() => {
                if sink.send(Message::Text(out_txt.into())).await.is_err() {
                    break;
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Text(txt))) => {
                        awaiting_pong = None;
                        let s = txt.as_str();
                        if s == "pong" {
                            continue;
                        }
                        if s == "peer_join" {
                            let hello = build_hello_json();
                            if sink.send(Message::Text(hello.into())).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if s == "peer_leave" {
                            let cutoff = Instant::now();
                            let hello = build_hello_json();
                            if sink.send(Message::Text(hello.into())).await.is_err() {
                                break;
                            }
                            tokio::spawn(async move {
                                tokio::time::sleep(HUB_RECONNECT_INTERVAL).await;
                                if let Ok(mut map) = peers_map().write() {
                                    map.retain(|_, st| st.last_seen >= cutoff);
                                }
                            });
                            continue;
                        }
                        handle_hub_json(s, room);
                    }
                    Some(Ok(Message::Ping(p))) => {
                        awaiting_pong = None;
                        let _ = sink.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Pong(_))) => {
                        awaiting_pong = None;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }
}

fn handle_hub_json(raw: &str, room: &str) {
    let Ok(msg) = serde_json::from_str::<HubMsg>(raw) else {
        return;
    };
    match msg {
        HubMsg::Hello { id, name, vip, port, addrs, fp } => {
            if id == my_device_id() {
                return;
            }
            let my_id = my_device_id();
            let peer_prefix = [vip.octets()[0], vip.octets()[1], vip.octets()[2]];
            if peer_prefix != mesh_prefix() {
                if let Ok(val) = std::env::var("MINI_VLESS_MESH_MODE")
        && let Some(m) = MeshRouteMode::parse(&val)
    {
        MESH_ROUTE_MODE.store(m as u8, Ordering::Relaxed);
    }
    let used = crate::tun_windows::detect_used_v4_prefixes();
                if !used.contains(&peer_prefix) && my_id < id {
                    mesh_prefix_atomic().store(pack_prefix(peer_prefix), Ordering::Relaxed);
                    my_vip_atomic().store(u32::from(default_my_vip()), Ordering::Relaxed);
                    let _ = send_hub_text(build_hello_json());
                }
            }
            if vip == my_vip() && my_id < id {
                let p = mesh_prefix();
                let next_octet = (vip.octets()[3] % 254) + 1;
                let next_vip = Ipv4Addr::new(p[0], p[1], p[2], next_octet);
                my_vip_atomic().store(u32::from(next_vip), Ordering::Relaxed);
                let _ = send_hub_text(build_hello_json());
            }
            let info = PeerInfo { id, name: name.clone(), vip, port, addrs: addrs.clone(), fp };
            let should_probe = if let Ok(mut map) = peers_map().write() {
                let prev_same = map.get(&vip).filter(|prev| {
                    prev.info.id == info.id
                        && prev.info.port == info.port
                        && prev.info.addrs == info.addrs
                        && prev.info.fp == info.fp
                });
                let changed = prev_same.is_none();
                let direct = prev_same
                    .map(|s| s.direct.clone())
                    .unwrap_or(DirectState::Unknown);
                let direct_ms = prev_same.and_then(|s| s.direct_ms);
                let cf_relay_ms = prev_same.and_then(|s| s.cf_relay_ms);
                map.retain(|_, st| st.info.id != info.id);
                map.insert(
                    vip,
                    PeerState {
                        info: info.clone(),
                        direct,
                        direct_ms,
                        cf_relay_ms,
                        last_seen: Instant::now(),
                    },
                );
                changed
            } else {
                false
            };
            if should_probe {
                log_line(format!("[MESH] Peer online: {vip} ({name}) port={port} addrs={addrs:?}"));
                tokio::spawn(async move {
                    probe_and_cache_direct(info).await;
                });
            }
        }
        HubMsg::Sync { from } => {
            if from != my_device_id() {
                let _ = send_hub_text(build_hello_json());
            }
        }
        HubMsg::Pipe { from, to, sid } => {
            if to != my_device_id() {
                return;
            }
            let room = room.to_string();
            tokio::spawn(async move {
                handle_incoming_pipe(room, from, sid).await;
            });
        }
    }
}

async fn probe_and_cache_direct(peer: PeerInfo) -> Option<SocketAddr> {
    if peer.port == 0 || peer.addrs.is_empty() || peer.fp.is_empty() {
        return None;
    }
    let candidates: Vec<SocketAddr> = peer
        .addrs
        .iter()
        .map(|&ip| SocketAddr::new(ip, peer.port))
        .collect();
    let t0 = Instant::now();
    if let Some((ep, tcp)) = race_direct_candidates(&candidates).await {
        if let Ok(tls_conn) = build_pinned_tls_connector(&peer.fp)
            && let Ok(sni) = ServerName::try_from("mesh.local")
            && pingora_timeout::timeout(Duration::from_secs(3), tls_conn.connect(sni, tcp))
                .await
                .ok()
                .and_then(|r| r.ok())
                .is_some()
        {
            let rtt_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            if let Ok(mut map) = peers_map().write()
                && let Some(st) = map.get_mut(&peer.vip)
                && st.info.id == peer.id
            {
                st.direct = DirectState::Reachable(ep);
                st.direct_ms = Some(rtt_ms);
            }
            log_line(format!("[MESH-PING] direct TLS reachable {} -> {ep} ({rtt_ms:.1}ms)", peer.vip));
            return Some(ep);
        }
    }
    if let Ok(mut map) = peers_map().write()
        && let Some(st) = map.get_mut(&peer.vip)
        && st.info.id == peer.id
    {
        st.direct = DirectState::FailedUntil(Instant::now() + DIRECT_BLACKLIST_TTL);
    }
    None
}

async fn race_direct_candidates(candidates: &[SocketAddr]) -> Option<(SocketAddr, TcpStream)> {
    if candidates.is_empty() {
        return None;
    }
    let (tx, mut rx) = mpsc::channel::<(SocketAddr, TcpStream)>(candidates.len());
    let mut handles = Vec::with_capacity(candidates.len());
    for &ep in candidates {
        let tx = tx.clone();
        handles.push(tokio::spawn(async move {
            if let Ok(tcp) = dial_direct_addr_timeout(ep, DIRECT_PROBE_TIMEOUT).await {
                let _ = tx.send((ep, tcp)).await;
            }
        }));
    }
    drop(tx);
    let winner = pingora_timeout::timeout(DIRECT_PROBE_TIMEOUT, rx.recv())
        .await
        .ok()
        .flatten();
    for h in handles {
        h.abort();
    }
    winner
}

async fn dial_local_dual_stack(port: u16) -> io::Result<TcpStream> {
    if config::global()
        .listen_addrs
        .iter()
        .any(|a| a.parse::<SocketAddr>().is_ok_and(|sa| sa.port() == port))
    {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "loopback to proxy port blocked"));
    }
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    match pingora_timeout::timeout(Duration::from_secs(2), TcpStream::connect(v4)).await {
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
        r4 => {
            let first_err = match r4 {
                Ok(Err(e)) => e,
                Err(_) => io::Error::new(io::ErrorKind::TimedOut, "localhost v4 connect timeout"),
                Ok(Ok(_)) => unreachable!(),
            };
            let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port);
            let s = pingora_timeout::timeout(Duration::from_secs(2), TcpStream::connect(v6))
                .await
                .map_err(|_| first_err)??;
            let _ = s.set_nodelay(true);
            Ok(s)
        }
    }
}

async fn handle_vless_server_stream<S>(mut stream: S, label: String)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut head = [0u8; 18];
    if pingora_timeout::timeout(Duration::from_secs(5), stream.read_exact(&mut head))
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_none()
    {
        return;
    }
    if head[0] != 0x00 || head[1..17] != config::global().uuid {
        log_line(format!("[{label}] VLESS UUID mismatch"));
        return;
    }
    let addon_len = head[17] as usize;
    if addon_len > 0 {
        let mut addon = vec![0u8; addon_len];
        if stream.read_exact(&mut addon).await.is_err() {
            return;
        }
    }
    let mut meta = [0u8; 4];
    if stream.read_exact(&mut meta).await.is_err() {
        return;
    }
    if meta[0] != 0x01 {
        return;
    }
    let port = u16::from_be_bytes([meta[1], meta[2]]);
    let atyp = meta[3];
    match atyp {
        1 => {
            let mut b = [0u8; 4];
            if stream.read_exact(&mut b).await.is_err() {
                return;
            }
        }
        2 => {
            let mut l = [0u8; 1];
            if stream.read_exact(&mut l).await.is_err() {
                return;
            }
            let mut b = vec![0u8; l[0] as usize];
            if stream.read_exact(&mut b).await.is_err() {
                return;
            }
        }
        3 => {
            let mut b = [0u8; 16];
            if stream.read_exact(&mut b).await.is_err() {
                return;
            }
        }
        _ => return,
    }

    let t0 = Instant::now();
    let local = match dial_local_dual_stack(port).await {
        Ok(s) => s,
        Err(e) => {
            log_line(format!("[{label}] localhost:{port} failed: {e}"));
            return;
        }
    };
    if stream.write_all(&[0x00, 0x00]).await.is_err() || stream.flush().await.is_err() {
        return;
    }
    let dial_ms = t0.elapsed().as_secs_f64() * 1000.0;
    crate::bridge(stream, local, &format!("{label} -> 127.0.0.1:{port}"), dial_ms).await;
}

async fn wait_pipe_ready(ws: &mut RawWs) -> io::Result<()> {
    let deadline = Instant::now() + PIPE_READY_TIMEOUT;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "mesh pipe ready timeout"));
        }
        match pingora_timeout::timeout(rem, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) if t.as_str() == "ready" => return Ok(()),
            Ok(Some(Ok(Message::Ping(p)))) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mesh pipe closed before ready"));
            }
            Ok(Some(Ok(_))) => {}
            Err(_) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "mesh pipe ready timeout"));
            }
        }
    }
}

async fn handle_incoming_pipe(room: String, from: String, sid: String) {
    let path = format!("/mesh/hub/pipe?room={room}&sid={sid}");
    let (mut ws, _) = match dial_ws_custom_path(&path).await {
        Ok(w) => w,
        Err(e) => {
            log_line(format!("[MESH-IN-PIPE] dial pipe sid={sid} failed: {e}"));
            return;
        }
    };
    if let Err(e) = wait_pipe_ready(&mut ws).await {
        log_line(format!("[MESH-IN-PIPE] sid={sid} {e}"));
        return;
    }
    let stream = crate::DirectWsStream::new(ws, None, false);
    handle_vless_server_stream(stream, format!("MESH-IN-CF {from}")).await;
}

async fn vless_client_handshake<S>(stream: &mut S, port: u16) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let hdr = build_vless_header(&config::global().uuid, "127.0.0.1", port);
    stream.write_all(&hdr).await?;
    stream.flush().await?;
    let mut resp = [0u8; 2];
    pingora_timeout::timeout(Duration::from_secs(5), stream.read_exact(&mut resp))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "mesh VLESS resp timeout"))??;
    if resp[0] != 0x00 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid VLESS response"));
    }
    if resp[1] > 0 {
        let mut addon = vec![0u8; resp[1] as usize];
        stream.read_exact(&mut addon).await?;
    }
    Ok(())
}

pub enum MeshStream {
    Local(TcpStream),
    DirectTls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    Relay(Box<crate::DirectWsStream>),
}

impl AsyncRead for MeshStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            MeshStream::Local(s) => Pin::new(s).poll_read(cx, buf),
            MeshStream::DirectTls(s) => Pin::new(&mut **s).poll_read(cx, buf),
            MeshStream::Relay(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MeshStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match &mut *self {
            MeshStream::Local(s) => Pin::new(s).poll_write(cx, buf),
            MeshStream::DirectTls(s) => Pin::new(&mut **s).poll_write(cx, buf),
            MeshStream::Relay(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            MeshStream::Local(s) => Pin::new(s).poll_flush(cx),
            MeshStream::DirectTls(s) => Pin::new(&mut **s).poll_flush(cx),
            MeshStream::Relay(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            MeshStream::Local(s) => Pin::new(s).poll_shutdown(cx),
            MeshStream::DirectTls(s) => Pin::new(&mut **s).poll_shutdown(cx),
            MeshStream::Relay(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

async fn try_direct_tls_vless(
    ep: SocketAddr,
    fp_hex: &str,
    port: u16,
) -> Option<tokio_rustls::client::TlsStream<TcpStream>> {
    let tls_conn = build_pinned_tls_connector(fp_hex).ok()?;
    let sni = ServerName::try_from("mesh.local").ok()?;
    let tcp = dial_direct_addr_timeout(ep, DIRECT_PROBE_TIMEOUT).await.ok()?;
    let mut tls = pingora_timeout::timeout(Duration::from_secs(3), tls_conn.connect(sni, tcp))
        .await
        .ok()?
        .ok()?;
    vless_client_handshake(&mut tls, port).await.ok()?;
    Some(tls)
}

pub async fn dial_mesh(dest: SocketAddr) -> io::Result<MeshStream> {
    let IpAddr::V4(target_vip) = dest.ip() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a mesh IP"));
    };
    if !is_mesh_ip(IpAddr::V4(target_vip)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a mesh IP"));
    }
    let port = dest.port();
    if target_vip == my_vip() {
        let tcp = dial_local_dual_stack(port).await?;
        return Ok(MeshStream::Local(tcp));
    }

    let state = peers_map()
        .read()
        .ok()
        .and_then(|g| g.get(&target_vip).cloned())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, format!("mesh peer {target_vip} offline")))?;

    let mode = route_mode();
    let skip_direct = mode == MeshRouteMode::CfRelayOnly
        || (mode == MeshRouteMode::Auto
            && matches!(state.direct, DirectState::FailedUntil(until) if Instant::now() < until));

    if mode != MeshRouteMode::CfRelayOnly {
        if let DirectState::Reachable(cached_ep) = state.direct {
            let t_d = Instant::now();
            if let Some(tls) = try_direct_tls_vless(cached_ep, &state.info.fp, port).await {
                let rtt_ms = (t_d.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                if let Ok(mut map) = peers_map().write()
                    && let Some(st) = map.get_mut(&target_vip)
                {
                    st.direct_ms = Some(rtt_ms);
                }
                log_line(format!("[MESH-DIRECT] {target_vip}:{port} -> {cached_ep} ({rtt_ms:.1}ms)"));
                return Ok(MeshStream::DirectTls(Box::new(tls)));
            }
            if let Ok(mut map) = peers_map().write()
                && let Some(st) = map.get_mut(&target_vip)
            {
                st.direct = DirectState::FailedUntil(Instant::now() + DIRECT_BLACKLIST_TTL);
            }
            if let Ok(sync_msg) = serde_json::to_string(&HubMsg::Sync { from: my_device_id() }) {
                let _ = send_hub_text(sync_msg);
            }
        } else if !skip_direct && state.info.port != 0 && !state.info.addrs.is_empty() && !state.info.fp.is_empty() {
            let candidates: Vec<SocketAddr> = state
                .info
                .addrs
                .iter()
                .map(|&ip| SocketAddr::new(ip, state.info.port))
                .collect();
            let t_d = Instant::now();
            if let Some((ep, tcp)) = race_direct_candidates(&candidates).await
                && let Ok(tls_conn) = build_pinned_tls_connector(&state.info.fp)
                && let Ok(sni) = ServerName::try_from("mesh.local")
                && let Ok(Ok(mut tls)) = pingora_timeout::timeout(Duration::from_secs(3), tls_conn.connect(sni, tcp)).await
                && vless_client_handshake(&mut tls, port).await.is_ok()
            {
                let rtt_ms = (t_d.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                if let Ok(mut map) = peers_map().write()
                    && let Some(st) = map.get_mut(&target_vip)
                {
                    st.direct = DirectState::Reachable(ep);
                    st.direct_ms = Some(rtt_ms);
                }
                log_line(format!("[MESH-DIRECT] {target_vip}:{port} -> {ep} ({rtt_ms:.1}ms)"));
                return Ok(MeshStream::DirectTls(Box::new(tls)));
            }
            if let Ok(mut map) = peers_map().write()
                && let Some(st) = map.get_mut(&target_vip)
            {
                st.direct = DirectState::FailedUntil(Instant::now() + DIRECT_BLACKLIST_TTL);
            }
        }
        if mode == MeshRouteMode::DirectOnly {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("mesh direct-only failed for {target_vip}:{port}"),
            ));
        }
    }

    let t_cf = Instant::now();
    let sid: u64 = rand::thread_rng().r#gen();
    let sid_hex = format!("{sid:016x}");
    let req = serde_json::to_string(&HubMsg::Pipe {
        from: my_device_id(),
        to: state.info.id.clone(),
        sid: sid_hex.clone(),
    })
    .map_err(io::Error::other)?;
    if !send_hub_text(req) {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "mesh hub offline"));
    }

    let room = room_id_hex();
    let path = format!("/mesh/hub/pipe?room={room}&sid={sid_hex}");
    let (mut ws, _) = dial_ws_custom_path(&path).await?;
    wait_pipe_ready(&mut ws).await?;
    let cf_ms = (t_cf.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    if let Ok(mut map) = peers_map().write()
        && let Some(st) = map.get_mut(&target_vip)
    {
        st.cf_relay_ms = Some(cf_ms);
    }
    let vless_hdr = build_vless_header(&config::global().uuid, "127.0.0.1", port);
    let pipe = Box::new(crate::DirectWsStream::new(ws, Some(vless_hdr), true));
    log_line(format!("[MESH-CF] {target_vip}:{port} via worker ({cf_ms:.1}ms, sid={sid_hex})"));
    Ok(MeshStream::Relay(pipe))
}

fn fnv1a_64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn hex_slice(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn parse_hex_32(hex: &str) -> Option<[u8; 32]> {
    let s = hex.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_subnet_sha256_and_self_signed_tls() {
        let cfg = config::parse_json_str(
            r#"{"outbounds":[{"protocol":"vless","settings":{"vnext":[{"address":"127.0.0.1","port":443,"users":[{"id":"11111111-2222-3333-4444-555555555555"}]}]}}]}"#,
            "mesh-subnet-test",
            None,
        )
        .unwrap();
        let _ = config::set_global(cfg);
        let base = choose_adaptive_prefix(&[]);
        assert_eq!(base[0], 100);
        assert_eq!(base[1], 64);
        assert!(base[2] >= 64);
        let shifted = choose_adaptive_prefix(&[base]);
        assert_ne!(shifted, base);
        let p = mesh_prefix();
        assert!(is_mesh_ip(IpAddr::V4(Ipv4Addr::new(p[0], p[1], p[2], 1))));
        assert!(is_mesh_ip(IpAddr::V4(Ipv4Addr::new(p[0], p[1], p[2], 254))));
        assert!(!is_mesh_ip(IpAddr::V4(Ipv4Addr::new(p[0], p[1], p[2], 0))));
        assert!(!is_mesh_ip(IpAddr::V4(Ipv4Addr::new(p[0], p[1], p[2], 255))));
        assert!(!is_mesh_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1))));
        assert_eq!(
            hex_slice(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let tls = local_tls();
        assert_eq!(tls.fp_hex.len(), 64);
        assert!(build_pinned_tls_connector(&tls.fp_hex).is_ok());
        assert!(build_pinned_tls_connector("bad").is_err());
    }

    #[tokio::test]
    async fn mesh_direct_tls_vless_ipv4_and_ipv6_loopback() {
        let cfg = config::parse_json_str(
            r#"{"outbounds":[{"protocol":"vless","settings":{"vnext":[{"address":"127.0.0.1","port":443,"users":[{"id":"11111111-2222-3333-4444-555555555555"}]}]}}]}"#,
            "mesh-test",
            None,
        )
        .unwrap();
        let _ = config::set_global(cfg);

        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = echo_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = s.read(&mut buf).await
                        && n > 0
                    {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        let mesh_listener = bind_dual_stack_listener().unwrap();
        let mesh_port = mesh_listener.local_addr().unwrap().port();
        let acc = local_tls().acceptor.clone();
        let fp = local_tls().fp_hex.clone();
        tokio::spawn(async move {
            while let Ok((s, addr)) = mesh_listener.accept().await {
                let acc = acc.clone();
                tokio::spawn(async move {
                    if let Ok(tls) = acc.accept(s).await {
                        handle_vless_server_stream(tls, format!("TEST {addr}")).await;
                    }
                });
            }
        });

        for ip in [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
            let ep = SocketAddr::new(ip, mesh_port);
            let mut tls = try_direct_tls_vless(ep, &fp, echo_port)
                .await
                .unwrap_or_else(|| panic!("direct TLS+VLESS failed on {ep}"));
            tls.write_all(b"ping-mesh").await.unwrap();
            let mut got = [0u8; 9];
            tls.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"ping-mesh");
        }
    }

    #[tokio::test]
    async fn mesh_pipe_stream_vless_roundtrip() {
        let cfg = config::parse_json_str(
            r#"{"outbounds":[{"protocol":"vless","settings":{"vnext":[{"address":"127.0.0.1","port":443,"users":[{"id":"11111111-2222-3333-4444-555555555555"}]}]}}]}"#,
            "mesh-pipe-test",
            None,
        )
        .unwrap();
        let _ = config::set_global(cfg);

        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo_listener.accept().await {
                let mut buf = [0u8; 64];
                if let Ok(n) = s.read(&mut buf).await
                    && n > 0
                {
                    let _ = s.write_all(&buf[..n]).await;
                }
            }
        });

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let relay_task = tokio::spawn(async move {
            let (s1, _) = ws_listener.accept().await.unwrap();
            let (s2, _) = ws_listener.accept().await.unwrap();
            let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
            let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
            loop {
                tokio::select! {
                    m = ws1.next() => match m {
                        Some(Ok(msg)) => { if ws2.send(msg).await.is_err() { break; } }
                        _ => break,
                    },
                    m = ws2.next() => match m {
                        Some(Ok(msg)) => { if ws1.send(msg).await.is_err() { break; } }
                        _ => break,
                    },
                }
            }
        });

        let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = tls_listener.local_addr().unwrap();
        let acc = local_tls().acceptor.clone();
        let fp = local_tls().fp_hex.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((s, _)) = tls_listener.accept().await {
                    let acc = acc.clone();
                    tokio::spawn(async move {
                        let Ok(mut tls) = acc.accept(s).await else { return };
                        let Ok(mut back) = TcpStream::connect(ws_addr).await else { return };
                        let _ = tokio::io::copy_bidirectional(&mut tls, &mut back).await;
                    });
                }
            }
        });

        let dial_ws = |vless_hdr: Option<Vec<u8>>| {
            let fp = fp.clone();
            async move {
                let conn = build_pinned_tls_connector(&fp).unwrap();
                let tcp = TcpStream::connect(tls_addr).await.unwrap();
                let tcp = crate::OutboundTcp::new(tcp, None);
                let sni = ServerName::try_from("mesh.local").unwrap();
                let tls = conn.connect(sni, tcp).await.unwrap();
                let (ws, _) = tokio_tungstenite::client_async("wss://mesh.local/pipe", tls)
                    .await
                    .unwrap();
                match vless_hdr {
                    Some(hdr) => crate::DirectWsStream::new(ws, Some(hdr), true),
                    None => crate::DirectWsStream::new(ws, None, false),
                }
            }
        };

        let hdr = build_vless_header(&config::global().uuid, "127.0.0.1", echo_port);
        let (server_pipe, mut client_pipe) = tokio::join!(dial_ws(None), dial_ws(Some(hdr)));
        let srv = tokio::spawn(async move {
            handle_vless_server_stream(server_pipe, "TEST-PIPE".to_string()).await;
        });

        client_pipe.write_all(b"cf-pipe-ok").await.unwrap();
        let mut got = [0u8; 10];
        client_pipe.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"cf-pipe-ok");
        srv.abort();
        relay_task.abort();
    }
}
