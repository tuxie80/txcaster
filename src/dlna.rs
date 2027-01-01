use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use url::{Host, Url};

use crate::APP_VERSION;
use crate::net_utils::{format_hms, get_all_local_ipv4s, get_lan_scan_ipv4s, parse_hms, xml_escape};

const DEFAULT_AV_TRANSPORT_SERVICE: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const DEFAULT_RENDERING_CONTROL_SERVICE: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const MAX_SSDP_LOCATIONS: usize = 64;
const MAX_LOCATIONS_PER_IP: usize = 8;
const MAX_SSDP_HOSTS: usize = 64;
const MAX_DEVICE_XML_BYTES: u64 = 512 * 1024;
const MAX_SOAP_BODY_BYTES: u64 = 256 * 1024;
const MAX_SAMSUNG_JSON_BYTES: u64 = 64 * 1024;
const MAX_DISCOVERY_WORKERS: usize = 8;

fn default_av_transport_service() -> String {
    DEFAULT_AV_TRANSPORT_SERVICE.to_string()
}

fn default_rendering_control_service() -> String {
    DEFAULT_RENDERING_CONTROL_SERVICE.to_string()
}

pub const COMMON_DMR_ENDPOINTS: &[(u16, &str)] = &[
    // Samsung Tizen / Orsay
    (9197, "/dmr"),
    (7676, "/dmr"),
    (7676, "/smp_2_"),
    (7676, "/smp_4_"),
    (7676, "/smp_7_"),
    (52235, "/dmr/SamsungMRDesc.xml"),
    (9119, "/screen_sharing"),
    // Sony Bravia
    (52323, "/dmr.xml"),
    // Panasonic Viera
    (55000, "/dmr/ddd.xml"),
    // LG / Philips / Android TV / Kodi / Generic UPnP
    (49152, "/description.xml"),
    (49153, "/description.xml"),
    (49154, "/description.xml"),
    (1400, "/xml/device_description.xml"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TVDevice {
    pub friendly_name: String,
    pub manufacturer: String,
    pub model_name: String,
    pub host: String,
    pub location: String,
    pub av_transport_url: String,
    #[allow(dead_code)]
    pub rendering_control_url: Option<String>,
    #[serde(default = "default_av_transport_service")]
    pub av_transport_service_type: String,
    #[serde(default = "default_rendering_control_service")]
    pub rendering_control_service_type: String,
    pub udn: String,
    pub is_samsung: bool,
}

impl TVDevice {
    pub fn matches_same_tv(&self, other: &TVDevice) -> bool {
        if self.av_transport_url == other.av_transport_url {
            return true;
        }
        !self.udn.is_empty() && self.udn == other.udn
    }

    pub fn display_label(&self) -> String {
        let brand = self
            .manufacturer
            .split_whitespace()
            .next()
            .filter(|s| !s.is_empty())
            .or(if self.is_samsung { Some("Samsung") } else { None })
            .unwrap_or("");
        let prefix = if !brand.is_empty() && !self.friendly_name.to_lowercase().contains(&brand.to_lowercase()) {
            format!("[{brand}] ")
        } else {
            String::new()
        };
        let model = if !self.model_name.is_empty() && !self.friendly_name.contains(&self.model_name) {
            format!(" ({})", self.model_name)
        } else {
            String::new()
        };
        format!("{prefix}{}{model} — {}", self.friendly_name, self.host)
    }
}

/// Shared HTTP/1.1 client with redirects disabled so SSDP / UPnP requests cannot be redirected
/// to loopback (`127.0.0.1`), cloud metadata (`169.254.169.254`), or external hosts, and we avoid
/// spawning throwaway Tokio runtimes on every probe or `stop_fast` call.
/// Stable version-independent DLNA controller identity so Samsung Tizen Device Connection Manager
/// recognizes TxCaster consistently across restarts and updates instead of treating each build as a new device.
const DLNA_USER_AGENT: &str = "TxCaster UPnP/1.1 DLNADOC/1.50";
const DLNA_FRIENDLY_NAME: &str = "TxCaster";

fn shared_http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .http1_only()
            .pool_max_idle_per_host(0)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .user_agent(DLNA_USER_AGENT)
            .build()
            .expect("valid static reqwest client config")
    })
}

/// Validates UPnP service type URN syntax: non-empty, <= 256 bytes, starts with `"urn:"`,
/// and contains only ASCII `[A-Za-z0-9._:-]+` (prevents HTTP header / XML injection).
pub fn is_valid_upnp_service_type(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.starts_with("urn:")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Validates that a UPnP/DLNA URL uses plain `http://` targeting a private RFC1918 LAN IPv4 address
/// (blocking userinfo, loopback, link-local metadata, unspecified, multicast, and public Internet targets).
/// When `expected_ip` is provided (from an SSDP UDP responder), the URL host must match it.
pub(crate) fn validate_lan_http_url(url_str: &str, expected_ip: Option<Ipv4Addr>) -> Option<(Url, Ipv4Addr)> {
    let parsed = Url::parse(url_str.trim()).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let Host::Ipv4(ip) = parsed.host()? else {
        return None;
    };
    if !ip.is_private() {
        return None;
    }
    if let Some(exp) = expected_ip
        && ip != exp
    {
        return None;
    }
    Some((parsed, ip))
}

fn read_bounded_body(resp: Response, max_bytes: u64) -> Result<String, String> {
    let mut buf = Vec::new();
    resp.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read HTTP response body: {e}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn format_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error as _;
    let kind = if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect failed"
    } else {
        "request failed"
    };
    let mut parts = vec![kind.to_string()];
    let mut src = err.source();
    let mut depth = 0;
    while let Some(s) = src {
        let msg = s.to_string();
        if !msg.is_empty() && !parts.iter().any(|p| p == &msg) {
            parts.push(msg);
        }
        src = s.source();
        depth += 1;
        if depth >= 4 {
            break;
        }
    }
    if parts.len() == 1 {
        format!("{err}")
    } else {
        parts.join(": ")
    }
}

/// Parses SSDP HTTP response headers, returning `None` if the datagram is not an `HTTP/1.x 200` reply.
fn parse_ssdp_headers(raw: &[u8]) -> Option<HashMap<String, String>> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.lines();
    let status_line = lines.next()?.trim();
    let mut parts = status_line.split_whitespace();
    let proto = parts.next()?;
    let code = parts.next()?;
    if !proto.to_ascii_uppercase().starts_with("HTTP/1.") || code != "200" {
        return None;
    }
    let mut map = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_ascii_uppercase(), v.trim().to_string());
        }
    }
    Some(map)
}

