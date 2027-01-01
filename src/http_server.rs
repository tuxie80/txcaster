use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use socket2::{SockRef, TcpKeepalive};

use crate::OUTRO_CARD_JPG;
use crate::ffmpeg::{ContainerFormat, StreamSession, apply_no_window};
use crate::net_utils::format_hms;

pub const DEFAULT_HTTP_PORT: u16 = 8200;
const MAX_HEADER_LINE_BYTES: u64 = 8_192;
const MAX_HEADER_COUNT: usize = 64;
const MAX_CONCURRENT_CONNS: usize = 64;
const HEADER_READ_DEADLINE: Duration = Duration::from_secs(5);
const OUTRO_WRITE_DEADLINE: Duration = Duration::from_secs(10);
const MAX_SUBTITLE_BYTES: u64 = 16 * 1024 * 1024;
const CACHE_READ_BYTES: usize = 65_536; // 64 KB reads match Windows pipe & TCP write granularity
const MAX_STDERR_LINE_BYTES: usize = 4_096;

#[derive(Debug, Clone, Copy, Default)]
pub struct StreamStats {
    pub media_bytes: u64,
    pub sub_served: bool,
    pub buffer_bytes: u64,
    pub buffer_cap_bytes: u64,
    pub tv_time_seek_active: bool,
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
    epoch: Option<u64>,
    cache: Arc<ByteRamCache>,
    tracker: Arc<BufferTracker>,
}

struct ActiveStreamEntry {
    id: u64,
    epoch: Option<u64>,
    token: String,
    stream: TcpStream,
}

struct ServerState {
    session: RwLock<Option<StreamSession>>,
    allowed_peer_ip: Mutex<Option<Ipv4Addr>>,
    epoch_lock: Mutex<()>,
    active_procs: Mutex<Vec<(Option<u64>, Child)>>,
    active_streams: Mutex<Vec<ActiveStreamEntry>>,
    active_caches: Mutex<Vec<ActiveCacheEntry>>,
    active_conns: AtomicUsize,
    next_conn_id: AtomicU64,
    stream_epoch: AtomicU64,
    running: AtomicBool,
    bytes_sent_media: AtomicU64,
    bytes_sent_sub: AtomicU64,
    sub_served: AtomicBool,
    tv_time_seek_active: AtomicBool,
    port: u16,
    log_cb: Arc<dyn Fn(String) + Send + Sync>,
}

impl ServerState {
    fn is_peer_allowed(&self, peer_ip: IpAddr) -> bool {
        let allowed = *self
            .allowed_peer_ip
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(allowed_v4) = allowed else {
            return true;
        };
        match peer_ip {
            IpAddr::V4(v4) => v4 == allowed_v4 || v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6
                        .to_ipv4_mapped()
                        .is_some_and(|v4| v4 == allowed_v4 || v4.is_loopback())
            }
        }
    }

    /// Atomically registers `child` only if `stream_epoch` still equals `expected_epoch`.
    /// Prevents a superseded connection from leaking a live FFmpeg/NVENC process after another
    /// connection or `set_session()` already ran `abort_active_streams()`.
    fn try_register_proc_for_epoch(&self, mut child: Child, expected_epoch: u64) -> Option<u32> {
        let mut procs = self.active_procs.lock().unwrap_or_else(|e| e.into_inner());
        if !self.running.load(Ordering::Acquire)
            || self.stream_epoch.load(Ordering::Acquire) != expected_epoch
        {
            drop(procs);
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let pid = child.id();
        procs.push((Some(expected_epoch), child));
        Some(pid)
    }

    /// Removes `pid` from `active_procs` and reaps it without holding the mutex across `wait()`.
    /// If `kill_if_running` is false and the child already exited, returns its exit status cleanly.
    fn finish_proc(&self, pid: u32, kill_if_running: bool) -> Option<std::process::ExitStatus> {
        let child = {
            let mut procs = self.active_procs.lock().unwrap_or_else(|e| e.into_inner());
            procs
                .iter()
                .position(|(_, c)| c.id() == pid)
                .map(|pos| procs.remove(pos).1)
        };
        let mut child = child?;
        if !kill_if_running {
            // Give a naturally-finishing FFmpeg up to 150 ms after closing stdout to exit cleanly
            let deadline = Instant::now() + Duration::from_millis(150);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return Some(status),
                    Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                    _ => break,
                }
            }
        }
        let _ = child.kill();
        child.wait().ok()
    }

    fn terminate_proc(&self, pid: u32) {
        let _ = self.finish_proc(pid, true);
    }

    /// Atomically registers a streaming socket only if the session (and optional epoch) is still current.
    fn try_register_stream_for_session(
        &self,
        stream: &TcpStream,
        token: &str,
        epoch: Option<u64>,
    ) -> Option<u64> {
        let cloned = stream.try_clone().ok()?;
        let mut list = self.active_streams.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_stream_current(token, epoch) {
            return None;
        }
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        list.push(ActiveStreamEntry {
            id,
            epoch,
            token: token.to_string(),
            stream: cloned,
        });
        Some(id)
    }

    fn unregister_stream(&self, id: u64) {
        let mut list = self.active_streams.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|entry| entry.id != id);
    }

    fn active_stream_count_for_token(&self, token: &str) -> usize {
        let list = self.active_streams.lock().unwrap_or_else(|e| e.into_inner());
        list.iter().filter(|entry| entry.token == token).count()
    }

    fn try_register_cache(
        &self,
        cache: Arc<ByteRamCache>,
        tracker: Arc<BufferTracker>,
        token: &str,
        epoch: Option<u64>,
    ) -> Option<u64> {
        let mut list = self.active_caches.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_stream_current(token, epoch) {
            drop(list);
            cache.close_and_drain(&tracker);
            return None;
        }
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        list.push(ActiveCacheEntry {
            id,
            epoch,
            cache,
            tracker,
        });
        Some(id)
    }

    fn unregister_cache(&self, id: u64) {
        let mut list = self.active_caches.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|entry| entry.id != id);
    }

    /// Aborts active procs, caches, and streams matching `max_epoch_exclusive`:
    /// - `None`: full teardown of every active entry (`set_session` / `kill_all_ffmpeg` / `shutdown`)
    /// - `Some(limit)`: aborts ONLY entries with `epoch == None` or `epoch < limit` so a newer
    ///   live FFmpeg epoch can never be killed by an older connection's teardown.
    ///
    /// Caller MUST hold `self.epoch_lock`.
    fn abort_entries_locked(&self, max_epoch_exclusive: Option<u64>) {
        let should_abort = |entry_epoch: Option<u64>| match max_epoch_exclusive {
            None => true,
            Some(limit) => entry_epoch.is_none_or(|ep| ep < limit),
        };

        // Kill FFmpeg first so GPU NVENC slots are freed immediately and Windows ffmpeg.exe
        // does not emit false pipe-broken muxer errors while caches/sockets are torn down.
        let mut children: Vec<Child> = Vec::new();
        {
            let mut procs = self.active_procs.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < procs.len() {
                if should_abort(procs[i].0) {
                    children.push(procs.remove(i).1);
                } else {
                    i += 1;
                }
            }
        }
        for child in &mut children {
            let _ = child.kill();
        }
        for mut child in children {
            let _ = child.wait();
        }

        let mut caches: Vec<ActiveCacheEntry> = Vec::new();
        {
            let mut list = self.active_caches.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < list.len() {
                if should_abort(list[i].epoch) {
                    caches.push(list.remove(i));
                } else {
                    i += 1;
                }
            }
        }
        for entry in caches {
            entry.cache.close_and_drain(&entry.tracker);
        }

        let mut streams: Vec<TcpStream> = Vec::new();
        {
            let mut list = self.active_streams.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < list.len() {
                if should_abort(list[i].epoch) {
                    streams.push(list.remove(i).stream);
                } else {
                    i += 1;
                }
            }
        }
        for sock in streams {
            // Send clean TCP FIN (Shutdown::Write) instead of Shutdown::Both to avoid
            // triggering Winsock TCP RST packets if the TV is still draining its socket.
            let _ = sock.shutdown(Shutdown::Write);
        }
    }

    /// Serializes live FFmpeg epoch transitions: increments `stream_epoch` and aborts ONLY
    /// superseded entries (`epoch == None` or `< my_epoch`) under `epoch_lock`.
    fn begin_ffmpeg_epoch(&self) -> u64 {
        let _guard = self.epoch_lock.lock().unwrap_or_else(|e| e.into_inner());
        let my_epoch = self.stream_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.abort_entries_locked(Some(my_epoch));
        my_epoch
    }

    /// Immediately aborts all active streaming connections, wakes/frees RAM read-ahead buffers,
    /// and reaps any FFmpeg child processes so Stop/Cast/Exit never stall waiting on socket timeouts.
    fn abort_active_streams(&self) {
        let _guard = self.epoch_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.stream_epoch.fetch_add(1, Ordering::AcqRel);
        self.abort_entries_locked(None);
    }

    fn is_session_active(&self, token: &str) -> bool {
        if !self.running.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.session.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_some_and(|s| s.token == token)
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

    fn subtitle_url_for_session(&self, lan_ip: &str, session: &StreamSession) -> Option<String> {
        if !session.send_external_subtitles() {
            return None;
        }
        Some(format!("http://{lan_ip}:{}/subtitles/{}.srt", self.port, session.token))
    }

    fn subtitle_url(&self, lan_ip: &str) -> Option<String> {
        let guard = self.session.read().unwrap_or_else(|e| e.into_inner());
        let sess = guard.as_ref()?;
        self.subtitle_url_for_session(lan_ip, sess)
    }
}

