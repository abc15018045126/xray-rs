use smoltcp::iface::{Config as InterfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{Socket as TcpSocket, SocketBuffer as TcpSocketBuffer, State as TcpState};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{
    HardwareAddress, Icmpv4DstUnreachable, Icmpv4Packet, Icmpv4Repr, Icmpv6DstUnreachable,
    Icmpv6Packet, Icmpv6Repr, IpAddress, IpCidr, IpEndpoint, IpProtocol, Ipv4Address, Ipv4Packet,
    Ipv4Repr, Ipv6Address, Ipv6Packet, Ipv6Repr, TcpPacket, UdpPacket, UdpRepr,
};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
#[cfg(windows)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, mpsc};

const TCP_BUF_SIZE: usize = 512 * 1024;
const TCP_SOCK_POOL_CAP: usize = 32;
const CTRL_DEQUE_POOL_CAP: usize = 64;
const CTRL_DEQUE_MAX_CAP: usize = 256 * 1024;
const PKT_POOL_CAP: usize = 256;
const PKT_POOL_MAX_BUF: usize = 2048;

static PKT_POOL: OnceLock<Mutex<Vec<Vec<u8>>>> = OnceLock::new();

fn pkt_pool() -> &'static Mutex<Vec<Vec<u8>>> {
    PKT_POOL.get_or_init(|| Mutex::new(Vec::with_capacity(PKT_POOL_CAP)))
}

fn alloc_pkt_from_slice(src: &[u8]) -> Vec<u8> {
    if let Ok(mut pool) = pkt_pool().lock()
        && let Some(mut buf) = pool.pop()
    {
        buf.clear();
        buf.extend_from_slice(src);
        return buf;
    }
    src.to_vec()
}

fn alloc_pkt_zeroed(len: usize) -> Vec<u8> {
    if let Ok(mut pool) = pkt_pool().lock()
        && let Some(mut buf) = pool.pop()
    {
        buf.clear();
        buf.resize(len, 0);
        return buf;
    }
    vec![0u8; len]
}

fn recycle_pkt_buf(mut buf: Vec<u8>) {
    if buf.capacity() <= PKT_POOL_MAX_BUF
        && let Ok(mut pool) = pkt_pool().lock()
        && pool.len() < PKT_POOL_CAP
    {
        buf.clear();
        pool.push(buf);
    }
}

struct TunPools {
    idle_sockets: Vec<TcpSocket<'static>>,
    idle_deques: Vec<VecDeque<u8>>,
    remove_buf: Vec<SocketHandle>,
}

impl TunPools {
    fn new() -> Self {
        Self {
            idle_sockets: Vec::with_capacity(TCP_SOCK_POOL_CAP),
            idle_deques: Vec::with_capacity(CTRL_DEQUE_POOL_CAP),
            remove_buf: Vec::with_capacity(16),
        }
    }

    fn take_socket(&mut self) -> TcpSocket<'static> {
        self.idle_sockets.pop().unwrap_or_else(|| {
            TcpSocket::new(
                TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]),
                TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]),
            )
        })
    }

    fn recycle_socket(&mut self, mut sock: TcpSocket<'static>) {
        if self.idle_sockets.len() < TCP_SOCK_POOL_CAP {
            sock.abort();
            self.idle_sockets.push(sock);
        }
    }

    fn take_deque(&mut self) -> VecDeque<u8> {
        self.idle_deques.pop().unwrap_or_default()
    }

    fn recycle_deque(&mut self, mut dq: VecDeque<u8>) {
        if dq.capacity() > 0 && dq.capacity() <= CTRL_DEQUE_MAX_CAP && self.idle_deques.len() < CTRL_DEQUE_POOL_CAP {
            dq.clear();
            self.idle_deques.push(dq);
        }
    }
}

type ConnEntry = (Option<(SocketAddr, SocketAddr)>, Arc<AtomicBool>, Arc<Mutex<TcpCtrl>>);

#[cfg(windows)]
static PHYSICAL_IFACE_INDEX: AtomicU32 = AtomicU32::new(0);
static PHYSICAL_IPV6_ONLY: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
type ProtectFn = Arc<dyn Fn(i32) -> bool + Send + Sync>;
#[cfg(unix)]
static ANDROID_PROTECT: std::sync::RwLock<Option<ProtectFn>> = std::sync::RwLock::new(None);

#[cfg(unix)]
pub fn register_android_protect_fn(f: Option<ProtectFn>) {
    *ANDROID_PROTECT.write().unwrap_or_else(|e| e.into_inner()) = f;
}

pub fn is_ipv6_only() -> bool {
    PHYSICAL_IPV6_ONLY.load(Ordering::Relaxed)
}

#[cfg(windows)]
fn detect_physical_interface() -> Option<(u32, String, Option<Ipv4Addr>, Option<Ipv6Addr>)> {
    let ifaces = xray_rs_window::list_adapters().ok()?;
    let tun_name_lower = crate::config::global().tun_name.to_ascii_lowercase();
    let mut candidates: Vec<(u32, String, Option<Ipv4Addr>, Option<Ipv6Addr>)> = ifaces
        .into_iter()
        .filter_map(|i| {
            let lower = i.name.to_ascii_lowercase();
            if lower.contains("wintun")
                || lower.contains("xraymin")
                || lower.contains("tun")
                || lower == tun_name_lower
            {
                return None;
            }
            let v4 = i.ips.iter().find_map(|a| match *a {
                IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => Some(ip),
                _ => None,
            });
            let v6 = i.ips.iter().find_map(|a| match *a {
                IpAddr::V6(ip)
                    if !ip.is_loopback()
                        && !ip.is_unspecified()
                        && (ip.segments()[0] & 0xffc0) != 0xfe80 =>
                {
                    Some(ip)
                }
                _ => None,
            });
            (v4.is_some() || v6.is_some()).then_some((i.index, i.name, v4, v6))
        })
        .collect();
    let pref = ["Ethernet", "以太网", "Wi-Fi", "WLAN"];
    candidates.sort_by_key(|(_, name, _, _)| pref.iter().position(|k| name.contains(k)).unwrap_or(usize::MAX));
    candidates.into_iter().next()
}