fn direct_child_text(node: roxmltree::Node<'_, '_>, local_name: &str) -> String {
    for child in node.children() {
        if child.is_element()
            && child.tag_name().name() == local_name
            && let Some(txt) = child.text()
        {
            return txt.trim().to_string();
        }
    }
    String::new()
}

fn fetch_device_description_inner(
    location: &str,
    server_hint: &str,
    timeout_secs: u64,
    expected_ip: Option<Ipv4Addr>,
) -> Option<TVDevice> {
    let (valid_url, _) = validate_lan_http_url(location, expected_ip)?;
    let resp = shared_http_client()
        .get(valid_url.as_str())
        .timeout(Duration::from_secs(timeout_secs.clamp(1, 30)))
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let xml = read_bounded_body(resp, MAX_DEVICE_XML_BYTES).ok()?;
    parse_device_description_xml(&xml, valid_url.as_str(), server_hint)
}

pub fn fetch_device_description(location: &str, server_hint: &str, timeout_secs: u64) -> Option<TVDevice> {
    fetch_device_description_inner(location, server_hint, timeout_secs, None)
}

pub fn parse_device_description_xml(xml: &str, location: &str, server_hint: &str) -> Option<TVDevice> {
    let (loc_url, loc_ip) = validate_lan_http_url(location, None)?;
    let doc = roxmltree::Document::parse(xml).ok()?;

    // Only accept <URLBase> when it stays on the same private LAN host as `location`
    let mut base_url = loc_url.clone();
    for node in doc.descendants() {
        if node.is_element()
            && node.tag_name().name() == "URLBase"
            && let Some(t) = node.text()
        {
            let t = t.trim();
            if !t.is_empty() {
                if let Some((u, _)) = validate_lan_http_url(t, Some(loc_ip)) {
                    base_url = u;
                }
                break;
            }
        }
    }

    let root_device_node = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "device")?;

    let host = loc_ip.to_string();

    let mut av_transport_url: Option<String> = None;
    let mut av_transport_service_type: Option<String> = None;
    let mut av_is_standard = false;
    let mut av_device_node: Option<roxmltree::Node<'_, '_>> = None;
    let mut rendering_control_url: Option<String> = None;
    let mut rendering_control_service_type: Option<String> = None;
    let mut rc_is_standard = false;

    for node in doc.descendants() {
        if !node.is_element() || node.tag_name().name() != "service" {
            continue;
        }
        let stype = direct_child_text(node, "serviceType");
        let ctrl = direct_child_text(node, "controlURL");
        if ctrl.is_empty() || !is_valid_upnp_service_type(&stype) {
            continue;
        }
        let Ok(joined) = base_url.join(&ctrl) else {
            continue;
        };
        // Block SSRF via malicious absolute <controlURL> pointing to loopback or another host
        if validate_lan_http_url(joined.as_str(), Some(loc_ip)).is_none() {
            continue;
        }
        let full_ctrl = joined.to_string();
        if stype.contains("AVTransport") {
            let is_std = stype.starts_with("urn:schemas-upnp-org:service:AVTransport:");
            if av_transport_url.is_none() || (is_std && !av_is_standard) {
                av_transport_url = Some(full_ctrl);
                av_transport_service_type = Some(stype);
                av_is_standard = is_std;
                av_device_node = node
                    .ancestors()
                    .find(|a| a.is_element() && a.tag_name().name() == "device");
            }
        } else if stype.contains("RenderingControl") {
            let is_std = stype.starts_with("urn:schemas-upnp-org:service:RenderingControl:");
            if rendering_control_url.is_none() || (is_std && !rc_is_standard) {
                rendering_control_url = Some(full_ctrl);
                rendering_control_service_type = Some(stype);
                rc_is_standard = is_std;
            }
        }
    }

    let av_transport_url = av_transport_url?;
    let dev_node = av_device_node.unwrap_or(root_device_node);

    let pick_field = |tag: &str| -> String {
        let v = direct_child_text(dev_node, tag);
        if !v.is_empty() {
            v
        } else {
            direct_child_text(root_device_node, tag)
        }
    };

    let mut friendly_name = pick_field("friendlyName");
    if friendly_name.is_empty() {
        friendly_name = if host.is_empty() { "DLNA TV".to_string() } else { host.clone() };
    }
    let manufacturer = pick_field("manufacturer");
    let model_name = pick_field("modelName");
    let udn = pick_field("UDN");

    let combined = format!("{friendly_name} {manufacturer} {model_name} {server_hint}").to_lowercase();
    let is_samsung = combined.contains("samsung") || combined.contains("tizen");

    Some(TVDevice {
        friendly_name,
        manufacturer,
        model_name,
        host,
        location: location.to_string(),
        av_transport_url,
        rendering_control_url,
        av_transport_service_type: av_transport_service_type
            .unwrap_or_else(default_av_transport_service),
        rendering_control_service_type: rendering_control_service_type
            .unwrap_or_else(default_rendering_control_service),
        udn,
        is_samsung,
    })
}

fn is_tcp_port_open(ip: Ipv4Addr, port: u16, timeout_ms: u64) -> bool {
    let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
}

/// Fast TCP reachability probe against the TV's UPnP `AVTransport` endpoint so TxCaster detects
/// a powered-off or unreachable TV in <= `timeout_ms` (instead of waiting 15+ seconds for SOAP retries).
/// Strictly enforces private RFC1918 LAN HTTP URL validation and never performs blocking DNS lookups.
pub fn check_tv_reachable(device: &TVDevice, timeout_ms: u64) -> bool {
    let Some((u, ip)) = validate_lan_http_url(&device.av_transport_url, None) else {
        return false;
    };
    let Some(port) = u.port_or_known_default() else {
        return false;
    };
    is_tcp_port_open(ip, port, timeout_ms.max(50))
}

