//! `aim upgrade` — replace an installed `AppImage` with a newer
//! release. Currently supports `gh:` sources only.
//!
//! The installed version is not always recorded: an `AppImage` whose
//! filename carries no version (orca's `orca-linux.AppImage`) is
//! identified with `version: None`. Rather than refusing to compare,
//! the upgrade looks the installed file's SHA-256 up in GitHub's
//! per-asset `digest` fields and compares against the tag of the
//! release that shipped those bytes.

use std::cmp::Ordering;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::desktop;
use crate::download;
use crate::error::{Error, Result};
use crate::gh;
use crate::hash;
use crate::icon;
use crate::identity;
use crate::paths::{Layout, ensure_dir};
use crate::staging;
use crate::state::{AppRecord, Source, State};

/// Parse a version string into a list of numeric components. Tolerant
/// of `v`-prefixes, `release-` prefixes, and a final non-numeric
/// pre-release segment.
#[must_use]
pub fn parse_version(s: &str) -> Option<Vec<u32>> {
    let s = s.trim().trim_start_matches('v').trim_start_matches("release-");
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in s.split(|c: char| c == '.' || c == '-' || c == '+') {
        if part.is_empty() {
            continue;
        }
        // Extract the leading numeric prefix; the rest of the
        // segment is treated as a pre-release / build tag we ignore.
        let numeric_end = part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len());
        let numeric = &part[..numeric_end];
        if numeric.is_empty() {
            // Non-numeric segment like "beta" or "rc": stop parsing
            // (the prior zero-or-more components are still valid).
            break;
        }
        match numeric.parse::<u32>() {
            Ok(n) => out.push(n),
            Err(_) => break,
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Lexicographic compare on numeric version components, with the
/// shorter list considered equal if its trailing components are
/// all zero (semver rule: `1.0 == 1.0.0`).
pub fn compare(a: &[u32], b: &[u32]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        match x.cmp(y) {
            Ordering::Equal => continue,
            non_eq => return non_eq,
        }
    }
    // All zipped components are equal; the rest of the longer
    // list must be all-zero for the versions to be equal.
    let rest: &[u32] = if a.len() > b.len() { &a[b.len()..] } else { &b[a.len()..] };
    for x in rest {
        if *x != 0 {
            return if a.len() > b.len() { Ordering::Greater } else { Ordering::Less };
        }
    }
    Ordering::Equal
}

/// What happened when upgrading one install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A new release was installed; state was mutated and saved.
    Upgraded {
        from: String,
        to: String,
        /// First 12 hex chars of the new file's SHA-256, for the
        /// success line.
        sha12: String,
    },
    /// The installed version equals upstream; nothing to do.
    UpToDate { tag: String },
    /// The installed version is *newer* than upstream; downgrade
    /// refused.
    Ahead { local: String, upstream: String },
}

/// Run `aim upgrade <id>`.
pub fn run(target: &str, layout: &Layout) -> Result<()> {
    let mut state = State::load(&layout.state_file)?;
    let (old_key, old_record) = state.lookup(target)?;
    match upgrade_one(&Github, &mut state, &old_key, &old_record, layout)? {
        Outcome::Upgraded { from, to, sha12 } => {
            println!("upgraded {from} → {to} (sha256={sha12})");
        }
        Outcome::UpToDate { tag } => {
            println!("already up-to-date ({tag})");
        }
        Outcome::Ahead { local, upstream } => {
            return Err(Error::InvalidTarget {
                message: format!(
                    "local {local} is ahead of upstream {upstream}; refusing to downgrade"
                ),
            });
        }
    }
    Ok(())
}