#[cfg(windows)]
pub fn detect_physical_direct_ips() -> Vec<IpAddr> {
    let Ok(ifaces) = xray_rs_window::list_adapters() else {
        return Vec::new();
    };
    let tun_name_lower = crate::config::global().tun_name.to_ascii_lowercase();
    let mut ips = Vec::new();
    for i in ifaces {
        let lower = i.name.to_ascii_lowercase();
        if lower.contains("wintun")
            || lower.contains("xraymin")
            || lower.contains("tun")
            || lower == tun_name_lower
            || !i.mac.iter().any(|&b| b != 0)
        {
            continue;
        }
        for a in i.ips {
            match a {
                IpAddr::V4(ip) if ip.is_private() && !ip.is_loopback() && !ip.is_link_local() => {
                    let ip = IpAddr::V4(ip);
                    if !ips.contains(&ip) {
                        ips.push(ip);
                    }
                }
                IpAddr::V6(ip)
                    if !ip.is_loopback()
                        && !ip.is_unspecified()
                        && !ip.is_multicast()
                        && (ip.segments()[0] & 0xffc0) != 0xfe80 =>
                {
                    let ip = IpAddr::V6(ip);
                    if !ips.contains(&ip) {
                        ips.push(ip);
                    }
                }
                _ => {}
            }
        }
    }
    ips
}

#[cfg(not(windows))]
pub fn detect_physical_direct_ips() -> Vec<IpAddr> {
    let mut ips = Vec::new();
    for (bind_s, probe_s, domain) in [
        ("0.0.0.0:0", "223.5.5.5:80", socket2::Domain::IPV4),
        ("[::]:0", "[2400:3200::1]:80", socket2::Domain::IPV6),
    ] {
        let Ok(sock) = socket2::Socket::new(domain, socket2::Type::DGRAM, None) else {
            continue;
        };
        if bind_physical_interface(&sock, domain).is_err() {
            continue;
        }
        let Ok(ba) = bind_s.parse::<SocketAddr>() else { continue; };
        let Ok(pa) = probe_s.parse::<SocketAddr>() else { continue; };
        if sock.bind(&ba.into()).is_ok()
            && sock.connect(&pa.into()).is_ok()
            && let Ok(local) = sock.local_addr()
            && let Some(sa) = local.as_socket()
        {
            let ok = match sa.ip() {
                IpAddr::V4(v4) => v4.is_private(),
                IpAddr::V6(v6) => {
                    !v6.is_loopback()
                        && !v6.is_unspecified()
                        && !v6.is_multicast()
                        && (v6.segments()[0] & 0xffc0) != 0xfe80
                }
            };
            if ok && !ips.contains(&sa.ip()) {
                ips.push(sa.ip());
            }
        }
    }
    ips
}

#[cfg(windows)]
pub fn detect_used_v4_prefixes() -> Vec<[u8; 3]> {
    let Ok(ifaces) = xray_rs_window::list_adapters() else {
        return Vec::new();
    };
    let tun_name_lower = crate::config::global().tun_name.to_ascii_lowercase();
    let mut out = Vec::new();
    for i in ifaces {
        let lower = i.name.to_ascii_lowercase();
        if lower.contains("wintun") || lower.contains("xraymin") || lower == tun_name_lower {
            continue;
        }
        for a in i.ips {
            if let IpAddr::V4(ip) = a {
                let o = ip.octets();
                let p = [o[0], o[1], o[2]];
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

#[cfg(not(windows))]
pub fn detect_used_v4_prefixes() -> Vec<[u8; 3]> {
    detect_physical_direct_ips()
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                Some([o[0], o[1], o[2]])
            }
            IpAddr::V6(_) => None,
        })
        .collect()
}

#[cfg(windows)]
pub fn init_physical_interface() {
    if let Some((idx, name, v4, v6)) = detect_physical_interface() {
        PHYSICAL_IFACE_INDEX.store(idx, Ordering::Relaxed);
        let v6_only = v4.is_none() && v6.is_some();
        PHYSICAL_IPV6_ONLY.store(v6_only, Ordering::Relaxed);
        crate::log_line(format!(
            "TUN: Physical Interface Index bound to {idx} ({name}) v4={v4:?} v6={v6:?}"
        ));
    } else {
        crate::log_line("WARNING: Could not find physical interface index");
    }
}

#[cfg(not(windows))]
pub fn init_physical_interface() {}

#[cfg(windows)]
pub fn bind_physical_interface(sock: &socket2::Socket, domain: socket2::Domain) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    let idx = if let Some((new_idx, name, v4, v6)) = detect_physical_interface() {
        let prev = PHYSICAL_IFACE_INDEX.swap(new_idx, Ordering::Relaxed);
        PHYSICAL_IPV6_ONLY.store(v4.is_none() && v6.is_some(), Ordering::Relaxed);
        if prev != 0 && prev != new_idx {
            crate::log_line(format!(
                "TUN: Physical Interface Index switched {prev} -> {new_idx} ({name}) v4={v4:?} v6={v6:?}"
            ));
        }
        new_idx
    } else {
        PHYSICAL_IFACE_INDEX.load(Ordering::Relaxed)
    };
    if idx == 0 {
        return Ok(());
    }
    let fd = sock.as_raw_socket() as usize;
    let (level, opt, bytes) = if domain == socket2::Domain::IPV4 {
        (0i32, 31i32, idx.to_be_bytes())
    } else {
        (41i32, 31i32, idx.to_ne_bytes())
    };
    xray_rs_window::setsockopt_raw(fd, level, opt, &bytes)?;
    Ok(())
}

