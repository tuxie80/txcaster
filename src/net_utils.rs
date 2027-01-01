use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};

/// Returns `true` when `local_ip` and `target_ip` belong to the same IPv4 subnet under `netmask`.
fn same_ipv4_subnet(local_ip: Ipv4Addr, netmask: Ipv4Addr, target_ip: Ipv4Addr) -> bool {
    let mask = u32::from(netmask);
    if mask == 0 {
        return false;
    }
    (u32::from(local_ip) & mask) == (u32::from(target_ip) & mask)
}

/// Selects the local interface matching `target_ip` with the longest netmask prefix
/// so a specific `/24` LAN NIC always beats a broader `/8` virtual/VPN adapter.
fn select_best_lan_ip(ifaces: &[(Ipv4Addr, Ipv4Addr)], target_ip: Ipv4Addr) -> Option<Ipv4Addr> {
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for &(ip, netmask) in ifaces {
        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
            continue;
        }
        if same_ipv4_subnet(ip, netmask, target_ip) {
            let prefix_len = u32::from(netmask).count_ones();
            if best.is_none_or(|(best_prefix, _)| prefix_len > best_prefix) {
                best = Some((prefix_len, ip));
            }
        }
    }
    best.map(|(_, ip)| ip)
}

/// Filters and ranks candidate private IPv4 interfaces for fallback LAN scanning:
/// skips `/32` point-to-point VPN masks (`255.255.255.255`) and zero masks, and prefers
/// standard `192.168.x.x` LAN subnets over typical VPN/tunnel ranges (`10.x` / `172.16-31.x`).
fn filter_and_rank_lan_scan_ipv4s(ifaces: &[(Ipv4Addr, Ipv4Addr)]) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut candidates: Vec<(Ipv4Addr, Ipv4Addr)> = Vec::new();
    for &(ip, netmask) in ifaces {
        if !ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
            continue;
        }
        let mask_bits = u32::from(netmask);
        if mask_bits == 0 || mask_bits == u32::MAX {
            continue;
        }
        if !candidates.iter().any(|(existing, _)| *existing == ip) {
            candidates.push((ip, netmask));
        }
    }

    candidates.sort_by_key(|&(ip, netmask)| {
        let octets = ip.octets();
        let prefix = u32::from(netmask).count_ones();
        let is_192_168 = octets[0] == 192 && octets[1] == 168;
        let is_typical_lan_prefix = (20..=28).contains(&prefix);
        match (is_192_168, is_typical_lan_prefix) {
            (true, true) => 0u8,
            (true, false) => 1u8,
            (false, true) => 2u8,
            (false, false) => 3u8,
        }
    });
    candidates
}

/// Returns non-loopback, non-link-local private IPv4 interfaces with their netmasks for LAN scanning,
/// filtering out `/32` point-to-point VPN interfaces and prioritizing standard `192.168.x.x` LANs.
pub fn get_lan_scan_ipv4s() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let v4_ifaces: Vec<(Ipv4Addr, Ipv4Addr)> = ifaces
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| match iface.addr {
            if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.netmask)),
            _ => None,
        })
        .collect();
    filter_and_rank_lan_scan_ipv4s(&v4_ifaces)
}

/// Returns the primary outbound IPv4 address for reaching `target_ip` (does not transmit packets).
/// Prefers an active local interface on the same subnet as `target_ip` (longest-prefix match) so
/// VPN tunnel adapters (e.g. `10.2.0.2/8`) never hijack LAN DLNA stream URLs when a direct LAN NIC exists.
pub fn get_local_lan_ip(target_ip: &str) -> Ipv4Addr {
    // Parse IPv4 literals directly so `connect()` never triggers a blocking DNS lookup.
    if let Ok(target_v4) = target_ip.trim().parse::<Ipv4Addr>() {
        if let Ok(ifaces) = if_addrs::get_if_addrs() {
            let v4_ifaces: Vec<(Ipv4Addr, Ipv4Addr)> = ifaces
                .into_iter()
                .filter(|iface| !iface.is_loopback())
                .filter_map(|iface| match iface.addr {
                    if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.netmask)),
                    _ => None,
                })
                .collect();
            if let Some(ip) = select_best_lan_ip(&v4_ifaces, target_v4) {
                return ip;
            }
        }
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(SocketAddrV4::new(target_v4, 80)).is_ok()
            && let Ok(local) = sock.local_addr()
            && let IpAddr::V4(ip) = local.ip()
            && !ip.is_loopback()
            && !ip.is_link_local()
            && !ip.is_unspecified()
        {
            return ip;
        }
    }

    for ip in get_all_local_ipv4s() {
        if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
            return ip;
        }
    }
    Ipv4Addr::LOCALHOST
}