/// Run `aim upgrade --all`: check every `gh:` install for a newer
/// upstream release and upgrade the ones that lag. Non-`gh:`
/// installs are counted and skipped — there is nothing to resolve
/// them against. A failing app does not abort the batch: its
/// error is printed, the run continues, and the command exits
/// non-zero at the end if anything failed.
pub fn run_all(layout: &Layout) -> Result<()> {
    let mut state = State::load(&layout.state_file)?;
    let candidates = gh_candidates(&state);
    let non_gh = state.apps.len() - candidates.len();
    if candidates.is_empty() {
        println!(
            "nothing to upgrade: no gh: installs ({} tracked, all local/unknown-source)",
            state.apps.len()
        );
        return Ok(());
    }
    let skip_note = if non_gh > 0 {
        format!(" ({non_gh} local/unknown-source install(s) skipped)")
    } else {
        String::new()
    };
    println!("checking {} gh: install(s) for updates{skip_note}", candidates.len());

    let mut upgraded = 0usize;
    let mut up_to_date = 0usize;
    let mut ahead = 0usize;
    let mut failed: Vec<String> = Vec::new();

    for key in &candidates {
        // The record is cloned so `upgrade_one` can mutate `state`
        // (remove old key, insert new key) without borrow fights.
        let Some(record) = state.apps.get(key).cloned() else {
            // Re-keyed by an earlier iteration in this same batch
            // (or removed concurrently); nothing to do.
            continue;
        };
        match upgrade_one(&Github, &mut state, key, &record, layout) {
            Ok(Outcome::Upgraded { from, to, sha12 }) => {
                println!("upgraded {from} → {to} (sha256={sha12})");
                upgraded += 1;
            }
            Ok(Outcome::UpToDate { tag }) => {
                println!("{key}: already up-to-date ({tag})");
                up_to_date += 1;
            }
            Ok(Outcome::Ahead { local, upstream }) => {
                println!("{key}: local {local} ahead of upstream {upstream}, skipping");
                ahead += 1;
            }
            Err(e) => {
                eprintln!("× {key}: {e}");
                failed.push(key.clone());
            }
        }
    }

    println!(
        "summary: {upgraded} upgraded, {up_to_date} up-to-date, {ahead} ahead, {} failed",
        failed.len()
    );
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Error::UpgradeBatch {
            count: failed.len(),
            keys: failed.join(", "),
        })
    }
}

/// Keys of the upgradable (`gh:`-sourced) installs, in the stable
/// `BTreeMap` (alphabetical) order.
fn gh_candidates(state: &State) -> Vec<String> {
    state
        .apps
        .iter()
        .filter(|(_, rec)| matches!(rec.source, Source::Gh { .. }))
        .map(|(k, _)| k.clone())
        .collect()
}

/// The network legs of an upgrade, behind a seam so the version
/// comparison and the re-key / in-place state machine can be tested
/// without touching GitHub.
trait Upstream {
    /// Resolve the latest release: its tag and the asset to install.
    fn latest(&self, r: &gh::GhRef) -> Result<(String, gh::Asset)>;
    /// Find the release that shipped a file with this SHA-256, if
    /// any. `Ok(None)` means "not in the searched window".
    fn find_by_digest(&self, r: &gh::GhRef, sha256: &str) -> Result<Option<gh::Release>>;
    /// Materialise `asset` in `cache_dir`.
    fn fetch(&self, asset: &gh::Asset, cache_dir: &Path) -> Result<download::Downloaded>;
}

/// The real thing: GitHub for metadata, plain HTTP for the asset.
struct Github;

impl Upstream for Github {
    fn latest(&self, r: &gh::GhRef) -> Result<(String, gh::Asset)> {
        gh::resolve_release(r)
    }

    fn find_by_digest(&self, r: &gh::GhRef, sha256: &str) -> Result<Option<gh::Release>> {
        gh::find_release_by_digest(r, sha256)
    }

    fn fetch(&self, asset: &gh::Asset, cache_dir: &Path) -> Result<download::Downloaded> {
        download::download(&asset.url, cache_dir, Some(&asset.name))
    }
}

/// Which release the installed file came from, as far as we can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalVersion {
    /// The record carries a usable `version`.
    Recorded(String),
    /// The record has no usable version, but the installed file's
    /// SHA-256 matched the `digest` of an asset in an upstream
    /// release, so that release's tag stands in for it.
    Recovered(String),
    /// Neither the record nor the release digests identify it.
    Unknown,
}

impl LocalVersion {
    fn tag(&self) -> Option<&str> {
        match self {
            Self::Recorded(t) | Self::Recovered(t) => Some(t),
            Self::Unknown => None,
        }
    }
}

