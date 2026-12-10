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
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, mpsc};

const TCP_BUF_SIZE: usize = 512 * 1024;

#[cfg(windows)]
static PHYSICAL_IFACE_INDEX: AtomicU32 = AtomicU32::new(0);
static PHYSICAL_IPV6_ONLY: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static PHYSICAL_V4_IP: std::sync::OnceLock<Ipv4Addr> = std::sync::OnceLock::new();
#[cfg(windows)]
static PHYSICAL_V6_IP: std::sync::OnceLock<Ipv6Addr> = std::sync::OnceLock::new();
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
pub fn init_physical_interface() {
    use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
    let Ok(ifaces) = NetworkInterface::show() else {
        println!("WARNING: Could not find physical interface index");
        return;
    };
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
            let v4 = i.addr.iter().find_map(|a| match a {
                Addr::V4(v4) if !v4.ip.is_loopback() && !v4.ip.is_link_local() && !v4.ip.is_unspecified() => Some(v4.ip),
                _ => None,
            });
            let v6 = i.addr.iter().find_map(|a| match a {
                Addr::V6(v6)
                    if !v6.ip.is_loopback()
                        && !v6.ip.is_unspecified()
                        && (v6.ip.segments()[0] & 0xffc0) != 0xfe80 =>
                {
                    Some(v6.ip)
                }
                _ => None,
            });
            (v4.is_some() || v6.is_some()).then_some((i.index, i.name, v4, v6))
        })
        .collect();
    let pref = ["Ethernet", "以太网", "Wi-Fi", "WLAN"];
    candidates.sort_by_key(|(_, name, _, _)| pref.iter().position(|k| name.contains(k)).unwrap_or(usize::MAX));
    if let Some((idx, name, v4, v6)) = candidates.into_iter().next() {
        PHYSICAL_IFACE_INDEX.store(idx, Ordering::Relaxed);
        if let Some(ip) = v4 {
            let _ = PHYSICAL_V4_IP.set(ip);
        }
        if let Some(ip) = v6 {
            let _ = PHYSICAL_V6_IP.set(ip);
        }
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
    let idx = PHYSICAL_IFACE_INDEX.load(Ordering::Relaxed);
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
    if domain == socket2::Domain::IPV4 {
        if let Some(&ip) = PHYSICAL_V4_IP.get() {
            sock.bind(&SocketAddr::new(IpAddr::V4(ip), 0).into())?;
        } else {
            return Err(io::Error::new(io::ErrorKind::NetworkUnreachable, "no physical IPv4"));
        }
    } else if let Some(&ip) = PHYSICAL_V6_IP.get() {
        sock.bind(&SocketAddr::new(IpAddr::V6(ip), 0).into())?;
    } else {
        return Err(io::Error::new(io::ErrorKind::NetworkUnreachable, "no physical IPv6"));
    }
    Ok(())
}

