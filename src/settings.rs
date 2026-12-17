//! Persistent user settings stored in `settings.json`.
//!
//! The file lives in the platform config dir — the same `papyfetch` folder that
//! holds `cache.redb` and the run logs — so settings survive across runs and
//! are shared by the CLI and the GUI. Every field is optional: an absent value
//! means "use the built-in default". The GUI reads and writes this file through
//! `/api/settings`; the CLI merges these values *under* the command-line flags
//! and writes the effective values back after each run, so whatever the user
//! provided persists to the next run.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// User-configurable settings persisted in `settings.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Flaresolverr-compatible Cloudflare solver API endpoint, e.g.
    /// `http://192.168.1.104:8191/v1`. `None` disables the solver, in which
    /// case a Cloudflare challenge aborts the run instead of being solved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solver_host: Option<String>,

    /// User-Agent override for all site fetches. `None` uses the built-in default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,

    /// Default download folder for the EPUB (created if missing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_folder: Option<String>,

    /// Default requests per second per origin (0 = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<f64>,

    /// Default parallel chapter downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,

    /// Default forced charset (e.g. `gbk`); `None` auto-detects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,

    /// Passive update checks at startup (default `true`). `Some(false)` opts
    /// out of the once-per-day GitHub release check and its one-line notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_check: Option<bool>,
}

impl Settings {
    /// Absolute path of `settings.json` (platform config dir).
    pub fn path() -> PathBuf {
        default_settings_path()
    }

    /// Load settings; missing or malformed file yields the defaults.
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Write settings to `settings.json` (pretty JSON, parent dir created).
    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}\n".to_string());
        std::fs::write(path, text)
    }
}

/// Normalize a user-supplied solver host into a full Flaresolverr API URL:
/// prepends `http://` when the scheme is missing and appends `/v1` when no
/// path is present. Empty/whitespace input yields `None`.
pub fn normalize_solver_host(host: Option<&str>) -> Option<String> {
    let h = host?.trim();
    if h.is_empty() {
        return None;
    }
    let with_scheme = if h.starts_with("http://") || h.starts_with("https://") {
        h.to_string()
    } else {
        format!("http://{h}")
    };
    let trimmed = with_scheme.trim_end_matches('/');
    // No path segment after the authority => bare host[:port]; the Flaresolverr
    // endpoint lives at /v1.
    let authority = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    if authority.contains('/') {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed}/v1"))
    }
}

/// Platform config dir for `settings.json` (no `dirs` crate), mirroring
/// `default_cache_path()`: `%LOCALAPPDATA%\papyfetch` on Windows,
/// `~/Library/Application Support/papyfetch` on macOS,
/// `$XDG_DATA_HOME/papyfetch` (or `~/.local/share/papyfetch`) elsewhere.
pub fn default_settings_path() -> PathBuf {
    let candidate: Option<PathBuf> = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(|d| Path::new(&d).join("papyfetch").join("settings.json"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| {
            Path::new(&h)
                .join("Library")
                .join("Application Support")
                .join("papyfetch")
                .join("settings.json")
        })
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(|d| Path::new(&d).join("papyfetch").join("settings.json"))
            .or_else(|| {
                std::env::var_os("HOME").map(|h| {
                    Path::new(&h)
                        .join(".local")
                        .join("share")
                        .join("papyfetch")
                        .join("settings.json")
                })
            })
    };
    candidate.unwrap_or_else(|| std::env::temp_dir().join("papyfetch-settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_host_gets_scheme_and_v1() {
        assert_eq!(
            normalize_solver_host(Some("192.168.1.104:8191")).as_deref(),
            Some("http://192.168.1.104:8191/v1")
        );
        assert_eq!(
            normalize_solver_host(Some("http://localhost:8191")).as_deref(),
            Some("http://localhost:8191/v1")
        );
    }

    #[test]
    fn explicit_path_is_preserved() {
        assert_eq!(
            normalize_solver_host(Some("http://host:8191/v1")).as_deref(),
            Some("http://host:8191/v1")
        );
        assert_eq!(
            normalize_solver_host(Some("https://host/api/cf")).as_deref(),
            Some("https://host/api/cf")
        );
    }

    #[test]
    fn empty_and_missing_are_none() {
        assert_eq!(normalize_solver_host(None), None);
        assert_eq!(normalize_solver_host(Some("   ")), None);
    }

    #[test]
    fn roundtrips_through_json() {
        let s = Settings {
            solver_host: Some("http://h:8191/v1".into()),
            user_agent: Some("test-ua".into()),
            download_folder: None,
            rate: Some(3.5),
            concurrency: Some(8),
            encoding: None,
            update_check: None,
        };
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(s, back);
        // Unset fields are omitted, not serialized as null.
        assert!(!text.contains("download_folder"));
        assert!(!text.contains("encoding"));
    }
}
