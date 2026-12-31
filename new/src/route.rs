use ipnet::{Ipv4Net, Ipv6Net};
use prost::Message;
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
        r.preload_configured_tags();
        r
    }

    fn preload_configured_tags(&self) {
        use crate::config::{DomainMatcher, IpMatcher};
        let cfg = crate::config::global();
        let mut site_tags = HashSet::new();
        let mut ip_tags = HashSet::new();
        if cfg.routing_rules.is_empty() {
            site_tags.insert("private".to_string());
            site_tags.insert("cn".to_string());
            ip_tags.insert("private".to_string());
            ip_tags.insert("cn".to_string());
        } else {
            for rule in &cfg.routing_rules {
                for d in &rule.domains {
                    if let DomainMatcher::Geosite(tag) = d {
                        site_tags.insert(tag.clone());
                    }
                }
                for i in &rule.ips {
                    if let IpMatcher::Geoip { tag, .. } = i {
                        ip_tags.insert(tag.clone());
                    }
                }
            }
        }
        if let Some(ref path) = self.geosite_path
            && !site_tags.is_empty()
        {
            let loaded = load_geosite_groups(path, &site_tags);
            if let Ok(mut ls) = self.loaded_sites.write() {
                for t in &site_tags {
                    ls.insert(t.clone());
                }
            }
            if let Ok(mut map) = self.sites.write() {
                for (tag, idx) in loaded {
                    crate::log_line(format!(
                        "[ROUTE] geosite:{tag} preloaded (full={}, domain={}, substr={}, regex={})",
                        idx.full.len(),
                        idx.domain.len(),
                        idx.substr.len(),
                        idx.regex.len()
                    ));
                    map.insert(tag, idx);
                }
            }
        }
        if let Some(ref path) = self.geoip_path
            && !ip_tags.is_empty()
        {
            let loaded = load_geoip_groups(path, &ip_tags);
            if let Ok(mut li) = self.loaded_ips.write() {
                for t in &ip_tags {
                    li.insert(t.clone());
                }
            }
            if let Ok(mut map) = self.ips.write() {
                for (tag, idx) in loaded {
                    crate::log_line(format!(
                        "[ROUTE] geoip:{tag} preloaded (v4={}, v6={})",
                        idx.v4.len(),
                        idx.v6.len()
                    ));
                    map.insert(tag, idx);
                }
            }
        }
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
            && d.eq_ignore_ascii_case(&cfg.server_addr)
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
                    DomainMatcher::Domain(dom) => {
                        d == dom
                            || (d.len() > dom.len()
                                && d.ends_with(dom.as_str())
                                && d.as_bytes()[d.len() - dom.len() - 1] == b'.')
                    }
                    DomainMatcher::Full(full) => d == full,
                    DomainMatcher::Substr(sub) => d.contains(sub.as_str()),
                    DomainMatcher::Regexp(re) => re.is_match(d),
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

#[derive(Message)]
struct PbDomain {
    #[prost(int32, tag = "1")]
    kind: i32,
    #[prost(string, tag = "2")]
    value: String,
}

#[derive(Message)]
struct PbGeoSite {
    #[prost(string, tag = "1")]
    country_code: String,
    #[prost(message, repeated, tag = "2")]
    domain: Vec<PbDomain>,
}

#[derive(Message)]
struct PbGeoSiteList {
    #[prost(message, repeated, tag = "1")]
    entry: Vec<PbGeoSite>,
}

#[derive(Message)]
struct PbCidr {
    #[prost(bytes = "vec", tag = "1")]
    ip: Vec<u8>,
    #[prost(uint32, tag = "2")]
    prefix: u32,
}

#[derive(Message)]
struct PbGeoIp {
    #[prost(string, tag = "1")]
    country_code: String,
    #[prost(message, repeated, tag = "2")]
    cidr: Vec<PbCidr>,
}

#[derive(Message)]
struct PbGeoIpList {
    #[prost(message, repeated, tag = "1")]
    entry: Vec<PbGeoIp>,
}

fn build_geosite_index(site: PbGeoSite) -> GeoSiteIndex {
    let mut idx = GeoSiteIndex::default();
    for d in site.domain {
        if d.value.is_empty() {
            continue;
        }
        match d.kind {
            0 => idx.substr.push(d.value.to_ascii_lowercase()),
            1 => {
                if let Ok(re) = Regex::new(&d.value) {
                    idx.regex.push(re);
                }
            }
            2 => {
                idx.domain.insert(d.value.to_ascii_lowercase());
            }
            3 => {
                idx.full.insert(d.value.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    idx
}

fn load_geosite_groups(path: &Path, targets: &HashSet<String>) -> HashMap<String, GeoSiteIndex> {
    let mut out = HashMap::new();
    let Ok(data) = std::fs::read(path) else { return out; };
    let Ok(list) = PbGeoSiteList::decode(data.as_slice()) else { return out; };
    for site in list.entry {
        if let Some(tag) = targets.iter().find(|t| site.country_code.eq_ignore_ascii_case(t)) {
            out.insert(tag.clone(), build_geosite_index(site));
            if out.len() == targets.len() {
                break;
            }
        }
    }
    out
}

fn load_geosite_group(path: &Path, target: &str) -> Option<GeoSiteIndex> {
    let mut set = HashSet::with_capacity(1);
    set.insert(target.to_string());
    load_geosite_groups(path, &set).remove(target)
}

fn build_geoip_index(group: PbGeoIp) -> GeoIpIndex {
    let mut idx = GeoIpIndex::default();
    for c in group.cidr {
        if let Ok(b) = <[u8; 4]>::try_from(c.ip.as_slice()) {
            idx.v4.push(cidr_v4(b, c.prefix));
        } else if let Ok(b) = <[u8; 16]>::try_from(c.ip.as_slice()) {
            idx.v6.push(cidr_v6(b, c.prefix));
        }
    }
    idx.finalize();
    idx
}

fn load_geoip_groups(path: &Path, targets: &HashSet<String>) -> HashMap<String, GeoIpIndex> {
    let mut out = HashMap::new();
    let Ok(data) = std::fs::read(path) else { return out; };
    let Ok(list) = PbGeoIpList::decode(data.as_slice()) else { return out; };
    for group in list.entry {
        if let Some(tag) = targets.iter().find(|t| group.country_code.eq_ignore_ascii_case(t)) {
            out.insert(tag.clone(), build_geoip_index(group));
            if out.len() == targets.len() {
                break;
            }
        }
    }
    out
}

fn load_geoip_group(path: &Path, target: &str) -> Option<GeoIpIndex> {
    let mut set = HashSet::with_capacity(1);
    set.insert(target.to_string());
    load_geoip_groups(path, &set).remove(target)
}

macro_rules! impl_merge {
    ($name:ident, $t:ty) => {
        fn $name(v: &mut Vec<($t, $t)>) {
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
    };
}
impl_merge!(merge_u32, u32);
impl_merge!(merge_u128, u128);

fn cidr_v4(ip: [u8; 4], prefix: u32) -> (u32, u32) {
    let net = Ipv4Net::new(Ipv4Addr::from(ip), prefix.min(32) as u8).expect("valid v4 prefix");
    (u32::from(net.network()), u32::from(net.broadcast()))
}

fn cidr_v6(ip: [u8; 16], prefix: u32) -> (u128, u128) {
    let net = Ipv6Net::new(Ipv6Addr::from(ip), prefix.min(128) as u8).expect("valid v6 prefix");
    (u128::from(net.network()), u128::from(net.broadcast()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prost_geoip_and_cidr_decode() {
        let list = PbGeoIpList {
            entry: vec![PbGeoIp {
                country_code: "CN".into(),
                cidr: vec![
                    PbCidr { ip: vec![1, 2, 3, 4], prefix: 24 },
                    PbCidr { ip: Ipv6Addr::LOCALHOST.octets().to_vec(), prefix: 128 },
                ],
            }],
        };
        let encoded = list.encode_to_vec();
        let decoded = PbGeoIpList::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.entry[0].country_code, "CN");
        assert_eq!(cidr_v4([1, 2, 3, 4], 24), (u32::from(Ipv4Addr::new(1, 2, 3, 0)), u32::from(Ipv4Addr::new(1, 2, 3, 255))));
    }
}
