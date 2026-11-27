use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};

use crate::ffmpeg::{StreamSession, apply_no_window};
use crate::net_utils::format_hms;

pub const DEFAULT_HTTP_PORT: u16 = 8200;
const MAX_HEADER_LINE_BYTES: u64 = 8_192;
const MAX_HEADER_COUNT: usize = 64;
const CACHE_READ_BYTES: usize = 65_536; // 64 KB reads match Windows pipe & TCP write granularity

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
    active_streams: Mutex<Vec<(u64, TcpStream)>>,
    active_caches: Mutex<Vec<ActiveCacheEntry>>,
    next_conn_id: AtomicU64,
    active_buffer: RwLock<Option<Arc<BufferTracker>>>,
    running: AtomicBool,
    bytes_sent_media: AtomicU64,
    bytes_sent_sub: AtomicU64,
    sub_served: AtomicBool,
    port: u16,
    log_cb: Arc<dyn Fn(String) + Send + Sync>,
}

impl ServerState {
    fn register_proc(&self, child: Child) -> u32 {
        let pid = child.id();
        if let Ok(mut procs) = self.active_procs.lock() {
            procs.push(child);
        }
        pid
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

    fn kill_all_ffmpeg(&self) {
        if let Ok(mut procs) = self.active_procs.lock() {
            for mut child in procs.drain(..) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn register_stream(&self, stream: &TcpStream) -> Option<u64> {
        let cloned = stream.try_clone().ok()?;
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut list) = self.active_streams.lock() {
            list.push((id, cloned));
        }
        Some(id)
    }

    fn unregister_stream(&self, id: u64) {
        if let Ok(mut list) = self.active_streams.lock() {
            list.retain(|(cid, _)| *cid != id);
        }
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
    fn abort_active_streams(&self) {
        if let Ok(mut caches) = self.active_caches.lock() {
            for entry in caches.drain(..) {
                entry.cache.close_and_drain(&entry.tracker);
            }
        }
        if let Ok(mut streams) = self.active_streams.lock() {
            for (_, sock) in streams.drain(..) {
                let _ = sock.shutdown(Shutdown::Both);
            }
        }
        self.kill_all_ffmpeg();
        self.clear_active_buffer();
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
            active_buffer: RwLock::new(None),
            running: AtomicBool::new(true),
            bytes_sent_media: AtomicU64::new(0),
            bytes_sent_sub: AtomicU64::new(0),
            sub_served: AtomicBool::new(false),
            port,
            log_cb,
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
                            thread::sleep(Duration::from_millis(30));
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

    pub fn set_session(&self, session: StreamSession) {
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
        if let Ok(mut guard) = self.state.session.write() {
            *guard = None;
        }
        self.state.abort_active_streams();
    }

    pub fn get_video_url(&self, lan_ip: &str, start_sec: f64) -> Option<String> {
        let guard = self.state.session.read().ok()?;
        let sess = guard.as_ref()?;
        let base = format!(
            "http://{lan_ip}:{}/video/{}{}",
            self.state.port,
            sess.token,
            sess.url_extension()
        );
        if start_sec > 0.5 {
            Some(format!("{base}?start={start_sec:.1}"))
        } else {
            Some(base)
        }
    }

    pub fn get_subtitle_url(&self, lan_ip: &str) -> Option<String> {
        self.state.subtitle_url(lan_ip)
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
    // Short write timeout paired with pause-safe cancellation check + TCP keepalive:
    // allows 30+ minute TV pauses without dropping the stream, while still releasing
    // old sessions within 2 seconds on Stop/Seek/Shutdown and detecting dead peers.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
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
    let send_body = match method {
        "GET" => true,
        "HEAD" => false,
        _ => {
            let _ = write_simple_error(&mut stream, "405 Method Not Allowed", "Method Not Allowed");
            return;
        }
    };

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

    let session = match state.session.read().ok().and_then(|g| g.clone()) {
        Some(s) => s,
        None => {
            let _ = write_simple_error(&mut stream, "404 Not Found", "No active media session");
            return;
        }
    };

    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));

    if path == format!("/subtitles/{}.srt", session.token) {
        serve_subtitle(&mut stream, &state, &session, send_body);
        return;
    }

    if path == format!("/video/{}{}", session.token, session.url_extension()) {
        let mut start_sec = 0.0f64;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "start"
            {
                start_sec = v.parse::<f64>().unwrap_or(0.0).max(0.0);
            }
        }

        if session.use_ffmpeg() || start_sec > 0.5 {
            serve_ffmpeg_stream(&mut stream, &state, &session, &lan_ip, start_sec, send_body);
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

/// Writes an entire buffer to the TV TCP socket while staying pause-safe:
/// transient `WouldBlock`/`TimedOut` waits cleanly as long as this session is still active,
/// while Stop/Seek/Shutdown or a real peer disconnect terminates immediately.
fn write_all_cancellable(
    stream: &mut TcpStream,
    data: &[u8],
    state: &ServerState,
    session_token: &str,
    count_media: bool,
) -> bool {
    let mut offset = 0usize;
    while offset < data.len() {
        match stream.write(&data[offset..]) {
            Ok(0) => return false,
            Ok(n) => {
                offset += n;
                if count_media {
                    state.bytes_sent_media.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                if !state.is_session_active(session_token) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Gracefully finishes the write half of a TCP stream with FIN instead of RST so Smart TVs
/// (especially Samsung Tizen) recognize clean End-of-Stream rather than reporting a network error.
fn graceful_tcp_eof(stream: &mut TcpStream) {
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
    cache_mb: u32,
    max_bytes: Option<u64>,
    kill_pid_on_finish: Option<u32>,
    chunked: bool,
) {
    let clamped_mb = cache_mb.clamp(16, 256) as u64;
    let cap_bytes = (clamped_mb * 1024 * 1024) as usize;

    let tracker = Arc::new(BufferTracker::new(cap_bytes as u64));
    if let Ok(mut g) = state.active_buffer.write() {
        *g = Some(Arc::clone(&tracker));
    }

    let _stream_guard = StreamGuard {
        state: Arc::clone(state),
        id: state.register_stream(stream),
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

    let mut write_failed = false;
    while let Some(chunk) = cache.pop(&tracker) {
        if chunk.is_empty() {
            continue;
        }
        let ok = if chunked {
            let hdr = format!("{:x}\r\n", chunk.len());
            write_all_cancellable(stream, hdr.as_bytes(), state, session_token, false)
                && write_all_cancellable(stream, &chunk, state, session_token, true)
                && write_all_cancellable(stream, b"\r\n", state, session_token, false)
        } else {
            write_all_cancellable(stream, &chunk, state, session_token, true)
        };
        if !ok {
            write_failed = true;
            break;
        }
    }

    // Close and free all queued RAM chunks immediately, then stop FFmpeg so producer joins cleanly
    state.unregister_cache(cache_id);
    cache.close_and_drain(&tracker);
    if let Some(pid) = kill_pid_on_finish {
        state.terminate_proc(pid);
    }
    let _ = producer.join();

    if !write_failed {
        // On clean End-of-Stream, write HTTP/1.1 chunked terminator (0\r\n\r\n) and clean TCP FIN
        // so Samsung Tizen & other Smart TVs end playback gracefully without a false network error.
        if chunked {
            let _ = write_all_cancellable(stream, b"0\r\n\r\n", state, session_token, false);
        }
        graceful_tcp_eof(stream);
    } else {
        let _ = stream.flush();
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
        let mut remaining = content_len;
        let mut buf = vec![0u8; 131_072];
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            match file.read(&mut buf[..to_read]) {
                Ok(0) => break,
                Ok(n) => {
                    if !write_all_cancellable(stream, &buf[..n], state, &session.token, true) {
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
        session.stream_cache_mb,
        Some(content_len),
        None,
        false,
    );
}

fn serve_ffmpeg_stream(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session: &StreamSession,
    lan_ip: &str,
    start_sec: f64,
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
    if stream.write_all(header.as_bytes()).is_err() || !send_body {
        let _ = stream.flush();
        return;
    }
    let _ = stream.flush();

    let Some(ff_bin) = &session.ffmpeg_bin else {
        (state.log_cb)("FFmpeg error: binary not available.".to_string());
        return;
    };

    let args = session.build_ffmpeg_args(start_sec);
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
            return;
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };

    // Forward FFmpeg stderr lines into Event Log so playback errors are never silent
    if let Some(stderr) = child.stderr.take() {
        let log_cb = Arc::clone(&state.log_cb);
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok).take(20) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    log_cb(format!("FFmpeg: {trimmed}"));
                }
            }
        });
    }

    let pid = state.register_proc(child);
    let _guard = ProcGuard {
        state: Arc::clone(state),
        pid,
    };

    stream_through_ram_cache(
        stdout,
        stream,
        state,
        &session.token,
        session.stream_cache_mb,
        None,
        Some(pid),
        true,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
