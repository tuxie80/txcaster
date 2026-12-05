use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use socket2::{SockRef, TcpKeepalive};

use crate::OUTRO_CARD_JPG;
use crate::ffmpeg::{StreamSession, apply_no_window, assign_child_to_kill_job};
use crate::net_utils::format_hms;
use crate::web_stream::{ExternalCastRequest, is_supported_stream_url, resolve_hls_single_variant};

pub const DEFAULT_HTTP_PORT: u16 = 8200;
const MAX_HEADER_LINE_BYTES: u64 = 8_192;
const MAX_HEADER_COUNT: usize = 64;
const MAX_API_BODY_BYTES: usize = 65_536;
const CACHE_READ_BYTES: usize = 65_536; // 64 KB reads match Windows pipe & TCP write granularity
const LIVE_STREAM_CACHE_BYTES: usize = 4 * 1024 * 1024; // 4 MB cap prevents WAN burst-download storms on live/DVR HLS
const LIVE_TV_STALL_TIMEOUT: Duration = Duration::from_secs(25);

/// Localhost-only callbacks allowing the TxCaster Companion Browser Extension (or local scripts)
/// to inspect status, cast sniffed browser streams, and stop playback over `127.0.0.1:<port>/api/*`.
pub struct BridgeHooks {
    pub status: Arc<dyn Fn() -> serde_json::Value + Send + Sync>,
    pub cast: Arc<dyn Fn(ExternalCastRequest) + Send + Sync>,
    pub stop: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StreamStats {
    pub media_bytes: u64,
    pub sub_served: bool,
    pub buffer_bytes: u64,
    pub buffer_cap_bytes: u64,
}

struct BufferTracker {
    filled: AtomicU64,
    capacity: AtomicU64,
}

impl BufferTracker {
    fn new(capacity: u64) -> Self {
        Self {
            filled: AtomicU64::new(0),
            capacity: AtomicU64::new(capacity),
        }
    }
}

struct ActiveCacheEntry {
    id: u64,
    cache: Arc<ByteRamCache>,
    tracker: Arc<BufferTracker>,
}

struct ServerState {
    session: RwLock<Option<StreamSession>>,
    active_procs: Mutex<Vec<Child>>,
    active_streams: Mutex<Vec<(u64, String, TcpStream)>>,
    active_caches: Mutex<Vec<ActiveCacheEntry>>,
    next_conn_id: AtomicU64,
    stream_epoch: AtomicU64,
    active_buffer: RwLock<Option<Arc<BufferTracker>>>,
    running: AtomicBool,
    bytes_sent_media: AtomicU64,
    bytes_sent_sub: AtomicU64,
    sub_served: AtomicBool,
    port: u16,
    log_cb: Arc<dyn Fn(String) + Send + Sync>,
    bridge: RwLock<Option<BridgeHooks>>,
}

impl ServerState {
    /// Atomically registers a newly spawned FFmpeg child ONLY if `expected_epoch` is still current
    /// and the server is running. If another request, Stop, or Exit superseded `expected_epoch`
    /// while FFmpeg was spawning (or while HLS was resolving), the child is IMMEDIATELY killed
    /// inside the mutex so zero orphaned background streams can ever leak.
    fn register_proc_for_epoch(&self, mut child: Child, expected_epoch: u64) -> Option<u32> {
        assign_child_to_kill_job(&child);
        let pid = child.id();
        if let Ok(mut procs) = self.active_procs.lock() {
            if !self.running.load(Ordering::Relaxed)
                || self.stream_epoch.load(Ordering::Acquire) != expected_epoch
            {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            procs.push(child);
            return Some(pid);
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    fn terminate_proc(&self, pid: u32) {
        if let Ok(mut procs) = self.active_procs.lock()
            && let Some(pos) = procs.iter().position(|c| c.id() == pid)
        {
            let mut child = procs.remove(pos);
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn kill_all_ffmpeg(&self) -> usize {
        let mut killed = 0usize;
        if let Ok(mut procs) = self.active_procs.lock() {
            for mut child in procs.drain(..) {
                let _ = child.kill();
                let _ = child.wait();
                killed += 1;
            }
        }
        killed
    }

    fn register_stream(&self, stream: &TcpStream, token: &str) -> Option<u64> {
        let cloned = stream.try_clone().ok()?;
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut list) = self.active_streams.lock() {
            list.push((id, token.to_string(), cloned));
        }
        Some(id)
    }

    fn unregister_stream(&self, id: u64) {
        if let Ok(mut list) = self.active_streams.lock() {
            list.retain(|(cid, _, _)| *cid != id);
        }
    }

    fn active_stream_count_for_token(&self, token: &str) -> usize {
        self.active_streams
            .lock()
            .map(|list| list.iter().filter(|(_, tok, _)| tok == token).count())
            .unwrap_or(0)
    }

    fn register_cache(&self, cache: Arc<ByteRamCache>, tracker: Arc<BufferTracker>) -> u64 {
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut list) = self.active_caches.lock() {
            list.push(ActiveCacheEntry { id, cache, tracker });
        }
        id
    }

    fn unregister_cache(&self, id: u64) {
        if let Ok(mut list) = self.active_caches.lock() {
            list.retain(|entry| entry.id != id);
        }
    }

    /// Immediately aborts all active streaming connections, wakes/frees RAM read-ahead buffers,
    /// and reaps any FFmpeg child processes so Stop/Cast/Exit never stall waiting on socket timeouts.
    fn abort_active_streams(&self) -> usize {
        // Kill FFmpeg first so GPU NVENC slots and upstream WAN connections are freed immediately
        // and Windows ffmpeg.exe does not emit false pipe-broken muxer errors during teardown.
        let killed = self.kill_all_ffmpeg();
        if let Ok(mut caches) = self.active_caches.lock() {
            for entry in caches.drain(..) {
                entry.cache.close_and_drain(&entry.tracker);
            }
        }
        if let Ok(mut streams) = self.active_streams.lock() {
            for (_, _, sock) in streams.drain(..) {
                // Send clean TCP FIN (Shutdown::Write) instead of Shutdown::Both to avoid
                // triggering Winsock TCP RST packets if the TV is still draining its socket.
                let _ = sock.shutdown(Shutdown::Write);
            }
        }
        self.clear_active_buffer();
        killed
    }

    fn is_session_active(&self, token: &str) -> bool {
        if !self.running.load(Ordering::Relaxed) {
            return false;
        }
        self.session
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.token == token))
            .unwrap_or(false)
    }

    fn is_stream_current(&self, token: &str, expected_epoch: Option<u64>) -> bool {
        if !self.is_session_active(token) {
            return false;
        }
        if let Some(ep) = expected_epoch
            && self.stream_epoch.load(Ordering::Acquire) != ep
        {
            return false;
        }
        true
    }

    fn clear_active_buffer(&self) {
        if let Ok(mut g) = self.active_buffer.write()
            && let Some(bt) = g.take()
        {
            bt.filled.store(0, Ordering::Relaxed);
        }
    }

    fn subtitle_url(&self, lan_ip: &str) -> Option<String> {
        let guard = self.session.read().ok()?;
        let sess = guard.as_ref()?;
        if !sess.send_external_subtitles() {
            return None;
        }
        Some(format!("http://{lan_ip}:{}/subtitles/{}.srt", self.port, sess.token))
    }
}

/// RAII guard ensuring spawned FFmpeg processes are always reaped even on panic or early return.
struct ProcGuard {
    state: Arc<ServerState>,
    pid: u32,
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        self.state.terminate_proc(self.pid);
    }
}

/// RAII guard ensuring active client socket clones are unregistered when the connection ends.
struct StreamGuard {
    state: Arc<ServerState>,
    id: Option<u64>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.state.unregister_stream(id);
        }
    }
}

pub struct DLNAHTTPServer {
    state: Arc<ServerState>,
}