fn check_samsung_rest_api(ip: Ipv4Addr) -> Option<String> {
    if !ip.is_private() {
        return None;
    }
    let resp = shared_http_client()
        .get(format!("http://{ip}:8001/api/v2/"))
        .timeout(Duration::from_secs(1))
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = read_bounded_body(resp, MAX_SAMSUNG_JSON_BYTES).ok()?;
    let val: serde_json::Value = serde_json::from_str(&body).ok()?;
    let name = val
        .get("device")
        .and_then(|d| d.get("name"))
        .and_then(|v| v.as_str())
        .or_else(|| val.get("name").and_then(|v| v.as_str()))
        .unwrap_or("Samsung TV")
        .trim();
    let model = val
        .get("device")
        .and_then(|d| d.get("modelName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if model.is_empty() {
        Some(name.to_string())
    } else {
        Some(format!("{name} ({model})"))
    }
}

pub fn probe_tv_by_ip(
    ip_or_url: &str,
    timeout_secs: u64,
    log_cb: Option<&(dyn Fn(String) + Send + Sync)>,
) -> Option<TVDevice> {
    let input = ip_or_url.trim();
    if input.is_empty() {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return fetch_device_description(input, "", timeout_secs);
    }

    // Support both bare IPv4 (`192.168.0.50`) and `ip:port` (`192.168.0.50:9197`)
    let (ip, explicit_port): (Ipv4Addr, Option<u16>) =
        if let Ok(sock_v4) = input.parse::<SocketAddrV4>() {
            (*sock_v4.ip(), Some(sock_v4.port()))
        } else {
            (input.parse::<Ipv4Addr>().ok()?, None)
        };
    if !ip.is_private() {
        return None;
    }

    if let Some(port) = explicit_port {
        if is_tcp_port_open(ip, port, 380) {
            for &(p, path) in COMMON_DMR_ENDPOINTS {
                if p == port {
                    let url = format!("http://{ip}:{port}{path}");
                    if let Some(dev) = fetch_device_description_inner(&url, "", timeout_secs, Some(ip)) {
                        return Some(dev);
                    }
                }
            }
            for fallback_path in ["/dmr", "/description.xml", "/dmr.xml", "/"] {
                let url = format!("http://{ip}:{port}{fallback_path}");
                if let Some(dev) = fetch_device_description_inner(&url, "", timeout_secs, Some(ip)) {
                    return Some(dev);
                }
            }
        }
        return None;
    }

    let mut unique_ports = Vec::new();
    for &(p, _) in COMMON_DMR_ENDPOINTS {
        if !unique_ports.contains(&p) {
            unique_ports.push(p);
        }
    }

    let open_ports: HashSet<u16> = unique_ports
        .into_iter()
        .filter(|&p| is_tcp_port_open(ip, p, 380))
        .collect();

    for &(port, path) in COMMON_DMR_ENDPOINTS {
        if !open_ports.contains(&port) {
            continue;
        }
        let url = format!("http://{ip}:{port}{path}");
        if let Some(dev) = fetch_device_description_inner(&url, "", timeout_secs, Some(ip)) {
            return Some(dev);
        }
    }

    if let Some(cb) = log_cb
        && let Some(tizen) = check_samsung_rest_api(ip)
    {
        cb(format!(
            "Samsung TV ({tizen}) detected on {ip}:8001, but DLNA DMR port (9197/7676) did not respond."
        ));
    }
    None
}

fn ssdp_search_on_interface(
    iface_ip: Ipv4Addr,
    timeout_secs: f32,
) -> (HashMap<String, (String, Ipv4Addr)>, HashSet<Ipv4Addr>) {
    let mut locations: HashMap<String, (String, Ipv4Addr)> = HashMap::new();
    let mut per_ip_counts: HashMap<Ipv4Addr, usize> = HashMap::new();
    let mut hosts: HashSet<Ipv4Addr> = HashSet::new();

    let sock = match Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) {
        Ok(s) => s,
        Err(_) => return (locations, hosts),
    };
    let _ = sock.set_reuse_address(true);
    let _ = sock.set_multicast_ttl_v4(3);

    if !iface_ip.is_unspecified() {
        let _ = sock.set_multicast_if_v4(&iface_ip);
        let bind_addr = SocketAddrV4::new(iface_ip, 0);
        if sock.bind(&bind_addr.into()).is_err() {
            let _ = sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into());
        }
    } else {
        let _ = sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into());
    }

    let std_sock: std::net::UdpSocket = sock.into();
    let multicast_dest = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
    let targets = [
        "urn:schemas-upnp-org:device:MediaRenderer:1",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "upnp:rootdevice",
        "ssdp:all",
    ];

    for burst in 0..2 {
        for st in targets {
            let msg = format!(
                "M-SEARCH * HTTP/1.1\r\n\
                 HOST: 239.255.255.250:1900\r\n\
                 MAN: \"ssdp:discover\"\r\n\
                 MX: 2\r\n\
                 ST: {st}\r\n\
                 USER-AGENT: TxCaster/{APP_VERSION} UPnP/1.1\r\n\r\n"
            );
            let _ = std_sock.send_to(msg.as_bytes(), multicast_dest);
        }
        if burst == 0 {
            thread::sleep(Duration::from_millis(120));
        }
    }

    let safe_timeout = if timeout_secs.is_finite() {
        timeout_secs.clamp(0.1, 30.0)
    } else {
        3.0
    };
    let deadline = Instant::now() + Duration::from_secs_f32(safe_timeout);
    let mut buf = [0u8; 8192];
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = std_sock.set_read_timeout(Some(rem.min(Duration::from_millis(350))));
        match std_sock.recv_from(&mut buf) {
            Ok((n, addr)) => {
                let IpAddr::V4(responder_ip) = addr.ip() else {
                    continue;
                };
                if !responder_ip.is_private() {
                    continue;
                }
                let Some(headers) = parse_ssdp_headers(&buf[..n]) else {
                    continue;
                };
                if hosts.len() < MAX_SSDP_HOSTS {
                    hosts.insert(responder_ip);
                }
                if let Some(loc) = headers.get("LOCATION")
                    && validate_lan_http_url(loc, Some(responder_ip)).is_some()
                {
                    let srv = headers.get("SERVER").cloned().unwrap_or_default();
                    if let Some((existing_srv, _)) = locations.get_mut(loc) {
                        if existing_srv.is_empty() && !srv.is_empty() {
                            *existing_srv = srv;
                        }
                    } else if locations.len() < MAX_SSDP_LOCATIONS
                        && per_ip_counts.get(&responder_ip).copied().unwrap_or(0)
                            < MAX_LOCATIONS_PER_IP
                    {
                        locations.insert(loc.clone(), (srv, responder_ip));
                        *per_ip_counts.entry(responder_ip).or_insert(0) += 1;
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(_) => break,
        }
    }

    (locations, hosts)
}

/// Runs a bounded worker pool over `items` (at most `MAX_DISCOVERY_WORKERS` OS threads).
fn run_bounded_pool<T, R, F>(items: Vec<T>, worker_fn: F) -> Vec<R>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> Option<R> + Send + Sync + 'static,
{
    if items.is_empty() {
        return Vec::new();
    }
    let worker_count = items.len().min(MAX_DISCOVERY_WORKERS);
    let queue = Arc::new(Mutex::new(VecDeque::from(items)));
    let results = Arc::new(Mutex::new(Vec::new()));
    let f = Arc::new(worker_fn);

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let q = Arc::clone(&queue);
        let out = Arc::clone(&results);
        let f = Arc::clone(&f);
        if let Ok(h) = thread::Builder::new()
            .name("dlna-discovery-worker".to_string())
            .spawn(move || {
                loop {
                    let next = {
                        let mut guard = q.lock().unwrap_or_else(|e| e.into_inner());
                        guard.pop_front()
                    };
                    let Some(item) = next else { break };
                    if let Some(res) = f(item) {
                        let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push(res);
                    }
                }
            })
        {
            handles.push(h);
        }
    }
    if handles.is_empty() {
        // Fallback inline execution if the OS refused every thread spawn
        loop {
            let next = {
                let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                guard.pop_front()
            };
            let Some(item) = next else { break };
            if let Some(res) = f(item) {
                let mut guard = results.lock().unwrap_or_else(|e| e.into_inner());
                guard.push(res);
            }
        }
    }
    for h in handles {
        let _ = h.join();
    }
    let mut guard = results.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

fn scan_lan_for_tvs(log_cb: Arc<dyn Fn(String) + Send + Sync>) -> Vec<TVDevice> {
    // Use `get_lan_scan_ipv4s()` which skips `/32` point-to-point VPN interfaces and prioritizes
    // standard physical LAN subnets (`192.168.x.x`) over VPN/tunnel adapters.
    let local_ip = match get_lan_scan_ipv4s().into_iter().next() {
        Some((ip, _mask)) => ip,
        None => return Vec::new(),
    };
    let octets = local_ip.octets();
    let subnet_prefix = format!("{}.{}.{}.", octets[0], octets[1], octets[2]);
    log_cb(format!(
        "SSDP found no renderers — running fallback TCP scan on {subnet_prefix}0/24..."
    ));

    let all_ips: Vec<Ipv4Addr> = (1u8..=254)
        .map(|last| Ipv4Addr::new(octets[0], octets[1], octets[2], last))
        .filter(|&ip| ip != local_ip)
        .collect();

    let mut scan_ports: Vec<u16> = Vec::new();
    for &(p, _) in COMMON_DMR_ENDPOINTS {
        if !scan_ports.contains(&p) {
            scan_ports.push(p);
        }
    }
    if !scan_ports.contains(&8001) {
        scan_ports.push(8001);
    }
    let scan_ports = Arc::new(scan_ports);

    let ports_for_scan = Arc::clone(&scan_ports);
    let candidates = run_bounded_pool(all_ips, move |ip| {
        for &port in ports_for_scan.iter() {
            if is_tcp_port_open(ip, port, 180) {
                return Some(ip);
            }
        }
        None
    });

    if !candidates.is_empty() {
        let list: Vec<String> = candidates.iter().map(|ip| ip.to_string()).collect();
        log_cb(format!("TCP scan found candidate host(s): {}", list.join(", ")));
    }

    let cb = Arc::clone(&log_cb);
    run_bounded_pool(candidates, move |ip| {
        probe_tv_by_ip(&ip.to_string(), 2, Some(cb.as_ref()))
    })
}

pub fn discover_dlna_tvs(
    timeout_secs: f32,
    log_cb: Arc<dyn Fn(String) + Send + Sync>,
    fallback_lan_scan: bool,
) -> Vec<TVDevice> {
    let ifaces = get_all_local_ipv4s();
    let iface_strs: Vec<String> = ifaces.iter().map(|i| i.to_string()).collect();
    log_cb(format!("SSDP scan on interface(s): {}", iface_strs.join(", ")));

    let mut handles = Vec::new();
    let mut inline_results = Vec::new();
    for ip in &ifaces {
        let ip = *ip;
        match thread::Builder::new()
            .name("dlna-ssdp".to_string())
            .spawn(move || ssdp_search_on_interface(ip, timeout_secs))
        {
            Ok(h) => handles.push(h),
            Err(_) => inline_results.push(ssdp_search_on_interface(ip, timeout_secs)),
        }
    }

    let mut locations: HashMap<String, (String, Ipv4Addr)> = HashMap::new();
    let mut per_ip_counts: HashMap<Ipv4Addr, usize> = HashMap::new();
    let mut ssdp_hosts: HashSet<Ipv4Addr> = HashSet::new();
    let mut all_batches = inline_results;
    for h in handles {
        if let Ok(batch) = h.join() {
            all_batches.push(batch);
        }
    }
    for (locs, hosts) in all_batches {
        for (k, (srv, ip)) in locs {
            if let Some((existing_srv, _)) = locations.get_mut(&k) {
                if existing_srv.is_empty() && !srv.is_empty() {
                    *existing_srv = srv;
                }
            } else if locations.len() < MAX_SSDP_LOCATIONS
                && per_ip_counts.get(&ip).copied().unwrap_or(0) < MAX_LOCATIONS_PER_IP
            {
                locations.insert(k, (srv, ip));
                *per_ip_counts.entry(ip).or_insert(0) += 1;
            }
        }
        for ip in hosts {
            if ssdp_hosts.len() < MAX_SSDP_HOSTS {
                ssdp_hosts.insert(ip);
            }
        }
    }

    log_cb(format!(
        "SSDP received {} URL(s) from {} host(s).",
        locations.len(),
        ssdp_hosts.len()
    ));

    let mut devices: Vec<TVDevice> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut found_hosts: HashSet<String> = HashSet::new();

    fn push_unique(
        devices: &mut Vec<TVDevice>,
        seen_keys: &mut HashSet<String>,
        found_hosts: &mut HashSet<String>,
        dev: TVDevice,
    ) {
        let key = if !dev.udn.is_empty() {
            dev.udn.clone()
        } else {
            dev.av_transport_url.clone()
        };
        if seen_keys.insert(key) {
            if !dev.host.is_empty() {
                found_hosts.insert(dev.host.clone());
            }
            devices.push(dev);
        }
    }

    let loc_items: Vec<(String, String, Ipv4Addr)> = locations
        .into_iter()
        .map(|(loc, (srv, ip))| (loc, srv, ip))
        .collect();
    for dev in run_bounded_pool(loc_items, |(loc, srv, ip)| {
        fetch_device_description_inner(&loc, &srv, 2, Some(ip))
    }) {
        push_unique(&mut devices, &mut seen_keys, &mut found_hosts, dev);
    }

    let local_set: HashSet<Ipv4Addr> = ifaces.into_iter().collect();
    let probe_targets: Vec<Ipv4Addr> = ssdp_hosts
        .into_iter()
        .filter(|ip| !local_set.contains(ip) && !found_hosts.contains(&ip.to_string()))
        .collect();
    for dev in run_bounded_pool(probe_targets, |ip| probe_tv_by_ip(&ip.to_string(), 2, None)) {
        push_unique(&mut devices, &mut seen_keys, &mut found_hosts, dev);
    }

    if devices.is_empty() && fallback_lan_scan {
        for dev in scan_lan_for_tvs(Arc::clone(&log_cb)) {
            push_unique(&mut devices, &mut seen_keys, &mut found_hosts, dev);
        }
    }

    devices.sort_by(|a, b| {
        (!a.is_samsung)
            .cmp(&(!b.is_samsung))
            .then_with(|| a.friendly_name.to_lowercase().cmp(&b.friendly_name.to_lowercase()))
    });
    devices
}

// =============================================================================
// DIDL-Lite + UPnP AVTransport SOAP Controller
// =============================================================================

pub fn build_didl_lite(
    title: &str,
    video_url: &str,
    mime_type: &str,
    duration_sec: f64,
    file_size: Option<u64>,
    seekable_bytes: bool,
    subtitle_url: Option<&str>,
) -> String {
    let op_flag = if seekable_bytes {
        "01"
    } else if duration_sec > 0.0 {
        "10"
    } else {
        "00"
    };
    let ci_flag = if seekable_bytes { "0" } else { "1" };
    let dlna_flags = format!(
        "DLNA.ORG_OP={op_flag};DLNA.ORG_CI={ci_flag};DLNA.ORG_FLAGS=01700000000000000000000000000000"
    );
    let protocol_info = format!("http-get:*:{mime_type}:{dlna_flags}");

    let mut res_attrs = vec![format!("protocolInfo=\"{}\"", xml_escape(&protocol_info))];
    if duration_sec > 0.0 {
        res_attrs.push(format!("duration=\"{}\"", format_hms(duration_sec)));
    }
    if let Some(sz) = file_size.filter(|&s| s > 0) {
        res_attrs.push(format!("size=\"{sz}\""));
    }

    let sub_xml = if let Some(sub) = subtitle_url {
        let esc = xml_escape(sub);
        format!(
            "<sec:CaptionInfoEx sec:type=\"srt\">{esc}</sec:CaptionInfoEx>\
             <sec:CaptionInfo sec:type=\"srt\">{esc}</sec:CaptionInfo>\
             <pv:subtitleFileType>SRT</pv:subtitleFileType>\
             <pv:subtitleFileUri>{esc}</pv:subtitleFileUri>\
             <res protocolInfo=\"http-get:*:text/srt:*\">{esc}</res>"
        )
    } else {
        String::new()
    };

    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
         xmlns:sec=\"http://www.sec.co.kr/\" \
         xmlns:pv=\"http://www.pv.com/pvns/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\">\
         <dc:title>{}</dc:title>\
         <upnp:class>object.item.videoItem.movie</upnp:class>\
         <res {}>{}</res>\
         {sub_xml}\
         </item>\
         </DIDL-Lite>",
        xml_escape(title),
        res_attrs.join(" "),
        xml_escape(video_url)
    )
}

