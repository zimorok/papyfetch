//! Site-family presets + metadata extraction.
//!
//! The old port shipped 446 per-site crawlers. This crate keeps only the
//! selector presets of the known site *families* (harvested from the port's
//! `crawler-rs/src/families.rs`; freewebnovel's body selector is refined to
//! `#article` from live evidence — `.m-read` wraps the reader toolbar too)
//! as inert data. Everything else falls through generic cascades.
//!
//! Metadata priority: JSON-LD -> family selector -> OpenGraph -> generic.

use scraper::{Html, Selector};
use serde_json::Value;
use url::Url;

use crate::model::NovelInfo;

/// One site family: signature selectors for detection + the selector set.
pub struct Family {
    pub name: &'static str,
    /// Any single match identifies the family on a page.
    pub signature: &'static [&'static str],
    pub title: Option<&'static str>,
    pub author: Option<&'static str>,
    pub cover: Option<&'static str>,
    pub synopsis: Option<&'static str>,
    pub chapter_list: Option<&'static str>,
    pub body: Option<&'static str>,
}

pub const FAMILIES: &[Family] = &[
    Family {
        name: "freewebnovel",
        signature: &["#idData", ".m-desc h1.tit"],
        title: Some(".m-desc h1.tit"),
        author: Some(".m-imgtxt a[href*='/authors/'], .m-info a[href*='/author/']"),
        cover: Some(".m-imgtxt img"),
        synopsis: None,
        chapter_list: Some("#idData li > a"),
        body: Some("#article"),
    },
    Family {
        name: "madara",
        signature: &[".wp-manga-chapter", ".summary_image"],
        title: Some(".post-title h1"),
        author: Some(".author-content a[href*=\"manga-author\"]"),
        cover: Some(".summary_image a img"),
        synopsis: Some(".description-summary a"),
        chapter_list: Some("ul.main .wp-manga-chapter a"),
        body: Some("div.reading-content"),
    },
    Family {
        name: "wordpress-dashbox",
        signature: &[".c-tabs-item__content"],
        title: Some(".post-title h1"),
        author: Some(".author-content a[href*=\"manga-author\"]"),
        cover: Some(".summary_image a img"),
        synopsis: Some(".description-summary"),
        chapter_list: Some("li.wp-manga-chapter a"),
        body: Some("div.reading-content"),
    },
    Family {
        name: "novelfull",
        signature: &[".list-chapter", "#list-page"],
        title: Some("h3.title"),
        author: Some(".info a[href*='/a/'], .info a[href*='/au/'], .info a[href*='author']"),
        cover: Some(".book img"),
        synopsis: Some(".desc-text"),
        chapter_list: Some("ul.list-chapter > li > a[href], select > option[value]"),
        body: Some("#chr-content, #chapter-content"),
    },
    Family {
        name: "novelmtl",
        signature: &["ul.chapter-list", ".novel-info"],
        title: Some(".novel-info .novel-title"),
        author: Some(".novel-info .author span[itemprop=\"author\"]"),
        cover: Some("#novel figure.cover img, figure.cover img"),
        synopsis: Some(".summary .content"),
        chapter_list: Some("ul.chapter-list li a"),
        body: Some(".chapter-content"),
    },
    Family {
        name: "novelpub",
        signature: &["article#novel"],
        title: Some("article#novel .novel-title, .novel-title"),
        author: Some("article#novel span[itemprop='author'], span[itemprop='author']"),
        cover: Some("article#novel figure.cover > img, figure.cover > img"),
        synopsis: Some("article#novel .summary .content, .summary .content"),
        chapter_list: Some("ul.chapter-list li a"),
        body: Some(".chapter-content"),
    },
    Family {
        name: "mangastream",
        signature: &[".eplister", ".thumbook"],
        title: Some("h1.entry-title"),
        author: Some(".spe a[href*='/writer/']"),
        cover: Some(".thumbook img"),
        synopsis: Some(".entry-content"),
        chapter_list: Some(".eplister li > a"),
        body: Some("#readernovel, #readerarea"),
    },
    Family {
        // Detected by host, not selectors: the whole site is one template.
        name: "blogger",
        signature: &[],
        title: None,
        author: None,
        cover: None,
        synopsis: None,
        chapter_list: None,
        body: Some(".post-body"),
    },
];

/// Detect the site family: host check for blogger, then any signature match.
pub fn detect_family(html: &Html, base: &Url) -> Option<&'static Family> {
    if base.host_str().is_some_and(|h| h.ends_with("blogspot.com")) {
        return FAMILIES.iter().find(|f| f.name == "blogger");
    }
    FAMILIES.iter().find(|f| {
        f.signature.iter().any(|sig| {
            Selector::parse(sig)
                .map(|sel| html.select(&sel).next().is_some())
                .unwrap_or(false)
        })
    })
}

