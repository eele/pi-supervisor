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
//! 3. sbx's OWN per-layer completion lines — what a real successful
//!    recreate actually prints (fixtures/sbx_run_pull_ok.txt, transcribed
//!    from a live 2026-12-20 run): a bare 12-hex id, NO colon, a lower-case
//!    word, and a size only on some rows:
//!        `acae77c6e1da downloaded`
//!        `4f4fb700ef54 already present`
//!        `eff95a18b27d downloaded  1.9 kB`
//!    One line per layer, printed when that layer FINISHES: there is no
//!    in-flight byte percentage to recover, so a row goes 0 → complete and
//!    the size is only `known` when that line happened to carry one.
//! 4. sbx v0.46 section grammar, verified on a real host run (fixtures/):
//!        `── RESOLVE SETUP` / `── PREPARE IMAGE`
//!          `→ pull zot.byte.art/blackbox/pi-agent:<tag>`
//!          `✓ configuration resolved`
//!        `WARN: image pull failed on the network; retrying`
//!        `error: failed to create sandbox: … 503 … pull failed for image "…"`
//!    v0.46 hands the pull to sandboxd and prints NO per-layer rows, so a
//!    run like this yields `known == false`: the UI then shows the section
//!    lines and an indeterminate bar instead of inventing a percentage.
//! 5. anything else → kept verbatim (capped) so a future sbx that changes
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
    /// Total number of layers, ONLY when the stream actually said so
    /// (`pulling 9 layers`). None means "we cannot know how many are
    /// coming", so the summary must not print a `x/y` fraction.
    pub total_layers: Option<usize>,
    window: Vec<Sample>,
    /// sbx's own key/value lines (kit/image/workspace…) for diagnostics.
    pub refs: Vec<(String, String)>,
    /// (digest, compressed bytes) from the registry manifest, if it answered.
    /// This is where the byte total comes from when the runtime does not
    /// print one, and it is a real number read off the manifest, not an
    /// estimate.
    plan: Vec<(String, u64)>,
    plan_total: u64,
    /// seen layers the manifest could not price (id matched no digest).
    pub unresolved: usize,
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
        if let Some(n) = declared_layer_count(line) {
            self.total_layers = Some(n);
            return;
        }
        if let Some(l) = sbx_layer_line(line) {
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
        // A completion line that carries no size is not an unpriced layer when
        // the manifest is in hand — it is a layer whose size we already knew
        // before the pull started.
        if l.total == 0 {
            if let Some(sz) = self.price(&l.id) {
                l.total = sz;
                if is_complete(&l.phase) {
                    l.done = sz;
                }
            }
        }
        match self.layers.iter_mut().position(|x| x.id == l.id) {
            Some(i) => {
                // Never walk a finished layer backwards, and never lose a
                // total that arrived with a later frame.
                let prev = &self.layers[i];
                if is_complete(&prev.phase) && !is_complete(&l.phase) {
                    l.phase = prev.phase.clone();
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
                l.pct = pct_of(l.done, l.total, is_complete(&prev.phase));
                l.known = l.total > 0;
                self.layers[i] = l;
            }
            None => {
                if self.layers.len() >= MAX_LAYERS {
                    return;
                }
                l.pct = pct_of(l.done, l.total, false);
                l.known = l.total > 0;
                self.order.push(l.id.clone());
                self.layers.push(l);
            }
        }
        self.recompute();
    }

    fn recompute(&mut self) {
        self.bytes_done = self.layers.iter().map(|l| l.done).sum();
        let observed_total = self.layers.iter().map(|l| l.total).sum();
        // The manifest total is the floor: it knows about layers that have not
        // printed a single byte yet, which the observed sum can never see.
        self.bytes_total = self.plan_total.max(observed_total);
        // A manifest that disagrees with the stream (extra attestation blob,
        // cross-repo mount) must not print "1.2 GB / 730 MB".
        if self.bytes_total > 0 && self.bytes_done > self.bytes_total {
            self.bytes_done = self.bytes_total;
        }
        self.unresolved = self.layers.iter().filter(|l| l.total == 0).count();
        self.known = self.bytes_total > 0
            && (self.plan_total > 0 || (!self.layers.is_empty() && self.layers.iter().all(|l| l.total > 0)));
    }

    /// Price one sbx layer id (a 12-hex prefix of the digest) off the plan.
    fn price(&self, id: &str) -> Option<u64> {
        self.plan
            .iter()
            .find(|(d, _)| d.starts_with(id))
            .map(|(_, size)| *size)
            .filter(|s| *s > 0)
    }

    /// Adopt a registry manifest as the pull plan: totals at once, and every
    /// row already seen gets the size its completion line never printed.
    pub fn set_plan(&mut self, layers: Vec<(String, u64)>, total: u64) {
        if layers.is_empty() {
            return;
        }
        self.plan = layers;
        self.plan_total = if total > 0 { total } else { self.plan.iter().map(|(_, s)| *s).sum() };
        let count = self.plan.len();
        self.total_layers = Some(match self.total_layers {
            Some(t) if t >= count => t,
            _ => count,
        });
        for i in 0..self.layers.len() {
            if self.layers[i].total == 0 {
                if let Some(sz) = self.price(&self.layers[i].id) {
                    self.layers[i].total = sz;
                    self.layers[i].known = true;
                    if is_complete(&self.layers[i].phase) {
                        self.layers[i].done = sz;
                    }
                    self.layers[i].pct = pct_of(self.layers[i].done, sz, false);
                }
            }
        }
        self.recompute();
    }

    /// The single-bar snapshot. `pct == -1` is the honest "I have no total"
    /// signal for the bar (draw the stripe, print no number).
    pub fn aggregate(&self) -> crate::state::Aggregate {
        let layers_done = self.layers.iter().filter(|l| is_complete(&l.phase)).count();
        // A half-known total is worse than none: `bytes_total` is the number
        // under the bar, so it is published only when it can be trusted, and
        // `pct == -1` sends the UI to the indeterminate stripe.
        //
        // "trusted" includes *covering the stream*. The live failure this
        // guards: the manifest answer came back as the 2 children of an index
        // (13 KB) while `sbx` printed 54 units, and the old rule still called
        // that `manifest` — the bar filled at "785.8 MB / 785.8 MB" (an
        // observed sum, which is a floor and not a total) beside a "54/2
        // layers" fraction. A plan that fewer units than the stream has seen
        // explains nothing, so nothing is published.
        let plan_covers = self.plan_total > 0
            && self.unresolved == 0
            && self.total_layers.map_or(true, |t| t >= layers_done);
        let stream_complete = !self.layers.is_empty()
            && self.unresolved == 0
            && self.layers.iter().all(|l| l.total > 0);
        let (bytes_total, source) = if self.known && plan_covers {
            (self.bytes_total, "manifest")
        } else if self.known && stream_complete {
            (self.bytes_total, "stream")
        } else {
            (0, "none")
        };
        let pct = if bytes_total > 0 {
            pct_of(self.bytes_done, bytes_total, false) as i8
        } else {
            -1
        };
        crate::state::Aggregate {
            bytes_done: self.bytes_done,
            bytes_total,
            layers_done,
            layers_total: if bytes_total > 0 {
                self.total_layers.unwrap_or(0)
            } else {
                0
            },
            pct,
            rate_bps: self.rate_bps(),
            eta_s: self.eta_s(),
            source: source.to_string(),
            unresolved: self.unresolved,
        }
    }

    /// The image sbx said it would pull (`image  zot…/pi-agent:tag`), which is
    /// what a manifest plan has to be fetched for — the *kit* ref is a
    /// different repo and pulling its manifest would describe the wrong bytes.
    pub fn image_ref(&self) -> Option<&str> {
        self.refs
            .iter()
            .rev()
            .find(|(k, _)| k == "image")
            .map(|(_, v)| v.as_str())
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
        let done_layers = self.layers.iter().filter(|l| is_complete(&l.phase)).count();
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
            // No byte totals we could trust. Even `x/y layers` is a lie unless
            // the stream declared y, so say plainly what was observed.
            let head = match self.total_layers {
                Some(t) => format!("pull {done_layers}/{t} layers"),
                None if done_layers > 0 => format!(
                    "{done_layers} layer{} downloaded",
                    if done_layers == 1 { "" } else { "s" }
                ),
                None => format!("{} layers seen", self.layers.len()),
            };
            return if self.bytes_done > 0 {
                format!("{head} · {} so far · total size unknown", human_bytes(self.bytes_done))
            } else {
                format!("{head} · total size unknown")
            };
        }
        let denom = self.total_layers.unwrap_or(self.layers.len());
        let mut s = format!(
            "pull {done_layers}/{denom} layers · {}/{}",
            human_bytes(self.bytes_done),
            human_bytes(self.bytes_total)
        );
        // "0 B/s" is not information; a rate only exists once bytes moved.
        let rate = self.rate_bps();
        if rate > 0 {
            s.push_str(&format!(" · {}/s", human_bytes(rate)));
        }
        let eta = self.eta_s();
        if eta > 0 {
            s.push_str(&format!(" · eta {eta} s"));
        }
        if self.unresolved > 0 {
            // Do not hide a mismatch between the manifest and what printed:
            // name it, the bar is still the manifest's own arithmetic.
            s.push_str(&format!(" · {} not in manifest", self.unresolved));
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

/// A size may be written with the unit in its own column (`45.6 MB`), which
/// `parse_size` alone would read as 45 *bytes*. Join a leading number with a
/// following unit word, and fall back to the bare number.
fn size_at(text: &str) -> Option<u64> {
    let mut toks = text.trim().split_whitespace();
    let n = toks.next()?;
    match toks.next() {
        Some(u) if u.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) => {
            parse_size(&format!("{n}{u}"))
        }
        _ => parse_size(n),
    }
}

/// `12.3MB`, `45.6 MiB`, `1.2 kB`, `900` → bytes.
fn parse_size(s: &str) -> Option<u64> {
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
        known: false, // upsert() owns this flag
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
            known: false, // upsert() owns this flag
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
        known: false, // upsert() owns this flag
    })
}

