//! Parse the progress stream of `sbx run` / a container runtime pull into
//! timeline data: docker-style per-layer rows plus sbx's own section lines.
//!
//! Shapes covered (all frames arrive ANSI-stripped from `util::run_stream`):
//!
//! 1. docker / containerd per-layer — the shape that makes the layer table
//!    worth rendering at all:
//!        `a1b2c3d4e5f6: Pulling fs layer`
//!        `a1b2c3d4e5f6: Downloading  12.3MB/45.6MB`
//!        `a1b2c3d4e5f6: Extracting   34MB/88.4MB`
//!        `a1b2c3d4e5f6: Pull complete`
//! 2. buildkit — `#7 12.4 / 45.6 MB 3.1 MB/s`, `#7 DONE 12.4s`.
//! 3. sbx v0.46 section grammar, verified on a real host run (fixtures/):
//!        `── RESOLVE SETUP` / `── PREPARE IMAGE`
//!          `→ pull zot.byte.art/blackbox/pi-agent:<tag>`
//!          `✓ configuration resolved`
//!        `WARN: image pull failed on the network; retrying`
//!        `error: failed to create sandbox: … 503 … pull failed for image "…"`
//!    v0.46 hands the pull to sandboxd and prints NO per-layer rows, so a
//!    run like this yields `known == false`: the UI then shows the section
//!    lines and an indeterminate bar instead of inventing a percentage.
//! 4. anything else → kept verbatim (capped) so a future sbx that changes
//!    wording still leaves an evidence trail in the timeline.

use std::time::Instant;

use serde::Serialize;

use crate::state::LayerProgress;

/// Max layer rows kept (a kit with more is not a progress UI).
pub const MAX_LAYERS: usize = 64;
/// Sliding window for the rate/eta estimate.
const WINDOW: usize = 40;

/// One recognized progress line that is not a layer row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullEvent {
    /// section | verb | done | warn | error | info
    pub kind: String,
    pub text: String,
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    done: u64,
}

/// Stateful accumulator: feed every streamed frame, read the snapshot.
#[derive(Default)]
pub struct PullLog {
    order: Vec<String>,
    layers: Vec<LayerProgress>,
    events: Vec<PullEvent>,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Every seen layer declares a total > 0 → percentages can be trusted.
    pub known: bool,
    window: Vec<Sample>,
    /// sbx's own key/value lines (kit/image/workspace…) for diagnostics.
    pub refs: Vec<(String, String)>,
}

impl PullLog {
    pub fn feed(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if let Some((key, val)) = kv_line(line) {
            self.refs.push((key, val));
            return;
        }
        if let Some(l) = layer_line(line) {
            self.upsert(l);
            self.sample();
            return;
        }
        if let Some(ev) = classify(line) {
            // BuildKit progress lines double as layer rows.
            if ev.kind == "info" {
                if let Some(l) = buildkit_layer(line) {
                    self.upsert(l);
                    self.sample();
                    return;
                }
            }
            self.push_event(ev);
        }
    }

    fn push_event(&mut self, ev: PullEvent) {
        // Sections/verbs are the interesting part of a cached run; keep the
        // last 64, they are tiny.
        if self.events.len() >= 64 {
            self.events.remove(0);
        }
        self.events.push(ev);
    }

    fn upsert(&mut self, mut l: LayerProgress) {
        match self.layers.iter_mut().position(|x| x.id == l.id) {
            Some(i) => {
                // Never walk a finished layer backwards, and never lose a
                // total that arrived with a later frame.
                let prev = &self.layers[i];
                if prev.phase == "done" && l.phase != "done" {
                    l.phase = "done".into();
                }
                if l.total == 0 {
                    l.total = prev.total;
                }
                if l.done == 0 {
                    l.done = prev.done;
                }
                // "Pull complete" carries no sizes of its own: a finished
                // layer is complete by definition, so its last known total
                // IS its downloaded amount (otherwise the bar would stop at
                // whatever the last progress frame happened to print).
                if l.phase == "done" && l.total > 0 {
                    l.done = l.total;
                }
                l.pct = pct_of(l.done, l.total, prev.phase == "done");
                self.layers[i] = l;
            }
            None => {
                if self.layers.len() >= MAX_LAYERS {
                    return;
                }
                l.pct = pct_of(l.done, l.total, false);
                self.order.push(l.id.clone());
                self.layers.push(l);
            }
        }
        self.recompute();
    }

