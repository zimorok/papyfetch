//! Per-run spill store for cleaned chapter bodies.
//!
//! Chapters are downloaded concurrently but the EPUB needs them in reading
//! order. Holding every body in RAM at once is the dominant memory cost for
//! long novels (a 1500-chapter book is tens of MB). Instead each finished
//! chapter is appended to one temp file as it completes and the in-RAM copy
//! is freed immediately; assembly reads them back one at a time, in order,
//! by seeking to the recorded offset. The file is removed when the spool is
//! dropped, so a normal run leaves nothing behind.
//!
//! One append-only file rather than one file per chapter: on NTFS every
//! file creation and deletion pays directory + MFT metadata costs that
//! dominated a 1,500-chapter run — a microbenchmark measured the per-file
//! pattern at 1.09 s of kernel time versus 0.03 s for a single file.
//!
//! Chapters finish out of order, so writes take a lock, append, and record
//! each body's (offset, length) against its reading-order index. Reads go
//! through the same mutex; in practice assembly runs after every download
//! task has joined, so there is never contention.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context, Result};

struct Inner {
    file: File,
    /// Per reading-order index: `(offset, byte length)` within `file`.
    offsets: Vec<Option<(u64, u64)>>,
}

pub struct Spool {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl Spool {
    /// Create a unique temp file for this run's chapter bodies.
    pub fn create() -> Result<Spool> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "papyfetch-spool-{}-{nanos}.bin",
            std::process::id()
        ));
        // Read+write access: assembly reads chapters back through this same
        // handle. `File::create` alone would be write-only (Access denied on
        // read back on Windows).
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(true)
            .create(true)
            .open(&path)
            .with_context(|| format!("create spool file {}", path.display()))?;
        Ok(Spool {
            path,
            inner: Mutex::new(Inner {
                file,
                offsets: Vec::new(),
            }),
        })
    }

    /// Append a chapter body, keyed by its reading-order index.
    pub fn write(&self, i: usize, html: &str) -> Result<()> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let off = inner
            .file
            .stream_position()
            .context("spool stream position")?;
        inner
            .file
            .write_all(html.as_bytes())
            .with_context(|| format!("spool chapter {}", i + 1))?;
        while inner.offsets.len() <= i {
            inner.offsets.push(None);
        }
        inner.offsets[i] = Some((off, html.len() as u64));
        Ok(())
    }

    /// Read a chapter body back. `Ok(None)` when the index was never written
    /// (a failed or skipped chapter).
    pub fn read(&self, i: usize) -> Result<Option<String>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some((off, len)) = inner.offsets.get(i).copied().flatten() else {
            return Ok(None);
        };
        inner
            .file
            .seek(SeekFrom::Start(off))
            .context("spool seek")?;
        let mut buf = vec![0u8; len as usize];
        inner
            .file
            .read_exact(&mut buf)
            .with_context(|| format!("read spool chapter {}", i + 1))?;
        Ok(Some(
            String::from_utf8(buf).context("spool chapter is not valid UTF-8")?,
        ))
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_roundtrip_and_cleanup() {
        let spool = Spool::create().unwrap();
        let path = spool.path.clone();
        assert!(path.exists());
        // Absent index reads as None.
        assert_eq!(spool.read(3).unwrap(), None);
        // Written indices read back exactly; out-of-order writes are fine.
        spool.write(1, "<p>one</p>").unwrap();
        spool.write(0, "<p>zero</p>").unwrap();
        assert_eq!(spool.read(1).unwrap().as_deref(), Some("<p>one</p>"));
        assert_eq!(spool.read(0).unwrap().as_deref(), Some("<p>zero</p>"));
        assert_eq!(spool.read(2).unwrap(), None);
        // A later write to another index keeps every range intact.
        spool.write(0, "<p>ZERO</p>").unwrap();
        assert_eq!(spool.read(1).unwrap().as_deref(), Some("<p>one</p>"));
        assert_eq!(spool.read(0).unwrap().as_deref(), Some("<p>ZERO</p>"));
        // Dropping the spool removes the file.
        drop(spool);
        assert!(!path.exists());
    }
}
