use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use url::Url;

use crate::APP_VERSION;
use crate::net_utils::{format_hms, get_all_local_ipv4s, get_local_lan_ip, parse_hms, xml_escape};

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

fn http_client(timeout_secs: u64) -> Client {
    Client::builder()
        .http1_only()
        .pool_max_idle_per_host(0)
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(timeout_secs.min(4)))
        .user_agent(format!("TxCaster/{APP_VERSION}"))
        .build()
        .unwrap_or_else(|_| Client::new())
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

fn parse_ssdp_headers(raw: &[u8]) -> HashMap<String, String> {
    let text = String::from_utf8_lossy(raw);
    let mut map = HashMap::new();
    for line in text.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_ascii_uppercase(), v.trim().to_string());
        }
    }
    map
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

pub fn fetch_device_description(location: &str, server_hint: &str, timeout_secs: u64) -> Option<TVDevice> {
    let client = http_client(timeout_secs);
    let resp = client.get(location).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let xml = resp.text().ok()?;
    parse_device_description_xml(&xml, location, server_hint)
}

pub fn parse_device_description_xml(xml: &str, location: &str, server_hint: &str) -> Option<TVDevice> {
    let doc = roxmltree::Document::parse(xml).ok()?;

    let mut url_base = location.to_string();
    for node in doc.descendants() {
        if node.is_element()
            && node.tag_name().name() == "URLBase"
            && let Some(t) = node.text()
        {
            let t = t.trim();
            if !t.is_empty() {
                url_base = t.to_string();
                break;
            }
        }
    }
    let base_url = Url::parse(&url_base).or_else(|_| Url::parse(location)).ok()?;

    let device_node = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "device")?;

    let host = Url::parse(location)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_default();

    let mut friendly_name = direct_child_text(device_node, "friendlyName");
    if friendly_name.is_empty() {
        friendly_name = if host.is_empty() { "DLNA TV".to_string() } else { host.clone() };
    }
    let manufacturer = direct_child_text(device_node, "manufacturer");
    let model_name = direct_child_text(device_node, "modelName");
    let udn = direct_child_text(device_node, "UDN");

    let mut av_transport_url: Option<String> = None;
    let mut rendering_control_url: Option<String> = None;

    for node in doc.descendants() {
        if !node.is_element() || node.tag_name().name() != "service" {
            continue;
        }
        let stype = direct_child_text(node, "serviceType");
        let ctrl = direct_child_text(node, "controlURL");
        if ctrl.is_empty() {
            continue;
        }
        let full_ctrl = base_url.join(&ctrl).map(|u| u.to_string()).unwrap_or(ctrl);
        if stype.contains("AVTransport") && av_transport_url.is_none() {
            av_transport_url = Some(full_ctrl);
        } else if stype.contains("RenderingControl") && rendering_control_url.is_none() {
            rendering_control_url = Some(full_ctrl);
        }
    }

    let av_transport_url = av_transport_url?;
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
pub fn check_tv_reachable(device: &TVDevice, timeout_ms: u64) -> bool {
    use std::net::ToSocketAddrs as _;
    let (host, port) = Url::parse(&device.av_transport_url)
        .ok()
        .and_then(|u| Some((u.host_str()?.to_string(), u.port_or_known_default()?)))
        .unwrap_or_else(|| (device.host.clone(), 80));
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return is_tcp_port_open(ip, port, timeout_ms);
    }
    let timeout = Duration::from_millis(timeout_ms);
    (host.as_str(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
        .map(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
        .unwrap_or(false)
}

fn check_samsung_rest_api(ip: &str) -> Option<String> {
    let client = http_client(1);
    let resp = client.get(format!("http://{ip}:8001/api/v2/")).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: serde_json::Value = resp.json().ok()?;
    let name = val
        .get("device")
        .and_then(|d| d.get("name"))
        .and_then(|v| v.as_str())
        .or_else(|| val.get("name").and_then(|v| v.as_str()))
        .unwrap_or("Samsung TV");
    let model = val
        .get("device")
        .and_then(|d| d.get("modelName"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Some(format!("{name} ({model})").trim().to_string())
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
    if input.starts_with("http://") || input.starts_with("https://") {
        return fetch_device_description(input, "", timeout_secs);
    }

    let ip: Ipv4Addr = input.parse().ok()?;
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
        if let Some(dev) = fetch_device_description(&url, "", timeout_secs) {
            return Some(dev);
        }
    }

    if let Some(cb) = log_cb
        && let Some(tizen) = check_samsung_rest_api(input)
    {
        cb(format!(
            "Samsung TV ({tizen}) detected on {input}:8001, but DLNA DMR port (9197/7676) did not respond."
        ));
    }
    None
}

fn ssdp_search_on_interface(iface_ip: Ipv4Addr, timeout_secs: f32) -> (HashMap<String, String>, HashSet<String>) {
    let mut locations = HashMap::new();
    let mut hosts = HashSet::new();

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

    for _ in 0..2 {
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
        thread::sleep(Duration::from_millis(120));
    }

    let deadline = Instant::now() + Duration::from_secs_f32(timeout_secs);
    let mut buf = [0u8; 8192];
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = std_sock.set_read_timeout(Some(rem.min(Duration::from_millis(350))));
        match std_sock.recv_from(&mut buf) {
            Ok((n, addr)) => {
                hosts.insert(addr.ip().to_string());
                let headers = parse_ssdp_headers(&buf[..n]);
                if let Some(loc) = headers.get("LOCATION") {
                    locations
                        .entry(loc.clone())
                        .or_insert_with(|| headers.get("SERVER").cloned().unwrap_or_default());
                }
            }
            Err(_) => continue,
        }
    }

    (locations, hosts)
}

fn scan_lan_for_tvs(log_cb: Arc<dyn Fn(String) + Send + Sync>) -> Vec<TVDevice> {
    let local_ip = get_local_lan_ip("8.8.8.8");
    if local_ip.is_loopback() || local_ip.is_unspecified() {
        return Vec::new();
    }
    let octets = local_ip.octets();
    let subnet_prefix = format!("{}.{}.{}.", octets[0], octets[1], octets[2]);
    log_cb(format!(
        "SSDP found no renderers — running fallback TCP scan on {subnet_prefix}0/24..."
    ));

    let all_ips: Vec<Ipv4Addr> = (1u8..=254)
        .map(|last| Ipv4Addr::new(octets[0], octets[1], octets[2], last))
        .filter(|&ip| ip != local_ip)
        .collect();

    let mut handles = Vec::new();
    for chunk in all_ips.chunks(8) {
        let ips = chunk.to_vec();
        handles.push(thread::spawn(move || {
            let mut found = Vec::new();
            for ip in ips {
                for port in [9197u16, 7676, 52323, 55000, 8001] {
                    if is_tcp_port_open(ip, port, 240) {
                        found.push(ip);
                        break;
                    }
                }
            }
            found
        }));
    }

    let mut candidates = Vec::new();
    for h in handles {
        if let Ok(mut v) = h.join() {
            candidates.append(&mut v);
        }
    }

    if !candidates.is_empty() {
        let list: Vec<String> = candidates.iter().map(|ip| ip.to_string()).collect();
        log_cb(format!("TCP scan found candidate host(s): {}", list.join(", ")));
    }

    let mut probe_handles = Vec::new();
    for ip in candidates {
        let cb = Arc::clone(&log_cb);
        probe_handles.push(thread::spawn(move || {
            probe_tv_by_ip(&ip.to_string(), 2, Some(cb.as_ref()))
        }));
    }

    let mut devices = Vec::new();
    for h in probe_handles {
        if let Ok(Some(dev)) = h.join() {
            devices.push(dev);
        }
    }
    devices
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
    for ip in &ifaces {
        let ip = *ip;
        handles.push(thread::spawn(move || ssdp_search_on_interface(ip, timeout_secs)));
    }

    let mut locations: HashMap<String, String> = HashMap::new();
    let mut ssdp_hosts: HashSet<String> = HashSet::new();
    for h in handles {
        if let Ok((locs, hosts)) = h.join() {
            for (k, v) in locs {
                locations.entry(k).or_insert(v);
            }
            ssdp_hosts.extend(hosts);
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

    let mut fetch_handles = Vec::new();
    for (loc, srv) in locations {
        fetch_handles.push(thread::spawn(move || fetch_device_description(&loc, &srv, 2)));
    }
    for h in fetch_handles {
        if let Ok(Some(dev)) = h.join() {
            push_unique(&mut devices, &mut seen_keys, &mut found_hosts, dev);
        }
    }

    let local_set: HashSet<String> = iface_strs.into_iter().collect();
    let mut probe_handles = Vec::new();
    for host in ssdp_hosts {
        if !found_hosts.contains(&host) && !local_set.contains(&host) {
            probe_handles.push(thread::spawn(move || probe_tv_by_ip(&host, 2, None)));
        }
    }
    for h in probe_handles {
        if let Ok(Some(dev)) = h.join() {
            push_unique(&mut devices, &mut seen_keys, &mut found_hosts, dev);
        }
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
    let op_flag = if seekable_bytes { "01" } else { "00" };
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
    let protocol_info = "http-get:*:image/jpeg:DLNA.ORG_PN=JPEG_LRG;DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=00D00000000000000000000000000000";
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
    client: Client,
    poll_client: Client,
}

impl DLNAController {
    const SERVICE_TYPE: &'static str = "urn:schemas-upnp-org:service:AVTransport:1";
    const RENDERING_SERVICE_TYPE: &'static str = "urn:schemas-upnp-org:service:RenderingControl:1";

    pub fn new(device: TVDevice) -> Self {
        Self {
            device,
            // SetAVTransportURI on Samsung Tizen / LG webOS can take 5-12s while tearing down a
            // previous paused decoder and probing non-faststart MP4 moov atoms over LAN.
            client: http_client(15),
            poll_client: http_client(4),
        }
    }

    fn soap_call(&self, action: &str, body_inner: &str) -> Result<String, String> {
        self.soap_call_service(
            &self.client,
            &self.device.av_transport_url,
            Self::SERVICE_TYPE,
            action,
            body_inner,
            1,
        )
    }

    fn soap_call_poll(&self, action: &str, body_inner: &str) -> Result<String, String> {
        self.soap_call_service(
            &self.poll_client,
            &self.device.av_transport_url,
            Self::SERVICE_TYPE,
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
            &self.poll_client,
            rc_url,
            Self::RENDERING_SERVICE_TYPE,
            action,
            body_inner,
            0,
        )
    }

    fn soap_call_service(
        &self,
        client: &Client,
        endpoint_url: &str,
        service_type: &str,
        action: &str,
        body_inner: &str,
        retries: u32,
    ) -> Result<String, String> {
        let envelope = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
             <s:Body>\
             <u:{action} xmlns:u=\"{service_type}\">{body_inner}</u:{action}>\
             </s:Body>\
             </s:Envelope>"
        );

        let mut last_err = String::new();
        let mut retry_delay_ms = 350u64;
        for attempt in 0..=retries {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(retry_delay_ms));
            }
            match client
                .post(endpoint_url)
                .header("Content-Type", "text/xml; charset=\"utf-8\"")
                .header("SOAPACTION", format!("\"{service_type}#{action}\""))
                .header("Connection", "close")
                .body(envelope.clone())
                .send()
            {
                Ok(resp) => {
                    let status = resp.status();
                    let text = resp.text().unwrap_or_default();
                    if !status.is_success() {
                        let preview: String = text.chars().take(250).collect();
                        last_err = format!("UPnP SOAP {action} HTTP {status}: {preview}");
                        if attempt < retries && is_transient_transition_fault(action, &text) {
                            retry_delay_ms = 450;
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
        let fast_client = Client::builder()
            .http1_only()
            .pool_max_idle_per_host(0)
            .no_proxy()
            .connect_timeout(Duration::from_millis(500))
            .timeout(Duration::from_millis(900))
            .user_agent(format!("TxCaster/{APP_VERSION}"))
            .build()
            .map_err(|e| format!("HTTP client error: {e}"))?;

        let envelope = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
             <s:Body>\
             <u:Stop xmlns:u=\"{svc}\"><InstanceID>0</InstanceID></u:Stop>\
             </s:Body>\
             </s:Envelope>",
            svc = Self::SERVICE_TYPE
        );

        let resp = fast_client
            .post(&self.device.av_transport_url)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPACTION", format!("\"{}#Stop\"", Self::SERVICE_TYPE))
            .header("Connection", "close")
            .body(envelope)
            .send()
            .map_err(|e| format!("UPnP SOAP Stop connection error: {}", format_reqwest_error(&e)))?;

        if !resp.status().is_success() {
            return Err(format!("UPnP SOAP Stop HTTP {}", resp.status()));
        }
        Ok(())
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

/// Detects transient UPnP AVTransport state-transition faults (701 Transition not available,
/// 705 Transport is locked) that Smart TVs occasionally emit right after `Stop` during rapid seeks.
fn is_transient_transition_fault(action: &str, body: &str) -> bool {
    if !matches!(action, "SetAVTransportURI" | "Play") {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains(">701<")
        || lower.contains(">705<")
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

        let closed_dev = TVDevice {
            friendly_name: "Offline TV".to_string(),
            manufacturer: String::new(),
            model_name: String::new(),
            host: "127.0.0.1".to_string(),
            location: "http://127.0.0.1:1/dmr".to_string(),
            av_transport_url: "http://127.0.0.1:1/upnp/control/AVTransport1".to_string(),
            rendering_control_url: None,
            udn: String::new(),
            is_samsung: false,
        };
        assert!(!check_tv_reachable(&closed_dev, 300));
    }
}