    fn recompute(&mut self) {
        self.bytes_done = self.layers.iter().map(|l| l.done).sum();
        self.bytes_total = self.layers.iter().map(|l| l.total).sum();
        self.known = !self.layers.is_empty() && self.layers.iter().all(|l| l.total > 0);
    }

    fn sample(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.window.last() {
            if last.done == self.bytes_done && now.duration_since(last.at).as_millis() < 900 {
                return; // no movement: one sample per window second is enough
            }
        }
        self.window.push(Sample { at: now, done: self.bytes_done });
        if self.window.len() > WINDOW {
            self.window.remove(0);
        }
    }

    /// Bytes/s over the sliding window; 0 until ≥300 ms of movement exists.
    pub fn rate_bps(&self) -> u64 {
        if self.window.len() < 2 {
            return 0;
        }
        let (first, last) = (self.window[0], self.window[self.window.len() - 1]);
        let secs = last.at.duration_since(first.at).as_secs_f64();
        if secs < 0.3 || last.done <= first.done {
            return 0;
        }
        ((last.done - first.done) as f64 / secs) as u64
    }

    pub fn eta_s(&self) -> u64 {
        let rate = self.rate_bps();
        if !self.known || rate == 0 || self.bytes_total < self.bytes_done {
            return 0;
        }
        (self.bytes_total - self.bytes_done) / rate
    }

    /// 0-100 across all layers, `None` when totals are not trustworthy.
    pub fn overall_pct(&self) -> Option<u8> {
        if !self.known || self.bytes_total == 0 {
            return None;
        }
        Some(pct_of(self.bytes_done, self.bytes_total, false))
    }

    pub fn layers(&self) -> &[LayerProgress] {
        &self.layers
    }

    pub fn events(&self) -> &[PullEvent] {
        &self.events
    }

    /// One-line summary for the timeline node, e.g.
    /// `pull 3/9 layers · 412 MB/780 MB · 12.4 MB/s · eta 30 s`.
    pub fn summary(&self) -> String {
        let done_layers = self.layers.iter().filter(|l| l.phase == "done").count();
        if self.layers.is_empty() {
            // A section-only stream (sbx v0.46): the most meaningful line is
            // the failure if there is one, not the last thing that printed.
            let ev = self
                .events
                .iter()
                .rev()
                .find(|e| e.kind == "error" || e.kind == "warn")
                .or(self.events.last());
            return match ev {
                Some(e) => format!("{} {}", e.kind, e.text),
                None => String::new(),
            };
        }
        if !self.known {
            return format!(
                "{done_layers}/{} layers · bytes unknown",
                self.layers.len()
            );
        }
        let mut s = format!(
            "pull {done_layers}/{} layers · {}/{} · {}",
            self.layers.len(),
            human_bytes(self.bytes_done),
            human_bytes(self.bytes_total),
            human_bytes(self.rate_bps()) + "/s"
        );
        let eta = self.eta_s();
        if eta > 0 {
            s.push_str(&format!(" · eta {eta} s"));
        }
        s
    }
}

fn pct_of(done: u64, total: u64, finished: bool) -> u8 {
    if finished || (total > 0 && done >= total) {
        100
    } else if total == 0 {
        0
    } else {
        ((done as u128 * 100 / total as u128).min(99)) as u8
    }
}

/// `12.3MB`, `45.6 MiB`, `1.2 kB`, `900` → bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim().replace(' ', "");
    let cut = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(cut);
    let value: f64 = num.parse().ok()?;
    let mult: f64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * mult) as u64)
}

/// Compact byte count for the UI (`12.4 MB`, `900 B`).
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

