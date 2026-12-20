//! The novel library: a persistent record of every novel papyfetch has
//! downloaded, so `--update-novels` can tell which chapters are new.
//!
//! Every successful run upserts one record per novel (keyed by the canonical
//! source URL) into `library.json` in the platform config dir — beside
//! `settings.json`. An update run diffs the site's current chapter list
//! against the recorded chapter URLs: the difference is exactly what needs
//! downloading; everything else is served from the recorded cache.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::Chapter;

/// One downloaded novel, as remembered by the library.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NovelRecord {
    /// Canonical landing-page URL (the library key).
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: String,
    /// Absolute path of the EPUB the last run wrote.
    #[serde(default)]
    pub epub_path: String,
    /// The redb cache the last run used, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_path: Option<String>,
    /// URLs of the chapters the last run downloaded successfully, in reading
    /// order. Failed chapters are left out, so the next update retries them.
    #[serde(default)]
    pub chapter_urls: Vec<String>,
    /// Epoch seconds of the last successful run.
    #[serde(default)]
    pub updated_at: u64,
}

/// All known novels, in the order they were first seen.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Library {
    #[serde(default)]
    pub novels: Vec<NovelRecord>,
}

/// Normalize a URL for library lookups: trim whitespace and drop trailing
/// slashes, so `https://x.test/n` and `https://x.test/n/` are the same novel.
pub fn normalize(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// The chapters in `chapters` whose URL is not in `known` — the ones an
/// update run still has to fetch. Order follows the site's reading order.
pub fn new_chapters<'a>(chapters: &'a [Chapter], known: &[String]) -> Vec<&'a Chapter> {
    let seen: std::collections::HashSet<&str> = known.iter().map(String::as_str).collect();
    chapters
        .iter()
        .filter(|c| !seen.contains(c.url.as_str()))
        .collect()
}

impl Library {
    /// Absolute path of `library.json` (platform config dir, beside settings).
    pub fn path() -> PathBuf {
        crate::settings::Settings::path()
            .parent()
            .map(|p| p.join("library.json"))
            .unwrap_or_else(std::env::temp_dir)
    }

    /// Load the library; a missing or malformed file yields an empty one.
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Write the library back (pretty JSON, parent dir created).
    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}\n".to_string());
        std::fs::write(path, text)
    }

    /// Find a record by URL (normalized comparison).
    pub fn find(&self, url: &str) -> Option<&NovelRecord> {
        let key = normalize(url);
        self.novels.iter().find(|n| normalize(&n.url) == key)
    }

    /// Insert or replace the record for this novel (matched by normalized URL).
    pub fn upsert(&mut self, rec: NovelRecord) {
        let key = normalize(&rec.url);
        match self.novels.iter_mut().find(|n| normalize(&n.url) == key) {
            Some(slot) => *slot = rec,
            None => self.novels.push(rec),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(url: &str) -> Chapter {
        Chapter {
            title: format!("t {url}"),
            url: url.to_string(),
            number: None,
            volume: None,
        }
    }

    fn rec(url: &str, title: &str) -> NovelRecord {
        NovelRecord {
            url: url.to_string(),
            title: title.to_string(),
            author: String::new(),
            epub_path: String::new(),
            cache_path: None,
            chapter_urls: Vec::new(),
            updated_at: 1,
        }
    }

    #[test]
    fn normalize_ignores_trailing_slash_and_space() {
        assert_eq!(normalize(" https://x.test/n/ "), "https://x.test/n");
        assert_eq!(
            normalize("https://x.test/n"),
            normalize("https://x.test/n/")
        );
    }

    #[test]
    fn upsert_replaces_by_normalized_url() {
        let mut lib = Library::default();
        lib.upsert(rec("https://x.test/n", "old"));
        lib.upsert(rec("https://x.test/n/", "new"));
        assert_eq!(lib.novels.len(), 1);
        assert_eq!(lib.find("https://x.test/n").unwrap().title, "new");
        assert_eq!(lib.find("https://x.test/n/").unwrap().title, "new");
        assert!(lib.find("https://x.test/other").is_none());
    }

    #[test]
    fn json_roundtrip() {
        let mut r = rec("https://x.test/n", "T");
        r.chapter_urls = vec!["https://x.test/n/1".into(), "https://x.test/n/2".into()];
        r.cache_path = Some("C:/cache/cache.redb".into());
        r.updated_at = 1234567890;
        let mut lib = Library::default();
        lib.upsert(r);
        let text = serde_json::to_string_pretty(&lib).unwrap();
        let back: Library = serde_json::from_str(&text).unwrap();
        assert_eq!(back.novels.len(), 1);
        let n = &back.novels[0];
        assert_eq!(n.title, "T");
        assert_eq!(n.chapter_urls.len(), 2);
        assert_eq!(n.cache_path.as_deref(), Some("C:/cache/cache.redb"));
        assert_eq!(n.updated_at, 1234567890);
    }

    #[test]
    fn missing_fields_deserialize_to_defaults() {
        // A hand-edited or older library.json without the optional fields.
        let lib: Library =
            serde_json::from_str(r#"{"novels":[{"url":"https://x.test/n","title":"T"}]}"#).unwrap();
        assert_eq!(lib.novels.len(), 1);
        assert!(lib.novels[0].chapter_urls.is_empty());
        assert_eq!(lib.novels[0].updated_at, 0);
        assert!(lib.novels[0].cache_path.is_none());
    }

    #[test]
    fn new_chapters_is_the_diff() {
        let known = vec!["a".to_string(), "b".to_string()];
        let list = vec![ch("a"), ch("b"), ch("c"), ch("d")];
        let new = new_chapters(&list, &known);
        let urls: Vec<&str> = new.iter().map(|c| c.url.as_str()).collect();
        assert_eq!(urls, vec!["c", "d"]);
        // Nothing known: everything is new.
        assert_eq!(new_chapters(&list, &[]).len(), 4);
        // Everything known: nothing is new.
        let all: Vec<String> = list.iter().map(|c| c.url.clone()).collect();
        assert!(new_chapters(&list, &all).is_empty());
    }
}
