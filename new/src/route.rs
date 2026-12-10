use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

#[derive(Debug, Default)]
struct GeoSiteIndex {
    full: HashSet<String>,
    domain: HashSet<String>,
    substr: Vec<String>,
    regex: Vec<Regex>,
}

impl GeoSiteIndex {
    fn matches(&self, domain_lower: &str) -> bool {
        let d = domain_lower.trim_end_matches('.');
        if d.is_empty() {
            return false;
        }
        if self.full.contains(d) {
            return true;
        }
        if !self.domain.is_empty() {
            let mut cur = d;
            loop {
                if self.domain.contains(cur) {
                    return true;
                }
                let Some(idx) = cur.find('.') else { break; };
                cur = &cur[idx + 1..];
            }
        }
        self.substr.iter().any(|s| d.contains(s.as_str())) || self.regex.iter().any(|re| re.is_match(d))
    }
}

#[derive(Debug, Default)]
struct GeoIpIndex {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl GeoIpIndex {
    fn finalize(&mut self) {
        merge_u32(&mut self.v4);
        merge_u128(&mut self.v6);
    }

    fn matches(&self, ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                let x = u32::from_be_bytes(v4.octets());
                let idx = self.v4.partition_point(|&(start, _)| start <= x);
                idx > 0 && x <= self.v4[idx - 1].1
            }
            IpAddr::V6(v6) => {
                let x = u128::from_be_bytes(v6.octets());
                let idx = self.v6.partition_point(|&(start, _)| start <= x);
                idx > 0 && x <= self.v6[idx - 1].1
            }
        }
    }
}

pub struct Router {
    sites: RwLock<HashMap<String, GeoSiteIndex>>,
    ips: RwLock<HashMap<String, GeoIpIndex>>,
    geosite_path: Option<PathBuf>,
    geoip_path: Option<PathBuf>,
    loaded_sites: RwLock<HashSet<String>>,
    loaded_ips: RwLock<HashSet<String>>,
}

static ROUTER: OnceLock<Router> = OnceLock::new();

pub fn global() -> &'static Router {
    ROUTER.get_or_init(Router::init)
}

impl Router {
    fn init() -> Self {
        let geosite_path = find_asset("geosite.dat");
        let geoip_path = find_asset("geoip.dat");
        if let Some(ref p) = geosite_path {
            crate::log_line(format!("[ROUTE] loaded geosite.dat: {}", p.display()));
        } else {
            crate::log_line("[ROUTE] geosite.dat not found, using builtin fallback");
        }
        if let Some(ref p) = geoip_path {
            crate::log_line(format!("[ROUTE] loaded geoip.dat: {}", p.display()));
        } else {
            crate::log_line("[ROUTE] geoip.dat not found, using builtin fallback");
        }
        let r = Self {
            sites: RwLock::new(HashMap::new()),
            ips: RwLock::new(HashMap::new()),
            geosite_path,
            geoip_path,
            loaded_sites: RwLock::new(HashSet::new()),
            loaded_ips: RwLock::new(HashSet::new()),
        };
        r.init_builtin();
        r
    }

    fn init_builtin(&self) {
        let mut s = self.sites.write().unwrap();
        let mut private = GeoSiteIndex::default();
        for d in ["localhost", "local", "lan", "home.arpa"] {
            private.domain.insert(d.into());
        }
        s.insert("private".into(), private);

        let mut cn = GeoSiteIndex::default();
        for d in ["cn", "baidu.com", "qq.com", "taobao.com", "jd.com", "alipay.com", "aliyun.com", "bilibili.com"] {
            cn.domain.insert(d.into());
        }
        s.insert("cn".into(), cn);

        let mut i = self.ips.write().unwrap();
        let mut private_ip = GeoIpIndex::default();
        for (ip, p) in [
            (Ipv4Addr::new(10, 0, 0, 0), 8),
            (Ipv4Addr::new(172, 16, 0, 0), 12),
            (Ipv4Addr::new(192, 168, 0, 0), 16),
            (Ipv4Addr::new(127, 0, 0, 0), 8),
            (Ipv4Addr::new(169, 254, 0, 0), 16),
        ] {
            private_ip.v4.push(cidr_v4(ip.octets(), p));
        }
        for (ip, p) in [
            (Ipv6Addr::from(0xfe80_0000_0000_0000_0000_0000_0000_0000u128), 10),
            (Ipv6Addr::from(0xfc00_0000_0000_0000_0000_0000_0000_0000u128), 7),
            (Ipv6Addr::LOCALHOST, 128),
        ] {
            private_ip.v6.push(cidr_v6(ip.octets(), p));
        }
        private_ip.finalize();
        i.insert("private".into(), private_ip);
    }

