//! Kit version resolution against the zot registry API:
//! GET /v2/<repo>/tags/list → newest `YYYYMMDD.HHMMSS.mmm` tag.
//! Fixed-width timestamp tags sort lexicographically == chronologically.
//!
//! The repo is configurable (config.json `zot_repo`, e.g.
//! "zot.byte.art/blackbox/pi-kit"); host+path derive from it.
//!
//! Direct connection, no proxy: the corporate proxy would MITM/stall the
//! registry (NO_PROXY discipline from the pi-build README).

/// Registry API URL for a configured repo ref (host + path, no tag).
/// `tls` picks the scheme: zot.byte.art only serves https; a plain-http
/// scheme stays reachable via the retry fallback (local registries).
fn tags_list_url(repo: &str, tls: bool) -> String {
    let host = repo.split('/').next().unwrap_or(repo);
    let path = repo.get(host.len() + 1..).unwrap_or("").trim_matches('/');
    let scheme = if tls { "https" } else { "http" };
    format!("{scheme}://{host}/v2/{path}/tags/list")
}

/// Returns the newest kit reference, or falls back to `fallback_tag` when
/// zot is unreachable ("" fallback = hard error).
pub fn latest_kit(repo: &str, fallback_tag: &str) -> Result<String, String> {
    match fetch_newest_tag(repo) {
        Ok(tag) => Ok(format!("{repo}:{tag}")),
        Err(e) if !fallback_tag.is_empty() => {
            eprintln!("[zot] tags/list failed ({e}); using fallback tag");
            Ok(format!("{repo}:{fallback_tag}"))
        }
        Err(e) => Err(e),
    }
}

fn fetch_newest_tag(repo: &str) -> Result<String, String> {
    // https first (the zot deployment refuses plain http), then one http
    // retry so http-only local registries still work.
    let mut errs = Vec::new();
    for tls in [true, false] {
        match fetch_tags(&tags_list_url(repo, tls)) {
            Ok(newest) => return Ok(newest),
            Err(e) => errs.push(e),
        }
    }
    Err(format!("zot unreachable: {}", errs.join(" | ")))
}

fn fetch_tags(url: &str) -> Result<String, String> {
    let resp = ureq::get(url)
        .timeout(std::time::Duration::from_secs(10))
        .call()
        .map_err(|e| format!("{url}: {e}"))?;
    let body: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("zot bad JSON: {e}"))?;
    let tags = body
        .get("tags")
        .and_then(|t| t.as_array())
        .ok_or_else(|| "zot response has no tags[]".to_string())?;
    let newest = tags
        .iter()
        .filter_map(|t| t.as_str())
        .filter(|t| is_stamp_tag(t))
        .max()
        .ok_or_else(|| "no timestamp tags on zot".to_string())?;
    Ok(newest.to_string())
}

/// `YYYYMMDD.HHMMSS.mmm` (all digits + fixed dots).
pub fn is_stamp_tag(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 8 + 1 + 6 + 1 + 3
        && b[8] == b'.'
        && b[15] == b'.'
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 15 => true,
            _ => c.is_ascii_digit(),
        })
}

// ---------------------------------------------------------------------------
// Pull plan: what the image is made of, asked of the registry itself.
//
// Why this exists: `sbx` paints its aggregate bar (`[███] 170.3 MB / 730.0 MB
// · 42/44 layers`) only when stdout is a terminal. Streamed into a pipe it
// falls back to one line per FINISHED layer and never prints a total, so a
// progress bar has nothing to divide by. The manifest knows the totals, we
// already talk to this registry for tags/list, and the numbers are the same
// compressed byte counts the pull itself moves.
// ---------------------------------------------------------------------------

/// One pull plan: every layer's digest + compressed size, and the sum.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// `(64-hex digest, compressed bytes)` in manifest order.
    pub layers: Vec<(String, u64)>,
    pub total: u64,
}

impl Plan {
    /// Add one unit of the pull. A digest already in the plan is skipped: the
    /// real pi-agent manifest lists `4f4fb700ef54` twice, and a blob that is
    /// already on disk is fetched once, so counting it twice would inflate the
    /// denominator the bar is measured against.
    fn push(&mut self, digest: String, size: u64) {
        if self.layers.iter().any(|(d, _)| d == &digest) {
            return;
        }
        self.layers.push((digest, size));
        self.total += size;
    }
}

