//! Tauri IPC surface — thin wrappers over the modules; all state reads are
//! snapshots (no long lock holds across IPC).

use std::sync::Arc;

use crate::sandbox::{self, SandboxInfo};
use crate::sessions::{self, SessionsSnapshot};
use crate::state::{AppState, RecreateState, ServiceInfo};
use crate::{config, supervisor, util};

fn snapshot_recreate(st: &AppState) -> RecreateState {
    let r = st.recreate.lock().unwrap();
    // Lock order recreate → cfg, the same order sandbox.rs uses.
    let cfg = st.cfg.lock().unwrap();
    let last = cfg.recreate.last.clone();
    let terminal = cfg.recreate.terminal;
    drop(cfg);
    RecreateState {
        terminal,
        active: r.active,
        started_at_ms: r.started_at_ms,
        steps: r.steps.clone(),
        error: r.error.clone(),
        cancelled: r.cancelled,
        last,
    }
}

/// `sbx version` for the diagnostics block; never fails the report.
fn sbx_version_line() -> String {
    match util::sbx(&["version"], 8_000) {
        Ok(v) => v.lines().next().unwrap_or("").trim().to_string(),
        Err(e) => format!("unavailable ({})", e.lines().next().unwrap_or("").trim()),
    }
}

#[derive(serde::Serialize)]
pub struct ServiceDto {
    pub id: &'static str,
    pub name: &'static str,
    pub subtitle: String,
    pub state: String,
}

impl From<ServiceInfo> for ServiceDto {
    fn from(s: ServiceInfo) -> Self {
        Self {
            id: s.id,
            name: s.name,
            subtitle: s.subtitle,
            state: s.state,
        }
    }
}

#[tauri::command]
pub fn get_services(st: tauri::State<'_, Arc<AppState>>) -> Vec<ServiceDto> {
    st.service_infos().into_iter().map(ServiceDto::from).collect()
}

// NOTE ON async: plain `fn` commands run on the MAIN thread — a blocking
// stop/join or a 60 s sbx exec would freeze the whole UI (observed). The
// potentially-slow commands below are async so they run on the async pool.
#[tauri::command]
pub async fn start_service(st: tauri::State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    supervisor::start(&st, &id)
}

#[tauri::command]
pub async fn stop_service(st: tauri::State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    supervisor::stop(&st, &id)
}

/// True when config.json failed to parse at startup and defaults are in
/// use (statusbar warning).
#[tauri::command]
pub fn get_config_corrupt(st: tauri::State<'_, Arc<AppState>>) -> bool {
    st.config_corrupt
}

#[tauri::command]
pub fn get_sandbox(st: tauri::State<'_, Arc<AppState>>) -> SandboxInfo {
    st.sandbox.lock().unwrap().clone()
}

#[tauri::command]
pub fn recreate_sandbox(st: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
    sandbox::start_recreate(&st)
}

#[tauri::command]
pub fn get_recreate_state(st: tauri::State<'_, Arc<AppState>>) -> RecreateState {
    snapshot_recreate(&st)
}

/// Terminal frames of the recreate `sbx run -d` step after the pane's cursor
/// `since` (an xterm seq cursor). Polled by the pane while a recreate runs;
/// `open` tells it when to stop polling without dropping the buffer.
#[tauri::command]
pub fn get_recreate_terminal(
    since: u64,
    st: tauri::State<'_, Arc<AppState>>,
) -> crate::state::TermSnapshot {
    let size = st.recreate_term_size.get();
    st.recreate_term.lock().unwrap().since(since, size.0, size.1)
}

/// The pane's fit addon reports the character grid it actually laid out; the
/// pseudoconsole is resized so sbx wraps to what is on screen (a 80-column
/// assumption would otherwise truncate the summary box).
#[tauri::command]
pub fn resize_recreate_terminal(
    cols: u16,
    rows: u16,
    st: tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    if !st.recreate_busy.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("no recreate is running".into());
    }
    st.recreate_term_size.set(cols, rows);
    Ok(())
}

/// Stop button. Sets the cancel flag; the recreate worker notices between
/// steps and around every streamed child, and kills THAT child by its own
/// pid (never by image name). No process is touched when nothing runs.
#[tauri::command]
pub fn cancel_recreate(st: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
    if !st.recreate_busy.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("no recreate is running".into());
    }
    st.recreate_cancel.set(true);
    Ok(())
}