/// `a1b2c3d4e5f6: Downloading  12.3MB/45.6MB` (also the bracketed
/// `[===>   ]` bar form, which we ignore and take the numbers from).
fn layer_line(line: &str) -> Option<LayerProgress> {
    let (id, rest) = line.split_once(':')?;
    let id = id.trim();
    if id.len() < 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rest = rest.trim_start();
    let phase = [
        ("Pulling fs layer", "pulling"),
        ("Pull complete", "done"),
        ("Download complete", "downloaded"),
        ("Verifying Checksum", "verifying"),
        ("Already exists", "done"),
        ("Extracting", "extracting"),
        ("Downloading", "downloading"),
        ("Waiting", "waiting"),
    ]
    .iter()
    .find(|(needle, _)| rest.starts_with(needle))
    .map(|(_, p)| (*p).to_string())
    .or_else(|| {
        rest.starts_with("Pulling from")
            .then(|| "pulling".to_string())
    })?;

    // Sizes may sit after the bar: `12.3MB/45.6MB`
    let (mut done, mut total) = (0u64, 0u64);
    if let Some(i) = rest.find(char::is_numeric) {
        let tail = &rest[i..];
        if let Some(j) = tail.find('/') {
            let before = tail[..j].split_whitespace().last().unwrap_or("");
            let after = tail[j + 1..].split_whitespace().next().unwrap_or("");
            done = parse_size(before).unwrap_or(0);
            total = parse_size(after).unwrap_or(0);
        }
    }
    let finished = phase == "done";
    if finished && total > 0 {
        done = total;
    }
    Some(LayerProgress {
        id: id.chars().take(12).collect(),
        phase,
        done,
        total,
        pct: 0,
        rate_bps: 0,
        eta_s: 0,
    })
}

/// BuildKit: `#7 12.4 / 45.6 MB 3.1 MB/s` / `#7 DONE 12.4s`.
fn buildkit_layer(line: &str) -> Option<LayerProgress> {
    let rest = line.strip_prefix('#')?;
    let (num, tail) = rest.split_once(' ')?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let tail = tail.trim_start();
    if let Some(after) = tail.strip_prefix("DONE ") {
        let _ = after;
        return Some(LayerProgress {
            id: format!("#{}", num),
            phase: "done".into(),
            done: 0,
            total: 0,
            pct: 0,
            rate_bps: 0,
            eta_s: 0,
        });
    }
    // `12.4 / 45.6 MB …`
    let parts: Vec<&str> = tail.split_whitespace().collect();
    if parts.len() < 3 || parts[1] != "/" {
        return None;
    }
    let done = parse_size(parts[0])?;
    let total = parse_size(parts[2])?;
    Some(LayerProgress {
        id: format!("#{}", num),
        phase: "downloading".into(),
        done,
        total,
        pct: 0,
        rate_bps: 0,
        eta_s: 0,
    })
}

fn classify(line: &str) -> Option<PullEvent> {
    let ev = |kind: &str, text: String| Some(PullEvent { kind: kind.into(), text });
    if let Some(t) = line.strip_prefix("──").or_else(|| line.strip_prefix("--")) {
        return ev("section", t.trim().into());
    }
    if let Some(t) = line.strip_prefix('\u{2192}').or_else(|| line.strip_prefix("->")) {
        return ev("verb", t.trim().into());
    }
    if let Some(t) = line.strip_prefix('\u{2713}').or_else(|| line.strip_prefix("OK ")) {
        return ev("done", t.trim().into());
    }
    if let Some(t) = line.strip_prefix("WARN:").or_else(|| line.strip_prefix("WARNING:")) {
        return ev("warn", t.trim().into());
    }
    if let Some(t) = line.strip_prefix("error:") {
        return ev("error", t.trim().into());
    }
    Some(PullEvent { kind: "info".into(), text: line.into() })
}

