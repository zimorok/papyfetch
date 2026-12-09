//! Embedded redb cache for cleaned chapters (papyfetch >= 0.2).
//!
//! Replaces the old per-chapter hash-named file cache with a single ACID
//! database file. Two properties the file cache lacked:
//!
//! - Atomic writes: a chapter entry is never observed half-written.
//! - Cross-process single flight: a per-URL claim makes only one of N
//!   concurrent papyfetch processes fetch the same chapter; the others wait
//!   for the stored result instead of duplicating the request.
//!
//! A `--cache <dir>` pointing at an existing directory is treated as a
//! legacy (<= 0.1) cache directory: the database lives at `<dir>/cache.redb`
//! and `import_legacy` migrates hash-named files for known chapters.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

use crate::model::Chapter;

/// url -> cleaned chapter HTML
const CHAPTERS: TableDefinition<&str, &str> = TableDefinition::new("chapters");
/// url -> epoch millis marking which process is fetching it
const CLAIMS: TableDefinition<&str, u64> = TableDefinition::new("claims");

/// A claim older than this is considered abandoned (owner died or stalled).
const CLAIM_TTL: Duration = Duration::from_secs(120);

pub struct Cache {
    db: Database,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Cache {
    /// Open (creating) the database at `path`, creating parent dirs.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create cache parent {}", parent.display()))?;
        }
        let db =
            Database::create(path).with_context(|| format!("open cache {}", path.display()))?;
        // Create both tables up front so reads against a fresh database see
        // empty tables instead of "Table does not exist" errors.
        {
            let txn = db.begin_write()?;
            {
                let _ = txn.open_table(CHAPTERS)?;
                let _ = txn.open_table(CLAIMS)?;
            }
            txn.commit()?;
        }
        Ok(Self { db })
    }

    /// Stored chapter HTML for `url`, if cached.
    pub fn get(&self, url: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(CHAPTERS)?;
        Ok(table.get(url)?.map(|g| g.value().to_string()))
    }

    /// Try to become the sole fetcher of `url`.
    ///
    /// Returns `true` when acquired (fresh claim or a stale one was stolen),
    /// `false` when another process holds a claim younger than the TTL.
    pub fn claim(&self, url: &str) -> Result<bool> {
        let now = now_ms();
        let txn = self.db.begin_write()?;
        let acquired = {
            let mut table = txn.open_table(CLAIMS)?;
            match table.insert(url, now)? {
                // An existing fresh claim belongs to someone else; a stale
                // one (owner crashed) is ours to steal — the insert already
                // replaced it.
                Some(prev) => now.saturating_sub(prev.value()) >= CLAIM_TTL.as_millis() as u64,
                None => true,
            }
        };
        if acquired {
            txn.commit()?;
        } else {
            txn.abort()?;
        }
        Ok(acquired)
    }

    /// Drop the claim for `url` (result stored, or fetch failed).
    pub fn release(&self, url: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(CLAIMS)?;
            table.remove(url)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Store a chapter and drop its claim in a single write transaction: one
    /// fsync instead of two, and the store + release are atomic (a crash
    /// between them can no longer leave a held claim with a stored result).
    pub fn store_and_release(&self, url: &str, html: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(CHAPTERS)?;
            table.insert(url, html)?;
            let mut claims = txn.open_table(CLAIMS)?;
            let _ = claims.remove(url)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Write a claim with an explicit timestamp (test seam).
    #[cfg(test)]
    fn set_claim_at(&self, url: &str, when_ms: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(CLAIMS)?;
            table.insert(url, when_ms)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Number of stored chapters.
    pub fn len(&self) -> Result<u64> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(CHAPTERS)?;
        Ok(table.len()?)
    }

    /// Migrate a legacy file-cache directory into this database. Only URLs
    /// from `chapters` are considered (legacy filenames are one-way hashes).
    /// Returns how many entries were imported.
    pub fn import_legacy(&self, chapters: &[Chapter], legacy_dir: &Path) -> Result<usize> {
        let mut imported = 0usize;
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(CHAPTERS)?;
            for ch in chapters {
                if table.get(ch.url.as_str())?.is_some() {
                    continue;
                }
                let path = legacy_path(legacy_dir, &ch.url);
                if let Ok(html) = std::fs::read_to_string(&path)
                    && !html.trim().is_empty()
                {
                    table.insert(ch.url.as_str(), html.as_str())?;
                    imported += 1;
                }
            }
        }
        txn.commit()?;
        Ok(imported)
    }
}

