//! Shared application state (managed by Tauri as an Arc, cheap to clone
//! into worker threads).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::config::AppConfig;
use crate::sandbox::SandboxInfo;
use crate::services::sessync::{EngineMsg, SessyncStatus};
use crate::sessions::SessionsSnapshot;
use crate::util::Flag;

/// One delivered slice of the `sbx run -d` pseudoconsole stream. `seq` is
/// per-recreate-run monotonic, which is what lets the terminal pane render
/// every byte exactly once across polls.
#[derive(Clone, serde::Serialize)]
pub struct TermChunk {
    pub seq: u64,
    pub text: String,
}

/// What one `get_recreate_terminal` poll answers.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TermSnapshot {
    /// Bumped when a new recreate starts: the pane clears itself on change.
    pub epoch: u64,
    /// Highest seq in the ring (the pane's next cursor).
    pub seq: u64,
    /// Bytes already evicted from the front of the ring, so the pane can say
    /// "output scrolled" instead of silently losing it.
    pub dropped_bytes: u64,
    /// Geometry the pseudoconsole currently has.
    pub cols: u16,
    pub rows: u16,
    pub chunks: Vec<TermChunk>,
    /// The stream is still being written. The pane uses this to stop polling a
    /// finished run without throwing away the buffer it already has.
    pub open: bool,
}

/// Ring buffer of terminal text for the recreate run step.
///
/// Deliberately NOT `RecreateStep::log`: repaint frames from a pseudoconsole
/// would crowd the log tail out of `MAX_STEP_LOG` (AGENTS.md), so the raw
/// stream gets its own byte-capped ring while `log` keeps settled lines only.
#[derive(Default)]
pub struct TermRing {
    chunks: Vec<(u64, String)>,
    seq: u64,
    epoch: u64,
    bytes_total: u64,
    bytes_dropped: u64,
    /// false once the run step is over, so the pane stops polling a dead stream.
    open: bool,
}

/// Kept backlog for the terminal pane. The full `sbx run -d` TTY stream of a
/// cold pull is a few hundred KB including repaint frames; this holds that.
pub const MAX_TERM_BYTES: usize = 384 * 1024;

impl TermRing {
    /// Start of a new recreate: the pane must be cleared, not continued.
    pub fn begin(&mut self) {
        self.epoch += 1;
        self.chunks.clear();
        self.seq = 0;
        self.bytes_total = 0;
        self.bytes_dropped = 0;
        self.open = true;
    }

    /// Text is already validated UTF-8 (see [`crate::pty::Utf8Stream`]), which
    /// is what makes it safe to carry through a JSON string into xterm.
    pub fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.seq += 1;
        self.bytes_total += text.len() as u64;
        self.chunks.push((self.seq, text.to_string()));
        let mut kept: usize = self.chunks.iter().map(|(_, t)| t.len()).sum();
        while kept > MAX_TERM_BYTES && self.chunks.len() > 1 {
            let (_, old) = self.chunks.remove(0);
            kept -= old.len();
            self.bytes_dropped += old.len() as u64;
        }
    }

    /// Close the stream (run step finished). Buffered chunks stay readable so a
    /// failed run's output remains on screen.
    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn total_bytes(&self) -> u64 {
        self.bytes_total
    }

    /// Chunks with `seq > since`, plus the totals the pane needs.
    pub fn since(&self, since: u64, cols: u16, rows: u16) -> TermSnapshot {
        TermSnapshot {
            epoch: self.epoch,
            seq: self.seq,
            dropped_bytes: self.bytes_dropped,
            cols,
            rows,
            chunks: self
                .chunks
                .iter()
                .filter(|(s, _)| *s > since)
                .map(|(s, t)| TermChunk {
                    seq: *s,
                    text: t.clone(),
                })
                .collect(),
            open: self.open,
        }
    }
}