impl DLNAHTTPServer {
    pub fn start(preferred_port: u16, log_cb: Arc<dyn Fn(String) + Send + Sync>) -> Result<Self, String> {
        let listener = TcpListener::bind(("0.0.0.0", preferred_port))
            .or_else(|_| TcpListener::bind(("0.0.0.0", 0)))
            .map_err(|e| format!("Failed to bind local HTTP server: {e}"))?;

        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to read HTTP server port: {e}"))?
            .port();
        let _ = listener.set_nonblocking(true);

        let state = Arc::new(ServerState {
            session: RwLock::new(None),
            active_procs: Mutex::new(Vec::new()),
            active_streams: Mutex::new(Vec::new()),
            active_caches: Mutex::new(Vec::new()),
            next_conn_id: AtomicU64::new(1),
            stream_epoch: AtomicU64::new(0),
            active_buffer: RwLock::new(None),
            running: AtomicBool::new(true),
            bytes_sent_media: AtomicU64::new(0),
            bytes_sent_sub: AtomicU64::new(0),
            sub_served: AtomicBool::new(false),
            port,
            log_cb,
            bridge: RwLock::new(None),
        });

        let accept_state = Arc::clone(&state);
        thread::Builder::new()
            .name("dlna-http-accept".to_string())
            .spawn(move || {
                while accept_state.running.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let _ = stream.set_nonblocking(false);
                            let st = Arc::clone(&accept_state);
                            thread::spawn(move || handle_connection(stream, st));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Failed to start HTTP accept thread: {e}"))?;

        Ok(Self { state })
    }

    pub fn port(&self) -> u16 {
        self.state.port
    }

    pub fn set_bridge_hooks(&self, hooks: BridgeHooks) {
        if let Ok(mut guard) = self.state.bridge.write() {
            *guard = Some(hooks);
        }
    }

    pub fn set_session(&self, session: StreamSession) {
        self.state.stream_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.state.session.write() {
            *guard = Some(session);
        }
        self.state.abort_active_streams();
        self.state.bytes_sent_media.store(0, Ordering::Relaxed);
        self.state.bytes_sent_sub.store(0, Ordering::Relaxed);
        self.state.sub_served.store(false, Ordering::Relaxed);
    }

    pub fn stats_snapshot(&self) -> StreamStats {
        let (buffer_bytes, buffer_cap_bytes) = self
            .state
            .active_buffer
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|b| (b.filled.load(Ordering::Relaxed), b.capacity.load(Ordering::Relaxed))))
            .unwrap_or((0, 0));
        StreamStats {
            media_bytes: self.state.bytes_sent_media.load(Ordering::Relaxed),
            sub_served: self.state.sub_served.load(Ordering::Relaxed),
            buffer_bytes,
            buffer_cap_bytes,
        }
    }

    pub fn current_session(&self) -> Option<StreamSession> {
        self.state.session.read().ok().and_then(|g| g.clone())
    }

    pub fn kill_all_ffmpeg(&self) {
        self.state.stream_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.state.session.write() {
            *guard = None;
        }
        let killed = self.state.abort_active_streams();
        if killed > 0 {
            (self.state.log_cb)(format!("Stopped {killed} active FFmpeg stream process(es)."));
        }
    }

    #[allow(dead_code)]
    pub fn active_ffmpeg_count(&self) -> usize {
        self.state
            .active_procs
            .lock()
            .map(|p| p.len())
            .unwrap_or(0)
    }

    pub fn active_stream_count(&self) -> usize {
        self.state
            .active_streams
            .lock()
            .map(|list| list.len())
            .unwrap_or(0)
    }

    /// Waits up to `max_wait` for the TV to close its active HTTP streaming socket(s) after
    /// receiving UPnP `Stop`, polling every 20 ms and exiting immediately if `is_cancelled()` fires.
    pub fn wait_for_streams_to_close(&self, max_wait: Duration, is_cancelled: impl Fn() -> bool) -> bool {
        let start = std::time::Instant::now();
        while self.active_stream_count() > 0 && start.elapsed() < max_wait {
            if is_cancelled() {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.active_stream_count() == 0
    }

    /// Computes a clean, query-string-free video URL for `session` without mutating server state,
    /// allowing `cast_to_tv` to keep the previous stream alive until the TV acknowledges UPnP `Stop`.
    pub fn video_url_for(&self, lan_ip: &str, session: &StreamSession) -> String {
        format!(
            "http://{lan_ip}:{}/video/{}{}",
            self.state.port,
            session.token,
            session.url_extension()
        )
    }

    pub fn subtitle_url_for(&self, lan_ip: &str, session: &StreamSession) -> Option<String> {
        if !session.send_external_subtitles() {
            return None;
        }
        Some(format!("http://{lan_ip}:{}/subtitles/{}.srt", self.state.port, session.token))
    }

    /// Returns a clean, query-string-free video URL ending in `.mkv`/`.ts`/`.mp4` so Smart TVs
    /// (TCL, Samsung, LG, Hisense) always detect the container cleanly even when seeking.
    #[allow(dead_code)]
    pub fn get_video_url(&self, lan_ip: &str) -> Option<String> {
        let guard = self.state.session.read().ok()?;
        let sess = guard.as_ref()?;
        Some(self.video_url_for(lan_ip, sess))
    }

    #[allow(dead_code)]
    pub fn get_subtitle_url(&self, lan_ip: &str) -> Option<String> {
        self.state.subtitle_url(lan_ip)
    }

    pub fn get_outro_image_url(&self, lan_ip: &str) -> String {
        format!("http://{lan_ip}:{}/outro/thankyou.jpg", self.state.port)
    }

    pub fn shutdown(&self) {
        self.state.running.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.state.session.write() {
            *guard = None;
        }
        self.state.abort_active_streams();
    }
}

impl Drop for DLNAHTTPServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn read_bounded_line(reader: &mut BufReader<TcpStream>, max_bytes: u64) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let n = reader.take(max_bytes).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    // NOTE: Do NOT set SO_SNDTIMEO (`set_write_timeout`) on Windows blocking TCP sockets!
    // Per Winsock2 docs, a send timeout leaves the TCP socket in an indeterminate state and
    // corrupts chunked HTTP framing after ~30-45s TV pauses. Instead, `write_all_cancellable`
    // switches the socket to non-blocking mode where `WouldBlock` is 100% atomic (0 bytes lost).
    let _ = stream.set_nodelay(true);
    let sock_ref = SockRef::from(&stream);
    let _ = sock_ref.set_send_buffer_size(2 * 1024 * 1024);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));
    let _ = sock_ref.set_tcp_keepalive(&keepalive);

    let lan_ip = stream
        .local_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let request_line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
        Ok(l) if !l.is_empty() => l,
        _ => return,
    };

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");

    let mut headers = HashMap::new();
    for _ in 0..MAX_HEADER_COUNT {
        let line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
            Ok(l) if !l.is_empty() => l,
            _ => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));

    // Localhost-only Bridge API for the TxCaster Companion Browser Extension (127.0.0.1 / ::1)
    if path.starts_with("/api/") {
        handle_bridge_api(&mut stream, &mut reader, method, path, &headers, &state);
        return;
    }

    let send_body = match method {
        "GET" => true,
        "HEAD" => false,
        _ => {
            let _ = write_simple_error(&mut stream, "405 Method Not Allowed", "Method Not Allowed");
            return;
        }
    };

    // Static Cinema Amber "Thank you for watching" outro card — always available even after movie ends
    if path == "/outro/thankyou.jpg" {
        serve_outro_image(&mut stream, send_body);
        return;
    }

    let session = match state.session.read().ok().and_then(|g| g.clone()) {
        Some(s) => s,
        None => {
            let _ = write_simple_error(&mut stream, "404 Not Found", "No active media session");
            return;
        }
    };

    if path == format!("/subtitles/{}.srt", session.token) {
        serve_subtitle(&mut stream, &state, &session, send_body);
        return;
    }

    if path == format!("/video/{}{}", session.token, session.url_extension()) {
        let mut start_sec = session.start_sec.max(0.0);
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "start"
            {
                start_sec = v.parse::<f64>().unwrap_or(start_sec).max(0.0);
            }
        }

        if session.use_ffmpeg() || start_sec > 0.5 {
            serve_ffmpeg_stream(
                &mut stream,
                &state,
                &session,
                &lan_ip,
                start_sec,
                headers.get("range"),
                send_body,
            );
        } else {
            serve_direct_file(&mut stream, &state, &session, &lan_ip, headers.get("range"), send_body);
        }
        return;
    }

    let _ = write_simple_error(&mut stream, "404 Not Found", "Resource not found");
}

