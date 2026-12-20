//! Process helpers: command execution with the sbx env fixes, plus a
//! global registry of live child processes so app exit can reap them (a hung
//! `sbx exec` child would otherwise outlive the UI).
//!
//! Two execution shapes live here:
//!   * [`run_cmd`]  — collect-then-return, optional wall-clock timeout.
//!   * [`run_stream`] — line/frame streaming, NO wall-clock timeout, killed
//!     through a [`Flag`] the caller owns. Recreate uses this one: an image
//!     pull legitimately runs for many minutes and the UI must show layer
//!     progress while it happens, so "give up after N ms" is the wrong
//!     model there — the user's Stop button is the escape hatch.

use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{mpsc, Mutex, OnceLock};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// Exit-code sentinel we surface on timeout (no system meaning).
pub const TIMEOUT_ERR: &str = "timed out";

/// Frames kept for the diagnostics tail (per stream run).
pub const TAIL_LINES: usize = 400;
/// Longest single frame kept (progress bars can repeat a long prefix).
pub const TAIL_LINE_MAX: usize = 500;

/// CREATE_NO_WINDOW: keep release-build console hosts from flashing.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn children() -> &'static Mutex<Vec<u32>> {
    static REG: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Vec::new()))
}

/// NO_PROXY injected into every child unless the parent already sets it.
/// configure_no_proxy() replaces the default at startup from config.json.
static NO_PROXY: OnceLock<String> = OnceLock::new();

/// Derive the child NO_PROXY list from the configured kit repo: the registry
/// host plus its parent domain (`.byte.art` style suffix keeps cert/auth
/// endpoints off the corporate proxy).
pub fn configure_no_proxy(repo: &str) {
    let host = repo.split('/').next().unwrap_or(repo);
    let parent = host
        .split_once('.')
        .map(|(_, rest)| format!(",.{rest}"))
        .unwrap_or_default();
    // Merge with anything the launching shell already set (never drop it).
    let mut value = format!("localhost,127.0.0.1,127.0.0.1:*,{host}{parent}");
    if let Some(pre) = std::env::var("NO_PROXY").ok().filter(|s| !s.is_empty()) {
        value = format!("{pre},{value}");
    }
    let _ = NO_PROXY.set(value.clone());
    // Also exempt the registry from THIS process's proxy env: ureq honours
    // HTTPS_PROXY/NO_PROXY, and the app is often launched from a proxied
    // shell — zot traffic must stay direct (corporate proxy returns 500).
    std::env::set_var("NO_PROXY", &value);
    std::env::set_var("no_proxy", &value);
}

fn no_proxy() -> &'static str {
    NO_PROXY.get_or_init(|| "localhost,127.0.0.1,127.0.0.1:*,zot.byte.art,.byte.art".into())
}

fn register(pid: u32) {
    if let Ok(mut v) = children().lock() {
        v.push(pid);
    }
}

/// Child exited on its own — drop it from the reap registry. Without this
/// the list grows for every poll cycle (prober/poller/notify each spawn one,
/// thousands per day) and the exit-time kill_all_children serializes a
/// taskkill per stale pid: tray Exit appeared to hang for minutes.
fn deregister(pid: u32) {
    if let Ok(mut v) = children().lock() {
        v.retain(|p| *p != pid);
    }
}

/// Hard-stop one child process tree by pid (never by image name — the live
/// supervisor and its fork share executable names, and `taskkill /IM` would
/// reach the agent's own sandbox tooling).
pub fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

