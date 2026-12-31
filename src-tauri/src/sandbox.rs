//! I2 — sandbox state collection + Recreate orchestration.
//!
//! Probe: `sbx inspect pi-ai` (keyed human text, parsed leniently).
//! Recreate: rm --force → resolve latest zot kit → sbx run -d (permanent
//! residency, no auto-stop → no keepalive needed) → wait ready → push tokens.

use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;

use crate::config::{AppConfig, RecreateLast};
use crate::pulllog::{human_bytes, PullLog};
use crate::state::{AppState, MAX_STEP_LOG, RecreateStep};
use crate::{config, tokens, util, zot};

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxState {
    Detached, // sbx reports running for the detached-run sandbox
    Stopped,
    NotCreated,
}

#[derive(Serialize, Clone)]
pub struct SandboxInfo {
    pub state: SandboxState,
    pub kit: String,
    pub mount_path: String,
    /// Configured kit repo (config.json `zot_repo`, no tag) — lets the UI
    /// describe the Recreate source without hardcoding the registry.
    pub kit_repo: String,
}

pub fn probe(name: &str) -> Option<SandboxInfo> {
    // run_cmd folds stderr into the Err string; scan either form so the
    // "not found" marker is always visible to the parser.
    let text = util::sbx(&["inspect", name], 30_000).unwrap_or_else(|e| e);
    parse_inspect(&text)
}

/// `sbx inspect` fields (v0.46):
///   "  Kits:      zot.byte.art/blackbox/pi-kit:<stamp>"
///   "  State:     running (2h 17m)"        / "stopped"
///   "  Workspace: C:\\Users\\ele\\Tea"
/// None = unparseable transient (keep the previous card rather than flash
/// a wrong state); NotCreated only on the explicit "not found" marker.
pub fn parse_inspect(text: &str) -> Option<SandboxInfo> {
    if text.trim().is_empty() {
        return None;
    }
    if text.to_lowercase().contains("not found") {
        return Some(SandboxInfo {
            state: SandboxState::NotCreated,
            kit: String::new(),
            mount_path: String::new(),
            kit_repo: String::new(),
        });
    }
    let field = |key: &str| -> Option<String> {
        text.lines()
            .find(|l| l.trim_start().starts_with(key))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string())
    };
    let state_raw = field("State:")?;
    let state = if state_raw.to_lowercase().starts_with("running") {
        SandboxState::Detached
    } else {
        SandboxState::Stopped
    };
    Some(SandboxInfo {
        state,
        kit: field("Kits:").unwrap_or_default(),
        mount_path: field("Workspace:").unwrap_or_default(),
        kit_repo: String::new(), // stamped by the caller that owns the config
    })
}

/// Step labels in execution order — the frontend renders one timeline node
/// per entry and must not invent its own list (kept in sync by test).
pub const STEP_LABELS: [&str; 5] =
    ["rm", "resolve latest kit", "run -d", "wait ready", "push tokens"];

/// Kick off Recreate on a worker thread (single-flight: second call errors).
pub fn start_recreate(st: &Arc<AppState>) -> Result<(), String> {
    if st.recreate_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err("a recreate is already running".into());
    }
    // Fresh flag: a Stop pressed on a run that already ended must not cancel
    // this one (same reason sessync takes its cancel per run).
    st.recreate_cancel.set(false);
    let st2 = st.clone();
    std::thread::spawn(move || {
        run_recreate(&st2);
        st2.recreate_busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
    });
    Ok(())
}

/// How the flow ended — mapped onto the shared card, the diagnostics
/// snapshot and `config.recreate.last`.
enum Flow {
    Done { to_kit: String, layers: String },
    Failed { step: usize, msg: String, to_kit: String, layers: String },
    Stopped { step: usize, to_kit: String, layers: String },
}

/// Writes one step's progress into shared state. Every recreate child is
/// streamed, so this runs per output frame; each call holds the lock for one
/// bounded push, and `sbx` (a Go binary) flushes line-by-line, so the UI
/// sees frames while the child is still running.
struct Track {
    st: Arc<AppState>,
}

impl Track {
    fn begin(&self, i: usize) {
        let mut r = self.st.recreate.lock().unwrap();
        if r.started_at_ms == 0 {
            r.started_at_ms = now_ms();
        }
        if let Some(s) = r.steps.get_mut(i) {
            s.status = "active".into();
            // the live duration the UI ticks from; `ms` only lands on done()
            s.started_at_ms = now_ms();
        }
    }

    fn line(&self, i: usize, line: &str) {
        let mut r = self.st.recreate.lock().unwrap();
        if let Some(s) = r.steps.get_mut(i) {
            if s.started_at_ms == 0 {
                s.started_at_ms = now_ms();
            }
            if s.log.len() >= MAX_STEP_LOG {
                s.log.remove(0);
            }
            s.log.push(line.to_string());
        }
    }

