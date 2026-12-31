//! config.json (next to the exe; project root during dev) plus the
//! autostart state — which deliberately lives ONLY in the registry.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::util;

pub const RUN_KEY: &str = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";
pub const RUN_VALUE: &str = "PiSupervisor";

/// Persisted window geometry (physical px) restored at startup.
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub maximized: bool,
}

/// Which services the user wants running at next launch. Manual Stop
/// survives restarts; this is the single source of that intent.
#[derive(Serialize, Deserialize, Clone)]
pub struct ServiceIntent {
    #[serde(default = "on")]
    pub pageant: bool,
    #[serde(default = "on")]
    pub bridge: bool,
    #[serde(default = "on")]
    pub notify: bool,
    /// hostps running-mode intent. NOTE: even when false the MCP listener
    /// stays up (access-disabled responder) — this intent gates command
    /// EXECUTION, never the port (plan r4.1).
    #[serde(default = "on")]
    pub hostps: bool,
    /// Session Hub: local pi-hub v3 listener (:sessync.port) + upstream
    /// sync engine. Intent gates BOTH (no hostps-style always-on listener
    /// here — the hub has no disabled-responder contract).
    #[serde(default = "on")]
    pub sessync: bool,
    /// "auto" | "force" | "off" — SSE output-stream negotiation mode.
    #[serde(default = "default_sse")]
    pub hostps_sse: String,
    #[serde(default = "default_hostps_port")]
    pub hostps_port: u16,
}

fn on() -> bool {
    true
}
fn default_sessync_port() -> u16 {
    60030
}
fn default_hub_url() -> String {
    "https://pi.byte.art".into()
}
fn default_debounce() -> u64 {
    30
}
fn default_interval() -> u64 {
    300
}
fn default_max_blob_mb() -> u64 {
    64
}
fn default_body_idle() -> u64 {
    30
}
fn default_sse() -> String {
    "auto".into()
}
fn default_hostps_port() -> u16 {
    37022
}

/// Session Hub (pi-hub v3 on the host) — storage, hub target, upstream
/// schedule, plus the last cycle result persisted for the cold-start card.
/// Empty strings mean "use the default location" (resolved at runtime).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default, rename_all = "snake_case")]
pub struct SessionHubConfig {
    pub port: u16,
    /// Upstream k3s pi-hub. The sandbox keeps talking to THIS service at
    /// host.docker.internal:<port>; this URL is only the supervisor→hub leg.
    pub hub_url: String,
    /// Namespace under sandboxes/<node>/; "" → win-<computername>.
    pub node_name: String,
    pub upstream_enabled: bool,
    /// Hub data dir; "" → %USERPROFILE%\.pi-su\sessions.
    pub data_dir: String,
    /// Bearer token file, shared with the sandbox copy (pi-hub-token);
    /// "" → %USERPROFILE%\.pi-hub\token.
    pub token_file: String,
    /// Debounce after a sandbox PUT before the upstream sync fires.
    pub push_debounce_secs: u64,
    /// Periodic reconciliation interval.
    pub sync_interval_secs: u64,
    /// Per-blob PUT ceiling, in MiB (pi-hub parity: 64). Caps BOTH the
    /// hub's 413 gate and the sync engine's "skip oversized" filter, so a
    /// value that is too small degrades to "big sessions stop syncing and
    /// the card says why" — it can never turn into a silent truncation.
    /// Clamped to 1..=1024 MiB by `max_blob_bytes`.
    pub max_blob_mb: u64,
    /// Longest gap between body bytes the hub tolerates before it calls an
    /// upload dead (408). Also the listener's socket read timeout.
    /// Clamped to 5..=3600 s by `body_idle`.
    pub body_idle_secs: u64,
    /// Last sync-cycle result, so the card can render its Synced/Failed
    /// state on a cold start (before the engine has run once).
    pub last: Option<SessyncLast>,
}

