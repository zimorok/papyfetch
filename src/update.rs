//! Self-update: check the GitHub releases for a newer papyfetch and, on
//! request, download + verify + replace the running executable in place.
//!
//! Latest-version detection takes the highest valid version from the GitHub
//! releases list — GitHub's own "latest release" (the `releases/latest`
//! redirect) is ordered by publication time, so releases published seconds
//! apart can leave the older version as "latest" forever; the rate-limit-free
//! redirect is the fallback when the API is unreachable. The result is cached
//! for 24 h in `update-check.json` beside the settings file, so a passive
//! startup check costs at most one request a day.
//!
//! Installation streams the platform release asset into the executable's own
//! directory (an atomic rename on Unix cannot cross filesystems), verifies it
//! against the release's `<asset>.sha256` sidecar when one exists (0.4.9+),
//! then swaps it in via `self-replace`: on Unix the running process keeps the
//! old inode while the new file is renamed over it; on Windows the old exe is
//! renamed aside and deleted at shutdown. Either way the user restarts.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const REPO_OWNER: &str = "zimorok";
const REPO_NAME: &str = "papyfetch";
/// A cached "latest release" is trusted for this long before re-checking.
const CHECK_TTL_SECS: u64 = 24 * 3600;

/// The version compiled into this binary (`--version` reports the same).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// State cached between runs: when we last checked, the newest tag we saw,
/// and the tag we already announced (so each version is announced once).
#[derive(Debug, Default, Serialize, Deserialize)]
struct CheckState {
    last_check: Option<u64>,
    latest_tag: Option<String>,
    notified_tag: Option<String>,
}

/// What the GUI and `--check-update` report.
#[derive(Debug, Serialize)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: Option<String>,
    pub up_to_date: bool,
    pub checked_at: Option<u64>,
}

/// Outcome of `--update` / the GUI's Update button.
#[derive(Debug)]
pub struct ApplyReport {
    pub updated: bool,
    pub from: String,
    pub to: String,
}

// ---------------------------------------------------------------------------
// version + asset helpers (pure, unit-tested)
// ---------------------------------------------------------------------------

/// Parse a `vX.Y.Z` tag (or bare `X.Y.Z`) into a comparable triple.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let mut parts = v.split('.');
    let a: u64 = parts.next()?.trim().parse().ok()?;
    let b: u64 = parts.next()?.trim().parse().ok()?;
    let c: u64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None; // more than X.Y.Z — not a tag we ship
    }
    Some((a, b, c))
}

/// Is `latest` strictly newer than `current`? Malformed inputs answer `false`
/// (an unparseable tag never nags).
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Extract the tag from a `releases/latest` redirect `Location` header.
pub fn tag_from_location(loc: &str) -> Option<String> {
    let (_, tag) = loc.split_once("/releases/tag/")?;
    let tag = tag.trim_matches(|c: char| c == '/' || c.is_whitespace());
    if parse_version(tag).is_some() {
        Some(tag.to_string())
    } else {
        None
    }
}

/// The release asset for this platform, matching the CI naming scheme
/// (`papyfetch-<version>-<target>`). `None` for an unshipped platform.
pub fn asset_name(version: &str) -> Option<String> {
    let target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x86_64",
        ("macos", "aarch64") => "macos-aarch64",
        ("windows", "x86_64") => "windows-x86_64.exe",
        _ => return None,
    };
    Some(format!("papyfetch-{version}-{target}"))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// cached state
// ---------------------------------------------------------------------------

fn state_path() -> PathBuf {
    crate::settings::Settings::path()
        .parent()
        .map(|p| p.join("update-check.json"))
        .unwrap_or_else(std::env::temp_dir)
}

fn load_state() -> CheckState {
    std::fs::read(state_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_state(state: &CheckState) {
    if let Some(p) = state_path().parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(text) = serde_json::to_string_pretty(state) {
        let _ = std::fs::write(state_path(), text);
    }
}

fn check_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("papyfetch/{CURRENT_VERSION}"))
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("[PF-UPD-NET] http client")
}