    /// Snapshot of the pull parser (the aggregate bar + the layer table).
    fn pull(&self, i: usize, pl: &PullLog) {
        let mut r = self.st.recreate.lock().unwrap();
        if let Some(s) = r.steps.get_mut(i) {
            s.layers = pl.layers().to_vec();
            s.layers_known = pl.known;
            s.detail = pl.summary();
            // One slot, overwritten every frame: progress repaints must not
            // crowd the log tail out of MAX_STEP_LOG.
            s.progress = Some(pl.aggregate());
        }
    }

    fn done(&self, i: usize, ms: u64, detail: &str) {
        let mut r = self.st.recreate.lock().unwrap();
        if let Some(s) = r.steps.get_mut(i) {
            s.status = "done".into();
            s.ms = ms;
            if !detail.is_empty() {
                s.detail = detail.to_string();
            }
        }
    }

    fn error(&self, i: usize, ms: u64, e: &str) {
        let mut r = self.st.recreate.lock().unwrap();
        r.error = Some(e.to_string());
        if let Some(s) = r.steps.get_mut(i) {
            s.status = "error".into();
            s.ms = ms;
            s.detail = e.to_string();
        }
    }

    /// Stop pressed: this step is skipped and the rest never start. Not an
    /// error — the user asked for it.
    fn stopped(&self, i: usize, ms: u64) {
        let mut r = self.st.recreate.lock().unwrap();
        r.cancelled = true;
        if let Some(s) = r.steps.get_mut(i) {
            s.status = "skipped".into();
            s.ms = ms;
            s.detail = "stopped by user".into();
        }
    }
}

/// Ask the registry for the image manifest while the pull is already going.
/// A detached thread and a channel: streaming never pauses to wait for it,
/// and an unreachable registry costs one missed `try_recv`, not a stall.
fn spawn_plan_query(
    image: String,
) -> std::sync::mpsc::Receiver<Result<crate::zot::Plan, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crate::zot::image_plan(&image));
    });
    rx
}

