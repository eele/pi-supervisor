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
        match fetch_plan(&host, &path, &tag, tls, 0) {
            Ok(p) if !p.layers.is_empty() => return Ok(p),
            Ok(_) => errs.push(format!("{}: manifest lists no layers", manifest_url(&host, &path, &tag, tls))),
            Err(e) => errs.push(e),
        }
    }
    Err(errs.join(" | "))
}

/// `reference` is a tag on the first hop, a digest after following an index.
/// `depth` keeps a self-referencing index from recursing forever.
fn fetch_plan(host: &str, path: &str, reference: &str, tls: bool, depth: u8) -> Result<Plan, String> {
    let url = manifest_url(host, path, reference, tls);
    let body: serde_json::Value = ureq::get(&url)
        .timeout(MANIFEST_TIMEOUT)
        .set("Accept", MANIFEST_ACCEPT)
        .call()
        .map_err(|e| format!("{url}: {e}"))?
        .into_json()
        .map_err(|e| format!("{url}: bad manifest JSON: {e}"))?;
    // A multi-arch image is an index that names the real manifest; follow it
    // exactly once (depth-capped).
    if let Some(dig) = pick_sub_manifest(&body) {
        if depth >= 1 {
            return Err(format!("{url}: nested index deeper than one level"));
        }
        return fetch_plan(host, path, &dig, tls, depth + 1);
    }
    plan_from_manifest(&body).map_err(|e| format!("{url}: {e}"))
}

/// Pure JSON → plan (no network): only `layers[]` counts, because the config
/// blob is not something the user watches a progress bar for.
fn plan_from_manifest(v: &serde_json::Value) -> Result<Plan, String> {
    let layers = v
        .get("layers")
        .and_then(|l| l.as_array())
        .ok_or_else(|| "manifest has no layers[]".to_string())?;
    let mut out = Plan::default();
    for l in layers {
        let dig = l
            .get("digest")
            .and_then(|d| d.as_str())
            .unwrap_or("")
            .trim_start_matches("sha256:")
            .to_string();
        let size = l.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
        out.layers.push((dig, size));
        out.total += size;
    }
    Ok(out)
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
    Some(
        pick.get("digest")?
            .as_str()?
            .trim_start_matches("sha256:")
            .to_string(),
    )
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

    #[test]
    fn manifest_layers_sum_to_the_pull_plan() {
        let v: serde_json::Value = serde_json::json!({
            "schemaVersion": 2,
            "config": {"digest": "sha256:aaaa", "size": 471},
            "layers": [
                {"digest": "sha256:acae77c6e1da00000000000000000000000000000000000000000000000000", "size": 1_900},
                {"digest": "sha256:4f4fb700ef5400000000000000000000000000000000000000000000000000", "size": 101},
                {"digest": "sha256:5a847a0070130000000000000000000000000000000000000000000000000", "size": 729_998_000}
            ]
        });
        let p = plan_from_manifest(&v).unwrap();
        assert_eq!(p.layers.len(), 3);
        // the config blob is not something to watch a bar fill up for
        assert_eq!(p.total, 1_900 + 101 + 729_998_000);
        // digests arrive without their algorithm prefix: sbx prints 12 hex
        assert_eq!(&p.layers[0].0[..12], "acae77c6e1da");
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

    #[test]
    fn an_unreachable_registry_is_an_error_not_a_panic() {
        // port 1 on loopback: nothing listens, so this must return Err fast
        // rather than hang (the recreate chain waits on Stop, not on us).
        let e = image_plan("127.0.0.1:1/blackbox/pi-agent:x").unwrap_err();
        assert!(e.contains("127.0.0.1:1"), "{e}");
        assert!(image_plan("not a ref at all").is_err());
    }
}