#[cfg(unix)]
pub fn bind_physical_interface(sock: &socket2::Socket, _domain: socket2::Domain) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if let Ok(guard) = ANDROID_PROTECT.read()
        && let Some(ref f) = *guard
        && !f(sock.as_raw_fd())
    {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "android protect(fd) failed"));
    }
    Ok(())
}

#[cfg(all(not(windows), not(unix)))]
pub fn bind_physical_interface(_sock: &socket2::Socket, _domain: socket2::Domain) -> io::Result<()> {
    Ok(())
}

pub struct TunHandle {
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    #[cfg(windows)]
    iface_index: u32,
    #[cfg(windows)]
    write_task: Option<tokio::task::JoinHandle<()>>,
}

impl TunHandle {
    pub async fn shutdown(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
        #[cfg(windows)]
        {
            if let Some(t) = self.write_task {
                let _ = pingora_timeout::timeout(Duration::from_secs(2), t).await;
            }
            let next_hop_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
            for r in ["0.0.0.0/1", "128.0.0.0/1"] {
                if let Ok(net) = r.parse::<ipnet::IpNet>() {
                    let _ = xray_rs_window::delete_ip_forward_entry(self.iface_index, &net, next_hop_v4);
                }
            }
            let next_hop_v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
            for r in ["::/1", "8000::/1"] {
                if let Ok(net) = r.parse::<ipnet::IpNet>() {
                    let _ = xray_rs_window::delete_ip_forward_entry(self.iface_index, &net, next_hop_v6);
                }
            }
        }
    }
}

#[cfg(windows)]
pub async fn start_tun() -> io::Result<TunHandle> {
    let cfg = crate::config::global();
    let tun_name = cfg.tun_name.as_str();
    let guid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, tun_name.as_bytes()).as_u128();
    let adapter = wintun::Adapter::open(tun_name)
        .or_else(|_| wintun::Adapter::create(tun_name, "Wintun", Some(guid)))?;
    let session = Arc::new(adapter.start_session(0x80_0000)?);

    let mut iface_index = None;
    for _ in 0..40 {
        if let Some(idx) = find_iface_index(tun_name) {
            iface_index = Some(idx);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let idx = iface_index.ok_or_else(|| io::Error::other("TUN adapter interface index not found"))?;

    let gw: ipnet::IpNet = cfg
        .tun_gateway_v4
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid IPv4 TUN gateway"))?;
    xray_rs_window::add_unicast_ip_address(idx, gw)?;
    if let Ok(mesh_cidr) = format!("{}/24", crate::mesh::my_vip()).parse::<ipnet::IpNet>() {
        match xray_rs_window::add_unicast_ip_address(idx, mesh_cidr) {
            Ok(_) => crate::log_line(format!("TUN Mesh LAN addr {mesh_cidr} via idx={idx}: ok")),
            Err(e) => crate::log_line(format!("TUN Mesh LAN addr {mesh_cidr} via idx={idx} FAILED: {e}")),
        }
    }
    if let Ok(gw_v6) = cfg.tun_gateway_v6.parse::<ipnet::IpNet>()
        && let Err(e) = xray_rs_window::add_unicast_ip_address(idx, gw_v6)
    {
        crate::log_line(format!("TUN IPv6 addr {gw_v6} via idx={idx} FAILED: {e}"));
    }

    let next_hop_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    for r in ["0.0.0.0/1", "128.0.0.0/1"] {
        let dest: ipnet::IpNet = r.parse().expect("valid route");
        match xray_rs_window::add_ip_forward_entry(idx, &dest, next_hop_v4, 0) {
            Ok(added) => crate::log_line(format!("TUN route {r} via idx={idx}: ok (added={added})")),
            Err(e) => crate::log_line(format!("TUN route {r} via idx={idx} FAILED: {e}")),
        }
    }
    let next_hop_v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
    for r in ["::/1", "8000::/1"] {
        let dest: ipnet::IpNet = r.parse().expect("valid v6 route");
        match xray_rs_window::add_ip_forward_entry(idx, &dest, next_hop_v6, 0) {
            Ok(added) => crate::log_line(format!("TUN route {r} via idx={idx}: ok (added={added})")),
            Err(e) => crate::log_line(format!("TUN route {r} via idx={idx} FAILED: {e}")),
        }
    }

    let run_netsh = |args: &[&str]| match std::process::Command::new("netsh").args(args).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => crate::log_line(format!("TUN netsh {:?} FAILED: status={}", args, out.status)),
        Err(e) => crate::log_line(format!("TUN netsh {:?} FAILED: {e}", args)),
    };
    let name_arg = format!("name={tun_name}");
    run_netsh(&["interface", "ipv4", "set", "interface", tun_name, "weakhostsend=disabled"]);
    run_netsh(&["interface", "ipv6", "set", "interface", tun_name, "weakhostsend=disabled"]);
    run_netsh(&["interface", "ip", "set", "dns", &name_arg, "static", "8.8.8.8", "validate=no"]);
    run_netsh(&["interface", "ip", "add", "dns", &name_arg, "8.8.4.4", "index=2", "validate=no"]);
    run_netsh(&["interface", "ipv6", "set", "dns", &name_arg, "static", "2001:4860:4860::8888", "validate=no"]);
    run_netsh(&["interface", "ipv6", "add", "dns", &name_arg, "2001:4860:4860::8844", "index=2", "validate=no"]);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_notify = Arc::new(Notify::new());
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(2048);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let (read_session, read_stop) = (session.clone(), stop.clone());
    std::thread::Builder::new()
        .name("wintun-recv".into())
        .spawn(move || {
            while !read_stop.load(Ordering::Relaxed) {
                let mut got = false;
                while let Ok(Some(pkt)) = read_session.receive_packet() {
                    got = true;
                    if in_tx.blocking_send(alloc_pkt_from_slice(&pkt)).is_err() {
                        return;
                    }
                }
                if !got {
                    read_session.wait_for_data(250);
                }
            }
        })?;

    let (write_session, write_stop, write_notify) = (session.clone(), stop.clone(), stop_notify.clone());
    let write_task = tokio::spawn(async move {
        let _keep_adapter = adapter;
        let _keep_session = session;
        loop {
            tokio::select! {
                _ = write_notify.notified() => {
                    if write_stop.load(Ordering::Relaxed) { break; }
                }
                pkt = out_rx.recv() => {
                    let Some(data) = pkt else { break; };
                    if let Ok(mut send_pkt) = write_session.allocate_send_packet(data.len() as u32) {
                        send_pkt.copy_from_slice(&data);
                        write_session.send_packet(send_pkt);
                    }
                    recycle_pkt_buf(data);
                }
            }
        }
    });

    spawn_stack(cfg.tun_mtu, in_rx, out_tx, stop.clone(), stop_notify.clone());

    crate::log_line(format!(
        "TUN Interface Started Successfully! ({tun_name} idx={idx} {} mtu={})",
        cfg.tun_gateway_v4, cfg.tun_mtu
    ));
    Ok(TunHandle {
        stop,
        stop_notify,
        iface_index: idx,
        write_task: Some(write_task),
    })
}