/// Extract title/author/synopsis/cover/language, first non-empty wins per
/// field across the priority cascade.
pub fn extract_metadata(html: &Html, base: &Url, family: Option<&Family>) -> NovelInfo {
    let title = jsonld_text(html, "name")
        .or_else(|| {
            family
                .and_then(|f| f.title)
                .and_then(|s| first_text(html, s))
        })
        .or_else(|| first_text(html, r#"meta[property="og:title"]"#))
        .or_else(|| first_text(html, r#"meta[property="og:novel:novel_name"]"#))
        .or_else(|| first_text(html, r#"meta[name="title"]"#))
        .or_else(|| first_text(html, "h1"))
        .or_else(|| first_text(html, "title"))
        .map(|t| clean_title(&t, base))
        .filter(|t| t.chars().count() >= 2)
        .unwrap_or_else(|| base.host_str().unwrap_or("Unknown").to_string());

    let author = jsonld_text(html, "author")
        .or_else(|| first_text(html, r#"meta[property="og:novel:author"]"#))
        .or_else(|| {
            family
                .and_then(|f| f.author)
                .and_then(|s| first_text(html, s))
        })
        .or_else(|| first_text(html, r#"meta[name="author"]"#))
        .or_else(|| first_text(html, "[itemprop=author]"))
        .unwrap_or_default();

    let cover = jsonld_url(html, "image")
        .or_else(|| {
            family
                .and_then(|f| f.cover)
                .and_then(|s| first_img_src(html, s))
        })
        .or_else(|| first_text(html, r#"meta[property="og:image"]"#))
        .or_else(|| first_text(html, r#"meta[name="image"]"#))
        .and_then(|u| resolve_url(base, &u));

    let synopsis = jsonld_text(html, "description")
        .or_else(|| {
            family
                .and_then(|f| f.synopsis)
                .and_then(|s| first_text(html, s))
        })
        .or_else(|| first_text(html, r#"meta[property="og:description"]"#))
        .or_else(|| first_text(html, r#"meta[name="description"]"#))
        .map(|s| strip_synopsis_prefix(&s))
        .unwrap_or_default();

    let language = Selector::parse("html[lang]")
        .ok()
        .and_then(|sel| html.select(&sel).next())
        .and_then(|el| el.attr("lang"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    NovelInfo {
        title,
        author,
        synopsis,
        cover_url: cover,
        language,
        source_url: String::new(),
    }
}

/// Resolve an href against the page URL. Returns `None` for empty /
/// javascript: / # / mailto: links. Handles protocol-relative and relative
/// URLs via [`Url::join`].
pub fn resolve_url(base: &Url, href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty()
        || href.starts_with('#')
        || href.starts_with("javascript:")
        || href.starts_with("mailto:")
    {
        return None;
    }
    Some(
        base.join(href)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| href.to_string()),
    )
}

/// Collapse whitespace runs to single spaces and trim.
pub fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------- helpers

fn first_text(html: &Html, sel: &str) -> Option<String> {
    let selector = Selector::parse(sel).ok()?;
    for el in html.select(&selector) {
        let t: String = match el.value().name() {
            "meta" => el.value().attr("content").unwrap_or("").to_string(),
            "link" => el.value().attr("href").unwrap_or("").to_string(),
            _ => el.text().collect(),
        };
        let t = normalize_ws(&t);
        if t.chars().count() >= 2 {
            return Some(t);
        }
    }
    None
}

fn first_img_src(html: &Html, sel: &str) -> Option<String> {
    let selector = Selector::parse(sel).ok()?;
    for el in html.select(&selector) {
        for attr in ["data-src", "data-lazy-src", "src"] {
            if let Some(v) = el.value().attr(attr) {
                let v = v.trim();
                if !v.is_empty() && !v.starts_with("data:") {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Strip a site-name suffix ("Title - FreeWebNovel") when the suffix
/// resembles the host's domain label.
fn clean_title(raw: &str, base: &Url) -> String {
    let t = normalize_ws(raw);
    let Some(host) = base.host_str() else {
        return t;
    };
    let label = host
        .trim_start_matches("www.")
        .split('.')
        .next()
        .unwrap_or(host);
    let alnum = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };
    let label_norm = alnum(label);
    for sep in [" - ", " | ", " – ", " — "] {
        if let Some(idx) = t.rfind(sep) {
            let suffix_norm = alnum(&t[idx + sep.len()..]);
            if !suffix_norm.is_empty()
                && suffix_norm.chars().count() <= 40
                && (suffix_norm.contains(&label_norm) || label_norm.contains(&suffix_norm))
            {
                let head = t[..idx].trim().to_string();
                if head.chars().count() >= 2 {
                    return head;
                }
            }
        }
    }
    t
}

/// "Read <title> by <author> online for free. <real synopsis>" -> the tail.
fn strip_synopsis_prefix(s: &str) -> String {
    const PREFIX: &str = " online for free.";
    if let Some(idx) = s.find(PREFIX) {
        let rest = s[idx + PREFIX.len()..].trim_start();
        if rest.chars().count() > 40 {
            return rest.to_string();
        }
    }
    s.to_string()
}

// ---------------------------------------------------------------- JSON-LD

const BOOK_TYPES: &[&str] = &[
    "book",
    "novel",
    "product",
    "article",
    "creativework",
    "series",
    "chapter",
    "bookseries",
];

fn jsonld_scripts(html: &Html) -> Vec<Value> {
    let Some(sel) = Selector::parse(r#"script[type="application/ld+json"]"#).ok() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for el in html.select(&sel) {
        let text: String = el.text().collect();
        if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
            out.push(v);
        }
    }
    out
}

fn jsonld_text(html: &Html, key: &str) -> Option<String> {
    jsonld_lookup(html, key, false)
}

fn jsonld_url(html: &Html, key: &str) -> Option<String> {
    jsonld_lookup(html, key, true)
}

/// Look `key*** up in every ld+json block. Prefers book-ish typed objects
/// (a `WebSite` block also carries a `name`); falls back to any object.
/// `first_only` returns the first array element instead of joining (for
/// image URLs, which are often arrays).
fn jsonld_lookup(html: &Html, key: &str, first_only: bool) -> Option<String> {
    let mut fallback: Option<String> = None;
    for value in jsonld_scripts(html) {
        if let Some(s) = find_in(&value, key, first_only, true) {
            return Some(s);
        }
        if let Some(s) = find_in(&value, key, first_only, false) {
            fallback.get_or_insert(s);
        }
    }
    fallback
}

fn find_in(v: &Value, key: &str, first_only: bool, typed_only: bool) -> Option<String> {
    match v {
        Value::Object(map) => {
            if (!typed_only || is_book_type(map))
                && let Some(hit) = map.get(key).and_then(|x| value_str(x, first_only))
            {
                let hit = normalize_ws(&hit);
                if !hit.is_empty() {
                    return Some(hit);
                }
            }
            for child in map.values() {
                if let Some(s) = find_in(child, key, first_only, typed_only) {
                    return Some(s);
                }
            }
            None
        }
        Value::Array(arr) => arr
            .iter()
            .find_map(|item| find_in(item, key, first_only, typed_only)),
        _ => None,
    }
}

fn is_book_type(map: &serde_json::Map<String, Value>) -> bool {
    let ty: Vec<String> = match map.get("@type") {
        Some(Value::String(s)) => vec![s.to_lowercase()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .map(|s| s.to_lowercase())
            .collect(),
        _ => return false,
    };
    ty.iter().any(|t| BOOK_TYPES.contains(&t.as_str()))
}

/// JSON value -> string. Objects yield their `name`/`url`; arrays join with
/// ", " (or yield the first element when `first_only`).
fn value_str(v: &Value, first_only: bool) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Object(m) => m
            .get("name")
            .and_then(|x| value_str(x, first_only))
            .or_else(|| m.get("url").and_then(|x| value_str(x, first_only))),
        Value::Array(a) => {
            if first_only {
                a.iter().find_map(|x| value_str(x, true))
            } else {
                let parts: Vec<String> = a.iter().filter_map(|x| value_str(x, false)).collect();
                if parts.is_empty() {
                    None
                } else {
                    Some(parts.join(", "))
                }
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_title_strips_site_suffix() {
        let base = Url::parse("https://freewebnovel.com/novel/x").unwrap();
        assert_eq!(
            clean_title("Some Novel - Free Web Novel", &base),
            "Some Novel"
        );
        // A suffix that is not the site name is kept.
        assert_eq!(
            clean_title("Some Novel - A Great Story", &base),
            "Some Novel - A Great Story"
        );
    }

    #[test]
    fn resolve_url_handles_protocol_relative_and_junk() {
        let base = Url::parse("https://example.com/novel/x/chapter-1").unwrap();
        assert_eq!(
            resolve_url(&base, "//cdn.example.com/a.jpg").as_deref(),
            Some("https://cdn.example.com/a.jpg")
        );
        assert_eq!(
            resolve_url(&base, "/novel/x/chapter-2").as_deref(),
            Some("https://example.com/novel/x/chapter-2")
        );
        assert_eq!(resolve_url(&base, "javascript:;"), None);
        assert_eq!(resolve_url(&base, "#"), None);
        assert_eq!(resolve_url(&base, "  "), None);
    }

    #[test]
    fn jsonld_extracts_book_fields() {
        let html = Html::parse_document(
            r#"<html><head><script type="application/ld+json">
               {"@context":"https://schema.org","@type":"Book","name":"T","author":[{"@type":"Person","name":"A"}],"image":["https://x/c.jpg"],"description":"D"}
               </script></head><body></body></html>"#,
        );
        assert_eq!(jsonld_text(&html, "name").as_deref(), Some("T"));
        assert_eq!(jsonld_text(&html, "author").as_deref(), Some("A"));
        assert_eq!(
            jsonld_url(&html, "image").as_deref(),
            Some("https://x/c.jpg")
        );
        assert_eq!(jsonld_text(&html, "description").as_deref(), Some("D"));
    }

    #[test]
    fn strip_synopsis_prefix_keeps_long_tails() {
        let s = "Read Big Book by Some Guy online for free. The actual synopsis starts here and is long enough.";
        assert_eq!(
            strip_synopsis_prefix(s),
            "The actual synopsis starts here and is long enough."
        );
        assert_eq!(strip_synopsis_prefix("short one"), "short one");
    }
}