/// Stream `sbx run` into the timeline (step `i`): parser fed line by line.
///
/// The pull totals are fetched in parallel from the registry manifest (see
/// `zot::image_plan`) as soon as sbx names the image, because streamed sbx
/// output never prints a byte total: without the manifest the bar has no
/// denominator and stays a stripe.
///
/// `terminal` picks the backend: a pseudoconsole (raw stream tee'd to the
/// terminal ring, sbx's own TTY renderer) or the plain pipe the bars were
/// built from. Both paths feed the SAME `on_line`, so `PullLog`, the allowlist
/// self-heal and the log tail behave identically either way.
fn stream_run(
    args: &[&str],
    cancel: &util::Flag,
    track: &Track,
    i: usize,
    pl: &mut PullLog,
    terminal: bool,
) -> Result<util::Streamed, String> {
    let mut plan_rx: Option<std::sync::mpsc::Receiver<Result<crate::zot::Plan, String>>> = None;
    let mut plan_asked = false;
    let mut settled: Vec<String> = Vec::new();
    // Borrowed, not moved: the caller reads `settled` back once the stream ends.
    let mut on_line = |l: &str| {
        if let Some(rx) = &plan_rx {
            if let Ok(res) = rx.try_recv() {
                plan_rx = None;
                match res {
                    Ok(p) => {
                        track.line(
                            i,
                            &format!(
                                "manifest: {} layers · {} total (read from the registry, not estimated)",
                                p.layers.len(),
                                human_bytes(p.total)
                            ),
                        );
                        pl.set_plan(p.layers, p.total);
                    }
                    Err(e) => track.line(i, &format!("manifest totals unavailable — progress stays indeterminate: {e}")),
                }
            }
        }
        pl.feed(l);
        if !plan_asked {
            if let Some(img) = pl.image_ref() {
                plan_asked = true;
                plan_rx = Some(spawn_plan_query(img.to_string()));
            }
        }
        track.line(i, l);
        track.pull(i, pl);
        settled.push(l.to_string());
    };

    if !terminal {
        return util::sbx_stream(args, Some(cancel), &mut on_line);
    }

    // ConPTY path: sbx sees a console and paints its real UI. argv[0] is the
    // program, which util::sbx_stream resolves for us on the pipe path.
    let mut argv: Vec<String> = vec!["sbx".to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    let size = track.st.recreate_term_size.clone();
    let streamed = crate::pty::stream(
        &argv,
        Some(cancel),
        &size,
        &mut on_line,
        // Raw frames go straight to the ring the terminal pane polls; `log`
        // only ever sees the settled lines `on_line` already produced.
        &mut |chunk| {
            let _ = track.st.recreate_term.lock().unwrap().push(chunk);
        },
    )?;
    if settled.len() > util::TAIL_LINES {
        settled.drain(..settled.len() - util::TAIL_LINES);
    }
    let ok = streamed.code == Some(0) && !streamed.cancelled;
    Ok(util::Streamed {
        code: streamed.code.map(|c| c as i32),
        cancelled: streamed.cancelled,
        ok,
        tail: settled,
    })
}

/// Optional cap for the run step (`recreate.run_timeout_secs`, default 0 =
/// never). Fires by cancelling the SAME flag the Stop button uses, so there
/// is exactly one interrupt path; `timed_out` only labels the outcome.
fn spawn_run_watchdog(
    cap_ms: u64,
    finished: Arc<util::Flag>,
    cancel: Arc<util::Flag>,
    timed_out: Arc<util::Flag>,
) {
    std::thread::spawn(move || {
        let mut waited = 0u64;
        while waited < cap_ms && !finished.get() {
            std::thread::sleep(std::time::Duration::from_millis(200));
            waited += 200;
        }
        if !finished.get() {
            timed_out.set(true);
            cancel.set(true);
        }
    });
}

/// Last few output frames as a single error string (the child's own words,
/// never a bare exit code).
fn tail_msg(tail: &[String]) -> String {
    let keep: Vec<&str> = tail.iter().rev().take(6).map(|s| s.as_str()).collect();
    let text = keep.iter().rev().cloned().collect::<Vec<_>>().join(" | ");
    if text.is_empty() {
        "no output".to_string()
    } else {
        text
    }
}

fn run_recreate(st: &Arc<AppState>) {
    let t_all = Instant::now();
    let cfg = st.cfg.lock().unwrap().clone();
    let from_kit = st.sandbox.lock().unwrap().kit.clone();
    {
        let mut r = st.recreate.lock().unwrap();
        r.active = true;
        r.error = None;
        r.cancelled = false;
        r.started_at_ms = now_ms();
        r.steps = STEP_LABELS
            .iter()
            .map(|l| RecreateStep {
                label: l.to_string(),
                status: "pending".into(),
                ms: 0,
                started_at_ms: 0,
                progress: None,
                detail: String::new(),
                log: Vec::new(),
                layers: Vec::new(),
                layers_known: false,
            })
            .collect();
    }
    // Fresh terminal ring for this run: the pane clears on the new epoch and
    // must not show the previous attempt's frames.
    st.recreate_term.lock().unwrap().begin();
    let track = Track { st: st.clone() };
    let flow = recreate_flow(st, &cfg, &track);

    // ---- terminal bookkeeping, identical for ok / error / cancelled ----
    let (status, step, msg, to_kit, layers) = match &flow {
        Flow::Done { to_kit, layers } => {
            ("ok", String::new(), String::new(), to_kit.clone(), layers.clone())
        }
        Flow::Failed { step, msg, to_kit, layers } => (
            "error",
            STEP_LABELS.get(*step).copied().unwrap_or("").to_string(),
            msg.clone(),
            to_kit.clone(),
            layers.clone(),
        ),
        Flow::Stopped { step, to_kit, layers } => (
            "cancelled",
            STEP_LABELS.get(*step).copied().unwrap_or("").to_string(),
            String::new(),
            to_kit.clone(),
            layers.clone(),
        ),
    };
    // Diagnostics snapshot: keep the full step list + logs after the card
    // itself has gone back to idle (the Copy Diagnostics button reads this).
    {
        let r = st.recreate.lock().unwrap();
        let mut d = st.recreate_diag.lock().unwrap();
        d.active = false;
        d.steps = r.steps.clone();
        d.error = r.error.clone();
        d.cancelled = r.cancelled;
    }
    st.recreate.lock().unwrap().active = false;
    // The stream is finished, but the buffered frames stay readable: a failed
    // run's terminal output is the thing the user most needs to scroll back.
    st.recreate_term.lock().unwrap().close();
    persist_last(
        st,
        RecreateLast {
            at_ms: now_ms(),
            status: status.to_string(),
            step,
            error: msg,
            from_kit,
            to_kit,
            ms: t_all.elapsed().as_millis() as u64,
            layers,
        },
    );

    // Refresh the visible sandbox card (also after a failure: the rm may
    // have succeeded, and a stale "running" card would be a lie).
    let (name, kit_repo) = (cfg.sandbox_name.clone(), cfg.zot_repo.clone());
    if let Some(mut info) = probe(&name) {
        info.kit_repo = kit_repo;
        *st.sandbox.lock().unwrap() = info;
    }
}

/// The five steps. NO wall-clock budget anywhere: a cold pull of a big kit
/// legitimately runs for tens of minutes, and the only interrupt is the
/// Stop button (`st.recreate_cancel`), which kills each child by its own pid.
fn recreate_flow(st: &Arc<AppState>, cfg: &AppConfig, track: &Track) -> Flow {
    let cancel = st.recreate_cancel.clone();
    let name = cfg.sandbox_name.clone();
    let mut layers = "none".to_string(); // "docker" once per-layer rows appear
    let none = String::new();

    // 1. rm — tolerate "not found" (pure-create path from not-created).
    track.begin(0);
    let t = Instant::now();
    match util::sbx_stream(&["rm", "--force", &name], Some(&cancel), &mut |l| {
        track.line(0, l);
    }) {
        Ok(s) if s.cancelled => {
            track.stopped(0, t.elapsed().as_millis() as u64);
            return Flow::Stopped { step: 0, to_kit: none.clone(), layers: layers.clone() };
        }
        Ok(s) if !s.ok => {
            let ms = t.elapsed().as_millis() as u64;
            if !s.tail.join("\n").to_lowercase().contains("not found") {
                let msg = format!("rm failed: {}", tail_msg(&s.tail));
                track.error(0, ms, &msg);
                return Flow::Failed { step: 0, msg, to_kit: none.clone(), layers: layers.clone() };
            }
            track.done(0, ms, "nothing to remove");
        }
        Ok(_) => track.done(0, elapsed_ms(t), ""),
        Err(e) => {
            track.error(0, t.elapsed().as_millis() as u64, &e);
            return Flow::Failed { step: 0, msg: e, to_kit: none.clone(), layers: layers.clone() };
        }
    }

    // 2. resolve latest kit (zot, else config fallback). Blocking HTTP with
    //    its own socket timeouts; checked for Stop before and after.
    if cancel.get() {
        track.stopped(1, 0);
        return Flow::Stopped { step: 1, to_kit: none.clone(), layers: layers.clone() };
    }
    track.begin(1);
    let t = Instant::now();
    let kit = match zot::latest_kit(&cfg.zot_repo, &cfg.kit_fallback_tag) {
        Ok(k) => k,
        Err(e) => {
            let ms = t.elapsed().as_millis() as u64;
            track.error(1, ms, &e);
            return Flow::Failed { step: 1, msg: e, to_kit: none, layers };
        }
    };
    {
        let mut r = st.recreate.lock().unwrap();
        if let Some(s) = r.steps.get_mut(1) {
            s.label = format!(
                "resolve latest kit ({})",
                kit.rsplit(':').next().unwrap_or("")
            );
        }
    }
    track.done(1, elapsed_ms(t), &kit);

    // 3. detached run: permanent residency (the -d flag is what makes a
    //    separate keep-alive daemon unnecessary). Every configured
    //    mount_paths entry becomes a positional PATH (first = workspace;
    //    sbx also takes `:ro` suffixes on extra entries).
    if cancel.get() {
        track.stopped(2, 0);
        return Flow::Stopped { step: 2, to_kit: kit.clone(), layers };
    }
    track.begin(2);
    if cfg.mount_paths.is_empty() {
        let msg = "config.json mount_paths is empty — refusing to run without a workspace";
        track.error(2, 0, msg);
        return Flow::Failed { step: 2, msg: msg.into(), to_kit: kit.clone(), layers };
    }
    let mut run_args: Vec<&str> =
        vec!["run", "-d", "--name", name.as_str(), kit.as_str()];
    run_args.extend(cfg.mount_paths.iter().map(|p| p.as_str()));

    let t = Instant::now();
    let mut pl = PullLog::default();
    let cap_ms = cfg.recreate.run_timeout_secs.saturating_mul(1_000);
    let finished = Arc::new(util::Flag::new(false));
    let timed_out = Arc::new(util::Flag::new(false));
    if cap_ms > 0 {
        spawn_run_watchdog(
            cap_ms,
            finished.clone(),
            cancel.clone(),
            timed_out.clone(),
        );
    }
    // One switch decides the whole step's rendering: the terminal shows sbx's
    // own TTY output, the bars are the old synthesized view.
    let use_term = cfg.recreate.terminal;
    let mut run = stream_run(&run_args, &cancel, track, 2, &mut pl, use_term);
    finished.set(true);
    layers = layer_note(&pl);

    // Fresh machines ship kit.allowedSources=["docker.io/"] only, so the zot
    // kit is rejected by CLIENT-SIDE policy. Self-heal exactly the way the
    // error message suggests (merge the publisher prefix in) and retry once;
    // any other failure is reported as-is.
    if let Ok(s) = &run {
        if !s.ok && !s.cancelled && s.tail.join("\n").to_lowercase().contains("allowlist") {
            eprintln!("[sandbox] kit source not allowlisted — updating kit.allowedSources");
            track.line(2, "→ kit source not allowlisted; adding it and retrying");
            match ensure_kit_allowed(&cfg.zot_repo) {
                Ok(()) => run = stream_run(&run_args, &cancel, track, 2, &mut pl, use_term),
                Err(e) => {
                    track.error(2, elapsed_ms(t), &format!("allowlist fix failed: {e}"));
                    return Flow::Failed { step: 2, msg: e, to_kit: kit.clone(), layers };
                }
            }
            finished.set(true);
            layers = layer_note(&pl);
        }
    }

    let ms = elapsed_ms(t);
    match run {
        Ok(s) if s.cancelled => {
            if timed_out.get() {
                let msg = format!(
                    "sbx run stopped after recreate.run_timeout_secs = {} s (user-set cap)",
                    cfg.recreate.run_timeout_secs
                );
                track.error(2, ms, &msg);
                return Flow::Failed { step: 2, msg, to_kit: kit.clone(), layers };
            }
            track.stopped(2, ms);
            Flow::Stopped { step: 2, to_kit: kit.clone(), layers }
        }
        Ok(s) if !s.ok => {
            let msg = format!("sbx run failed: {}", tail_msg(&s.tail));
            track.error(2, ms, &msg);
            Flow::Failed { step: 2, msg, to_kit: kit.clone(), layers }
        }
        Err(e) => {
            track.error(2, ms, &e);
            Flow::Failed { step: 2, msg: e, to_kit: kit.clone(), layers }
        }
        Ok(_) => {
            track.done(2, ms, &pl.summary());
            // 4. wait for the VM/agent to report running — unbounded, Stop is
            //    the escape hatch (the 3 s probe inside keeps its own cap).
            if cancel.get() {
                track.stopped(3, 0);
                return Flow::Stopped { step: 3, to_kit: kit.clone(), layers };
            }
            track.begin(3);
            let t = Instant::now();
            loop {
                if matches!(probe(&name).map(|i| i.state), Some(SandboxState::Detached)) {
                    break;
                }
                if cancel.get() {
                    track.stopped(3, elapsed_ms(t));
                    return Flow::Stopped { step: 3, to_kit: kit.clone(), layers };
                }
                // Probe at its old 1.5 s rhythm, but in 100 ms ticks so Stop
                // lands within a tenth of a second even while waiting.
                for _ in 0..15 {
                    if cancel.get() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            track.done(3, elapsed_ms(t), "running");

            // 5. tokens (checked between every single push).
            if cancel.get() {
                track.stopped(4, 0);
                return Flow::Stopped { step: 4, to_kit: kit.clone(), layers };
            }
            track.begin(4);
            let t = Instant::now();
            if let Err(e) = tokens::push_all_gated(&name, Some(&cancel)) {
                let ms = elapsed_ms(t);
                if cancel.get() {
                    track.stopped(4, ms);
                    return Flow::Stopped { step: 4, to_kit: kit.clone(), layers };
                }
                track.error(4, ms, &e);
                return Flow::Failed { step: 4, msg: e, to_kit: kit.clone(), layers };
            }
            track.done(4, elapsed_ms(t), "");
            Flow::Done { to_kit: kit, layers }
        }
    }
}

fn elapsed_ms(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

/// What the pull actually produced, for the persisted record: a layer count,
/// never a runtime name we did not observe.
fn layer_note(pl: &PullLog) -> String {
    let n = pl.layers().len();
    if n == 0 {
        "none".into()
    } else if pl.known {
        format!("{n} layers, sizes known")
    } else {
        format!("{n} layers, sizes unknown")
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Persist the outcome (`config.recreate.last`) after every recreate, ok or
/// not — the `sessync.last` pattern: mutate under the cfg lock, save outside
/// it, and never write when config.json failed to parse at startup (a file we
/// do not understand must not be overwritten).
fn persist_last(st: &Arc<AppState>, last: RecreateLast) {
    if st.config_corrupt {
        return;
    }
    let mut cfgw = st.cfg.lock().unwrap();
    let last = Some(last);
    cfgw.recreate.last = last.clone();
    let snap = cfgw.clone();
    drop(cfgw);
    // The card reads `last` off the state snapshot, not off config.json.
    st.recreate.lock().unwrap().last = last;
    // Best effort: a failed save loses the "last rebuild" row, not the rebuild.
    let _ = config::save(&snap);
}

/// Plain-text, paste-able report of the recreate in flight (or the last one
/// that finished). Pure function of state + the caller-supplied sbx version
/// so it is testable without a host.
///
/// Only what the user asked for and needs: kit reference, sbx version,
/// workspace path, per-step outcome/duration/log tail. Machine identity
/// (hostname, user profile, tokens) is deliberately absent, and everything
/// goes through [`sanitize`] anyway.
pub fn build_diagnostics(st: &AppState, sbx_version: &str) -> String {
    let active = st.recreate.lock().unwrap().active;
    let r = if active {
        st.recreate.lock().unwrap().steps.clone()
    } else {
        let d = st.recreate_diag.lock().unwrap();
        if d.steps.is_empty() {
            // Nothing has ever run in this process: fall back to the live
            // (still empty) state so the caller gets a header, not an error.
            st.recreate.lock().unwrap().steps.clone()
        } else {
            d.steps.clone()
        }
    };
    let cfg = st.cfg.lock().unwrap();
    let last = cfg.recreate.last.clone();
    let sandbox = st.sandbox.lock().unwrap();
    let state = if active { "running" } else {
        match last.as_ref().map(|l| l.status.as_str()) {
            Some(s) => s,
            None => "never run",
        }
    };

    let mut out = String::new();
    out.push_str("pi-supervisor recreate diagnostics\n");
    out.push_str("=================================\n");
    out.push_str(&format!("app            : pi-supervisor {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("generated      : {}\n", now_ms()));
    out.push_str(&format!("sbx            : {}\n", sbx_version));
    out.push_str(&format!("sandbox name   : {}\n", cfg.sandbox_name));
    out.push_str(&format!("sandbox state  : {:?}\n", sandbox.state));
    out.push_str(&format!("kit (current)  : {}\n", sandbox.kit));
    out.push_str(&format!("kit repo       : {}\n", cfg.zot_repo));
    out.push_str(&format!("workspace      : {}\n", cfg.mount_paths.join(", ")));
    out.push_str(&format!(
        "run timeout    : {}\n",
        if cfg.recreate.run_timeout_secs == 0 {
            "none (Stop button only)".to_string()
        } else {
            format!("{} s", cfg.recreate.run_timeout_secs)
        }
    ));
    out.push_str(&format!("recreate state : {state}\n"));
    if let Some(l) = last.as_ref() {
        out.push_str(&format!(
            "last recreate  : {} at {} in {} ms (layers: {})\n",
            l.status, l.at_ms, l.ms, l.layers
        ));
        if !l.step.is_empty() {
            out.push_str(&format!("last step      : {}\n", l.step));
        }
        if !l.from_kit.is_empty() || !l.to_kit.is_empty() {
            out.push_str(&format!("kit {} -> {}\n", l.from_kit, l.to_kit));
        }
        if !l.error.is_empty() {
            out.push_str(&format!("last error     : {}\n", l.error));
        }
    }
    out.push_str("\ntimeline\n--------\n");
    if r.is_empty() {
        out.push_str("(no recreate has run in this session)\n");
    }
    for (i, s) in r.iter().enumerate() {
        out.push_str(&format!(
            "{i}. [{}] {}{}{}\n",
            s.status,
            s.label,
            if s.ms > 0 { format!(" · {} ms", s.ms) } else { String::new() },
            if s.detail.is_empty() { String::new() } else { format!(" · {}", s.detail) }
        ));
        if !s.layers.is_empty() {
            out.push_str(&format!("   layers ({}):\n", s.layers.len()));
            for l in s.layers.iter().take(16) {
                out.push_str(&format!(
                    "   - {} {} {}/{}{}\n",
                    l.id,
                    l.phase,
                    crate::pulllog::human_bytes(l.done),
                    crate::pulllog::human_bytes(l.total),
                    if l.eta_s > 0 { format!(" eta {}s", l.eta_s) } else { String::new() }
                ));
            }
        }
        for line in s.log.iter().rev().take(25) {
            out.push_str(&format!("   | {line}\n"));
        }
    }
    sanitize(&out)
}

/// Redact anything credential-shaped before text leaves the app. Guards, not
/// a parser: whatever does not match a rule is passed through unchanged.
pub fn sanitize(text: &str) -> String {
    const HEXRUN_MIN: usize = 32;
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut line = line.to_string();
        // key: value / key=value where the key smells secret
        {
            let lower = line.to_lowercase();
            let keyed = ["token", "secret", "password", "passwd", "api-key", "apikey", "host-ps-key", "authorization"];
            if let Some(p) = keyed.iter().find_map(|k| lower.find(k)) {
                if let Some(i) = line[p..].find([':', '=']) {
                    let at = p + i;
                    let (keep, _) = line.split_at(at + 1);
                    line = format!("{} ***", keep);
                }
            }
        }
        // `Bearer <token>` / `Basic <token>`
        for scheme in ["bearer", "basic"] {
            let lower = line.to_lowercase();
            if let Some(p) = lower.find(scheme) {
                if let Some(sp) = line[p + scheme.len()..].find(|c: char| !c.is_whitespace()) {
                    let at = p + scheme.len() + sp;
                    line = format!("{}***", &line[..at]);
                }
            }
        }
        // long hex runs (sha/tokens/uuids)
        line = redact_hexruns(&line, HEXRUN_MIN);
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Replace every run of ≥ `min` hex chars with `***`.
fn redact_hexruns(line: &str, min: usize) -> String {
    let mut out = String::with_capacity(line.len());
    let mut run = String::new();
    for ch in line.chars() {
        if ch.is_ascii_hexdigit() {
            run.push(ch);
            continue;
        }
        out.push_str(if run.len() >= min { "***" } else { &run });
        run.clear();
        out.push(ch);
    }
    if run.len() >= min {
        out.push_str("***");
    } else {
        out.push_str(&run);
    }
    out
}

/// Publisher prefix for an allowlist entry: repo minus its last segment
/// ("zot.byte.art/blackbox/pi-kit" → "zot.byte.art/blackbox/" — exactly what
/// the sbx error message itself proposes).
fn kit_allow_prefix(repo: &str) -> String {
    match repo.rfind('/') {
        Some(i) => repo[..i + 1].to_string(),
        None => format!("{repo}/"),
    }
}

/// Merge the kit's publisher prefix into `sbx` settings kit.allowedSources
/// (idempotent: no-op when an existing entry — or "*" — already covers it).
fn ensure_kit_allowed(repo: &str) -> Result<(), String> {
    let prefix = kit_allow_prefix(repo);
    let cur = util::sbx(&["settings", "get", "kit.allowedSources"], 15_000)?;
    let mut list: Vec<String> =
        serde_json::from_str(cur.trim()).unwrap_or_default();
    if list.iter().any(|s| s == "*" || repo.starts_with(s.as_str())) {
        return Ok(());
    }
    list.push(prefix);
    let json = serde_json::to_string(&list).map_err(|e| e.to_string())?;
    util::sbx(
        &["settings", "set", "kit.allowedSources", &json],
        15_000,
    )
    .map(|_| ())
}

/// Periodic prober thread: refresh the card every 3 s (cheap local CLI).
pub fn spawn_prober(st: &Arc<AppState>) {
    let st = st.clone();
    std::thread::spawn(move || loop {
        let (name, kit_repo) = {
            let cfg = st.cfg.lock().unwrap();
            (cfg.sandbox_name.clone(), cfg.zot_repo.clone())
        };
        if let Some(mut info) = probe(&name) {
            info.kit_repo = kit_repo;
            *st.sandbox.lock().unwrap() = info;
        }
        std::thread::sleep(std::time::Duration::from_millis(3_000));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The header ticks from `started_at_ms`, not from the sum of finished
    /// steps: that sum is what froze a live pull at "529 ms so far" while the
    /// `run -d` step was still going.
    #[test]
    fn begin_stamps_the_clocks_the_ui_ticks_from() {
        let st = AppState::new(AppConfig::default(), false);
        {
            let mut r = st.recreate.lock().unwrap();
            r.active = true;
            r.steps = STEP_LABELS
                .iter()
                .map(|l| RecreateStep {
                    label: l.to_string(),
                    status: "pending".into(),
                    ms: 0,
                    started_at_ms: 0,
                    progress: None,
                    detail: String::new(),
                    log: Vec::new(),
                    layers: Vec::new(),
                    layers_known: false,
                })
                .collect();
        }
        let track = Track { st: st.clone() };
        track.begin(2);
        let r = st.recreate.lock().unwrap();
        assert!(r.started_at_ms > 0, "run-level clock for the header");
        assert!(r.steps[2].started_at_ms > 0, "the running node ticks too");
        assert_eq!(r.steps[0].started_at_ms, 0, "never started, never stamped");
        assert_eq!(r.steps[2].ms, 0, "duration only lands when the step ends");
    }

    /// The layer note in the persisted record says what was really seen.
    #[test]
    fn layer_note_reports_counts_not_runtime_names() {
        let mut pl = PullLog::default();
        assert_eq!(layer_note(&pl), "none");
        pl.feed("acae77c6e1da downloaded");
        assert_eq!(layer_note(&pl), "1 layers, sizes unknown");
        pl.feed("eff95a18b27d downloaded  1.9 kB");
        assert_eq!(layer_note(&pl), "2 layers, sizes unknown", "one sized row is not all rows");
        let mut q = PullLog::default();
        q.feed("a1b2c3d4e5f6: Downloading  12.3MB/45.6MB");
        assert_eq!(layer_note(&q), "1 layers, sizes known");
    }

    #[test]
    fn parses_running_inspect() {
        let text = "  Name:           pi-ai\n  Kits:           zot.byte.art/blackbox/pi-kit:20261025.184126.782\n  State:          running (2h 17m)\n  Workspace:      C:\\Users\\ele\\Tea\n";
        let i = parse_inspect(text).unwrap();
        assert_eq!(i.state, SandboxState::Detached);
        assert_eq!(i.kit, "zot.byte.art/blackbox/pi-kit:20261025.184126.782");
        assert_eq!(i.mount_path, "C:\\Users\\ele\\Tea");
    }

    #[test]
    fn parses_stopped_and_missing() {
        let stopped =
            parse_inspect("  State:          stopped\n  Kits:           zot.byte.art/blackbox/pi-kit:20260101.000000.000\n")
                .unwrap();
        assert_eq!(stopped.state, SandboxState::Stopped);
        let missing = parse_inspect("error: sandbox 'no-such-box' not found\n  try: sbx ls").unwrap();
        assert_eq!(missing.state, SandboxState::NotCreated);
    }

    #[test]
    fn allow_prefix_is_the_publisher_dir() {
        assert_eq!(
            kit_allow_prefix("zot.byte.art/blackbox/pi-kit"),
            "zot.byte.art/blackbox/"
        );
        assert_eq!(kit_allow_prefix("host/repo"), "host/");
        assert_eq!(kit_allow_prefix("flat"), "flat/");
    }

    #[test]
    fn transient_garbage_keeps_previous_card() {
        assert!(parse_inspect("").is_none());
        assert!(parse_inspect("sbx timed out after 30000 ms").is_none());
    }

    #[test]
    fn sanitize_gredacts_credentials_but_keeps_evidence() {
        let text = "kit         : zot.byte.art/blackbox/pi-kit:20261220.145304.319\n\
token: 0f4c9a1b2c3d4e5f60718293a4b5c6d7e8f90123\n\
Authorization: Bearer supersecretvalue\n\
host-ps-key = abcdef0123456789abcdef0123456789\n\
  | error: 503 Service Unavailable: pull failed\n";
        let out = sanitize(text);
        assert!(out.contains("pi-kit:20261220.145304.319"), "kit ref survives: {out}");
        assert!(out.contains("503 Service Unavailable"), "error survives");
        assert!(!out.contains("0f4c9a1b2c3d4e5f"), "hex token gone");
        assert!(!out.contains("supersecretvalue"), "bearer value gone");
        assert!(!out.contains("abcdef0123456789"), "key value gone");
        assert!(out.contains("token: ***"), "marker kept: {out}");
    }

    #[test]
    fn sanitize_passes_plain_evidence_through() {
        let text = "  | -> pull zot.byte.art/blackbox/pi-agent:20261213.193449.220\n";
        assert_eq!(sanitize(text), text);
    }

    #[test]
    fn diagnostics_report_names_kit_version_and_workspace() {
        let mut cfg = AppConfig::default();
        cfg.sandbox_name = "pi-ai".into();
        cfg.zot_repo = "zot.byte.art/blackbox/pi-kit".into();
        cfg.mount_paths = vec!["C:\\Users\\ele\\Tea".into()];
        let st = AppState::new(cfg, false);
        st.sandbox.lock().unwrap().kit =
            "zot.byte.art/blackbox/pi-kit:20261220.145304.319".into();
        {
            let mut d = st.recreate_diag.lock().unwrap();
            d.steps.push(RecreateStep {
                label: "run -d".into(),
                status: "error".into(),
                ms: 61_000,
                started_at_ms: 0,
                progress: None,
                detail: "503 pull failed".into(),
                log: vec!["WARN: image pull failed on the network".into()],
                layers: vec![],
                layers_known: false,
            });
            d.error = Some("sbx run failed: 503".into());
        }
        let text = build_diagnostics(&st, "sbx v0.46.0");
        for needle in [
            "sbx v0.46.0",
            "zot.byte.art/blackbox/pi-kit:20261220.145304.319",
            "C:\\Users\\ele\\Tea",
            "run -d",
            "503 pull failed",
            "WARN: image pull failed",
            "none (Stop button only)",
        ] {
            assert!(text.contains(needle), "missing {needle} in:\n{text}");
        }
        // No wall clock cap by default, and no machine identity: the plan
        // says kit + sbx version + workspace, nothing that fingerprints the
        // host beyond that.
        assert!(!text.to_lowercase().contains("hostname"));
        assert!(!text.contains("USERPROFILE"));
    }

    #[test]
    fn empty_diagnostics_still_render_a_header() {
        let st = AppState::new(AppConfig::default(), false);
        let text = build_diagnostics(&st, "sbx v0.46.0");
        assert!(text.starts_with("pi-supervisor recreate diagnostics"));
        assert!(text.contains("never run"), "{text}");
    }

    #[test]
    fn tail_msg_keeps_the_childs_own_words() {
        let tail = vec!["a".into(), "b".into(), "error: boom".into()];
        assert_eq!(tail_msg(&tail), "a | b | error: boom");
        assert_eq!(tail_msg(&[]), "no output");
    }

    #[test]
    fn step_labels_match_the_flow_order() {
        assert_eq!(
            STEP_LABELS,
            ["rm", "resolve latest kit", "run -d", "wait ready", "push tokens"]
        );
    }
}