#[cfg(not(windows))]
pub fn start_tun_stream<S>(stream: S, mtu: usize) -> TunHandle
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut reader, mut writer) = tokio::io::split(stream);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_notify = Arc::new(Notify::new());
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(2048);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let (read_stop, read_notify) = (stop.clone(), stop_notify.clone());
    tokio::spawn(async move {
        let mut buf = vec![0u8; mtu.max(1500) + 128];
        loop {
            tokio::select! {
                _ = read_notify.notified() => {
                    if read_stop.load(Ordering::Relaxed) { break; }
                }
                res = reader.read(&mut buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if in_tx.send(alloc_pkt_from_slice(&buf[..n])).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    let (write_stop, write_notify) = (stop.clone(), stop_notify.clone());
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = write_notify.notified() => {
                    if write_stop.load(Ordering::Relaxed) { break; }
                }
                pkt = out_rx.recv() => {
                    let Some(data) = pkt else { break; };
                    if writer.write_all(&data).await.is_err() {
                        break;
                    }
                    recycle_pkt_buf(data);
                }
            }
        }
    });

    spawn_stack(mtu.clamp(1280, 9000), in_rx, out_tx, stop.clone(), stop_notify.clone());
    TunHandle { stop, stop_notify }
}

#[cfg(not(windows))]
pub async fn start_tun() -> io::Result<TunHandle> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "TUN only supported on Windows"))
}

#[cfg(windows)]
fn find_iface_index(name: &str) -> Option<u32> {
    xray_rs_window::list_adapters()
        .ok()?
        .into_iter()
        .find(|i| i.name == name)
        .map(|i| i.index)
}