    pub fn decide(&self, domain: Option<&str>, ip: Option<IpAddr>, port: Option<u16>) -> crate::config::RouteAction {
        use crate::config::{DomainMatcher, IpMatcher, RouteAction};

        let cfg = crate::config::global();
        let lower_domain = domain
            .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty());

        if let Some(ref d) = lower_domain
            && *d == cfg.server_addr.to_ascii_lowercase()
        {
            return RouteAction::Direct;
        }
        if let Some(ip_addr) = ip
            && crate::is_server_ip(ip_addr)
        {
            return RouteAction::Direct;
        }

        if cfg.routing_rules.is_empty() {
            if let Some(ref d) = lower_domain {
                if self.match_geosite("private", d) || self.match_geosite("cn", d) {
                    return RouteAction::Direct;
                }
                return RouteAction::Proxy;
            }
            if let Some(ip_addr) = ip
                && (self.is_private_ip(ip_addr) || self.match_geoip("cn", &ip_addr))
            {
                return RouteAction::Direct;
            }
            return RouteAction::Proxy;
        }

        for rule in &cfg.routing_rules {
            if !rule.ports.is_empty() {
                let Some(p) = port else { continue; };
                if !rule.ports.iter().any(|&(lo, hi)| p >= lo && p <= hi) {
                    continue;
                }
            }
            if !rule.domains.is_empty() {
                let Some(ref d) = lower_domain else { continue; };
                let matched = rule.domains.iter().any(|m| match m {
                    DomainMatcher::Geosite(tag) => self.match_geosite(tag, d),
                    DomainMatcher::Domain(dom) => d == dom || d.ends_with(&format!(".{dom}")),
                    DomainMatcher::Full(full) => d == full,
                    DomainMatcher::Substr(sub) => d.contains(sub.as_str()),
                    DomainMatcher::Regexp(pat) => Regex::new(pat).map(|re| re.is_match(d)).unwrap_or(false),
                });
                if !matched {
                    continue;
                }
            }
            if !rule.ips.is_empty() {
                let Some(ip_addr) = ip else { continue; };
                let matched = rule.ips.iter().any(|m| match m {
                    IpMatcher::Geoip { tag, negate } => {
                        let hit = if tag == "private" {
                            self.is_private_ip(ip_addr)
                        } else {
                            self.match_geoip(tag, &ip_addr)
                        };
                        if *negate { !hit } else { hit }
                    }
                    IpMatcher::Cidr(net) => net.contains(&ip_addr),
                });
                if !matched {
                    continue;
                }
            }
            return rule.action;
        }

        RouteAction::Proxy
    }

    pub fn is_direct_domain(&self, domain: &str) -> bool {
        self.decide(Some(domain), None, None) == crate::config::RouteAction::Direct
    }

    pub fn is_private_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) if v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_multicast() => return true,
            IpAddr::V6(v6) if v6.is_loopback() || v6.is_multicast() => return true,
            _ => {}
        }
        self.match_geoip("private", &ip)
    }

    pub fn is_direct_ip(&self, ip: IpAddr) -> bool {
        self.decide(None, Some(ip), None) == crate::config::RouteAction::Direct
    }

    pub fn is_direct_host(&self, host: &str) -> bool {
        let clean = host.trim().trim_matches(|c| c == '[' || c == ']');
        if let Ok(ip) = clean.parse::<IpAddr>() {
            self.is_direct_ip(ip)
        } else {
            self.is_direct_domain(clean)
        }
    }

    fn match_geosite(&self, tag: &str, lower: &str) -> bool {
        self.ensure_geosite(tag);
        self.sites
            .read()
            .ok()
            .and_then(|m| m.get(tag).map(|idx| idx.matches(lower)))
            .unwrap_or(false)
    }

    fn match_geoip(&self, tag: &str, ip: &IpAddr) -> bool {
        self.ensure_geoip(tag);
        self.ips
            .read()
            .ok()
            .and_then(|m| m.get(tag).map(|idx| idx.matches(ip)))
            .unwrap_or(false)
    }

    fn ensure_geosite(&self, tag: &str) {
        if self.loaded_sites.read().map(|s| s.contains(tag)).unwrap_or(true) {
            return;
        }
        if let Ok(mut s) = self.loaded_sites.write() {
            if !s.insert(tag.to_string()) {
                return;
            }
        }
        let Some(ref path) = self.geosite_path else { return; };
        if let Some(idx) = load_geosite_group(path, tag) {
            crate::log_line(format!(
                "[ROUTE] geosite:{tag} loaded (full={}, domain={}, substr={}, regex={})",
                idx.full.len(),
                idx.domain.len(),
                idx.substr.len(),
                idx.regex.len()
            ));
            if let Ok(mut m) = self.sites.write() {
                m.insert(tag.to_string(), idx);
            }
        }
    }

    fn ensure_geoip(&self, tag: &str) {
        if self.loaded_ips.read().map(|s| s.contains(tag)).unwrap_or(true) {
            return;
        }
        if let Ok(mut s) = self.loaded_ips.write() {
            if !s.insert(tag.to_string()) {
                return;
            }
        }
        let Some(ref path) = self.geoip_path else { return; };
        if let Some(idx) = load_geoip_group(path, tag) {
            crate::log_line(format!(
                "[ROUTE] geoip:{tag} loaded (v4={}, v6={})",
                idx.v4.len(),
                idx.v6.len()
            ));
            if let Ok(mut m) = self.ips.write() {
                m.insert(tag.to_string(), idx);
            }
        }
    }
}