/// Decide which release the installed file came from.
///
/// A recorded version that parses wins outright — no network call.
/// Otherwise the installed file's SHA-256 is looked up among the
/// upstream release digests, which recovers a version for `AppImages`
/// whose filename never carried one. A digest miss is not an error:
/// it just leaves the version unknown, and the caller reports that it
/// cannot compare.
fn local_version(
    net: &dyn Upstream,
    gh_ref: &gh::GhRef,
    record: &AppRecord,
) -> Result<LocalVersion> {
    if let Some(v) = record
        .version
        .as_deref()
        .filter(|v| parse_version(v).is_some())
    {
        return Ok(LocalVersion::Recorded(v.to_string()));
    }

    let sha = record.sha256.trim();
    if sha.is_empty() {
        return Ok(LocalVersion::Unknown);
    }
    Ok(net
        .find_by_digest(gh_ref, sha)?
        .map_or(LocalVersion::Unknown, |release| {
            LocalVersion::Recovered(release.tag)
        }))
}

/// Upgrade one install. `state` is mutated and saved only when a
/// new release is actually installed; "up-to-date" and "ahead"
/// leave everything untouched. Network is touched to resolve the
/// latest release, plus once more to look the installed file's
/// digest up when the record carries no usable version.
fn upgrade_one(
    net: &dyn Upstream,
    state: &mut State,
    old_key: &str,
    old_record: &AppRecord,
    layout: &Layout,
) -> Result<Outcome> {
    // 1. Refuse non-`gh:` sources for slice 10; the design-time
    //    discussion was that upgrades ride the same resolver as
    //    install. Url sources could be handled by an
    //    ETag/If-Modified-Since dance in a future slice.
    let (owner, repo) = match &old_record.source {
        Source::Gh { owner, repo } => (owner.clone(), repo.clone()),
        other => {
            return Err(Error::InvalidTarget {
                message: format!(
                    "upgrades are only supported for gh: installs (this one is {other:?})"
                ),
            });
        }
    };

    // 2. Resolve the latest release.
    let gh_ref = gh::GhRef {
        owner: owner.clone(),
        repo: repo.clone(),
        version: None,
    };
    let (upstream_tag, asset) = net.latest(&gh_ref)?;

    // 3. Compare versions. Bail early for up-to-date / ahead.
    let local = local_version(net, &gh_ref, old_record)?;
    let local_tag = local.tag();
    let local_v = local_tag.and_then(parse_version);
    let upstream_v = parse_version(&upstream_tag);
    match (local_v, upstream_v) {
        (Some(l), Some(u)) => match compare(&l, &u) {
            Ordering::Equal => return Ok(Outcome::UpToDate { tag: upstream_tag }),
            Ordering::Greater => {
                return Ok(Outcome::Ahead {
                    local: local_tag.unwrap_or("?").to_string(),
                    upstream: upstream_tag,
                });
            }
            Ordering::Less => {} // proceed
        },
        _ => {
            return Err(Error::InvalidTarget {
                message: format!(
                    "cannot compare versions: local={} upstream={upstream_tag}",
                    local_tag
                        .unwrap_or("<unknown: no recorded version and no matching release digest>")
                ),
            });
        }
    }
    eprintln!("upgrading {old_key} → {} ({upstream_tag})", asset.name);
    install_new_release(net, state, old_key, old_record, layout, &gh_ref, &asset)
}