/// Kill every registered child that is still running (called on app exit).
pub fn kill_all_children() {
    let Ok(mut v) = children().lock() else { return };
    for pid in v.drain(..) {
        // taskkill by pid; /T takes down any process tree sbx may have spawned.
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
}

/// Run `cmd args…` to completion.
///
/// `timeout_ms == 0` means **no wall-clock limit** — only use that on paths
/// the user can cancel (see [`run_stream`] for the streaming shape).
///
/// - `stdin` is piped (one-shot write then closed).
/// - Env: NO_PROXY gets the localhost + configured registry host entries
///   (see configure_no_proxy) unless already set — the corporate proxy
///   otherwise cuts sbx/zot traffic (pi-build README hardens this same fix).
/// - The child pid is registered for exit-time reaping.
pub fn run_cmd(
    program: &str,
    args: &[String],
    stdin: Option<&[u8]>,
    timeout_ms: u64,
) -> Result<Output, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if std::env::var("NO_PROXY").is_err() {
        cmd.env("NO_PROXY", no_proxy());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let pid = child.id();
    register(pid);

    if let Some(data) = stdin {
        if let Some(mut si) = child.stdin.take() {
            // A closed pipe means the child died early; wait() below reports it.
            let _ = si.write_all(data);
            let _ = si.flush();
        }
    }

    // Drain pipes on reader threads (a big stdout never deadlocks the child)
    // while the caller polls try_wait() — keeping the Child here is what
    // makes the timeout kill possible.
    let (tx, rx) = mpsc::channel::<(u8, Vec<u8>)>();
    if let Some(mut so) = child.stdout.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = so.read_to_end(&mut buf);
            let _ = tx.send((0, buf));
        });
    }
    if let Some(mut se) = child.stderr.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = se.read_to_end(&mut buf);
            let _ = tx.send((1, buf));
        });
    }
    drop(tx);

    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if timeout_ms > 0 && start.elapsed().as_millis() as u64 > timeout_ms {
                    let _ = child.kill();
                    let _ = child.wait();
                    deregister(pid);
                    return Err(format!("{program} {TIMEOUT_ERR} after {timeout_ms} ms"));
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            Err(e) => return Err(format!("cannot wait for {program}: {e}")),
        }
    };
    // Reaped on its own: nothing left to kill at app exit.
    deregister(pid);
    // Readers end as soon as the process dies; 5 s is generous headroom.
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    while let Ok((which, buf)) = rx.recv_timeout(std::time::Duration::from_secs(5)) {
        if which == 0 {
            stdout = buf;
        } else {
            stderr = buf;
        }
    }
    let out = Output {
        status,
        stdout,
        stderr,
    };
    if out.status.success() {
        Ok(out)
    } else {
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if msg.is_empty() {
            msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        Err(format!(
            "{program} exited with {}{}",
            out.status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            if msg.is_empty() {
                String::new()
            } else {
                format!(": {msg}")
            }
        ))
    }
}

/// What [`run_stream`] reports once the child is gone (or was cancelled).
pub struct Streamed {
    /// Child exit code, `None` when cancelled / killed by signal.
    pub code: Option<i32>,
    /// True when the caller's cancel flag stopped the run.
    pub cancelled: bool,
    /// True when the child exited 0 and was not cancelled.
    pub ok: bool,
    /// Combined stdout+stderr frames, ANSI-stripped, capped at [`TAIL_LINES`].
    pub tail: Vec<String>,
}