/// Builds a DLNA `object.item.imageItem.photo` DIDL-Lite payload for displaying the TxCaster
/// Cinema Amber "Thank you for watching" card on the TV when a cast finishes naturally.
pub fn build_image_didl_lite(title: &str, image_url: &str, file_size: usize) -> String {
    let protocol_info = "http-get:*:image/jpeg:DLNA.ORG_PN=JPEG_LRG;DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=00D00000000000000000000000000000";
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"outro\" parentID=\"-1\" restricted=\"1\">\
         <dc:title>{}</dc:title>\
         <upnp:class>object.item.imageItem.photo</upnp:class>\
         <res protocolInfo=\"{}\" resolution=\"1920x1080\" size=\"{file_size}\">{}</res>\
         </item>\
         </DIDL-Lite>",
        xml_escape(title),
        xml_escape(protocol_info),
        xml_escape(image_url)
    )
}

#[derive(Clone)]
pub struct DLNAController {
    pub device: TVDevice,
}

impl DLNAController {
    pub fn new(device: TVDevice) -> Self {
        Self { device }
    }

    fn av_service_type(&self) -> &str {
        if self.device.av_transport_service_type.is_empty() {
            DEFAULT_AV_TRANSPORT_SERVICE
        } else {
            &self.device.av_transport_service_type
        }
    }