fn write_simple_error(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn write_json_response(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type\r\n\
         Access-Control-Allow-Private-Network: true\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn handle_bridge_api(
    stream: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    state: &Arc<ServerState>,
) {
    let is_loopback = stream.peer_addr().is_ok_and(|a| a.ip().is_loopback());
    if !is_loopback {
        let _ = write_json_response(
            stream,
            "403 Forbidden",
            r#"{"ok":false,"error":"Bridge API is restricted to localhost"}"#,
        );
        return;
    }

    if method == "OPTIONS" {
        let resp = "HTTP/1.1 204 No Content\r\n\
                    Access-Control-Allow-Origin: *\r\n\
                    Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
                    Access-Control-Allow-Headers: Content-Type\r\n\
                    Access-Control-Allow-Private-Network: true\r\n\
                    Access-Control-Max-Age: 86400\r\n\
                    Content-Length: 0\r\n\
                    Connection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return;
    }

    match (method, path) {
        ("GET", "/api/status") => {
            let payload = state
                .bridge
                .read()
                .ok()
                .and_then(|g| g.as_ref().map(|b| (b.status)()))
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "app": "TxCaster",
                        "port": state.port,
                        "ok": true,
                    })
                });
            let body = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
            let _ = write_json_response(stream, "200 OK", &body);
        }
        ("POST", "/api/cast") => {
            let content_len = headers
                .get("content-length")
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if content_len == 0 || content_len > MAX_API_BODY_BYTES {
                let _ = write_json_response(
                    stream,
                    "400 Bad Request",
                    r#"{"ok":false,"error":"Invalid or oversized JSON body"}"#,
                );
                return;
            }
            let mut body_buf = vec![0u8; content_len];
            if reader.read_exact(&mut body_buf).is_err() {
                let _ = write_json_response(
                    stream,
                    "400 Bad Request",
                    r#"{"ok":false,"error":"Incomplete request body"}"#,
                );
                return;
            }
            let req = match serde_json::from_slice::<ExternalCastRequest>(&body_buf) {
                Ok(r) => r,
                Err(e) => {
                    let err_json = serde_json::json!({
                        "ok": false,
                        "error": format!("Invalid JSON: {e}"),
                    })
                    .to_string();
                    let _ = write_json_response(stream, "400 Bad Request", &err_json);
                    return;
                }
            };
            if !is_supported_stream_url(&req.url) {
                let _ = write_json_response(
                    stream,
                    "400 Bad Request",
                    r#"{"ok":false,"error":"Unsupported URL scheme"}"#,
                );
                return;
            }
            let handler = state
                .bridge
                .read()
                .ok()
                .and_then(|g| g.as_ref().map(|b| Arc::clone(&b.cast)));
            if let Some(cb) = handler {
                cb(req);
                let _ = write_json_response(stream, "200 OK", r#"{"ok":true}"#);
            } else {
                let _ = write_json_response(
                    stream,
                    "503 Service Unavailable",
                    r#"{"ok":false,"error":"Bridge not ready"}"#,
                );
            }
        }
        ("POST", "/api/stop") => {
            let handler = state
                .bridge
                .read()
                .ok()
                .and_then(|g| g.as_ref().map(|b| Arc::clone(&b.stop)));
            if let Some(cb) = handler {
                cb();
                let _ = write_json_response(stream, "200 OK", r#"{"ok":true}"#);
            } else {
                let _ = write_json_response(
                    stream,
                    "503 Service Unavailable",
                    r#"{"ok":false,"error":"Bridge not ready"}"#,
                );
            }
        }
        _ => {
            let _ = write_json_response(
                stream,
                "404 Not Found",
                r#"{"ok":false,"error":"Unknown API endpoint"}"#,
            );
        }
    }
}

fn serve_outro_image(stream: &mut TcpStream, send_body: bool) {
    let cf = "DLNA.ORG_PN=JPEG_LRG;DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=00D00000000000000000000000000000";
    let hdr = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: image/jpeg\r\n\
         Content-Length: {}\r\n\
         Accept-Ranges: bytes\r\n\
         transferMode.dlna.org: Interactive\r\n\
         contentFeatures.dlna.org: {cf}\r\n\
         Connection: close\r\n\r\n",
        OUTRO_CARD_JPG.len()
    );
    if stream.write_all(hdr.as_bytes()).is_err() {
        return;
    }
    if send_body {
        let _ = stream.write_all(OUTRO_CARD_JPG);
    }
    let _ = stream.flush();
}

fn dlna_video_headers(state: &ServerState, session: &StreamSession, lan_ip: &str) -> String {
    let cf = if session.use_ffmpeg() {
        "DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000"
    } else {
        "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000"
    };
    let mut out = format!("transferMode.dlna.org: Streaming\r\ncontentFeatures.dlna.org: {cf}\r\n");
    if let Some(sub_url) = state.subtitle_url(lan_ip) {
        out.push_str(&format!("CaptionInfo.sec: {sub_url}\r\n"));
    }
    out
}

fn serve_subtitle(stream: &mut TcpStream, state: &ServerState, session: &StreamSession, send_body: bool) {
    let Some(sub) = &session.subtitle else {
        let _ = write_simple_error(stream, "404 Not Found", "Subtitles not available");
        return;
    };
    let Ok(data) = std::fs::read(&sub.utf8_path) else {
        let _ = write_simple_error(stream, "404 Not Found", "Subtitles file missing");
        return;
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/srt; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        data.len()
    );
    if stream.write_all(header.as_bytes()).is_ok() && send_body
        && stream.write_all(&data).is_ok()
    {
        state
            .bytes_sent_sub
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        state.sub_served.store(true, Ordering::Relaxed);
    }
    let _ = stream.flush();
}

pub(crate) fn parse_byte_range(range_hdr: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = range_hdr.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s_str, e_str) = first.split_once('-')?;
    if s_str.is_empty() {
        let suffix = e_str.parse::<u64>().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start = s_str.parse::<u64>().ok()?;
    let end = if e_str.is_empty() {
        total - 1
    } else {
        e_str.parse::<u64>().ok()?.min(total - 1)
    };
    if start >= total || start > end {
        return None;
    }
    Some((start, end))
}

/// Returns `true` when an HTTP `Range` header asks for a non-zero byte offset (e.g. `bytes=1048576-`)
/// or a tail suffix range (`bytes=-65536`), which cannot be served by a live chunked FFmpeg pipe.
/// Normal `bytes=0-` or `bytes=0-65535` requests return `false`.
pub(crate) fn is_nonzero_byte_range(range_hdr: &str) -> bool {
    let Some(spec) = range_hdr.trim().strip_prefix("bytes=") else {
        return false;
    };
    let Some(first) = spec.split(',').next().map(str::trim) else {
        return false;
    };
    let Some((s_str, e_str)) = first.split_once('-') else {
        return false;
    };
    if s_str.is_empty() {
        // Suffix range (bytes=-N) always targets EOF, never byte 0
        return e_str.parse::<u64>().is_ok_and(|n| n > 0);
    }
    s_str.parse::<u64>().is_ok_and(|start| start > 0)
}

