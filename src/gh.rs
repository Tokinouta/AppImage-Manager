//! `gh:owner/repo` resolution.
//!
//! Two paths to find the `AppImage` asset URL in a GitHub release:
//! 1. The `gh` CLI, if installed and authenticated — fastest, works
//!    for private repos, no token management.
//! 2. The GitHub REST API (`/repos/{owner}/{repo}/releases/latest`),
//!    optionally authenticated via `gh auth token`.
//!
//! Both paths produce the same normalised [`Asset`] list, then
//! [`pick_appimage`] chooses the right one.
//!
//! A third path answers the reverse question — "which release shipped
//! the bytes I already have?" — by matching a recorded SHA-256 against
//! the per-asset `digest` GitHub reports ([`find_release_by_digest`]).
//! `aim upgrade` uses it when an install carries no recorded version
//! to compare against.

use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::error::{Error, Result};

/// A parsed `gh:owner/repo` reference. `version` is `None` for "the
/// latest release"; for `slice 8` we only support latest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhRef {
    pub owner: String,
    pub repo: String,
    pub version: Option<String>,
}

/// A single downloadable file attached to a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    /// Direct download URL.
    pub url: String,
    pub size_bytes: u64,
    /// GitHub's content digest for the asset, `"sha256:<hex>"`, when
    /// the API reports one. Assets uploaded before GitHub started
    /// publishing digests report nothing, and an older `gh` CLI does
    /// not expose the field at all.
    pub digest: Option<String>,
}

/// One release with its normalised assets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The git tag the release was cut from (e.g. `v1.4.304`).
    pub tag: String,
    pub assets: Vec<Asset>,
}

/// Parse a `gh:owner/repo` or `gh:owner/repo@version` reference.
pub fn parse(s: &str) -> Result<GhRef> {
    if !s.starts_with("gh:") {
        return Err(Error::InvalidTarget {
            message: format!("not a gh: ref: {s}"),
        });
    }
    let body = &s[3..];
    let (path, version) = match body.split_once('@') {
        Some((p, v)) => (p, Some(v.to_string())),
        None => (body, None),
    };
    let (owner, repo) = path.split_once('/').ok_or_else(|| Error::InvalidTarget {
        message: format!("gh: ref must be owner/repo, got: {s}"),
    })?;
    if owner.is_empty() || repo.is_empty() {
        return Err(Error::InvalidTarget {
            message: format!("gh: ref must be owner/repo, got: {s}"),
        });
    }
    // Repo names can include ".git" or trailing slashes from sloppy
    // copying; trim.
    let repo = repo.trim_end_matches('/').trim_end_matches(".git").to_string();
    if repo.is_empty() {
        return Err(Error::InvalidTarget {
            message: format!("gh: ref must be owner/repo, got: {s}"),
        });
    }
    Ok(GhRef {
        owner: owner.to_string(),
        repo,
        version,
    })
}

/// CPU-architecture class of a release asset, derived from the
/// arch tokens projects put in release filenames.
///
/// The ordering of the [`ARCH_TOKENS`] table matters: `arm64`
/// must classify as [`ArchClass::Aarch64`] before the looser
/// `arm` token can pull it into [`ArchClass::Arm`], and `x86_64`
/// must win over `x86`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchClass {
    X86_64,
    Aarch64,
    I686,
    Arm,
    /// No arch token in the name — the asset is either universal
    /// or the project didn't label it.
    Unknown,
}

impl ArchClass {
    /// Human/`std::env::consts::ARCH`-style spelling, for error
    /// messages.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
            Self::I686 => "i686",
            Self::Arm => "arm",
            Self::Unknown => "unknown",
        }
    }
}

/// Filenames tokens per arch class, in classification order.
/// First matching row wins.
const ARCH_TOKENS: &[(&str, &[&str])] = &[
    ("x86_64", &["x86_64", "x86-64", "x64", "amd64"]),
    ("aarch64", &["aarch64", "arm64"]),
    ("arm", &["armv7", "armhf", "arm"]),
    ("i686", &["i686", "i586", "i486", "i386", "x86"]),
];