/// RAII guard for tracking active HTTP connection concurrency against `MAX_CONCURRENT_CONNS`.
struct ConnGuard {
    state: Arc<ServerState>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.state.active_conns.fetch_sub(1, Ordering::AcqRel);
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
    accept_thread: Mutex<Option<thread::JoinHandle<()>>>,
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
        // Non-blocking accept with 20 ms poll guarantees `shutdown()` can never deadlock even if
        // loopback wake-connect is blocked by a firewall.
        let _ = listener.set_nonblocking(true);

        let state = Arc::new(ServerState {
            session: RwLock::new(None),
            allowed_peer_ip: Mutex::new(None),
            epoch_lock: Mutex::new(()),
            active_procs: Mutex::new(Vec::new()),
            active_streams: Mutex::new(Vec::new()),
            active_caches: Mutex::new(Vec::new()),
            active_conns: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
            stream_epoch: AtomicU64::new(0),
            running: AtomicBool::new(true),
            bytes_sent_media: AtomicU64::new(0),
            bytes_sent_sub: AtomicU64::new(0),
            sub_served: AtomicBool::new(false),
            tv_time_seek_active: AtomicBool::new(false),
            port,
            log_cb,
        });

        let accept_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("dlna-http-accept".to_string())
            .spawn(move || {
                while accept_state.running.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, peer)) => {
                            if !accept_state.running.load(Ordering::Acquire) {
                                break;
                            }
                            if !accept_state.is_peer_allowed(peer.ip()) {
                                drop(stream);
                                continue;
                            }
                            let prev = accept_state.active_conns.fetch_add(1, Ordering::AcqRel);
                            if prev >= MAX_CONCURRENT_CONNS {
                                accept_state.active_conns.fetch_sub(1, Ordering::AcqRel);
                                write_simple_error_nonblocking(
                                    &mut stream,
                                    "503 Service Unavailable",
                                    "Too many concurrent connections",
                                );
                                continue;
                            }
                            let _ = stream.set_nonblocking(false);
                            let st = Arc::clone(&accept_state);
                            let spawn_res = thread::Builder::new()
                                .name("dlna-http-conn".to_string())
                                .spawn(move || {
                                    let _conn_guard = ConnGuard { state: Arc::clone(&st) };
                                    handle_connection(stream, st);
                                });
                            if let Err(e) = spawn_res {
                                accept_state.active_conns.fetch_sub(1, Ordering::AcqRel);
                                (accept_state.log_cb)(format!(
                                    "HTTP worker spawn failed (dropping connection): {e}"
                                ));
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::Interrupted
                                    | ErrorKind::ConnectionAborted
                                    | ErrorKind::ConnectionReset
                            ) =>
                        {
                            continue;
                        }
                        Err(e) => {
                            if !accept_state.running.load(Ordering::Acquire) {
                                break;
                            }
                            // Back off briefly on transient FD exhaustion (EMFILE/ENFILE) instead of
                            // killing the HTTP server permanently; break only on fatal invalid fd.
                            if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::BrokenPipe) {
                                (accept_state.log_cb)(format!("HTTP accept loop stopped: {e}"));
                                accept_state.running.store(false, Ordering::Release);
                                break;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .map_err(|e| format!("Failed to start HTTP accept thread: {e}"))?;

        Ok(Self {
            state,
            accept_thread: Mutex::new(Some(handle)),
        })
    }

    pub fn port(&self) -> u16 {
        self.state.port
    }

    /// Restricts accepted HTTP peers to `ip` (plus loopback `127.0.0.1` / `::1`).
    /// Pass `None` (the default) to allow any peer.
    pub fn set_allowed_peer_ip(&self, ip: Option<Ipv4Addr>) {
        *self
            .state
            .allowed_peer_ip
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ip;
    }

    pub fn set_session(&self, session: StreamSession) {
        // Clear old session and abort old streams BEFORE installing the new session so an incoming
        // request for the new session can never be killed by the teardown of the previous one.
        *self.state.session.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.state.abort_active_streams();
        self.state.bytes_sent_media.store(0, Ordering::Relaxed);
        self.state.bytes_sent_sub.store(0, Ordering::Relaxed);
        self.state.sub_served.store(false, Ordering::Relaxed);
        self.state.tv_time_seek_active.store(false, Ordering::Relaxed);
        *self.state.session.write().unwrap_or_else(|e| e.into_inner()) = Some(session);
    }

    pub fn stats_snapshot(&self) -> StreamStats {
        // Pick the most-filled active cache so a short-lived secondary Range connection cannot
        // zero out the primary playback stream's buffer telemetry.
        let (buffer_bytes, buffer_cap_bytes) = {
            let list = self.state.active_caches.lock().unwrap_or_else(|e| e.into_inner());
            list.iter()
                .map(|e| {
                    (
                        e.tracker.filled.load(Ordering::Relaxed),
                        e.tracker.capacity.load(Ordering::Relaxed),
                    )
                })
                .max_by_key(|&(filled, cap)| (filled, cap))
                .unwrap_or((0, 0))
        };
        StreamStats {
            media_bytes: self.state.bytes_sent_media.load(Ordering::Relaxed),
            sub_served: self.state.sub_served.load(Ordering::Relaxed),
            buffer_bytes,
            buffer_cap_bytes,
            tv_time_seek_active: self.state.tv_time_seek_active.load(Ordering::Relaxed),
        }
    }

    pub fn current_session(&self) -> Option<StreamSession> {
        self.state
            .session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn kill_all_ffmpeg(&self) {
        *self.state.session.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.state.abort_active_streams();
    }

    pub fn active_stream_count(&self) -> usize {
        self.state
            .active_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Waits up to `max_wait` for the TV to close its active HTTP streaming socket(s) after
    /// receiving UPnP `Stop`, polling every 20 ms and exiting immediately if `is_cancelled()` fires.
    pub fn wait_for_streams_to_close(&self, max_wait: Duration, is_cancelled: impl Fn() -> bool) -> bool {
        let start = Instant::now();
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
        self.state.subtitle_url_for_session(lan_ip, session)
    }

    /// Returns a clean, query-string-free video URL ending in `.mkv`/`.ts`/`.mp4` so Smart TVs
    /// (TCL, Samsung, LG, Hisense) always detect the container cleanly even when seeking.
    #[allow(dead_code)]
    pub fn get_video_url(&self, lan_ip: &str) -> Option<String> {
        let guard = self.state.session.read().unwrap_or_else(|e| e.into_inner());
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
        let was_running = self.state.running.swap(false, Ordering::AcqRel);
        *self.state.session.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.state.abort_active_streams();
        if was_running {
            // Best-effort wake for instant accept-loop wakeup when loopback is reachable;
            // the non-blocking accept loop also observes `running == false` within ~20 ms.
            let wake_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.state.port);
            let _ = TcpStream::connect_timeout(&wake_addr.into(), Duration::from_millis(150));
        }
        if let Some(handle) = self
            .accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        // Boundedly wait for active HTTP worker threads to unwind after abort_active_streams().
        let drain_deadline = Instant::now() + Duration::from_millis(500);
        while self.state.active_conns.load(Ordering::Acquire) > 0 && Instant::now() < drain_deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for DLNAHTTPServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum LineRead {
    Line(String),
    Eof,
    TooLong,
    IoError,
}

fn read_bounded_line_from_buf<R: BufRead>(reader: &mut R, max_bytes: u64) -> LineRead {
    let mut buf = Vec::new();
    match reader.take(max_bytes).read_until(b'\n', &mut buf) {
        Ok(0) => LineRead::Eof,
        Ok(n) => {
            if n as u64 == max_bytes && !buf.ends_with(b"\n") {
                return LineRead::TooLong;
            }
            LineRead::Line(String::from_utf8_lossy(&buf).into_owned())
        }
        Err(_) => LineRead::IoError,
    }
}

fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    max_bytes: u64,
    deadline: Instant,
) -> LineRead {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return LineRead::IoError;
    }
    let _ = reader.get_ref().set_read_timeout(Some(rem));
    read_bounded_line_from_buf(reader, max_bytes)
}

/// Normalizes HTTP/1.1 request targets (origin-form `/video/...` and absolute-form
/// `http://192.168.1.10:8200/video/...`) into `(path, query)`.
fn split_request_target(raw_target: &str) -> (String, String) {
    let trimmed = raw_target.trim();
    if trimmed.to_ascii_lowercase().starts_with("http://")
        && let Ok(parsed) = url::Url::parse(trimmed)
    {
        return (
            parsed.path().to_string(),
            parsed.query().unwrap_or("").to_string(),
        );
    }
    let (p, q) = trimmed.split_once('?').unwrap_or((trimmed, ""));
    (p.to_string(), q.to_string())
}

fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    if let Ok(peer) = stream.peer_addr()
        && !state.is_peer_allowed(peer.ip())
    {
        return;
    }
    let header_deadline = Instant::now() + HEADER_READ_DEADLINE;
    let _ = stream.set_read_timeout(Some(HEADER_READ_DEADLINE));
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

    let request_line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES, header_deadline) {
        LineRead::Line(l) => l,
        LineRead::TooLong => {
            let _ = write_simple_error(&mut stream, "414 URI Too Long", "Request line too long", true);
            return;
        }
        LineRead::Eof | LineRead::IoError => return,
    };

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let send_body = match method {
        "GET" => true,
        "HEAD" => false,
        _ => {
            let _ = write_simple_error(&mut stream, "405 Method Not Allowed", "Method Not Allowed", true);
            return;
        }
    };