/// Ask for a schema we can read, in the order we prefer to parse it.
const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// Per-request cap for a nicety. The recreate chain must never wait on the
/// manifest the way it never waits on a wall-clock timeout.
const MANIFEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// `host[:port]/repo/path:tag` → (host, repo path, tag). A reference with no
/// tag is `latest`; the colon of `host:5000/repo` is not a tag separator.
pub fn split_ref(image: &str) -> Option<(String, String, String)> {
    let (rest, tag) = match image.rsplit_once(':') {
        Some((r, t)) if !t.contains('/') && !t.is_empty() => (r, t),
        _ => (image, "latest"),
    };
    let host = rest.split('/').next().filter(|h| !h.is_empty())?;
    let path = rest.get(host.len() + 1..).unwrap_or("").trim_matches('/');
    if path.is_empty() {
        return None;
    }
    Some((host.to_string(), path.to_string(), tag.to_string()))
}

fn manifest_url(host: &str, path: &str, reference: &str, tls: bool) -> String {
    let scheme = if tls { "https" } else { "http" };
    format!("{scheme}://{host}/v2/{path}/manifests/{reference}")
}

/// Best-effort by design: docker.io is unreachable from this network and an
/// unreachable registry must degrade the UI to "total unknown", never fail a
/// recreate. Returns Err with the reasons so the caller can log them.
pub fn image_plan(image: &str) -> Result<Plan, String> {
    let (host, path, tag) =
        split_ref(image).ok_or_else(|| format!("not a registry reference: {image}"))?;
    let mut errs = Vec::new();
    for tls in [true, false] {
        match plan_at(&host, &path, &tag, tls) {
            Ok(p) if !p.layers.is_empty() => return Ok(p),
            Ok(_) => errs.push(format!(
                "{}: no layers in any document",
                doc_url(&host, &path, &tag, tls, true)
            )),
            Err(e) => errs.push(e),
        }
    }
    Err(errs.join(" | "))
}

/// The plan behind one reference. A plain manifest is itself; an index is its
/// children PLUS the config and layers of the child this machine pulls —
/// which is what `sbx` prints, verified against zot.byte.art and the layer ids
/// of a live `sbx create` (`8f0e85e7e561` = the amd64 child document,
/// `5a847a007013`/`41634c202057`/… = its layers).
fn plan_at(host: &str, path: &str, reference: &str, tls: bool) -> Result<Plan, String> {
    let doc = fetch_doc(host, path, reference, tls)?;
    // A child that will not answer must not cost the whole plan: what was
    // collected still stands, and the rows it cannot price get named in the UI
    // instead of being guessed at.
    let child = match doc.get("manifests") {
        Some(_) => pick_sub_manifest(&doc).and_then(|d| fetch_doc(host, path, &d, tls).ok()),
        None => None,
    };
    Ok(plan_from_docs(&doc, child.as_ref()))
}

/// Pure document → plan (no network), so the real captured registry answers
/// in `src-tauri/fixtures/` can be asserted on.
fn plan_from_docs(doc: &serde_json::Value, child: Option<&serde_json::Value>) -> Plan {
    let mut plan = Plan::default();
    if let Some(children) = doc.get("manifests").and_then(|m| m.as_array()) {
        // `sbx` pulls the index children as units and prints them by digest
        // (`8f0e85e7e561 downloaded` is the linux/amd64 image manifest itself,
        // not a layer), so each child document counts with the size the index
        // declares for it.
        for c in children.iter() {
            let dig = digest_of(c);
            let size = c.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            if !dig.is_empty() {
                plan.push(dig, size);
            }
        }
        if let Some(c) = child {
            add_manifest(&mut plan, c);
        }
        return plan;
    }
    add_manifest(&mut plan, doc);
    plan
}