fn spawn_stack(
    mtu: usize,
    mut in_rx: mpsc::Receiver<Vec<u8>>,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
) {
    let wake = Arc::new(Notify::new());
    let wake_task = wake.clone();

    tokio::spawn(async move {
        let start = Instant::now();
        let mut device = VirtualDevice {
            mtu,
            rx_queue: VecDeque::with_capacity(256),
            out_tx: out_tx.clone(),
        };

        let mut cfg = InterfaceConfig::new(HardwareAddress::Ip);
        cfg.random_seed = rand::random();
        let mut iface = Interface::new(cfg, &mut device, now_smol(start));
        iface.set_any_ip(true);
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::v4(0, 0, 0, 1), 0));
            let _ = addrs.push(IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 0));
        });
        let _ = iface.routes_mut().add_default_ipv4_route(Ipv4Address::new(0, 0, 0, 1));
        let _ = iface.routes_mut().add_default_ipv6_route(Ipv6Address::new(0, 0, 0, 0, 0, 0, 0, 1));

        let mut sockets = SocketSet::new(Vec::new());
        let mut pools = TunPools::new();
        let mut conns: HashMap<SocketHandle, ConnEntry> = HashMap::new();
        let mut active_flows: std::collections::HashSet<(SocketAddr, SocketAddr)> = std::collections::HashSet::new();
        let mut scratch = vec![0u8; 64 * 1024];

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let ts = now_smol(start);
            iface.poll(ts, &mut device, &mut sockets);
            if sync_tcp_conns(&mut sockets, &mut pools, &mut conns, &mut active_flows, &mut scratch, &wake_task) {
                iface.poll(ts, &mut device, &mut sockets);
            }

            let delay = iface
                .poll_delay(ts, &sockets)
                .map(|d| Duration::from_micros(d.total_micros()).min(Duration::from_millis(50)));

            tokio::select! {
                _ = stop_notify.notified() => {
                    if stop.load(Ordering::Relaxed) { break; }
                }
                _ = wake_task.notified() => {}
                pkt = in_rx.recv() => {
                    let Some(first) = pkt else { break; };
                    handle_inbound_ip(first, &mut device, &mut sockets, &mut pools, &mut conns, &mut active_flows, &out_tx, &wake_task);
                    for _ in 0..63 {
                        match in_rx.try_recv() {
                            Ok(next) => handle_inbound_ip(next, &mut device, &mut sockets, &mut pools, &mut conns, &mut active_flows, &out_tx, &wake_task),
                            Err(_) => break,
                        }
                    }
                }
                _ = async {
                    match delay {
                        Some(d) => tokio::time::sleep(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
    });
}

fn now_smol(start: Instant) -> SmolInstant {
    SmolInstant::from_micros(start.elapsed().as_micros() as i64)
}

fn handle_inbound_ip(
    pkt: Vec<u8>,
    device: &mut VirtualDevice,
    sockets: &mut SocketSet<'static>,
    pools: &mut TunPools,
    conns: &mut HashMap<SocketHandle, ConnEntry>,
    active_flows: &mut std::collections::HashSet<(SocketAddr, SocketAddr)>,
    out_tx: &mpsc::UnboundedSender<Vec<u8>>,
    wake: &Arc<Notify>,
) {
    if pkt.is_empty() {
        recycle_pkt_buf(pkt);
        return;
    }
    let (src_ip, dst_ip, dst_ep_ip, proto, payload) = match pkt[0] >> 4 {
        4 => {
            let Ok(ip) = Ipv4Packet::new_checked(&pkt) else {
                recycle_pkt_buf(pkt);
                return;
            };
            (
                IpAddr::V4(Ipv4Addr::from(ip.src_addr().octets())),
                IpAddr::V4(Ipv4Addr::from(ip.dst_addr().octets())),
                IpAddress::Ipv4(ip.dst_addr()),
                ip.next_header(),
                ip.payload(),
            )
        }
        6 => {
            let Ok(ip) = Ipv6Packet::new_checked(&pkt) else {
                recycle_pkt_buf(pkt);
                return;
            };
            (
                IpAddr::V6(Ipv6Addr::from(ip.src_addr().octets())),
                IpAddr::V6(Ipv6Addr::from(ip.dst_addr().octets())),
                IpAddress::Ipv6(ip.dst_addr()),
                ip.next_header(),
                ip.payload(),
            )
        }
        _ => {
            recycle_pkt_buf(pkt);
            return;
        }
    };
    if should_drop_tun_addr(src_ip, dst_ip) {
        recycle_pkt_buf(pkt);
        return;
    }
    match proto {
        IpProtocol::Tcp => {
            if let Ok(tcp) = TcpPacket::new_checked(payload)
                && tcp.syn()
                && !tcp.ack()
            {
                if !crate::mesh::is_mesh_ip(dst_ip) || crate::mesh::is_reachable_mesh_ip(dst_ip) {
                    let flow = (SocketAddr::new(src_ip, tcp.src_port()), SocketAddr::new(dst_ip, tcp.dst_port()));
                    if active_flows.insert(flow) {
                        spawn_tcp_conn(IpEndpoint::new(dst_ep_ip, tcp.dst_port()), flow, sockets, pools, conns, wake);
                    }
                }
            }
            device.rx_queue.push_back(pkt);
        }
        IpProtocol::Udp => {
            if let Ok(udp) = UdpPacket::new_checked(payload) {
                if udp.dst_port() == 53 {
                    let src = SocketAddr::new(src_ip, udp.src_port());
                    let dst = SocketAddr::new(dst_ip, udp.dst_port());
                    let query = alloc_pkt_from_slice(udp.payload());
                    let tx = out_tx.clone();
                    tokio::spawn(async move { forward_dns_doh(query, src, dst, tx).await });
                } else if let Some(icmp) = build_icmp_port_unreachable(&pkt) {
                    let _ = out_tx.send(icmp);
                }
            }
            recycle_pkt_buf(pkt);
        }
        IpProtocol::Icmp | IpProtocol::Icmpv6 => {
            if !crate::mesh::is_mesh_ip(dst_ip) || crate::mesh::is_reachable_mesh_ip(dst_ip) {
                device.rx_queue.push_back(pkt);
            } else {
                recycle_pkt_buf(pkt);
            }
        }
        _ => recycle_pkt_buf(pkt),
    }
}

fn should_drop_tun_addr(src: IpAddr, dst: IpAddr) -> bool {
    if src.is_loopback() || dst.is_loopback() || dst.is_unspecified() || src.is_multicast() || dst.is_multicast() {
        return true;
    }
    matches!(dst, IpAddr::V4(v4) if v4.is_broadcast())
}

fn spawn_tcp_conn(
    listen_ep: IpEndpoint,
    flow: (SocketAddr, SocketAddr),
    sockets: &mut SocketSet<'static>,
    pools: &mut TunPools,
    conns: &mut HashMap<SocketHandle, ConnEntry>,
    wake: &Arc<Notify>,
) {
    if crate::is_server_ip(flow.1.ip()) {
        return;
    }
    let mut sock = pools.take_socket();
    sock.set_nagle_enabled(false);
    sock.set_ack_delay(None);
    sock.set_keep_alive(Some(SmolDuration::from_secs(30)));
    sock.set_timeout(Some(SmolDuration::from_secs(60)));
    if sock.listen(listen_ep).is_err() {
        pools.recycle_socket(sock);
        return;
    }
    let handle = sockets.add(sock);
    let dirty = Arc::new(AtomicBool::new(true));
    let ctrl = Arc::new(Mutex::new(TcpCtrl::with_deques(pools.take_deque(), pools.take_deque())));
    conns.insert(handle, (Some(flow), dirty.clone(), ctrl.clone()));
    let stream = VirtualTcpStream {
        ctrl,
        dirty,
        wake: wake.clone(),
    };
    let dest = flow.1;
    tokio::spawn(async move {
        crate::handle_tun_conn(stream, dest).await;
    });
}

fn sync_tcp_conns(
    sockets: &mut SocketSet<'static>,
    pools: &mut TunPools,
    conns: &mut HashMap<SocketHandle, ConnEntry>,
    active_flows: &mut std::collections::HashSet<(SocketAddr, SocketAddr)>,
    scratch: &mut [u8],
    wake: &Arc<Notify>,
) -> bool {
    let mut tx_activity = false;
    pools.remove_buf.clear();
    for (&handle, (_, dirty, lock)) in conns.iter() {
        let sock = sockets.get_mut::<TcpSocket>(handle);
        let is_dirty = dirty.swap(false, Ordering::AcqRel);
        let can_recv = sock.can_recv();
        let state = sock.state();
        if !is_dirty && !can_recv && state == TcpState::Established {
            continue;
        }
        let Ok(mut ctrl) = lock.lock() else { continue; };

        if ctrl.dropped {
            if ctrl.aborted || state == TcpState::Closed {
                pools.remove_buf.push(handle);
            } else {
                sock.abort();
                ctrl.aborted = true;
                tx_activity = true;
                dirty.store(true, Ordering::Release);
                wake.notify_one();
            }
            continue;
        }

        if can_recv {
            let space = TCP_BUF_SIZE.saturating_sub(ctrl.rx.len());
            if space > 0 {
                let lim = space.min(scratch.len());
                if let Ok(n) = sock.recv_slice(&mut scratch[..lim])
                    && n > 0
                {
                    ctrl.rx.extend(&scratch[..n]);
                    tx_activity = true;
                    if let Some(w) = ctrl.rx_waker.take() {
                        w.wake();
                    }
                }
            }
        } else if matches!(
            state,
            TcpState::CloseWait | TcpState::Closing | TcpState::LastAck | TcpState::TimeWait | TcpState::Closed
        ) && !ctrl.rx_eof
        {
            ctrl.rx_eof = true;
            if let Some(w) = ctrl.rx_waker.take() {
                w.wake();
            }
        }

        while sock.can_send() && !ctrl.tx.is_empty() {
            let (slice, _) = ctrl.tx.as_slices();
            if slice.is_empty() {
                break;
            }
            match sock.send_slice(slice) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    ctrl.tx.drain(..n);
                    tx_activity = true;
                    if let Some(w) = ctrl.tx_waker.take() {
                        w.wake();
                    }
                }
            }
        }
        if !ctrl.tx.is_empty() {
            dirty.store(true, Ordering::Release);
        }

        if ctrl.tx_closed && ctrl.tx.is_empty() && sock.may_send() {
            sock.close();
            tx_activity = true;
        }

        if state == TcpState::Closed {
            ctrl.rx_eof = true;
            ctrl.tx_closed = true;
            if let Some(w) = ctrl.rx_waker.take() {
                w.wake();
            }
            if let Some(w) = ctrl.tx_waker.take() {
                w.wake();
            }
            pools.remove_buf.push(handle);
        }
    }

    for i in 0..pools.remove_buf.len() {
        let h = pools.remove_buf[i];
        if let Some((flow_opt, _, lock)) = conns.remove(&h) {
            if let Some(flow) = flow_opt {
                active_flows.remove(&flow);
            }
            if let Ok(mut ctrl) = lock.lock()
                && ctrl.dropped
            {
                let rx = std::mem::take(&mut ctrl.rx);
                let tx = std::mem::take(&mut ctrl.tx);
                pools.recycle_deque(rx);
                pools.recycle_deque(tx);
            }
        }
        let smoltcp::socket::Socket::Tcp(sock) = sockets.remove(h);
        pools.recycle_socket(sock);
    }
    tx_activity
}