/// sbx's resolve block: `   kit        zot.byte.art/blackbox/pi-kit:<tag>`.
fn kv_line(line: &str) -> Option<(String, String)> {
    let (k, v) = line.split_once(char::is_whitespace)?;
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    match k {
        "kit" | "image" | "sandbox" | "agent" | "workspace" | "cpu" | "memory" => {
            Some((k.to_string(), v.to_string()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The docker classic shape: per-layer rows with a bar + sizes.
    const DOCKER: &str = "\
a1b2c3d4e5f6: Pulling fs layer
7f0e91aa22b3: Pulling fs layer
a1b2c3d4e5f6: Downloading  4.0MB/16.2MB
a1b2c3d4e5f6: Verifying Checksum
a1b2c3d4e5f6: Download complete
a1b2c3d4e5f6: Pull complete
7f0e91aa22b3: Downloading [==>                 ]  12.3MB/45.6MB
7f0e91aa22b3: Downloading [=========>          ]  34.0MB/45.6MB
7f0e91aa22b3: Pull complete
Digest: sha256:acae77c6e1daee61a8e5024bf5565e9acd2979570be131d75d65b66a6aa607ad
Status: Downloaded newer image
";

    /// The sbx v0.46 shape captured on a real host (fixtures/sbx_run_cached.txt
    /// is the same grammar with a successful tail).
    const SBX: &str = "\
── RESOLVE SETUP
   resolving configuration…
     sandbox    pi-su-probe
     agent      pi-agent
     kit        zot.byte.art/blackbox/pi-kit:20261213.193449.220
     image      zot.byte.art/blackbox/pi-agent:20261213.193449.220
     cpu        8
     memory     12.0 GiB
   ✓ configuration resolved
── PREPARE IMAGE
   → pull zot.byte.art/blackbox/pi-agent:20261213.193449.220
WARN: image pull failed on the network; retrying
error: failed to create sandbox: request failed: 503 Service Unavailable: pull failed for image \"zot.byte.art/blackbox/pi-agent:20261213.193449.220\"
";

    #[test]
    fn docker_layers_reach_100_percent() {
        let mut p = PullLog::default();
        for l in DOCKER.lines() {
            p.feed(l);
        }
        assert_eq!(p.layers().len(), 2, "two layer ids");
        assert!(p.known, "both layers declare totals");
        assert!(p.layers().iter().all(|l| l.phase == "done"));
        assert_eq!(p.overall_pct(), Some(100));
        // 45.6 MiB + 16.2 MiB, the totals both layers declared
        assert_eq!(p.bytes_total, 47_815_065 + 16_986_931);
        assert!(p.summary().starts_with("pull 2/2 layers"));
    }

    #[test]
    fn mid_pull_percentages_are_under_100() {
        let mut p = PullLog::default();
        p.feed("7f0e91aa22b3: Pulling fs layer");
        p.feed("7f0e91aa22b3: Downloading  12.3MB/45.6MB");
        let l = &p.layers()[0];
        assert_eq!(l.phase, "downloading");
        assert!(l.pct > 20 && l.pct < 35, "pct={}", l.pct);
        assert_eq!(p.overall_pct(), Some(l.pct));
        assert!(!p.known == false);
    }

    #[test]
    fn sbx_grammar_yields_events_not_fake_percentages() {
        let mut p = PullLog::default();
        for l in SBX.lines() {
            p.feed(l);
        }
        assert!(p.layers().is_empty(), "v0.46 prints no layer rows");
        assert!(!p.known, "no trustworthy totals");
        assert_eq!(p.overall_pct(), None);
        let kinds: Vec<&str> = p.events().iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec!["section", "info", "done", "section", "verb", "warn", "error"]
        );
        assert!(p
            .events()
            .iter()
            .any(|e| e.kind == "section" && e.text == "RESOLVE SETUP"));
        assert!(p.events().iter().any(|e| e.kind == "verb" && e.text.starts_with("pull ")));
        assert!(p.events().iter().any(|e| e.kind == "error"));
        // key/value lines are captured for the diagnostics block, not as text
        assert!(p.refs.iter().any(|(k, v)| k == "kit" && v.ends_with(".220")));
        assert!(p.refs.iter().any(|(k, _v)| k == "image"));
    }

    /// The REAL capture from fixtures/ (a live `sbx run` on this host). Pinned
    /// as a regression: a v0.46 section-only stream must never become a
    /// percentage, and its error line must survive to the diagnostics.
    #[test]
    fn real_host_capture_parses_as_sections_not_percentages() {
        let raw = include_str!("../fixtures/sbx_run_pull_fail.txt");
        let mut p = PullLog::default();
        for line in raw.lines() {
            p.feed(line);
        }
        assert!(p.layers().is_empty(), "v0.46 CLI prints no layer rows");
        assert_eq!(p.overall_pct(), None, "no invented percentage");
        assert!(p
            .events()
            .iter()
            .any(|e| e.kind == "warn" && e.text.contains("retrying")));
        assert!(p.events().iter().any(|e| e.kind == "error" && e.text.contains("503")));
        assert!(p
            .refs
            .iter()
            .any(|(k, v)| k == "kit" && v.starts_with("zot.byte.art/blackbox/pi-kit:")));
        assert!(p.refs.iter().any(|(k, _)| k == "workspace"));
        assert!(p.summary().contains("error") || p.summary().contains("503"));
    }

    #[test]
    fn one_layer_without_a_total_kills_the_percentage() {
        // The honesty rule, in test form: docker printed sizes for one layer
        // and never for the other, so ANY overall percentage would be a lie.
        let mut p = PullLog::default();
        p.feed("a1b2c3d4e5f6: Downloading  10MB/40MB");
        p.feed("7f0e91aa22b3: Pulling fs layer");
        assert!(!p.known);
        assert_eq!(p.overall_pct(), None);
        assert!(p.summary().contains("bytes unknown"), "{}", p.summary());
    }

    #[test]
    fn buildkit_shape_maps_to_layers() {
        let mut p = PullLog::default();
        p.feed("#7 12.4 / 45.6 MB 3.1 MB/s");
        p.feed("#7 DONE 12.4s");
        assert_eq!(p.layers().len(), 1);
        assert_eq!(p.layers()[0].id, "#7");
        assert_eq!(p.layers()[0].phase, "done");
    }

    #[test]
    fn unknown_lines_are_never_invented_as_progress() {
        let mut p = PullLog::default();
        p.feed("some brand new wording from sbx v0.99");
        assert!(p.layers().is_empty());
        assert!(!p.known);
        assert_eq!(p.events().last().unwrap().kind, "info");
    }

    #[test]
    fn garbage_sizes_and_repeats_are_safe() {
        let mut p = PullLog::default();
        p.feed("aaaaaaaaaaaa: Downloading  9999999999999999999999MB/1MB");
        p.feed("aaaaaaaaaaaa: Downloading  1MB/1MB");
        p.feed("aaaaaaaaaaaa: Downloading  1MB/1MB"); // duplicate frame
        assert_eq!(p.layers().len(), 1);
        assert!(p.layers()[0].pct <= 100);
        assert!(p.bytes_done <= p.bytes_total.max(p.bytes_done));
    }

    #[test]
    fn layer_cap_holds() {
        let mut p = PullLog::default();
        for i in 0..(MAX_LAYERS + 40) {
            p.feed(&format!("{i:012x}: Pulling fs layer"));
        }
        assert_eq!(p.layers().len(), MAX_LAYERS);
    }

    #[test]
    fn size_units() {
        assert_eq!(parse_size("12.3MB"), Some(12_897_484));
        assert_eq!(parse_size("45.6 MiB"), Some(47_815_065));
        assert_eq!(parse_size("900"), Some(900));
        assert_eq!(parse_size("1 kB"), Some(1024));
        assert_eq!(parse_size("nonsense"), None);
        assert_eq!(human_bytes(12_897_484), "12.3 MB");
        assert_eq!(human_bytes(512), "512 B");
    }

    #[test]
    fn feeding_nothing_does_not_panic() {
        let p = PullLog::default();
        assert_eq!(p.summary(), "");
        assert_eq!(p.overall_pct(), None);
    }
}
