use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

const DEFAULT_LISTEN: &str = "127.0.0.1:10808";
const DEFAULT_SERVER_PORT: u16 = 443;
const DEFAULT_TUN_NAME: &str = "XrayMin";
const DEFAULT_TUN_GW_V4: &str = "10.0.0.1/24";
const DEFAULT_TUN_GW_V6: &str = "fd00::1/64";
const DEFAULT_TUN_MTU: usize = 1500;

#[derive(Debug, Clone, Copy)]
pub struct FragmentConfig {
    pub tls_hello: bool,
    pub packets_from: u64,
    pub packets_to: u64,
    pub len_min: usize,
    pub len_max: usize,
    pub delay_min_ms: u64,
    pub delay_max_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAction {
    Proxy,
    Direct,
    Block,
}

#[derive(Debug, Clone)]
pub enum DomainMatcher {
    Geosite(String),
    Domain(String),
    Full(String),
    Substr(String),
    Regexp(String),
}

#[derive(Debug, Clone)]
pub enum IpMatcher {
    Geoip { tag: String, negate: bool },
    Cidr(ipnet::IpNet),
}

#[derive(Debug, Clone)]
pub struct RouteRule {
    pub domains: Vec<DomainMatcher>,
    pub ips: Vec<IpMatcher>,
    pub ports: Vec<(u16, u16)>,
    pub action: RouteAction,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub source: String,
    pub config_dir: Option<PathBuf>,
    pub listen_addrs: Vec<String>,
    pub tun_enabled: bool,
    pub tun_name: String,
    pub tun_mtu: usize,
    pub tun_gateway_v4: String,
    pub tun_gateway_v6: String,
    pub server_addr: String,
    pub server_port: u16,
    pub uuid: [u8; 16],
    pub sni: String,
    pub allow_insecure: bool,
    pub ws_path: String,
    pub ws_ed: usize,
    pub ws_host: String,
    pub ws_headers: Vec<(String, String)>,
    pub fragment: Option<FragmentConfig>,
    pub cn_doh_target: String,
    pub cn_doh_host: String,
    pub cn_doh_path: String,
    pub overseas_doh_local: bool,
    pub local_overseas_doh_target: String,
    pub local_overseas_doh_host: String,
    pub local_overseas_doh_path: String,
    pub remote_doh_target: String,
    pub remote_doh_host: String,
    pub remote_doh_path: String,
    pub bootstrap_dns: Option<IpAddr>,
    pub routing_rules: Vec<RouteRule>,
}

static CONFIG: RwLock<Option<Arc<AppConfig>>> = RwLock::new(None);

pub fn global() -> Arc<AppConfig> {
    CONFIG
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .expect("config not initialized")
}

pub fn set_global(cfg: AppConfig) -> Arc<AppConfig> {
    let arc = Arc::new(cfg);
    *CONFIG.write().unwrap_or_else(|e| e.into_inner()) = Some(arc.clone());
    arc
}

pub enum CliAction {
    Run,
    Version,
    TestOk(String),
}

pub fn init_from_args() -> Result<CliAction, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path: Option<PathBuf> = None;
    let mut test_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "version" | "-version" | "--version" | "-v" => return Ok(CliAction::Version),
            "run" => {}
            "-test" | "--test" | "test" => test_only = true,
            "-c" | "-config" | "--config" => {
                i += 1;
                if i < args.len() {
                    config_path = Some(PathBuf::from(&args[i]));
                } else {
                    return Err("missing path after -c / -config".into());
                }
            }
            s if s.starts_with("-c=") => {
                config_path = Some(PathBuf::from(&s[3..]));
            }
            s if s.starts_with("-config=") => {
                config_path = Some(PathBuf::from(&s[8..]));
            }
            s if s.starts_with("--config=") => {
                config_path = Some(PathBuf::from(&s[9..]));
            }
            s if !s.starts_with('-') && config_path.is_none() => {
                config_path = Some(PathBuf::from(s));
            }
            _ => {}
        }
        i += 1;
    }

    let cfg = if let Some(path) = config_path {
        load_from_file(&path)?
    } else if let Some(default_path) = find_default_config() {
        load_from_file(&default_path)?
    } else {
        return Err("config.json not found (pass -c <path> or place config.json beside exe)".into());
    };

    let summary = format!(
        "source={} | inbounds={:?} | tun={} ({}) | server={}:{} | sni={} | ws_host={} | ws_path={} (ed={}) | dns_cn={}{}({}) | dns_overseas={}({}{}) | bootstrap={:?}",
        cfg.source,
        cfg.listen_addrs,
        cfg.tun_enabled,
        cfg.tun_name,
        cfg.server_addr,
        cfg.server_port,
        cfg.sni,
        cfg.ws_host,
        cfg.ws_path,
        cfg.ws_ed,
        cfg.cn_doh_host,
        cfg.cn_doh_path,
        cfg.cn_doh_target,
        if cfg.overseas_doh_local { "local" } else { "remote" },
        if cfg.overseas_doh_local {
            &cfg.local_overseas_doh_host
        } else {
            &cfg.remote_doh_host
        },
        if cfg.overseas_doh_local {
            &cfg.local_overseas_doh_path
        } else {
            &cfg.remote_doh_path
        },
        cfg.bootstrap_dns
    );
    let _ = set_global(cfg);

    if test_only {
        Ok(CliAction::TestOk(summary))
    } else {
        Ok(CliAction::Run)
    }
}

