//! ConPTY runner for the recreate `sbx run -d` step (B1: real terminal).
//!
//! Why this exists: measured on the host, `sbx run -d` picks its renderer by
//! whether stdout is a console. Piped — which is what [`crate::util::sbx_stream`]
//! gives it — it emits **0 ESC / 0 CR** plain lines; on a console it paints the
//! braille spinner, the in-place progress bar and the boxed summary that the
//! user actually wants to watch. A pseudoconsole is the only way to get that
//! second grammar without showing a terminal window.
//!
//! Deliberate constraints, all load-bearing:
//! - **stdin is closed at spawn.** `-d` is documented non-interactive ("A
//!   non-interactive run without --detached is refused, so scripts pass
//!   --detached"), and the terminal pane is not wired to input, so an open
//!   input pipe could only ever hang. Closing our write end means a
//!   hypothetical stdin read sees EOF instead of blocking forever.
//! - **No wall-clock timeout in the recreate path.** The recreate chain has no
//!   safety timer on purpose (AGENTS.md): Stop + [`crate::util::kill_tree`] is the
//!   escape hatch and `sandbox::spawn_run_watchdog` owns the single configured
//!   cap (`recreate.run_timeout_secs`, default 0 = no cap). `timeout_ms` exists
//!   only for the `pty-probe` entry point.
//! - **Only the recorded child pid is ever killed** — never a name-based taskkill.
//! - The raw stream is *tee'd*, never parsed away: the pipe path's line grammar
//!   keeps feeding `PullLog` (allowlist self-heal, error detection).
//!   [`LineSettler`] is what keeps ConPTY repaint frames out of
//!   `RecreateStep::log`, where appending them would crowd the tail out of
//!   `MAX_STEP_LOG`.
//!
//! Uses the `windows` crate already in the dependency tree — no new crate.

use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Terminal size: written by the UI's resize command, polled by the runner.
/// The reader owns the pseudoconsole, so the value is picked up between chunks
/// rather than by signal.
#[derive(Default)]
pub struct PtySize {
    cols: std::sync::atomic::AtomicU16,
    rows: std::sync::atomic::AtomicU16,
}

impl PtySize {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: std::sync::atomic::AtomicU16::new(cols),
            rows: std::sync::atomic::AtomicU16::new(rows),
        }
    }

    /// Called by the frontend when the pane is resized (fit addon).
    pub fn set(&self, cols: u16, rows: u16) {
        self.cols.store(cols.max(MIN_COLS), Ordering::Relaxed);
        self.rows.store(rows.max(MIN_ROWS), Ordering::Relaxed);
    }

    /// Current geometry, for the snapshot the pane polls.
    pub fn get(&self) -> (u16, u16) {
        let c = self.cols.load(Ordering::Relaxed);
        let r = self.rows.load(Ordering::Relaxed);
        (c.max(MIN_COLS), r.max(MIN_ROWS))
    }
}

/// A pseudoconsole narrower/shorter than this renders nothing useful, and
/// `ResizePseudoConsole` with 0 is an error.
pub const MIN_COLS: u16 = 20;
pub const MIN_ROWS: u16 = 6;

/// Default geometry before the webview reports its own.
pub const DEFAULT_COLS: u16 = 120;
pub const DEFAULT_ROWS: u16 = 30;

/// Outcome of a pty run.
pub struct PtyRun {
    /// Child exit code; `None` if it never reported one (killed, or a probe
    /// timeout).
    pub code: Option<u32>,
    /// The Stop button fired and the child was killed.
    pub cancelled: bool,
    /// Raw bytes delivered to `on_chunk` (for the diagnostics report).
    pub bytes: usize,
}