/// Writes an entire buffer to a non-blocking TCP socket without ever using `SO_SNDTIMEO`:
/// `WouldBlock` is 100% atomic on Windows/Linux/macOS (zero bytes lost, zero chunk framing
/// corruption across 45s–2h TV remote pauses), while Stop/Seek/Shutdown cancels within 25 ms.
fn write_all_cancellable(
    stream: &mut TcpStream,
    data: &[u8],
    state: &Arc<ServerState>,
    session_token: &str,
    expected_epoch: Option<u64>,
    count_media: bool,
) -> Result<usize, String> {
    write_all_cancellable_with_stall_limit(
        stream,
        data,
        state,
        session_token,
        expected_epoch,
        count_media,
        None,
    )
}

fn write_all_cancellable_with_stall_limit(
    stream: &mut TcpStream,
    data: &[u8],
    state: &Arc<ServerState>,
    session_token: &str,
    expected_epoch: Option<u64>,
    count_media: bool,
    max_stall: Option<Duration>,
) -> Result<usize, String> {
    let mut offset = 0usize;
    let mut stall_since: Option<Instant> = None;
    while offset < data.len() {
        match stream.write(&data[offset..]) {
            Ok(0) => return Err("peer closed connection (0 bytes written)".to_string()),
            Ok(n) => {
                offset += n;
                stall_since = None;
                if count_media {
                    state.bytes_sent_media.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if !state.is_stream_current(session_token, expected_epoch) {
                    return Err("session cancelled".to_string());
                }
                if let Some(limit) = max_stall {
                    let started = *stall_since.get_or_insert_with(Instant::now);
                    if started.elapsed() >= limit {
                        return Err(format!(
                            "TV stopped reading live stream for {}s — closing relay",
                            limit.as_secs()
                        ));
                    }
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("{e}")),
        }
    }
    Ok(offset)
}

/// Gracefully finishes the write half of a TCP stream with FIN instead of RST so Smart TVs
/// (especially Samsung Tizen) recognize clean End-of-Stream rather than reporting a network error.
fn graceful_tcp_eof(stream: &mut TcpStream) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let mut drain = [0u8; 256];
    let _ = stream.read(&mut drain);
}

struct ByteCacheState {
    chunks: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    eof: bool,
    closed: bool,
}

/// Exact byte-budgeted RAM read-ahead queue (`16–256 MB`).
/// Unlike slot-bounded channels (which stall at ~20% on 4–64 KB Windows pipes), this fills to
/// 100% of the configured byte budget and holds it topped off while waiting for any network/disk glitch.
struct ByteRamCache {
    cap_bytes: usize,
    inner: Mutex<ByteCacheState>,
    not_empty: Condvar,
    not_full: Condvar,
}

impl ByteRamCache {
    fn new(cap_bytes: usize) -> Self {
        Self {
            cap_bytes: cap_bytes.max(CACHE_READ_BYTES),
            inner: Mutex::new(ByteCacheState {
                chunks: VecDeque::new(),
                queued_bytes: 0,
                eof: false,
                closed: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
        }
    }

    fn push(&self, chunk: Vec<u8>, tracker: &BufferTracker) -> bool {
        let len = chunk.len();
        let Ok(mut st) = self.inner.lock() else {
            return false;
        };
        while !st.closed && st.queued_bytes >= self.cap_bytes {
            st = match self.not_full.wait(st) {
                Ok(g) => g,
                Err(_) => return false,
            };
        }
        if st.closed {
            return false;
        }
        st.chunks.push_back(chunk);
        st.queued_bytes += len;
        tracker.filled.store(st.queued_bytes as u64, Ordering::Relaxed);
        self.not_empty.notify_one();
        true
    }

    fn mark_eof(&self) {
        if let Ok(mut st) = self.inner.lock() {
            st.eof = true;
            self.not_empty.notify_one();
        }
    }

    fn pop(&self, tracker: &BufferTracker) -> Option<Vec<u8>> {
        let Ok(mut st) = self.inner.lock() else {
            return None;
        };
        while st.chunks.is_empty() && !st.eof && !st.closed {
            st = match self.not_empty.wait(st) {
                Ok(g) => g,
                Err(_) => return None,
            };
        }
        let chunk = st.chunks.pop_front()?;
        st.queued_bytes = st.queued_bytes.saturating_sub(chunk.len());
        tracker.filled.store(st.queued_bytes as u64, Ordering::Relaxed);
        if st.queued_bytes < self.cap_bytes {
            self.not_full.notify_one();
        }
        Some(chunk)
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().map(|st| st.closed).unwrap_or(true)
    }

    fn close_and_drain(&self, tracker: &BufferTracker) {
        if let Ok(mut st) = self.inner.lock() {
            st.closed = true;
            st.chunks.clear();
            st.queued_bytes = 0;
            tracker.filled.store(0, Ordering::Relaxed);
            self.not_full.notify_all();
            self.not_empty.notify_all();
        }
    }
}

/// Decoupled read-ahead RAM buffer (16–256 MB) budgeted by exact bytes.
/// Producers fill RAM up to 100% of the configured limit at full disk/GPU speed while the socket
/// drains at TV playback speed, absorbing Wi-Fi dips and HDD spikes with zero added startup latency.
#[allow(clippy::too_many_arguments)]
fn stream_through_ram_cache<R: Read + Send + 'static>(
    mut reader: R,
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session_token: &str,
    expected_epoch: Option<u64>,
    cache_mb: u32,
    max_bytes: Option<u64>,
    kill_pid_on_finish: Option<(u32, Arc<AtomicBool>)>,
    chunked: bool,
    mut deferred_header: Option<String>,
) {
    let clamped_mb = cache_mb.clamp(16, 256) as u64;
    let cap_bytes = (clamped_mb * 1024 * 1024) as usize;

    let tracker = Arc::new(BufferTracker::new(cap_bytes as u64));
    if let Ok(mut g) = state.active_buffer.write() {
        *g = Some(Arc::clone(&tracker));
    }

    let _stream_guard = StreamGuard {
        state: Arc::clone(state),
        id: state.register_stream(stream, session_token),
    };
    let cache = Arc::new(ByteRamCache::new(cap_bytes));
    let cache_id = state.register_cache(Arc::clone(&cache), Arc::clone(&tracker));
    let prod_cache = Arc::clone(&cache);
    let prod_tracker = Arc::clone(&tracker);

    let producer = thread::spawn(move || {
        let mut remaining = max_bytes.unwrap_or(u64::MAX);
        while remaining > 0 {
            let want = (remaining as usize).min(CACHE_READ_BYTES);
            let mut chunk = vec![0u8; want];
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    chunk.truncate(n);
                    if !prod_cache.push(chunk, &prod_tracker) {
                        break;
                    }
                    if max_bytes.is_some() {
                        remaining -= n as u64;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        prod_cache.mark_eof();
    });

    // Switch to non-blocking mode for the entire streaming transfer so TV pauses never trigger
    // Winsock SO_SNDTIMEO socket corruption.
    let _ = stream.set_nonblocking(true);

    let mut write_err: Option<String> = None;
    let mut bytes_written_conn: u64 = 0;
    let mut headers_sent = deferred_header.is_none();
    while let Some(chunk) = cache.pop(&tracker) {
        if chunk.is_empty() {
            continue;
        }
        if let Some(hdr) = deferred_header.take() {
            if !state.is_stream_current(session_token, expected_epoch) {
                write_err = Some("session cancelled".to_string());
                break;
            }
            if let Err(e) = write_all_cancellable(stream, hdr.as_bytes(), state, session_token, expected_epoch, false) {
                write_err = Some(e);
                break;
            }
            headers_sent = true;
        }
        let res = if chunked {
            let hdr = format!("{:x}\r\n", chunk.len());
            write_all_cancellable(stream, hdr.as_bytes(), state, session_token, expected_epoch, false)
                .and_then(|_| write_all_cancellable(stream, &chunk, state, session_token, expected_epoch, true))
                .and_then(|n| {
                    bytes_written_conn += n as u64;
                    write_all_cancellable(stream, b"\r\n", state, session_token, expected_epoch, false)
                })
        } else {
            write_all_cancellable(stream, &chunk, state, session_token, expected_epoch, true)
                .inspect(|&n| {
                    bytes_written_conn += n as u64;
                })
        };
        if let Err(e) = res {
            write_err = Some(e);
            break;
        }
    }

    // Terminate FFmpeg BEFORE closing its stdout pipe so Windows ffmpeg.exe does not emit
    // false "Error submitting a packet to the muxer: Invalid argument" lines on normal disconnect.
    if let Some((pid, intentional_stop)) = kill_pid_on_finish {
        intentional_stop.store(true, Ordering::Relaxed);
        state.terminate_proc(pid);
    }
    state.unregister_cache(cache_id);
    cache.close_and_drain(&tracker);
    let _ = producer.join();

    if let Some(err) = write_err {
        // Only log genuine mid-stream disconnects (skip 0-byte TV probe sockets & superseded connections)
        if state.is_stream_current(session_token, expected_epoch) && bytes_written_conn > 0 {
            let mb = bytes_written_conn as f64 / 1_048_576.0;
            (state.log_cb)(format!("HTTP stream closed by TV ({err}) after {mb:.1} MB"));
        }
        let _ = stream.flush();
    } else if state.is_stream_current(session_token, expected_epoch) {
        if !headers_sent {
            // FFmpeg exited before producing any media bytes (e.g. seek past EOF or startup error):
            // return a clean HTTP 503 instead of an empty broken 200 OK chunked body.
            let _ = stream.set_nonblocking(false);
            let _ = write_simple_error(stream, "503 Service Unavailable", "Stream produced no data");
            return;
        }
        // On clean End-of-Stream, write HTTP/1.1 chunked terminator (0\r\n\r\n) and clean TCP FIN
        // so Samsung Tizen & other Smart TVs end playback gracefully without a false network error.
        if chunked {
            let _ = write_all_cancellable(stream, b"0\r\n\r\n", state, session_token, expected_epoch, false);
        }
        graceful_tcp_eof(stream);
    }
}

fn serve_direct_file(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session: &StreamSession,
    lan_ip: &str,
    range_header: Option<&String>,
    send_body: bool,
) {
    let Ok(mut file) = File::open(&session.media.path) else {
        let _ = write_simple_error(stream, "404 Not Found", "Video file not found");
        return;
    };
    let total_size = file.metadata().map(|m| m.len()).unwrap_or(0);
    if total_size == 0 {
        let _ = write_simple_error(stream, "404 Not Found", "Empty file");
        return;
    }

    let (status_line, start, end) = if let Some(rh) = range_header {
        match parse_byte_range(rh, total_size) {
            Some((s, e)) => ("206 Partial Content", s, e),
            None => {
                let resp = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total_size}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                return;
            }
        }
    } else {
        ("200 OK", 0, total_size - 1)
    };

    let content_len = end - start + 1;
    let dlna_hdrs = dlna_video_headers(state, session, lan_ip);
    let range_line = if status_line.starts_with("206") {
        format!("Content-Range: bytes {start}-{end}/{total_size}\r\n")
    } else {
        String::new()
    };

    let header = format!(
        "HTTP/1.1 {status_line}\r\n\
         Content-Type: {}\r\n\
         Accept-Ranges: bytes\r\n\
         Content-Length: {content_len}\r\n\
         {range_line}\
         {dlna_hdrs}\
         Connection: close\r\n\r\n",
        session.mime_type()
    );

    if stream.write_all(header.as_bytes()).is_err() || !send_body {
        let _ = stream.flush();
        return;
    }

    if file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }

    // Small Range probes (e.g. TV reading 64 KB header/tail) bypass the producer thread
    if content_len <= 1_048_576 {
        let _ = stream.set_nonblocking(true);
        let mut remaining = content_len;
        let mut buf = vec![0u8; 131_072];
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            match file.read(&mut buf[..to_read]) {
                Ok(0) => break,
                Ok(n) => {
                    if write_all_cancellable(stream, &buf[..n], state, &session.token, None, true).is_err() {
                        break;
                    }
                    remaining -= n as u64;
                }
                Err(_) => break,
            }
        }
        graceful_tcp_eof(stream);
        return;
    }

    stream_through_ram_cache(
        file,
        stream,
        state,
        &session.token,
        None,
        session.stream_cache_mb,
        Some(content_len),
        None,
        false,
        None,
    );
}

fn serve_ffmpeg_stream(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session: &StreamSession,
    lan_ip: &str,
    start_sec: f64,
    range_header: Option<&String>,
    send_body: bool,
) {
    let dlna_hdrs = dlna_video_headers(state, session, lan_ip);
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {}\r\n\
         Accept-Ranges: none\r\n\
         Transfer-Encoding: chunked\r\n\
         {dlna_hdrs}\
         Connection: close\r\n\r\n",
        session.mime_type()
    );
    if !send_body {
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.flush();
        return;
    }

    // Protect an active live playback stream from secondary non-zero byte Range probes (e.g. a
    // TV demuxer attempting to inspect MKV tail Cues while playback is already streaming).
    if let Some(rh) = range_header
        && is_nonzero_byte_range(rh)
        && state.active_stream_count_for_token(&session.token) > 0
    {
        let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return;
    }

    let Some(ff_bin) = &session.ffmpeg_bin else {
        (state.log_cb)("FFmpeg error: binary not available.".to_string());
        let _ = write_simple_error(stream, "503 Service Unavailable", "FFmpeg not available");
        return;
    };

    // Ensure at most ONE FFmpeg transcode runs at a time: Smart TVs (TCL/Samsung/Android TV)
    // frequently open a quick probe GET and then immediately open a second playback GET for the
    // same session token. Reaping the stale probe FFmpeg first prevents GPU NVENC session exhaustion.
    let my_epoch = state.stream_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    state.abort_active_streams();

    #[cfg(windows)]
    if session.use_hw_vsr_pipeline()
        && try_serve_hw_vsr_stream(stream, state, session, ff_bin, start_sec, my_epoch, &header)
    {
        return;
    }

    // Live web streams (HLS/DASH/RTMP) use the resilient single-variant auto-reconnect supervisor
    // so CDN keep-alive drops, transient 503s, or session rotations seamlessly recover on the SAME
    // open HTTP chunked connection to the Smart TV without interrupting playback.
    if session.media.is_live_stream() {
        serve_live_network_stream(stream, state, session, ff_bin, my_epoch, header);
        return;
    }

    // For VOD HLS master playlists, also resolve directly to the single highest-quality variant
    let single_variant = session
        .media
        .network
        .as_ref()
        .and_then(resolve_hls_single_variant)
        .map(|s| s.variant_url);
    let args = session.build_ffmpeg_args_with_input(start_sec, single_variant.as_deref(), 0.0);
    (state.log_cb)(format!(
        "FFmpeg stream (start={}): {} {}",
        format_hms(start_sec),
        ff_bin.display(),
        args.join(" ")
    ));

    let mut cmd = Command::new(ff_bin);
    cmd.args(&args)
        .current_dir(&session.temp_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_no_window(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            (state.log_cb)(format!("Failed to launch FFmpeg: {e}"));
            let _ = write_simple_error(stream, "503 Service Unavailable", "Failed to launch FFmpeg");
            return;
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = write_simple_error(stream, "503 Service Unavailable", "FFmpeg stdout unavailable");
        return;
    };

    let intentional_stop = Arc::new(AtomicBool::new(false));
    // Forward genuine FFmpeg stderr lines into Event Log (suppressing expected pipe-close noise on disconnect)
    if let Some(stderr) = child.stderr.take() {
        let log_cb = Arc::clone(&state.log_cb);
        let stop_flag = Arc::clone(&intentional_stop);
        let st_err = Arc::clone(state);
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok).take(20) {
                if stop_flag.load(Ordering::Relaxed)
                    || st_err.stream_epoch.load(Ordering::Acquire) != my_epoch
                {
                    break;
                }
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    log_cb(format!("FFmpeg: {trimmed}"));
                }
            }
        });
    }

    let Some(pid) = state.register_proc_for_epoch(child, my_epoch) else {
        return;
    };
    let _guard = ProcGuard {
        state: Arc::clone(state),
        pid,
    };

    // Defer sending HTTP 200 OK until FFmpeg emits its first media bytes so seeking into the middle
    // of large 4K movies never triggers a post-200-OK body-read stall or 0-byte broken response.
    stream_through_ram_cache(
        stdout,
        stream,
        state,
        &session.token,
        Some(my_epoch),
        session.stream_cache_mb,
        None,
        Some((pid, intentional_stop)),
        true,
        Some(header),
    );
}