impl Default for SessionHubConfig {
    fn default() -> Self {
        Self {
            port: default_sessync_port(),
            hub_url: default_hub_url(),
            node_name: String::new(),
            upstream_enabled: true,
            data_dir: String::new(),
            token_file: String::new(),
            push_debounce_secs: default_debounce(),
            sync_interval_secs: default_interval(),
            max_blob_mb: default_max_blob_mb(),
            body_idle_secs: default_body_idle(),
            last: None,
        }
    }
}

impl SessionHubConfig {
    /// Effective per-blob ceiling in bytes. The clamp keeps a typo'd config
    /// (0, or 100000) from either refusing every upload or inviting a
    /// multi-GB body.
    pub fn max_blob_bytes(&self) -> u64 {
        self.max_blob_mb.clamp(1, 1024) * 1024 * 1024
    }

    /// Effective body idle window; 5 s floor so a LAN hiccup is not fatal,
    /// 1 h ceiling so a broken value cannot park a hub thread all day.
    pub fn body_idle(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.body_idle_secs.clamp(5, 3600))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default, rename_all = "snake_case")]
pub struct SessyncLast {
    pub ok: bool,
    pub at_ms: u64,
    pub summary: String,
    pub protocol: String,
    pub err_human: String,
    pub err_evidence: String,
}

impl Default for SessyncLast {
    fn default() -> Self {
        Self {
            ok: false,
            at_ms: 0,
            summary: String::new(),
            protocol: String::new(),
            err_human: String::new(),
            err_evidence: String::new(),
        }
    }
}

/// Recreate (sandbox rebuild) knobs + the last result, persisted so a cold
/// start can still answer "when did you last rebuild, and did it work"
/// — same role as `sessync.last`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default, rename_all = "snake_case")]
pub struct RecreateConfig {
    /// Render the `sbx run -d` step as a real terminal (ConPTY + xterm.js)
    /// instead of the synthesized layer bars.
    ///
    /// Measured on the host: piped, sbx prints plain lines (0 ESC / 0 CR);
    /// on a console it paints its own spinner, progress bar and summary box.
    /// This switch picks which of the two the card shows. Set false to go back
    /// to the aggregated bars (also what the other steps always used).
    pub terminal: bool,
    /// Wall-clock cap of the `sbx run -d` step, in seconds. 0 (default) =
    /// NO cap: a cold pull of a big kit legitimately takes tens of minutes,
    /// and an arbitrary timer turning that into a failed recreate is worse
    /// than no timer. The Stop button is then the only escape hatch. Set > 0
    /// only if you want an automated timeout back (ops escape hatch).
    pub run_timeout_secs: u64,
    pub last: Option<RecreateLast>,
}

impl Default for RecreateConfig {
    fn default() -> Self {
        Self {
            terminal: true,
            run_timeout_secs: 0,
            last: None,
        }
    }
}

/// Outcome of the most recent recreate (`status`: ok | error | cancelled).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "snake_case")]
pub struct RecreateLast {
    pub at_ms: u64,
    pub status: String,
    /// step label it stopped on ("" when it finished)
    pub step: String,
    pub error: String,
    /// kit the card showed before the rebuild
    pub from_kit: String,
    /// kit it ended up on
    pub to_kit: String,
    pub ms: u64,
    /// "docker" when per-layer rows were seen, "none" for a section-only
    /// stream (sbx v0.46 hands the pull to sandboxd and prints no layers)
    pub layers: String,
}

/// string | [string] — old configs keep working untouched.
fn de_mount_paths<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