/// Incremental UTF-8 decoder.
///
/// A pseudoconsole read can split a multi-byte box-drawing character across
/// chunks; decoding each chunk on its own turns `─` into mojibake. Complete
/// characters are emitted, a trailing partial sequence is carried over.
#[derive(Default)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    /// Feed raw bytes, get back the text that is now fully decodable.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            Err(e) => e.valid_up_to(),
        };
        if valid == 0 {
            return String::new();
        }
        let head: Vec<u8> = self.pending.drain(..valid).collect();
        // `valid` came from a `from_utf8` check on this exact buffer.
        String::from_utf8(head).unwrap_or_default()
    }

    /// Flush whatever is left, lossily. Called once the child has exited.
    pub fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&rest).into_owned()
    }
}

/// Turn a terminal byte stream into the lines a human would say were printed.
///
/// Terminal semantics, not `BufRead` semantics: `\n` settles a line, a bare
/// `\r` means "paint this line again from column 0" — so an in-place progress
/// bar that repaints 200 times contributes at most one settled line. That is
/// what keeps `log` inside `MAX_STEP_LOG` while the terminal still sees every
/// frame.
#[derive(Default)]
pub struct LineSettler {
    pending: String,
    after_cr: bool,
}

impl LineSettler {
    pub fn push(&mut self, text: &str, on_line: &mut dyn FnMut(&str)) {
        for ch in text.chars() {
            match ch {
                '\n' => {
                    self.after_cr = false;
                    let line = std::mem::take(&mut self.pending);
                    Self::emit(&line, on_line);
                }
                '\r' => self.after_cr = true,
                c => {
                    if std::mem::take(&mut self.after_cr) {
                        self.pending.clear();
                    }
                    self.pending.push(c);
                }
            }
        }
    }

    pub fn finish(&mut self, on_line: &mut dyn FnMut(&str)) {
        self.after_cr = false;
        let line = std::mem::take(&mut self.pending);
        Self::emit(&line, on_line);
    }

    fn emit(line: &str, on_line: &mut dyn FnMut(&str)) {
        // Same stripper the pipe path uses, so PullLog's grammar is unchanged.
        let line = crate::util::clean_text(line);
        if !line.is_empty() {
            on_line(&line);
        }
    }
}

/// Build a Windows command line from argv, MSVC CRT quoting rules.
///
/// Only `"` really needs escaping (and the backslashes in front of it); paths
/// like `C:\Users\ele\Tea` must come out with their separators intact.
pub fn quote_cmdline<'a, I: IntoIterator<Item = &'a str>>(argv: I) -> String {
    let mut out = String::new();
    for (i, arg) in argv.into_iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
            out.push_str(arg);
            continue;
        }
        out.push('"');
        let mut bs = 0usize;
        for c in arg.chars() {
            if c == '\\' {
                bs += 1;
                continue;
            }
            if c == '"' {
                out.push_str(&"\\".repeat(bs * 2 + 1));
                bs = 0;
                out.push('"');
            } else {
                out.push_str(&"\\".repeat(bs));
                bs = 0;
                out.push(c);
            }
        }
        // Trailing backslashes would otherwise escape the closing quote.
        out.push_str(&"\\".repeat(bs));
        out.push('"');
    }
    out
}

/// Run `argv` on a pseudoconsole, tee-ing every raw chunk to `on_chunk`.
///
/// `cancel` is the recreate Stop flag: when it fires, the recorded child pid is
/// killed and the drain stops. Returns once the child is gone and whatever the
/// console had buffered has been delivered.
pub fn pty_run(
    argv: &[String],
    cancel: Option<&crate::util::Flag>,
    size: &Arc<PtySize>,
    on_chunk: &mut dyn FnMut(&[u8]),
    timeout_ms: Option<u64>,
) -> Result<PtyRun, String> {
    #[cfg(windows)]
    {
        win::run(argv, cancel, size, on_chunk, timeout_ms)
    }
    #[cfg(not(windows))]
    {
        let _ = (argv, cancel, size, on_chunk, timeout_ms);
        Err("pseudoconsole is only implemented on Windows".into())
    }
}