/// Resilient Live Web Stream Relay Supervisor:
/// 1) Resolves HLS master playlists (`#EXT-X-STREAM-INF`) directly to the single highest-quality
///    variant right before spawning FFmpeg (avoiding 4-variant parallel download storms and
///    acquiring a fresh CDN session hash on every connect/reconnect).
/// 2) If FFmpeg ever exits mid-match (upstream CDN reset, brief ISP blip, or anti-sharing kick),
///    seamlessly respawns FFmpeg with monotonic `-output_ts_offset` and keeps pumping MPEG-TS
///    into the SAME open HTTP chunked connection to the Smart TV.
fn serve_live_network_stream(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session: &StreamSession,
    ff_bin: &std::path::Path,
    my_epoch: u64,
    header: String,
) {
    // Keep live relay RAM cache tight (4 MB ≈ 6s @ 5 Mb/s) so a live/DVR HLS stream can NEVER
    // burst-download 64–256 MB at full WAN line rate if the TV probes or disconnects.
    let cap_bytes = LIVE_STREAM_CACHE_BYTES;

    let tracker = Arc::new(BufferTracker::new(cap_bytes as u64));
    if let Ok(mut g) = state.active_buffer.write() {
        *g = Some(Arc::clone(&tracker));
    }

    let _stream_guard = StreamGuard {
        state: Arc::clone(state),
        id: state.register_stream(stream, &session.token),
    };
    let cache = Arc::new(ByteRamCache::new(cap_bytes));
    let cache_id = state.register_cache(Arc::clone(&cache), Arc::clone(&tracker));

    let intentional_stop = Arc::new(AtomicBool::new(false));
    let active_pid = Arc::new(AtomicU32::new(0));

    let prod_state = Arc::clone(state);
    let prod_session = session.clone();
    let prod_ff = ff_bin.to_path_buf();
    let prod_cache = Arc::clone(&cache);
    let prod_tracker = Arc::clone(&tracker);
    let prod_stop = Arc::clone(&intentional_stop);
    let prod_pid = Arc::clone(&active_pid);

    let producer = thread::spawn(move || {
        let stream_started = Instant::now();
        let mut total_bytes_produced: u64 = 0;
        let mut attempt: u32 = 0;
        let mut fast_failures: u32 = 0;

        while prod_state.is_stream_current(&prod_session.token, Some(my_epoch))
            && !prod_cache.is_closed()
            && !prod_stop.load(Ordering::Relaxed)
            && attempt <= 10
        {
            let ts_offset = if total_bytes_produced > 0 {
                stream_started.elapsed().as_secs_f64() + 1.5
            } else {
                0.0
            };

            if attempt > 0 {
                let delay_ms = if fast_failures >= 2 { 1500 } else { 500 };
                (prod_state.log_cb)(format!(
                    "Live relay interrupted — reconnecting seamlessly (#{attempt}, offset +{ts_offset:.1}s)..."
                ));
                thread::sleep(Duration::from_millis(delay_ms));
                if !prod_state.is_stream_current(&prod_session.token, Some(my_epoch))
                    || prod_cache.is_closed()
                    || prod_stop.load(Ordering::Relaxed)
                {
                    break;
                }
            }

            let single_variant = prod_session
                .media
                .network
                .as_ref()
                .and_then(resolve_hls_single_variant);

            // Re-check AFTER blocking HTTP playlist fetch so superseded TV probe GETs never spawn FFmpeg!
            if !prod_state.is_stream_current(&prod_session.token, Some(my_epoch))
                || prod_cache.is_closed()
                || prod_stop.load(Ordering::Relaxed)
            {
                break;
            }

            if let Some(sel) = &single_variant {
                if attempt == 0 {
                    (prod_state.log_cb)(format!(
                        "HLS single-variant lock: {}x{} ({:.1} Mb/s)",
                        sel.width,
                        sel.height,
                        sel.bandwidth as f64 / 1_000_000.0
                    ));
                }
            }
            let variant_url = single_variant.map(|s| s.variant_url);
            let args =
                prod_session.build_ffmpeg_args_with_input(0.0, variant_url.as_deref(), ts_offset);
            if attempt == 0 {
                (prod_state.log_cb)(format!(
                    "FFmpeg live stream: {} {}",
                    prod_ff.display(),
                    args.join(" ")
                ));
            }

            let mut cmd = Command::new(&prod_ff);
            cmd.args(&args)
                .current_dir(&prod_session.temp_dir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            apply_no_window(&mut cmd);

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    (prod_state.log_cb)(format!("Failed to launch FFmpeg: {e}"));
                    break;
                }
            };

            let Some(mut stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                break;
            };

            if let Some(stderr) = child.stderr.take() {
                let log_cb = Arc::clone(&prod_state.log_cb);
                let stop_flag = Arc::clone(&prod_stop);
                let st_err = Arc::clone(&prod_state);
                thread::spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok).take(20) {
                        if stop_flag.load(Ordering::Relaxed)
                            || st_err.stream_epoch.load(Ordering::Acquire) != my_epoch
                        {
                            break;
                        }
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            log_cb(format!("FFmpeg: {trimmed}"));
                        }
                    }
                });
            }

            // Atomically register under active_procs mutex — if superseded, kills child immediately!
            let Some(pid) = prod_state.register_proc_for_epoch(child, my_epoch) else {
                break;
            };
            prod_pid.store(pid, Ordering::Release);

            let attempt_started = Instant::now();
            let mut attempt_bytes: u64 = 0;
            let mut tv_closed = false;

            loop {
                let mut chunk = vec![0u8; CACHE_READ_BYTES];
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        chunk.truncate(n);
                        attempt_bytes += n as u64;
                        total_bytes_produced += n as u64;
                        if !prod_cache.push(chunk, &prod_tracker) {
                            tv_closed = true;
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }

            prod_pid.store(0, Ordering::Release);
            prod_state.terminate_proc(pid);

            if tv_closed
                || !prod_state.is_stream_current(&prod_session.token, Some(my_epoch))
                || prod_cache.is_closed()
                || prod_stop.load(Ordering::Relaxed)
            {
                break;
            }

            // Never spin-retry if FFmpeg failed on startup without producing any media bytes!
            if total_bytes_produced == 0 {
                break;
            }
            if attempt_started.elapsed() >= Duration::from_secs(15)
                || attempt_bytes >= 2 * 1024 * 1024
            {
                fast_failures = 0;
            } else {
                fast_failures += 1;
                if fast_failures >= 3 {
                    (prod_state.log_cb)(
                        "Live relay ended after 3 consecutive upstream failures (broadcast ended or token expired)."
                            .to_string(),
                    );
                    break;
                }
            }
            attempt += 1;
        }

        prod_cache.mark_eof();
    });

    let _ = stream.set_nonblocking(true);
    let mut write_err: Option<String> = None;
    let mut bytes_written_conn: u64 = 0;
    let mut deferred_header = Some(header);
    let mut headers_sent = false;

    while let Some(chunk) = cache.pop(&tracker) {
        if chunk.is_empty() {
            continue;
        }
        if let Some(hdr) = deferred_header.take() {
            if !state.is_stream_current(&session.token, Some(my_epoch)) {
                write_err = Some("session cancelled".to_string());
                break;
            }
            if let Err(e) = write_all_cancellable_with_stall_limit(
                stream,
                hdr.as_bytes(),
                state,
                &session.token,
                Some(my_epoch),
                false,
                Some(LIVE_TV_STALL_TIMEOUT),
            ) {
                write_err = Some(e);
                break;
            }
            headers_sent = true;
        }
        let hdr = format!("{:x}\r\n", chunk.len());
        let res = write_all_cancellable_with_stall_limit(
            stream,
            hdr.as_bytes(),
            state,
            &session.token,
            Some(my_epoch),
            false,
            Some(LIVE_TV_STALL_TIMEOUT),
        )
        .and_then(|_| {
            write_all_cancellable_with_stall_limit(
                stream,
                &chunk,
                state,
                &session.token,
                Some(my_epoch),
                true,
                Some(LIVE_TV_STALL_TIMEOUT),
            )
        })
        .and_then(|n| {
            bytes_written_conn += n as u64;
            write_all_cancellable_with_stall_limit(
                stream,
                b"\r\n",
                state,
                &session.token,
                Some(my_epoch),
                false,
                Some(LIVE_TV_STALL_TIMEOUT),
            )
        });
        if let Err(e) = res {
            write_err = Some(e);
            break;
        }
    }

    intentional_stop.store(true, Ordering::Relaxed);
    let pid = active_pid.swap(0, Ordering::AcqRel);
    if pid != 0 {
        state.terminate_proc(pid);
    }
    state.unregister_cache(cache_id);
    cache.close_and_drain(&tracker);
    let _ = producer.join();

    if let Some(err) = write_err {
        if state.is_stream_current(&session.token, Some(my_epoch)) && bytes_written_conn > 0 {
            let mb = bytes_written_conn as f64 / 1_048_576.0;
            (state.log_cb)(format!("HTTP stream closed by TV ({err}) after {mb:.1} MB"));
        }
        let _ = stream.flush();
    } else if state.is_stream_current(&session.token, Some(my_epoch)) {
        if !headers_sent {
            let _ = stream.set_nonblocking(false);
            let _ = write_simple_error(stream, "503 Service Unavailable", "Stream produced no data");
            return;
        }
        let _ = write_all_cancellable(
            stream,
            b"0\r\n\r\n",
            state,
            &session.token,
            Some(my_epoch),
            false,
        );
        graceful_tcp_eof(stream);
    }
}

