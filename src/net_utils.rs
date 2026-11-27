use std::net::{IpAddr, Ipv4Addr, UdpSocket};

/// Returns the primary outbound IPv4 address for reaching `target_ip` (does not transmit packets).
pub fn get_local_lan_ip(target_ip: &str) -> Ipv4Addr {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        let dest = format!("{target_ip}:80");
        if sock.connect(&dest).is_ok() {
            if let Ok(local) = sock.local_addr() {
                if let IpAddr::V4(ip) = local.ip() {
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        return ip;
                    }
                }
            }
        }
    }

    for ip in get_all_local_ipv4s() {
        if !ip.is_loopback() && !ip.is_unspecified() {
            return ip;
        }
    }
    Ipv4Addr::LOCALHOST
}

/// Enumerates all active non-loopback, non-link-local IPv4 interface addresses (primary first).
pub fn get_all_local_ipv4s() -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(local) = sock.local_addr() {
                if let IpAddr::V4(ip) = local.ip() {
                    if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                        ips.push(ip);
                    }
                }
            }
        }
    }

    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let IpAddr::V4(ip) = iface.ip() {
                if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() && !ips.contains(&ip) {
                    ips.push(ip);
                }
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
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Parses `HH:MM:SS(.ms)` into seconds.
pub fn parse_hms(hms: &str) -> f64 {
    let trimmed = hms.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NOT_IMPLEMENTED") || trimmed.eq_ignore_ascii_case("NONE") {
        return 0.0;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [h, m, s] => {
            let hh = h.parse::<f64>().unwrap_or(0.0);
            let mm = m.parse::<f64>().unwrap_or(0.0);
            let ss = s.parse::<f64>().unwrap_or(0.0);
            hh * 3600.0 + mm * 60.0 + ss
        }
        [m, s] => {
            let mm = m.parse::<f64>().unwrap_or(0.0);
            let ss = s.parse::<f64>().unwrap_or(0.0);
            mm * 60.0 + ss
        }
        [s] => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Minimal XML text/attribute escaping.
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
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
        assert!((parse_hms("01:30:23.5") - 5423.5).abs() < 0.01);
        assert_eq!(parse_hms("NOT_IMPLEMENTED"), 0.0);
    }
}