/// Classify a release filename's architecture from its tokens.
/// Case-insensitive substring match; table order resolves the
/// `arm64`-contains-`arm` and `x86_64`-contains-`x86` traps.
#[must_use]
pub fn asset_arch(name: &str) -> ArchClass {
    let lower = name.to_lowercase();
    for (class, tokens) in ARCH_TOKENS {
        if tokens.iter().any(|t| lower.contains(t)) {
            return match *class {
                "x86_64" => ArchClass::X86_64,
                "aarch64" => ArchClass::Aarch64,
                "arm" => ArchClass::Arm,
                _ => ArchClass::I686,
            };
        }
    }
    ArchClass::Unknown
}

/// The current machine's arch class, from `std::env::consts::ARCH`.
#[must_use]
pub fn host_arch() -> ArchClass {
    match std::env::consts::ARCH {
        "x86_64" => ArchClass::X86_64,
        "aarch64" => ArchClass::Aarch64,
        "x86" => ArchClass::I686,
        "arm" => ArchClass::Arm,
        _ => ArchClass::Unknown,
    }
}

/// Choose the `AppImage` asset to download, matching the host
/// architecture. Heuristic, in order:
///
/// 1. Filter to assets whose name ends in `.appimage`
///    (case-insensitive).
/// 2. Keep those whose filename arch tokens match the host.
/// 3. Among matches, prefer the largest by `size_bytes` (a weak
///    proxy for "the full build, not a minimal variant").
/// 4. If nothing matches the host arch, fall back to assets with
///    no arch tokens in their name (universal/unlabeled builds).
/// 5. Otherwise error, listing the candidates.
///
/// Rationale (real-world bug this replaces): siyuan v3.8.8 ships
/// `…-linux.AppImage` (`x86_64`, 279,305,950 B) and
/// `…-linux-arm64.AppImage` (277,774,998 B) — 0.5% apart. The old
/// largest-wins picker chose `x86_64` by luck and would happily have
/// downloaded the `arm64` build had it been marginally bigger.
pub fn pick_appimage(assets: &[Asset]) -> Result<&Asset> {
    pick_appimage_for(assets, host_arch())
}

/// Largest asset in a non-empty pool (weak proxy for "the full
/// build, not a minimal variant").
fn largest(pool: Vec<&Asset>) -> &Asset {
    pool.into_iter()
        .max_by_key(|a| a.size_bytes)
        .expect("pool is non-empty")
}

/// [`pick_appimage`] with an explicit host arch, so tests don't
/// depend on the machine they run on.
pub fn pick_appimage_for(assets: &[Asset], host: ArchClass) -> Result<&Asset> {
    let candidates: Vec<&Asset> = assets
        .iter()
        .filter(|a| a.name.to_lowercase().ends_with(".appimage"))
        .collect();

    let arch_matches = |a: &Asset| asset_arch(&a.name) == host;

    // Prefer arch-labeled matches for this machine…
    let matching: Vec<&Asset> = candidates.iter().copied().filter(|a| arch_matches(a)).collect();
    if !matching.is_empty() {
        return Ok(largest(matching));
    }

    // …then unlabeled (universal) builds…
    let unlabeled: Vec<&Asset> = candidates
        .iter()
        .copied()
        .filter(|a| asset_arch(&a.name) == ArchClass::Unknown)
        .collect();
    if !unlabeled.is_empty() {
        return Ok(largest(unlabeled));
    }

    // …else nothing sensible: either no .AppImage at all, or every
    // candidate is labeled for a foreign arch (downloading it would
    // waste hundreds of MB and crash on launch).
    if candidates.is_empty() {
        Err(Error::InvalidTarget {
            message: "no .AppImage asset in the latest release".to_string(),
        })
    } else {
        let names: Vec<&str> = candidates.iter().map(|a| a.name.as_str()).collect();
        Err(Error::InvalidTarget {
            message: format!(
                "no .AppImage asset for this machine's architecture ({}); \
                 candidates: {}",
                host.as_str(),
                names.join(", ")
            ),
        })
    }
}

/// Resolve a `GhRef` to an `AppImage` asset URL. Tries the `gh` CLI
/// first, then the GitHub REST API. Returns the first resolvable
/// release and the chosen `AppImage` asset.
pub fn resolve_release(r: &GhRef) -> Result<(String, Asset)> {
    // Try gh CLI
    if let Ok((tag, assets)) = try_gh_cli(r)
        && let Ok(asset) = pick_appimage(&assets)
    {
        return Ok((tag, asset.clone()));
    }
    // Fall back to REST
    let (tag, assets) = try_rest(r)?;
    let asset = pick_appimage(&assets)?.clone();
    Ok((tag, asset))
}