/// Cap on per-step raw output kept in shared state (a chatty runtime must
/// not grow it without bound). 400 lines × 500 chars is what `run_stream`
/// already caps, so the step keeps the WHOLE tail of a normal run.
pub const MAX_STEP_LOG: usize = 400;

#[derive(Clone, serde::Serialize)]
pub struct ServiceInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub subtitle: String,
    /// "running" | "starting" | "stopped" | "failed" (wire values).
    pub state: String,
}

pub struct ServiceRuntime {
    pub info: ServiceInfo,
    /// Stop flag for in-process listeners (bridge/notify).
    pub stop: Option<Arc<Flag>>,
    /// Worker thread; `is_finished()` drives the watchdog.
    pub handle: Option<std::thread::JoinHandle<()>>,
}

/// One layer row of a runtime pull, when the stream exposes them.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerProgress {
    pub id: String,
    /// waiting | pulling | downloading | verifying | downloaded |
    /// extracting | done
    pub phase: String,
    pub done: u64,
    /// 0 = the stream never declared a total for this layer.
    pub total: u64,
    /// 0-100, always 0 when `total == 0` — the UI must then draw an
    /// indeterminate bar; inventing a percentage would be a lie.
    pub pct: u8,
    pub rate_bps: u64,
    pub eta_s: u64,
    /// this row's own totals are real (`total > 0`). sbx prints a size only
    /// for some layers, so trust is per row: a completed layer without a
    /// size is still complete, it just has no percentage to show.
    #[serde(default)]
    pub known: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecreateStep {
    pub label: String,
    /// wall-clock ms of this step (0 until it finishes)
    #[serde(default)]
    pub ms: u64,
    /// epoch ms when the step went active; 0 = not started yet. The UI draws
    /// the live duration of the RUNNING step from this — `ms` only exists
    /// once the step ends, so summing `ms` froze the header at the last
    /// finished step's total while a long pull was still going.
    #[serde(default)]
    pub started_at_ms: u64,
    pub status: String, // pending | active | done | error | skipped
    /// The ONE bar the user reads: bytes and layers across the whole pull,
    /// with the totals coming from wherever they are actually knowable
    /// (registry manifest > the stream itself). `None` = nothing seen yet.
    #[serde(default)]
    pub progress: Option<Aggregate>,
    /// one-line summary: resolved tag, "pull 3/9 · 412 MB/780 MB · 12 MB/s"…
    #[serde(default)]
    pub detail: String,
    /// raw output frames (tail), newest last
    #[serde(default)]
    pub log: Vec<String>,
    #[serde(default)]
    pub layers: Vec<LayerProgress>,
    /// true only when EVERY seen layer declares a total → percentages real
    #[serde(default)]
    pub layers_known: bool,
}

/// Aggregate pull progress for one step — the single-bar shape:
/// `[███░] 170.3 MB / 730.0 MB · 42/44 layers · 12.4 MB/s · eta 45 s`.
///
/// Honesty contract with the UI: `bytes_total == 0` means nobody told us the
/// size, and `pct == -1` says so in the only form a bar can express (draw the
/// indeterminate stripe). Never substitute an estimate for either.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Aggregate {
    pub bytes_done: u64,
    /// 0 = unknown.
    pub bytes_total: u64,
    pub layers_done: usize,
    /// 0 = unknown.
    pub layers_total: usize,
    /// 0-100, or -1 when the total is unknown.
    pub pct: i8,
    pub rate_bps: u64,
    /// seconds, 0 = not computable (no rate or no total yet).
    pub eta_s: u64,
    /// where `bytesTotal` came from: "manifest" | "stream" | "none".
    pub source: String,
    /// layers we saw finish but could not price (id matched nothing in the
    /// manifest): the bar stays honest by naming them instead of hiding them.
    pub unresolved: usize,
}

