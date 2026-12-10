# mini-vless

Minimal 100% Safe Rust (`edition = 2024`, `unsafe_code = "forbid"`, `warnings = "deny"`) VLESS + WebSocket + TLS + Windows native TUN client, drop-in compatible with v2rayN `xray.exe`.

## File Map
- `src/main.rs` — CLI entry, mixed SOCKS5/HTTP listeners, VLESS+WS+TLS dialer (single-frame VLESS+ClientHello coalescing in `WsWrapper`), IPv4/IPv6 dual-stack server fallback, Bootstrap UDP DNS resolver.
- `src/config.rs` — v2rayN/Xray `config.json` & CLI parser (`version`, `run -c`, `-test`, auto `config.json` fallback); parses `inbounds` (mixed/socks/http/tun), `outbounds` (vless+ws+tls), and `dns` (CN DoH, remote/local overseas DoH, Bootstrap DNS).
- `src/tun_windows.rs` — Native Windows Wintun (`wintun-rs` + `xray-rs-window`) + `smoltcp 0.14` (CUBIC, `Checksum::Tx`), IPv4+IPv6 routes, `IP_UNICAST_IF`/`IPV6_UNICAST_IF` + physical IP bind + `weakhostsend=disabled` loop guard, UDP/53 -> DoH, non-53 UDP -> ICMP Port Unreachable.
- `src/dns.rs` — Zero-plaintext DoH: 8-conn keep-alive pools + 120s cache; CN direct DoH, overseas remote DoH (default) or `https+local://` local DoH with remote fallback; IPv4/IPv6/domain agnostic.
- `src/route.rs` — Lazy protobuf loader for `geosite.dat` / `geoip.dat` (`private`, `cn`) with merged CIDR binary search; searches `XRAY_LOCATION_ASSET`, `config_dir`, exe dir, cwd.
- `src/pool.rs` — Pre-warm WS pool (`POOL_CAP=2`, `CONN_TTL_SECS=8`, `IDLE_SLEEP_SECS=15` -> 0% idle CPU).
- `src/debug_panel/` — `#[cfg(debug_assertions)]` only (zero Release overhead); HTTP UI `http://127.0.0.1:19876`, AI API `/ai/summary`.

## Build & Run (Offline)
```powershell
# Debug (admin for TUN, includes debug panel on :19876)
cargo run --offline -- run -c config.json

# Release (drop-in replacement for v2rayN bin\xray\xray.exe)
cargo build --release --offline
```