    fn rc_service_type(&self) -> &str {
        if self.device.rendering_control_service_type.is_empty() {
            DEFAULT_RENDERING_CONTROL_SERVICE
        } else {
            &self.device.rendering_control_service_type
        }
    }

    fn soap_call(&self, action: &str, body_inner: &str) -> Result<String, String> {
        // SetAVTransportURI on Samsung Tizen / LG webOS can take 5-12s while tearing down a
        // previous paused decoder and probing non-faststart MP4 moov atoms over LAN.
        // Allow up to 3 retries for transient 701/705 state-transition faults (450/750/1100 ms)
        // while keeping connection errors capped at a single retry.
        self.soap_call_service(
            Duration::from_secs(15),
            &self.device.av_transport_url,
            self.av_service_type(),
            action,
            body_inner,
            3,
        )
    }

    fn soap_call_poll(&self, action: &str, body_inner: &str) -> Result<String, String> {
        self.soap_call_service(
            Duration::from_secs(4),
            &self.device.av_transport_url,
            self.av_service_type(),
            action,
            body_inner,
            0,
        )
    }

    fn soap_call_rendering(&self, action: &str, body_inner: &str) -> Result<String, String> {
        let Some(rc_url) = self.device.rendering_control_url.as_deref().filter(|s| !s.is_empty()) else {
            return Err("TV does not expose UPnP RenderingControl".to_string());
        };
        self.soap_call_service(
            Duration::from_secs(4),
            rc_url,
            self.rc_service_type(),
            action,
            body_inner,
            0,
        )
    }

    fn soap_call_service(
        &self,
        timeout: Duration,
        endpoint_url: &str,
        service_type: &str,
        action: &str,
        body_inner: &str,
        retries: u32,
    ) -> Result<String, String> {
        if validate_lan_http_url(endpoint_url, None).is_none() {
            return Err(format!("Blocked non-LAN UPnP endpoint URL: {endpoint_url}"));
        }
        if !is_valid_upnp_service_type(service_type) {
            return Err(format!("Blocked invalid UPnP service type: {service_type}"));
        }
        let escaped_svc = xml_escape(service_type);
        let envelope = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
             <s:Body>\
             <u:{action} xmlns:u=\"{escaped_svc}\">{body_inner}</u:{action}>\
             </s:Body>\
             </s:Envelope>"
        );