// ─── gh CLI path ─────────────────────────────────────────────────────

fn try_gh_cli(r: &GhRef) -> Result<(String, Vec<Asset>)> {
    let repo = format!("{}/{}", r.owner, r.repo);
    let output = std::process::Command::new("gh")
        .args([
            "release",
            "view",
            "--repo",
            &repo,
            "--json",
            "tagName,assets",
        ])
        .output()
        .map_err(|e| Error::Download {
            url: format!("gh CLI invocation for {repo}"),
            message: format!("failed to spawn `gh`: {e}"),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(Error::Download {
            url: format!("gh CLI invocation for {repo}"),
            message: if stderr.is_empty() {
                format!("`gh release view` exited with status {}", output.status)
            } else {
                stderr
            },
        });
    }

    let parsed: GhCliRelease = serde_json::from_slice(&output.stdout).map_err(|e| {
        Error::Download {
            url: format!("gh CLI invocation for {repo}"),
            message: format!("could not parse gh output: {e}"),
        }
    })?;

    let tag = parsed.tag_name.unwrap_or_else(|| "latest".to_string());
    let assets = parsed.assets.into_iter().map(GhCliAsset::into_asset).collect();
    Ok((tag, assets))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhCliRelease {
    tag_name: Option<String>,
    assets: Vec<GhCliAsset>,
}

#[derive(Debug, Deserialize)]
struct GhCliAsset {
    name: String,
    size: u64,
    /// `gh` 2.102+ outputs this as `"url"`; older versions called it
    /// `"browserDownloadUrl"`. We accept both via alias.
    #[serde(alias = "url", alias = "browserDownloadUrl")]
    browser_download_url: String,
    /// Only `gh` versions that know the field emit it.
    #[serde(default)]
    digest: Option<String>,
}

impl GhCliAsset {
    fn into_asset(self) -> Asset {
        Asset {
            name: self.name,
            url: self.browser_download_url,
            size_bytes: self.size,
            digest: self.digest,
        }
    }
}

// ─── REST path ───────────────────────────────────────────────────────

fn try_rest(r: &GhRef) -> Result<(String, Vec<Asset>)> {
    let release = rest_get::<RestRelease>(&format!(
        "repos/{}/{}/releases/latest",
        r.owner, r.repo
    ))?
    .into_release();
    Ok((release.tag, release.assets))
}

/// GET a GitHub REST path (`repos/{owner}/{repo}/…`) and parse the
/// JSON body.
fn rest_get<T: DeserializeOwned>(path: &str) -> Result<T> {
    let url = format!("https://api.github.com/{path}");
    let mut req = ureq::get(&url)
        .set("Accept", "application/vnd.github+json")
        .set("User-Agent", "aim/0.1");

    // If `gh` is on PATH and authenticated, borrow its token. This
    // is a clean way to opt-in to higher rate limits without
    // requiring the user to set GITHUB_TOKEN.
    if let Some(tok) = gh_auth_token() {
        req = req.set("Authorization", &format!("Bearer {tok}"));
    }

    let resp = req.call().map_err(|e| Error::Download {
        url: url.clone(),
        message: format!("GitHub REST request failed: {e}"),
    })?;

    resp.into_json::<T>().map_err(|e| Error::Download {
        url,
        message: format!("could not parse GitHub response: {e}"),
    })
}

fn gh_auth_token() -> Option<String> {
    let output = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Debug, Deserialize)]
struct RestRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<RestAsset>,
}