    let mut headers = HashMap::new();
    let mut saw_end_of_headers = false;
    for _ in 0..MAX_HEADER_COUNT {
        match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES, header_deadline) {
            LineRead::Line(line) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    saw_end_of_headers = true;
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            LineRead::TooLong => {
                let _ = write_simple_error(
                    &mut stream,
                    "431 Request Header Fields Too Large",
                    "Header line too long",
                    send_body,
                );
                return;
            }
            LineRead::Eof | LineRead::IoError => return,
        }
    }
    // Release the cloned socket FD and 8 KB buffer immediately after header parsing
    drop(reader);

    if !saw_end_of_headers {
        let _ = write_simple_error(
            &mut stream,
            "431 Request Header Fields Too Large",
            "Too many headers",
            send_body,
        );
        return;
    }

    let (path, query) = split_request_target(raw_target);

    // Static Cinema Amber "Thank you for watching" outro card — always available even after movie ends
    if path == "/outro/thankyou.jpg" {
        serve_outro_image(&mut stream, &state, send_body);
        return;
    }

    let session = match state.session.read().unwrap_or_else(|e| e.into_inner()).clone() {
        Some(s) => s,
        None => {
            let _ = write_simple_error(&mut stream, "404 Not Found", "No active media session", send_body);
            return;
        }
    };

    if path == format!("/subtitles/{}.srt", session.token) {
        serve_subtitle(&mut stream, &state, &session, send_body);
        return;
    }

    if path == format!("/video/{}{}", session.token, session.url_extension()) {
        let mut start_sec = if session.start_sec.is_finite() {
            session.start_sec.max(0.0)
        } else {
            0.0
        };
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "start"
                && let Ok(parsed) = v.parse::<f64>()
                && parsed.is_finite()
                && parsed >= 0.0
            {
                start_sec = parsed;
            }
        }

        let time_seek_req = headers
            .get("timeseekrange.dlna.org")
            .and_then(|v| parse_time_seek_range(v));
        let want_avail_seek = headers.contains_key("getavailableseekrange.dlna.org");

        if session.use_ffmpeg() || start_sec > 0.5 || (time_seek_req.is_some() && session.ffmpeg_bin.is_some()) {
            serve_ffmpeg_stream(
                &mut stream,
                &state,
                &session,
                &lan_ip,
                start_sec,
                headers.get("range"),
                time_seek_req,
                want_avail_seek,
                send_body,
            );
        } else {
            serve_direct_file(&mut stream, &state, &session, &lan_ip, headers.get("range"), send_body);
        }
        return;
    }

    let _ = write_simple_error(&mut stream, "404 Not Found", "Resource not found", send_body);
}

fn write_simple_error(
    stream: &mut TcpStream,
    status: &str,
    body: &str,
    send_body: bool,
) -> std::io::Result<()> {
    let resp = if send_body {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    } else {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
    };
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn write_simple_error_nonblocking(stream: &mut TcpStream, status: &str, body: &str) {
    let _ = stream.set_nonblocking(true);
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write(resp.as_bytes());
}

fn write_all_with_deadline(
    stream: &mut TcpStream,
    data: &[u8],
    state: &ServerState,
    deadline: Instant,
) -> bool {
    let mut offset = 0usize;
    while offset < data.len() {
        if !state.running.load(Ordering::Acquire) || Instant::now() >= deadline {
            return false;
        }
        match stream.write(&data[offset..]) {
            Ok(0) => return false,
            Ok(n) => offset += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return false,
        }
    }
    true
}

fn serve_outro_image(stream: &mut TcpStream, state: &ServerState, send_body: bool) {
    let cf = "DLNA.ORG_PN=JPEG_LRG;DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=00D00000000000000000000000000000";
    let hdr = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: image/jpeg\r\n\
         Content-Length: {}\r\n\
         Accept-Ranges: none\r\n\
         transferMode.dlna.org: Interactive\r\n\
         contentFeatures.dlna.org: {cf}\r\n\
         Connection: close\r\n\r\n",
        OUTRO_CARD_JPG.len()
    );
    let _ = stream.set_nonblocking(true);
    let deadline = Instant::now() + OUTRO_WRITE_DEADLINE;
    if !write_all_with_deadline(stream, hdr.as_bytes(), state, deadline) {
        return;
    }
    if send_body && !write_all_with_deadline(stream, OUTRO_CARD_JPG, state, deadline) {
        return;
    }
    graceful_tcp_eof(stream);
}