#[derive(serde::Serialize)]
pub struct RecreateState {
    /// Whether the `run -d` step renders as a terminal (ConPTY) or as the
    /// synthesized layer bars — the card must not show both.
    pub terminal: bool,
    pub active: bool,
    /// epoch ms when this run started; 0 = idle. Drives the ticking
    /// "… so far" counter in the timeline header.
    #[serde(default)]
    pub started_at_ms: u64,
    pub steps: Vec<RecreateStep>,
    pub error: Option<String>,
    /// the run was cut short by the Stop button (not a failure to report)
    pub cancelled: bool,
    /// outcome of the most recent recreate, from config.json — survives a
    /// restart, so the card can still answer "when did you last rebuild".
    pub last: Option<crate::config::RecreateLast>,
}

pub struct AppState {
    pub cfg: Mutex<AppConfig>,
    /// config.json existed but failed to parse at startup (defaults in
    /// use) — surfaced on the statusbar so silent wrong-settings can't hide.
    pub config_corrupt: bool,
    /// Fixed order: [pageant, bridge, notify, hostps, sessync].
    pub services: Mutex<Vec<ServiceRuntime>>,
    /// hostps runtime (audit handle + enabled mode); None until setup runs.
    pub hostps: Mutex<Option<std::sync::Arc<crate::services::hostps::Ctx>>>,
    /// Session Hub card snapshot (engine writes, get_sessync_status reads).
    pub sessync_status: Mutex<SessyncStatus>,
    /// Engine mailbox; None while the service is stopped.
    pub sessync_tx: Mutex<Option<std::sync::mpsc::Sender<EngineMsg>>>,
    /// Cancel request for the in-flight sync pass (checked between files).
    pub sessync_cancel: std::sync::Arc<Flag>,
    pub sandbox: Mutex<SandboxInfo>,
    pub sessions: Mutex<SessionsSnapshot>,
    pub recreate: Mutex<RecreateState>,
    pub recreate_busy: AtomicBool,
    /// Stop button: set by `cancel_recreate`, checked by the recreate worker
    /// before every step and around every streamed child (which is then
    /// killed by ITS OWN pid — never by image name).
    pub recreate_cancel: Arc<Flag>,
    /// Raw pseudoconsole stream of the `sbx run -d` step, for the terminal
    /// pane (see [`TermRing`]).
    pub recreate_term: Mutex<TermRing>,
    /// Geometry the pane asks for; read by the pseudoconsole pump loop.
    pub recreate_term_size: Arc<crate::pty::PtySize>,
    /// Sanitized output of the last recreate (steps + logs), kept for the
    /// "Copy diagnostics" button after the run has already ended.
    pub recreate_diag: Mutex<RecreateState>,
}