/// Pump one pipe into `tx`, splitting on CR *or* LF.
///
/// Progress UIs need the CR split: docker/sbx repaint a layer line in place
/// with `\r` and only emit `\n` when that layer is finished, so a
/// `BufRead::lines()` reader would show nothing until the whole pull ended.
fn pump_pipe<R: Read + Send + 'static>(mut r: R, tx: Sender<(u8, String)>, which: u8) {
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                while let Some(i) = pending.iter().position(|b| *b == b'\r' || *b == b'\n') {
                    let frame: Vec<u8> = pending.drain(..=i).collect();
                    let text = String::from_utf8_lossy(&frame[..frame.len() - 1]).to_string();
                    if !text.trim().is_empty() {
                        if tx.send((which, text)).is_err() {
                            return;
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
    let rest = String::from_utf8_lossy(&pending).to_string();
    if !rest.trim().is_empty() {
        let _ = tx.send((which, rest));
    }
}

/// Run `program args…` streaming frames as they appear, with **no wall-clock
/// limit**. `cancel` (when given) is polled between frames and while idle; a
/// set flag kills the whole child tree with [`kill_tree`] (pid-scoped).
///
/// `on_line` runs on the calling thread for every CR/LF-delimited frame after
/// [`clean_text`]; keep it cheap (memory writes, no IPC).
pub fn run_stream(
    program: &str,
    args: &[String],
    stdin: Option<&[u8]>,
    cancel: Option<&Flag>,
    on_line: &mut dyn FnMut(&str),
) -> Result<Streamed, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if std::env::var("NO_PROXY").is_err() {
        cmd.env("NO_PROXY", no_proxy());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let pid = child.id();
    register(pid);

    if let Some(data) = stdin {
        if let Some(mut si) = child.stdin.take() {
            let _ = si.write_all(data);
            let _ = si.flush();
        }
    }
    // Dropping our stdin handle closes the pipe (children that `cat` it
    // would otherwise wait forever).
    drop(child.stdin.take());

    let (tx, rx) = mpsc::channel::<(u8, String)>();
    if let Some(so) = child.stdout.take() {
        let tx = tx.clone();
        std::thread::spawn(move || pump_pipe(so, tx, 0));
    }
    if let Some(se) = child.stderr.take() {
        let tx = tx.clone();
        std::thread::spawn(move || pump_pipe(se, tx, 1));
    }
    drop(tx);

    let mut tail: Vec<String> = Vec::new();
    let mut push = |text: String| {
        let clean = clean_text(&text);
        let clean: String = clean.chars().take(TAIL_LINE_MAX).collect();
        if clean.trim().is_empty() {
            return;
        }
        if tail.len() >= TAIL_LINES {
            tail.remove(0);
        }
        tail.push(clean.clone());
        on_line(&clean);
    };

    let mut cancelled = false;
    let mut code: Option<i32> = None;
    loop {
        if let Some(f) = cancel {
            if f.get() {
                cancelled = true;
                break;
            }
        }
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok((_which, text)) => push(text),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Idle: is the child still alive? Reap it as soon as the
                // pumps closed their halves (EOF) — no wall-clock ceiling.
                if let Ok(Some(st)) = child.try_wait() {
                    code = st.code();
                    // Drain anything still queued behind the exit.
                    while let Ok((_w, t)) = rx.try_recv() {
                        push(t);
                    }
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Both readers gone: the child is done (or never had pipes).
                match child.wait() {
                    Ok(st) => code = st.code(),
                    Err(e) => {
                        deregister(pid);
                        return Err(format!("cannot wait for {program}: {e}"));
                    }
                };
                break;
            }
        }
    }

    if cancelled {
        kill_tree(pid);
        let _ = child.wait();
    } else if code.is_none() {
        // Frames stopped but try_wait never reported (rare race): block once.
        if let Ok(st) = child.wait() {
            code = st.code();
        }
    }
    deregister(pid);
    let ok = !cancelled && code == Some(0);
    Ok(Streamed {
        code,
        cancelled,
        ok,
        tail,
    })
}

/// Convenience: run + capture stdout as UTF-8 string.
pub fn run_out(program: &str, args: &[String], timeout_ms: u64) -> Result<String, String> {
    run_cmd(program, args, None, timeout_ms).map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// sbx wrapper: `sbx <args>` with the caller's timeout (0 = unlimited).
pub fn sbx(args: &[&str], timeout_ms: u64) -> Result<String, String> {
    run_out(
        "sbx",
        &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        timeout_ms,
    )
}

/// Streaming sbx run: frames as they are printed, no wall-clock limit,
/// abortable through `cancel` (the Recreate Stop button).
pub fn sbx_stream(
    args: &[&str],
    cancel: Option<&Flag>,
    on_line: &mut dyn FnMut(&str),
) -> Result<Streamed, String> {
    run_stream(
        "sbx",
        &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        None,
        cancel,
        on_line,
    )
}

/// `sbx exec` with token data on stdin (tokens never travel via argv).
pub fn sbx_exec_stdin(
    sandbox: &str,
    shell_cmd: &str,
    data: &[u8],
    timeout_ms: u64,
) -> Result<String, String> {
    let args: Vec<String> = ["exec", sandbox, "--", "sh", "-c", shell_cmd]
        .iter()
        .map(|s| s.to_string())
        .collect();
    run_cmd("sbx", &args, Some(data), timeout_ms)
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Seconds since the Unix epoch (UTC); 0 on clock-before-epoch systems.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Nonblocking cooperative flag helper.
pub struct Flag(pub AtomicBool);
impl Flag {
    pub fn new(v: bool) -> Self {
        Self(AtomicBool::new(v))
    }
    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    pub fn set(&self, v: bool) {
        self.0.store(v, Ordering::Relaxed);
    }
}

/// Strip ANSI CSI sequences + CR so line parsing sees plain text.
pub fn clean_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            // ESC [ params … final-byte | ESC ] … BEL/ST : drop the sequence
            match it.peek() {
                Some('[') | Some(']') => {
                    it.next();
                    for n in it.by_ref() {
                        if matches!(n, 'a'..='z' | 'A'..='Z') || n == '\x07' {
                            break;
                        }
                    }
                }
                _ => {
                    it.next();
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_strips_ansi_and_cr() {
        let raw = "socket_20261025.091612.863\u{1b}[0;0m \u{1b}[32mlive\u{1b}[0m\r\n";
        assert_eq!(
            clean_text(raw),
            "socket_20261025.091612.863 live\n"
        );
    }

    #[test]
    fn clean_text_passthrough_plain() {
        assert_eq!(clean_text("a b c"), "a b c");
    }

    /// Windows-only: the streaming shape must split on CR (progress repaints)
    /// and honour the cancel flag mid-run by killing the recorded pid.
    #[cfg(windows)]
    #[test]
    fn run_stream_splits_on_cr_and_streams_live() {
        // One line per iteration, CR-terminated: no LF until the end.
        let ps = "for ($i=1; $i -le 5; $i++) { [Console]::Out.Write(($i.ToString() + \"`r\")); [Console]::Out.Flush(); Start-Sleep -Milliseconds 120 }";
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        let out = run_stream(
            "powershell",
            &["-NoProfile".into(), "-Command".into(), ps.to_string()],
            None,
            None,
            &mut |l| sink.lock().unwrap().push(l.to_string()),
        )
        .unwrap();
        assert!(out.ok, "code={:?} tail={:?}", out.code, out.tail);
        let got = seen.lock().unwrap().clone();
        assert_eq!(
            got,
            vec!["1", "2", "3", "4", "5"],
            "CR-separated frames must arrive one by one"
        );
    }

    #[cfg(windows)]
    #[test]
    fn run_stream_cancel_kills_the_child() {
        // Loops for ~30 s; the flag is raised from another thread after a beat.
        let cancel = std::sync::Arc::new(Flag::new(false));
        let raiser = cancel.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            raiser.set(true);
        });
        let ps = "for ($i=0; $i -lt 300; $i++) { Write-Output tick; Start-Sleep -Milliseconds 100 }";
        let out = run_stream(
            "powershell",
            &["-NoProfile".into(), "-Command".into(), ps.to_string()],
            None,
            Some(&cancel),
            &mut |_| {},
        )
        .unwrap();
        handle.join().unwrap();
        assert!(out.cancelled, "expected cancellation, got {:?}", out.code);
        assert!(!out.ok);
    }

    #[cfg(windows)]
    #[test]
    fn run_cmd_zero_timeout_has_no_wall_clock_limit() {
        // ~1.2 s child: any implicit default timeout would have killed it.
        let out = run_cmd(
            "powershell",
            &[
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep -Milliseconds 1200; Write-Output done".into(),
            ],
            None,
            0,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("done"));
    }
}