fn dlna_video_headers(
    state: &ServerState,
    session: &StreamSession,
    lan_ip: &str,
    is_transcoded: bool,
) -> String {
    let cf = if is_transcoded {
        if session.media.duration > 0.0 {
            // OP=10 enables DLNA Time-Based Seek (TimeSeekRange.dlna.org) so TV remote FF/RW/Skip works
            "DLNA.ORG_OP=10;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000"
        } else {
            "DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000"
        }
    } else {
        "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000"
    };
    let mut out = format!("transferMode.dlna.org: Streaming\r\ncontentFeatures.dlna.org: {cf}\r\n");
    // Derive subtitle URL from the passed `session` so a concurrent `set_session` cannot mix tokens.
    if let Some(sub_url) = state.subtitle_url_for_session(lan_ip, session) {
        out.push_str(&format!("CaptionInfo.sec: {sub_url}\r\n"));
    }
    out
}

/// Parses a DLNA `TimeSeekRange.dlna.org` header (e.g. `npt=00:10:30.000-`, `npt=630.5-`,
/// `npt=0:10:30-01:19:04.490`) and returns the requested start time in seconds.
pub(crate) fn parse_time_seek_range(hdr: &str) -> Option<f64> {
    let trimmed = hdr.trim();
    let after_npt = if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("npt=") {
        &trimmed[4..]
    } else {
        trimmed
    };
    let start_part = after_npt
        .split_whitespace()
        .next()?
        .split('-')
        .next()?
        .trim();
    if start_part.is_empty() {
        return None;
    }
    if start_part.contains(':') {
        let mut parts = start_part.split(':');
        let a = parts.next()?.parse::<f64>().ok()?;
        let b = parts.next()?.parse::<f64>().ok()?;
        if !a.is_finite() || !b.is_finite() || a < 0.0 || b < 0.0 {
            return None;
        }
        let sec = if let Some(c_str) = parts.next() {
            if parts.next().is_some() {
                return None;
            }
            let c = c_str.parse::<f64>().ok()?;
            if !c.is_finite() || c < 0.0 {
                return None;
            }
            a * 3600.0 + b * 60.0 + c
        } else {
            a * 60.0 + b
        };
        if sec.is_finite() && sec >= 0.0 {
            Some(sec)
        } else {
            None
        }
    } else {
        let sec = start_part.parse::<f64>().ok()?;
        if sec.is_finite() && sec >= 0.0 {
            Some(sec)
        } else {
            None
        }
    }
}