#[cfg(unix)]
pub fn bind_physical_interface(sock: &socket2::Socket, _domain: socket2::Domain) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if let Ok(guard) = ANDROID_PROTECT.read()
        && let Some(ref f) = *guard
    {
        let _ = f(sock.as_raw_fd());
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
                let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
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
    if let Ok(gw_v6) = cfg.tun_gateway_v6.parse::<ipnet::IpNet>() {
        let _ = xray_rs_window::add_unicast_ip_address(idx, gw_v6);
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

    let _ = std::process::Command::new("netsh")
        .args(["interface", "ipv4", "set", "interface", tun_name, "weakhostsend=disabled"])
        .output();
    let _ = std::process::Command::new("netsh")
        .args(["interface", "ipv6", "set", "interface", tun_name, "weakhostsend=disabled"])
        .output();
    let _ = std::process::Command::new("netsh")
        .args(["interface", "ip", "set", "dns", &format!("name={tun_name}"), "static", "8.8.8.8", "validate=no"])
        .output();
    let _ = std::process::Command::new("netsh")
        .args(["interface", "ip", "add", "dns", &format!("name={tun_name}"), "8.8.4.4", "index=2", "validate=no"])
        .output();
    let _ = std::process::Command::new("netsh")
        .args([
            "interface",
            "ipv6",
            "set",
            "dns",
            &format!("name={tun_name}"),
            "static",
            "2001:4860:4860::8888",
            "validate=no",
        ])
        .output();
    let _ = std::process::Command::new("netsh")
        .args([
            "interface",
            "ipv6",
            "add",
            "dns",
            &format!("name={tun_name}"),
            "2001:4860:4860::8844",
            "index=2",
            "validate=no",
        ])
        .output();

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
                    if in_tx.blocking_send(pkt.to_vec()).is_err() {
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
                        if in_tx.send(buf[..n].to_vec()).await.is_err() {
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
    use network_interface::{NetworkInterface, NetworkInterfaceConfig};
    NetworkInterface::show()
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
        let mut conns: HashMap<SocketHandle, (Option<(SocketAddr, SocketAddr)>, Arc<Mutex<TcpCtrl>>)> = HashMap::new();
        let mut active_flows: std::collections::HashSet<(SocketAddr, SocketAddr)> = std::collections::HashSet::new();
        let mut scratch = vec![0u8; 64 * 1024];

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let ts = now_smol(start);
            iface.poll(ts, &mut device, &mut sockets);
            sync_tcp_conns(&mut sockets, &mut conns, &mut active_flows, &mut scratch);
            iface.poll(ts, &mut device, &mut sockets);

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
                    handle_inbound_ip(first, &mut device, &mut sockets, &mut conns, &mut active_flows, &out_tx, &wake_task);
                    for _ in 0..63 {
                        match in_rx.try_recv() {
                            Ok(next) => handle_inbound_ip(next, &mut device, &mut sockets, &mut conns, &mut active_flows, &out_tx, &wake_task),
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
    conns: &mut HashMap<SocketHandle, (Option<(SocketAddr, SocketAddr)>, Arc<Mutex<TcpCtrl>>)>,
    active_flows: &mut std::collections::HashSet<(SocketAddr, SocketAddr)>,
    out_tx: &mpsc::UnboundedSender<Vec<u8>>,
    wake: &Arc<Notify>,
) {
    if pkt.is_empty() {
        return;
    }
    match pkt[0] >> 4 {
        4 => {
            let Ok(ip) = Ipv4Packet::new_checked(&pkt) else { return; };
            let src_ip = IpAddr::V4(Ipv4Addr::from(ip.src_addr().octets()));
            let dst_ip = IpAddr::V4(Ipv4Addr::from(ip.dst_addr().octets()));
            if should_drop_tun_addr(src_ip, dst_ip) {
                return;
            }
            match ip.next_header() {
                IpProtocol::Tcp => {
                    if let Ok(tcp) = TcpPacket::new_checked(ip.payload())
                        && tcp.syn()
                        && !tcp.ack()
                    {
                        let flow = (SocketAddr::new(src_ip, tcp.src_port()), SocketAddr::new(dst_ip, tcp.dst_port()));
                        if active_flows.insert(flow) {
                            spawn_tcp_conn(
                                IpEndpoint::new(IpAddress::Ipv4(ip.dst_addr()), tcp.dst_port()),
                                flow,
                                sockets,
                                conns,
                                wake,
                            );
                        }
                    }
                    device.rx_queue.push_back(pkt);
                }
                IpProtocol::Udp => {
                    if let Ok(udp) = UdpPacket::new_checked(ip.payload()) {
                        let src = SocketAddr::new(src_ip, udp.src_port());
                        let dst = SocketAddr::new(dst_ip, udp.dst_port());
                        if udp.dst_port() == 53 {
                            let query = udp.payload().to_vec();
                            let tx = out_tx.clone();
                            tokio::spawn(async move {
                                forward_dns_doh(query, src, dst, tx).await;
                            });
                        } else if let Some(icmp) = build_icmp_port_unreachable(&pkt) {
                            let _ = out_tx.send(icmp);
                        }
                    }
                }
                IpProtocol::Icmp => device.rx_queue.push_back(pkt),
                _ => {}
            }
        }
        6 => {
            let Ok(ip) = Ipv6Packet::new_checked(&pkt) else { return; };
            let src_ip = IpAddr::V6(Ipv6Addr::from(ip.src_addr().octets()));
            let dst_ip = IpAddr::V6(Ipv6Addr::from(ip.dst_addr().octets()));
            if should_drop_tun_addr(src_ip, dst_ip) {
                return;
            }
            match ip.next_header() {
                IpProtocol::Tcp => {
                    if let Ok(tcp) = TcpPacket::new_checked(ip.payload())
                        && tcp.syn()
                        && !tcp.ack()
                    {
                        let flow = (SocketAddr::new(src_ip, tcp.src_port()), SocketAddr::new(dst_ip, tcp.dst_port()));
                        if active_flows.insert(flow) {
                            spawn_tcp_conn(
                                IpEndpoint::new(IpAddress::Ipv6(ip.dst_addr()), tcp.dst_port()),
                                flow,
                                sockets,
                                conns,
                                wake,
                            );
                        }
                    }
                    device.rx_queue.push_back(pkt);
                }
                IpProtocol::Udp => {
                    if let Ok(udp) = UdpPacket::new_checked(ip.payload()) {
                        if udp.dst_port() == 53 {
                            let src = SocketAddr::new(src_ip, udp.src_port());
                            let dst = SocketAddr::new(dst_ip, udp.dst_port());
                            let query = udp.payload().to_vec();
                            let tx = out_tx.clone();
                            tokio::spawn(async move {
                                forward_dns_doh(query, src, dst, tx).await;
                            });
                        } else if let Some(icmp) = build_icmpv6_port_unreachable(&pkt) {
                            let _ = out_tx.send(icmp);
                        }
                    }
                }
                IpProtocol::Icmpv6 => device.rx_queue.push_back(pkt),
                _ => {}
            }
        }
        _ => {}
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
    conns: &mut HashMap<SocketHandle, (Option<(SocketAddr, SocketAddr)>, Arc<Mutex<TcpCtrl>>)>,
    wake: &Arc<Notify>,
) {
    if crate::is_server_ip(flow.1.ip()) {
        return;
    }
    let mut sock = TcpSocket::new(
        TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]),
        TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]),
    );
    sock.set_nagle_enabled(false);
    sock.set_ack_delay(None);
    sock.set_keep_alive(Some(SmolDuration::from_secs(30)));
    sock.set_timeout(Some(SmolDuration::from_secs(60)));
    if sock.listen(listen_ep).is_err() {
        return;
    }
    let handle = sockets.add(sock);
    let ctrl = Arc::new(Mutex::new(TcpCtrl::new()));
    conns.insert(handle, (Some(flow), ctrl.clone()));
    let stream = VirtualTcpStream {
        ctrl,
        wake: wake.clone(),
    };
    let dest = flow.1;
    tokio::spawn(async move {
        crate::handle_tun_conn(stream, dest).await;
    });
}

fn sync_tcp_conns(
    sockets: &mut SocketSet<'static>,
    conns: &mut HashMap<SocketHandle, (Option<(SocketAddr, SocketAddr)>, Arc<Mutex<TcpCtrl>>)>,
    active_flows: &mut std::collections::HashSet<(SocketAddr, SocketAddr)>,
    scratch: &mut [u8],
) {
    let mut remove = Vec::new();
    for (&handle, (_, lock)) in conns.iter() {
        let sock = sockets.get_mut::<TcpSocket>(handle);
        let Ok(mut ctrl) = lock.lock() else { continue; };

        if ctrl.dropped {
            if sock.state() != TcpState::Closed {
                sock.abort();
            }
            remove.push(handle);
            continue;
        }

        if sock.can_recv() {
            let space = TCP_BUF_SIZE.saturating_sub(ctrl.rx.len());
            if space > 0 {
                let lim = space.min(scratch.len());
                if let Ok(n) = sock.recv_slice(&mut scratch[..lim])
                    && n > 0
                {
                    ctrl.rx.extend(&scratch[..n]);
                    if let Some(w) = ctrl.rx_waker.take() {
                        w.wake();
                    }
                }
            }
        } else if matches!(
            sock.state(),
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
                    if let Some(w) = ctrl.tx_waker.take() {
                        w.wake();
                    }
                }
            }
        }

        if ctrl.tx_closed && ctrl.tx.is_empty() && sock.may_send() {
            sock.close();
        }

        if sock.state() == TcpState::Closed {
            ctrl.rx_eof = true;
            ctrl.tx_closed = true;
            if let Some(w) = ctrl.rx_waker.take() {
                w.wake();
            }
            if let Some(w) = ctrl.tx_waker.take() {
                w.wake();
            }
            remove.push(handle);
        }
    }

    for h in remove {
        if let Some((Some(flow), _)) = conns.remove(&h) {
            active_flows.remove(&flow);
        }
        sockets.remove(h);
    }
}