/// GET one document. `manifests/<ref>` first; a digest reference falls back to
/// `blobs/<ref>` because zot answers `MANIFEST_UNKNOWN` (404) for the children
/// of an index while serving the identical bytes as a blob — measured here:
/// `manifests/<child>` 404, `blobs/<child>` 200, same 13,008 bytes. Without
/// that fallback the plan would be empty for exactly the images that matter.
fn fetch_doc(host: &str, path: &str, reference: &str, tls: bool) -> Result<serde_json::Value, String> {
    let url = doc_url(host, path, reference, tls, true);
    match get_json(&url) {
        Ok(v) => Ok(v),
        Err(e) => {
            if is_digest(reference) {
                let blob = doc_url(host, path, &blob_ref(reference), tls, false);
                get_json(&blob).map_err(|e2| format!("{url}: {e} | {blob}: {e2}"))
            } else {
                Err(format!("{url}: {e}"))
            }
        }
    }
}

/// A reference that names a digest, with or without the algorithm prefix
/// (`sha256:<64 hex>` from a manifest, or the bare hex `digest_of` returns).
/// A timestamp tag is not one: it carries dots and is shorter than a digest.
fn is_digest(reference: &str) -> bool {
    let hex = reference
        .rsplit_once(':')
        .map(|(_, h)| h)
        .unwrap_or(reference);
    hex.len() >= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// zot's blob route parses the reference as a *digest*, so it wants the
/// algorithm prefix a manifest declares it with. Measured on this registry:
/// `blobs/sha256:<64 hex>` → 200 (the 13,008-byte child manifest), `blobs/<64
/// hex>` → 400 `DIGEST_INVALID`. `digest_of` strips that prefix to key the
/// plan (sbx prints 12-hex ids), so it has to go back on before the URL.
fn blob_ref(reference: &str) -> String {
    if reference.contains(':') {
        return reference.to_string();
    }
    if reference.len() == 64 && reference.bytes().all(|b| b.is_ascii_hexdigit()) {
        return format!("sha256:{reference}");
    }
    reference.to_string()
}

fn doc_url(host: &str, path: &str, reference: &str, tls: bool, manifest: bool) -> String {
    let scheme = if tls { "https" } else { "http" };
    let kind = if manifest { "manifests" } else { "blobs" };
    format!("{scheme}://{host}/v2/{path}/{kind}/{reference}")
}

fn get_json(url: &str) -> Result<serde_json::Value, String> {
    ureq::get(url)
        .timeout(MANIFEST_TIMEOUT)
        .set("Accept", MANIFEST_ACCEPT)
        .call()
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| format!("bad document JSON: {e}"))
}

/// What a manifest pulls: its config blob and every layer. The config is a
/// unit the runtime fetches and prints as well, so leaving it out would
/// under-count the pull.
fn add_manifest(plan: &mut Plan, v: &serde_json::Value) {
    if let Some(c) = v.get("config") {
        let dig = digest_of(c);
        let size = c.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
        if !dig.is_empty() {
            plan.push(dig, size);
        }
    }
    if let Some(layers) = v.get("layers").and_then(|l| l.as_array()) {
        for l in layers.iter() {
            let dig = digest_of(l);
            let size = l.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            if !dig.is_empty() {
                plan.push(dig, size);
            }
        }
    }
}

fn digest_of(v: &serde_json::Value) -> String {
    v.get("digest")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .trim_start_matches("sha256:")
        .to_string()
}