/// Enumerates all active non-loopback, non-link-local IPv4 interface addresses (primary first).
pub fn get_all_local_ipv4s() -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(local) = sock.local_addr()
        && let IpAddr::V4(ip) = local.ip()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
    {
        ips.push(ip);
    }

    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let IpAddr::V4(ip) = iface.ip()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ips.contains(&ip)
            {
                ips.push(ip);
            }
        }
    }

    if ips.is_empty() {
        ips.push(Ipv4Addr::UNSPECIFIED);
    }
    ips
}

/// Formats seconds as `HH:MM:SS` for UPnP and GUI display.
pub fn format_hms(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "00:00:00".to_string();
    }
    // Clamp to 999:59:59 so absurd/overflowing floats never produce bogus UPnP timestamps.
    let total = seconds.min(3_599_999.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn parse_nonneg_finite(s: &str) -> Option<f64> {
    let v = s.trim().parse::<f64>().ok()?;
    if v.is_finite() && v >= 0.0 { Some(v) } else { None }
}

/// Parses UPnP seconds component supporting both `SS.ms` and `SS.F0/F1` (AVTransport:1 §2.2.15).
fn parse_hms_seconds(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    if let Some((before_slash, denom_str)) = trimmed.split_once('/') {
        let (whole_str, num_str) = before_slash.split_once('.')?;
        let whole = parse_nonneg_finite(whole_str)?;
        let num = parse_nonneg_finite(num_str)?;
        let denom = parse_nonneg_finite(denom_str)?;
        if denom <= 0.0 {
            return Some(whole);
        }
        let res = whole + (num / denom);
        return if res.is_finite() && res >= 0.0 { Some(res) } else { None };
    }
    parse_nonneg_finite(trimmed)
}

/// Parses `HH:MM:SS(.ms)` or UPnP `H+:MM:SS.F0/F1` into non-negative finite seconds.
pub fn parse_hms(hms: &str) -> f64 {
    let trimmed = hms.trim().trim_start_matches('+');
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.eq_ignore_ascii_case("NOT_IMPLEMENTED")
        || trimmed.eq_ignore_ascii_case("NONE")
    {
        return 0.0;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    let val = match parts.as_slice() {
        [h, m, s] => {
            let Some(hh) = parse_nonneg_finite(h) else { return 0.0 };
            let Some(mm) = parse_nonneg_finite(m) else { return 0.0 };
            let Some(ss) = parse_hms_seconds(s) else { return 0.0 };
            hh * 3600.0 + mm * 60.0 + ss
        }
        [m, s] => {
            let Some(mm) = parse_nonneg_finite(m) else { return 0.0 };
            let Some(ss) = parse_hms_seconds(s) else { return 0.0 };
            mm * 60.0 + ss
        }
        [s] => parse_hms_seconds(s).unwrap_or(0.0),
        _ => 0.0,
    };
    if val.is_finite() && val >= 0.0 { val } else { 0.0 }
}

/// Minimal XML 1.0 text/attribute escaping that also strips illegal XML 1.0 control characters.
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {
                // Skip illegal XML 1.0 characters
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hms_roundtrip() {
        assert_eq!(format_hms(0.0), "00:00:00");
        assert_eq!(format_hms(5423.0), "01:30:23");
        assert_eq!(format_hms(f64::NAN), "00:00:00");
        assert_eq!(format_hms(f64::INFINITY), "00:00:00");
        assert_eq!(format_hms(-15.0), "00:00:00");
        assert!((parse_hms("01:30:23.5") - 5423.5).abs() < 0.01);
        assert!((parse_hms("01:23:45.500/1000") - (3600.0 + 23.0 * 60.0 + 45.5)).abs() < 0.01);
        assert_eq!(parse_hms("NOT_IMPLEMENTED"), 0.0);
        assert_eq!(parse_hms("NaN"), 0.0);
        assert_eq!(parse_hms("inf"), 0.0);
        assert_eq!(parse_hms("-00:05:00"), 0.0);
    }

    #[test]
    fn test_xml_escape_strips_illegal_control_chars() {
        let escaped = xml_escape("Movie\x00\x1B & <Test>\t\n");
        assert_eq!(escaped, "Movie &amp; &lt;Test&gt;\t\n");
    }

    #[test]
    fn test_same_ipv4_subnet() {
        let mask24 = Ipv4Addr::new(255, 255, 255, 0);
        assert!(same_ipv4_subnet(
            Ipv4Addr::new(192, 168, 0, 231),
            mask24,
            Ipv4Addr::new(192, 168, 0, 92)
        ));
        assert!(!same_ipv4_subnet(
            Ipv4Addr::new(10, 2, 0, 2),
            mask24,
            Ipv4Addr::new(192, 168, 0, 92)
        ));
        assert!(!same_ipv4_subnet(
            Ipv4Addr::new(192, 168, 0, 231),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(192, 168, 0, 92)
        ));
    }

    #[test]
    fn test_select_best_lan_ip_longest_prefix_match() {
        let ifaces = vec![
            (Ipv4Addr::new(10, 2, 0, 2), Ipv4Addr::new(255, 0, 0, 0)),       // /8 VPN/virtual
            (Ipv4Addr::new(10, 2, 5, 10), Ipv4Addr::new(255, 255, 255, 0)),  // /24 LAN NIC
            (Ipv4Addr::new(192, 168, 1, 5), Ipv4Addr::new(255, 255, 255, 0)),
        ];
        // /24 must beat /8 even though /8 appears earlier in the list
        assert_eq!(
            select_best_lan_ip(&ifaces, Ipv4Addr::new(10, 2, 5, 99)),
            Some(Ipv4Addr::new(10, 2, 5, 10))
        );
        // Reversed order still picks /24
        let reversed = vec![
            (Ipv4Addr::new(10, 2, 5, 10), Ipv4Addr::new(255, 255, 255, 0)),
            (Ipv4Addr::new(10, 2, 0, 2), Ipv4Addr::new(255, 0, 0, 0)),
        ];
        assert_eq!(
            select_best_lan_ip(&reversed, Ipv4Addr::new(10, 2, 5, 99)),
            Some(Ipv4Addr::new(10, 2, 5, 10))
        );
    }

    #[test]
    fn test_filter_and_rank_lan_scan_ipv4s() {
        let ifaces = vec![
            (Ipv4Addr::new(10, 2, 0, 2), Ipv4Addr::new(255, 255, 255, 255)), // /32 VPN (skip)
            (Ipv4Addr::new(10, 8, 0, 2), Ipv4Addr::new(255, 0, 0, 0)),       // /8 VPN
            (Ipv4Addr::new(172, 16, 0, 5), Ipv4Addr::new(255, 255, 255, 0)), // /24 corporate/docker
            (Ipv4Addr::new(192, 168, 0, 25), Ipv4Addr::new(255, 255, 255, 0)), // /24 home LAN
            (Ipv4Addr::new(8, 8, 8, 8), Ipv4Addr::new(255, 255, 255, 0)),    // public (skip)
            (Ipv4Addr::new(169, 254, 1, 2), Ipv4Addr::new(255, 255, 0, 0)),  // link-local (skip)
            (Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0)),              // loopback (skip)
        ];
        let ranked = filter_and_rank_lan_scan_ipv4s(&ifaces);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].0, Ipv4Addr::new(192, 168, 0, 25));
        assert_eq!(ranked[1].0, Ipv4Addr::new(172, 16, 0, 5));
        assert_eq!(ranked[2].0, Ipv4Addr::new(10, 8, 0, 2));
    }
}
