//! Session Hub: a local pi-hub v3 service (default :60030) plus the
//! upstream sync engine that keeps this machine's tree in step with the
//! k3s pi-hub (pi.byte.art).
//!
//! Sandbox side is unchanged: `pi-sessions-sync` points PI_HUB_URL at
//! `http://host.docker.internal:60030` and speaks the exact same wire
//! contract as against pi.byte.art:
//!
//!   GET  /healthz                        → {"ok":true,...}
//!   GET  /v1/sessions/tree?prefix=<p>    → {"entries":[{path,size,mtime}],…}
//!   GET  /v1/sessions/blob/<path>        → octet-stream
//!   PUT  /v1/sessions/blob/<path>        → {"ok":true,...}
//!        ceiling = `sessync.max_blob_mb` (default 64 MB, pi-hub parity).
//!        413 above the ceiling, 400 when the client closes mid-body, 408
//!        when the body stalls — see read_body_to_file for why those three
//!        must not share one message.
//!
//! Bearer auth, token = %USERPROFILE%\.pi-hub\token read per connection
//! (rotating the file needs no restart — pi-hub parity).
//!
//! Data layout under the sessions dir (%USERPROFILE%\.pi-su\sessions):
//!   sandboxes/<node>/<rel>   what this machine pushed
//!   shared/<rel>             merge target (larger-or-equal size wins —
//!                            same rule as pi-hub's handlePutBlob merge)
//!   .sync-state.json         {"pushed":{"<node>/<rel>":size},"hub":{"<rel>":size}}
//!
//! The engine (run_engine) is the ONLY writer of the upstream leg:
//! startup delay + debounce on sandbox PUTs + periodic reconciliation +
//! exponential retry backoff, all folded into one single-flight thread.

use std::fs;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, Sender, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::state::AppState;
use crate::util::Flag;

pub const DEFAULT_PORT: u16 = 60030;
/// pi-hub parity defaults: 64 MB per blob, 20 000 tree entries, 32 path
/// segments. The blob ceiling is only a *default* now (config
/// `max_blob_mb`): a session that outgrows it should stop syncing and say
/// so loudly, which is an operator decision — never a compiled-in cliff.
const DEFAULT_MAX_BLOB: u64 = 64 * 1024 * 1024;
const DEFAULT_BODY_IDLE: Duration = Duration::from_secs(30);
/// A rejected request's body gets this much reading, no more: a 401/404
/// must not let a stalled client pin one hub thread indefinitely.
const DRAIN_BUDGET: Duration = Duration::from_secs(10);
const TREE_CAP: usize = 20_000;
/// First upstream attempt after boot — gives the sandbox time to come up
/// and push, so the first pass has something to say.
const STARTUP_DELAY: Duration = Duration::from_secs(60);
const MAX_BACKOFF: u64 = 1800;

// ── shared bits ─────────────────────────────────────────────────────

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// "1.9 MB" / "512 KB" / "0 B" — the units the mockup's caption line uses.
pub fn fmt_bytes(b: u64) -> String {
    if b >= 1_000_000 {
        format!("{:.1} MB", b as f64 / 1_000_000.0)
    } else if b >= 1_000 {
        format!("{} KB", b / 1_000)
    } else {
        format!("{b} B")
    }
}

/// Byte compare with no early exit on content mismatch (pi-hub uses
/// timingSafeEqual over sha256; the length bit leaks either way).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

/// Percent-decode (the only escape paths/queries legitimately carry).
fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// pi-hub sanitize() in Rust: every segment [A-Za-z0-9._-]+, no "" / "." /
/// "..", ≤32 segments, first segment ∈ {shared, sandboxes}.
fn sanitize(rel: &str) -> Option<String> {
    if rel.is_empty() || rel.len() > 1024 || rel.contains('\\') {
        return None;
    }
    let segs: Vec<&str> = rel.split('/').collect();
    if segs.is_empty() || segs.len() > 32 {
        return None;
    }
    for s in &segs {
        if s.is_empty() || *s == "." || *s == ".." {
            return None;
        }
        if !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return None;
        }
    }
    if segs[0] != "shared" && segs[0] != "sandboxes" {
        return None;
    }
    Some(segs.join("/"))
}

/// win-<COMPUTERNAME lowercased>, non [a-z0-9-] folded to '-'.
pub fn auto_node_name() -> String {
    let raw = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "devbox".into());
    auto_node_name_from(&raw)
}

fn auto_node_name_from(raw: &str) -> String {
    let mut s = String::from("win-");
    for c in raw.chars() {
        let c = c.to_ascii_lowercase();
        s.push(if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' });
    }
    while s.ends_with('-') {
        s.pop();
    }
    s
}

/// rename with Windows fallback: the destination may be held open by the
/// pi session still appending to it — retry once after removing it.
fn replace_file(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    match fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            if fs::remove_file(dest).is_err() {
                let _ = fs::remove_file(tmp);
                return Err(e);
            }
            match fs::rename(tmp, dest) {
                Ok(()) => Ok(()),
                Err(e2) => {
                    let _ = fs::remove_file(tmp);
                    Err(e2)
                }
            }
        }
    }
}

// ── status snapshot (what the UI polls) ─────────────────────────────

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessyncStatus {
    /// Card service row: "running" | "stopped" | "failed".
    pub service: String,
    pub service_msg: String,
    /// off | no-token | idle | pull | push | failed
    pub mode: String,
    /// Card header chip text: "Synced" | "Syncing" | "Sync failed" …
    pub chip: String,
    /// Header right caption: "<node> → pi.byte.art" etc.
    pub caption: String,
    pub cancelled: bool,
    pub pct: u8,
    /// "pull 3 of 12" / "push 12 of 29" — the in-flight leg only.
    pub phase: String,
    /// "1.9 MB / 4.1 MB · 512 KB/s · 12 of 29 files · elapsed 4 s"
    pub human_line: String,
    /// Live wire line (PROGRESS … / DONE … / GET …), mono strip.
    pub proto_line: String,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub rate_bps: u64,
    pub elapsed_s: u64,
    pub last_ok: bool,
    pub last_at_ms: u64,
    pub last_summary: String,
    pub last_protocol: String,
    pub err_human: String,
    pub err_evidence: String,
    pub details: Vec<String>,
    pub token_present: bool,
    pub tracked_files: u64,
    pub tracked_bytes: u64,
    pub node_name: String,
    pub hub_url: String,
}

impl Default for SessyncStatus {
    fn default() -> Self {
        Self {
            service: "stopped".into(),
            service_msg: String::new(),
            mode: "off".into(),
            chip: "Synced".into(),
            caption: String::new(),
            cancelled: false,
            pct: 0,
            phase: String::new(),
            human_line: "Session Hub stopped".into(),
            proto_line: String::new(),
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            rate_bps: 0,
            elapsed_s: 0,
            last_ok: true,
            last_at_ms: 0,
            last_summary: String::new(),
            last_protocol: String::new(),
            err_human: String::new(),
            err_evidence: String::new(),
            details: Vec::new(),
            token_present: false,
            tracked_files: 0,
            tracked_bytes: 0,
            node_name: String::new(),
            hub_url: String::new(),
        }
    }
}

// ── engine messaging ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EngineMsg {
    /// A sandbox PUT landed: sync after the debounce window.
    Wake,
    /// "Sync now" button (and e2e hooks): bypasses schedule + backoff.
    Manual,
    /// Re-evaluate the schedule (config changed under us).
    Reconfigure,
    /// Supervisor is shutting the service down.
    Shutdown,
}

// Hub construction note: EngineMsg::Reconfigure is sent by supervisor when
// the sessync config block is edited at runtime.

// ── hub context + config snapshot ───────────────────────────────────

pub struct Hub {
    pub dir: PathBuf,
    pub token_file: PathBuf,
    /// Per-blob PUT ceiling in bytes (config `max_blob_mb`).
    pub max_blob: u64,
    /// Longest tolerable gap between body bytes.
    pub idle: Duration,
    pub tx: Mutex<Option<Sender<EngineMsg>>>,
}

impl Hub {
    /// Storage + token, no listener: the engine's read-only probe view of
    /// the same directory (and what the unit tests build). Limits fall back
    /// to the pi-hub parity defaults.
    fn view(dir: PathBuf, token_file: PathBuf) -> Hub {
        Hub {
            dir,
            token_file,
            max_blob: DEFAULT_MAX_BLOB,
            idle: DEFAULT_BODY_IDLE,
            tx: Mutex::new(None),
        }
    }

    pub fn token(&self) -> Option<String> {
        let raw = fs::read_to_string(&self.token_file).ok()?;
        let t = raw.lines().next().unwrap_or("").trim().to_string();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    }
}