/// The manifest that actually gets pulled on this machine, or None when the
/// document is a plain manifest rather than an index.
fn pick_sub_manifest(v: &serde_json::Value) -> Option<String> {
    let m = v.get("manifests")?.as_array()?;
    let on = |os: &str, arch: &str| {
        m.iter().find(|e| {
            let p = e.get("platform");
            p.and_then(|p| p.get("os")).and_then(|o| o.as_str()) == Some(os)
                && p.and_then(|p| p.get("architecture")).and_then(|a| a.as_str()) == Some(arch)
        })
    };
    let pick = on("linux", "amd64")
        .or_else(|| on("linux", "arm64"))
        .or_else(|| m.iter().find(|e| e.get("platform").is_none()))
        .or_else(|| m.first())?;
    let d = digest_of(pick);
    if d.is_empty() {
        None
    } else {
        Some(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_tag_shape() {
        assert!(is_stamp_tag("20261025.150332.857"));
        assert!(!is_stamp_tag("latest"));
        assert!(!is_stamp_tag("2026-10-25.150332.857"));
        assert!(!is_stamp_tag("20261025.15033.857"));
        assert!(!is_stamp_tag("20261025.150332.8570"));
    }

    #[test]
    fn tags_list_url_derives_from_repo() {
        assert_eq!(
            tags_list_url("zot.byte.art/blackbox/pi-kit", true),
            "https://zot.byte.art/v2/blackbox/pi-kit/tags/list"
        );
        assert_eq!(
            tags_list_url("registry.local:5000/team/kit", false),
            "http://registry.local:5000/v2/team/kit/tags/list"
        );
    }

    #[test]
    fn lexicographic_max_is_chronological() {
        let mut tags = ["20260101.000000.001", "20251231.235959.999", "20261025.150332.857"];
        tags.sort();
        assert_eq!(tags.last().unwrap(), &"20261025.150332.857");
    }

    #[test]
    fn ref_splits_tag_from_repo_not_from_the_port() {
        assert_eq!(
            split_ref("zot.byte.art/blackbox/pi-agent:20261218.092933.308"),
            Some((
                "zot.byte.art".into(),
                "blackbox/pi-agent".into(),
                "20261218.092933.308".into()
            ))
        );
        // the colon in host:port is not a tag
        assert_eq!(
            split_ref("registry.local:5000/team/kit"),
            Some(("registry.local:5000".into(), "team/kit".into(), "latest".into()))
        );
        assert_eq!(split_ref("zot.byte.art/blackbox/pi-agent:").map(|t| t.2), Some("latest".into()));
        assert_eq!(split_ref("zot.byte.art"), None);
        assert_eq!(split_ref("zot.byte.art/"), None);
    }

    /// The real thing: zot's index for pi-agent and the linux/amd64 document
    /// behind it, captured from zot.byte.art (`manifests/<tag>` 200, then
    /// `manifests/<child>` 404 / `blobs/<child>` 200).
    const INDEX: &str = include_str!("../fixtures/zot_index_pi-agent.json");
    const CHILD: &str = include_str!("../fixtures/zot_child_manifest_pi-agent_amd64.json");

    #[test]
    fn the_real_zot_documents_plan_the_real_pull() {
        let doc: serde_json::Value = serde_json::from_str(INDEX).unwrap();
        let child: serde_json::Value = serde_json::from_str(CHILD).unwrap();
        let plan = plan_from_docs(&doc, Some(&child));
        // 2 index children + config + 67 layers, minus the one digest the
        // manifest lists twice (4f4fb700ef54) and which is fetched once
        assert_eq!(plan.layers.len(), 2 + 1 + 66, "{:?}", plan.layers.len());
        assert!(plan.total > 1_500_000_000, "the kit image is ~1.4 GiB, got {}", plan.total);
        let has = |p: &str| plan.layers.iter().any(|(d, _)| d.starts_with(p));
        // an index child document…
        assert!(has("8f0e85e7e561"), "index child missing");
        // …and layer ids of the kind a live `sbx create` printed
        for id in ["5a847a007013", "41634c202057", "fbbf36056b16", "4bef6720c412", "775896cc4382"] {
            assert!(has(id), "{id} missing from the plan");
        }
        let dup = plan.layers.iter().filter(|(d, _)| d.starts_with("4f4fb700ef54")).count();
        assert_eq!(dup, 1, "a blob listed twice is pulled once");
    }

    #[test]
    fn a_plain_manifest_plans_itself() {
        // blackbox/pi-kit: an artifact manifest, no index and no child to
        // follow — the plan is its config plus its one layer.
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/zot_manifest_pi-kit.json")).unwrap();
        let plan = plan_from_docs(&doc, None);
        assert_eq!(plan.layers.len(), 2, "config is a unit the runtime fetches too");
        assert!(plan.total > 50_000, "{}", plan.total);
        assert!(plan.layers.iter().any(|(d, _)| d.starts_with("8e2e469aefea")));
    }

    #[test]
    fn an_index_points_at_the_manifest_that_gets_pulled() {
        let v: serde_json::Value = serde_json::json!({
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {"digest": "sha256:arm64", "size": 9, "platform": {"os": "linux", "architecture": "arm64"}},
                {"digest": "sha256:amd64", "size": 9, "platform": {"os": "linux", "architecture": "amd64"}},
                {"digest": "sha256:attest", "size": 9, "platform": {"os": "unknown", "architecture": "unknown"}}
            ]
        });
        assert_eq!(pick_sub_manifest(&v).as_deref(), Some("amd64"));
        // a plain manifest is not an index
        assert_eq!(pick_sub_manifest(&serde_json::json!({"layers": []})), None);
        // an attestation-only index still yields something rather than nothing
        let only_attest = serde_json::json!({"manifests": [
            {"digest": "sha256:attest", "platform": {"os": "unknown", "architecture": "unknown"}}
        ]});
        assert_eq!(pick_sub_manifest(&only_attest).as_deref(), Some("attest"));
    }

    /// Live probe, off by default:
    /// `cargo test --bin pi-supervisor -- --ignored --nocapture plan_against`
    /// Run it when the numbers on screen look wrong — it prints both routes
    /// for an index child separately, which is where the plan breaks.
    #[test]
    #[ignore = "needs the live registry"]
    fn plan_against_the_live_registry() {
        let repo = "zot.byte.art/blackbox/pi-agent";
        let tag = fetch_newest_tag(repo).expect("tags/list");
        let image = format!("{repo}:{tag}");
        match image_plan(&image) {
            Ok(p) => println!("PLAN {image}: {} units, {} bytes", p.layers.len(), p.total),
            Err(e) => println!("PLAN {image}: ERR {e}"),
        }
        let (host, path, tag) = split_ref(&image).unwrap();
        let doc = fetch_doc(&host, &path, &tag, true).expect("index");
        let sub = pick_sub_manifest(&doc).expect("child digest");
        let n = |v: &serde_json::Value| v.get("layers").and_then(|l| l.as_array()).map(|a| a.len());
        println!("index children={}, child={}", doc["manifests"].as_array().map_or(0, |a| a.len()), sub);
        let m = get_json(&doc_url(&host, &path, &sub, true, true));
        let b = get_json(&doc_url(&host, &path, &sub, true, false));
        println!("manifests route: {}", match &m { Ok(v) => format!("{} layers", n(v).unwrap_or(0)), Err(e) => format!("ERR {e}") });
        println!("blobs route:     {}", match &b { Ok(v) => format!("{} layers", n(v).unwrap_or(0)), Err(e) => format!("ERR {e}") });
    }

    #[test]
    fn the_blob_route_carries_the_digest_prefix_back() {
        let hex = "8f0e85e7e561c0d7133b1fce6e3bf25599d4c3dbb7e9915ea4d2b780eb1c84f2";
        // Measured here: `blobs/sha256:<hex>` → 200 with the 13,008-byte child
        // manifest, `blobs/<hex>` → 400 DIGEST_INVALID. Keying the plan with
        // the stripped digest (sbx prints 12-hex ids) is fine; the URL is not.
        assert_eq!(blob_ref(hex), format!("sha256:{hex}"));
        assert_eq!(blob_ref(&format!("sha256:{hex}")), format!("sha256:{hex}"));
        assert_eq!(blob_ref("latest"), "latest");
        assert!(is_digest(hex) && is_digest(&format!("sha256:{hex}")));
        assert!(!is_digest("20261220.145304.319"), "a timestamp tag is not a digest");
        assert!(!is_digest("latest"));
        let u = doc_url("zot.byte.art", "blackbox/pi-agent", &blob_ref(hex), true, false);
        assert!(u.ends_with(&format!("/blobs/sha256:{hex}")), "{u}");
    }

    #[test]
    fn an_unreachable_registry_is_an_error_not_a_panic() {
        // port 1 on loopback: nothing listens, so this must return Err fast
        // rather than hang (the recreate chain waits on Stop, not on us).
        let e = image_plan("127.0.0.1:1/blackbox/pi-agent:x").unwrap_err();
        assert!(e.contains("127.0.0.1:1"), "{e}");
        assert!(image_plan("not a ref at all").is_err());
    }
}
