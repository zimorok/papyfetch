//! EPUB assembly via epub-builder (pure-Rust zip backend — no external
//! `zip` binary). Mirrors the port's binder-rs page structure: cover page,
//! `#intro` title page, inline TOC, `#chapter` pages, optional `#volume`
//! group pages, and the harvested stylesheet.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};
use epub_builder::{EpubBuilder, EpubContent, ReferenceType, TocElement, ZipLibrary};
use uuid::Uuid;

use crate::model::Book;

const STYLE_CSS: &str = include_str!("../assets/style.css");

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        _ => "jpg",
    }
}

fn xhtml_doc(title: &str, lang: &str, body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <!DOCTYPE html>\n\
         <html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/2007/ops\" lang=\"{lang}\" xml:lang=\"{lang}\">\n\
         <head><title>{title}</title><link rel=\"stylesheet\" type=\"text/css\" href=\"stylesheet.css\"/></head>\n\
         <body>{body}</body>\n\
         </html>",
        lang = esc(lang),
        title = esc(title),
        body = body
    )
}

fn split_authors(author: &str) -> Vec<String> {
    let parts: Vec<String> = author
        .split([',', ';'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        vec!["Unknown".to_string()]
    } else {
        parts
    }
}

pub fn build_epub(book: &Book, out: &Path) -> Result<()> {
    let lang = book.info.language.as_deref().unwrap_or("en");
    let mut builder = EpubBuilder::new(ZipLibrary::new()?).context("epub zip")?;
    builder.set_title(book.info.title.clone());
    for a in split_authors(&book.info.author) {
        builder.add_author(a);
    }
    builder.add_language(lang);
    if !book.info.synopsis.is_empty() {
        builder.add_description(book.info.synopsis.clone());
    }
    // Deterministic: UUIDv5 of the source URL, so re-runs produce identical
    // package identifiers instead of epub-builder's random v4 fallback.
    builder.set_uuid(Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        book.info.source_url.as_bytes(),
    ));
    builder.set_toc_name("Table of Contents");
    builder
        .stylesheet(STYLE_CSS.as_bytes())
        .context("stylesheet")?;

    // Cover image + cover page.
    if let Some((bytes, mime)) = &book.cover {
        let fname = format!("cover.{}", ext_for_mime(mime));
        builder
            .add_cover_image(&fname, bytes.as_slice(), mime.as_str())
            .context("cover image")?;
        let page =
            format!(r#"<div style="text-align:center"><img src="{fname}" alt="cover"/></div>"#);
        let doc = xhtml_doc("Cover", lang, &page);
        builder
            .add_content(
                EpubContent::new("cover.xhtml", doc.as_bytes())
                    .title("Cover")
                    .reftype(ReferenceType::Cover),
            )
            .context("cover page")?;
    }

    // Title page (id="intro" so the stylesheet's #intro rules apply).
    let synopsis = book
        .info
        .synopsis
        .split('\n')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| format!("<p>{}</p>", esc(p)))
        .collect::<String>();
    let author_line = if book.info.author.is_empty() {
        String::new()
    } else {
        format!("<h3>{}</h3>", esc(&book.info.author))
    };
    let footer = if book.info.source_url.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="footer">Source: <a href="{}">{}</a></div>"#,
            esc(&book.info.source_url),
            esc(&book.info.source_url)
        )
    };
    let intro = format!(
        r#"<div id="intro"><h1>{}</h1>{author_line}<div class="synopsis">{synopsis}</div>{footer}</div>"#,
        esc(&book.info.title)
    );
    let doc = xhtml_doc(&book.info.title, lang, &intro);
    builder
        .add_content(
            EpubContent::new("title.xhtml", doc.as_bytes()).reftype(ReferenceType::TitlePage),
        )
        .context("title page")?;

    builder.inline_toc();

    // Chapters. Consecutive same-volume chapters nest under a volume page
    // (epub-builder TOC levels: the volume is a titled entry whose children
    // are its chapters).
    let mut last_volume: Option<String> = None;
    let mut volume_count = 0usize;
    for (i, ch) in book.chapters.iter().enumerate() {
        let href = format!("chapter_{:04}.xhtml", i + 1);
        let body = match book.bodies.get(i).and_then(|b| b.as_ref()) {
            Some(b) if !b.html.trim().is_empty() => b.html.clone(),
            _ => "<p><em>No content available</em></p>".to_string(),
        };
        let page = format!(
            r#"<div id="chapter"><h4 style="opacity: 0.75" aria-hidden="true">#{}</h4><h1>{}</h1>{}</div>"#,
            i + 1,
            esc(&ch.title),
            body
        );
        let doc = xhtml_doc(&ch.title, lang, &page);

        if let Some(vol) = ch.volume.as_deref() {
            if last_volume.as_deref() != Some(vol) {
                volume_count += 1;
                let vdoc = xhtml_doc(
                    vol,
                    lang,
                    &format!(r#"<div id="volume"><h1>{}</h1></div>"#, esc(vol)),
                );
                let mut vc =
                    EpubContent::new(format!("volume_{:03}.xhtml", volume_count), vdoc.as_bytes())
                        .title(vol.to_string())
                        .reftype(ReferenceType::Text);
                for (j, c2) in book.chapters.iter().enumerate() {
                    if c2.volume.as_deref() == Some(vol) {
                        vc = vc.child(TocElement::new(
                            format!("chapter_{:04}.xhtml", j + 1),
                            c2.title.clone(),
                        ));
                    }
                }
                builder.add_content(vc).context("volume page")?;
                last_volume = Some(vol.to_string());
            }
            builder
                .add_content(EpubContent::new(&href, doc.as_bytes()).reftype(ReferenceType::Text))
                .with_context(|| format!("[PF-EPUB-INSERT] chapter {}", ch.title))?;
        } else {
            last_volume = None;
            builder
                .add_content(
                    EpubContent::new(&href, doc.as_bytes())
                        .title(ch.title.clone())
                        .reftype(ReferenceType::Text),
                )
                .with_context(|| format!("[PF-EPUB-INSERT] chapter {}", ch.title))?;
        }
    }

    let mut file =
        File::create(out).with_context(|| format!("[PF-EPUB-CREATE] create {}", out.display()))?;
    builder
        .generate(&mut file)
        .context("[PF-EPUB-WRITE] write epub")?;
    Ok(())
}
