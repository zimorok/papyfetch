//! Core data types. Deliberately small — one struct per concept, no builder
//! gymnastics, no trait objects.

use serde::{Deserialize, Serialize};

/// Metadata scraped from a novel's landing page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NovelInfo {
    pub title: String,
    pub author: String,
    pub synopsis: String,
    pub cover_url: Option<String>,
    pub language: Option<String>,
    /// The URL the reader was given (kept for the EPUB source note).
    pub source_url: String,
}

/// One chapter reference, in reading order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    pub url: String,
    /// Best-effort chapter number parsed from the title/URL, for ordering.
    pub number: Option<f64>,
    /// Volume/group label, if the site exposes one.
    pub volume: Option<String>,
}

/// A downloaded + cleaned chapter body (XHTML `<p>…</p>` fragments).
#[derive(Debug, Clone)]
pub struct ChapterBody {
    pub html: String,
}

/// Everything needed to assemble the EPUB.
#[derive(Debug, Clone)]
pub struct Book {
    pub info: NovelInfo,
    pub cover: Option<(Vec<u8>, String)>, // (bytes, mime)
    pub chapters: Vec<Chapter>,
    pub bodies: Vec<Option<ChapterBody>>,
}

impl Book {
    pub fn completed_count(&self) -> usize {
        self.bodies.iter().filter(|b| b.is_some()).count()
    }
}