/// Convenience wrapper: run on a pty and turn the tee'd stream into settled
/// lines, exactly the shape `util::sbx_stream` hands back, so callers can
/// switch backends without touching their line handler.
pub fn stream(
    argv: &[String],
    cancel: Option<&crate::util::Flag>,
    size: &Arc<PtySize>,
    on_line: &mut dyn FnMut(&str),
    on_chunk: &mut dyn FnMut(&str),
) -> Result<PtyRun, String> {
    let mut dec = Utf8Stream::default();
    let mut settler = LineSettler::default();
    let run = pty_run(argv, cancel, size, &mut |raw| {
        let text = dec.push(raw);
        if text.is_empty() {
            return;
        }
        on_chunk(&text);
        settler.push(&text, on_line);
    }, None)?;
    let tail_text = dec.finish();
    if !tail_text.is_empty() {
        on_chunk(&tail_text);
        settler.push(&tail_text, on_line);
    }
    settler.finish(on_line);
    Ok(run)
}

#[cfg(windows)]
mod win {
    use super::{PtyRun, PtySize, MIN_COLS, MIN_ROWS};
    use std::ffi::c_void;
    use std::io::Read;
    use std::os::windows::io::FromRawHandle;
    use std::sync::mpsc::channel;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Console::{
        ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
        InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
        CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTUPINFOEXW, STARTUPINFOW,
    };

    /// Handles we own, and only we close. The pseudoconsole takes over its two
    /// ends and the reader thread owns the read end it was handed.
    struct Owned {
        hpc: Option<HPCON>,
        attr: Option<Vec<u8>>,
        hprocess: Option<HANDLE>,
        /// Held for the child's whole lifetime: see the stdin note in run().
        in_write: Option<HANDLE>,
    }

    /// What `GetExitCodeProcess` keeps reporting while the process runs.
    const STILL_ACTIVE: u32 = 259;
    /// Grace for frames still sitting in the console pipe after the child died.
    const DRAIN_GRACE_MS: u64 = 2500;

    fn encode_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Copy the console output pipe into the channel until EOF, which is what
    /// closing the pseudoconsole causes. Takes ownership of the handle.
    /// `HANDLE` is not `Send` (it wraps a raw pointer), so the value crosses as
    /// an integer and ownership of the handle transfers to the File here.
    fn drain_out(read_raw: isize, tx: std::sync::mpsc::Sender<Vec<u8>>) {
        // FromRawHandle is infallible; it takes ownership and closes on drop.
        let mut file = unsafe { std::fs::File::from_raw_handle(read_raw as *mut c_void) };
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match file.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
        // `file` drops here and closes the handle exactly once.
    }