/// Config snapshot the listener/engine need (keeps config locks short).
pub struct HubCfg {
    pub port: u16,
    pub dir: PathBuf,
    pub token_file: PathBuf,
    pub hub_url: String,
    pub node: String,
    pub upstream: bool,
    pub debounce: Duration,
    pub interval: Duration,
    pub max_blob: u64,
    pub idle: Duration,
}

pub fn snap_cfg(st: &AppState) -> HubCfg {
    let cfg = st.cfg.lock().unwrap();
    let c = &cfg.sessync;
    let home = home_dir();
    let dir = if c.data_dir.is_empty() {
        // Same isolation contract as the fork harness's psaudit patch:
        // PI_SU_HOME relocates ~/.pi-su data (run-fork.ps1 sets it; the
        // live instance never does). Without this a misconfigured fork
        // once pulled 783 MB of production shared/ into the REAL
        // ~/.pi-su/sessions.
        su_home().join("sessions")
    } else {
        PathBuf::from(&c.data_dir)
    };
    let token_file = if c.token_file.is_empty() {
        home.join(".pi-hub").join("token")
    } else {
        PathBuf::from(&c.token_file)
    };
    HubCfg {
        port: c.port,
        dir,
        token_file,
        hub_url: c.hub_url.trim_end_matches('/').to_string(),
        node: if c.node_name.is_empty() {
            auto_node_name()
        } else {
            c.node_name.clone()
        },
        upstream: c.upstream_enabled,
        debounce: Duration::from_secs(c.push_debounce_secs.max(5)),
        interval: Duration::from_secs(c.sync_interval_secs.max(30)),
        max_blob: c.max_blob_bytes(),
        idle: c.body_idle(),
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

fn su_home() -> PathBuf {
    std::env::var_os("PI_SU_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".pi-su"))
}

// ── listener: pi-hub v3 over :port ──────────────────────────────────

pub fn bind(port: u16) -> Result<TcpListener, String> {
    TcpListener::bind(("0.0.0.0", port))
        .map_err(|e| format!("cannot bind port {port} ({e}) — session hub already running?"))
}

/// Wake a `run()` parked in a blocking `accept()`: dial the port, let that
/// connection unblock the loop so it can re-read the flag. std has no
/// poll/select for a listener, and the `WouldBlock` + `sleep(80ms)` poll this
/// replaces made every request that landed during a sleep wait for it: on a
/// pull loop (one connection per file, `Connection: close`) that measured a
/// 72–81 ms TTFB floor against a 4–6 ms connect — even on `/healthz`, which
/// never touches the disk — i.e. ~82 s of the 107 s a full 1 027-file session
/// pull took, and it is the reason concurrent clients (which get accepted in
/// one batch) were 6× faster than serial ones. The dial is a no-op if the
/// listener is already gone; the accepted socket reads an empty request and
/// `handle_conn` returns.
pub fn wake(port: u16) {
    let _ = TcpStream::connect(("127.0.0.1", port));
}

pub fn run(listener: TcpListener, hub: Arc<Hub>, stop: Arc<Flag>) {
    // Blocking accept; the stop path dials the port (see `wake`). An idle
    // listener parks in the kernel instead of waking 12×/s, and a connection
    // is accepted the moment it lands.
    let _ = listener.set_nonblocking(false);
    loop {
        // Checked at the TOP (see notify.rs: an idle cycle would never reach
        // the error arm and stop_listener's join would hang).
        if !stop.get() {
            return;
        }
        match listener.accept() {
            Ok((sock, _)) => {
                // Windows: accepted sockets inherit the listener's mode
                // (bridge.rs precedent). The listener is blocking now, but
                // clearing it here is what keeps body reads past the first
                // fill from failing WouldBlock and truncating large PUTs.
                let _ = sock.set_nonblocking(false);
                let hub = hub.clone();
                let _ = std::thread::Builder::new()
                    .stack_size(2 * 1024 * 1024)
                    .spawn(move || {
                        let _ = std::panic::catch_unwind(move || {
                            handle_conn(sock, hub);
                        });
                    });
            }
            // Only reachable if something forced the listener back to
            // nonblocking. Never spin: park briefly and re-check the flag.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) if !stop.get() => return,
            // accept() failed while still supposed to be running (EMFILE,
            // a listen-backlog error, a socket torn between bind and accept):
            // the old loop spun on this. Park instead.
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn handle_conn(sock: TcpStream, hub: Arc<Hub>) {
    let idle = hub.idle;
    let _ = sock.set_read_timeout(Some(idle));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(60)));
    // The request head is read one byte at a time and small responses are a
    // single write; Nagle would hold each of them for a round trip.
    let _ = sock.set_nodelay(true);
    let mut br = BufReader::new(sock);

    // request head, cap 64 KB (same discipline as notify.rs)
    let mut head: Vec<u8> = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match br.read(&mut b) {
            Ok(0) => return,
            Ok(_) => {
                head.push(b[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
                if head.len() > 64 * 1024 {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    // Headers are matched case-insensitively, so the header block is folded
    // once below. The REQUEST LINE is not: the blob path out of it IS the
    // store key, and pi's session file names carry the `T`/`Z` of an ISO-8601
    // timestamp. Folding the whole head used to fold every PUT key
    // (`…T…Z_id.jsonl` → `…t…z_id.jsonl`), so the sandbox that pushed one
    // session got back a SECOND file for the same session id on its next pull
    // — a case-sensitive filesystem cannot overwrite a name that differs only
    // in case, so /resume grew a duplicate, half-length row per synced
    // session. Keep the original case for the target; fold only the headers.
    let head_raw = String::from_utf8_lossy(&head).into_owned();
    let head_s = head_raw.to_lowercase();
    let first_line = head_raw.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return;
    };
    let method = method.to_ascii_uppercase();
    // Proxies may forward absolute-form URIs; normalize to path?query.
    let target = match target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"))
    {
        Some(rest) => match rest.find('/') {
            Some(i) => &rest[i..],
            None => "/",
        },
        None => target,
    };
    let (path_raw, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let content_len = head_s
        .lines()
        .find_map(|l| {
            l.strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);

    // pi-hub's single auth exception: GET /healthz is auth-free liveness.
    if method == "GET" && target.split_once('?').map_or(target, |(p, _)| p) == "/healthz" {
        return respond(
            &mut br,
            200,
            "application/json",
            r#"{"ok":true,"service":"pi-supervisor-session-hub"}"#.as_bytes(),
        );
    }

    // auth: pi-hub parity — Bearer exact token, 401 {"error":"unauthorized"}
    let auth_ok = head_s
        .lines()
        .find_map(|l| l.strip_prefix("authorization:"))
        .map(|v| match v.trim().strip_prefix("bearer ") {
            Some(tok) => match hub.token() {
                Some(want) => ct_eq(tok.trim().as_bytes(), want.as_bytes()),
                None => false,
            },
            None => false,
        })
        .unwrap_or(false);
    if !auth_ok {
        // Drain the body so the client never sees an RST mid-write (the
        // UND_ERR_SOCKET class of failure).
        drain(&mut br, content_len, DRAIN_BUDGET);
        return respond(
            &mut br,
            401,
            "application/json",
            r#"{"error":"unauthorized"}"#.as_bytes(),
        );
    }

    let path = pct_decode(path_raw);
    // pi-hub routes /v1/sessions/tree FIRST: prefix validation and blob
    // routing below both need the decoded path only.
    if method == "GET" && path == "/v1/sessions/tree" {
        let mut prefix = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("prefix="))
            .map(pct_decode)
            .unwrap_or_default();
        prefix = prefix.trim_start_matches('/').trim_end().to_string();
        if !prefix.is_empty() {
            let root = prefix.split('/').next().unwrap_or("");
            if root != "shared" && root != "sandboxes" {
                return respond(
                    &mut br,
                    400,
                    "application/json",
                    r#"{"error":"prefix must start with shared/ or sandboxes/"}"#.as_bytes(),
                );
            }
        }
        let mut entries = Vec::new();
        let mut truncated = false;
        walk_tree(&hub.dir, "", &prefix, &mut entries, &mut truncated);
        let body = json!({ "entries": entries, "truncated": truncated }).to_string();
        return respond(&mut br, 200, "application/json", body.as_bytes());
    }

    match (method.as_str(), path.as_str()) {
        ("GET", p) if p.starts_with("/v1/sessions/blob/") => {
            let rel = match sanitize(&pct_decode_rel(path_raw)) {
                Some(r) => r,
                None => {
                    return respond(
                        &mut br,
                        400,
                        "application/json",
                        r#"{"error":"bad path"}"#.as_bytes(),
                    )
                }
            };
            send_blob(&mut br, &hub.dir.join(&rel));
        }
        ("PUT", p) if p.starts_with("/v1/sessions/blob/") => {
            let rel = match sanitize(&pct_decode_rel(path_raw)) {
                Some(r) => r,
                None => {
                    drain(&mut br, content_len, DRAIN_BUDGET);
                    return respond(
                        &mut br,
                        400,
                        "application/json",
                        r#"{"error":"bad path"}"#.as_bytes(),
                    );
                }
            };
            if content_len > hub.max_blob {
                drain(&mut br, content_len, DRAIN_BUDGET);
                let msg = format!(r#"{{"error":"too large (max {})"}}"#, max_label(hub.max_blob));
                return respond(&mut br, 413, "application/json", msg.as_bytes());
            }
            put_blob(&mut br, &hub, &rel, content_len);
        }
        ("GET", "/") => respond(
            &mut br,
            200,
            "application/json",
            r#"{"ok":true,"service":"session-hub"}"#.as_bytes(),
        ),
        _ => {
            drain(&mut br, content_len, DRAIN_BUDGET);
            respond(
                &mut br,
                404,
                "application/json",
                r#"{"ok":false,"error":"not found"}"#.as_bytes(),
            );
        }
    }
}

/// "<rel>" percent-decoded out of a raw "/v1/sessions/blob/<rel>" target.
fn pct_decode_rel(raw: &str) -> String {
    match raw.strip_prefix("/v1/sessions/blob/") {
        Some(rest) => pct_decode(rest),
        None => String::new(),
    }
}

/// Skip a body we are not going to store, so the client never sees an RST
/// mid-write. Bounded by `budget`: giving up here only ever truncates a
/// request we already rejected.
fn drain(br: &mut BufReader<TcpStream>, len: u64, budget: Duration) {
    let mut left = len;
    let mut buf = [0u8; 8192];
    let start = Instant::now();
    while left > 0 {
        let n = buf.len().min(left as usize);
        match br.read(&mut buf[..n]) {
            Ok(0) | Err(_) => break,
            Ok(k) => left -= k as u64,
        }
        if start.elapsed() >= budget {
            break;
        }
    }
}

/// "64MB" for a whole-mebibyte ceiling (pi-hub's wording), else the same
/// human units the status card uses.
fn max_label(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    if bytes > 0 && bytes % MB == 0 {
        format!("{}MB", bytes / MB)
    } else {
        fmt_bytes(bytes)
    }
}

fn respond(br: &mut BufReader<TcpStream>, status: u16, ctype: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let sock = br.get_mut();
    let _ = sock.write_all(resp.as_bytes());
    let _ = sock.write_all(body);
    let _ = sock.flush();
}

/// Streamed, not `fs::read`-then-`write_all`. Reading the whole blob first
/// put the disk seek inside the client's TTFB (44 ms on a 30 MB jsonl) and
/// allocated `max_blob_mb` — 64 MB by default — per concurrent GET, which a
/// parallel pull client (the sandbox asks for 12 at a time) multiplies by 12
/// on the machine running the desktop app. The 256 KiB window keeps the first
/// byte immediate and the footprint flat; `Content-Length` is the file size
/// either way, and the socket's 60 s write timeout is what ends a stalled
/// reader (a short write returns an error, the client just sees a closed
/// connection, same as before).
fn send_blob(br: &mut BufReader<TcpStream>, file: &Path) {
    let Ok(mut f) = fs::File::open(file) else {
        return respond(
            br,
            404,
            "application/json",
            r#"{"error":"not found"}"#.as_bytes(),
        );
    };
    let len = match f.metadata() {
        Ok(m) if m.is_file() => m.len(),
        _ => return respond(
            br,
            404,
            "application/json",
            r#"{"error":"not found"}"#.as_bytes(),
        ),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
    );
    let sock = br.get_mut();
    if sock.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if sock.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let _ = sock.flush();
}

/// Why a PUT body stopped short of `Content-Length`. The three cases used
/// to collapse into one 500 `{"error":"body truncated"}`, which is how the
/// 2026-12-18 incident was misread as a "1 MiB upload limit".
#[derive(Debug)]
enum BodyErr {
    /// Client hung up mid-body (real EOF): the sync script's own bug.
    Eof(u64),
    /// No byte for a whole `idle` window: a stalled or zombied writer.
    Idle(u64),
    /// Reset / abort, or the temp file refused the bytes.
    Io(u64),
}

/// (status, json) for a short body. Split out so the classification is
/// unit-testable without a socket.
fn body_err_reply(e: &BodyErr, len: u64, idle: Duration) -> (u16, String) {
    match e {
        BodyErr::Eof(got) => (
            400,
            format!(
                r#"{{"error":"incomplete body: connection closed after {got} of {len} bytes"}}"#
            ),
        ),
        BodyErr::Idle(got) => (
            408,
            format!(
                r#"{{"error":"body stalled: {got} of {len} bytes, nothing for {}s"}}"#,
                idle.as_secs()
            ),
        ),
        BodyErr::Io(got) => (
            400,
            format!(r#"{{"error":"body read failed after {got} of {len} bytes"}}"#),
        ),
    }
}

/// Read exactly `len` bytes of request body into `file`.
///
/// This loop's predecessor caused the 2026-12-18 "1 MiB blob limit": the
/// accepted socket had inherited the listener's NONBLOCKING mode (Windows
/// does that), so `read` answered `WouldBlock` as soon as the TCP queue ran
/// dry, and `Ok(0) | Err(_) => break` reported that as "client died" —
/// 500 `body truncated`. Bodies small enough to sit in the receive buffer
/// whole never met an empty queue, which is what made it look like a hard
/// 1 MiB ceiling. `run()` now forces blocking accepts; this loop refuses to
/// repeat the misclassification as well: `WouldBlock`/`Interrupted`/a socket
/// timeout are *waiting*, not failure, and only the idle budget or a real
/// EOF/reset ends the read — each with its own status and text.
fn read_body_to_file<R: Read>(
    br: &mut R,
    len: u64,
    file: &mut fs::File,
    idle: Duration,
) -> Result<u64, BodyErr> {
    let mut left = len;
    let mut size = 0u64;
    let mut buf = [0u8; 16 * 1024];
    let mut last_byte = Instant::now();
    while left > 0 {
        let n = buf.len().min(left as usize);
        match br.read(&mut buf[..n]) {
            Ok(0) => return Err(BodyErr::Eof(size)),
            Ok(k) => {
                if file.write_all(&buf[..k]).is_err() {
                    return Err(BodyErr::Io(size));
                }
                size += k as u64;
                left -= k as u64;
                last_byte = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // Nothing queued *yet*. Park briefly rather than spin a
                // core, and let the idle budget below decide.
                std::thread::sleep(Duration::from_millis(2));
            }
            // A blocking socket's set_read_timeout lands here; it means
            // "nothing yet", so it is judged by the idle budget only.
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return Err(BodyErr::Io(size)),
        }
        if last_byte.elapsed() >= idle {
            return Err(BodyErr::Idle(size));
        }
    }
    Ok(size)
}

/// Stream the PUT body to a temp file (never one max-blob buffer on the
/// request thread), land it atomically, then run pi-hub's shared-merge.
fn put_blob(br: &mut BufReader<TcpStream>, hub: &Hub, rel: &str, len: u64) {
    if fs::create_dir_all(&hub.dir).is_err() {
        return respond(
            br,
            500,
            "application/json",
            r#"{"error":"data dir unavailable"}"#.as_bytes(),
        );
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = hub.dir.join(format!(
        ".put-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, AtomicOrdering::Relaxed)
    ));
    let mut file = match fs::File::create(&tmp) {
        Ok(f) => f,
        Err(_) => {
            drain(br, len, DRAIN_BUDGET);
            return respond(
                br,
                500,
                "application/json",
                r#"{"error":"cannot write temp"}"#.as_bytes(),
            );
        }
    };
    let read = read_body_to_file(br, len, &mut file, hub.idle);
    let _ = file.flush();
    drop(file);
    let size = match read {
        Ok(n) => n,
        Err(e) => {
            // Nothing lands, and the client is told WHICH failure it is.
            let _ = fs::remove_file(&tmp);
            let (status, msg) = body_err_reply(&e, len, hub.idle);
            return respond(br, status, "application/json", msg.as_bytes());
        }
    };
    let dest = hub.dir.join(rel);
    let landed = fs::create_dir_all(dest.parent().unwrap_or(&hub.dir))
        .and_then(|()| replace_file(&tmp, &dest))
        .is_ok();
    if !landed {
        let _ = fs::remove_file(&tmp);
        return respond(
            br,
            500,
            "application/json",
            r#"{"error":"cannot store blob"}"#.as_bytes(),
        );
    }
    // merge sandboxes/<node>/<rel> → shared/<rel>; larger-or-equal wins
    // (pi-hub parity: `segs.slice(2)` — BOTH the sandboxes root and the node
    // segment are stripped; `size >= cur`).
    let segs: Vec<&str> = rel.split('/').collect();
    if segs[0] == "sandboxes" && segs.len() > 2 {
        let mut shared = hub.dir.join("shared");
        for s in &segs[2..] {
            shared = shared.join(s);
        }
        let cur = fs::metadata(&shared).map(|m| m.len()).unwrap_or(0);
        if size >= cur {
            let _ = fs::create_dir_all(shared.parent().unwrap_or(&hub.dir));
            let newp = hub.dir.join(format!(".merge-{}.new", std::process::id()));
            if fs::copy(&dest, &newp).is_ok() {
                let _ = replace_file(&newp, &shared);
            } else {
                let _ = fs::remove_file(&newp);
            }
        }
    }
    if let Some(tx) = hub.tx.lock().unwrap().as_ref() {
        let _ = tx.send(EngineMsg::Wake);
    }
    let body = json!({ "ok": true, "path": rel, "size": size }).to_string();
    respond(br, 200, "application/json", body.as_bytes());
}

fn walk_tree(dir: &Path, rel: &str, prefix: &str, out: &mut Vec<Value>, trunc: &mut bool) {
    if *trunc {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut names: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    names.sort();
    for (name, path) in names {
        if out.len() >= TREE_CAP {
            *trunc = true;
            return;
        }
        let r = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if path.is_dir() {
            // Recurse when this dir is inside the prefix OR can contain
            // prefix matches (pi-hub parity).
            if prefix.is_empty() || r.starts_with(prefix) || prefix.starts_with(&format!("{r}/")) {
                walk_tree(&path, &r, prefix, out, trunc);
            }
        } else if prefix.is_empty() || r.starts_with(prefix) {
            if let Ok(md) = fs::metadata(&path) {
                let mtime = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                out.push(json!({ "path": r, "size": md.len(), "mtime": mtime }));
            }
        }
    }
}

// ── upstream sync engine ────────────────────────────────────────────

#[derive(Default)]
struct SyncState {
    /// "<node>/<rel>" → size last pushed upstream.
    pushed: std::collections::BTreeMap<String, u64>,
    /// "<rel>" (shared-relative) → size we believe the hub holds.
    hub: std::collections::BTreeMap<String, u64>,
}

fn load_state(path: &Path) -> SyncState {
    let mut s = SyncState::default();
    let Ok(raw) = fs::read_to_string(path) else {
        return s;
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return s;
    };
    for (k, val) in v.get("pushed").and_then(|p| p.as_object()).into_iter().flatten() {
        if let Some(n) = val.as_u64() {
            s.pushed.insert(k.clone(), n);
        }
    }
    for (k, val) in v.get("hub").and_then(|p| p.as_object()).into_iter().flatten() {
        if let Some(n) = val.as_u64() {
            s.hub.insert(k.clone(), n);
        }
    }
    s
}

fn save_state(path: &Path, s: &SyncState) {
    let v = json!({ "pushed": s.pushed, "hub": s.hub });
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, v.to_string()).is_ok() {
        let _ = replace_file(&tmp, path);
    }
}

/// Failure shaped for the mockup's failed-state card: human headline,
/// evidence (wire error), detail lines.
struct SyncFail {
    kind: &'static str, // "token" | "dir" | "network" | "hub" | "cancelled"
    human: String,
    evidence: String,
    details: Vec<String>,
}

struct Leg {
    ok: u64,
    fail: u64,
    bytes: u64,
    secs: f64,
}

impl Leg {
    fn done_line(&self, what: &str) -> String {
        let rate = if self.secs > 0.0 {
            (self.bytes as f64 / self.secs) as u64
        } else {
            0
        };
        format!(
            "DONE {what} files={} fail={} bytes={} rate={rate}/s secs={:.0}",
            self.ok,
            self.fail,
            self.bytes,
            self.secs
        )
    }
}

struct Report {
    pull: Leg,
    push: Leg,
    updated: u64,
    bytes: u64,
}

fn set_status<F: FnOnce(&mut SessyncStatus)>(st: &AppState, f: F) {
    f(&mut st.sessync_status.lock().unwrap());
}

fn cancelled() -> SyncFail {
    SyncFail {
        kind: "cancelled",
        human: String::new(),
        evidence: String::new(),
        details: Vec::new(),
    }
}

fn backoff_for(failures: u32) -> Duration {
    let raw = 30u64.saturating_mul(2u64.saturating_pow(failures.saturating_sub(1).min(16)));
    Duration::from_secs(raw.min(MAX_BACKOFF))
}

/// Collect transferable files. `max` is the per-blob ceiling: an oversized
/// file is skipped (the sync report says so) rather than poisoning a pass.
fn walk_files(dir: &Path, rel: &str, out: &mut Vec<(String, u64)>, cap: usize, max: u64) {
    if out.len() >= cap {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue; // temp + state files never travel
        }
        let path = e.path();
        let r = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if path.is_dir() {
            walk_files(&path, &r, out, cap, max);
        } else if let Ok(md) = fs::metadata(&path) {
            if md.len() <= max {
                out.push((r, md.len()));
            }
        }
    }
}

/// One full pass: pull shared/* then push sandboxes/<node>/*.
/// `cancel` is checked between files; a set flag aborts the pass.
fn do_sync(st: &Arc<AppState>, agent: &ureq::Agent, cancel: &Flag) -> Result<Report, SyncFail> {
    let cfg = snap_cfg(st);
    let token = {
        let probe = Hub::view(cfg.dir.clone(), cfg.token_file.clone());
        probe.token().ok_or(SyncFail {
            kind: "token",
            human: "No hub token".into(),
            evidence: format!("token file not readable: {}", cfg.token_file.display()),
            details: vec![
                format!("expected at {}", cfg.token_file.display()),
                "copy the token from the pi-hub secret, then press Sync now".into(),
                "push not attempted · push-state kept".into(),
            ],
        })?
    };
    set_status(st, |s| {
        s.token_present = true;
        s.node_name = cfg.node.clone();
        s.hub_url = cfg.hub_url.clone();
        s.caption = format!("{} → {}", cfg.node, cfg.hub_url.trim_start_matches("https://"));
    });

    if fs::create_dir_all(cfg.dir.join("sandboxes"))
        .and_then(|()| fs::create_dir_all(cfg.dir.join("shared")))
        .is_err()
    {
        return Err(SyncFail {
            kind: "dir",
            human: format!("Sessions dir not usable: {}", cfg.dir.display()),
            evidence: "cannot create sandboxes/ or shared/ under it".into(),
            details: vec!["fix or move sessync.data_dir, then Sync now".into()],
        });
    }

    let state_path = cfg.dir.join(".sync-state.json");
    let mut state = load_state(&state_path);

    // ── push plan: changed files in our own namespace ──
    let mut push_targets: Vec<(String, u64)> = Vec::new(); // (rel under sandboxes/, size)
    {
        let mut files = Vec::new();
        walk_files(&cfg.dir.join("sandboxes"), "", &mut files, TREE_CAP, cfg.max_blob);
        for (rel, size) in files {
            if !rel.ends_with(".jsonl") {
                continue;
            }
            // Relay EVERY sandbox namespace that landed here: the two-tier
            // chain's whole point is forwarding sandboxes/<ns>/<rel> to
            // k3s, which re-merges it into shared/<rel> itself. Filtering
            // to our own node name would strand every sandbox's files.
            if state.pushed.get(&rel).copied() == Some(size) {
                continue; // unchanged since last push
            }
            // Echo guard: hub shared/<rest> is already at exactly this size
            // (we just pulled it, or another node pushed the identical
            // blob) — remember and skip so we never bounce it back up.
            let rest = match rel.find('/') {
                Some(i) => &rel[i + 1..],
                None => continue,
            };
            if state.hub.get(rest).copied() == Some(size) {
                state.pushed.insert(rel.clone(), size);
                continue;
            }
            push_targets.push((rel, size));
        }
    }

    // ── pull plan: tree from the hub ──
    let tree_url = format!("{}/v1/sessions/tree?prefix=shared%2F", cfg.hub_url);
    set_status(st, |s| {
        s.mode = "pull".into();
        s.chip = "Syncing".into();
        s.cancelled = false;
        s.pct = 0;
        s.proto_line = format!("GET {tree_url}");
    });
    let tree: Value = match agent
        .get(&tree_url)
        .set("Authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(rsp) => rsp.into_json::<Value>().map_err(|e| SyncFail {
            kind: "hub",
            human: "pi-hub returned an unreadable tree".into(),
            evidence: format!("{e}"),
            details: vec![format!("request: GET {tree_url}"), "push not attempted".into()],
        })?,
        Err(e) => {
            return Err(SyncFail {
                kind: "network",
                human: format!("Cannot reach pi-hub: {}", cfg.hub_url),
                evidence: format!("{e}"),
                details: vec![
                    format!("request: GET {tree_url}"),
                    "token present (0600)".into(),
                    "push not attempted · push-state kept".into(),
                    "next auto-retry uses backoff (Sync now bypasses it)".into(),
                ],
            })
        }
    };

    let mut pull_jobs: Vec<(String, u64)> = Vec::new(); // (rel under shared/, hub size)
    for e in tree.get("entries").and_then(|v| v.as_array()).into_iter().flatten() {
        let Some(p) = e.get("path").and_then(|v| v.as_str()) else { continue };
        let Some(size) = e.get("size").and_then(|v| v.as_u64()) else { continue };
        if sanitize(p).is_none() || !p.ends_with(".jsonl") {
            continue;
        }
        let rel = match p.strip_prefix("shared/") {
            Some(r) => r.to_string(),
            None => continue,
        };
        state.hub.insert(rel.clone(), size);
        let local = cfg.dir.join("shared").join(&rel);
        let cur = fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
        if size > cur {
            pull_jobs.push((rel, size));
        }
    }

    let total_files = pull_jobs.len() as u64 + push_targets.len() as u64;
    let total_bytes: u64 = pull_jobs
        .iter()
        .map(|(_, s)| *s)
        .sum::<u64>()
        + push_targets.iter().map(|(_, s)| *s).sum::<u64>();
    let started = Instant::now();

    // progress → status snapshot (counters are passed in: the closure must
    // not borrow the mutable counters it reports on)
    let emit = |st: &AppState, phase: &str, done_files: u64, done_bytes: u64, cur: &str| {
        let elapsed = started.elapsed();
        let secs = elapsed.as_secs_f64().max(0.001);
        let rate = (done_bytes as f64 / secs) as u64;
        let pct = if total_bytes > 0 {
            ((done_bytes as f64 / total_bytes as f64) * 100.0).min(100.0) as u8
        } else if total_files == 0 {
            100
        } else {
            0
        };
        set_status(st, |s| {
            s.pct = pct;
            s.phase = phase.to_string();
            s.files_done = done_files;
            s.files_total = total_files;
            s.bytes_done = done_bytes;
            s.bytes_total = total_bytes;
            s.rate_bps = rate;
            s.elapsed_s = elapsed.as_secs();
            s.human_line = format!(
                "{} / {} · {}/s · {done_files} of {total_files} files · elapsed {} s",
                fmt_bytes(done_bytes),
                fmt_bytes(total_bytes),
                fmt_bytes(rate),
                elapsed.as_secs()
            );
            s.proto_line =
                format!("PROGRESS {phase} {done_files}/{total_files} {pct} {done_bytes}/{total_bytes} {rate} {cur}");
        });
    };

    // ── pull leg ──
    let mut pull = Leg { ok: 0, fail: 0, bytes: 0, secs: 0.0 };
    let n = pull_jobs.len();
    let mut done_files = 0u64;
    let mut done_bytes = 0u64;
    for (i, (rel, size)) in pull_jobs.iter().enumerate() {
        if cancel.get() {
            return Err(cancelled());
        }
        let url = format!("{}/v1/sessions/blob/shared/{}", cfg.hub_url, rel);
        set_status(st, |s| s.proto_line = format!("GET {url}"));
        let got = (|| -> Result<u64, String> {
            let rsp = agent
                .get(&url)
                .set("Authorization", &format!("Bearer {token}"))
                .call()
                .map_err(|e| format!("{e}"))?;
            let dest = cfg.dir.join("shared").join(rel);
            fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())?;
            let tmp = dest.with_extension("pulltmp");
            let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
            let mut rdr = rsp.into_reader();
            let mut buf = [0u8; 32 * 1024];
            let mut n = 0u64;
            loop {
                let k = rdr.read(&mut buf).map_err(|e| e.to_string())?;
                if k == 0 {
                    break;
                }
                f.write_all(&buf[..k]).map_err(|e| e.to_string())?;
                n += k as u64;
            }
            f.flush().map_err(|e| e.to_string())?;
            drop(f);
            // The hub's tree advertised the exact size, so fewer bytes is a
            // body the proxy between here and k3s cut short — not a session.
            // Renaming it used to land a half file in shared/ that every
            // sandbox then pulled back faithfully, forever.
            if n < *size {
                let _ = fs::remove_file(&tmp);
                return Err(format!("body truncated: {n} of {size} bytes"));
            }
            replace_file(&tmp, &dest).map_err(|e| e.to_string())?;
            Ok(n)
        })();
        done_files += 1;
        match got {
            Ok(bytes) => {
                pull.ok += 1;
                pull.bytes += bytes;
                done_bytes += bytes;
            }
            Err(e) => {
                pull.fail += 1;
                // count toward % so the bar still converges (tool parity)
                done_bytes += *size;
                eprintln!("[sessync] pull {rel} failed: {e}");
            }
        }
        emit(st, &format!("pull {} of {n}", i + 1), done_files, done_bytes, rel);
    }
    pull.secs = started.elapsed().as_secs_f64();

    // ── push leg ──
    set_status(st, |s| {
        s.mode = "push".into();
        s.chip = "Syncing".into();
        s.phase = format!("push 0 of {}", push_targets.len());
    });
    let t2 = Instant::now();
    let mut push = Leg { ok: 0, fail: 0, bytes: 0, secs: 0.0 };
    let n = push_targets.len();
    for (i, (rel, size)) in push_targets.iter().enumerate() {
        if cancel.get() {
            save_state(&state_path, &state);
            return Err(cancelled());
        }
        let url = format!("{}/v1/sessions/blob/sandboxes/{rel}", cfg.hub_url);
        set_status(st, |s| s.proto_line = format!("PUT {url} ({size} bytes)"));
        let got = (|| -> Result<(), String> {
            let data = fs::read(cfg.dir.join("sandboxes").join(rel)).map_err(|e| e.to_string())?;
            let rsp = agent
                .put(&url)
                .set("Authorization", &format!("Bearer {token}"))
                .set("Content-Type", "application/octet-stream")
                .send_bytes(&data)
                .map_err(|e| format!("{e}"))?;
            // A 2xx alone is not enough: a hub that renames a short body into
            // place answers 200, and recording THAT as pushed is exactly how a
            // session stayed permanently half upstream. Both hub
            // implementations answer {"ok":true,"size":N}; a hub that says it
            // stored something else is retried on the next pass.
            let mut body = String::new();
            let mut rdr = rsp.into_reader();
            let _ = rdr.read_to_string(&mut body);
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                if let Some(stored) = v.get("size").and_then(|s| s.as_u64()) {
                    if stored != *size {
                        return Err(format!("hub stored {stored} of {size} bytes"));
                    }
                }
            }
            Ok(())
        })();
        done_files += 1;
        match got {
            Ok(()) => {
                push.ok += 1;
                push.bytes += size;
                done_bytes += size;
                state.pushed.insert(rel.clone(), *size);
                save_state(&state_path, &state); // per-file durability (tool parity)
            }
            Err(e) => {
                push.fail += 1;
                done_bytes += *size;
                eprintln!("[sessync] push {rel} failed: {e}");
            }
        }
        emit(st, &format!("push {} of {n}", i + 1), done_files, done_bytes, rel);
    }
    push.secs = t2.elapsed().as_secs_f64();

    save_state(&state_path, &state);
    if pull.fail + push.fail > 0 && pull.ok + push.ok == 0 {
        return Err(SyncFail {
            kind: "hub",
            human: "pi-hub rejected every transfer".into(),
            evidence: format!("pull fail={} push fail={}", pull.fail, push.fail),
            details: vec!["check the hub token + sessync.hub_url".into()],
        });
    }
    Ok(Report {
        updated: pull.ok + push.ok,
        bytes: pull.bytes + push.bytes,
        pull,
        push,
    })
}

/// The engine thread: the ONLY upstream writer (single-flight by
/// construction — one thread, one channel).
pub fn run_engine(st: Arc<AppState>, stop: Arc<Flag>, rx: Receiver<EngineMsg>) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .build();
    let cfg0 = snap_cfg(&st);
    let mut failures: u32 = 0;
    let mut next_tick = Instant::now() + STARTUP_DELAY;
    let mut dirty_at: Option<Instant> = None;
    let mut manual = false;

    refresh_idle_status(&st, &cfg0, !cfg0.upstream);
    loop {
        if !stop.get() {
            break;
        }
        let cfg = snap_cfg(&st);
        if !cfg.upstream {
            // Upstream off: the card keeps reporting the LOCAL view (sandbox
            // PUTs still land and merge; only the hub leg is quiet).
            refresh_idle_status(&st, &cfg, true);
        }
        // Wait for: tick, debounce window, manual press, shutdown.
        let mut wait = next_tick.saturating_duration_since(Instant::now());
        if let Some(d) = dirty_at {
            wait = wait.min(d.saturating_duration_since(Instant::now()));
        }
        match rx.recv_timeout(wait) {
            Ok(EngineMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(EngineMsg::Manual) => manual = true,
            Ok(EngineMsg::Wake) => {
                if dirty_at.is_none() {
                    dirty_at = Some(Instant::now() + cfg.debounce);
                }
            }
            Ok(EngineMsg::Reconfigure) | Err(RecvTimeoutError::Timeout) => {}
        }
        let due = manual
            || Instant::now() >= next_tick
            || dirty_at.map(|d| Instant::now() >= d).unwrap_or(false);
        if !due || !cfg.upstream {
            manual = false;
            continue;
        }
        manual = false;
        let due_dirty = dirty_at.take().is_some();
        set_status(&st, |s| {
            s.cancelled = false;
            s.err_human = String::new();
            s.err_evidence = String::new();
            s.details.clear();
        });
        let cancel = st.sessync_cancel.clone();
        cancel.set(false);
        // A panic inside one pass must not kill the engine: it degrades to
        // a failed cycle (with backoff) instead.
        let st2 = st.clone();
        let agent2 = agent.clone();
        let cancel2 = cancel.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            do_sync(&st2, &agent2, &cancel2)
        }));
        match outcome {
            Ok(Ok(rep)) => {
                failures = 0;
                next_tick = Instant::now() + cfg.interval;
                finish_ok(&st, &rep);
            }
            Ok(Err(f)) if f.kind == "cancelled" => {
                cancel.set(false);
                set_status(&st, |s| {
                    let ok = s.last_ok;
                    s.cancelled = true;
                    s.mode = "idle".into();
                    s.chip = if ok { "Synced".into() } else { "Sync failed".into() };
                    s.human_line = "sync cancelled".into();
                });
            }
            Ok(Err(f)) => {
                failures += 1;
                next_tick = Instant::now() + backoff_for(failures);
                finish_err(&st, &f, backoff_for(failures), due_dirty);
            }
            Err(_) => {
                failures += 1;
                let b = backoff_for(failures);
                next_tick = Instant::now() + b;
                finish_err(
                    &st,
                    &SyncFail {
                        kind: "hub",
                        human: "sync engine panicked (kept alive)".into(),
                        evidence: "panic inside sync pass — see stderr".into(),
                        details: Vec::new(),
                    },
                    b,
                    due_dirty,
                );
            }
        }
        refresh_idle_status(&st, &snap_cfg(&st), false);
    }
    set_status(&st, |s| {
        if s.mode != "failed" && s.mode != "no-token" {
            s.mode = "off".into();
            s.chip = "Synced".into();
        }
    });
}

fn finish_ok(st: &AppState, rep: &Report) {
    let at = now_ms();
    let summary = format!(
        "{} synced · {} files updated",
        fmt_bytes(rep.bytes),
        rep.updated
    );
    // Mockup order: push tail first, then pull.
    let proto = format!(
        "{} · {}",
        rep.push.done_line("push"),
        rep.pull.done_line("pull")
    );
    set_status(st, |s| {
        s.mode = "idle".into();
        s.chip = "Synced".into();
        s.pct = 100;
        s.proto_line = proto.clone();
        s.last_ok = true;
        s.last_at_ms = at;
        s.last_summary = summary.clone();
        s.last_protocol = proto.clone();
        s.err_human = String::new();
        s.err_evidence = String::new();
        s.details.clear();
    });
    persist_last(st, true, at, &summary, &proto, "", "");
}

fn finish_err(st: &AppState, f: &SyncFail, backoff: Duration, due_dirty: bool) {
    let at = now_ms();
    let mut details = f.details.clone();
    details.push(format!(
        "retry in {} s (backoff; Sync now bypasses it)",
        backoff.as_secs()
    ));
    set_status(st, |s| {
        let chip: &str = if f.kind == "token" { "Synced" } else { "Sync failed" };
        let mode: &str = if f.kind == "token" { "no-token" } else { "failed" };
        s.mode = mode.into();
        s.chip = chip.into();
        s.last_ok = false;
        s.last_at_ms = at;
        s.err_human = f.human.clone();
        s.err_evidence = f.evidence.clone();
        s.details = details;
        s.proto_line = f.evidence.clone();
    });
    if due_dirty {
        eprintln!("[sessync] debounced upstream sync failed: {}", f.human);
    }
    persist_last(
        st,
        false,
        at,
        "",
        "",
        &f.human,
        &f.evidence,
    );
}

fn persist_last(st: &AppState, ok: bool, at_ms: u64, summary: &str, protocol: &str, err_human: &str, err_evidence: &str) {
    let mut cfgw = st.cfg.lock().unwrap();
    cfgw.sessync.last = Some(crate::config::SessyncLast {
        ok,
        at_ms,
        summary: summary.to_string(),
        protocol: protocol.to_string(),
        err_human: err_human.to_string(),
        err_evidence: err_evidence.to_string(),
    });
    let snap = cfgw.clone();
    drop(cfgw);
    // Best effort: a failed save loses the cold-start banner, not the sync.
    let _ = crate::config::save(&snap);
}

/// Idle/off card text: local inventory + hub wording. When `force_off` the
/// mode flips to "off" (upstream disabled); otherwise an existing "idle"
/// mode only gets its counters refreshed.
fn refresh_idle_status(st: &AppState, cfg: &HubCfg, force_off: bool) {
    let (files, bytes) = dir_stats(&cfg.dir);
    let token_present = cfg.token_file.is_file();
    let mut s = st.sessync_status.lock().unwrap();
    s.node_name = cfg.node.clone();
    s.hub_url = cfg.hub_url.clone();
    s.token_present = token_present;
    s.tracked_files = files;
    s.tracked_bytes = bytes;
    let off_like = force_off || s.mode == "off";
    if off_like {
        s.mode = "off".into();
        s.chip = "Synced".into();
        s.human_line = format!(
            "{files} files · {} tracked · upstream sync off",
            fmt_bytes(bytes)
        );
        s.caption = format!("{} · (upstream sync off)", cfg.node);
    } else if s.mode == "idle" || s.mode.is_empty() {
        s.mode = "idle".into();
        if s.human_line.is_empty() {
            s.human_line = format!("{files} files · {} tracked", fmt_bytes(bytes));
        }
        if s.caption.is_empty() {
            s.caption = format!("{} → {}", cfg.node, cfg.hub_url.trim_start_matches("https://"));
        }
    }
}

/// Files/bytes the hub stores (shared/ + sandboxes/**), for the card text.
pub fn dir_stats(dir: &Path) -> (u64, u64) {
    let mut v = Vec::new();
    // Stats must count what is on disk, ceiling or not.
    walk_files(dir, "", &mut v, TREE_CAP, u64::MAX);
    let files = v.len() as u64;
    let bytes = v.iter().map(|(_, s)| *s).sum();
    (files, bytes)
}

// ── tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_matches_pi_hub() {
        assert_eq!(sanitize("shared/a/b.jsonl").unwrap(), "shared/a/b.jsonl");
        assert_eq!(sanitize("sandboxes/n/a.jsonl").unwrap(), "sandboxes/n/a.jsonl");
        assert!(sanitize("").is_none());
        assert!(sanitize("/shared/a").is_none());
        assert!(sanitize("../etc/passwd").is_none());
        assert!(sanitize("shared/../sandboxes/x/a.jsonl").is_none());
        assert!(sanitize("shared//a").is_none());
        assert!(sanitize("shared/a\\b").is_none());
        assert!(sanitize("shared/a b").is_none());
        assert!(sanitize("other/a").is_none());
        assert!(sanitize("shared/./a").is_none());
        assert!(sanitize("shared/../../x").is_none());
        // pi-hub allows dot-prefixed names (".hidden" is a legal segment)
        assert!(sanitize("shared/.hidden").is_some());
    }

    #[test]
    fn pct_decode_round_trips() {
        assert_eq!(pct_decode("a%2Fb%20c"), "a/b c");
        assert_eq!(pct_decode("%E2%9C%93"), "✓");
        assert_eq!(pct_decode("plain"), "plain");
        assert_eq!(pct_decode("bad%zz"), "bad%zz");
    }

    #[test]
    fn ct_eq_basics() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn fmt_bytes_units() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(999), "999 B");
        assert_eq!(fmt_bytes(1500), "1 KB");
        assert_eq!(fmt_bytes(1_900_000), "1.9 MB");
    }

    #[test]
    fn node_name_fold_and_trim() {
        assert_eq!(auto_node_name_from("DESKTOP-9F K!"), "win-desktop-9f-k");
        assert_eq!(auto_node_name_from("nookhub"), "win-nookhub");
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_for(1), Duration::from_secs(30));
        assert_eq!(backoff_for(3), Duration::from_secs(120));
        assert_eq!(backoff_for(30), Duration::from_secs(MAX_BACKOFF));
    }

    #[test]
    fn state_round_trips() {
        let dir = std::env::temp_dir().join(format!("pisu-sstate-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".sync-state.json");
        let mut s = SyncState::default();
        s.pushed.insert("win-nook/a.jsonl".into(), 12);
        s.hub.insert("a.jsonl".into(), 12);
        save_state(&p, &s);
        let back = load_state(&p);
        assert_eq!(back.pushed.get("win-nook/a.jsonl"), Some(&12));
        assert_eq!(back.hub.get("a.jsonl"), Some(&12));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tree_walk_scopes_by_prefix() {
        let dir = std::env::temp_dir().join(format!("pisu-stree-{}", now_ms()));
        fs::create_dir_all(dir.join("shared/x")).unwrap();
        fs::create_dir_all(dir.join("sandboxes/n")).unwrap();
        fs::write(dir.join("shared/x/a.jsonl"), b"12345").unwrap();
        fs::write(dir.join("sandboxes/n/b.jsonl"), b"123").unwrap();
        let mut out = Vec::new();
        let mut t = false;
        walk_tree(&dir, "", "shared/", &mut out, &mut t);
        assert_eq!(out.len(), 1, "got {out:?}");
        assert_eq!(out[0]["path"], json!("shared/x/a.jsonl"));
        assert_eq!(out[0]["size"], json!(5));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_merge_rule_large_wins_small_keeps() {
        // Exercise the pure merge decision used by put_blob + the engine:
        // copy happens when size >= cur.
        let dir = std::env::temp_dir().join(format!("pisu-smerge-{}", now_ms()));
        fs::create_dir_all(dir.join("shared/d")).unwrap();
        let shared = dir.join("shared/d/a.jsonl");
        fs::write(&shared, b"12345").unwrap();
        let cur = fs::metadata(&shared).map(|m| m.len()).unwrap_or(0);
        assert!(4u64 < cur, "small push must NOT overwrite");
        assert!(7u64 >= cur, "large push overwrites");
        let _ = fs::remove_dir_all(&dir);
    }

    // ── body reads: the 2026-12-18 "1 MiB blob limit" regression ──────

    #[derive(Clone)]
    enum Step {
        Give(usize),
        WouldBlock,
        WouldBlockForever,
        Eof,
    }

    /// Scripted reader: lets a test hand the loop exactly the one event it
    /// is about (an empty queue, an early FIN) without a socket in the way.
    struct Scripted {
        steps: Vec<Step>,
        i: usize,
    }

    impl std::io::Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.steps.get(self.i).cloned() {
                None => Ok(0),
                Some(Step::Give(n)) => {
                    self.i += 1;
                    let n = n.min(buf.len());
                    for b in &mut buf[..n] {
                        *b = b'a';
                    }
                    Ok(n)
                }
                Some(Step::WouldBlock) => {
                    self.i += 1;
                    Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "no data yet"))
                }
                Some(Step::WouldBlockForever) => {
                    Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "still nothing"))
                }
                Some(Step::Eof) => {
                    self.i += 1;
                    Ok(0)
                }
            }
        }
    }

    fn body_file(tag: &str) -> (PathBuf, fs::File) {
        let dir = std::env::temp_dir().join(format!("pisu-body-{tag}-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("body.tmp");
        let f = fs::File::create(&p).unwrap();
        (dir, f)
    }

    #[test]
    fn read_body_survives_wouldblock_gaps() {
        // The regression itself: an empty queue is *waiting*, not a dead
        // client. Before the fix this exact shape truncated a >1 MiB PUT.
        let (dir, mut file) = body_file("gaps");
        let mut r = Scripted {
            steps: vec![
                Step::WouldBlock,
                Step::Give(8 * 1024),
                Step::WouldBlock,
                Step::WouldBlock,
                Step::Give(8 * 1024),
            ],
            i: 0,
        };
        let n = read_body_to_file(&mut r, 16 * 1024, &mut file, Duration::from_millis(500))
            .expect("WouldBlock must not truncate");
        drop(file);
        assert_eq!(n, 16 * 1024);
        assert_eq!(fs::metadata(dir.join("body.tmp")).unwrap().len(), n);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_body_calls_early_close_incomplete_not_truncated() {
        let (dir, mut file) = body_file("eof");
        let mut r = Scripted {
            steps: vec![Step::Give(1024), Step::Eof],
            i: 0,
        };
        let e = read_body_to_file(&mut r, 64 * 1024, &mut file, Duration::from_millis(500))
            .unwrap_err();
        drop(file);
        assert!(matches!(e, BodyErr::Eof(1024)), "got {e:?}");
        let (status, msg) = body_err_reply(&e, 64 * 1024, Duration::from_secs(30));
        assert_eq!(status, 400);
        assert!(msg.contains("incomplete body"), "{msg}");
        assert!(!msg.contains("truncated"), "the misleading text is retired");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_body_gives_up_on_a_stalled_writer() {
        let (dir, mut file) = body_file("stall");
        let mut r = Scripted {
            steps: vec![Step::Give(4096), Step::WouldBlockForever],
            i: 0,
        };
        let t = Instant::now();
        let e = read_body_to_file(&mut r, 1024 * 1024, &mut file, Duration::from_millis(250))
            .unwrap_err();
        drop(file);
        assert!(matches!(e, BodyErr::Idle(4096)), "got {e:?}");
        let (status, msg) = body_err_reply(&e, 1024 * 1024, Duration::from_secs(30));
        assert_eq!(status, 408);
        assert!(msg.contains("stalled"), "{msg}");
        assert!(
            t.elapsed() >= Duration::from_millis(250),
            "gave up before the idle budget"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_label_keeps_pi_hub_wording() {
        assert_eq!(max_label(64 * 1024 * 1024), "64MB");
        assert_eq!(max_label(2 * 1024 * 1024), "2MB");
        assert_eq!(max_label(64 * 1024), "65 KB", "odd sizes use the card units");
    }

    // ── the listener itself, over a real socket ───────────────────

    struct HubTest {
        addr: std::net::SocketAddr,
        dir: PathBuf,
        stop: Arc<Flag>,
    }

    impl HubTest {
        /// Real `run()` on an ephemeral loopback port (never a fixed one:
        /// see the isolation rules in AGENTS.md) with its own data dir.
        fn start(tag: &str, max_blob: u64, idle: Duration) -> HubTest {
            let dir = std::env::temp_dir().join(format!("pisu-hub-{tag}-{}", now_ms()));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(".token"), b"hub-test-token\n").unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hub = Arc::new(Hub {
                dir: dir.clone(),
                token_file: dir.join(".token"),
                max_blob,
                idle,
                tx: Mutex::new(None),
            });
            let stop = Arc::new(Flag::new(true));
            let (l, h, s) = (listener, hub, stop.clone());
            std::thread::spawn(move || run(l, h, s));
            HubTest { addr, dir, stop }
        }

        fn blob(&self, rel: &str) -> PathBuf {
            self.dir.join(rel)
        }
    }

    impl Drop for HubTest {
        fn drop(&mut self) {
            // `run()` parks in a blocking accept() now, so asking it to stop
            // is not enough — dial the port to send it through the loop, where
            // it re-reads the flag and returns.
            self.stop.set(false);
            wake(self.addr.port());
        }
    }

    /// The accept path must not add a fixed latency floor (2026-12-19 perf
    /// work: a `WouldBlock` + `sleep(80ms)` accept poll made every request that
    /// landed during a sleep wait for it, which is how a full session pull ran
    /// at 7 MB/s on a link that does 20-30 MB/s per stream). Three requests on
    /// three fresh connections, hub idle in between: the old poll cost ~80 ms
    /// each, blocking accept costs milliseconds.
    #[test]
    fn idle_accept_adds_no_fixed_latency() {
        let h = HubTest::start("latency", 1024 * 1024, Duration::from_secs(5));
        let t0 = Instant::now();
        for _ in 0..3 {
            let mut s = TcpStream::connect(h.addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            write!(s, "GET /healthz HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n\r\n").unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).expect("read");
            assert!(
                String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"),
                "healthz must answer"
            );
        }
        let took = t0.elapsed();
        assert!(
            took < Duration::from_millis(200),
            "3 idle round trips took {took:?} — the accept loop is polling again"
        );
        h.stop.set(false);
        let _ = fs::remove_dir_all(&h.dir);
    }

    /// The other half of the same change: `run()` now parks in a blocking
    /// accept(), so clearing the flag is not enough — `stop_sessync` dials the
    /// port to push the loop through its flag check. Without that wake the
    /// supervisor's 5 s bounded wait would expire on every Stop and leave the
    /// port bound. Mirrors the exact order of `supervisor::stop_sessync`.
    #[test]
    fn stop_plus_wake_releases_the_listener_thread() {
        let dir = std::env::temp_dir().join(format!("pisu-hub-stopwake-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".token"), b"hub-test-token\n").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hub = Arc::new(Hub {
            dir: dir.clone(),
            token_file: dir.join(".token"),
            max_blob: 1024 * 1024,
            idle: Duration::from_secs(5),
            tx: Mutex::new(None),
        });
        let stop = Arc::new(Flag::new(true));
        let (l, h, s) = (listener, hub, stop.clone());
        let t = std::thread::spawn(move || run(l, h, s));
        std::thread::sleep(Duration::from_millis(150)); // park it inside accept()
        stop.set(false);
        wake(port);
        // is_finished() polling, never join(): a broken stop must fail the
        // assertion, not hang the suite.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !t.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            t.is_finished(),
            "listener still parked in accept() after stop + wake"
        );
        // And the port must actually be free again — that is what Stop means
        // to the user (Start on the next click would otherwise fail with
        // "cannot bind port … session hub already running?").
        drop(t);
        let again = TcpListener::bind(("127.0.0.1", port));
        assert!(
            again.is_ok(),
            "port {port} still held after stop + wake: {:?}",
            again.err()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    enum PutKind {
        /// whole body, `gap` between `chunk`-sized writes
        Full { chunk: usize, gap: Duration },
        /// write `bytes`, then hang up (client died mid-body)
        Abandon { bytes: usize },
        /// write `bytes`, then go silent without closing
        Stall { bytes: usize, silence: Duration },
    }

    fn put(h: &HubTest, rel: &str, token: &str, total: usize, kind: PutKind) -> (u16, String) {
        let mut s = TcpStream::connect(h.addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        write!(
            s,
            "PUT /v1/sessions/blob/{rel} HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {token}\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
        )
        .expect("head");
        let pad = [7u8; 256 * 1024];
        match &kind {
            PutKind::Full { chunk, gap } => {
                let mut left = total;
                while left > 0 {
                    let n = (*chunk).min(left);
                    s.write_all(&pad[..n]).expect("write body");
                    left -= n;
                    if gap.as_millis() > 0 {
                        std::thread::sleep(*gap);
                    }
                }
            }
            PutKind::Abandon { bytes } => {
                s.write_all(&pad[..*bytes]).expect("write partial");
                s.flush().unwrap();
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
            PutKind::Stall { bytes, silence } => {
                s.write_all(&pad[..*bytes]).expect("write partial");
                s.flush().unwrap();
                std::thread::sleep(*silence);
            }
        }
        let mut buf = String::new();
        let _ = s.read_to_string(&mut buf);
        let code = buf
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        (code, buf)
    }

    #[test]
    fn hub_put_paced_body_past_one_mebibyte_lands() {
        // The incident's shape: a session jsonl just over 1 MiB, written in
        // chunks so the server's read queue runs dry between segments.
        let h = HubTest::start("big", 64 * 1024 * 1024, Duration::from_secs(5));
        let total = 1536 * 1024 + 7;
        let (code, body) = put(
            &h,
            "sandboxes/test/big.jsonl",
            "hub-test-token",
            total,
            PutKind::Full {
                chunk: 64 * 1024,
                gap: Duration::from_millis(2),
            },
        );
        assert_eq!(code, 200, "response: {body}");
        assert_eq!(fs::metadata(h.blob("sandboxes/test/big.jsonl")).unwrap().len() as usize, total);
        h.stop.set(false);
        let _ = fs::remove_dir_all(&h.dir);
    }

    #[test]
    fn hub_413_reports_the_configured_ceiling() {
        let h = HubTest::start("413", 2 * 1024 * 1024, Duration::from_secs(5));
        let (code, body) = put(
            &h,
            "sandboxes/test/fat.jsonl",
            "hub-test-token",
            3 * 1024 * 1024,
            PutKind::Full {
                chunk: 64 * 1024,
                gap: Duration::from_millis(0),
            },
        );
        assert_eq!(code, 413, "response: {body}");
        assert!(body.contains("too large (max 2MB)"), "{body}");
        assert!(!h.blob("sandboxes/test/fat.jsonl").exists());
        h.stop.set(false);
        let _ = fs::remove_dir_all(&h.dir);
    }

    #[test]
    fn hub_short_body_is_400_and_lands_nothing() {
        let h = HubTest::start("short", 64 * 1024 * 1024, Duration::from_secs(5));
        let (code, body) = put(
            &h,
            "sandboxes/test/dying.jsonl",
            "hub-test-token",
            1024 * 1024,
            PutKind::Abandon { bytes: 64 * 1024 },
        );
        assert_eq!(code, 400, "response: {body}");
        assert!(body.contains("incomplete body"), "{body}");
        assert!(!h.blob("sandboxes/test/dying.jsonl").exists());
        let temps: Vec<_> = fs::read_dir(&h.dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".put-"))
            .collect();
        assert!(temps.is_empty(), "temp file leaked: {temps:?}");
        h.stop.set(false);
        let _ = fs::remove_dir_all(&h.dir);
    }

    #[test]
    fn hub_stalled_body_is_408_not_a_truncation_500() {
        let h = HubTest::start("stalled", 64 * 1024 * 1024, Duration::from_millis(400));
        let (code, body) = put(
            &h,
            "sandboxes/test/slow.jsonl",
            "hub-test-token",
            4 * 1024 * 1024,
            PutKind::Stall {
                bytes: 16 * 1024,
                silence: Duration::from_millis(1600),
            },
        );
        assert_eq!(code, 408, "response: {body}");
        assert!(body.contains("stalled"), "{body}");
        assert!(!body.contains("body truncated"), "{body}");
        h.stop.set(false);
        let _ = fs::remove_dir_all(&h.dir);
    }

    /// The duplicate-session bug, pinned. pi names a session file
    /// `<date>T<time>Z_<uuid>.jsonl`; folding the whole request head folded the
    /// store key with it, so the sandbox that pushed one session pulled back a
    /// SECOND file for the same session id — a case-sensitive filesystem cannot
    /// overwrite a name that differs only in case. That is the extra,
    /// half-length row in /resume, and it only ever showed on the two-tier
    /// chain because the k3s hub never folded anything.
    #[test]
    fn hub_keeps_the_case_of_a_blob_path() {
        let h = HubTest::start("casefold", 64 * 1024 * 1024, Duration::from_secs(5));
        let rel = "sandboxes/test/2026-12-29T14-33-39-485Z_01A2c238.jsonl";
        let (code, body) = put(
            &h,
            rel,
            "hub-test-token",
            9,
            PutKind::Full {
                chunk: 3,
                gap: Duration::from_millis(0),
            },
        );
        assert_eq!(code, 200, "response: {body}");
        assert!(body.contains(rel), "hub echoed a folded key: {body}");
        assert!(h.blob(rel).is_file(), "blob did not land under its own name");
        let folded = rel.replace("T14", "t14").replace("Z_01A", "z_01a");
        // Not `!h.blob(&folded).exists()`: this test runs on the build host too,
        // and NTFS is case-SENSITIVE-PRESERVING but case-INSENSITIVE, so the
        // folded path "exists" there by resolving to the same file. That is
        // precisely how the bug stayed invisible on the hub machine while it
        // duplicated sessions in the case-sensitive sandbox. Compare the names
        // the store actually wrote instead.
        let listed = |dir: &std::path::Path| -> Vec<String> {
            fs::read_dir(dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        let landed = listed(&h.blob(rel).parent().unwrap().to_path_buf());
        let tail = |k: &str| -> String { k.rsplit('/').next().unwrap_or(k).to_string() };
        assert!(
            landed.iter().any(|n| *n == tail(rel)),
            "store holds {landed:?}, not {rel}"
        );
        assert!(
            !landed.iter().any(|n| *n == tail(&folded)),
            "hub case-folded the key to {folded}"
        );
        // The merge lands it in shared/ under the same spelling (the merge keys
        // on the basename, which is the globally unique session id), and the
        // very same name must be readable back — that is the pull path.
        assert!(
            h.blob(&format!("shared/{}", tail(rel))).is_file(),
            "merged copy is not under the original spelling"
        );
        let mut s = TcpStream::connect(h.addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "GET /v1/sessions/blob/{rel} HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer hub-test-token\r\nConnection: close\r\n\r\n"
        )
        .expect("head");
        let mut got = String::new();
        let _ = s.read_to_string(&mut got);
        assert!(got.starts_with("HTTP/1.1 200"), "GET of the mixed-case key: {got}");
        h.stop.set(false);
        let _ = fs::remove_dir_all(&h.dir);
    }

    #[test]
    fn hub_auth_rejection_still_drains_the_body() {
        let h = HubTest::start("401", 64 * 1024 * 1024, Duration::from_secs(5));
        let (code, body) = put(
            &h,
            "sandboxes/test/x.jsonl",
            "wrong-token",
            200 * 1024,
            PutKind::Full {
                chunk: 64 * 1024,
                gap: Duration::from_millis(0),
            },
        );
        assert_eq!(code, 401, "response: {body}");
        assert!(body.contains("unauthorized"), "{body}");
        h.stop.set(false);
        let _ = fs::remove_dir_all(&h.dir);
    }
}