/// Legacy (<= 0.1) cache file name: zero-padded SipHash of the URL.
fn legacy_path(dir: &Path, url: &str) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    dir.join(format!("{:016x}.html", h.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TmpCache {
        cache: Option<Cache>,
        path: PathBuf,
    }

    impl TmpCache {
        fn c(&self) -> &Cache {
            self.cache.as_ref().expect("cache still open")
        }
    }

    fn tmp_cache() -> TmpCache {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "papyfetch-cache-test-{}-{n}.redb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        TmpCache {
            cache: Some(Cache::open(&path).expect("open temp cache")),
            path,
        }
    }

    impl Drop for TmpCache {
        fn drop(&mut self) {
            // Close the database first so Windows releases the file lock.
            self.cache = None;
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[test]
    fn store_get_roundtrip_and_len() {
        let tc = tmp_cache();
        let cache = tc.c();
        assert_eq!(cache.len().unwrap(), 0);
        cache
            .store_and_release("https://x.test/n/chapter-1", "<p>hello</p>")
            .unwrap();
        cache
            .store_and_release("https://x.test/n/chapter-2", "<p>second</p>")
            .unwrap();
        assert_eq!(cache.len().unwrap(), 2);
        assert_eq!(
            cache.get("https://x.test/n/chapter-1").unwrap().as_deref(),
            Some("<p>hello</p>")
        );
        assert_eq!(cache.get("https://x.test/missing").unwrap(), None);
        // Overwrite is atomic and visible.
        cache
            .store_and_release("https://x.test/n/chapter-1", "<p>updated</p>")
            .unwrap();
        assert_eq!(
            cache.get("https://x.test/n/chapter-1").unwrap().as_deref(),
            Some("<p>updated</p>")
        );
        // store_and_release also drops the claim, so it is re-acquirable.
        assert!(cache.claim("https://x.test/n/chapter-1").unwrap());
    }

    #[test]
    fn claim_is_single_flight_until_release() {
        let tc = tmp_cache();
        let cache = tc.c();
        let url = "https://x.test/n/chapter-9";
        assert!(cache.claim(url).unwrap(), "first claim must be acquired");
        assert!(!cache.claim(url).unwrap(), "fresh claim must be held");
        assert!(!cache.claim(url).unwrap(), "still held on retry");
        cache.release(url).unwrap();
        assert!(cache.claim(url).unwrap(), "claimable after release");
    }

    #[test]
    fn stale_claim_is_stolen() {
        let tc = tmp_cache();
        let cache = tc.c();
        let url = "https://x.test/n/chapter-10";
        // Simulate a dead owner: a claim older than the TTL.
        let stale = now_ms().saturating_sub(CLAIM_TTL.as_millis() as u64 + 5_000);
        cache.set_claim_at(url, stale).unwrap();
        assert!(cache.claim(url).unwrap(), "stale claim must be stealable");
        assert!(!cache.claim(url).unwrap(), "stolen claim is now fresh");
    }

    #[test]
    fn legacy_file_cache_is_imported() {
        let tc = tmp_cache();
        let cache = tc.c();
        let dir = std::env::temp_dir().join(format!("papyfetch-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let chapters: Vec<Chapter> = ["https://x.test/a", "https://x.test/b", "https://x.test/c"]
            .iter()
            .enumerate()
            .map(|(i, u)| Chapter {
                title: format!("Chapter {}", i + 1),
                url: u.to_string(),
                number: Some(i as f64 + 1.0),
                volume: None,
            })
            .collect();
        // Legacy layout: two of the three URLs have hash-named files; the
        // third is absent (never fetched), and one file is empty (garbage).
        std::fs::write(legacy_path(&dir, "https://x.test/a"), "<p>alpha</p>").unwrap();
        std::fs::write(legacy_path(&dir, "https://x.test/b"), "   ").unwrap();
        let imported = cache.import_legacy(&chapters, &dir).unwrap();
        assert_eq!(imported, 1, "only the non-empty matching file imports");
        assert_eq!(
            cache.get("https://x.test/a").unwrap().as_deref(),
            Some("<p>alpha</p>")
        );
        assert_eq!(cache.get("https://x.test/b").unwrap(), None);
        assert_eq!(cache.get("https://x.test/c").unwrap(), None);
        // Re-import is idempotent.
        assert_eq!(cache.import_legacy(&chapters, &dir).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