impl Default for ServiceIntent {
    fn default() -> Self {
        Self {
            pageant: true,
            bridge: true,
            notify: true,
            hostps: true,
            sessync: true,
            hostps_sse: default_sse(),
            hostps_port: default_hostps_port(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default, rename_all = "snake_case")]
pub struct AppConfig {
    /// Sandbox name is FIXED (plan: no rename feature); kept in config only
    /// as an escape hatch for exotic setups, read-only for the UI.
    pub sandbox_name: String,
    /// Host workspace(s) bind-mounted by `sbx run -d` (shown as "Mount
    /// path"). sbx takes PATH positionally — several entries mean several
    /// bind mounts and the FIRST one is the workspace. Accepts a bare
    /// string or an array; the legacy singular key `mount_path` is still
    /// read (entries may carry a `:ro` suffix per sbx).
    #[serde(default, alias = "mount_path", deserialize_with = "de_mount_paths")]
    pub mount_paths: Vec<String>,
    /// Kit image repo on the zot registry, host + path WITHOUT tag
    /// ("zot.byte.art/blackbox/pi-kit"). Single source of truth: drives the
    /// tags/list URL, the `sbx run` reference, the sbx NO_PROXY entry, and
    /// the Recreate dialog copy.
    pub zot_repo: String,
    /// Last-resort kit tag when zot's tags/list is unreachable ("" = none).
    pub kit_fallback_tag: String,
    pub services: ServiceIntent,
    pub sessync: SessionHubConfig,
    pub recreate: RecreateConfig,
    pub window: Option<WindowState>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            sandbox_name: "pi-ai".into(),
            mount_paths: vec!["C:\\Users\\ele\\Tea".into()],
            zot_repo: "zot.byte.art/blackbox/pi-kit".into(),
            kit_fallback_tag: String::new(),
            services: ServiceIntent::default(),
            sessync: SessionHubConfig::default(),
            recreate: RecreateConfig::default(),
            window: None,
        }
    }
}

fn config_path() -> PathBuf {
    let base = if cfg!(debug_assertions) {
        // Dev mode: project root (parent of src-tauri)
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        manifest_dir
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    } else {
        // Release: directory containing the running executable
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from))
            .unwrap_or_else(std::env::temp_dir)
    };
    base.join("config.json")
}

pub fn load() -> AppConfig {
    load_ex().0
}

/// load() + the "file existed but was unusable" flag. Silent defaults were
/// a real footgun (bad escape in a hand-edited file → wrong mounts, no
/// trace in the release UI), so the corruption is surfaced to the statusbar.
pub fn load_ex() -> (AppConfig, bool) {
    let path = config_path();
    match fs::read_to_string(&path) {
        Err(_) => return (AppConfig::default(), false), // absent file: fresh install
        Ok(data) => {
            // PowerShell 5.1 / Notepad write UTF-8 WITH BOM; serde_json
            // chokes on it and a silent fallback to defaults once sent a
            // test fork syncing against the REAL hub (defaults are live-
            // shaped). Accept the BOM; never treat a parse failure as fresh.
            let data = data.strip_prefix('\u{feff}').unwrap_or(&data).to_string();
            match serde_json::from_str::<AppConfig>(&data) {
                Ok(cfg) => (cfg, false),
                Err(e) => {
                    // Preserve the broken file (a save() would silently
                    // clobber it on the first UI tweak) and shout.
                    let bak = path.with_extension("json.corrupt");
                    let _ = fs::rename(&path, &bak);
                    eprintln!(
                        "[pi-supervisor] config.json corrupt ({e}), falling back to defaults; original kept at {}",
                        bak.display()
                    );
                    (AppConfig::default(), true)
                }
            }
        }
    }
}