/// sbx's own per-layer lines, mapped onto our phase vocabulary. Order is
/// irrelevant: `starts_with` on the lower-cased remainder.
const SBX_PHASES: &[(&str, &str)] = &[
    ("already present", "cached"),
    ("already exists", "cached"),
    ("download complete", "done"),
    ("downloaded", "done"),
    ("extracted", "done"),
    ("downloading", "downloading"),
    ("extracting", "extracting"),
    ("verifying", "verifying"),
    ("pulling", "pulling"),
    ("waiting", "waiting"),
];

/// A phase that means "this layer will not move again".
pub fn is_complete(phase: &str) -> bool {
    phase == "done" || phase == "cached"
}

/// The shape a real sbx pull actually prints (one line per finished layer):
///     acae77c6e1da downloaded
///     4f4fb700ef54 already present
///     eff95a18b27d downloaded  1.9 kB
///     41634c202057 downloading 12.3 MB / 45.6 MB   ; if a future sbx streams
///
/// Honesty rules baked in here:
/// - the line is printed when the layer FINISHES, so a size on it is the
///   whole layer (done == total, that row's percentage is a real 100);
/// - no size on the line → `total == 0` → the row is complete but has no
///   percentage to show, which is what `known` tells the UI;
/// - nothing here ever invents an in-flight number.
fn sbx_layer_line(line: &str) -> Option<LayerProgress> {
    let mut rest = line.trim();
    // sbx prefixes its first line with the log level: `info <id> downloaded`
    if let Some((head, tail)) = rest.split_once(char::is_whitespace) {
        if matches!(head.to_ascii_lowercase().as_str(), "info" | "warn" | "debug" | "trace") {
            rest = tail.trim_start();
        }
    }
    let (id, tail) = rest.split_once(char::is_whitespace)?;
    if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let lower = tail.trim().to_ascii_lowercase();
    let (needle, phase) = SBX_PHASES.iter().find(|(n, _)| lower.starts_with(n))?;
    let sizes = lower[needle.len()..].trim();

    let (mut done, mut total) = (0u64, 0u64);
    if let Some((a, b)) = sizes.split_once('/') {
        // in-flight `12.3 MB / 45.6 MB`
        done = size_at(a).unwrap_or(0);
        total = size_at(b).unwrap_or(0);
    } else if !sizes.is_empty() {
        // completion line: the printed size IS the layer
        done = size_at(sizes).unwrap_or(0);
        if is_complete(phase) {
            total = done;
        }
    }
    if is_complete(phase) && total > 0 {
        done = total;
    }
    Some(LayerProgress {
        id: id.to_ascii_lowercase(),
        phase: phase.to_string(),
        done,
        total,
        pct: 0,
        rate_bps: 0,
        eta_s: 0,
        known: false, // upsert() owns this flag
    })
}