async fn forward_dns_doh(
    query: Vec<u8>,
    client_addr: SocketAddr,
    dns_addr: SocketAddr,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
) {
    match pingora_timeout::timeout(Duration::from_secs(10), crate::dns::handle_dns_query(&query)).await {
        Ok(Ok(response)) if !response.is_empty() => {
            crate::log_line(format!("[DNS] ok {}B -> {client_addr}", response.len()));
            if let Some(pkt) = build_udp_packet(&response, dns_addr, client_addr) {
                let _ = out_tx.send(pkt);
            }
        }
        Ok(Ok(_)) => crate::log_line("[DNS] empty response"),
        Ok(Err(e)) => crate::log_line(format!("[DNS] failed: {e}")),
        Err(_) => crate::log_line("[DNS] timeout (10s)"),
    }
    recycle_pkt_buf(query);
}

fn build_icmp_port_unreachable(orig_pkt: &[u8]) -> Option<Vec<u8>> {
    let csum = ChecksumCapabilities::default();
    match orig_pkt.first()? >> 4 {
        4 => {
            let ip = Ipv4Packet::new_checked(orig_pkt).ok()?;
            let orig_repr = Ipv4Repr::parse(&ip, &csum).ok()?;
            let payload_prefix = &ip.payload()[..ip.payload().len().min(8)];
            let icmp_repr = Icmpv4Repr::DstUnreachable {
                reason: Icmpv4DstUnreachable::PortUnreachable,
                header: orig_repr,
                data: payload_prefix,
            };
            let reply_ip = Ipv4Repr {
                src_addr: orig_repr.dst_addr,
                dst_addr: orig_repr.src_addr,
                next_header: IpProtocol::Icmp,
                payload_len: icmp_repr.buffer_len(),
                hop_limit: 64,
            };
            let mut buf = alloc_pkt_zeroed(reply_ip.buffer_len() + reply_ip.payload_len);
            let mut ip_pkt = Ipv4Packet::new_unchecked(&mut buf);
            reply_ip.emit(&mut ip_pkt, &csum);
            let mut icmp_pkt = Icmpv4Packet::new_unchecked(ip_pkt.payload_mut());
            icmp_repr.emit(&mut icmp_pkt, &csum);
            Some(buf)
        }
        6 => {
            let ip = Ipv6Packet::new_checked(orig_pkt).ok()?;
            let orig_repr = Ipv6Repr::parse(&ip).ok()?;
            let payload_prefix = &ip.payload()[..ip.payload().len().min(64)];
            let icmp_repr = Icmpv6Repr::DstUnreachable {
                reason: Icmpv6DstUnreachable::PortUnreachable,
                header: orig_repr,
                data: payload_prefix,
            };
            let reply_ip = Ipv6Repr {
                src_addr: orig_repr.dst_addr,
                dst_addr: orig_repr.src_addr,
                next_header: IpProtocol::Icmpv6,
                payload_len: icmp_repr.buffer_len(),
                hop_limit: 64,
            };
            let mut buf = alloc_pkt_zeroed(reply_ip.buffer_len() + reply_ip.payload_len);
            let mut ip_pkt = Ipv6Packet::new_unchecked(&mut buf);
            reply_ip.emit(&mut ip_pkt);
            let mut icmp_pkt = Icmpv6Packet::new_unchecked(ip_pkt.payload_mut());
            icmp_repr.emit(
                &reply_ip.src_addr,
                &reply_ip.dst_addr,
                &mut icmp_pkt,
                &csum,
            );
            Some(buf)
        }
        _ => None,
    }
}