        let client = shared_http_client();
        let mut last_err = String::new();
        let mut retry_delay_ms = 350u64;
        for attempt in 0..=retries {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(retry_delay_ms));
            }
            match client
                .post(endpoint_url)
                .timeout(timeout)
                .header("Content-Type", "text/xml; charset=\"utf-8\"")
                .header("SOAPACTION", format!("\"{service_type}#{action}\""))
                .header("FRIENDLYNAME.DLNA.ORG", DLNA_FRIENDLY_NAME)
                .header("Connection", "close")
                .body(envelope.clone())
                .send()
            {
                Ok(resp) => {
                    let status = resp.status();
                    let text = read_bounded_body(resp, MAX_SOAP_BODY_BYTES)?;
                    if !status.is_success() {
                        last_err = format_soap_http_error(action, status, &text);
                        if attempt < retries && is_transient_transition_fault(action, &text) {
                            retry_delay_ms = match attempt {
                                0 => 450,
                                1 => 750,
                                _ => 1100,
                            };
                            continue;
                        }
                        return Err(last_err);
                    }
                    return Ok(text);
                }
                Err(e) => {
                    retry_delay_ms = 350;
                    last_err = format!(
                        "UPnP SOAP {action} connection error ({endpoint_url}): {}",
                        format_reqwest_error(&e)
                    );
                    // Only retry once when the connection never established; do not replay mutating
                    // SOAP commands after a 15s post-connect read timeout.
                    if !e.is_connect() || attempt >= 1 {
                        return Err(last_err);
                    }
                }
            }
        }
        Err(last_err)
    }

    pub fn set_av_transport_uri(&self, uri: &str, didl_metadata: &str) -> Result<(), String> {
        let inner = format!(
            "<InstanceID>0</InstanceID>\
             <CurrentURI>{}</CurrentURI>\
             <CurrentURIMetaData>{}</CurrentURIMetaData>",
            xml_escape(uri),
            xml_escape(didl_metadata)
        );
        self.soap_call("SetAVTransportURI", &inner).map(|_| ())
    }

    pub fn play(&self) -> Result<(), String> {
        self.soap_call("Play", "<InstanceID>0</InstanceID><Speed>1</Speed>")
            .map(|_| ())
    }

    pub fn pause(&self) -> Result<(), String> {
        self.soap_call("Pause", "<InstanceID>0</InstanceID>").map(|_| ())
    }

    pub fn stop(&self) -> Result<(), String> {
        self.soap_call("Stop", "<InstanceID>0</InstanceID>").map(|_| ())
    }

    /// Fast short-timeout UPnP Stop used on application exit so the TV stops immediately
    /// instead of playing from buffer for ~10s and displaying a network error.
    pub fn stop_fast(&self) -> Result<(), String> {
        self.soap_call_service(
            Duration::from_millis(900),
            &self.device.av_transport_url,
            self.av_service_type(),
            "Stop",
            "<InstanceID>0</InstanceID>",
            0,
        )
        .map(|_| ())
    }

    pub fn seek(&self, target_sec: f64) -> Result<(), String> {
        let target = format_hms(target_sec);
        let inner = format!(
            "<InstanceID>0</InstanceID><Unit>REL_TIME</Unit><Target>{target}</Target>"
        );
        self.soap_call("Seek", &inner).map(|_| ())
    }

    pub fn get_position_info(&self) -> Result<(f64, f64), String> {
        let xml = self.soap_call_poll("GetPositionInfo", "<InstanceID>0</InstanceID>")?;
        let doc = roxmltree::Document::parse(&xml).map_err(|e| format!("Invalid XML: {e}"))?;
        let mut rel_time = 0.0;
        let mut duration = 0.0;
        for node in doc.descendants() {
            if !node.is_element() {
                continue;
            }
            match node.tag_name().name() {
                "RelTime" => {
                    if let Some(t) = node.text() {
                        rel_time = parse_hms(t);
                    }
                }
                "TrackDuration" => {
                    if let Some(t) = node.text() {
                        duration = parse_hms(t);
                    }
                }
                _ => {}
            }
        }
        Ok((rel_time, duration))
    }

    pub fn get_transport_state(&self) -> Result<String, String> {
        let xml = self.soap_call_poll("GetTransportInfo", "<InstanceID>0</InstanceID>")?;
        let doc = roxmltree::Document::parse(&xml).map_err(|e| format!("Invalid XML: {e}"))?;
        for node in doc.descendants() {
            if node.is_element()
                && node.tag_name().name() == "CurrentTransportState"
                && let Some(t) = node.text()
            {
                return Ok(t.trim().to_string());
            }
        }
        Ok("UNKNOWN".to_string())
    }

    pub fn has_rendering_control(&self) -> bool {
        self.device
            .rendering_control_url
            .as_deref()
            .is_some_and(|s| !s.is_empty())
    }

    pub fn get_volume(&self) -> Result<u8, String> {
        let xml = self.soap_call_rendering(
            "GetVolume",
            "<InstanceID>0</InstanceID><Channel>Master</Channel>",
        )?;
        parse_rendering_volume_xml(&xml).ok_or_else(|| "Missing CurrentVolume in SOAP response".to_string())
    }

    pub fn set_volume(&self, volume: u8) -> Result<(), String> {
        let v = volume.min(100);
        let inner = format!(
            "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{v}</DesiredVolume>"
        );
        self.soap_call_rendering("SetVolume", &inner).map(|_| ())
    }

    pub fn get_mute(&self) -> Result<bool, String> {
        let xml = self.soap_call_rendering(
            "GetMute",
            "<InstanceID>0</InstanceID><Channel>Master</Channel>",
        )?;
        parse_rendering_mute_xml(&xml).ok_or_else(|| "Missing CurrentMute in SOAP response".to_string())
    }

    pub fn set_mute(&self, muted: bool) -> Result<(), String> {
        let flag = if muted { 1 } else { 0 };
        let inner = format!(
            "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredMute>{flag}</DesiredMute>"
        );
        self.soap_call_rendering("SetMute", &inner).map(|_| ())
    }
}

/// Extracts UPnP `<errorCode>` and `<errorDescription>` from a SOAP Fault XML body so error
/// logs always show the real UPnP fault code instead of truncating inside `<s:Envelope>`.
fn format_soap_http_error(action: &str, status: reqwest::StatusCode, body: &str) -> String {
    if let Ok(doc) = roxmltree::Document::parse(body) {
        let mut code = None;
        let mut desc = None;
        let mut fault = None;
        for node in doc.descendants() {
            if !node.is_element() {
                continue;
            }
            match node.tag_name().name() {
                "errorCode" => {
                    if let Some(t) = node.text().map(str::trim).filter(|s| !s.is_empty()) {
                        code = Some(t.to_string());
                    }
                }
                "errorDescription" => {
                    if let Some(t) = node.text().map(str::trim).filter(|s| !s.is_empty()) {
                        desc = Some(t.to_string());
                    }
                }
                "faultstring" => {
                    if let Some(t) = node.text().map(str::trim).filter(|s| !s.is_empty()) {
                        fault = Some(t.to_string());
                    }
                }
                _ => {}
            }
        }
        if let Some(c) = code {
            return match desc {
                Some(d) => format!("UPnP SOAP {action} HTTP {status} — UPnP {c}: {d}"),
                None => format!("UPnP SOAP {action} HTTP {status} — UPnP {c}"),
            };
        }
        if let Some(f) = fault {
            return format!("UPnP SOAP {action} HTTP {status} — {f}");
        }
    }
    let preview: String = body.chars().take(600).collect();
    format!("UPnP SOAP {action} HTTP {status}: {preview}")
}

