use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use crate::ffmpeg::{StreamSession, apply_no_window};
use crate::net_utils::format_hms;

pub const DEFAULT_HTTP_PORT: u16 = 8200;
const MAX_HEADER_LINE_BYTES: u64 = 8_192;
const MAX_HEADER_COUNT: usize = 64;

struct ServerState {
    session: RwLock<Option<StreamSession>>,
    active_procs: Mutex<Vec<Child>>,
    running: AtomicBool,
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
            running: AtomicBool::new(true),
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
        self.state.kill_all_ffmpeg();
        if let Ok(mut guard) = self.state.session.write() {
            *guard = Some(session);
        }
    }

    pub fn current_session(&self) -> Option<StreamSession> {
        self.state.session.read().ok().and_then(|g| g.clone())
    }

    pub fn kill_all_ffmpeg(&self) {
        self.state.kill_all_ffmpeg();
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
        self.state.kill_all_ffmpeg();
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
    // Prevent dead/dropped TV connections from keeping ffmpeg processes blocked indefinitely
    let _ = stream.set_write_timeout(Some(Duration::from_secs(25)));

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
        serve_subtitle(&mut stream, &session, send_body);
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

fn serve_subtitle(stream: &mut TcpStream, session: &StreamSession, send_body: bool) {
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
    if stream.write_all(header.as_bytes()).is_ok() && send_body {
        let _ = stream.write_all(&data);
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

fn serve_direct_file(
    stream: &mut TcpStream,
    state: &ServerState,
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

    let mut remaining = content_len;
    let mut buf = vec![0u8; 131_072];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        match file.read(&mut buf[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
                remaining -= n as u64;
            }
            Err(_) => break,
        }
    }
    let _ = stream.flush();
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

    let Some(mut stdout) = child.stdout.take() else {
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

    let mut buf = vec![0u8; 65_536];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = stream.flush();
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
}