fn find_asset(name: &str) -> Option<PathBuf> {
    if let Ok(asset_dir) = std::env::var("XRAY_LOCATION_ASSET") {
        let p = PathBuf::from(asset_dir).join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(ref cfg_dir) = crate::config::global().config_dir {
        let p = cfg_dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for p in [dir.join(name), dir.join("..").join("1").join(name), dir.join("..").join(name)] {
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for p in [
        PathBuf::from(name),
        PathBuf::from("..").join("1").join(name),
        PathBuf::from("..").join(name),
        PathBuf::from("1").join(name),
    ] {
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let (mut val, mut shift) = (0u64, 0u32);
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = read_varint(buf, pos)? as usize;
    if *pos + len > buf.len() {
        return None;
    }
    let slice = &buf[*pos..*pos + len];
    *pos += len;
    Some(slice)
}

fn skip_field(buf: &[u8], pos: &mut usize, wire: u64) -> Option<()> {
    match wire {
        0 => {
            read_varint(buf, pos)?;
            Some(())
        }
        1 => (*pos + 8 <= buf.len()).then(|| *pos += 8),
        2 => {
            read_bytes(buf, pos)?;
            Some(())
        }
        5 => (*pos + 4 <= buf.len()).then(|| *pos += 4),
        _ => None,
    }
}

fn load_geosite_group(path: &Path, target: &str) -> Option<GeoSiteIndex> {
    let data = std::fs::read(path).ok()?;
    let target_upper = target.to_ascii_uppercase();
    let mut pos = 0;
    while pos < data.len() {
        let tag = read_varint(&data, &mut pos)?;
        let (field, wire) = (tag >> 3, tag & 7);
        if field == 1 && wire == 2 {
            let entry = read_bytes(&data, &mut pos)?;
            if let Some(idx) = parse_geosite_entry(entry, &target_upper) {
                return Some(idx);
            }
        } else {
            skip_field(&data, &mut pos, wire)?;
        }
    }
    None
}

fn parse_geosite_entry(buf: &[u8], target_upper: &str) -> Option<GeoSiteIndex> {
    let mut pos = 0;
    let mut code: Option<&str> = None;
    let mut domains: Vec<&[u8]> = Vec::new();
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let (field, wire) = (tag >> 3, tag & 7);
        match (field, wire) {
            (1, 2) => {
                let s = std::str::from_utf8(read_bytes(buf, &mut pos)?).ok()?;
                if !s.eq_ignore_ascii_case(target_upper) {
                    return None;
                }
                code = Some(s);
            }
            (2, 2) => domains.push(read_bytes(buf, &mut pos)?),
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    code?;
    let mut idx = GeoSiteIndex::default();
    for d in domains {
        let mut p = 0;
        let (mut kind, mut val) = (0u64, "");
        while p < d.len() {
            let Some(t) = read_varint(d, &mut p) else { break; };
            match (t >> 3, t & 7) {
                (1, 0) => kind = read_varint(d, &mut p).unwrap_or(0),
                (2, 2) => {
                    if let Some(b) = read_bytes(d, &mut p)
                        && let Ok(s) = std::str::from_utf8(b)
                    {
                        val = s;
                    }
                }
                (_, w) => {
                    if skip_field(d, &mut p, w).is_none() {
                        break;
                    }
                }
            }
        }
        if val.is_empty() {
            continue;
        }
        match kind {
            0 => idx.substr.push(val.to_ascii_lowercase()),
            1 => {
                if let Ok(re) = Regex::new(val) {
                    idx.regex.push(re);
                }
            }
            2 => {
                idx.domain.insert(val.to_ascii_lowercase());
            }
            3 => {
                idx.full.insert(val.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    Some(idx)
}

fn load_geoip_group(path: &Path, target: &str) -> Option<GeoIpIndex> {
    let data = std::fs::read(path).ok()?;
    let target_upper = target.to_ascii_uppercase();
    let mut pos = 0;
    while pos < data.len() {
        let tag = read_varint(&data, &mut pos)?;
        let (field, wire) = (tag >> 3, tag & 7);
        if field == 1 && wire == 2 {
            let entry = read_bytes(&data, &mut pos)?;
            if let Some(idx) = parse_geoip_entry(entry, &target_upper) {
                return Some(idx);
            }
        } else {
            skip_field(&data, &mut pos, wire)?;
        }
    }
    None
}

fn parse_geoip_entry(buf: &[u8], target_upper: &str) -> Option<GeoIpIndex> {
    let mut pos = 0;
    let mut matched = false;
    let mut cidrs: Vec<&[u8]> = Vec::new();
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let (field, wire) = (tag >> 3, tag & 7);
        match (field, wire) {
            (1, 2) => {
                let s = std::str::from_utf8(read_bytes(buf, &mut pos)?).ok()?;
                if !s.eq_ignore_ascii_case(target_upper) {
                    return None;
                }
                matched = true;
            }
            (2, 2) => cidrs.push(read_bytes(buf, &mut pos)?),
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    if !matched {
        return None;
    }
    let mut idx = GeoIpIndex::default();
    for c in cidrs {
        let mut p = 0;
        let (mut ip_bytes, mut prefix) = (&[][..], 0u32);
        while p < c.len() {
            let Some(t) = read_varint(c, &mut p) else { break; };
            match (t >> 3, t & 7) {
                (1, 2) => {
                    if let Some(b) = read_bytes(c, &mut p) {
                        ip_bytes = b;
                    }
                }
                (2, 0) => prefix = read_varint(c, &mut p).unwrap_or(0) as u32,
                (_, w) => {
                    if skip_field(c, &mut p, w).is_none() {
                        break;
                    }
                }
            }
        }
        if ip_bytes.len() == 4 {
            idx.v4.push(cidr_v4(ip_bytes.try_into().unwrap(), prefix));
        } else if ip_bytes.len() == 16 {
            idx.v6.push(cidr_v6(ip_bytes.try_into().unwrap(), prefix));
        }
    }
    idx.finalize();
    Some(idx)
}

fn merge_u32(v: &mut Vec<(u32, u32)>) {
    if v.len() <= 1 {
        return;
    }
    v.sort_unstable();
    let mut w = 0usize;
    for i in 1..v.len() {
        let (s, e) = v[i];
        if s <= v[w].1.saturating_add(1) {
            if e > v[w].1 {
                v[w].1 = e;
            }
        } else {
            w += 1;
            v[w] = (s, e);
        }
    }
    v.truncate(w + 1);
}

fn merge_u128(v: &mut Vec<(u128, u128)>) {
    if v.len() <= 1 {
        return;
    }
    v.sort_unstable();
    let mut w = 0usize;
    for i in 1..v.len() {
        let (s, e) = v[i];
        if s <= v[w].1.saturating_add(1) {
            if e > v[w].1 {
                v[w].1 = e;
            }
        } else {
            w += 1;
            v[w] = (s, e);
        }
    }
    v.truncate(w + 1);
}

fn cidr_v4(ip: [u8; 4], prefix: u32) -> (u32, u32) {
    let addr = u32::from_be_bytes(ip);
    if prefix == 0 {
        return (0, u32::MAX);
    }
    if prefix >= 32 {
        return (addr, addr);
    }
    let mask = !((1u32 << (32 - prefix)) - 1);
    let start = addr & mask;
    (start, start | !mask)
}

fn cidr_v6(ip: [u8; 16], prefix: u32) -> (u128, u128) {
    let addr = u128::from_be_bytes(ip);
    if prefix == 0 {
        return (0, u128::MAX);
    }
    if prefix >= 128 {
        return (addr, addr);
    }
    let mask = !((1u128 << (128 - prefix)) - 1);
    let start = addr & mask;
    (start, start | !mask)
}
