//! Shared application state (managed by Tauri as an Arc, cheap to clone
//! into worker threads).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::config::AppConfig;
use crate::sandbox::SandboxInfo;
use crate::services::sessync::{EngineMsg, SessyncStatus};
use crate::sessions::SessionsSnapshot;
use crate::util::Flag;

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
                started_at_ms: 0,
                active: false,
                steps: Vec::new(),
                error: None,
                cancelled: false,
                last: last_recreate,
            }),
            recreate_busy: AtomicBool::new(false),
            recreate_cancel: Arc::new(Flag::new(false)),
            recreate_diag: Mutex::new(RecreateState {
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