impl AppState {
    pub fn new(cfg: AppConfig, config_corrupt: bool) -> Arc<Self> {
        let mk = |id, name, subtitle: &str| ServiceRuntime {
            info: ServiceInfo {
                id,
                name,
                subtitle: subtitle.to_string(),
                state: "stopped".into(),
            },
            stop: None,
            handle: None,
        };
        let kit_repo = cfg.zot_repo.clone();
        let last_recreate = cfg.recreate.last.clone();
        Arc::new(Self {
            config_corrupt,
            cfg: Mutex::new(cfg),
            services: Mutex::new(vec![
                mk("pageant", "Pageant SSH Agent", "no ~/.ssh ppk loaded yet"),
                mk(
                    "bridge",
                    "Agent TCP Bridge",
                    "tcp://0.0.0.0:60022 · token-authenticated · Pageant WM_COPYDATA",
                ),
                mk(
                    "notify",
                    "Notify Hub",
                    "http://0.0.0.0:60000/notify · Windows toast (reminder)",
                ),
                mk(
                    "hostps",
                    "Host PowerShell MCP",
                    "http://0.0.0.0:37022/mcp · Bearer (HKCU HOST_PS_KEY) · audit → ~/.pi-su/ps-audit.db",
                ),
                mk(
                    "sessync",
                    "Session Hub",
                    "http://0.0.0.0:60030/v1/sessions · pi-hub v3 · upstream sync to pi.byte.art",
                ),
            ]),
            hostps: Mutex::new(None),
            sessync_status: Mutex::new(SessyncStatus::default()),
            sessync_tx: Mutex::new(None),
            sessync_cancel: Arc::new(Flag::new(false)),
            sandbox: Mutex::new(SandboxInfo {
                // Unknown until the first probe lands; start conservative.
                state: crate::sandbox::SandboxState::NotCreated,
                kit: String::new(),
                mount_path: String::new(),
                kit_repo,
            }),
            sessions: Mutex::new(SessionsSnapshot::default()),
            recreate: Mutex::new(RecreateState {
                terminal: false,
                started_at_ms: 0,
                active: false,
                steps: Vec::new(),
                error: None,
                cancelled: false,
                last: last_recreate,
            }),
            recreate_busy: AtomicBool::new(false),
            recreate_cancel: Arc::new(Flag::new(false)),
            recreate_term: Mutex::new(TermRing::default()),
            recreate_term_size: Arc::new(crate::pty::PtySize::new(
                crate::pty::DEFAULT_COLS,
                crate::pty::DEFAULT_ROWS,
            )),
            recreate_diag: Mutex::new(RecreateState {
                terminal: false,
                started_at_ms: 0,
                active: false,
                steps: Vec::new(),
                error: None,
                cancelled: false,
                last: None,
            }),
        })
    }

    pub fn service_infos(&self) -> Vec<ServiceInfo> {
        self.services
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.info.clone())
            .collect()
    }

    pub fn set_service_state(&self, idx: usize, state: &str, subtitle: Option<String>) {
        if let Some(s) = self.services.lock().unwrap().get_mut(idx) {
            s.info.state = state.to_string();
            if let Some(sub) = subtitle {
                s.info.subtitle = sub;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The UI contract: camelCase for the new fields, and an OLD-shaped step
    /// (label/status only) must still deserialize so a stale cached payload
    /// or a mock never panics the timeline.
    #[test]
    fn recreate_step_wire_shape_is_camel_case_with_defaults() {
        let s = RecreateStep {
            label: "run -d".into(),
            status: "active".into(),
            ms: 1200,
            detail: "pull 3/9 layers".into(),
            log: vec!["── PREPARE IMAGE".into()],
            started_at_ms: 9_900,
            progress: None,
            layers: vec![LayerProgress {
                id: "a1b2c3d4e5f6".into(),
                phase: "downloading".into(),
                done: 10,
                total: 40,
                pct: 25,
                rate_bps: 5,
                eta_s: 6,
                known: true,
            }],
            layers_known: true,
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"layersKnown\":true"), "{json}");
        assert!(json.contains("\"rateBps\":5"), "{json}");
        assert!(json.contains("\"label\":\"run -d\""), "{json}");
        assert!(json.contains("\"startedAtMs\":9900"), "{json}");
        assert!(json.contains("\"progress\":null"), "{json}");
        assert!(json.contains("\"known\":true"), "{json}");
        let back: RecreateStep =
            serde_json::from_str(r#"{"label":"rm","status":"done"}"#).unwrap();
        assert_eq!(back.ms, 0);
        assert_eq!(back.started_at_ms, 0);
        assert!(back.log.is_empty());
        assert!(!back.layers_known);
        assert!(back.layers.is_empty());
    }

    #[test]
    fn cancel_flag_is_shared_and_starts_clear() {
        let st = AppState::new(AppConfig::default(), false);
        assert!(!st.recreate_cancel.get());
        assert!(!st.recreate.lock().unwrap().cancelled);
        let other = st.recreate_cancel.clone();
        st.recreate_cancel.set(true);
        assert!(other.get(), "the worker sees what the command set");
    }
}