/// Resolve the newest release tag. The releases *list* API is preferred: it
/// is the only source with correct version semantics — GitHub's own
/// "latest release" (the redirect trick and `/releases/latest`) is ordered by
/// publication time, so two releases published seconds apart can leave the
/// older version as GitHub's "latest" forever. The rate-limit-free redirect
/// is the fallback when the API is unreachable or rate-limited.
async fn fetch_latest_tag(client: &reqwest::Client) -> Result<String> {
    let api = format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases?per_page=10");
    if let Ok(resp) = client.get(&api).send().await
        && resp.status().is_success()
        && let Ok(list) = resp.json::<Vec<serde_json::Value>>().await
        && let Some(tag) = best_tag(&list)
    {
        return Ok(tag);
    }
    // Fallback: the redirect trick (no rate limit, but time-ordered).
    let url = format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/latest");
    if let Ok(resp) = client.get(&url).send().await
        && resp.status().is_redirection()
        && let Some(loc) = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
        && let Some(tag) = tag_from_location(loc)
    {
        return Ok(tag);
    }
    bail!("[PF-UPD-NET] could not determine the latest release from GitHub");
}

/// The newest valid tag in a GitHub releases-list JSON: skip drafts and
/// prereleases, ignore unparseable tags, keep the semver maximum.
fn best_tag(list: &[serde_json::Value]) -> Option<String> {
    let mut best: Option<String> = None;
    for r in list {
        if r.get("draft")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        if r.get("prerelease")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(tag) = r.get("tag_name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let better = best.as_deref().map(|b| is_newer(tag, b)).unwrap_or(true);
        if better {
            best = Some(tag.to_string());
        }
    }
    best
}

/// Check for updates. With `force = false` a cached check younger than 24 h
/// is reused; otherwise the network is consulted and the cache refreshed.
pub async fn check(force: bool) -> Result<UpdateInfo> {
    let client = check_client()?;
    check_with(&client, force).await
}

async fn check_with(client: &reqwest::Client, force: bool) -> Result<UpdateInfo> {
    let mut state = load_state();
    let fresh = state
        .last_check
        .map(|t| now_secs().saturating_sub(t) < CHECK_TTL_SECS)
        .unwrap_or(false);
    if !force && fresh && state.latest_tag.is_some() {
        return Ok(info_from(&state));
    }
    let tag = fetch_latest_tag(client).await?;
    state.last_check = Some(now_secs());
    state.latest_tag = Some(tag);
    save_state(&state);
    Ok(info_from(&state))
}

fn info_from(state: &CheckState) -> UpdateInfo {
    let latest = state.latest_tag.clone();
    let up_to_date = latest
        .as_deref()
        .map(|l| !is_newer(l, CURRENT_VERSION))
        .unwrap_or(true);
    UpdateInfo {
        current: CURRENT_VERSION.to_string(),
        latest,
        up_to_date,
        checked_at: state.last_check,
    }
}

// ---------------------------------------------------------------------------
// user-facing flows
// ---------------------------------------------------------------------------

/// Passive startup notice: checks at most once per 24 h (cached), announces
/// each newer version at most once, and is completely silent on any failure.
/// Opt out with `"update_check": false` in settings.json.
pub async fn passive_notice() -> Option<String> {
    let settings = crate::settings::Settings::load();
    if settings.update_check == Some(false) {
        return None;
    }
    let client = check_client().ok()?;
    let info = check_with(&client, false).await.ok()?;
    let latest = info.latest?;
    if !is_newer(&latest, CURRENT_VERSION) {
        return None;
    }
    let mut state = load_state();
    if state.notified_tag.as_deref() == Some(latest.as_str()) {
        return None; // already announced this version
    }
    state.notified_tag = Some(latest.clone());
    save_state(&state);
    Some(format!(
        "update available: {latest} (you have v{CURRENT_VERSION}) — run `papyfetch --update`"
    ))
}

/// `--check-update` / `--update` entry point: pure maintenance, no crawl.
pub async fn cli_flow(do_update: bool) -> Result<()> {
    let client = check_client()?;
    let info = check_with(&client, true).await?;
    let latest = match info.latest {
        None => {
            println!(
                "papyfetch {CURRENT_VERSION} — no releases found on GitHub yet, nothing to check."
            );
            return Ok(());
        }
        Some(l) => l,
    };
    if !is_newer(&latest, CURRENT_VERSION) {
        println!("papyfetch {CURRENT_VERSION} is up to date (latest release: {latest}).");
        return Ok(());
    }
    if !do_update {
        println!(
            "Update available: {latest} (you have v{CURRENT_VERSION}). Run `papyfetch --update` to install."
        );
        return Ok(());
    }
    println!("Updating {CURRENT_VERSION} -> {latest} ...");
    let report = download_install(&latest).await?;
    println!(
        "Updated to {} — restart papyfetch to run the new version.",
        report.to
    );
    Ok(())
}

/// Server-side apply (GUI Update button): fresh check, then install if newer.
pub async fn apply() -> Result<ApplyReport> {
    let client = check_client()?;
    let info = check_with(&client, true).await?;
    let latest = info
        .latest
        .context("[PF-UPD-NET] no releases found on GitHub")?;
    if !is_newer(&latest, CURRENT_VERSION) {
        return Ok(ApplyReport {
            updated: false,
            from: CURRENT_VERSION.to_string(),
            to: latest,
        });
    }
    download_install(&latest).await
}

/// Download the platform asset for `tag`, verify its `.sha256` sidecar when
/// the release carries one (0.4.9+; older releases are trusted over HTTPS),
/// and swap it in over the running executable.
async fn download_install(tag: &str) -> Result<ApplyReport> {
    let version = tag.trim_start_matches(['v', 'V']);
    let asset =
        asset_name(version).context("[PF-UPD-NOASSET] no release asset for this platform")?;
    let base = format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/download/{tag}");

    let exe = std::env::current_exe()
        .context("[PF-UPD-REPLACE] could not resolve the running executable")?;
    let exe_dir = exe
        .parent()
        .context("[PF-UPD-REPLACE] the executable has no parent directory")?;
    // The new file must land in the exe's own directory: on Unix the swap is
    // an atomic rename, which cannot cross filesystems.
    let tmp = exe_dir.join(format!(".papyfetch-update-{}.tmp", std::process::id()));

    let dl = reqwest::Client::builder()
        .user_agent(format!("papyfetch/{CURRENT_VERSION}"))
        .timeout(Duration::from_secs(300))
        .build()
        .context("[PF-UPD-NET] http client")?;
    let bytes = dl
        .get(format!("{base}/{asset}"))
        .send()
        .await
        .context("[PF-UPD-NET] could not download the release asset")?
        .error_for_status()
        .context("[PF-UPD-NET] release asset download failed")?
        .bytes()
        .await
        .context("[PF-UPD-NET] could not read the release asset")?;

    // Verify against the sidecar when present; a missing one (pre-0.4.9
    // releases) or an unreadable sidecar is skipped with a note, never fatal.
    let mut verified = false;
    if let Ok(sum) = dl.get(format!("{base}/{asset}.sha256")).send().await
        && sum.status().is_success()
        && let Ok(text) = sum.text().await
    {
        let expected = text
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let actual = to_hex(&Sha256::digest(&bytes));
        if expected.is_empty() {
            bail!("[PF-UPD-CHECKSUM] sidecar carried no hash");
        }
        if expected != actual {
            bail!("[PF-UPD-CHECKSUM] sha256 mismatch (expected {expected}, got {actual})");
        }
        verified = true;
    }
    if !verified {
        eprintln!("note: no .sha256 sidecar for {asset} — skipping checksum verification");
    }

    std::fs::write(&tmp, &bytes)
        .context("[PF-UPD-REPLACE] could not write the update file")
        .with_context(|| format!("in {}", exe_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    self_replace::self_replace(&tmp).with_context(|| {
        format!(
            "[PF-UPD-REPLACE] could not replace {} — move the release binary over it manually",
            exe.display()
        )
    })?;
    let _ = std::fs::remove_file(&tmp);

    Ok(ApplyReport {
        updated: true,
        from: CURRENT_VERSION.to_string(),
        to: version.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.4.9"), Some((0, 4, 9)));
        assert_eq!(parse_version("v10.20.30"), Some((10, 20, 30)));
        assert_eq!(parse_version("v1.2"), None); // needs three parts
        assert_eq!(parse_version("v1.2.3.4"), None); // more than three
        assert_eq!(parse_version("abc"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn newer_detection() {
        assert!(is_newer("v0.4.9", "0.4.8"));
        assert!(is_newer("v0.5.0", "0.4.9"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(is_newer("v0.10.0", "0.9.0")); // numeric, not lexicographic
        assert!(!is_newer("v0.4.8", "0.4.9"));
        assert!(!is_newer("v0.4.9", "0.4.9"));
        assert!(!is_newer("junk", "0.4.9")); // unparseable never nags
        assert!(!is_newer("v0.4.9", "junk"));
    }

    #[test]
    fn tag_from_redirect_location() {
        assert_eq!(
            tag_from_location("https://github.com/zimorok/papyfetch/releases/tag/v0.4.9")
                .as_deref(),
            Some("v0.4.9")
        );
        assert_eq!(
            tag_from_location("https://github.com/zimorok/papyfetch/releases/tag/v1.0.0/")
                .as_deref(),
            Some("v1.0.0")
        );
        assert_eq!(tag_from_location("https://github.com/login"), None);
        assert_eq!(
            tag_from_location("https://github.com/zimorok/papyfetch/releases/tag/notaversion"),
            None
        );
    }

    #[test]
    fn asset_name_matches_ci_naming() {
        let name = asset_name("9.9.9").expect("host platform is shipped");
        if cfg!(windows) {
            assert_eq!(name, "papyfetch-9.9.9-windows-x86_64.exe");
        } else if cfg!(target_os = "macos") {
            assert_eq!(name, "papyfetch-9.9.9-macos-aarch64");
        } else {
            assert_eq!(name, "papyfetch-9.9.9-linux-x86_64");
        }
    }

    #[test]
    fn best_tag_prefers_highest_version_not_order() {
        // GitHub's own "latest release" is time-ordered; the updater must
        // take the semver maximum instead (v0.4.7 published after v0.4.8).
        let list: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
                {"tag_name":"v0.4.7","draft":false,"prerelease":false},
                {"tag_name":"v0.4.8","draft":false,"prerelease":false},
                {"tag_name":"v0.4.6","draft":false,"prerelease":false},
                {"tag_name":"v0.5.0","draft":true,"prerelease":false},
                {"tag_name":"v0.6.0","draft":false,"prerelease":true},
                {"tag_name":"garbage","draft":false,"prerelease":false}
            ]"#,
        )
        .unwrap();
        assert_eq!(best_tag(&list).as_deref(), Some("v0.4.8"));
        assert_eq!(best_tag(&[]), None);
    }

    #[test]
    fn sidecar_hash_is_first_token() {
        // `sha256sum` output format: "<hash>  <filename>\n".
        let text = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  papyfetch-0.4.9-linux-x86_64\n";
        let first = text.split_whitespace().next().unwrap_or("");
        assert_eq!(
            first,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn hex_encoding() {
        assert_eq!(to_hex(&[0x00, 0x0f, 0xff, 0xa5]), "000fffa5");
    }
}