/// 3-stage Native Windows Direct3D 11 Hardware VSR (NVIDIA RTX VSR / Intel VSR) live pipeline:
///   Stage 1: Decoder FFmpeg -> packed NV12 frames
///   Stage 2: Native Rust `D3D11VsrProcessor` (`VideoProcessorBlt` on RTX Tensor Cores)
///   Stage 3: Encoder FFmpeg (`hevc_nvenc` / `h264_nvenc` + optional 4K subtitles + original audio)
/// Returns `true` if handled, or `false` to fall back seamlessly to single-process FFmpeg.
#[cfg(windows)]
fn try_serve_hw_vsr_stream(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session: &StreamSession,
    ff_bin: &std::path::Path,
    start_sec: f64,
    my_epoch: u64,
    http_header: &str,
) -> bool {
    let Some((dst_w, dst_h)) = session.active_tv_upscale_dims() else {
        return false;
    };
    let src_w = (session.media.width & !1).max(320);
    let src_h = (session.media.height & !1).max(240);
    let fps = session.effective_fps();

    // Construct D3D11VsrProcessor strictly inside its dedicated worker thread (thread-confined COM)
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<
        Result<(crate::rtx_vsr::HardwareVsrMode, crate::rtx_vsr::VsrOutputFormat), String>,
    >(1);
    let (io_tx, io_rx) = std::sync::mpsc::sync_channel::<
        Option<(std::process::ChildStdout, std::process::ChildStdin)>,
    >(1);

    let in_frame_bytes = (src_w as usize) * (src_h as usize) * 3 / 2;
    let intentional_stop = Arc::new(AtomicBool::new(false));
    let vsr_stop = Arc::clone(&intentional_stop);
    let vsr_state = Arc::clone(state);
    let vsr_log = Arc::clone(&state.log_cb);

    let vsr_thread = thread::spawn(move || {
        let mut vsr = match crate::rtx_vsr::D3D11VsrProcessor::new(src_w, src_h, dst_w, dst_h, fps) {
            Ok(p) => {
                let _ = init_tx.send(Ok((p.mode, p.out_fmt)));
                p
            }
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };

        let Ok(Some((mut dec_out, mut enc_in))) = io_rx.recv() else {
            return;
        };

        let out_frame_bytes = vsr.out_fmt.frame_bytes(dst_w, dst_h);
        let mut in_buf = vec![0u8; in_frame_bytes];
        let mut out_buf = vec![0u8; out_frame_bytes];
        let mut frames = 0u64;
        let t_start = std::time::Instant::now();
        let mut logged_speed = false;

        while !vsr_stop.load(Ordering::Relaxed)
            && vsr_state.stream_epoch.load(Ordering::Acquire) == my_epoch
        {
            if dec_out.read_exact(&mut in_buf).is_err() {
                break;
            }
            if let Err(e) = vsr.process_frame(&in_buf, &mut out_buf) {
                vsr_log(format!("Hardware VSR frame error: {e}"));
                break;
            }
            if enc_in.write_all(&out_buf).is_err() {
                break;
            }
            frames += 1;
            if !logged_speed && frames == 24 {
                logged_speed = true;
                let elapsed = t_start.elapsed().as_secs_f64().max(0.01);
                let live_fps = frames as f64 / elapsed;
                vsr_log(format!(
                    "{} active: {live_fps:.1} fps ({:.1}× real-time) · Tip: set Quality 4 in NVIDIA App for max crispness",
                    vsr.mode.label(),
                    live_fps / fps.max(1.0)
                ));
            }
        }
        drop(enc_in);
    });

    let (vsr_mode, out_fmt) = match init_rx.recv() {
        Ok(Ok(info)) => info,
        Ok(Err(e)) => {
            (state.log_cb)(format!(
                "Hardware VSR init unavailable ({e}), falling back to standard FFmpeg upscaler."
            ));
            let _ = vsr_thread.join();
            return false;
        }
        Err(_) => {
            let _ = vsr_thread.join();
            return false;
        }
    };

    let out_pix_fmt = out_fmt.ffmpeg_pix_fmt();
    let dec_args = session.build_vsr_decoder_args(start_sec, src_w, src_h, fps);
    let enc_args = session.build_vsr_encoder_args(start_sec, dst_w, dst_h, fps, out_pix_fmt);

    (state.log_cb)(format!(
        "{} live pipeline ({src_w}x{src_h} -> {dst_w}x{dst_h} @ {fps:.2} fps · {out_pix_fmt} -> {})",
        vsr_mode.label(),
        if session.use_hevc_for_upscale() { "HEVC" } else { "H.264" }
    ));

    let mut dec_cmd = Command::new(ff_bin);
    dec_cmd
        .args(&dec_args)
        .current_dir(&session.temp_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_no_window(&mut dec_cmd);
    let mut dec_child = match dec_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = io_tx.send(None);
            let _ = vsr_thread.join();
            (state.log_cb)(format!("Failed to launch VSR decoder FFmpeg: {e}"));
            return false;
        }
    };

    let mut enc_cmd = Command::new(ff_bin);
    enc_cmd
        .args(&enc_args)
        .current_dir(&session.temp_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_no_window(&mut enc_cmd);
    let mut enc_child = match enc_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = dec_child.kill();
            let _ = dec_child.wait();
            let _ = io_tx.send(None);
            let _ = vsr_thread.join();
            (state.log_cb)(format!("Failed to launch VSR encoder FFmpeg: {e}"));
            return false;
        }
    };

    let (Some(dec_out), Some(enc_in), Some(enc_out)) = (
        dec_child.stdout.take(),
        enc_child.stdin.take(),
        enc_child.stdout.take(),
    ) else {
        let _ = dec_child.kill();
        let _ = dec_child.wait();
        let _ = enc_child.kill();
        let _ = enc_child.wait();
        let _ = io_tx.send(None);
        let _ = vsr_thread.join();
        return false;
    };

    for (tag, err_opt) in [
        ("VSR-Dec", dec_child.stderr.take()),
        ("VSR-Enc", enc_child.stderr.take()),
    ] {
        if let Some(stderr) = err_opt {
            let log_cb = Arc::clone(&state.log_cb);
            let stop_flag = Arc::clone(&intentional_stop);
            let st_err = Arc::clone(state);
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok).take(20) {
                    if stop_flag.load(Ordering::Relaxed)
                        || st_err.stream_epoch.load(Ordering::Acquire) != my_epoch
                    {
                        break;
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        log_cb(format!("{tag}: {trimmed}"));
                    }
                }
            });
        }
    }

    let Some(dec_pid) = state.register_proc_for_epoch(dec_child, my_epoch) else {
        let _ = enc_child.kill();
        let _ = enc_child.wait();
        return true;
    };
    let Some(enc_pid) = state.register_proc_for_epoch(enc_child, my_epoch) else {
        state.terminate_proc(dec_pid);
        return true;
    };
    let _dec_guard = ProcGuard {
        state: Arc::clone(state),
        pid: dec_pid,
    };
    let _enc_guard = ProcGuard {
        state: Arc::clone(state),
        pid: enc_pid,
    };

    let _ = io_tx.send(Some((dec_out, enc_in)));

    stream_through_ram_cache(
        enc_out,
        stream,
        state,
        &session.token,
        Some(my_epoch),
        session.stream_cache_mb,
        None,
        Some((enc_pid, Arc::clone(&intentional_stop))),
        true,
        Some(http_header.to_string()),
    );

    intentional_stop.store(true, Ordering::Relaxed);
    state.terminate_proc(dec_pid);
    state.terminate_proc(enc_pid);
    let _ = vsr_thread.join();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_nonzero_byte_range() {
        assert!(!is_nonzero_byte_range("bytes=0-"));
        assert!(!is_nonzero_byte_range("bytes=0-65535"));
        assert!(is_nonzero_byte_range("bytes=1-"));
        assert!(is_nonzero_byte_range("bytes=1048576-2097151"));
        assert!(is_nonzero_byte_range("bytes=-65536"));
        assert!(!is_nonzero_byte_range("bytes=-0"));
        assert!(!is_nonzero_byte_range("invalid"));
    }

    #[test]
    fn test_parse_byte_range() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=0-5000", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=1000-1005", 1000), None);
        assert_eq!(parse_byte_range("bytes=500-400", 1000), None);
        assert_eq!(parse_byte_range("bytes=-0", 1000), None);
        assert_eq!(parse_byte_range("bytes=0-1", 0), None);
        assert_eq!(parse_byte_range("invalid", 1000), None);
    }

    #[test]
    fn test_byte_ram_cache_fills_to_full_byte_budget() {
        let cap = 256 * 1024; // 256 KB budget
        let cache = ByteRamCache::new(cap);
        let tracker = BufferTracker::new(cap as u64);

        // Push 16 KB chunks (simulating small Windows pipe reads): must reach 100% (256 KB), not 20%
        for _ in 0..16 {
            assert!(cache.push(vec![7u8; 16 * 1024], &tracker));
        }
        assert_eq!(tracker.filled.load(Ordering::Relaxed), cap as u64);

        let first = cache.pop(&tracker).unwrap();
        assert_eq!(first.len(), 16 * 1024);
        assert_eq!(tracker.filled.load(Ordering::Relaxed), (cap - 16 * 1024) as u64);

        cache.close_and_drain(&tracker);
        assert_eq!(tracker.filled.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_register_proc_for_epoch_immediately_kills_stale_epoch_child() {
        let state = ServerState {
            session: RwLock::new(None),
            active_procs: Mutex::new(Vec::new()),
            active_streams: Mutex::new(Vec::new()),
            active_caches: Mutex::new(Vec::new()),
            next_conn_id: AtomicU64::new(1),
            stream_epoch: AtomicU64::new(5),
            active_buffer: RwLock::new(None),
            running: AtomicBool::new(true),
            bytes_sent_media: AtomicU64::new(0),
            bytes_sent_sub: AtomicU64::new(0),
            sub_served: AtomicBool::new(false),
            port: 0,
            log_cb: Arc::new(|_| {}),
            bridge: RwLock::new(None),
        };

        // Spawn a harmless short-lived child and try registering it under a stale epoch (4 != 5)
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/c", "ping -n 5 127.0.0.1 >nul"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("5");
            c
        };
        apply_no_window(&mut cmd);
        let child = cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        assert_eq!(state.register_proc_for_epoch(child, 4), None);
        assert_eq!(state.active_procs.lock().unwrap().len(), 0);
    }

    #[test]
    fn test_nonblocking_write_all_cancellable_survives_pause_backpressure() {
        use std::path::PathBuf;
        use crate::ffmpeg::{AudioTarget, ContainerFormat, HwAccel, MediaInfo, SubtitleStyle};

        let server = DLNAHTTPServer::start(0, Arc::new(|_| {})).unwrap();
        let token = "pause-test-1".to_string();
        server.set_session(StreamSession {
            token: token.clone(),
            media: MediaInfo {
                path: PathBuf::from("test.mkv"),
                duration: 120.0,
                video_codec: "h264".to_string(),
                video_codec_tag: String::new(),
                mp4_moov_at_end: false,
                is_hdr: false,
                width: 1920,
                height: 1080,
                fps: 24.0,
                video_bitrate_bps: 8_000_000,
                audio_codec: "ac3".to_string(),
                audio_channels: 2,
                audio_bitrate_bps: 384_000,
                file_size: 1024,
                audio_tracks: Vec::new(),
                embedded_subtitles: Vec::new(),
                chapters: Vec::new(),
                network: None,
            },
            subtitle: None,
            embedded_bitmap_sub: None,
            burn_in: false,
            hdr_tonemap_burn_in: true,
            subtitle_style: SubtitleStyle::default(),
            hw_accel: HwAccel::Cpu,
            gpu_caps: crate::upscale::GpuCapabilities::default(),
            tv_upscale: crate::upscale::TvUpscaleSettings::default(),
            selected_audio_index: 0,
            force_ffmpeg: false,
            server_side_seek: false,
            start_sec: 125.0,
            audio_target: AudioTarget::Ac3,
            container_format: ContainerFormat::Matroska,
            stream_cache_mb: 16,
            ffmpeg_bin: None,
            temp_dir: PathBuf::from("."),
        });

        // Clean query-string-free video URL even when seeking (`start_sec > 0.5`)
        let url = server.get_video_url("192.168.0.10").unwrap();
        assert!(url.ends_with("/video/pause-test-1.mkv"), "unexpected url: {url}");
        assert!(!url.contains('?'), "DLNA URL must not contain query strings: {url}");

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();

        let payload: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| ((i * 31 + 17) & 0xFF) as u8).collect();
        let expected_len = payload.len();

        let reader_handle = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let _ = SockRef::from(&peer).set_recv_buffer_size(16 * 1024);
            // Simulate TV remote pause so sender fills TCP send window and hits WouldBlock
            thread::sleep(Duration::from_millis(160));
            let mut received = Vec::with_capacity(expected_len);
            peer.read_to_end(&mut received).unwrap();
            received
        });

        let mut writer = TcpStream::connect(addr).unwrap();
        let _ = SockRef::from(&writer).set_send_buffer_size(16 * 1024);
        writer.set_nonblocking(true).unwrap();

        let res = write_all_cancellable(&mut writer, &payload, &server.state, &token, None, true);
        assert!(res.is_ok(), "write_all_cancellable failed under pause backpressure: {res:?}");
        graceful_tcp_eof(&mut writer);

        let received = reader_handle.join().unwrap();
        assert_eq!(received.len(), payload.len());
        assert_eq!(received, payload);
        assert_eq!(server.state.bytes_sent_media.load(Ordering::Relaxed), payload.len() as u64);
    }
}