    pub fn run(
        argv: &[String],
        cancel: Option<&crate::util::Flag>,
        size: &Arc<PtySize>,
        on_chunk: &mut dyn FnMut(&[u8]),
        timeout_ms: Option<u64>,
    ) -> Result<PtyRun, String> {
        if argv.is_empty() {
            return Err("pty: empty argv".into());
        }
        let quoted = super::quote_cmdline(argv.iter().map(|s| s.as_str()).collect::<Vec<_>>());
        let mut cmdline_w = encode_wide(&quoted);

        // Handles the pseudoconsole takes over (in_read, out_write) are never
        // closed by us; `out_read` is handed to the reader thread. Tracking who
        // owns what is the whole point of this struct: a double CloseHandle on
        // Windows can close a handle some other thread just recycled.
        let mut o = Owned {
            hpc: None,
            attr: None,
            hprocess: None,
            in_write: None,
        };

        let result = unsafe { setup_and_pump(argv, &mut cmdline_w, cancel, size, timeout_ms, on_chunk, &mut o) };
        let outcome = match result {
            Ok(r) => Ok(PtyRun {
                bytes: r.0,
                code: r.1,
                cancelled: r.2,
            }),
            Err(e) => Err(e),
        };

        unsafe {
            if let Some(h) = o.hpc {
                ClosePseudoConsole(h);
            }
            if let Some(list) = o.attr.as_mut() {
                DeleteProcThreadAttributeList(LPPROC_THREAD_ATTRIBUTE_LIST(
                    list.as_mut_ptr() as *mut c_void,
                ));
            }
            if let Some(h) = o.hprocess {
                let _ = CloseHandle(h);
            }
            if let Some(h) = o.in_write {
                let _ = CloseHandle(h);
            }
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn setup_and_pump(
        argv: &[String],
        cmdline_w: &mut Vec<u16>,
        cancel: Option<&crate::util::Flag>,
        size: &Arc<PtySize>,
        timeout_ms: Option<u64>,
        on_chunk: &mut dyn FnMut(&[u8]),
        o: &mut Owned,
    ) -> Result<(usize, Option<u32>, bool), String> {
        let mut in_read = HANDLE::default();
        let mut in_write = HANDLE::default();
        let mut out_read = HANDLE::default();
        let mut out_write = HANDLE::default();
        CreatePipe(&mut in_read, &mut in_write, None, 0)
            .map_err(|e| format!("pty: CreatePipe(input) {e}"))?;
        CreatePipe(&mut out_read, &mut out_write, None, 0)
            .map_err(|e| format!("pty: CreatePipe(output) {e}"))?;

        let (cols, rows) = size.get();
        let hpc = CreatePseudoConsole(
            COORD {
                X: cols as i16,
                Y: rows as i16,
            },
            in_read,
            out_write,
            0,
        )
        .map_err(|e| {
            let _ = CloseHandle(in_read);
            let _ = CloseHandle(in_write);
            let _ = CloseHandle(out_read);
            let _ = CloseHandle(out_write);
            format!("pty: CreatePseudoConsole {e}")
        })?;
        o.hpc = Some(hpc);
        // stdin stays OPEN and is never written. Measured, not assumed: closing
        // it gives sbx's TUI an EOF on startup and it tears itself down after
        // ~1s (exit status STATUS_CONTROL_C_EXIT, 113 bytes of enter/leave
        // sequence, no work done). The UI side is read-only (`disableStdin`),
        // so nothing in the app can type into it either way.
        o.in_write = Some(in_write);

        // One attribute: the pseudoconsole to attach the child to. The first
        // call is a probe and is expected to fail with ERROR_INSUFFICIENT_BUFFER.
        let mut need = 0usize;
        let _ = InitializeProcThreadAttributeList(
            LPPROC_THREAD_ATTRIBUTE_LIST(std::ptr::null_mut()),
            1,
            0,
            &mut need,
        );
        if need == 0 {
            return Err("pty: InitializeProcThreadAttributeList reported size 0".into());
        }
        let mut list = vec![0u8; need];
        let list_arg = LPPROC_THREAD_ATTRIBUTE_LIST(list.as_mut_ptr() as *mut c_void);
        InitializeProcThreadAttributeList(list_arg, 1, 0, &mut need)
            .map_err(|e| format!("pty: InitializeProcThreadAttributeList {e}"))?;
        o.attr = Some(list);
        // The attribute value is the HPCON *itself*, not a pointer to a
        // variable holding it (MS's ConPTY sample and portable-pty both pass
        // the handle by value). Passing &hpc instead makes CreateProcess
        // succeed while the child is attached to nothing: it then runs to
        // completion with its output going nowhere. Caught that way — a real
        // probe that returned exit 0 and zero bytes.
        UpdateProcThreadAttribute(
            list_arg,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(hpc.0 as *const c_void),
            std::mem::size_of::<isize>(),
            None,
            None,
        )
        .map_err(|e| format!("pty: UpdateProcThreadAttribute {e}"))?;

        let mut sie = STARTUPINFOEXW::default();
        sie.StartupInfo = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
            ..Default::default()
        };
        sie.lpAttributeList = list_arg;

        let mut pi = PROCESS_INFORMATION::default();
        // Deliberately *no* CREATE_NO_WINDOW: it contradicts the pseudoconsole
        // (util::run_stream uses that flag, this path must not).
        CreateProcessW(
            None,
            PWSTR(cmdline_w.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            None,
            None,
            &sie.StartupInfo as *const STARTUPINFOW,
            &mut pi,
        )
        .map_err(|e| format!("pty: CreateProcessW({}) {e} — is sbx on PATH?", argv[0]))?;
        o.hprocess = Some(pi.hProcess);
        let _ = CloseHandle(pi.hThread);

        let (tx, rx) = channel::<Vec<u8>>();
        let out_raw = out_read.0 as isize;
        std::thread::spawn(move || drain_out(out_raw, tx));

        let started = Instant::now();
        let mut total = 0usize;
        let mut code: Option<u32> = None;
        let mut cancelled = false;
        let mut cur = (cols, rows);
        loop {
            match rx.recv_timeout(Duration::from_millis(120)) {
                Ok(chunk) => {
                    total += chunk.len();
                    on_chunk(&chunk);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }

            // The pane may have been resized while we were blocked above.
            let want = size.get();
            if want != cur {
                cur = want;
                let _ = ResizePseudoConsole(
                    hpc,
                    COORD {
                        X: cur.0.max(MIN_COLS) as i16,
                        Y: cur.1.max(MIN_ROWS) as i16,
                    },
                );
            }

            if let Some(f) = cancel {
                if f.get() {
                    // Stop button: kill the pid we recorded, nothing by name.
                    crate::util::kill_tree(pi.dwProcessId);
                    cancelled = true;
                    break;
                }
            }
            if let Some(ms) = timeout_ms {
                if started.elapsed() > Duration::from_millis(ms) {
                    let _ = TerminateProcess(pi.hProcess, 1);
                    break;
                }
            }
            let mut ec = 0u32;
            let _ = GetExitCodeProcess(pi.hProcess, &mut ec);
            if ec != STILL_ACTIVE {
                code = Some(ec);
                break;
            }
        }

        // Child is gone: closing the pseudoconsole makes the output pipe report
        // EOF, so the reader finishes and buffered frames reach `on_chunk`.
        ClosePseudoConsole(hpc);
        o.hpc = None;

        let deadline = Instant::now() + Duration::from_millis(DRAIN_GRACE_MS);
        while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(60)) {
            total += chunk.len();
            on_chunk(&chunk);
            if Instant::now() > deadline {
                break;
            }
        }
        while let Ok(chunk) = rx.try_recv() {
            total += chunk.len();
            on_chunk(&chunk);
        }

        if code.is_none() && !cancelled {
            let mut ec = STILL_ACTIVE;
            let _ = GetExitCodeProcess(pi.hProcess, &mut ec);
            if ec != STILL_ACTIVE {
                code = Some(ec);
            }
        }
        Ok((total, code, cancelled))
    }
}

#[cfg(test)]
mod tests {
    use super::{LineSettler, Utf8Stream};

    fn settled(input: &str) -> Vec<String> {
        let mut s = LineSettler::default();
        let mut out = Vec::new();
        s.push(input, &mut |l| out.push(l.to_string()));
        s.finish(&mut |l| out.push(l.to_string()));
        out
    }

    #[test]
    fn utf8_survives_a_split_multibyte_char() {
        // U+2500 ─ split down the middle across two reads.
        let raw = "── RESOLVE".as_bytes();
        let mut d = Utf8Stream::default();
        let mut acc = String::new();
        acc += &d.push(&raw[..1]);
        acc += &d.push(&raw[1..3]);
        acc += &d.push(&raw[3..]);
        assert_eq!(acc, "── RESOLVE");
    }

    #[test]
    fn utf8_finish_is_lossy_not_panic() {
        let mut d = Utf8Stream::default();
        assert_eq!(d.push(&[0xe2, 0x94]), "");
        let tail = d.finish();
        assert!(!tail.is_empty() && tail.chars().count() <= 2);
    }

    #[test]
    fn plain_lines_settle_in_order() {
        assert_eq!(settled("a\nb\nc\n"), vec!["a", "b", "c"]);
    }

    #[test]
    fn crlf_is_one_line() {
        assert_eq!(settled("a\r\nb\r\n"), vec!["a", "b"]);
    }

    #[test]
    fn in_place_repaints_collapse_to_the_last_frame() {
        // 200 repaints of one progress bar must not add 200 log lines.
        let mut s = LineSettler::default();
        let mut out = Vec::new();
        for i in 0..200 {
            s.push(&format!("\rbar {i}/200"), &mut |l| out.push(l.to_string()));
        }
        s.push("\n", &mut |l| out.push(l.to_string()));
        s.finish(&mut |l| out.push(l.to_string()));
        assert_eq!(out, vec!["bar 199/200"]);
    }

    #[test]
    fn ansi_is_stripped_like_the_pipe_path() {
        assert_eq!(settled("\x1b[32m✓ image ready\x1b[0m\n"), vec!["✓ image ready"]);
    }

    #[test]
    fn quote_cmdline_keeps_paths_and_escapes_quotes() {
        use super::quote_cmdline;
        assert_eq!(
            quote_cmdline(["sbx", "run", "-d", "--name", "pi-ai", r"C:\Users\ele\Tea"]),
            r#"sbx run -d --name pi-ai C:\Users\ele\Tea"#
        );
        assert_eq!(
            quote_cmdline(["sbx", "a b", r#"say "hi""#]),
            r#"sbx "a b" "say \"hi\"""#
        );
        assert_eq!(quote_cmdline(["x", ""]), "x \"\"");
    }

    /// The real thing: bytes captured from `sbx run -d` on a live ConPTY
    /// (`pi-supervisor.exe pty-probe`, host fixture `sbx-run-d-pty.raw`).
    ///
    /// This is the regression that matters: the stream carries a braille
    /// spinner that repaints the same line eight times with `\r`, and the log
    /// must end up with ONE line for it (AGENTS.md: repaint frames must not
    /// crowd MAX_STEP_LOG), while the terminal side must still see every frame.
    #[test]
    fn real_conpty_captures_settle_to_the_lines_a_human_saw() {
        let raw = include_bytes!("../fixtures/sbx-run-d-pty.raw");
        // Feed it in small pieces, deliberately splitting ANSI sequences and
        // multi-byte glyphs across chunk boundaries the way real reads do.
        let mut dec = Utf8Stream::default();
        let mut text = String::new();
        for piece in raw.chunks(7) {
            text.push_str(&dec.push(piece));
        }
        text.push_str(&dec.finish());
        let lines = settled(&text);

        assert!(
            text.contains('\u{2819}'),
            "the terminal stream must still carry the spinner frames"
        );
        let settling = lines
            .iter()
            .filter(|l| l.contains("finalizing image"))
            .count();
        assert_eq!(
            settling, 0,
            "eight repaints must collapse into the last frame, got {lines:?}"
        );
        for want in [
            "\u{2500}\u{2500} RESOLVE SETUP",
            "configuration resolved",
            "\u{2192} pull zot.byte.art/blackbox/pi-agent",
            "\u{2713} image ready",
            "\u{2713} Created sandbox pi-su-term-probe5",
        ] {
            assert!(
                lines.iter().any(|l| l.contains(want)),
                "missing {want:?} in {lines:?}"
            );
        }
        // One screen of output, not one line per repaint.
        assert!(lines.len() <= 20, "settled too many lines: {}", lines.len());
    }

    #[test]
    fn size_is_clamped_not_rejected() {
        use super::{PtySize, MIN_COLS, MIN_ROWS};
        let s = PtySize::new(80, 24);
        s.set(1, 1);
        assert_eq!(s.get(), (MIN_COLS, MIN_ROWS));
        s.set(200, 50);
        assert_eq!(s.get(), (200, 50));
    }
}