fn find_default_config() -> Option<PathBuf> {
    let cwd = PathBuf::from("config.json");
    if cwd.is_file() {
        return Some(cwd);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let beside = dir.join("config.json");
        if beside.is_file() {
            return Some(beside);
        }
    }
    None
}

fn load_from_file(path: &Path) -> Result<AppConfig, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
    let config_dir = path.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf);
    parse_json_str(&raw, &path.display().to_string(), config_dir)
}

pub fn parse_json_str(raw: &str, source: &str, config_dir: Option<PathBuf>) -> Result<AppConfig, String> {
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let parsed: XrayConfig = serde_json::from_str(clean)
        .map_err(|e| format!("failed to parse config {source}: {e}"))?;

    let mut listen_addrs = Vec::new();
    let mut tun_enabled = false;
    let mut tun_name = DEFAULT_TUN_NAME.to_string();
    let mut tun_mtu = DEFAULT_TUN_MTU;
    let mut tun_gateway_v4 = DEFAULT_TUN_GW_V4.to_string();
    let mut tun_gateway_v6 = DEFAULT_TUN_GW_V6.to_string();

    for inbound in parsed.inbounds.unwrap_or_default() {
        let proto = inbound.protocol.as_deref().unwrap_or("").to_ascii_lowercase();
        match proto.as_str() {
            "mixed" | "socks" | "http" => {
                if let Some(port) = inbound.port
                    && port > 0
                {
                    let listen = inbound
                        .listen
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("127.0.0.1");
                    let addr = if listen.contains(':') && !listen.starts_with('[') {
                        format!("[{listen}]:{port}")
                    } else {
                        format!("{listen}:{port}")
                    };
                    if !listen_addrs.contains(&addr) {
                        listen_addrs.push(addr);
                    }
                }
            }
            "tun" => {
                tun_enabled = true;
                if let Some(settings) = inbound.settings {
                    if let Some(n) = settings.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        tun_name = n.to_string();
                    }
                    if let Some(m) = settings
                        .get("MTU")
                        .or_else(|| settings.get("mtu"))
                        .and_then(|v| v.as_u64())
                    {
                        tun_mtu = (m as usize).clamp(1280, 9000);
                    }
                    if let Some(gw) = settings.get("gateway") {
                        let mut gws = Vec::new();
                        if let Some(s) = gw.as_str() {
                            gws.push(s);
                        } else if let Some(arr) = gw.as_array() {
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    gws.push(s);
                                }
                            }
                        }
                        for g in gws {
                            if let Ok(net) = g.parse::<ipnet::IpNet>() {
                                match net {
                                    ipnet::IpNet::V4(_) => tun_gateway_v4 = g.to_string(),
                                    ipnet::IpNet::V6(_) => tun_gateway_v6 = g.to_string(),
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if listen_addrs.is_empty() && !tun_enabled {
        listen_addrs.push(DEFAULT_LISTEN.into());
    }

    let outbounds = parsed.outbounds.unwrap_or_default();
    let vless_idx = outbounds
        .iter()
        .position(|o| o.protocol.as_deref().unwrap_or("").eq_ignore_ascii_case("vless"))
        .ok_or_else(|| format!("no vless outbound found in {source}"))?;

    let dialer_proxy_tag = outbounds[vless_idx]
        .stream_settings
        .as_ref()
        .and_then(|s| s.sockopt.as_ref())
        .and_then(|so| so.dialer_proxy.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let fragment = dialer_proxy_tag.as_deref().and_then(|tag| {
        outbounds
            .iter()
            .find(|o| o.tag.as_deref() == Some(tag))
            .and_then(|o| o.settings.as_ref())
            .and_then(|s| s.fragment.as_ref())
            .and_then(parse_fragment_config)
    });

    let mut outbounds = outbounds;
    let vless_out = outbounds.remove(vless_idx);

    let settings = vless_out
        .settings
        .ok_or_else(|| format!("vless outbound missing settings in {source}"))?;

    let (raw_addr, raw_port, raw_id) = if let Some(mut vnext_list) = settings.vnext
        && !vnext_list.is_empty()
    {
        let vnext = vnext_list.remove(0);
        let user = vnext
            .users
            .and_then(|mut u| (!u.is_empty()).then(|| u.remove(0)))
            .ok_or_else(|| format!("vless outbound missing users[0] in {source}"))?;
        (vnext.address, vnext.port, user.id)
    } else if let (Some(addr), Some(id)) = (settings.address, settings.id) {
        (addr, settings.port, id)
    } else {
        return Err(format!("vless outbound missing vnext or address/id in {source}"));
    };

    let server_addr = raw_addr.trim().to_string();
    if server_addr.is_empty() {
        return Err(format!("vless outbound empty address in {source}"));
    }
    let server_port = raw_port.unwrap_or(DEFAULT_SERVER_PORT);
    let uuid = parse_uuid(&raw_id)
        .ok_or_else(|| format!("invalid vless uuid '{raw_id}' in {source}"))?;

    let stream = vless_out.stream_settings.unwrap_or_default();
    let tls = stream.tls_settings.unwrap_or_default();
    let ws = stream.ws_settings.unwrap_or_default();

    let mut header_host: Option<String> = None;
    let mut ws_headers = Vec::new();
    for (k, v) in ws.headers.unwrap_or_default() {
        if k.eq_ignore_ascii_case("host") {
            if !v.trim().is_empty() {
                header_host = Some(v.trim().to_string());
            }
        } else {
            ws_headers.push((k, v));
        }
    }

    let ws_host = ws
        .host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(header_host)
        .or_else(|| {
            tls.server_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| server_addr.clone());

    let sni = tls
        .server_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| ws_host.clone());

    let raw_path = ws.path.unwrap_or_else(|| "/".into());
    let norm_path = if raw_path.starts_with('/') {
        raw_path
    } else {
        format!("/{raw_path}")
    };
    let (ws_path, ws_ed) = parse_ws_ed(&norm_path);

    let dns_cfg = parse_dns_config(parsed.dns.as_ref());
    let routing_rules = parse_routing_rules(parsed.routing.as_ref());

    Ok(AppConfig {
        source: source.to_string(),
        config_dir,
        listen_addrs,
        tun_enabled,
        tun_name,
        tun_mtu,
        tun_gateway_v4,
        tun_gateway_v6,
        server_addr,
        server_port,
        uuid,
        sni,
        allow_insecure: tls.allow_insecure.unwrap_or(false),
        ws_path,
        ws_ed,
        ws_host,
        ws_headers,
        fragment,
        cn_doh_target: dns_cfg.cn_target,
        cn_doh_host: dns_cfg.cn_host,
        cn_doh_path: dns_cfg.cn_path,
        overseas_doh_local: dns_cfg.overseas_local,
        local_overseas_doh_target: dns_cfg.local_overseas_target,
        local_overseas_doh_host: dns_cfg.local_overseas_host,
        local_overseas_doh_path: dns_cfg.local_overseas_path,
        remote_doh_target: dns_cfg.remote_target,
        remote_doh_host: dns_cfg.remote_host,
        remote_doh_path: dns_cfg.remote_path,
        bootstrap_dns: dns_cfg.bootstrap_dns,
        routing_rules,
    })
}

struct ParsedDns {
    cn_target: String,
    cn_host: String,
    cn_path: String,
    overseas_local: bool,
    local_overseas_target: String,
    local_overseas_host: String,
    local_overseas_path: String,
    remote_target: String,
    remote_host: String,
    remote_path: String,
    bootstrap_dns: Option<IpAddr>,
}

fn parse_dns_config(dns: Option<&serde_json::Value>) -> ParsedDns {
    let mut out = ParsedDns {
        cn_target: "223.5.5.5".into(),
        cn_host: "dns.alidns.com".into(),
        cn_path: "/dns-query".into(),
        overseas_local: false,
        local_overseas_target: "1.1.1.1".into(),
        local_overseas_host: "cloudflare-dns.com".into(),
        local_overseas_path: "/dns-query".into(),
        remote_target: "8.8.8.8".into(),
        remote_host: "dns.google".into(),
        remote_path: "/dns-query".into(),
        bootstrap_dns: None,
    };

    let Some(dns_obj) = dns.and_then(|v| v.as_object()) else {
        return out;
    };

    if let Some(mode) = dns_obj.get("overseasMode").and_then(|v| v.as_str()) {
        out.overseas_local = mode.eq_ignore_ascii_case("local");
    }
    if let Some(bs) = dns_obj
        .get("bootstrapDns")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
    {
        out.bootstrap_dns = Some(bs);
    }

    let mut hosts_ip: HashMap<String, IpAddr> = HashMap::new();
    if let Some(hosts) = dns_obj.get("hosts").and_then(|v| v.as_object()) {
        for (k, v) in hosts {
            let key = k.trim().to_ascii_lowercase();
            if let Some(ip) = v.as_str().and_then(|s| s.parse::<IpAddr>().ok()) {
                hosts_ip.insert(key, ip);
            } else if let Some(arr) = v.as_array() {
                for item in arr {
                    if let Some(ip) = item.as_str().and_then(|s| s.parse::<IpAddr>().ok()) {
                        hosts_ip.insert(key, ip);
                        break;
                    }
                }
            }
        }
    }

    let Some(servers) = dns_obj.get("servers").and_then(|v| v.as_array()) else {
        return out;
    };

    let mut cn_set = false;
    let mut local_overseas_set = false;
    let mut remote_set = false;
    for srv in servers {
        let (addr, is_cn, is_default) = if let Some(s) = srv.as_str() {
            (s, false, true)
        } else if let Some(obj) = srv.as_object() {
            let addr = obj.get("address").and_then(|v| v.as_str()).unwrap_or("");
            let domains = obj.get("domains").and_then(|v| v.as_array());
            let has_cn = domains
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .any(|d| d.eq_ignore_ascii_case("geosite:cn"))
                })
                .unwrap_or(false);
            let is_def = domains.map(|arr| arr.is_empty()).unwrap_or(true);
            let is_bootstrap = domains
                .map(|arr| {
                    !arr.is_empty()
                        && arr
                            .iter()
                            .filter_map(|v| v.as_str())
                            .all(|d| d.starts_with("full:"))
                })
                .unwrap_or(false);
            if is_bootstrap && out.bootstrap_dns.is_none()
                && let Ok(ip) = addr.trim().parse::<IpAddr>()
            {
                out.bootstrap_dns = Some(ip);
            }
            (addr, has_cn, is_def)
        } else {
            continue;
        };

        let Some((is_local_scheme, host, path)) = parse_doh_url(addr) else {
            continue;
        };
        let target = resolve_doh_target(&host, &hosts_ip);
        if is_cn && !cn_set {
            out.cn_target = target;
            out.cn_host = host;
            out.cn_path = path;
            cn_set = true;
        } else if is_default && is_local_scheme && !local_overseas_set {
            out.overseas_local = true;
            out.local_overseas_target = target;
            out.local_overseas_host = host;
            out.local_overseas_path = path;
            local_overseas_set = true;
        } else if is_default && !is_local_scheme && !remote_set {
            out.remote_target = target;
            out.remote_host = host;
            out.remote_path = path;
            remote_set = true;
        }
    }

    out
}

fn parse_doh_url(raw: &str) -> Option<(bool, String, String)> {
    let trimmed = raw.trim();
    let (is_local, rest) = if let Some(r) = trimmed.strip_prefix("https+local://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (false, r)
    } else {
        return None;
    };
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/dns-query"),
    };
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
    .trim();
    if host.is_empty() {
        return None;
    }
    Some((is_local, host.to_string(), path.to_string()))
}

fn resolve_doh_target(host: &str, hosts_ip: &HashMap<String, IpAddr>) -> String {
    if host.parse::<IpAddr>().is_ok() {
        return host.to_string();
    }
    let lower = host.to_ascii_lowercase();
    if let Some(ip) = hosts_ip.get(&lower) {
        return ip.to_string();
    }
    match lower.as_str() {
        "dns.alidns.com" => "223.5.5.5".into(),
        "doh.pub" => "1.12.12.12".into(),
        "dns.google" => "8.8.8.8".into(),
        "cloudflare-dns.com" | "1dot1dot1dot1.cloudflare-dns.com" | "one.one.one.one" => "1.1.1.1".into(),
        "dns.quad9.net" => "9.9.9.9".into(),
        _ => host.to_string(),
    }
}

fn parse_ws_ed(path: &str) -> (String, usize) {
    let Some((base, query)) = path.split_once('?') else {
        return (path.to_string(), 0);
    };
    let mut ed = 0usize;
    let mut kept = Vec::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k.eq_ignore_ascii_case("ed")
            && let Ok(n) = v.parse::<usize>()
        {
            ed = n.min(4096);
        } else if !pair.is_empty() {
            kept.push(pair);
        }
    }
    let clean = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    (clean, ed)
}

fn parse_range_u64(raw: Option<&str>, default: (u64, u64)) -> (u64, u64) {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default;
    };
    if let Some((a, b)) = s.split_once('-')
        && let (Ok(lo), Ok(hi)) = (a.trim().parse::<u64>(), b.trim().parse::<u64>())
    {
        return (lo.min(hi), lo.max(hi));
    }
    if let Ok(v) = s.parse::<u64>() {
        return (v, v);
    }
    default
}

fn parse_fragment_config(raw: &RawFragmentConfig) -> Option<FragmentConfig> {
    let packets = raw.packets.as_deref().unwrap_or("tlshello").trim().to_ascii_lowercase();
    let (tls_hello, packets_from, packets_to) = if packets.is_empty() || packets == "tlshello" {
        (true, 0, 1)
    } else {
        let (a, b) = parse_range_u64(Some(&packets), (1, 3));
        (false, a.max(1), b.max(a.max(1)))
    };
    let (len_lo, len_hi) = parse_range_u64(raw.length.as_deref(), (100, 200));
    let (delay_min_ms, delay_max_ms) = parse_range_u64(raw.interval.as_deref(), (10, 20));
    Some(FragmentConfig {
        tls_hello,
        packets_from,
        packets_to,
        len_min: (len_lo as usize).max(1),
        len_max: (len_hi as usize).max(len_lo as usize).max(1),
        delay_min_ms,
        delay_max_ms,
    })
}

fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let hex: String = s.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_routing_rules(routing: Option<&serde_json::Value>) -> Vec<RouteRule> {
    let Some(rules) = routing
        .and_then(|v| v.get("rules"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        let Some(obj) = rule.as_object() else { continue; };
        let tag = obj
            .get("outboundTag")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if tag.is_empty() || tag == "api" || tag == "dns-out" {
            continue;
        }
        if let Some(net) = obj.get("network").and_then(|v| v.as_str()) {
            let n = net.to_ascii_lowercase();
            if !n.is_empty() && !n.contains("tcp") {
                continue;
            }
        }
        if let Some(inbounds) = obj.get("inboundTag").and_then(|v| v.as_array())
            && !inbounds.is_empty()
        {
            let matches_traffic_inbound = inbounds.iter().filter_map(|v| v.as_str()).any(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "tun" | "socks" | "socks-in" | "http" | "http-in" | "mixed"
                )
            });
            if !matches_traffic_inbound {
                continue;
            }
        }
        if obj
            .get("protocol")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
        {
            continue;
        }
        if obj
            .get("source")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
            || obj
                .get("user")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || obj
                .get("process")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
        {
            continue;
        }

        let action = match tag.as_str() {
            "direct" | "freedom" => RouteAction::Direct,
            "block" | "blackhole" => RouteAction::Block,
            _ => RouteAction::Proxy,
        };

        let mut domains = Vec::new();
        let raw_domains = obj.get("domain").and_then(|v| v.as_array());
        if let Some(arr) = raw_domains {
            for item in arr.iter().filter_map(|v| v.as_str()) {
                if let Some(m) = parse_domain_matcher(item) {
                    domains.push(m);
                }
            }
            if !arr.is_empty() && domains.is_empty() {
                continue;
            }
        }

        let mut ips = Vec::new();
        let raw_ips = obj.get("ip").and_then(|v| v.as_array());
        if let Some(arr) = raw_ips {
            for item in arr.iter().filter_map(|v| v.as_str()) {
                if let Some(m) = parse_ip_matcher(item) {
                    ips.push(m);
                }
            }
            if !arr.is_empty() && ips.is_empty() {
                continue;
            }
        }

        let ports = parse_port_ranges(obj.get("port"));
        out.push(RouteRule {
            domains,
            ips,
            ports,
            action,
        });
    }
    out
}