/// Atomic save: temp file + rename, mirroring the proven dns-switch pattern.
pub fn save(cfg: &AppConfig) -> Result<(), String> {
    let path = config_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("Cannot create config dir: {e}"))?;
    }
    let data = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &data).map_err(|e| format!("Cannot write config temp file: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("Cannot finalize config file: {e}"))?;
    Ok(())
}

/// Autostart state is the registry itself — never mirrored into config.json,
/// so a manual `reg delete` is always reflected truthfully.
pub fn autostart_enabled() -> bool {
    util::run_cmd(
        "reg",
        &["query".into(), RUN_KEY.into(), "/v".into(), RUN_VALUE.into()],
        None,
        5_000,
    )
    .is_ok()
}

pub fn autostart_set(on: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if on {
        util::run_cmd(
            "reg",
            &[
                "add".into(),
                RUN_KEY.into(),
                "/v".into(),
                RUN_VALUE.into(),
                "/t".into(),
                "REG_SZ".into(),
                "/d".into(),
                format!("\"{}\"", exe.display()),
                "/f".into(),
            ],
            None,
            5_000,
        )?;
    } else {
        // Deleting an absent value errors — tolerate; the desired end state
        // (no Run entry) is what matters.
        let _ = util::run_cmd(
            "reg",
            &["delete".into(), RUN_KEY.into(), "/v".into(), RUN_VALUE.into(), "/f".into()],
            None,
            5_000,
        );
    }
    Ok(())
}

/// Legacy Startup-folder takeover (plan §9): rename pi-related entries to
/// `<name>.disabled` — reversible, nothing is deleted.
pub fn disable_legacy_startup() -> Vec<String> {
    const TARGETS: [&str; 2] = ["pageant-bootstrap.cmd", "server.vbs"];
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return Vec::new();
    };
    let dir = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup");
    let mut renamed = Vec::new();
    for name in TARGETS {
        let from = dir.join(name);
        if from.exists() {
            let to = dir.join(format!("{name}.disabled"));
            if fs::rename(&from, &to).is_ok() {
                renamed.push(format!("{name}.disabled"));
            }
        }
    }
    renamed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cfg_round_trips_through_json() {
        let cfg = AppConfig::default();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.sandbox_name, "pi-ai");
        assert!(back.services.notify);
    }

    #[test]
    fn partial_json_gets_defaults() {
        let cfg: AppConfig = serde_json::from_str(r#"{"mount_path":"D:\\x"}"#).unwrap();
        assert_eq!(cfg.mount_paths, vec!["D:\\x"]);
        assert_eq!(cfg.sandbox_name, "pi-ai");
        assert_eq!(cfg.zot_repo, "zot.byte.art/blackbox/pi-kit");
        assert!(cfg.services.bridge);
    }

    #[test]
    fn mount_paths_accepts_legacy_string_and_arrays() {
        // legacy singular key, bare string
        let cfg: AppConfig = serde_json::from_str(r#"{"mount_path":"D:\\x"}"#).unwrap();
        assert_eq!(cfg.mount_paths, vec!["D:\\x"]);
        // new plural key, array (extra mount + read-only suffix pass-through)
        let cfg: AppConfig =
            serde_json::from_str(r#"{"mount_paths":["C:\\ws","D:\\refs:ro"]}"#).unwrap();
        assert_eq!(cfg.mount_paths, vec!["C:\\ws", "D:\\refs:ro"]);
        // saving migrates transparently: the round trip lands on plural key
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"mount_paths\""));
        assert!(!json.contains("\"mount_path\""));
    }

    #[test]
    fn recreate_defaults_to_no_wall_clock_cap() {
        // The whole point of the knob: 0 means unlimited, and a config
        // written BEFORE the key existed must still parse and land on 0.
        let cfg = AppConfig::default();
        assert_eq!(cfg.recreate.run_timeout_secs, 0);
        assert!(cfg.recreate.last.is_none());
        let old: AppConfig =
            serde_json::from_str(r#"{"sandbox_name":"pi-ai"}"#).unwrap();
        assert_eq!(old.recreate.run_timeout_secs, 0);
        let tuned: AppConfig =
            serde_json::from_str(r#"{"recreate":{"run_timeout_secs":900}}"#).unwrap();
        assert_eq!(tuned.recreate.run_timeout_secs, 900);
        assert!(tuned.recreate.last.is_none());
    }

    #[test]
    fn recreate_last_round_trips() {
        let mut cfg = AppConfig::default();
        cfg.recreate.last = Some(RecreateLast {
            at_ms: 1_700_000_000_000,
            status: "cancelled".into(),
            step: "run -d".into(),
            error: String::new(),
            from_kit: "zot.byte.art/blackbox/pi-kit:1".into(),
            to_kit: "zot.byte.art/blackbox/pi-kit:2".into(),
            ms: 421_000,
            layers: "docker".into(),
        });
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        let last = back.recreate.last.unwrap();
        assert_eq!(last.status, "cancelled");
        assert_eq!(last.step, "run -d");
        assert_eq!(last.layers, "docker");
    }

    #[test]
    fn zot_repo_override_round_trips() {
        let cfg: AppConfig =
            serde_json::from_str(r#"{"zot_repo":"registry.internal:5000/kit/pi"}"#).unwrap();
        assert_eq!(cfg.zot_repo, "registry.internal:5000/kit/pi");
    }

    #[test]
    fn sessync_defaults_and_partial_parse() {
        // Absent block on an old config → defaults, intent on.
        let cfg: AppConfig = serde_json::from_str(r#"{"sandbox_name":"pi-ai"}"#).unwrap();
        assert_eq!(cfg.sessync.port, 60030);
        assert_eq!(cfg.sessync.hub_url, "https://pi.byte.art");
        assert!(cfg.sessync.upstream_enabled);
        assert!(cfg.services.sessync);
        assert_eq!(cfg.sessync.push_debounce_secs, 30);
        assert_eq!(cfg.sessync.sync_interval_secs, 300);
        assert_eq!(cfg.sessync.max_blob_mb, 64);
        assert_eq!(cfg.sessync.body_idle_secs, 30);
        assert_eq!(cfg.sessync.max_blob_bytes(), 64 * 1024 * 1024);
        assert_eq!(cfg.sessync.body_idle(), std::time::Duration::from_secs(30));
        assert!(cfg.sessync.last.is_none());
        // Partial block keeps the other defaults
        let cfg: AppConfig = serde_json::from_str(
            r#"{"sessync":{"hub_url":"http://hub.local:3000","upstream_enabled":false}}"#,
        )
        .unwrap();
        assert_eq!(cfg.sessync.hub_url, "http://hub.local:3000");
        assert!(!cfg.sessync.upstream_enabled);
        assert_eq!(cfg.sessync.port, 60030);
        // Out-of-range ceilings are clamped, never taken literally.
        let cfg: AppConfig =
            serde_json::from_str(r#"{"sessync":{"max_blob_mb":4,"body_idle_secs":120}}"#).unwrap();
        assert_eq!(cfg.sessync.max_blob_bytes(), 4 * 1024 * 1024);
        assert_eq!(cfg.sessync.body_idle(), std::time::Duration::from_secs(120));
        let cfg: AppConfig =
            serde_json::from_str(r#"{"sessync":{"max_blob_mb":0,"body_idle_secs":0}}"#).unwrap();
        assert_eq!(cfg.sessync.max_blob_bytes(), 1024 * 1024);
        assert_eq!(cfg.sessync.body_idle(), std::time::Duration::from_secs(5));
        let cfg: AppConfig = serde_json::from_str(r#"{"sessync":{"max_blob_mb":99999}}"#).unwrap();
        assert_eq!(cfg.sessync.max_blob_bytes(), 1024 * 1024 * 1024);
        // last-result round trip
        let mut cfg = cfg;
        cfg.sessync.last = Some(SessyncLast {
            ok: false,
            at_ms: 123,
            err_human: "Cannot reach pi-hub: http://hub.local:3000".into(),
            ..Default::default()
        });
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        let last = back.sessync.last.unwrap();
        assert!(!last.ok);
        assert_eq!(last.at_ms, 123);
        assert!(last.err_human.contains("hub.local"));
    }

    #[test]
    fn full_real_world_config_parses() {
        // Byte-shape of an actual on-disk file (incident: a heredoc ate the
        // JSON double-escapes; the resulting \U "invalid escape" must be
        // REJECTED loudly, not half-parsed).
        let cfg: AppConfig = serde_json::from_str(
            r#"{
              "sandbox_name": "pi-ai",
              "mount_paths": ["C:\\Users\\ele\\Tea", "C:\\Users\\ele\\Desktop:ro"],
              "zot_repo": "zot.byte.art/blackbox/pi-kit",
              "kit_fallback_tag": "",
              "services": { "pageant": true, "bridge": true, "notify": true },
              "window": null
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.mount_paths.len(), 2, "got {:?}", cfg.mount_paths);
    }
}