fn format_npt_hms(sec: f64) -> String {
    if !sec.is_finite() || sec <= 0.0 {
        return "00:00:00.000".to_string();
    }
    let clamped = sec.min(3_599_999.0);
    let total_ms = (clamped * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let h = total_s / 3600;
    let m = (total_s % 3600) / 60;
    let s = total_s % 60;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn serve_subtitle(stream: &mut TcpStream, state: &Arc<ServerState>, session: &StreamSession, send_body: bool) {
    let Some(sub) = &session.subtitle else {
        let _ = write_simple_error(stream, "404 Not Found", "Subtitles not available", send_body);
        return;
    };
    let Ok(file) = File::open(&sub.utf8_path) else {
        let _ = write_simple_error(stream, "404 Not Found", "Subtitles file missing", send_body);
        return;
    };
    let mut data = Vec::new();
    if file.take(MAX_SUBTITLE_BYTES + 1).read_to_end(&mut data).is_err() {
        let _ = write_simple_error(stream, "500 Internal Server Error", "Failed to read subtitles", send_body);
        return;
    }
    if (data.len() as u64) > MAX_SUBTITLE_BYTES {
        let _ = write_simple_error(stream, "413 Payload Too Large", "Subtitles file too large", send_body);
        return;
    }
    let Some(stream_id) = state.try_register_stream_for_session(stream, &session.token, None) else {
        return;
    };
    let _stream_guard = StreamGuard {
        state: Arc::clone(state),
        id: Some(stream_id),
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/srt; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        data.len()
    );
    let _ = stream.set_nonblocking(true);
    if write_all_cancellable(stream, header.as_bytes(), state, &session.token, None, false).is_ok()
        && (!send_body
            || write_all_cancellable(stream, &data, state, &session.token, None, false).is_ok())
    {
        if send_body {
            state
                .bytes_sent_sub
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            state.sub_served.store(true, Ordering::Relaxed);
        }
        graceful_tcp_eof(stream);
    }
}

enum ByteRangeParse {
    Valid(u64, u64),
    Unsatisfiable,
    InvalidSyntax,
}

fn strip_bytes_prefix(range_hdr: &str) -> Option<&str> {
    let trimmed = range_hdr.trim();
    if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("bytes=") {
        Some(&trimmed[6..])
    } else {
        None
    }
}

fn parse_byte_range_detailed(range_hdr: &str, total: u64) -> ByteRangeParse {
    let Some(spec) = strip_bytes_prefix(range_hdr) else {
        return ByteRangeParse::InvalidSyntax;
    };
    let Some(first) = spec.split(',').next().map(str::trim) else {
        return ByteRangeParse::InvalidSyntax;
    };
    let Some((s_raw, e_raw)) = first.split_once('-') else {
        return ByteRangeParse::InvalidSyntax;
    };
    let s_str = s_raw.trim();
    let e_str = e_raw.trim();
    if s_str.is_empty() && e_str.is_empty() {
        return ByteRangeParse::InvalidSyntax;
    }
    if s_str.is_empty() {
        let Ok(suffix) = e_str.parse::<u64>() else {
            return ByteRangeParse::InvalidSyntax;
        };
        if total == 0 || suffix == 0 {
            return ByteRangeParse::Unsatisfiable;
        }
        let start = total.saturating_sub(suffix);
        return ByteRangeParse::Valid(start, total - 1);
    }
    let Ok(start) = s_str.parse::<u64>() else {
        return ByteRangeParse::InvalidSyntax;
    };
    let end_opt = if e_str.is_empty() {
        None
    } else {
        match e_str.parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => return ByteRangeParse::InvalidSyntax,
        }
    };
    if total == 0 || start >= total {
        return ByteRangeParse::Unsatisfiable;
    }
    let end = end_opt.map(|e| e.min(total - 1)).unwrap_or(total - 1);
    if start > end {
        return ByteRangeParse::Unsatisfiable;
    }
    ByteRangeParse::Valid(start, end)
}

#[cfg(test)]
pub(crate) fn parse_byte_range(range_hdr: &str, total: u64) -> Option<(u64, u64)> {
    match parse_byte_range_detailed(range_hdr, total) {
        ByteRangeParse::Valid(s, e) => Some((s, e)),
        _ => None,
    }
}

/// Returns `true` when an HTTP `Range` header asks for a non-zero byte offset (e.g. `bytes=1048576-`)
/// or a tail suffix range (`bytes=-65536`), which cannot be served by a live chunked FFmpeg pipe.
/// Normal `bytes=0-` or `bytes=0-65535` requests return `false`.
pub(crate) fn is_nonzero_byte_range(range_hdr: &str) -> bool {
    let Some(spec) = strip_bytes_prefix(range_hdr) else {
        return false;
    };
    let Some(first) = spec.split(',').next().map(str::trim) else {
        return false;
    };
    let Some((s_raw, e_raw)) = first.split_once('-') else {
        return false;
    };
    let s_str = s_raw.trim();
    let e_str = e_raw.trim();
    if s_str.is_empty() {
        // Suffix range (bytes=-N) always targets EOF, never byte 0
        return e_str.parse::<u64>().is_ok_and(|n| n > 0);
    }
    s_str.parse::<u64>().is_ok_and(|start| start > 0)
}

/// Also recognizes tiny bounded header probes (`bytes=0-65535`, <= 512 KB) arriving while a live
/// FFmpeg stream is already serving the same session token, so secondary metadata probes do not
/// kill active playback (while open-ended `bytes=0-` playback retries still work normally).
fn is_secondary_probe_range(range_hdr: &str) -> bool {
    if is_nonzero_byte_range(range_hdr) {
        return true;
    }
    let Some(spec) = strip_bytes_prefix(range_hdr) else {
        return false;
    };
    let Some(first) = spec.split(',').next().map(str::trim) else {
        return false;
    };
    let Some((s_raw, e_raw)) = first.split_once('-') else {
        return false;
    };
    let s_str = s_raw.trim();
    let e_str = e_raw.trim();
    if s_str == "0" && !e_str.is_empty() {
        return e_str.parse::<u64>().is_ok_and(|end| end < 512 * 1024);
    }
    false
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
    let mut offset = 0usize;
    while offset < data.len() {
        match stream.write(&data[offset..]) {
            Ok(0) => return Err("peer closed connection (0 bytes written)".to_string()),
            Ok(n) => {
                offset += n;
                if count_media {
                    state.bytes_sent_media.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if !state.is_stream_current(session_token, expected_epoch) {
                    return Err("session cancelled".to_string());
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

/// Continuously drains a child process's `stderr` pipe until EOF so the child can never die from
/// `SIGPIPE` on Linux/macOS after >20 warning/error lines, while forwarding only the first 20
/// non-empty lines (bounded to `MAX_STDERR_LINE_BYTES` per line) to `log_cb`.
fn spawn_stderr_drainer(
    stderr: std::process::ChildStderr,
    tag: &'static str,
    state: Arc<ServerState>,
    stop_flag: Arc<AtomicBool>,
    my_epoch: u64,
) {
    let _ = thread::Builder::new()
        .name(format!("dlna-{tag}-stderr"))
        .spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut logged = 0usize;
            let mut buf = Vec::with_capacity(256);
            loop {
                buf.clear();
                match (&mut reader)
                    .take(MAX_STDERR_LINE_BYTES as u64)
                    .read_until(b'\n', &mut buf)
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if logged < 20
                            && !stop_flag.load(Ordering::Relaxed)
                            && state.stream_epoch.load(Ordering::Acquire) == my_epoch
                        {
                            let line = String::from_utf8_lossy(&buf);
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                (state.log_cb)(format!("{tag}: {trimmed}"));
                                logged += 1;
                            }
                        }
                    }
                }
            }
        });
}

/// Decoupled read-ahead RAM buffer (16–256 MB) budgeted by exact bytes.
/// Producers fill RAM up to 100% of the configured limit at full disk/GPU speed while the socket
/// drains at TV playback speed, absorbing Wi-Fi dips and HDD spikes with zero added startup latency.
/// Returns `true` if HTTP response headers have been sent to the client socket, `false` otherwise.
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
    extra_pid: Option<u32>,
    external_failure: Option<Arc<AtomicBool>>,
    chunked: bool,
    mut deferred_header: Option<String>,
    emit_503_on_empty: bool,
) -> bool {
    let clamped_mb = cache_mb.clamp(16, 256) as u64;
    let cap_bytes = (clamped_mb * 1024 * 1024) as usize;

    let tracker = Arc::new(BufferTracker::new(cap_bytes as u64));
    let cache = Arc::new(ByteRamCache::new(cap_bytes));
    let Some(cache_id) = state.try_register_cache(
        Arc::clone(&cache),
        Arc::clone(&tracker),
        session_token,
        expected_epoch,
    ) else {
        return deferred_header.is_none();
    };
    let prod_cache = Arc::clone(&cache);
    let prod_tracker = Arc::clone(&tracker);
    let prod_had_error = Arc::new(AtomicBool::new(false));
    let prod_err_flag = Arc::clone(&prod_had_error);

    let producer = match thread::Builder::new()
        .name("dlna-cache-prod".to_string())
        .spawn(move || {
            // Reuse a single 64 KB staging buffer and push exact-sized slices (`read_buf[..n].to_vec()`)
            // so short 4-16 KB Windows pipe reads never retain 64 KB heap capacity (preventing up to
            // 16x RAM over-allocation vs `cap_bytes`).
            let mut read_buf = vec![0u8; CACHE_READ_BYTES];
            let mut remaining = max_bytes.unwrap_or(u64::MAX);
            while remaining > 0 {
                let want = remaining.min(CACHE_READ_BYTES as u64) as usize;
                match reader.read(&mut read_buf[..want]) {
                    Ok(0) => {
                        if max_bytes.is_some() && remaining > 0 {
                            prod_err_flag.store(true, Ordering::Release);
                        }
                        break;
                    }
                    Ok(n) => {
                        let chunk = read_buf[..n].to_vec();
                        if !prod_cache.push(chunk, &prod_tracker) {
                            break;
                        }
                        if max_bytes.is_some() {
                            remaining -= n as u64;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        prod_err_flag.store(true, Ordering::Release);
                        break;
                    }
                }
            }
            prod_cache.mark_eof();
        }) {
        Ok(h) => h,
        Err(e) => {
            (state.log_cb)(format!("Failed to spawn stream cache producer thread: {e}"));
            state.unregister_cache(cache_id);
            cache.close_and_drain(&tracker);
            if let Some((pid, intentional_stop)) = kill_pid_on_finish {
                intentional_stop.store(true, Ordering::Relaxed);
                state.terminate_proc(pid);
            }
            if let Some(dpid) = extra_pid {
                state.terminate_proc(dpid);
            }
            if emit_503_on_empty && deferred_header.is_some() {
                let _ = stream.set_nonblocking(false);
                let _ = write_simple_error(
                    stream,
                    "503 Service Unavailable",
                    "Stream worker unavailable",
                    true,
                );
                return true;
            }
            return deferred_header.is_none();
        }
    };

    // Switch to non-blocking mode for the entire streaming transfer so TV pauses never trigger
    // Winsock SO_SNDTIMEO socket corruption.
    let _ = stream.set_nonblocking(true);

    let mut write_err: Option<String> = None;
    let mut bytes_written_conn: u64 = 0;
    let mut headers_sent = deferred_header.is_none();
    while let Some(chunk) = cache.pop(&tracker) {
        if !state.is_stream_current(session_token, expected_epoch) {
            write_err = Some("session cancelled".to_string());
            break;
        }
        if chunk.is_empty() {
            continue;
        }
        if let Some(hdr) = deferred_header.take() {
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

    // Reap FFmpeg: if we reached natural EOF without write error, wait briefly for exit status
    // so mid-movie FFmpeg/VSR crashes do NOT emit a fake clean chunked `0\r\n\r\n` EOF.
    let mut ffmpeg_failed = external_failure
        .as_ref()
        .is_some_and(|f| f.load(Ordering::Acquire));
    let natural_eof = write_err.is_none()
        && state.is_stream_current(session_token, expected_epoch);
    if let Some((pid, intentional_stop)) = kill_pid_on_finish {
        if !natural_eof {
            intentional_stop.store(true, Ordering::Relaxed);
        }
        let status = state.finish_proc(pid, !natural_eof);
        if natural_eof
            && let Some(st) = status
            && !st.success()
        {
            ffmpeg_failed = true;
            (state.log_cb)(format!("FFmpeg exited abnormally mid-stream ({st})."));
        }
    }
    if let Some(dpid) = extra_pid {
        let status = state.finish_proc(dpid, !natural_eof);
        if natural_eof
            && let Some(st) = status
            && !st.success()
        {
            ffmpeg_failed = true;
            (state.log_cb)(format!("VSR decoder FFmpeg exited abnormally mid-stream ({st})."));
        }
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
            if emit_503_on_empty {
                // FFmpeg exited before producing any media bytes (e.g. seek past EOF or startup error):
                // return a clean HTTP 503 instead of an empty broken 200 OK chunked body.
                let _ = stream.set_nonblocking(false);
                let _ = write_simple_error(stream, "503 Service Unavailable", "Stream produced no data", true);
                return true;
            }
            return false;
        }
        let producer_error = prod_had_error.load(Ordering::Acquire) || ffmpeg_failed;
        if producer_error {
            if !ffmpeg_failed {
                (state.log_cb)("Stream source read error — closing connection without clean EOF.".to_string());
            }
            // Close without `0\r\n\r\n` so the TV detects truncation instead of treating it as normal end.
            let _ = stream.flush();
            return headers_sent;
        }
        // On clean End-of-Stream, write HTTP/1.1 chunked terminator (0\r\n\r\n) and clean TCP FIN
        // so Samsung Tizen & other Smart TVs end playback gracefully without a false network error.
        if chunked {
            let _ = write_all_cancellable(stream, b"0\r\n\r\n", state, session_token, expected_epoch, false);
        }
        graceful_tcp_eof(stream);
    }
    headers_sent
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
        let _ = write_simple_error(stream, "404 Not Found", "Video file not found", send_body);
        return;
    };
    let total_size = file.metadata().map(|m| m.len()).unwrap_or(0);
    if total_size == 0 {
        let _ = write_simple_error(stream, "404 Not Found", "Empty file", send_body);
        return;
    }

    let (status_line, start, end) = if let Some(rh) = range_header {
        match parse_byte_range_detailed(rh, total_size) {
            ByteRangeParse::Valid(s, e) => ("206 Partial Content", s, e),
            ByteRangeParse::InvalidSyntax => ("200 OK", 0, total_size - 1),
            ByteRangeParse::Unsatisfiable => {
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
    let dlna_hdrs = dlna_video_headers(state, session, lan_ip, false);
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

    let Some(stream_id) = state.try_register_stream_for_session(stream, &session.token, None) else {
        return;
    };
    let _stream_guard = StreamGuard {
        state: Arc::clone(state),
        id: Some(stream_id),
    };

    // Small Range probes (e.g. TV reading 64 KB header/tail) bypass the producer thread
    if content_len <= 1_048_576 {
        let _ = stream.set_nonblocking(true);
        let mut remaining = content_len;
        let mut buf = vec![0u8; 131_072];
        let mut read_ok = true;
        while remaining > 0 {
            if !state.is_stream_current(&session.token, None) {
                read_ok = false;
                break;
            }
            let to_read = remaining.min(buf.len() as u64) as usize;
            match file.read(&mut buf[..to_read]) {
                Ok(0) => {
                    read_ok = false;
                    break;
                }
                Ok(n) => {
                    if write_all_cancellable(stream, &buf[..n], state, &session.token, None, true).is_err() {
                        read_ok = false;
                        break;
                    }
                    remaining -= n as u64;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    read_ok = false;
                    break;
                }
            }
        }
        if read_ok {
            graceful_tcp_eof(stream);
        }
        return;
    }

    let _ = stream_through_ram_cache(
        file,
        stream,
        state,
        &session.token,
        None,
        session.stream_cache_mb,
        Some(content_len),
        None,
        None,
        None,
        false,
        None,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
fn serve_ffmpeg_stream(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session: &StreamSession,
    lan_ip: &str,
    start_sec: f64,
    range_header: Option<&String>,
    time_seek_req: Option<f64>,
    want_avail_seek: bool,
    send_body: bool,
) {
    let dur = session.media.duration.max(0.0);
    let max_seek = if dur > 1.0 { (dur - 1.0).max(0.0) } else { f64::MAX };
    let mut effective_start = if start_sec.is_finite() {
        start_sec.clamp(0.0, max_seek)
    } else {
        0.0
    };
    let mut time_seek_applied = false;
    if let Some(req_sec) = time_seek_req {
        // If TxCaster resumed from `session.start_sec > 0.5` and the TV sends an initial
        // `TimeSeekRange: npt=0-` before any media bytes have been served, keep the Resume offset
        // and echo it back so the TV adopts the true timeline for subsequent remote seeks.
        let is_initial_zero_probe = req_sec <= 0.5
            && session.start_sec > 0.5
            && state.bytes_sent_media.load(Ordering::Relaxed) == 0;
        if !is_initial_zero_probe {
            effective_start = req_sec.clamp(0.0, max_seek);
            time_seek_applied = true;
        }
    }

    let dlna_hdrs = dlna_video_headers(state, session, lan_ip, true);
    let mut seek_hdrs = String::new();
    if dur > 0.0 {
        if time_seek_req.is_some() {
            seek_hdrs.push_str(&format!(
                "TimeSeekRange.dlna.org: npt={}-{}/{}\r\n",
                format_npt_hms(effective_start),
                format_npt_hms(dur),
                format_npt_hms(dur),
            ));
        }
        if want_avail_seek {
            seek_hdrs.push_str(&format!(
                "availableSeekRange.dlna.org: 1 npt=00:00:00.000-{}\r\n",
                format_npt_hms(dur),
            ));
        }
    }
    let ffmpeg_mime = match session.container_format {
        ContainerFormat::MpegTs => "video/mp2t",
        ContainerFormat::Matroska => "video/x-matroska",
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {ffmpeg_mime}\r\n\
         Accept-Ranges: none\r\n\
         Transfer-Encoding: chunked\r\n\
         {dlna_hdrs}\
         {seek_hdrs}\
         Connection: close\r\n\r\n"
    );
    if !send_body {
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.flush();
        return;
    }

    // Protect an active live playback stream from secondary byte Range probes (e.g. a TV demuxer
    // attempting to inspect MKV tail Cues or a small 0-64KB header window while already streaming).
    // Never reject genuine DLNA `TimeSeekRange.dlna.org` remote seeks!
    if time_seek_req.is_none()
        && let Some(rh) = range_header
        && is_secondary_probe_range(rh)
        && state.active_stream_count_for_token(&session.token) > 0
    {
        (state.log_cb)(format!("HTTP 416 rejected secondary Range probe ({rh})"));
        let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */*\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return;
    }

    if time_seek_applied {
        state.tv_time_seek_active.store(true, Ordering::Relaxed);
        (state.log_cb)(format!("TV remote TimeSeek -> {}", format_hms(effective_start)));
    }

    let Some(ff_bin) = &session.ffmpeg_bin else {
        (state.log_cb)("FFmpeg error: binary not available.".to_string());
        let _ = write_simple_error(stream, "503 Service Unavailable", "FFmpeg not available", true);
        return;
    };

    // Ensure at most ONE FFmpeg transcode runs at a time: Smart TVs (TCL/Samsung/Android TV)
    // frequently open a quick probe GET and then immediately open a second playback GET for the
    // same session token. Serializing epoch transitions under `epoch_lock` guarantees an older
    // connection's teardown can never kill a newer live stream.
    let my_epoch = state.begin_ffmpeg_epoch();

    // Register stream atomically for `my_epoch` so `wait_for_streams_to_close` and secondary-probe
    // protection see it immediately during FFmpeg/VSR startup.
    let Some(stream_id) = state.try_register_stream_for_session(stream, &session.token, Some(my_epoch)) else {
        return;
    };
    let _stream_guard = StreamGuard {
        state: Arc::clone(state),
        id: Some(stream_id),
    };

    #[cfg(windows)]
    if session.use_hw_vsr_pipeline()
        && try_serve_hw_vsr_stream(stream, state, session, ff_bin, effective_start, my_epoch, &header)
    {
        return;
    }

    if !state.is_stream_current(&session.token, Some(my_epoch)) {
        return;
    }

    let args = session.build_ffmpeg_args(effective_start);
    (state.log_cb)(format!(
        "FFmpeg stream (start={}): {} {}",
        format_hms(effective_start),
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
            let _ = write_simple_error(stream, "503 Service Unavailable", "Failed to launch FFmpeg", true);
            return;
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = write_simple_error(stream, "503 Service Unavailable", "FFmpeg stdout unavailable", true);
        return;
    };
    let stderr_opt = child.stderr.take();

    let Some(pid) = state.try_register_proc_for_epoch(child, my_epoch) else {
        return;
    };
    let _guard = ProcGuard {
        state: Arc::clone(state),
        pid,
    };

    let intentional_stop = Arc::new(AtomicBool::new(false));
    if let Some(stderr) = stderr_opt {
        spawn_stderr_drainer(stderr, "FFmpeg", Arc::clone(state), Arc::clone(&intentional_stop), my_epoch);
    }

    // Defer sending HTTP 200 OK until FFmpeg emits its first media bytes so seeking into the middle
    // of large 4K movies never triggers a post-200-OK body-read stall or 0-byte broken response.
    let _ = stream_through_ram_cache(
        stdout,
        stream,
        state,
        &session.token,
        Some(my_epoch),
        session.stream_cache_mb,
        None,
        Some((pid, intentional_stop)),
        None,
        None,
        true,
        Some(header),
        true,
    );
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
    let src_w = (session.media.width & !1).clamp(320, 8192);
    let src_h = (session.media.height & !1).clamp(240, 8192);
    let fps = session.effective_fps();

    let Some(in_frame_bytes) = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|px| px.checked_mul(3))
        .map(|n| n / 2)
    else {
        return false;
    };

    // Construct D3D11VsrProcessor strictly inside its dedicated worker thread (thread-confined COM)
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<
        Result<(crate::rtx_vsr::HardwareVsrMode, crate::rtx_vsr::VsrOutputFormat), String>,
    >(1);
    let (io_tx, io_rx) = std::sync::mpsc::sync_channel::<
        Option<(std::process::ChildStdout, std::process::ChildStdin)>,
    >(1);

    let intentional_stop = Arc::new(AtomicBool::new(false));
    let vsr_failed = Arc::new(AtomicBool::new(false));
    let vsr_stop = Arc::clone(&intentional_stop);
    let vsr_failed_worker = Arc::clone(&vsr_failed);
    let vsr_state = Arc::clone(state);
    let vsr_log = Arc::clone(&state.log_cb);

    let vsr_thread = match thread::Builder::new()
        .name("dlna-hw-vsr".to_string())
        .spawn(move || {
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
                    vsr_failed_worker.store(true, Ordering::Release);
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
        }) {
        Ok(h) => h,
        Err(e) => {
            (state.log_cb)(format!(
                "Failed to spawn Hardware VSR worker thread ({e}), falling back to standard FFmpeg."
            ));
            return false;
        }
    };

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

    // Re-check epoch immediately after D3D11 init so a superseded stream never spawns decoder/encoder FFmpeg.
    if state.stream_epoch.load(Ordering::Acquire) != my_epoch
        || !state.is_stream_current(&session.token, Some(my_epoch))
    {
        let _ = io_tx.send(None);
        let _ = vsr_thread.join();
        return true;
    }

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

    let dec_stderr = dec_child.stderr.take();
    let enc_stderr = enc_child.stderr.take();

    let Some(dec_pid) = state.try_register_proc_for_epoch(dec_child, my_epoch) else {
        let _ = enc_child.kill();
        let _ = enc_child.wait();
        let _ = io_tx.send(None);
        let _ = vsr_thread.join();
        return true;
    };
    let _dec_guard = ProcGuard {
        state: Arc::clone(state),
        pid: dec_pid,
    };
    let Some(enc_pid) = state.try_register_proc_for_epoch(enc_child, my_epoch) else {
        let _ = io_tx.send(None);
        let _ = vsr_thread.join();
        return true;
    };
    let _enc_guard = ProcGuard {
        state: Arc::clone(state),
        pid: enc_pid,
    };

    if let Some(stderr) = dec_stderr {
        spawn_stderr_drainer(stderr, "VSR-Dec", Arc::clone(state), Arc::clone(&intentional_stop), my_epoch);
    }
    if let Some(stderr) = enc_stderr {
        spawn_stderr_drainer(stderr, "VSR-Enc", Arc::clone(state), Arc::clone(&intentional_stop), my_epoch);
    }

    let _ = io_tx.send(Some((dec_out, enc_in)));

    let headers_sent = stream_through_ram_cache(
        enc_out,
        stream,
        state,
        &session.token,
        Some(my_epoch),
        session.stream_cache_mb,
        None,
        Some((enc_pid, Arc::clone(&intentional_stop))),
        Some(dec_pid),
        Some(Arc::clone(&vsr_failed)),
        true,
        Some(http_header.to_string()),
        false,
    );

    intentional_stop.store(true, Ordering::Relaxed);
    state.terminate_proc(dec_pid);
    state.terminate_proc(enc_pid);
    let _ = vsr_thread.join();

    if !headers_sent && state.is_stream_current(&session.token, Some(my_epoch)) {
        let _ = stream.set_nonblocking(false);
        (state.log_cb)(
            "Hardware VSR failed before emitting frames, falling back to standard FFmpeg."
                .to_string(),
        );
        return false;
    }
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
    fn test_parse_and_format_dlna_time_seek_range() {
        assert_eq!(parse_time_seek_range("npt=00:10:30.000-"), Some(630.0));
        assert_eq!(parse_time_seek_range("npt=0:10:30.500-01:19:04.490"), Some(630.5));
        assert_eq!(parse_time_seek_range("npt=630.25-"), Some(630.25));
        assert_eq!(parse_time_seek_range("NPT=0-"), Some(0.0));
        assert_eq!(parse_time_seek_range("npt=12:34-"), Some(754.0));
        assert_eq!(parse_time_seek_range("npt=00:05:00- bytes=0-"), Some(300.0));
        assert_eq!(parse_time_seek_range("invalid"), None);
        // Reject negative components, >3 colon parts, and non-finite values
        assert_eq!(parse_time_seek_range("npt=-5-"), None);
        assert_eq!(parse_time_seek_range("npt=00:-10:00-"), None);
        assert_eq!(parse_time_seek_range("npt=00:10:-5-"), None);
        assert_eq!(parse_time_seek_range("npt=01:02:03:04-"), None);
        assert_eq!(parse_time_seek_range("npt=NaN-"), None);
        assert_eq!(parse_time_seek_range("npt=inf-"), None);

        assert_eq!(format_npt_hms(0.0), "00:00:00.000");
        assert_eq!(format_npt_hms(630.5), "00:10:30.500");
        assert_eq!(format_npt_hms(4744.49), "01:19:04.490");
        assert_eq!(format_npt_hms(f64::NAN), "00:00:00.000");
        assert_eq!(format_npt_hms(f64::INFINITY), "00:00:00.000");
        assert_eq!(format_npt_hms(-15.0), "00:00:00.000");
        assert_eq!(format_npt_hms(99_999_999.0), "999:59:59.000");
    }

    #[test]
    fn test_read_bounded_line_enforces_exact_max_bytes() {
        // 10-byte line (9 'a' + '\n') == exact limit, then 11-byte line (10 'b' + '\n') > limit
        let mut reader = std::io::Cursor::new(b"aaaaaaaaa\nbbbbbbbbbb\n".to_vec());

        match read_bounded_line_from_buf(&mut reader, 10) {
            LineRead::Line(line) => assert_eq!(line, "aaaaaaaaa\n"),
            _ => panic!("expected exact max_bytes line to succeed"),
        }
        match read_bounded_line_from_buf(&mut reader, 10) {
            LineRead::TooLong => {}
            _ => panic!("expected max_bytes + 1 line to be rejected as TooLong"),
        }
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
                start_time: 0.0,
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
                audio_sample_rate: 48_000,
                audio_bitrate_bps: 384_000,
                file_size: 1024,
                audio_tracks: Vec::new(),
                embedded_subtitles: Vec::new(),
                chapters: Vec::new(),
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
            audio_delay_ms: 0,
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

    #[test]
    fn test_http_server_e2e_direct_outro_subs_allowlist_and_rapid_shutdown() {
        use std::net::Ipv6Addr;
        use std::path::PathBuf;
        use crate::ffmpeg::{AudioTarget, ContainerFormat, HwAccel, MediaInfo, SubtitleStyle};
        use crate::subtitles::PreparedSubtitle;

        fn send_http(port: u16, req: &str) -> (String, Vec<u8>) {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            let mut raw = Vec::new();
            s.read_to_end(&mut raw).unwrap();
            let sep = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .expect("valid HTTP response with header separator");
            let hdrs = String::from_utf8_lossy(&raw[..sep]).into_owned();
            let body = raw[sep + 4..].to_vec();
            (hdrs, body)
        }

        let dir = std::env::temp_dir().join(format!(
            "txcaster_http_e2e_{}_{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let video_path = dir.join("movie.mkv");
        let video_bytes: Vec<u8> = (0..2048).map(|i| ((i * 7 + 13) & 0xFF) as u8).collect();
        std::fs::write(&video_path, &video_bytes).unwrap();

        let sub_path = dir.join("subs.srt");
        let sub_bytes = b"1\r\n00:00:01,000 --> 00:00:03,000\r\nHello TV!\r\n\r\n";
        std::fs::write(&sub_path, sub_bytes).unwrap();

        let make_session = |token: &str, vpath: PathBuf, spath: PathBuf| StreamSession {
            token: token.to_string(),
            media: MediaInfo {
                path: vpath,
                duration: 120.0,
                start_time: 0.0,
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
                audio_sample_rate: 48_000,
                audio_bitrate_bps: 384_000,
                file_size: video_bytes.len() as u64,
                audio_tracks: Vec::new(),
                embedded_subtitles: Vec::new(),
                chapters: Vec::new(),
            },
            subtitle: Some(PreparedSubtitle {
                original_path: spath.clone(),
                utf8_path: spath,
                detected_encoding: "utf-8".to_string(),
            }),
            embedded_bitmap_sub: None,
            burn_in: false,
            hdr_tonemap_burn_in: true,
            subtitle_style: SubtitleStyle::default(),
            hw_accel: HwAccel::Cpu,
            gpu_caps: crate::upscale::GpuCapabilities::default(),
            tv_upscale: crate::upscale::TvUpscaleSettings::default(),
            selected_audio_index: 0,
            audio_delay_ms: 0,
            force_ffmpeg: false,
            server_side_seek: false,
            start_sec: 0.0,
            audio_target: AudioTarget::Ac3,
            container_format: ContainerFormat::Matroska,
            stream_cache_mb: 16,
            ffmpeg_bin: None,
            temp_dir: dir.clone(),
        };

        let server = DLNAHTTPServer::start(0, Arc::new(|_| {})).unwrap();
        let port = server.port();
        server.set_session(make_session("tok1", video_path.clone(), sub_path.clone()));

        // 1) Direct file GET 200
        let (h200, b200) = send_http(port, "GET /video/tok1.mkv HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(h200.starts_with("HTTP/1.1 200 OK"), "Got: {h200}");
        assert_eq!(b200, video_bytes);

        // 2) Direct file HEAD 200 (empty body, full Content-Length)
        let (h_head, b_head) = send_http(port, "HEAD /video/tok1.mkv HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(h_head.starts_with("HTTP/1.1 200 OK"), "Got: {h_head}");
        assert!(h_head.contains("Content-Length: 2048"), "Got: {h_head}");
        assert!(b_head.is_empty());

        // 3) Direct file Range 206 Partial Content
        let (h206, b206) = send_http(
            port,
            "GET /video/tok1.mkv HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=100-199\r\n\r\n",
        );
        assert!(h206.starts_with("HTTP/1.1 206 Partial Content"), "Got: {h206}");
        assert!(h206.contains("Content-Range: bytes 100-199/2048"), "Got: {h206}");
        assert_eq!(b206, &video_bytes[100..=199]);

        // 4) Direct file Range 416 Range Not Satisfiable
        let (h416, _) = send_http(
            port,
            "GET /video/tok1.mkv HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=9999-10000\r\n\r\n",
        );
        assert!(h416.starts_with("HTTP/1.1 416 Range Not Satisfiable"), "Got: {h416}");

        // 5) Outro image
        let (h_outro, b_outro) = send_http(port, "GET /outro/thankyou.jpg HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(h_outro.starts_with("HTTP/1.1 200 OK"), "Got: {h_outro}");
        assert!(h_outro.contains("DLNA.ORG_OP=00"), "Got: {h_outro}");
        assert_eq!(b_outro, OUTRO_CARD_JPG);

        // 6) Subtitles endpoint + stats flag
        let (h_sub, b_sub) = send_http(port, "GET /subtitles/tok1.srt HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(h_sub.starts_with("HTTP/1.1 200 OK"), "Got: {h_sub}");
        assert_eq!(b_sub, sub_bytes);
        assert!(server.stats_snapshot().sub_served);

        // 7) Peer-IP allowlist acceptance & rejection
        let tv_ip = Ipv4Addr::new(192, 168, 1, 50);
        server.set_allowed_peer_ip(Some(tv_ip));
        assert!(server.state.is_peer_allowed(IpAddr::V4(tv_ip)));
        assert!(server.state.is_peer_allowed(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(server.state.is_peer_allowed(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!server.state.is_peer_allowed(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))));
        assert!(!server.state.is_peer_allowed(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8))));
        // Loopback requests must remain allowed when restricted to a TV IP
        let (h_lb, _) = send_http(port, "GET /outro/thankyou.jpg HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(h_lb.starts_with("HTTP/1.1 200 OK"));
        server.set_allowed_peer_ip(None);
        assert!(server.state.is_peer_allowed(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))));

        // 8) Session switch cancels old token and serves new token
        server.set_session(make_session("tok2", video_path.clone(), sub_path.clone()));
        let (h_old, _) = send_http(port, "GET /video/tok1.mkv HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(h_old.starts_with("HTTP/1.1 404 Not Found"), "Got: {h_old}");
        let (h_new, b_new) = send_http(port, "GET /video/tok2.mkv HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(h_new.starts_with("HTTP/1.1 200 OK"), "Got: {h_new}");
        assert_eq!(b_new, video_bytes);

        server.shutdown();

        // 9) Rapid start + shutdown cycles must never deadlock
        let t0 = Instant::now();
        for _ in 0..5 {
            let srv = DLNAHTTPServer::start(0, Arc::new(|_| {})).unwrap();
            srv.shutdown();
        }
        assert!(t0.elapsed() < Duration::from_secs(3), "rapid start/shutdown took too long");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