async fn forward_dns_doh(
    query: Vec<u8>,
    client_addr: SocketAddr,
    dns_addr: SocketAddr,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
) {
    match tokio::time::timeout(Duration::from_secs(10), crate::dns::handle_dns_query(&query)).await {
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
}

fn build_icmp_port_unreachable(orig_ipv4: &[u8]) -> Option<Vec<u8>> {
    let orig = Ipv4Packet::new_checked(orig_ipv4).ok()?;
    let ihl = orig.header_len() as usize;
    let quote_len = (ihl + 8).min(orig_ipv4.len());
    let quote = &orig_ipv4[..quote_len];

    let icmp_repr = Icmpv4Repr::DstUnreachable {
        reason: Icmpv4DstUnreachable::PortUnreachable,
        header: Ipv4Repr::parse(&orig, &ChecksumCapabilities::ignored()).ok()?,
        data: &quote[ihl..],
    };
    let ip_repr = Ipv4Repr {
        src_addr: orig.dst_addr(),
        dst_addr: orig.src_addr(),
        next_header: IpProtocol::Icmp,
        payload_len: icmp_repr.buffer_len(),
        hop_limit: 64,
    };
    let csum = ChecksumCapabilities::default();
    let mut buf = vec![0u8; ip_repr.buffer_len() + ip_repr.payload_len];
    let mut ip_pkt = Ipv4Packet::new_unchecked(&mut buf);
    ip_repr.emit(&mut ip_pkt, &csum);
    let mut icmp_pkt = Icmpv4Packet::new_unchecked(ip_pkt.payload_mut());
    icmp_repr.emit(&mut icmp_pkt, &csum);
    Some(buf)
}

fn build_icmpv6_port_unreachable(orig_ipv6: &[u8]) -> Option<Vec<u8>> {
    let orig = Ipv6Packet::new_checked(orig_ipv6).ok()?;
    let hdr_len = orig.header_len();
    let quote_len = orig_ipv6.len().min(1280 - 40 - 8);
    if quote_len < hdr_len {
        return None;
    }
    let icmp_repr = Icmpv6Repr::DstUnreachable {
        reason: Icmpv6DstUnreachable::PortUnreachable,
        header: Ipv6Repr::parse(&orig).ok()?,
        data: &orig_ipv6[hdr_len..quote_len],
    };
    let ip_repr = Ipv6Repr {
        src_addr: orig.dst_addr(),
        dst_addr: orig.src_addr(),
        next_header: IpProtocol::Icmpv6,
        payload_len: icmp_repr.buffer_len(),
        hop_limit: 64,
    };
    let csum = ChecksumCapabilities::default();
    let mut buf = vec![0u8; ip_repr.buffer_len() + ip_repr.payload_len];
    let mut ip_pkt = Ipv6Packet::new_unchecked(&mut buf);
    ip_repr.emit(&mut ip_pkt);
    let mut icmp_pkt = Icmpv6Packet::new_unchecked(ip_pkt.payload_mut());
    icmp_repr.emit(&ip_repr.src_addr, &ip_repr.dst_addr, &mut icmp_pkt, &csum);
    Some(buf)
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
            let mut buf = vec![0u8; ip_repr.buffer_len() + ip_repr.payload_len];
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
            let mut buf = vec![0u8; ip_repr.buffer_len() + ip_repr.payload_len];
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
}

impl TcpCtrl {
    fn new() -> Self {
        Self {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            rx_waker: None,
            tx_waker: None,
            rx_eof: false,
            tx_closed: false,
            dropped: false,
        }
    }
}

struct VirtualTcpStream {
    ctrl: Arc<Mutex<TcpCtrl>>,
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
        self.wake.notify_one();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.wake.notify_one();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Ok(mut ctrl) = self.ctrl.lock() {
            ctrl.tx_closed = true;
        }
        self.wake.notify_one();
        Poll::Ready(Ok(()))
    }
}

impl Drop for VirtualTcpStream {
    fn drop(&mut self) {
        if let Ok(mut ctrl) = self.ctrl.lock() {
            ctrl.dropped = true;
        }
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
        f(&self.0)
    }
}

struct TxTok(mpsc::UnboundedSender<Vec<u8>>);

impl TxToken for TxTok {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = vec![0u8; len];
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