/// Detects transient UPnP AVTransport state-transition faults (701 Transition not available,
/// 705 Transport is locked) that Smart TVs occasionally emit right after `Stop` during rapid seeks.
fn is_transient_transition_fault(action: &str, body: &str) -> bool {
    if !matches!(action, "SetAVTransportURI" | "Play") {
        return false;
    }
    if let Ok(doc) = roxmltree::Document::parse(body) {
        let mut saw_error_code = false;
        let mut transient_desc = false;
        for node in doc.descendants() {
            if !node.is_element() {
                continue;
            }
            match node.tag_name().name() {
                "errorCode" => {
                    if let Some(code) = node.text().map(str::trim).filter(|s| !s.is_empty()) {
                        saw_error_code = true;
                        if matches!(code, "701" | "705") {
                            return true;
                        }
                    }
                }
                "errorDescription" => {
                    if let Some(desc) = node.text() {
                        let low = desc.to_ascii_lowercase();
                        if low.contains("transition not available")
                            || low.contains("transport is locked")
                        {
                            transient_desc = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if saw_error_code {
            return false;
        }
        return transient_desc;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("<errorcode>701</errorcode>")
        || lower.contains("<errorcode>705</errorcode>")
        || lower.contains("transition not available")
        || lower.contains("transport is locked")
}

fn parse_rendering_volume_xml(xml: &str) -> Option<u8> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    for node in doc.descendants() {
        if node.is_element()
            && node.tag_name().name() == "CurrentVolume"
            && let Some(t) = node.text()
            && let Ok(v) = t.trim().parse::<u16>()
        {
            return Some(v.min(100) as u8);
        }
    }
    None
}

fn parse_rendering_mute_xml(xml: &str) -> Option<bool> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    for node in doc.descendants() {
        if node.is_element()
            && node.tag_name().name() == "CurrentMute"
            && let Some(t) = node.text()
        {
            let s = t.trim();
            return Some(s == "1" || s.eq_ignore_ascii_case("true"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_transient_transition_fault() {
        let fault_701 = "<UPnPError><errorCode>701</errorCode><errorDescription>Transition not available</errorDescription></UPnPError>";
        let fault_705 = "<UPnPError><errorCode>705</errorCode><errorDescription>Transport is locked</errorDescription></UPnPError>";
        let fault_714 = "<UPnPError><errorCode>714</errorCode><errorDescription>Illegal MIME-type</errorDescription></UPnPError>";
        assert!(is_transient_transition_fault("SetAVTransportURI", fault_701));
        assert!(is_transient_transition_fault("Play", fault_705));
        assert!(!is_transient_transition_fault("Stop", fault_701));
        assert!(!is_transient_transition_fault("SetAVTransportURI", fault_714));

        let samsung_fault = r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/" xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>701</errorCode><errorDescription>Transition not available</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        let msg = format_soap_http_error("Play", reqwest::StatusCode::INTERNAL_SERVER_ERROR, samsung_fault);
        assert_eq!(msg, "UPnP SOAP Play HTTP 500 Internal Server Error — UPnP 701: Transition not available");
    }

    #[test]
    fn test_didl_lite_valid_xml() {
        let xml = build_didl_lite(
            "Dune & Part 2",
            "http://192.168.0.10:8200/video/abc.mkv",
            "video/x-matroska",
            5400.0,
            Some(123456),
            true,
            Some("http://192.168.0.10:8200/subtitles/abc.srt"),
        );
        assert!(roxmltree::Document::parse(&xml).is_ok());
        assert!(xml.contains("sec:CaptionInfoEx"));
        assert!(xml.contains("pv:subtitleFileUri"));
        assert!(xml.contains("01:30:00"));
        assert!(xml.contains("DLNA.ORG_OP=01;DLNA.ORG_CI=0"));

        // FFmpeg-transcoded stream with known duration advertises DLNA time-based seek (OP=10)
        // so Samsung/LG/TCL TV remote FF/RW/Skip works instead of showing "Not available".
        let xml_ff = build_didl_lite(
            "Asterix",
            "http://192.168.0.10:8200/video/abc.mkv",
            "video/x-matroska",
            4744.49,
            None,
            false,
            None,
        );
        assert!(roxmltree::Document::parse(&xml_ff).is_ok());
        assert!(xml_ff.contains("DLNA.ORG_OP=10;DLNA.ORG_CI=1"));
    }

    #[test]
    fn test_parse_samsung_dmr_xml() {
        let sample = r#"<?xml version="1.0"?>
        <root xmlns="urn:schemas-upnp-org:device-1-0">
          <device>
            <friendlyName>[TV] Samsung Q80T</friendlyName>
            <manufacturer>Samsung Electronics</manufacturer>
            <modelName>QE55Q80T</modelName>
            <UDN>uuid:1234</UDN>
            <serviceList>
              <service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                <controlURL>/upnp/control/AVTransport1</controlURL>
              </service>
            </serviceList>
          </device>
        </root>"#;
        let dev = parse_device_description_xml(sample, "http://192.168.0.50:9197/dmr", "").unwrap();
        assert!(dev.is_samsung);
        assert_eq!(dev.av_transport_url, "http://192.168.0.50:9197/upnp/control/AVTransport1");
    }

    #[test]
    fn test_parse_rendering_control_volume_and_mute() {
        let vol_xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetVolumeResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentVolume>37</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>"#;
        assert_eq!(parse_rendering_volume_xml(vol_xml), Some(37));

        let mute_on = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetMuteResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentMute>1</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>"#;
        assert_eq!(parse_rendering_mute_xml(mute_on), Some(true));

        let mute_off = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetMuteResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentMute>0</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>"#;
        assert_eq!(parse_rendering_mute_xml(mute_off), Some(false));
    }

    #[test]
    fn test_image_didl_lite_and_fast_unreachable_probe() {
        let xml = build_image_didl_lite(
            "Thank you for watching — TxCaster",
            "http://192.168.0.10:8200/outro/thankyou.jpg",
            82427,
        );
        assert!(roxmltree::Document::parse(&xml).is_ok());
        assert!(xml.contains("object.item.imageItem.photo"));
        assert!(xml.contains("image/jpeg"));
        assert!(xml.contains("1920x1080"));
        assert!(xml.contains("DLNA.ORG_OP=00"));

        let closed_dev = TVDevice {
            friendly_name: "Offline TV".to_string(),
            manufacturer: String::new(),
            model_name: String::new(),
            host: "127.0.0.1".to_string(),
            location: "http://127.0.0.1:1/dmr".to_string(),
            av_transport_url: "http://127.0.0.1:1/upnp/control/AVTransport1".to_string(),
            rendering_control_url: None,
            av_transport_service_type: default_av_transport_service(),
            rendering_control_service_type: default_rendering_control_service(),
            udn: String::new(),
            is_samsung: false,
        };
        assert!(!check_tv_reachable(&closed_dev, 300));
    }

    #[test]
    fn test_check_tv_reachable_rejects_ssrf_and_dns() {
        let make_dev = |url: &str, host: &str| TVDevice {
            friendly_name: "Test".to_string(),
            manufacturer: String::new(),
            model_name: String::new(),
            host: host.to_string(),
            location: url.to_string(),
            av_transport_url: url.to_string(),
            rendering_control_url: None,
            av_transport_service_type: default_av_transport_service(),
            rendering_control_service_type: default_rendering_control_service(),
            udn: String::new(),
            is_samsung: false,
        };
        // Even if a local listener is bound on 127.0.0.1, check_tv_reachable must reject loopback!
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let loopback_dev = make_dev(&format!("http://127.0.0.1:{port}/upnp"), "127.0.0.1");
        assert!(!check_tv_reachable(&loopback_dev, 300));

        // Link-local metadata, public IPs, DNS hostnames, and userinfo URLs must all be rejected
        assert!(!check_tv_reachable(&make_dev("http://169.254.169.254/latest", "169.254.169.254"), 300));
        assert!(!check_tv_reachable(&make_dev("http://8.8.8.8:80/upnp", "8.8.8.8"), 300));
        assert!(!check_tv_reachable(&make_dev("http://localhost:80/upnp", "localhost"), 300));
        assert!(!check_tv_reachable(&make_dev("http://evil.invalid:80/upnp", "evil.invalid"), 300));
        assert!(!check_tv_reachable(&make_dev("http://user:pass@192.168.1.10:9197/upnp", "192.168.1.10"), 300));
    }

    #[test]
    fn test_is_valid_upnp_service_type_and_standard_service_preference() {
        assert!(is_valid_upnp_service_type("urn:schemas-upnp-org:service:AVTransport:1"));
        assert!(is_valid_upnp_service_type("urn:schemas-upnp-org:service:RenderingControl:2"));
        assert!(!is_valid_upnp_service_type(""));
        assert!(!is_valid_upnp_service_type("http://example.com/service"));
        assert!(!is_valid_upnp_service_type("urn:foo\r\nX-Injected: 1"));
        assert!(!is_valid_upnp_service_type("urn:foo\"bar"));
        assert!(!is_valid_upnp_service_type("urn:foo bar"));
        assert!(!is_valid_upnp_service_type(&format!("urn:{}", "a".repeat(260))));

        // Standard UPnP AVTransport URN must be preferred over an earlier vendor-prefixed service
        let multi_svc_xml = r#"<?xml version="1.0"?>
        <root xmlns="urn:schemas-upnp-org:device-1-0">
          <device>
            <friendlyName>Multi Service TV</friendlyName>
            <serviceList>
              <service>
                <serviceType>urn:vendor-com:service:CustomAVTransport:1</serviceType>
                <controlURL>/vendor/avt</controlURL>
              </service>
              <service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                <controlURL>/upnp/control/AVTransport1</controlURL>
              </service>
            </serviceList>
          </device>
        </root>"#;
        let dev = parse_device_description_xml(multi_svc_xml, "http://192.168.0.50:9197/dmr", "").unwrap();
        assert_eq!(dev.av_transport_service_type, "urn:schemas-upnp-org:service:AVTransport:1");
        assert_eq!(dev.av_transport_url, "http://192.168.0.50:9197/upnp/control/AVTransport1");

        // False positive non-errorCode tag containing 701 must not trigger transient retry
        assert!(!is_transient_transition_fault("Play", "<root><other>701</other></root>"));
    }

    #[test]
    fn test_ssrf_and_ssdp_validation() {
        // Loopback, link-local metadata, public IPs, userinfo, and https must be rejected
        assert!(validate_lan_http_url("http://127.0.0.1:8080/dmr", None).is_none());
        assert!(validate_lan_http_url("http://169.254.169.254/latest/meta-data", None).is_none());
        assert!(validate_lan_http_url("http://8.8.8.8/dmr", None).is_none());
        assert!(validate_lan_http_url("https://192.168.1.50/dmr", None).is_none());
        assert!(validate_lan_http_url("http://user:pass@192.168.1.50:9197/dmr", None).is_none());
        assert!(validate_lan_http_url("http://user@192.168.1.50:9197/dmr", None).is_none());
        assert!(validate_lan_http_url("http://192.168.1.50:9197/dmr", Some(Ipv4Addr::new(192, 168, 1, 51))).is_none());
        assert!(validate_lan_http_url("http://192.168.1.50:9197/dmr", Some(Ipv4Addr::new(192, 168, 1, 50))).is_some());

        // Malicious <URLBase> / absolute <controlURL> targeting loopback must be ignored/rejected
        let hostile_xml = r#"<?xml version="1.0"?>
        <root xmlns="urn:schemas-upnp-org:device-1-0">
          <URLBase>http://127.0.0.1:9999/</URLBase>
          <device>
            <friendlyName>Fake TV</friendlyName>
            <serviceList>
              <service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:2</serviceType>
                <controlURL>http://127.0.0.1:9999/admin/reset</controlURL>
              </service>
            </serviceList>
          </device>
        </root>"#;
        assert!(parse_device_description_xml(hostile_xml, "http://192.168.0.50:9197/dmr", "").is_none());

        // Non-200 SSDP datagram must be rejected
        assert!(parse_ssdp_headers(b"NOTIFY * HTTP/1.1\r\nLOCATION: http://192.168.0.50/dmr\r\n\r\n").is_none());
        let ok = parse_ssdp_headers(b"HTTP/1.1 200 OK\r\nLOCATION: http://192.168.0.50/dmr\r\n\r\n").unwrap();
        assert_eq!(ok.get("LOCATION").map(String::as_str), Some("http://192.168.0.50/dmr"));
    }
}