fn parse_domain_matcher(raw: &str) -> Option<DomainMatcher> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("geosite:") {
        let tag = rest.split('@').next().unwrap_or("").trim().to_ascii_lowercase();
        return (!tag.is_empty()).then_some(DomainMatcher::Geosite(tag));
    }
    if let Some(rest) = s.strip_prefix("domain:") {
        let d = rest.trim().trim_end_matches('.').to_ascii_lowercase();
        return (!d.is_empty()).then_some(DomainMatcher::Domain(d));
    }
    if let Some(rest) = s.strip_prefix("full:") {
        let d = rest.trim().trim_end_matches('.').to_ascii_lowercase();
        return (!d.is_empty()).then_some(DomainMatcher::Full(d));
    }
    if let Some(rest) = s.strip_prefix("regexp:") {
        return (!rest.is_empty()).then_some(DomainMatcher::Regexp(rest.to_string()));
    }
    if let Some(rest) = s.strip_prefix("ext:") {
        let tag = rest.rsplit(':').next().unwrap_or("").split('@').next().unwrap_or("").trim().to_ascii_lowercase();
        return (!tag.is_empty()).then_some(DomainMatcher::Geosite(tag));
    }
    Some(DomainMatcher::Substr(s.to_ascii_lowercase()))
}

fn parse_ip_matcher(raw: &str) -> Option<IpMatcher> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("geoip:") {
        let (negate, tag) = match rest.strip_prefix('!') {
            Some(t) => (true, t.trim().to_ascii_lowercase()),
            None => (false, rest.trim().to_ascii_lowercase()),
        };
        return (!tag.is_empty()).then_some(IpMatcher::Geoip { tag, negate });
    }
    if let Some(rest) = s.strip_prefix("ext:") {
        let raw_tag = rest.rsplit(':').next().unwrap_or("").trim();
        let (negate, tag) = match raw_tag.strip_prefix('!') {
            Some(t) => (true, t.trim().to_ascii_lowercase()),
            None => (false, raw_tag.to_ascii_lowercase()),
        };
        return (!tag.is_empty()).then_some(IpMatcher::Geoip { tag, negate });
    }
    if let Ok(net) = s.parse::<ipnet::IpNet>() {
        return Some(IpMatcher::Cidr(net));
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(IpMatcher::Cidr(ipnet::IpNet::from(ip)));
    }
    None
}