/// Plain-text report of the recreate that is running (or the last one that
/// finished), sanitized — see `sandbox::build_diagnostics`.
#[tauri::command]
pub async fn get_recreate_diagnostics(
    st: tauri::State<'_, Arc<AppState>>,
) -> Result<String, String> {
    // `sbx version` is a ~0.3 s child: keep it off the UI thread without
    // adding an async runtime dependency (the crate has none today).
    let version = std::thread::spawn(sbx_version_line)
        .join()
        .unwrap_or_else(|_| "unknown".into());
    Ok(sandbox::build_diagnostics(&st, &version))
}

/// Same text, also on the clipboard. Returns the text so the UI can show it
/// in a fallback textarea when the clipboard write fails.
#[tauri::command]
pub async fn copy_recreate_diagnostics(
    st: tauri::State<'_, Arc<AppState>>,
) -> Result<String, String> {
    let text = get_recreate_diagnostics(st).await?;
    // Zero-dependency clipboard: the Windows built-in cmdlet, text on stdin
    // (no argv quoting, nothing secret in the process list).
    util::run_cmd(
        "powershell",
        &["-NoProfile".into(), "-Command".into(), "Set-Clipboard".into()],
        Some(text.as_bytes()),
        8_000,
    )
    .map_err(|e| format!("clipboard unavailable: {e} — text returned instead"))?;
    Ok(text)
}

#[tauri::command]
pub async fn push_tokens(st: tauri::State<'_, Arc<AppState>>) -> Result<String, String> {
    let name = st.cfg.lock().unwrap().sandbox_name.clone();
    if matches!(
        st.sandbox.lock().unwrap().state,
        sandbox::SandboxState::NotCreated
    ) {
        return Err(format!("sandbox {name} is not created"));
    }
    crate::tokens::push_all(&name)
}

#[tauri::command]
pub fn get_sessions(st: tauri::State<'_, Arc<AppState>>) -> SessionsSnapshot {
    st.sessions.lock().unwrap().clone()
}

#[tauri::command]
pub async fn attach_session(name: String) -> Result<(), String> {
    sessions::attach(&name)
}

#[tauri::command]
pub fn get_autostart() -> bool {
    config::autostart_enabled()
}

#[tauri::command]
pub async fn set_autostart(on: bool) -> Result<(), String> {
    config::autostart_set(on)
}

// ── PS Audit tab queries ──────────────────────────────────────────
// Reads the same in-process ps_op_log handle the gateway writes through
// (WAL; reads never block the executor). Async: a LIKE scan must not run
// on the main thread.

#[derive(serde::Serialize)]
pub struct PsOpsPage {
    pub total: i64,
    pub rows: Vec<crate::psaudit::PsOpRow>,
}

fn audit_of(st: &AppState) -> Result<std::sync::Arc<crate::psaudit::PsAudit>, String> {
    st.hostps
        .lock()
        .unwrap()
        .as_ref()
        .map(|c| c.audit.clone())
        .ok_or_else(|| "audit db not initialized (hostps setup failed)".into())
}

#[tauri::command]
pub async fn get_ps_ops(
    st: tauri::State<'_, Arc<AppState>>,
    q: String,
    page: u32,
    page_size: u32,
) -> Result<PsOpsPage, String> {
    let audit = audit_of(&st)?;
    let (total, rows) = audit.query(&q, page, page_size)?;
    Ok(PsOpsPage { total, rows })
}

#[tauri::command]
pub async fn get_ps_op_detail(
    st: tauri::State<'_, Arc<AppState>>,
    id: i64,
) -> Result<Option<crate::psaudit::PsOpFull>, String> {
    audit_of(&st)?.detail(id)
}

#[tauri::command]
pub async fn disable_legacy_startup() -> Vec<String> {
    config::disable_legacy_startup()
}

// ── Session Hub card ───────────────────────────────────────────────
// Status is a pure snapshot poll (the engine refreshes it); Sync now /
// Cancel go through the engine mailbox, never block the main thread.

#[tauri::command]
pub fn get_sessync_status(st: tauri::State<'_, Arc<AppState>>) -> crate::services::sessync::SessyncStatus {
    (*st.sessync_status.lock().unwrap()).clone()
}

#[tauri::command]
pub async fn sessync_now(st: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
    supervisor::sessync_now(&st)
}

#[tauri::command]
pub async fn sessync_cancel(st: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
    supervisor::sessync_cancel(&st)
}