fn build_udp_packet(payload: &[u8], src: SocketAddr, dst: SocketAddr) -> Option<Vec<u8>> {
    let csum = ChecksumCapabilities::default();
    let udp_repr = UdpRepr {
        src_port: src.port(),
        dst_port: dst.port(),
    };
    match (src, dst) {
        (SocketAddr::V4(s), SocketAddr::V4(d)) => {
            let s_ip = Ipv4Address::from_octets(s.ip().octets());
            let d_ip = Ipv4Address::from_octets(d.ip().octets());
            let ip_repr = Ipv4Repr {
                src_addr: s_ip,
                dst_addr: d_ip,
                next_header: IpProtocol::Udp,
                payload_len: udp_repr.header_len() + payload.len(),
                hop_limit: 64,
            };
            let mut buf = alloc_pkt_zeroed(ip_repr.buffer_len() + ip_repr.payload_len);
            let mut ip_pkt = Ipv4Packet::new_unchecked(&mut buf);
            ip_repr.emit(&mut ip_pkt, &csum);
            let mut udp_pkt = UdpPacket::new_unchecked(ip_pkt.payload_mut());
            udp_repr.emit(
                &mut udp_pkt,
                &IpAddress::Ipv4(s_ip),
                &IpAddress::Ipv4(d_ip),
                payload.len(),
                |dst_slice| dst_slice.copy_from_slice(payload),
                &csum,
            );
            Some(buf)
        }
        (SocketAddr::V6(s), SocketAddr::V6(d)) => {
            let s_ip = Ipv6Address::from_octets(s.ip().octets());
            let d_ip = Ipv6Address::from_octets(d.ip().octets());
            let ip_repr = Ipv6Repr {
                src_addr: s_ip,
                dst_addr: d_ip,
                next_header: IpProtocol::Udp,
                payload_len: udp_repr.header_len() + payload.len(),
                hop_limit: 64,
            };
            let mut buf = alloc_pkt_zeroed(ip_repr.buffer_len() + ip_repr.payload_len);
            let mut ip_pkt = Ipv6Packet::new_unchecked(&mut buf);
            ip_repr.emit(&mut ip_pkt);
            let mut udp_pkt = UdpPacket::new_unchecked(ip_pkt.payload_mut());
            udp_repr.emit(
                &mut udp_pkt,
                &IpAddress::Ipv6(s_ip),
                &IpAddress::Ipv6(d_ip),
                payload.len(),
                |dst_slice| dst_slice.copy_from_slice(payload),
                &csum,
            );
            Some(buf)
        }
        _ => None,
    }
}

struct TcpCtrl {
    rx: VecDeque<u8>,
    tx: VecDeque<u8>,
    rx_waker: Option<Waker>,
    tx_waker: Option<Waker>,
    rx_eof: bool,
    tx_closed: bool,
    dropped: bool,
    aborted: bool,
}

impl TcpCtrl {
    fn with_deques(rx: VecDeque<u8>, tx: VecDeque<u8>) -> Self {
        Self {
            rx,
            tx,
            rx_waker: None,
            tx_waker: None,
            rx_eof: false,
            tx_closed: false,
            dropped: false,
            aborted: false,
        }
    }
}