fn parse_port_ranges(val: Option<&serde_json::Value>) -> Vec<(u16, u16)> {
    let Some(v) = val else { return Vec::new(); };
    if let Some(n) = v.as_u64()
        && let Ok(p) = u16::try_from(n)
    {
        return vec![(p, p)];
    }
    let Some(s) = v.as_str() else { return Vec::new(); };
    let mut out = Vec::new();
    for part in s.split(',') {
        let p = part.trim();
        if let Some((a, b)) = p.split_once('-')
            && let (Ok(lo), Ok(hi)) = (a.trim().parse::<u16>(), b.trim().parse::<u16>())
        {
            if lo == 0 && hi == 65535 {
                return Vec::new();
            }
            out.push((lo.min(hi), lo.max(hi)));
        } else if let Ok(port) = p.parse::<u16>() {
            out.push((port, port));
        }
    }
    out
}

#[derive(Debug, Deserialize)]
struct XrayConfig {
    dns: Option<serde_json::Value>,
    routing: Option<serde_json::Value>,
    inbounds: Option<Vec<InboundConfig>>,
    outbounds: Option<Vec<OutboundConfig>>,
}

#[derive(Debug, Deserialize)]
struct InboundConfig {
    listen: Option<String>,
    port: Option<u16>,
    protocol: Option<String>,
    settings: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct OutboundConfig {
    tag: Option<String>,
    protocol: Option<String>,
    settings: Option<VlessSettings>,
    #[serde(rename = "streamSettings")]
    stream_settings: Option<StreamSettings>,
}

#[derive(Debug, Deserialize)]
struct VlessSettings {
    vnext: Option<Vec<VnextConfig>>,
    address: Option<String>,
    port: Option<u16>,
    id: Option<String>,
    fragment: Option<RawFragmentConfig>,
}

#[derive(Debug, Deserialize)]
struct RawFragmentConfig {
    packets: Option<String>,
    length: Option<String>,
    interval: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VnextConfig {
    address: String,
    port: Option<u16>,
    users: Option<Vec<VlessUser>>,
}

#[derive(Debug, Deserialize)]
struct VlessUser {
    id: String,
}

#[derive(Debug, Default, Deserialize)]
struct StreamSettings {
    #[serde(rename = "tlsSettings")]
    tls_settings: Option<TlsSettings>,
    #[serde(rename = "wsSettings")]
    ws_settings: Option<WsSettings>,
    sockopt: Option<SockoptSettings>,
}

#[derive(Debug, Default, Deserialize)]
struct SockoptSettings {
    #[serde(rename = "dialerProxy")]
    dialer_proxy: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TlsSettings {
    #[serde(rename = "serverName")]
    server_name: Option<String>,
    #[serde(rename = "allowInsecure")]
    allow_insecure: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct WsSettings {
    path: Option<String>,
    host: Option<String>,
    headers: Option<HashMap<String, String>>,
}