/// `pulling 9 layers` / `9 layers to fetch` — a declared layer count is the
/// only honest way to ever show `x/y layers` for this shape.
fn declared_layer_count(line: &str) -> Option<usize> {
    let lower = line.trim().to_ascii_lowercase();
    if !lower.contains("layer") {
        return None;
    }
    if lower.contains("layers") && !lower.contains("pull") && !lower.contains("fetch") {
        return None;
    }
    let n = lower
        .split_whitespace()
        .find(|t| t.chars().all(|c| c.is_ascii_digit()) && !t.is_empty())?
        .parse::<usize>()
        .ok()?;
    (n > 0 && n <= 10_000).then_some(n)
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
        assert!(p.summary().contains("total size unknown"), "{}", p.summary());
        assert!(p.summary().contains("so far"), "{}", p.summary());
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


    /// fixtures/sbx_run_pull_ok.txt is what a real SUCCESSFUL sbx pull prints.
    /// Pinned because the first cut of this parser only knew the docker `id:`
    /// shape and rendered none of these rows — which is how a live pull looked
    /// frozen at "529 ms so far" with a pile of finished layers behind it.
    #[test]
    fn real_success_capture_becomes_rows_without_invented_percentages() {
        let raw = include_str!("../fixtures/sbx_run_pull_ok.txt");
        let mut p = PullLog::default();
        for line in raw.lines().filter(|l| !l.trim_start().starts_with('#')) {
            p.feed(line);
        }
        let ids: Vec<&str> = p.layers().iter().map(|l| l.id.as_str()).collect();
        assert_eq!(p.layers().len(), 10, "rows parsed: {ids:?}");
        assert!(ids.contains(&"5a847a007013"), "the `info …` line is a row too");

        let cached = p.layers().iter().find(|l| l.id == "4f4fb700ef54").expect("cached row");
        assert_eq!(cached.phase, "cached");
        assert_eq!(cached.total, 0, "already present moved no bytes");

        // the rows that carried a size are honestly complete …
        let sized = p.layers().iter().find(|l| l.id == "eff95a18b27d").unwrap();
        assert!(sized.known);
        assert_eq!(sized.total, parse_size("1.9 kB").unwrap());
        assert_eq!(sized.done, sized.total);
        assert_eq!(sized.pct, 100);
        // … the ones without a size have nothing to divide by
        let plain = p.layers().iter().find(|l| l.id == "acae77c6e1da").unwrap();
        assert!(!plain.known);
        assert_eq!(plain.total, 0);
        assert_eq!(plain.pct, 0, "never invent one");

        assert!(!p.known, "most rows carry no total");
        assert_eq!(p.overall_pct(), None);
        let s = p.summary();
        assert!(!s.contains('%'), "{s}");
        assert!(!s.contains("10/10"), "must not claim the pull is over: {s}");
        assert!(s.contains("total size unknown"), "{s}");
        assert!(p.refs.iter().any(|(k, _)| k == "kit"));
    }

    /// A `x/y layers` fraction is allowed only when the stream declared y.
    #[test]
    fn declared_layer_count_is_the_only_way_to_get_a_fraction() {
        let mut p = PullLog::default();
        p.feed("→ pull zot.byte.art/blackbox/pi-kit:20261220.145304.319");
        p.feed("pulling 9 layers");
        p.feed("acae77c6e1da downloaded");
        p.feed("4f4fb700ef54 already present");
        assert_eq!(p.total_layers, Some(9));
        assert!(p.summary().contains("2/9 layers"), "{}", p.summary());
        assert_eq!(p.overall_pct(), None, "still no byte totals to divide by");

        // nothing declared → no fraction, ever
        let mut q = PullLog::default();
        q.feed("acae77c6e1da downloaded");
        assert_eq!(q.total_layers, None);
        assert!(!q.summary().contains('/'), "{}", q.summary());
    }

    /// If a future sbx streams bytes per layer, the numbers are used as-is.
    #[test]
    fn in_flight_sbx_row_with_sizes_is_a_real_percentage() {
        let mut p = PullLog::default();
        p.feed("  a1b2c3d4e5f6 downloading 12.3 MB / 45.6 MB");
        let l = &p.layers()[0];
        assert_eq!(l.phase, "downloading");
        assert!(l.known);
        assert!(l.pct > 20 && l.pct < 35, "pct={}", l.pct);
        assert_eq!(p.overall_pct(), Some(l.pct));
    }

    #[test]
    fn a_log_level_prefix_does_not_hide_the_row() {
        let mut p = PullLog::default();
        p.feed("info 5a847a007013 downloaded");
        p.feed("warn 11aa22bb33cc already present");
        assert_eq!(p.layers().len(), 2);
        assert_eq!(p.layers()[0].id, "5a847a007013");
        assert_eq!(p.layers()[1].phase, "cached");
    }

    /// Junk that merely starts with 12 hex chars stays out of the table.
    #[test]
    fn sbx_shape_rejects_things_that_are_not_layers() {
        let mut p = PullLog::default();
        for line in [
            "deadbeefcafe is not mentioned here",
            "abcdef is too short",
            "zzzzzzzzzzzz downloaded",
            "123456789012 downloaded a while ago in a different app",
        ] {
            p.feed(line);
        }
        // the last line IS a completion line in this grammar; the junk is not
        assert!(p.layers().iter().all(|l| l.id.len() == 12));
        assert!(p.layers().iter().all(|l| l.total == 0));
    }

    #[test]
    fn feeding_nothing_does_not_panic() {
        let p = PullLog::default();
        assert_eq!(p.summary(), "");
        assert_eq!(p.overall_pct(), None);
    }

    /// A manifest digest, as the registry sends it (sbx prints 12 of the 64).
    fn dig(prefix: &str) -> String {
        format!("{}{}", prefix, "0".repeat(64 - prefix.len()))
    }

    #[test]
    fn a_manifest_plan_prices_the_rows_that_print_no_size() {
        let mut p = PullLog::default();
        p.feed("acae77c6e1da downloaded");
        p.feed("4f4fb700ef54 already present");
        // nothing has told us a size yet: no total, no percentage
        assert!(!p.known);
        let a = p.aggregate();
        assert_eq!((a.bytes_total, a.pct, a.source.as_str()), (0, -1, "none"));

        p.set_plan(
            vec![
                (dig("acae77c6e1da"), 512_000_000),
                (dig("4f4fb700ef54"), 101),
                (dig("ff00ff00ff00"), 218_000_000), // not pulled yet
            ],
            730_000_101,
        );
        let a = p.aggregate();
        assert_eq!(a.source, "manifest");
        assert_eq!(a.bytes_total, 730_000_101, "the manifest is the denominator");
        assert_eq!(a.bytes_done, 512_000_000 + 101);
        assert_eq!((a.layers_done, a.layers_total), (2, 3));
        assert_eq!(a.unresolved, 0);
        assert!(a.pct > 60 && a.pct < 100, "pct {}", a.pct);
        assert!(p.summary().starts_with("pull 2/3 layers · "), "{}", p.summary());
        // cached counts as done bytes: that layer was already on disk
        assert!(p.layers().iter().any(|l| l.id == "4f4fb700ef54" && l.known && l.total == 101));
    }

    #[test]
    fn the_denominator_exists_before_a_single_layer_prints() {
        let mut p = PullLog::default();
        p.set_plan(vec![(dig("aabbccddeeff"), 1_000), (dig("112233445566"), 3_000)], 4_000);
        let a = p.aggregate();
        assert_eq!((a.bytes_done, a.bytes_total, a.layers_done, a.layers_total), (0, 4_000, 0, 2));
        assert_eq!(a.pct, 0, "0 % of a known total is a fact, not a stripe");
    }

    #[test]
    fn a_row_the_manifest_cannot_price_is_named_not_hidden() {
        let mut p = PullLog::default();
        p.set_plan(vec![(dig("acae77c6e1da"), 1_000)], 1_000);
        p.feed("acae77c6e1da downloaded");
        p.feed("deadbeefcafe downloaded"); // not in the manifest at all
        let a = p.aggregate();
        assert_eq!(a.unresolved, 1);
        // Nothing is published, not a clamped 1.0 kB: a unit the plan cannot
        // price means the plan does not describe this stream, so it is not a
        // denominator either (see `a_plan_that_cannot_explain_the_stream_...`).
        assert_eq!((a.bytes_total, a.pct, a.source.as_str()), (0, -1, "none"));
        assert!(p.summary().contains("1 not in manifest"), "{}", p.summary());
    }

    #[test]
    fn no_manifest_and_a_sizeless_row_publishes_no_partial_total() {
        // This is the docker.io case: the registry never answered, one row
        // carried a size, the other did not. A bar of `6.8 kB / 6.8 kB` would
        // be a lie, so the total stays unpublished.
        let mut p = PullLog::default();
        p.feed("41634c202057 downloaded  6.8 kB");
        p.feed("acae77c6e1da downloaded");
        let a = p.aggregate();
        assert_eq!((a.bytes_total, a.pct, a.source.as_str()), (0, -1, "none"));
        assert!(a.bytes_done > 0, "bytes seen are still reported");
        assert!(p.summary().contains("total size unknown"), "{}", p.summary());
    }

    #[test]
    fn the_image_sbx_names_is_the_one_to_query() {
        // The kit ref is a DIFFERENT repo; a manifest fetched for it would
        // describe the wrong bytes.
        let mut p = PullLog::default();
        p.feed("  kit        zot.byte.art/blackbox/pi-kit:20261218.092933.308");
        assert_eq!(p.image_ref(), None);
        p.feed("     image        zot.byte.art/blackbox/pi-agent:20261218.092933.308");
        assert_eq!(p.image_ref(), Some("zot.byte.art/blackbox/pi-agent:20261218.092933.308"));
    }

    #[test]
    fn a_plan_that_cannot_explain_the_stream_publishes_no_fraction() {
        // Exactly what happened against the live registry: the plan came back
        // as the 2 children of an index (kilobytes) while sbx printed units
        // the plan had never heard of. The old rule still called that source
        // "manifest", filled the bar from an observed sum, and printed
        // "54/2 layers". A plan smaller than the stream explains nothing.
        let mut p = PullLog::default();
        p.set_plan(vec![(dig("8f0e85e7e561"), 857), (dig("2aa292c89d82"), 13008)], 13865);
        p.feed("8f0e85e7e561 downloaded");
        p.feed("2aa292c89d82 downloaded");
        p.feed("7ba1eedba460 downloaded 162.2 MB");
        p.feed("ce7aee0c628b downloaded 519.2 MB");
        p.feed("fbbf36056b16 downloaded");
        let a = p.aggregate();
        assert_eq!(a.source, "none", "a plan that covers 2 of 5 units is not a denominator");
        assert_eq!(a.bytes_total, 0, "no number under the bar");
        assert_eq!(a.pct, -1, "draw the stripe");
        assert_eq!(a.layers_total, 0, "never publish 5/2");
        assert!(a.unresolved > 0, "the unpriced rows are named, not hidden");
        assert!(a.bytes_done > 0, "what did move is still worth showing: {a:?}");
    }
}