struct VirtualTcpStream {
    ctrl: Arc<Mutex<TcpCtrl>>,
    dirty: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

impl AsyncRead for VirtualTcpStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let mut ctrl = self.ctrl.lock().unwrap();
        if !ctrl.rx.is_empty() {
            let (slice, _) = ctrl.rx.as_slices();
            let n = slice.len().min(buf.remaining());
            buf.put_slice(&slice[..n]);
            ctrl.rx.drain(..n);
            drop(ctrl);
            self.dirty.store(true, Ordering::Release);
            self.wake.notify_one();
            return Poll::Ready(Ok(()));
        }
        if ctrl.rx_eof {
            return Poll::Ready(Ok(()));
        }
        ctrl.rx_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncWrite for VirtualTcpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let mut ctrl = self.ctrl.lock().unwrap();
        if ctrl.tx_closed {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "TCP write closed")));
        }
        let avail = TCP_BUF_SIZE.saturating_sub(ctrl.tx.len());
        if avail == 0 {
            ctrl.tx_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = buf.len().min(avail);
        ctrl.tx.extend(&buf[..n]);
        drop(ctrl);
        self.dirty.store(true, Ordering::Release);
        self.wake.notify_one();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.dirty.store(true, Ordering::Release);
        self.wake.notify_one();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Ok(mut ctrl) = self.ctrl.lock() {
            ctrl.tx_closed = true;
        }
        self.dirty.store(true, Ordering::Release);
        self.wake.notify_one();
        Poll::Ready(Ok(()))
    }
}

impl Drop for VirtualTcpStream {
    fn drop(&mut self) {
        if let Ok(mut ctrl) = self.ctrl.lock() {
            ctrl.dropped = true;
        }
        self.dirty.store(true, Ordering::Release);
        self.wake.notify_one();
    }
}

struct VirtualDevice {
    mtu: usize,
    rx_queue: VecDeque<Vec<u8>>,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
}

struct RxTok(Vec<u8>);

impl RxToken for RxTok {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        let r = f(&self.0);
        recycle_pkt_buf(self.0);
        r
    }
}

struct TxTok(mpsc::UnboundedSender<Vec<u8>>);

impl TxToken for TxTok {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = alloc_pkt_zeroed(len);
        let r = f(&mut buf);
        let _ = self.0.send(buf);
        r
    }
}

impl Device for VirtualDevice {
    type RxToken<'a> = RxTok where Self: 'a;
    type TxToken<'a> = TxTok where Self: 'a;

    fn receive(&mut self, _: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        self.rx_queue.pop_front().map(|p| (RxTok(p), TxTok(self.out_tx.clone())))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(TxTok(self.out_tx.clone()))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps.checksum = ChecksumCapabilities::ignored();
        caps.checksum.ipv4 = Checksum::Tx;
        caps.checksum.tcp = Checksum::Tx;
        caps.checksum.udp = Checksum::Tx;
        caps.checksum.icmpv4 = Checksum::Tx;
        caps.checksum.icmpv6 = Checksum::Tx;
        caps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icmp_port_unreachable_builds_for_v4_and_v6() {
        let udp4 = build_udp_packet(
            b"quic-init",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 54321),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443),
        )
        .unwrap();
        let icmp4 = build_icmp_port_unreachable(&udp4).unwrap();
        let ip4 = Ipv4Packet::new_checked(&icmp4).unwrap();
        assert_eq!(ip4.next_header(), IpProtocol::Icmp);
        let p4 = Icmpv4Packet::new_checked(ip4.payload()).unwrap();
        assert_eq!(p4.msg_type(), smoltcp::wire::Icmpv4Message::DstUnreachable);

        let udp6 = build_udp_packet(
            b"quic-init",
            SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 2)), 54321),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)), 443),
        )
        .unwrap();
        let icmp6 = build_icmp_port_unreachable(&udp6).unwrap();
        let ip6 = Ipv6Packet::new_checked(&icmp6).unwrap();
        assert_eq!(ip6.next_header(), IpProtocol::Icmpv6);
        let p6 = Icmpv6Packet::new_checked(ip6.payload()).unwrap();
        assert_eq!(p6.msg_type(), smoltcp::wire::Icmpv6Message::DstUnreachable);
    }

    #[test]
    fn tun_pools_reuse_socket_and_deque() {
        let mut pools = TunPools::new();
        let ep = IpEndpoint::new(IpAddress::v4(1, 1, 1, 1), 443);

        // 1) Verify TcpSocket reuse across multiple listen/abort cycles
        let mut sock = pools.take_socket();
        sock.listen(ep).unwrap();
        pools.recycle_socket(sock);
        assert_eq!(pools.idle_sockets.len(), 1);
        let mut reused = pools.take_socket();
        assert_eq!(pools.idle_sockets.len(), 0);
        reused.listen(ep).unwrap();
        pools.recycle_socket(reused);

        // 2) Verify VecDeque capacity reuse without realloc
        let mut dq = pools.take_deque();
        dq.extend(std::iter::repeat_n(0x42u8, 4096));
        let cap_before = dq.capacity();
        pools.recycle_deque(dq);
        let dq2 = pools.take_deque();
        assert!(dq2.is_empty());
        assert_eq!(dq2.capacity(), cap_before);

        // 3) Measure 500x fresh TcpSocket (2x512KB) vs pooled reuse
        let t_fresh = Instant::now();
        for _ in 0..500 {
            let mut s = TcpSocket::new(
                TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]),
                TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]),
            );
            s.listen(ep).unwrap();
            drop(s);
        }
        let fresh_ms = t_fresh.elapsed().as_secs_f64() * 1000.0;

        let t_pool = Instant::now();
        for _ in 0..500 {
            let mut s = pools.take_socket();
            s.listen(ep).unwrap();
            pools.recycle_socket(s);
        }
        let pool_ms = t_pool.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[BENCH] 500x TUN TcpSocket (1MB each): fresh={fresh_ms:.2}ms vs pooled={pool_ms:.2}ms (speedup={:.1}x)",
            fresh_ms / pool_ms.max(0.001)
        );
    }
}
