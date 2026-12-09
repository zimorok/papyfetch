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

/// Everything needed to assemble the EPUB. Chapter bodies are deliberately
/// not held here: they spill to a [`crate::spool::Spool`] as each download
/// completes, so a long novel never keeps thousands of bodies in RAM at once.
#[derive(Debug, Clone)]
pub struct Book {
    pub info: NovelInfo,
    pub cover: Option<(Vec<u8>, String)>, // (bytes, mime)
    pub chapters: Vec<Chapter>,
}