/// Download `asset` and atomically swap it in as the replacement
/// for `old_key`'s install — the download → identify → hash →
/// cache-swap → re-render → state-update pipeline (steps 4-13
/// below). Mutates and saves `state` only on success.
fn install_new_release(
    net: &dyn Upstream,
    state: &mut State,
    old_key: &str,
    old_record: &AppRecord,
    layout: &Layout,
    gh_ref: &gh::GhRef,
    asset: &gh::Asset,
) -> Result<Outcome> {
    // 4. Download the new asset.
    let cache_dir = layout.data_dir.join("downloads");
    let dl = net.fetch(asset, &cache_dir)?;

    // 5. Identify the new AppImage (may have a different id or
    //    version than the asset filename suggests).
    let ident = identity::identify(&dl.path)?;
    let new_id = ident.id.clone();
    let new_version = ident.version.clone();
    let new_key = match &new_version {
        Some(v) => format!("{new_id}@{v}"),
        None => new_id.clone(),
    };

    // 6. Bail if the new key already exists in state — unless it is
    //    this very install's key. An in-place upgrade (the new file
    //    identifies to the same id@version, e.g. a version-less
    //    AppImage, or a release re-cut under the same tag) replaces
    //    the cached file under the unchanged key.
    let in_place = new_key == old_key;
    if !in_place && state.apps.contains_key(&new_key) {
        return Err(Error::AlreadyInstalled {
            id: new_id,
            version: new_version.unwrap_or_else(|| "?".to_string()),
        });
    }

    // 7. Hash + size the new file.
    let (new_hash, new_size) = hash::hash_file(&dl.path)?;

    // 8. Build the new record, preserving per-app overrides and
    //    the integration flag.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let mut new_record = AppRecord {
        id: new_id.clone(),
        version: new_version.clone(),
        sha256: new_hash.clone(),
        size_bytes: new_size,
        integrated: old_record.integrated,
        source: Source::Gh {
            owner: gh_ref.owner.clone(),
            repo: gh_ref.repo.clone(),
        },
        icon_size_px: None,
        icon_path: None,
        env: old_record.env.clone(),
        extra_exec_args: old_record.extra_exec_args.clone(),
        comment: old_record.comment.clone(),
        categories: old_record.categories.clone(),
        mime_types: old_record.mime_types.clone(),
        installed_at_secs: now,
    };

    // 9. Extract icon (best-effort; mirrors the install pipeline).
    if let Some(extracted) = icon::extract(&new_key, &dl.path, layout)? {
        new_record.icon_size_px = Some(extracted.size_px);
        if let Ok(rel) = extracted.on_disk.strip_prefix(&layout.icons_dir) {
            new_record.icon_path = Some(rel.to_string_lossy().into_owned());
        }
    }

    // 10. Atomic cache placement: write to a tempfile inside the
    //     new app dir, chmod 0755, persist (rename) to AppImage.
    let new_app_dir = layout.app_dir(&new_key);
    ensure_dir(&new_app_dir)?;
    let dest = new_app_dir.join("AppImage");
    let tmp = tempfile::Builder::new()
        .prefix("AppImage.")
        .tempfile_in(&new_app_dir)?;
    std::fs::copy(&dl.path, tmp.path())?;
    let mut perm = std::fs::metadata(tmp.path())?.permissions();
    perm.set_mode(0o755);
    std::fs::set_permissions(tmp.path(), perm)?;
    tmp.persist(&dest).map_err(|e| Error::Path {
        path: dest.clone(),
        source: e.error,
    })?;

    // 11. Re-render the integration artefacts under the new key
    //     when integrated.
    if new_record.integrated {
        let desktop_text = desktop::render(&new_record, &dest);
        staging::atomic_write(
            &layout.desktop_file(&new_key),
            desktop_text.as_bytes(),
        )?;
        staging::symlink(&dest, &layout.bin_link(&new_key))?;
    }

    // 12. Remove the OLD integration artefacts (if any), then drop
    //     the OLD app dir. Done after step 11 so a partial
    //     failure leaves the system in a state with the new
    //     artefacts + the old key still pointing at the new
    //     cache; the user can `aim remove <new>` and re-install.
    //     An in-place upgrade has already overwritten both the
    //     artefacts and the cached file above, so there is nothing
    //     old left to clean up.
    if !in_place {
        if old_record.integrated {
            staging::remove_any(&layout.desktop_file(old_key));
            staging::remove_any(&layout.bin_link(old_key));
        }
        let old_app_dir = layout.app_dir(old_key);
        if old_app_dir.exists() {
            let _ = std::fs::remove_dir_all(&old_app_dir);
        }
    }

    // 13. Update state: drop the old record, insert the new one.
    state.apps.remove(old_key);
    state.apps.insert(new_key.clone(), new_record);
    state.save(&layout.state_file)?;

    Ok(Outcome::Upgraded {
        from: old_key.to_string(),
        to: new_key,
        sha12: new_hash[..12].to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn record(source: Source) -> AppRecord {
        AppRecord {
            id: "app".to_string(),
            version: Some("1.0.0".to_string()),
            sha256: "0".repeat(64),
            size_bytes: 1024,
            integrated: false,
            source,
            icon_size_px: None,
            icon_path: None,
            env: BTreeMap::new(),
            extra_exec_args: Vec::new(),
            comment: None,
            categories: Vec::new(),
            mime_types: Vec::new(),
            installed_at_secs: 0,
        }
    }

    fn fresh_home() -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("aim-upgrade-test-{nanos}"))
    }

    /// `run`/`run_all`'s network legs (`gh::resolve_release`,
    /// `download::download`) are verified by the manual e2e runs;
    /// these tests cover the pure selection and no-op paths.
    #[test]
    fn gh_candidates_selects_only_gh_sources_in_key_order() {
        let mut state = State::new();
        state.apps.insert(
            "zeta@1.0".to_string(),
            record(Source::Gh {
                owner: "o".to_string(),
                repo: "r".to_string(),
            }),
        );
        state.apps.insert(
            "alpha@2.0".to_string(),
            record(Source::Local {
                path: "/tmp/a".to_string(),
            }),
        );
        state.apps.insert("mid".to_string(), record(Source::Unknown));
        state.apps.insert(
            "beta@1.1".to_string(),
            record(Source::Gh {
                owner: "o2".to_string(),
                repo: "r2".to_string(),
            }),
        );

        assert_eq!(
            gh_candidates(&state),
            vec!["beta@1.1".to_string(), "zeta@1.0".to_string()]
        );
    }

    #[test]
    fn run_all_without_gh_installs_is_a_noop_ok() {
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        std::fs::create_dir_all(&layout.data_dir).unwrap();

        let mut state = State::new();
        state.apps.insert(
            "localapp".to_string(),
            record(Source::Local {
                path: "/tmp/x".to_string(),
            }),
        );
        state.save(&layout.state_file).unwrap();

        // No gh: installs → prints "nothing to upgrade", returns
        // Ok, and never touches the network.
        assert!(run_all(&layout).is_ok());

        // State untouched by the no-op batch.
        let reloaded = State::load(&layout.state_file).unwrap();
        assert_eq!(reloaded.apps.len(), 1);
        assert!(matches!(
            reloaded.apps["localapp"].source,
            Source::Local { .. }
        ));

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn run_all_on_empty_state_is_ok() {
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        // No state file at all → State::load gives a fresh empty
        // state; the batch is a no-op.
        assert!(run_all(&layout).is_ok());
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn parse_basic_versions() {
        assert_eq!(parse_version("1.2.3"), Some(vec![1, 2, 3]));
        assert_eq!(parse_version("v1.2.3"), Some(vec![1, 2, 3]));
        assert_eq!(parse_version("0.22.0"), Some(vec![0, 22, 0]));
    }

    #[test]
    fn parse_handles_release_prefix() {
        assert_eq!(parse_version("release-1.2.3"), Some(vec![1, 2, 3]));
    }

    #[test]
    fn parse_stops_at_pre_release() {
        assert_eq!(parse_version("1.0.0-beta.1"), Some(vec![1, 0, 0]));
        assert_eq!(parse_version("2.0.0rc1"), Some(vec![2, 0, 0]));
    }

    #[test]
    fn parse_short_versions() {
        assert_eq!(parse_version("1.0"), Some(vec![1, 0]));
        assert_eq!(parse_version("1"), Some(vec![1]));
    }

    #[test]
    fn parse_invalid() {
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("latest"), None);
        assert_eq!(parse_version("v"), None);
    }

    #[test]
    fn compare_equal_with_diff_lengths() {
        assert_eq!(compare(&[1, 0, 0], &[1, 0]), Ordering::Equal);
        assert_eq!(compare(&[1, 0], &[1, 0, 0]), Ordering::Equal);
    }

    #[test]
    fn compare_less() {
        assert_eq!(compare(&[0, 22, 0], &[0, 22, 1]), Ordering::Less);
        assert_eq!(compare(&[1, 0, 0], &[1, 0, 1]), Ordering::Less);
    }

    #[test]
    fn compare_greater() {
        assert_eq!(compare(&[1, 1, 0], &[1, 0, 5]), Ordering::Greater);
    }

    // ─── version recovery + in-place upgrade ────────────────────────

    /// SHA-256 of the "old" release asset in the fixtures below.
    const SHA_OLD: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    /// SHA-256 of the "new" release asset in the fixtures below.
    const SHA_NEW: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn gh_record(id: &str, version: Option<&str>, sha256: &str) -> AppRecord {
        AppRecord {
            id: id.to_string(),
            version: version.map(str::to_string),
            sha256: sha256.to_string(),
            source: Source::Gh {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            ..record(Source::Unknown)
        }
    }

    fn asset(name: &str, digest: Option<&str>) -> gh::Asset {
        gh::Asset {
            name: name.to_string(),
            url: format!("https://example.invalid/{name}"),
            size_bytes: 4096,
            digest: digest.map(str::to_string),
        }
    }

    fn release(tag: &str, name: &str, sha256: &str) -> gh::Release {
        gh::Release {
            tag: tag.to_string(),
            assets: vec![asset(name, Some(&format!("sha256:{sha256}")))],
        }
    }

    /// A minimal type-2 `AppImage`: ELF magic plus the `AI\x02` marker
    /// `identity::identify` looks for. Nothing in it is a real
    /// executable, so the `--appimage-extract` probe fails and
    /// identification falls back to the filename.
    fn fake_appimage_bytes() -> Vec<u8> {
        let mut bytes = vec![0x7f, b'E', b'L', b'F', 0x02, 0x01, 0x01, 0x00, b'A', b'I', 0x02];
        bytes.resize(4096, 0);
        bytes
    }

    /// Network stand-in: answers from fixtures, writes the "download"
    /// into the cache dir, and counts what it was asked.
    struct FakeUpstream {
        latest_tag: String,
        latest_asset: gh::Asset,
        /// Releases the digest search can see, newest first.
        releases: Vec<gh::Release>,
        payload: Vec<u8>,
        digest_lookups: std::cell::Cell<usize>,
        fetches: std::cell::Cell<usize>,
    }

    impl FakeUpstream {
        fn new(latest_tag: &str, asset_name: &str) -> Self {
            Self::with_releases(latest_tag, asset_name, Vec::new())
        }

        fn with_releases(latest_tag: &str, asset_name: &str, releases: Vec<gh::Release>) -> Self {
            Self {
                latest_tag: latest_tag.to_string(),
                latest_asset: asset(asset_name, None),
                releases,
                payload: fake_appimage_bytes(),
                digest_lookups: std::cell::Cell::new(0),
                fetches: std::cell::Cell::new(0),
            }
        }
    }

    impl Upstream for FakeUpstream {
        fn latest(&self, _r: &gh::GhRef) -> Result<(String, gh::Asset)> {
            Ok((self.latest_tag.clone(), self.latest_asset.clone()))
        }

        fn find_by_digest(&self, _r: &gh::GhRef, sha256: &str) -> Result<Option<gh::Release>> {
            self.digest_lookups.set(self.digest_lookups.get() + 1);
            Ok(gh::release_for_digest(&self.releases, sha256).cloned())
        }

        fn fetch(&self, asset: &gh::Asset, cache_dir: &Path) -> Result<download::Downloaded> {
            self.fetches.set(self.fetches.get() + 1);
            std::fs::create_dir_all(cache_dir)?;
            let path = cache_dir.join(&asset.name);
            std::fs::write(&path, &self.payload)?;
            let mut perm = std::fs::metadata(&path)?.permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&path, perm)?;
            Ok(download::Downloaded {
                path,
                size_bytes: self.payload.len() as u64,
            })
        }
    }

    #[test]
    fn upgrade_is_up_to_date_when_the_digest_matches_the_latest_release() {
        // orca's shape: no recorded version, but the installed file's
        // SHA-256 is the digest of the latest release's asset. The
        // recovered tag equals upstream, so nothing is downloaded.
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        let rec = gh_record("orca-linux", None, SHA_OLD);
        let key = rec.key();
        let mut state = State::new();
        state.apps.insert(key.clone(), rec.clone());

        let net = FakeUpstream::with_releases(
            "v1.4.304",
            "orca-linux.AppImage",
            vec![
                release("v1.4.304", "orca-linux.AppImage", SHA_OLD),
                release("v1.4.302", "orca-linux.AppImage", SHA_NEW),
            ],
        );

        let outcome = upgrade_one(&net, &mut state, &key, &rec, &layout).unwrap();
        assert_eq!(
            outcome,
            Outcome::UpToDate {
                tag: "v1.4.304".to_string()
            }
        );
        assert_eq!(net.digest_lookups.get(), 1);
        assert_eq!(net.fetches.get(), 0);
        // State untouched by an up-to-date install.
        assert_eq!(state.apps[&key].sha256, SHA_OLD);

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn upgrade_recovers_a_version_less_install_and_replaces_it_in_place() {
        // The installed file's digest belongs to an *older* release,
        // so the upgrade proceeds. The downloaded file identifies to
        // `orca-linux` with no version, exactly like the old one, so
        // the key does not change: the cached file is replaced under
        // the same key instead of tripping AlreadyInstalled.
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        let rec = gh_record("orca-linux", None, SHA_OLD);
        let key = rec.key();
        assert_eq!(key, "orca-linux");

        let app_dir = layout.app_dir(&key);
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(app_dir.join("AppImage"), b"stale").unwrap();

        let mut state = State::new();
        state.apps.insert(key.clone(), rec.clone());

        let net = FakeUpstream::with_releases(
            "v1.4.304",
            "orca-linux.AppImage",
            vec![
                release("v1.4.304", "orca-linux.AppImage", SHA_NEW),
                release("v1.4.302", "orca-linux.AppImage", SHA_OLD),
            ],
        );

        let outcome = upgrade_one(&net, &mut state, &key, &rec, &layout).unwrap();
        match outcome {
            Outcome::Upgraded { from, to, .. } => {
                assert_eq!(from, key);
                assert_eq!(to, key);
            }
            other => panic!("expected an upgrade, got {other:?}"),
        }
        assert_eq!(net.digest_lookups.get(), 1);
        assert_eq!(net.fetches.get(), 1);

        // Same single key, now recording the new file.
        assert_eq!(state.apps.len(), 1);
        let placed = app_dir.join("AppImage");
        assert_eq!(std::fs::read(&placed).unwrap(), net.payload);
        let (sha, size) = hash::hash_file(&placed).unwrap();
        let new_rec = &state.apps[&key];
        assert_eq!(new_rec.sha256, sha);
        assert_eq!(new_rec.size_bytes, size);
        assert_eq!(new_rec.version, None);
        assert!(matches!(new_rec.source, Source::Gh { .. }));

        // And it was persisted, not just held in memory.
        let reloaded = State::load(&layout.state_file).unwrap();
        assert_eq!(reloaded.apps[&key].sha256, sha);

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn upgrade_in_place_keeps_the_key_and_skips_old_cleanup() {
        // Old key `app@1.1.0`; the downloaded file identifies to the
        // same id@version (a release re-cut under a newer tag without
        // bumping the embedded version). The old app dir must survive
        // — it *is* the new one — and the record's own key must not be
        // treated as a collision.
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        let rec = gh_record("app", Some("1.1.0"), SHA_OLD);
        let key = rec.key();
        assert_eq!(key, "app@1.1.0");

        let app_dir = layout.app_dir(&key);
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(app_dir.join("AppImage"), b"stale").unwrap();

        let mut state = State::new();
        state.apps.insert(key.clone(), rec.clone());

        let net = FakeUpstream::new("v1.2.0", "app-1.1.0.AppImage");
        let outcome = upgrade_one(&net, &mut state, &key, &rec, &layout).unwrap();
        match outcome {
            Outcome::Upgraded { from, to, .. } => {
                assert_eq!(from, key);
                assert_eq!(to, key);
            }
            other => panic!("expected an upgrade, got {other:?}"),
        }
        // A recorded, parseable version means no digest lookup.
        assert_eq!(net.digest_lookups.get(), 0);
        assert_eq!(state.apps.len(), 1);
        assert_eq!(
            std::fs::read(app_dir.join("AppImage")).unwrap(),
            net.payload
        );

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn upgrade_still_refuses_a_foreign_key_collision() {
        // The new file identifies to `app@1.1.0`, a key another
        // install owns. That is a genuine conflict, not an in-place
        // upgrade, and must still be refused with nothing re-keyed.
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        let rec = gh_record("app", Some("1.0.0"), SHA_OLD);
        let key = rec.key();
        let mut state = State::new();
        state.apps.insert(key.clone(), rec.clone());
        state.apps.insert(
            "app@1.1.0".to_string(),
            gh_record("app", Some("1.1.0"), SHA_NEW),
        );

        let net = FakeUpstream::new("v1.1.0", "app-1.1.0.AppImage");
        let err = upgrade_one(&net, &mut state, &key, &rec, &layout).unwrap_err();
        assert!(
            matches!(err, Error::AlreadyInstalled { .. }),
            "expected AlreadyInstalled, got {err:?}"
        );
        assert_eq!(state.apps.len(), 2);
        assert!(state.apps.contains_key(&key));

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn upgrade_reports_when_no_version_can_be_determined() {
        // No recorded version and the digest is in no release: the
        // comparison is impossible, and saying so beats guessing.
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        let rec = gh_record("mystery", None, SHA_OLD);
        let key = rec.key();
        let mut state = State::new();
        state.apps.insert(key.clone(), rec.clone());

        let net = FakeUpstream::with_releases(
            "v2.0.0",
            "mystery.AppImage",
            vec![release("v2.0.0", "mystery.AppImage", SHA_NEW)],
        );
        let err = upgrade_one(&net, &mut state, &key, &rec, &layout).unwrap_err();
        match err {
            Error::InvalidTarget { message } => {
                assert!(message.contains("cannot compare versions"), "{message}");
                assert!(
                    message.contains("no matching release digest"),
                    "{message}"
                );
            }
            other => panic!("expected InvalidTarget, got {other:?}"),
        }
        assert_eq!(net.fetches.get(), 0);
        assert_eq!(state.apps.len(), 1);

        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn upgrade_falls_back_to_digests_when_the_recorded_version_is_unparseable() {
        // `version: Some("latest")` parses to nothing, so the digest
        // lookup is the only way to compare. The recovered tag lags
        // upstream, so the install is upgraded — and re-keyed, because
        // the downloaded file identifies to a version-less `orca-linux`
        // rather than the bogus `orca-linux@latest`.
        let home = fresh_home();
        let layout = Layout::with_home(home.clone());
        let rec = gh_record("orca-linux", Some("latest"), SHA_OLD);
        let key = rec.key();
        assert_eq!(key, "orca-linux@latest");
        let mut state = State::new();
        state.apps.insert(key.clone(), rec.clone());

        let net = FakeUpstream::with_releases(
            "v1.4.304",
            "orca-linux.AppImage",
            vec![
                release("v1.4.304", "orca-linux.AppImage", SHA_NEW),
                release("v1.4.302", "orca-linux.AppImage", SHA_OLD),
            ],
        );

        let outcome = upgrade_one(&net, &mut state, &key, &rec, &layout).unwrap();
        match outcome {
            Outcome::Upgraded { from, to, .. } => {
                assert_eq!(from, "orca-linux@latest");
                assert_eq!(to, "orca-linux");
            }
            other => panic!("expected an upgrade, got {other:?}"),
        }
        assert_eq!(net.digest_lookups.get(), 1);
        assert!(!state.apps.contains_key("orca-linux@latest"));
        assert!(state.apps.contains_key("orca-linux"));

        std::fs::remove_dir_all(&home).ok();
    }
}