impl RestRelease {
    fn into_release(self) -> Release {
        Release {
            tag: self.tag_name,
            assets: self.assets.into_iter().map(RestAsset::into_asset).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RestAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    /// `null` for assets uploaded before GitHub published digests.
    #[serde(default)]
    digest: Option<String>,
}

impl RestAsset {
    fn into_asset(self) -> Asset {
        Asset {
            name: self.name,
            url: self.browser_download_url,
            size_bytes: self.size,
            digest: self.digest,
        }
    }
}

// ─── installed-version recovery by digest ────────────────────────────

/// How many 100-release pages of `/releases` the digest search walks
/// before giving up. Releases come back newest-first, so a bounded
/// window keeps a repo with thousands of releases from turning one
/// `aim upgrade` into a crawl of its whole history.
pub const DIGEST_SEARCH_PAGES: usize = 10;

/// Normalise a GitHub asset `digest` to bare lowercase hex.
///
/// GitHub reports `"sha256:<hex>"`. A different algorithm prefix, a
/// missing digest, or anything that isn't 64 hex digits yields `None`,
/// so it can never be compared against a recorded SHA-256.
#[must_use]
pub fn normalize_digest(digest: Option<&str>) -> Option<String> {
    let raw = digest?.trim();
    let hex = match raw.split_once(':') {
        Some((algo, rest)) if algo.trim().eq_ignore_ascii_case("sha256") => rest.trim(),
        Some(_) => return None,
        None => raw,
    };
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

/// Find the release whose assets include the file with SHA-256
/// `sha256`, scanning in the order given (the REST API returns newest
/// first). When several releases ship byte-identical assets the first
/// — i.e. newest — wins: that is the version an up-to-date install
/// should compare against.
#[must_use]
pub fn release_for_digest<'a>(releases: &'a [Release], sha256: &str) -> Option<&'a Release> {
    let wanted = sha256.trim();
    releases.iter().find(|r| {
        r.assets.iter().any(|a| {
            normalize_digest(a.digest.as_deref())
                .is_some_and(|d| d.eq_ignore_ascii_case(wanted))
        })
    })
}

/// Find the release that shipped the file with SHA-256 `sha256`.
///
/// Walks `/repos/{owner}/{repo}/releases` newest-first, at most
/// [`DIGEST_SEARCH_PAGES`] pages, and returns the first release with a
/// matching asset digest. `Ok(None)` means "not in the searched
/// window"; the caller decides how to report that.
pub fn find_release_by_digest(r: &GhRef, sha256: &str) -> Result<Option<Release>> {
    for page in 1..=DIGEST_SEARCH_PAGES {
        let path = format!(
            "repos/{}/{}/releases?per_page=100&page={page}",
            r.owner, r.repo
        );
        let releases: Vec<Release> = rest_get::<Vec<RestRelease>>(&path)?
            .into_iter()
            .map(RestRelease::into_release)
            .collect();
        if releases.is_empty() {
            break;
        }
        let short_page = releases.len() < 100;
        if let Some(found) = release_for_digest(&releases, sha256) {
            return Ok(Some(found.clone()));
        }
        if short_page {
            break;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str, size: u64) -> Asset {
        Asset {
            name: name.to_string(),
            url: format!("https://example.com/{name}"),
            size_bytes: size,
            digest: None,
        }
    }

    fn asset_with_digest(name: &str, size: u64, digest: &str) -> Asset {
        Asset {
            digest: Some(digest.to_string()),
            ..asset(name, size)
        }
    }

    fn release(tag: &str, assets: Vec<Asset>) -> Release {
        Release {
            tag: tag.to_string(),
            assets,
        }
    }

    /// SHA-256 of the real `orca-linux.AppImage` from `stablyai/orca`
    /// v1.4.304.
    const ORCA_SHA: &str = "c4700f9354f226fe41f6100e42da28f9a1d154eade7743cbb151a641c04b572c";
    const OTHER_SHA: &str = "9033b388730ca297cbd01656321cd1cb56a71b75596eeb75c642c192feeeb44c";

    #[test]
    fn parse_basic() {
        let r = parse("gh:foo/bar").unwrap();
        assert_eq!(r.owner, "foo");
        assert_eq!(r.repo, "bar");
        assert_eq!(r.version, None);
    }

    #[test]
    fn parse_with_version() {
        let r = parse("gh:foo/bar@v1.2.3").unwrap();
        assert_eq!(r.owner, "foo");
        assert_eq!(r.repo, "bar");
        assert_eq!(r.version.as_deref(), Some("v1.2.3"));
    }

    #[test]
    fn parse_strips_git_suffix() {
        let r = parse("gh:foo/bar.git").unwrap();
        assert_eq!(r.repo, "bar");
    }

    #[test]
    fn parse_strips_trailing_slash() {
        let r = parse("gh:foo/bar/").unwrap();
        assert_eq!(r.repo, "bar");
    }

    #[test]
    fn parse_rejects_missing_prefix() {
        assert!(parse("foo/bar").is_err());
    }

    #[test]
    fn parse_rejects_missing_slash() {
        assert!(parse("gh:foobar").is_err());
    }

    #[test]
    fn parse_rejects_empty_owner_or_repo() {
        assert!(parse("gh:/bar").is_err());
        assert!(parse("gh:foo/").is_err());
    }

    #[test]
    fn pick_single_appimage() {
        let assets = vec![asset("readme.md", 100), asset("Foo.AppImage", 1024)];
        let chosen = pick_appimage(&assets).unwrap();
        assert_eq!(chosen.name, "Foo.AppImage");
    }

    #[test]
    fn pick_case_insensitive_appimage() {
        let assets = vec![asset("Foo.appimage", 1024)];
        let chosen = pick_appimage(&assets).unwrap();
        assert_eq!(chosen.name, "Foo.appimage");
    }

    #[test]
    fn pick_largest_when_multiple() {
        // Same arch (x86_64 via different token spellings), so the
        // largest one wins on size.
        let assets = vec![
            asset("Foo-amd64.AppImage", 1024),
            asset("Foo-x86_64.AppImage", 4096),
        ];
        let chosen = pick_appimage_for(&assets, ArchClass::X86_64).unwrap();
        assert_eq!(chosen.name, "Foo-x86_64.AppImage");
    }

    #[test]
    fn pick_arch_beats_size() {
        // The arm64 build is *larger*; an x86_64 host must still
        // take the x86_64 build. (Old largest-wins picker failed
        // this whenever the foreign arch happened to ship more
        // bytes.)
        let assets = vec![
            asset("Foo-linux-arm64.AppImage", 5000),
            asset("Foo-linux-x86_64.AppImage", 4000),
        ];
        let chosen = pick_appimage_for(&assets, ArchClass::X86_64).unwrap();
        assert_eq!(chosen.name, "Foo-linux-x86_64.AppImage");
    }

    #[test]
    fn pick_siyuan_v388_real_world() {
        // Regression for the actual siyuan v3.8.8 release that
        // motivated arch-aware picking: the x86_64 build is
        // unlabeled (`siyuan-3.8.8-linux.AppImage`) and only 0.5%
        // larger than the arm64 one. Sizes here are *inverted* so
        // only arch logic — not size luck — can pick correctly.
        let assets = vec![
            asset("siyuan-3.8.8-linux-arm64.AppImage", 279_305_950),
            asset("siyuan-3.8.8-linux.AppImage", 277_774_998),
        ];
        let chosen = pick_appimage_for(&assets, ArchClass::X86_64).unwrap();
        assert_eq!(chosen.name, "siyuan-3.8.8-linux.AppImage");
    }

    #[test]
    fn pick_prefers_host_labeled_over_unlabeled() {
        // When the host arch is explicitly labeled, that beats an
        // unlabeled (possibly foreign) build.
        let assets = vec![
            asset("Foo-linux.AppImage", 9000),
            asset("Foo-linux-x86_64.AppImage", 4000),
        ];
        let chosen = pick_appimage_for(&assets, ArchClass::X86_64).unwrap();
        assert_eq!(chosen.name, "Foo-linux-x86_64.AppImage");
    }

    #[test]
    fn pick_aarch64_host_takes_arm64_over_armv7() {
        let assets = vec![
            asset("Foo-linux-armv7.AppImage", 9000),
            asset("Foo-linux-arm64.AppImage", 8000),
        ];
        let chosen = pick_appimage_for(&assets, ArchClass::Aarch64).unwrap();
        assert_eq!(chosen.name, "Foo-linux-arm64.AppImage");
    }

    #[test]
    fn pick_foreign_arch_only_errors() {
        // Every candidate is labeled for a foreign arch: error
        // instead of downloading the wrong build.
        let assets = vec![asset("Foo-linux-arm64.AppImage", 5000)];
        let err = pick_appimage_for(&assets, ArchClass::X86_64).unwrap_err();
        assert_eq!(err.code(), "aim::error::invalid_target");
        let msg = err.to_string();
        assert!(msg.contains("x86_64"), "message should name the host arch: {msg}");
        assert!(
            msg.contains("Foo-linux-arm64.AppImage"),
            "message should list candidates: {msg}"
        );
    }

    #[test]
    fn asset_arch_substring_traps() {
        // `arm64` contains `arm`; `x86_64` contains `x86`; order
        // of ARCH_TOKENS must resolve both.
        assert_eq!(asset_arch("Foo-arm64.AppImage"), ArchClass::Aarch64);
        assert_eq!(asset_arch("Foo-aarch64.AppImage"), ArchClass::Aarch64);
        assert_eq!(asset_arch("Foo-armv7.AppImage"), ArchClass::Arm);
        assert_eq!(asset_arch("Foo-armhf.AppImage"), ArchClass::Arm);
        assert_eq!(asset_arch("Foo-x86_64.AppImage"), ArchClass::X86_64);
        assert_eq!(asset_arch("Foo-amd64.AppImage"), ArchClass::X86_64);
        assert_eq!(asset_arch("Foo-x64.AppImage"), ArchClass::X86_64);
        assert_eq!(asset_arch("Foo-i386.AppImage"), ArchClass::I686);
        assert_eq!(asset_arch("Foo.AppImage"), ArchClass::Unknown);
        assert_eq!(asset_arch("Foo-linux.AppImage"), ArchClass::Unknown);
    }

    #[test]
    fn pick_no_appimage_errors() {
        let assets = vec![asset("readme.md", 100), asset("foo.tar.gz", 100)];
        let err = pick_appimage_for(&assets, ArchClass::X86_64).unwrap_err();
        assert_eq!(err.code(), "aim::error::invalid_target");
    }

    /// Live check against the real siyuan-note/siyuan latest
    /// release: the picker must choose an asset that either
    /// matches the host arch or is unlabeled — never a foreign
    /// arch. Read-only (release metadata via `gh`); run with
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore = "hits the network via gh CLI"]
    fn pick_against_live_siyuan_release() {
        let r = parse("gh:siyuan-note/siyuan").unwrap();
        let (_tag, assets) = try_gh_cli(&r).expect("gh CLI available and authenticated");
        let chosen = pick_appimage(&assets).expect("siyuan ships AppImage assets");
        let class = asset_arch(&chosen.name);
        let host = host_arch();
        assert!(
            class == host || class == ArchClass::Unknown,
            "picked {} ({class:?}) on a {host:?} host",
            chosen.name
        );
    }

    #[test]
    fn pick_skips_non_appimage_assets() {
        // Mix of AppImage and other files; only the AppImage is a
        // candidate.
        let assets = vec![
            asset("source.tar.gz", 8000),
            asset("Foo.AppImage", 4000),
        ];
        let chosen = pick_appimage(&assets).unwrap();
        assert_eq!(chosen.name, "Foo.AppImage");
    }

    #[test]
    fn normalize_digest_accepts_github_form() {
        let d = normalize_digest(Some(&format!("sha256:{ORCA_SHA}")));
        assert_eq!(d.as_deref(), Some(ORCA_SHA));
    }

    #[test]
    fn normalize_digest_lowercases_and_trims() {
        let upper = ORCA_SHA.to_ascii_uppercase();
        let d = normalize_digest(Some(&format!("  SHA256:{upper}  ")));
        assert_eq!(d.as_deref(), Some(ORCA_SHA));
    }

    #[test]
    fn normalize_digest_accepts_bare_hex() {
        assert_eq!(normalize_digest(Some(ORCA_SHA)).as_deref(), Some(ORCA_SHA));
    }

    #[test]
    fn normalize_digest_rejects_everything_that_is_not_a_sha256() {
        assert_eq!(normalize_digest(None), None);
        assert_eq!(normalize_digest(Some("")), None);
        assert_eq!(normalize_digest(Some("sha256:")), None);
        assert_eq!(normalize_digest(Some(&format!("sha512:{ORCA_SHA}"))), None);
        assert_eq!(normalize_digest(Some("sha256:deadbeef")), None);
        assert_eq!(
            normalize_digest(Some(&format!("sha256:{}", "z".repeat(64)))),
            None
        );
    }

    #[test]
    fn release_for_digest_finds_the_newest_release() {
        let releases = vec![
            release(
                "v1.4.304",
                vec![asset_with_digest(
                    "orca-linux.AppImage",
                    10,
                    &format!("sha256:{ORCA_SHA}"),
                )],
            ),
            release(
                "v1.4.302",
                vec![asset_with_digest(
                    "orca-linux.AppImage",
                    9,
                    &format!("sha256:{OTHER_SHA}"),
                )],
            ),
        ];
        let found = release_for_digest(&releases, ORCA_SHA).expect("digest is present");
        assert_eq!(found.tag, "v1.4.304");
    }

    #[test]
    fn release_for_digest_finds_an_older_release() {
        let releases = vec![
            release(
                "v1.4.304",
                vec![asset_with_digest(
                    "orca-linux.AppImage",
                    10,
                    &format!("sha256:{OTHER_SHA}"),
                )],
            ),
            release(
                "v1.4.302",
                vec![asset_with_digest(
                    "orca-linux.AppImage",
                    9,
                    &format!("sha256:{ORCA_SHA}"),
                )],
            ),
        ];
        let found = release_for_digest(&releases, ORCA_SHA).expect("digest is present");
        assert_eq!(found.tag, "v1.4.302");
    }

    #[test]
    fn release_for_digest_prefers_the_newest_of_identical_assets() {
        // Two releases re-ship the exact same bytes. The first entry
        // (newest, as the API returns them) wins so an install of
        // those bytes reads as up-to-date rather than as a needless
        // re-download.
        let same = format!("sha256:{ORCA_SHA}");
        let releases = vec![
            release("v1.4.304", vec![asset_with_digest("a.AppImage", 10, &same)]),
            release("v1.4.303", vec![asset_with_digest("a.AppImage", 10, &same)]),
        ];
        let found = release_for_digest(&releases, ORCA_SHA).expect("digest is present");
        assert_eq!(found.tag, "v1.4.304");
    }

    #[test]
    fn release_for_digest_ignores_missing_and_foreign_digests() {
        let releases = vec![
            release("v1.4.304", vec![asset("orca-linux.AppImage", 10)]),
            release(
                "v1.4.302",
                vec![asset_with_digest(
                    "orca-linux.AppImage",
                    9,
                    &format!("sha512:{ORCA_SHA}"),
                )],
            ),
        ];
        assert!(release_for_digest(&releases, ORCA_SHA).is_none());
        assert!(release_for_digest(&[], ORCA_SHA).is_none());
    }

    #[test]
    fn release_for_digest_is_case_insensitive_on_the_recorded_sha() {
        let releases = vec![release(
            "v1.4.304",
            vec![asset_with_digest(
                "orca-linux.AppImage",
                10,
                &format!("sha256:{ORCA_SHA}"),
            )],
        )];
        let upper = ORCA_SHA.to_ascii_uppercase();
        let found = release_for_digest(&releases, &upper).expect("digest is present");
        assert_eq!(found.tag, "v1.4.304");
    }

    #[test]
    fn rest_release_list_parses_asset_digests() {
        // Wire contract for the `/releases` list endpoint: `digest` is
        // `"sha256:<hex>"` on newer assets and `null` (or absent) on
        // older ones.
        let json = format!(
            r#"[
              {{"tag_name":"v2","assets":[
                 {{"name":"a.AppImage","size":1,"browser_download_url":"https://x/a","digest":"sha256:{ORCA_SHA}"}}]}},
              {{"tag_name":"v1","assets":[
                 {{"name":"b.AppImage","size":2,"browser_download_url":"https://x/b","digest":null}},
                 {{"name":"c.AppImage","size":3,"browser_download_url":"https://x/c"}}]}}
            ]"#
        );
        let parsed: Vec<RestRelease> = serde_json::from_str(&json).unwrap();
        let releases: Vec<Release> = parsed.into_iter().map(RestRelease::into_release).collect();
        assert_eq!(releases.len(), 2);
        assert_eq!(
            releases[0].assets[0].digest.as_deref(),
            Some(format!("sha256:{ORCA_SHA}").as_str())
        );
        assert!(releases[1].assets[0].digest.is_none());
        assert!(releases[1].assets[1].digest.is_none());
        let found = release_for_digest(&releases, ORCA_SHA).expect("digest is present");
        assert_eq!(found.tag, "v2");
    }

    /// Live check against `stablyai/orca`: the digest of the asset in
    /// the latest release must resolve back to that release. Read-only
    /// (release metadata via the REST API); run with
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore = "hits the network via the GitHub REST API"]
    fn find_release_by_digest_against_live_orca() {
        let r = parse("gh:stablyai/orca").unwrap();
        let (tag, asset) = resolve_release(&r).expect("orca publishes an AppImage");
        let digest = asset.digest.clone().expect("latest orca asset has a digest");
        let found = find_release_by_digest(&r, &normalize_digest(Some(&digest)).unwrap())
            .expect("release list is reachable")
            .expect("the latest asset's digest is in the release list");
        assert_eq!(found.tag, tag);
    }
}
