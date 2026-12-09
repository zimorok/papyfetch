//! Streaming EPUB assembly, hand-rolled on the pure-Rust `zip` crate.
//!
//! This replaces `epub-builder` — whose zip backend is private and which
//! buffered the whole package in RAM — with a direct `zip::ZipWriter` that
//! streams every entry to disk as it is produced:
//!
//! * chapter bodies are read from the [`Spool`] one at a time and written
//!   straight into the archive, so a body is never duplicated in memory;
//! * the four package documents (`content.opf`, `toc.ncx`, `nav.xhtml`,
//!   `toc.xhtml`) are rendered one at a time and dropped after writing;
//! * the only whole-book structures are small per-entry records (file name,
//!   media type, guide type/title, TOC node) — a few hundred KB for a
//!   1500-chapter novel.
//!
//! The package itself is the same EPUB 2.0 layout 0.3.0 shipped: same entry
//! order, same template bytes (including the template engine's leftover
//! whitespace lines), same manifest ids, same escaping, same TOC nesting —
//! verified byte-for-byte against a real 0.3.0 artifact (1,507/1,507 entries
//! identical). Zip entry timestamps are captured once per run and shared by
//! every entry, so re-runs are byte-identical except for that timestamp.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::model::Book;
use crate::spool::Spool;

const STYLE_CSS: &str = include_str!("../assets/style.css");

const MIMETYPE: &[u8] = b"application/epub+zip";
const XHTML: &str = "application/xhtml+xml";
const TOC_NAME: &str = "Table of Contents";
const GENERATOR: &str = "Rust EPUB library";
const NO_CONTENT: &str = "<p><em>No content available</em></p>";

/// `META-INF/container.xml` and `META-INF/com.apple.ibooks.display-options.xml`
/// — byte-identical to the 0.3.0 output (extracted from a real 0.3.0 EPUB).
const CONTAINER_XML: &[u8] = include_bytes!("../assets/container.xml");
const IBOOKS_XML: &[u8] = include_bytes!("../assets/ibooks-display-options.xml");

/// Write buffer in front of the output file. `ZipWriter` does no internal
/// buffering, so without this every small deflate chunk becomes its own
/// `WriteFile` syscall (~20k syscalls and ~1 s of kernel time for a
/// 1,500-chapter book). 64 KB coalesces them to a handful per entry.
const EPUB_WRITE_BUF: usize = 64 * 1024;

/// Closing bytes of a chapter page (everything after the streamed body).
const CHAPTER_TAIL: &[u8] = b"</div></body>\n</html>";

// ---------------------------------------------------------------------------
// escaping — mirrors html-escape 0.2 semantics, borrowed when nothing to do
// ---------------------------------------------------------------------------

/// Escape for an XML text node (`html_escape::encode_text`): `&`, `<`, `>`.
fn esc_text(s: &str) -> Cow<'_, str> {
    if !s.contains(['&', '<', '>']) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Escape for a double-quoted XML attribute (`encode_double_quoted_attribute`):
/// `&`, `<`, `>`, `"`. Also the page-level escaper the old `esc()` used.
fn esc_attr(s: &str) -> Cow<'_, str> {
    if !s.contains(['&', '<', '>', '"']) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Prefix every non-empty line of `s` with `level * 2` spaces — the exact
/// behaviour of the `indent` helper the old templates went through (it splits
/// on `.lines()`, so a trailing newline is dropped).
fn indent(s: &str, level: usize) -> String {
    let spaces = level * 2;
    let mut out = String::with_capacity(s.len() + s.lines().count() * spaces);
    for (i, line) in s.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if !line.is_empty() {
            for _ in 0..spaces {
                out.push(' ');
            }
            out.push_str(line);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// timestamps — one per run, so output is reproducible
// ---------------------------------------------------------------------------

/// Days since 1970-01-01 → (year, month, day); Howard Hinnant's algorithm,
/// the same one `log.rs` uses for its UTC stamps.
fn civil_from_days(z0: i64) -> (i64, u64, u64) {
    let z = z0 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Current UTC moment as a zip `DateTime`, captured once per run. The `time`
/// crate is not needed: `from_date_and_time` builds the MSDOS pair directly.
fn now_stamp() -> DateTime {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let tod = secs % 86_400;
    DateTime::from_date_and_time(
        y as u16,
        m as u8,
        d as u8,
        (tod / 3_600) as u8,
        (tod % 3_600 / 60) as u8,
        (tod % 60) as u8,
    )
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// page builders
// ---------------------------------------------------------------------------

fn ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        _ => "jpg",
    }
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

/// The shared XHTML skeleton head (everything up to and including `<body>`).
/// `title` and `lang` are attribute-escaped, exactly like the old `xhtml_doc`.
fn doc_head(title: &str, lang: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <!DOCTYPE html>\n\
         <html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/2007/ops\" lang=\"{lang}\" xml:lang=\"{lang}\">\n\
         <head><title>{title}</title><link rel=\"stylesheet\" type=\"text/css\" href=\"stylesheet.css\"/></head>\n\
         <body>",
        lang = esc_attr(lang),
        title = esc_attr(title),
    )
}

fn xhtml_doc(title: &str, lang: &str, body: &str) -> String {
    let mut s = doc_head(title, lang);
    s.push_str(body);
    s.push_str("</body>\n</html>");
    s
}

// ---------------------------------------------------------------------------
// per-entry records (the only whole-book state kept in RAM)
// ---------------------------------------------------------------------------

/// One manifest/spine/guide record, mirroring the `Content` structs the old
/// builder accumulated. `reftype` is `(guide type, guide title)`.
struct FileMeta {
    file: String,
    mime: Cow<'static, str>,
    itemref: bool,
    cover: bool,
    reftype: Option<(&'static str, String)>,
}

/// One TOC tree node, mirroring `TocElement`.
struct TocNode {
    url: String,
    title: String,
    children: Vec<TocNode>,
}

// ---------------------------------------------------------------------------
// package document renderers
// ---------------------------------------------------------------------------

/// Append `lines` the way `common::indent(join("\n"), 2)` + a trailing newline
/// would: each line gets a 4-space prefix, an empty slice renders as nothing
/// (the template placeholder line then collapses to a single newline).
fn push_indented_block(s: &mut String, lines: &[String]) {
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            s.push('\n');
        }
        if !line.is_empty() {
            s.push_str("    ");
        }
        s.push_str(line);
    }
}

/// The manifest id for a file: the cover image is the fixed `cover-image`,
/// every other file is `id_<name>` (papyfetch file names contain only
/// characters `to_id` keeps, so this is exact).
fn manifest_id(f: &FileMeta) -> Cow<'_, str> {
    if f.cover {
        Cow::Borrowed("cover-image")
    } else {
        let mut out = String::with_capacity(f.file.len() + 3);
        out.push_str("id_");
        out.push_str(&f.file);
        Cow::Owned(out)
    }
}

fn render_opf(book: &Book, lang: &str, uuid: Uuid, files: &[FileMeta]) -> String {
    let mut s = String::with_capacity(700 + files.len() * 120);
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str("<package version=\"2.0\" xmlns=\"http://www.idpf.org/2007/opf\" unique-identifier=\"epub-id-1\">\n");
    s.push_str("  <metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\"\n");
    s.push_str("            xmlns:opf=\"http://www.idpf.org/2007/opf\">\n");
    s.push_str("    <dc:identifier id=\"epub-id-1\">urn:uuid:");
    s.push_str(&uuid.to_string());
    s.push_str("</dc:identifier>\n");
    s.push_str("    <dc:title>");
    s.push_str(&esc_text(&book.info.title));
    s.push_str("</dc:title>\n");
    // The old upon template left its control-tag indentation behind as
    // whitespace-only lines. Reproduced exactly so output stays comparable:
    // two after the title (the false `date_published` block), three after the
    // language (loop/conditional debris), one between authors, two after the
    // last author.
    s.push_str("    \n    \n");
    s.push_str("    <dc:language>");
    s.push_str(&esc_text(lang));
    s.push_str("</dc:language>\n");
    s.push_str("    \n    \n    \n");
    for (i, a) in split_authors(&book.info.author).iter().enumerate() {
        if i > 0 {
            s.push_str("    \n");
        }
        s.push_str("    <dc:creator opf:role=\"aut\">");
        s.push_str(&esc_text(a));
        s.push_str("</dc:creator>\n");
    }
    s.push_str("    \n    \n");
    // {{optional}}: description + cover meta, each indented like `indent(_,2)`.
    let mut optional: Vec<String> = Vec::with_capacity(2);
    if !book.info.synopsis.is_empty() {
        optional.push(format!(
            "<dc:description>{}</dc:description>",
            esc_text(&book.info.synopsis)
        ));
    }
    if files.iter().any(|f| f.cover) {
        optional.push("<meta name=\"cover\" content=\"cover-image\"/>".to_string());
    }
    push_indented_block(&mut s, &optional);
    s.push('\n');
    s.push_str("  </metadata>\n");

    // manifest
    s.push_str("  <manifest>\n");
    s.push_str("    <item id=\"ncx\" href=\"toc.ncx\" media-type=\"application/x-dtbncx+xml\"/>\n");
    s.push_str("    <item id=\"nav\" href=\"nav.xhtml\" media-type=\"application/xhtml+xml\"/>\n");
    let mut items: Vec<String> = Vec::with_capacity(files.len());
    for f in files {
        items.push(format!(
            "<item media-type=\"{}\" id=\"{}\" href=\"{}\"/>",
            esc_attr(&f.mime),
            esc_attr(&manifest_id(f)),
            esc_attr(&f.file.replace('\\', "/")),
        ));
    }
    push_indented_block(&mut s, &items);
    s.push('\n');
    s.push_str("  </manifest>\n");

    // spine
    s.push_str("  <spine toc=\"ncx\">\n");
    let mut itemrefs: Vec<String> = Vec::new();
    for f in files.iter().filter(|f| f.itemref) {
        itemrefs.push(format!(
            "<itemref idref=\"{}\"/>",
            esc_attr(&manifest_id(f))
        ));
    }
    push_indented_block(&mut s, &itemrefs);
    s.push('\n');
    s.push_str("  </spine>\n");

    // guide — the nav.xhtml reference is fixed; the rest follow file order.
    s.push_str("  <guide>\n");
    s.push_str("    <reference type=\"toc\" title=\"");
    s.push_str(&esc_attr(TOC_NAME));
    s.push_str("\" href=\"nav.xhtml\"/>\n");
    let mut guide: Vec<String> = Vec::new();
    for f in files
        .iter()
        .filter_map(|f| f.reftype.as_ref().map(|r| (f, r)))
    {
        let (f, (rtype, title)) = f;
        guide.push(format!(
            "<reference type=\"{}\" title=\"{}\" href=\"{}\"/>",
            esc_attr(rtype),
            esc_attr(title),
            esc_attr(&f.file),
        ));
    }
    push_indented_block(&mut s, &guide);
    s.push('\n');
    s.push_str("  </guide>\n");
    s.push_str("</package>\n");
    s
}

/// One `<navPoint>` block; `order` is the running pre-order DFS counter.
fn nav_point(node: &TocNode, order: &mut u32) -> String {
    *order += 1;
    let id = *order;
    let children = if node.children.is_empty() {
        String::new()
    } else {
        let mut parts: Vec<String> = Vec::with_capacity(node.children.len());
        for child in &node.children {
            parts.push(nav_point(child, order));
        }
        format!("\n{}", indent(&parts.join("\n"), 1))
    };
    let title = esc_text(&node.title);
    format!(
        "<navPoint playOrder=\"{id}\" id=\"navPoint-{id}\">\n  <navLabel>\n   <text>{title}</text>\n  </navLabel>\n  <content src=\"{url}\"/>{children}\n</navPoint>",
        id = id,
        title = title.trim(),
        url = esc_attr(&node.url),
        children = children,
    )
}

fn render_ncx(toc: &[TocNode]) -> String {
    let mut order = 0u32;
    let mut blocks: Vec<String> = Vec::with_capacity(toc.len());
    for node in toc {
        blocks.push(nav_point(node, &mut order));
    }
    let nav_points = indent(&blocks.join("\n"), 2);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ncx version=\"2005-1\" xmlns=\"http://www.daisy.org/z3986/2005/ncx/\">\n  <head>\n    <meta name=\"dtb:depth\" content=\"1\" />\n    <meta name=\"dtb:totalPageCount\" content=\"0\" />\n    <meta name=\"dtb:maxPageNumber\" content=\"0\" />\n  </head>\n  <docTitle>\n    <text>{toc_name}</text>\n  </docTitle>\n  <navMap>\n{nav_points}\n  </navMap>\n</ncx>\n",
        toc_name = esc_text(TOC_NAME),
        nav_points = nav_points,
    )
}

/// One `<li>` (or nested `<li>` with a child list). Empty titles render as
/// nothing, exactly like `TocElement::render`.
fn render_li(node: &TocNode, numbered: bool) -> String {
    if node.title.is_empty() {
        return String::new();
    }
    if node.children.is_empty() {
        return format!(
            "<li><a href=\"{link}\">{title}</a></li>",
            link = esc_attr(&node.url),
            title = esc_text(&node.title),
        );
    }
    let mut parts: Vec<String> = Vec::with_capacity(node.children.len());
    for child in &node.children {
        parts.push(render_li(child, numbered));
    }
    let oul = if numbered { "ol" } else { "ul" };
    let children = format!(
        "<{oul}>\n{}\n</{oul}>",
        indent(&parts.join("\n"), 1),
        oul = oul
    );
    format!(
        "<li>\n  <a href=\"{link}\">{title}</a>\n{children}\n</li>",
        link = esc_attr(&node.url),
        title = esc_text(&node.title),
        children = indent(&children, 1),
    )
}

fn render_nav_list(toc: &[TocNode], numbered: bool) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(toc.len());
    for node in toc {
        parts.push(render_li(node, numbered));
    }
    let oul = if numbered { "ol" } else { "ul" };
    let body = format!(
        "<{oul}>\n{}\n</{oul}>",
        indent(&parts.join("\n"), 1),
        oul = oul
    );
    indent(&body, 2)
}

fn render_nav_doc(toc: &[TocNode], numbered: bool) -> String {
    let content = render_nav_list(toc, numbered);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.1//EN\" \"http://www.w3.org/TR/xhtml11/DTD/xhtml11.dtd\">\n<html xmlns=\"http://www.w3.org/1999/xhtml\">\n<head>\n  <meta http-equiv=\"Content-Type\" content=\"text/html; charset=utf-8\" />\n  <meta http-equiv=\"Content-Style-Type\" content=\"text/css\" />\n  <meta name=\"generator\" content=\"{generator}\" />\n  <title>{toc_name}</title>\n  <link rel=\"stylesheet\" type=\"text/css\" href=\"stylesheet.css\" />\n</head>\n<body>\n  <div id=\"toc\">\n    <h1 id=\"toc-title\">{toc_name}</h1>\n{content}\n  </div>\n</body>\n</html>\n",
        generator = GENERATOR,
        toc_name = esc_text(TOC_NAME),
        content = content,
    )
}

// ---------------------------------------------------------------------------
// zip writing
// ---------------------------------------------------------------------------

fn write_entry(
    zip: &mut ZipWriter<BufWriter<File>>,
    opts: SimpleFileOptions,
    name: &str,
    data: &[u8],
) -> Result<()> {
    zip.start_file(name, opts)
        .with_context(|| format!("[PF-EPUB-WRITE] open {name}"))?;
    zip.write_all(data)
        .with_context(|| format!("[PF-EPUB-WRITE] write {name}"))?;
    Ok(())
}

/// Stream one chapter page: skeleton head, the number/`<h1>` heading, the
/// body (written straight from the spool read — never copied), and the tail.
fn write_chapter(
    zip: &mut ZipWriter<BufWriter<File>>,
    opts: SimpleFileOptions,
    href: &str,
    num: usize,
    title: &str,
    lang: &str,
    body: &str,
) -> Result<()> {
    let title_esc = esc_attr(title);
    let head = format!(
        "{}<div id=\"chapter\"><h4 style=\"opacity: 0.75\" aria-hidden=\"true\">#{num}</h4><h1>{title}</h1>",
        doc_head(title, lang),
        num = num,
        title = title_esc,
    );
    zip.start_file(format!("OEBPS/{href}"), opts)
        .context("open chapter page")?;
    zip.write_all(head.as_bytes())
        .context("write chapter head")?;
    zip.write_all(body.as_bytes())
        .context("write chapter body")?;
    zip.write_all(CHAPTER_TAIL).context("write chapter tail")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// public entry point
// ---------------------------------------------------------------------------

pub fn build_epub(book: &Book, spool: &Spool, out: &Path) -> Result<()> {
    let lang = book.info.language.as_deref().unwrap_or("en");
    // Deterministic: UUIDv5 of the source URL, so re-runs produce identical
    // package identifiers instead of a random v4.
    let uuid = Uuid::new_v5(&Uuid::NAMESPACE_URL, book.info.source_url.as_bytes());

    let file =
        File::create(out).with_context(|| format!("[PF-EPUB-CREATE] create {}", out.display()))?;
    let mut zip = ZipWriter::new(BufWriter::with_capacity(EPUB_WRITE_BUF, file));
    // Empty archive comment, as the old zip backend set it ("fix issues with
    // some readers" — e.g. Kobo).
    zip.set_comment("");
    // One timestamp + compression profile for every entry, captured once.
    let opts = SimpleFileOptions::default().last_modified_time(now_stamp());

    // 1. mimetype — first entry, stored, exactly 20 bytes.
    write_entry(
        &mut zip,
        opts.compression_method(CompressionMethod::Stored),
        "mimetype",
        MIMETYPE,
    )?;

    // 2. META-INF (the old builder wrote these at construction time).
    write_entry(&mut zip, opts, "META-INF/container.xml", CONTAINER_XML)?;
    write_entry(
        &mut zip,
        opts,
        "META-INF/com.apple.ibooks.display-options.xml",
        IBOOKS_XML,
    )?;

    // Per-entry metadata, collected while writing (mirrors the builder's
    // internal `files` list and drives the manifest/spine/guide).
    let mut files: Vec<FileMeta> = Vec::with_capacity(book.chapters.len() + 8);
    let mut toc: Vec<TocNode> = Vec::with_capacity(book.chapters.len() + 4);

    // 3. stylesheet.
    write_entry(&mut zip, opts, "OEBPS/stylesheet.css", STYLE_CSS.as_bytes())?;
    files.push(FileMeta {
        file: "stylesheet.css".to_string(),
        mime: Cow::Borrowed("text/css"),
        itemref: false,
        cover: false,
        reftype: None,
    });

    // 4. cover image + cover page.
    if let Some((bytes, mime)) = &book.cover {
        let fname = format!("cover.{}", ext_for_mime(mime));
        write_entry(&mut zip, opts, &format!("OEBPS/{fname}"), bytes).context("cover image")?;
        files.push(FileMeta {
            file: fname.clone(),
            mime: Cow::Owned(mime.clone()),
            itemref: false,
            cover: true,
            reftype: None,
        });
        let page =
            format!(r#"<div style="text-align:center"><img src="{fname}" alt="cover"/></div>"#);
        let doc = xhtml_doc("Cover", lang, &page);
        write_entry(&mut zip, opts, "OEBPS/cover.xhtml", doc.as_bytes()).context("cover page")?;
        files.push(FileMeta {
            file: "cover.xhtml".to_string(),
            mime: Cow::Borrowed(XHTML),
            itemref: true,
            cover: false,
            reftype: Some(("cover", "Cover".to_string())),
        });
        toc.push(TocNode {
            url: "cover.xhtml".to_string(),
            title: "Cover".to_string(),
            children: Vec::new(),
        });
    }

    // 5. title page (id="intro" so the stylesheet's #intro rules apply).
    let synopsis = book
        .info
        .synopsis
        .split('\n')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| format!("<p>{}</p>", esc_attr(p)))
        .collect::<String>();
    let author_line = if book.info.author.is_empty() {
        String::new()
    } else {
        format!("<h3>{}</h3>", esc_attr(&book.info.author))
    };
    let footer = if book.info.source_url.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="footer">Source: <a href="{u}">{u}</a></div>"#,
            u = esc_attr(&book.info.source_url)
        )
    };
    let intro = format!(
        r#"<div id="intro"><h1>{}</h1>{author_line}<div class="synopsis">{synopsis}</div>{footer}</div>"#,
        esc_attr(&book.info.title)
    );
    let doc = xhtml_doc(&book.info.title, lang, &intro);
    write_entry(&mut zip, opts, "OEBPS/title.xhtml", doc.as_bytes()).context("title page")?;
    files.push(FileMeta {
        file: "title.xhtml".to_string(),
        mime: Cow::Borrowed(XHTML),
        itemref: true,
        cover: false,
        reftype: Some(("title-page", String::new())),
    });

    // 6. inline TOC — registered now (manifest/spine/guide/TOC), written last.
    files.push(FileMeta {
        file: "toc.xhtml".to_string(),
        mime: Cow::Borrowed(XHTML),
        itemref: true,
        cover: false,
        reftype: Some(("toc", TOC_NAME.to_string())),
    });
    toc.push(TocNode {
        url: "toc.xhtml".to_string(),
        title: TOC_NAME.to_string(),
        children: Vec::new(),
    });

    // 7. chapters (+ volume group pages). Consecutive same-volume chapters
    // nest under a volume page, exactly like the old builder's TOC levels.
    let mut last_volume: Option<String> = None;
    let mut volume_count = 0usize;
    for (i, ch) in book.chapters.iter().enumerate() {
        let href = format!("chapter_{:04}.xhtml", i + 1);
        let body = match spool
            .read(i)
            .with_context(|| format!("[PF-EPUB-SPOOL] read chapter {}", i + 1))?
        {
            Some(b) if !b.trim().is_empty() => b,
            _ => NO_CONTENT.to_string(),
        };

        if let Some(vol) = ch.volume.as_deref() {
            if last_volume.as_deref() != Some(vol) {
                volume_count += 1;
                let vhref = format!("volume_{:03}.xhtml", volume_count);
                let vdoc = xhtml_doc(
                    vol,
                    lang,
                    &format!(r#"<div id="volume"><h1>{}</h1></div>"#, esc_attr(vol)),
                );
                write_entry(&mut zip, opts, &format!("OEBPS/{vhref}"), vdoc.as_bytes())
                    .context("volume page")?;
                // Every chapter of this volume nests under the volume page.
                let children: Vec<TocNode> = book
                    .chapters
                    .iter()
                    .enumerate()
                    .filter(|(_, c2)| c2.volume.as_deref() == Some(vol))
                    .map(|(j, c2)| TocNode {
                        url: format!("chapter_{:04}.xhtml", j + 1),
                        title: c2.title.clone(),
                        children: Vec::new(),
                    })
                    .collect();
                files.push(FileMeta {
                    file: vhref.clone(),
                    mime: Cow::Borrowed(XHTML),
                    itemref: true,
                    cover: false,
                    reftype: Some(("text", vol.to_string())),
                });
                toc.push(TocNode {
                    url: vhref,
                    title: vol.to_string(),
                    children,
                });
                last_volume = Some(vol.to_string());
            }
            write_chapter(&mut zip, opts, &href, i + 1, &ch.title, lang, &body)
                .with_context(|| format!("[PF-EPUB-INSERT] chapter {}", ch.title))?;
            files.push(FileMeta {
                file: href,
                mime: Cow::Borrowed(XHTML),
                itemref: true,
                cover: false,
                reftype: Some(("text", String::new())),
            });
        } else {
            last_volume = None;
            write_chapter(&mut zip, opts, &href, i + 1, &ch.title, lang, &body)
                .with_context(|| format!("[PF-EPUB-INSERT] chapter {}", ch.title))?;
            files.push(FileMeta {
                file: href.clone(),
                mime: Cow::Borrowed(XHTML),
                itemref: true,
                cover: false,
                reftype: Some(("text", ch.title.clone())),
            });
            toc.push(TocNode {
                url: href,
                title: ch.title.clone(),
                children: Vec::new(),
            });
        }
    }

    // 8. package documents — rendered one at a time, written, dropped.
    let opf = render_opf(book, lang, uuid, &files);
    write_entry(&mut zip, opts, "OEBPS/content.opf", opf.as_bytes())
        .context("[PF-EPUB-WRITE] write content.opf")?;
    let ncx = render_ncx(&toc);
    write_entry(&mut zip, opts, "OEBPS/toc.ncx", ncx.as_bytes())
        .context("[PF-EPUB-WRITE] write toc.ncx")?;
    let nav = render_nav_doc(&toc, true);
    write_entry(&mut zip, opts, "OEBPS/nav.xhtml", nav.as_bytes())
        .context("[PF-EPUB-WRITE] write nav.xhtml")?;
    let toc_doc = render_nav_doc(&toc, false);
    write_entry(&mut zip, opts, "OEBPS/toc.xhtml", toc_doc.as_bytes())
        .context("[PF-EPUB-WRITE] write toc.xhtml")?;

    // `finish` hands back the inner writer without flushing it.
    let mut file = zip.finish().context("[PF-EPUB-WRITE] write epub")?;
    file.flush().context("[PF-EPUB-WRITE] flush epub")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Chapter, NovelInfo};
    use std::io::Read;
    use zip::ZipArchive;

    fn fixture() -> Book {
        Book {
            info: NovelInfo {
                title: "Test & Title".into(),
                author: "One, Two".into(),
                synopsis: "A synopsis".into(),
                cover_url: None,
                language: Some("en-US".into()),
                source_url: "https://example.com/novel/test".into(),
            },
            cover: Some((
                b"\xff\xd8\xff fake-jpeg bytes".to_vec(),
                "image/jpeg".into(),
            )),
            chapters: vec![
                Chapter {
                    title: "Chapter & One".into(),
                    url: "c1".into(),
                    number: None,
                    volume: Some("Volume 1".into()),
                },
                Chapter {
                    title: "Chapter Two".into(),
                    url: "c2".into(),
                    number: None,
                    volume: Some("Volume 1".into()),
                },
                Chapter {
                    title: "Chapter <Three>".into(),
                    url: "c3".into(),
                    number: None,
                    volume: None,
                },
            ],
        }
    }

    #[test]
    fn escapers() {
        assert_eq!(esc_text("a > b && a < c"), "a &gt; b &amp;&amp; a &lt; c");
        assert_eq!(
            esc_attr("a \"b\" < c & d > e"),
            "a &quot;b&quot; &lt; c &amp; d &gt; e"
        );
        assert!(matches!(esc_text("plain"), Cow::Borrowed(_)));
        assert!(matches!(esc_attr("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn indent_matches_reference_behaviour() {
        assert_eq!(indent("one\ntwo", 1), "  one\n  two");
        assert_eq!(indent("a\n\nb", 1), "  a\n\n  b");
        assert_eq!(indent("x", 3), "      x");
        assert_eq!(indent("", 2), "");
    }

    #[test]
    fn civil_from_days_known_values() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(1), (1970, 1, 2));
        assert_eq!(civil_from_days(365), (1971, 1, 1));
        assert_eq!(civil_from_days(10_957), (2000, 1, 1));
        assert_eq!(civil_from_days(-25_567), (1900, 1, 1));
    }

    fn read_entry(zip: &mut ZipArchive<File>, name: &str) -> String {
        let mut buf = String::new();
        zip.by_name(name).unwrap().read_to_string(&mut buf).unwrap();
        buf
    }

    #[test]
    fn builds_epub_with_expected_structure() {
        let book = fixture();
        let spool = Spool::create().unwrap();
        spool.write(0, "<p>body one</p>").unwrap();
        spool.write(1, "<p>body two</p>").unwrap();
        // index 2 deliberately missing -> "No content available" fallback.
        let out =
            std::env::temp_dir().join(format!("papyfetch-epub-test-{}.epub", std::process::id()));
        build_epub(&book, &spool, &out).unwrap();

        let mut zip = ZipArchive::new(File::open(&out).unwrap()).unwrap();
        let names: Vec<String> = zip.file_names().map(|s| s.to_string()).collect();
        assert_eq!(
            names,
            vec![
                "mimetype",
                "META-INF/container.xml",
                "META-INF/com.apple.ibooks.display-options.xml",
                "OEBPS/stylesheet.css",
                "OEBPS/cover.jpg",
                "OEBPS/cover.xhtml",
                "OEBPS/title.xhtml",
                "OEBPS/volume_001.xhtml",
                "OEBPS/chapter_0001.xhtml",
                "OEBPS/chapter_0002.xhtml",
                "OEBPS/chapter_0003.xhtml",
                "OEBPS/content.opf",
                "OEBPS/toc.ncx",
                "OEBPS/nav.xhtml",
                "OEBPS/toc.xhtml",
            ],
            "entry order must match the 0.3.0 layout"
        );

        // mimetype is stored and exact.
        {
            let mut mt = zip.by_name("mimetype").unwrap();
            assert_eq!(mt.compression(), CompressionMethod::Stored);
            let mut s = String::new();
            mt.read_to_string(&mut s).unwrap();
            assert_eq!(s, "application/epub+zip");
        }

        // container.xml is byte-exact.
        assert_eq!(
            read_entry(&mut zip, "META-INF/container.xml").as_bytes(),
            CONTAINER_XML
        );

        let opf = read_entry(&mut zip, "OEBPS/content.opf");
        assert!(opf.contains("<dc:identifier id=\"epub-id-1\">urn:uuid:"));
        assert!(opf.contains("<dc:title>Test &amp; Title</dc:title>"));
        // template whitespace debris, reproduced exactly
        assert!(opf.contains("</dc:title>\n    \n    \n    <dc:language>en-US</dc:language>"));
        assert!(opf.contains(
            "</dc:language>\n    \n    \n    \n    <dc:creator opf:role=\"aut\">One</dc:creator>"
        ));
        assert!(opf.contains(
            "<dc:creator opf:role=\"aut\">One</dc:creator>\n    \n    <dc:creator opf:role=\"aut\">Two</dc:creator>"
        ));
        assert!(opf.contains(
            "<dc:creator opf:role=\"aut\">Two</dc:creator>\n    \n    \n    <dc:description>A synopsis</dc:description>"
        ));
        assert!(opf.contains("    <meta name=\"cover\" content=\"cover-image\"/>\n  </metadata>"));
        // manifest
        assert!(opf.contains(
            "<item media-type=\"text/css\" id=\"id_stylesheet.css\" href=\"stylesheet.css\"/>"
        ));
        assert!(
            opf.contains("<item media-type=\"image/jpeg\" id=\"cover-image\" href=\"cover.jpg\"/>")
        );
        assert!(opf.contains(
            "<item media-type=\"application/xhtml+xml\" id=\"id_cover.xhtml\" href=\"cover.xhtml\"/>"
        ));
        assert!(opf.contains(
            "<item media-type=\"application/xhtml+xml\" id=\"id_volume_001.xhtml\" href=\"volume_001.xhtml\"/>"
        ));
        // spine
        assert!(opf.contains("<itemref idref=\"id_cover.xhtml\"/>"));
        assert!(opf.contains("<itemref idref=\"id_volume_001.xhtml\"/>"));
        assert!(opf.contains("<itemref idref=\"id_chapter_0003.xhtml\"/>"));
        // guide
        assert!(
            opf.contains(
                "<reference type=\"toc\" title=\"Table of Contents\" href=\"nav.xhtml\"/>"
            )
        );
        assert!(opf.contains("<reference type=\"cover\" title=\"Cover\" href=\"cover.xhtml\"/>"));
        assert!(opf.contains("<reference type=\"title-page\" title=\"\" href=\"title.xhtml\"/>"));
        assert!(
            opf.contains("<reference type=\"text\" title=\"Volume 1\" href=\"volume_001.xhtml\"/>")
        );
        assert!(opf.contains("<reference type=\"text\" title=\"\" href=\"chapter_0001.xhtml\"/>"));
        assert!(opf.contains(
            "<reference type=\"text\" title=\"Chapter &lt;Three&gt;\" href=\"chapter_0003.xhtml\"/>"
        ));

        // ncx: pre-order playOrder, volume nesting.
        let ncx = read_entry(&mut zip, "OEBPS/toc.ncx");
        assert!(ncx.contains("<text>Cover</text>"));
        assert!(ncx.contains("<navPoint playOrder=\"1\" id=\"navPoint-1\">"));
        assert!(ncx.contains("<text>Volume 1</text>"));
        assert!(ncx.contains("<content src=\"volume_001.xhtml\"/>"));
        assert!(ncx.contains("<content src=\"chapter_0001.xhtml\"/>"));
        assert!(ncx.contains("<text>Chapter &lt;Three&gt;</text>"));

        // nav.xhtml uses <ol>, toc.xhtml uses <ul>.
        let nav = read_entry(&mut zip, "OEBPS/nav.xhtml");
        assert!(nav.contains("<ol>"));
        assert!(nav.contains("<li><a href=\"cover.xhtml\">Cover</a></li>"));
        assert!(nav.contains("Chapter &amp; One"));
        let toc_doc = read_entry(&mut zip, "OEBPS/toc.xhtml");
        assert!(toc_doc.contains("<ul>"));
        assert!(toc_doc.contains("<li><a href=\"cover.xhtml\">Cover</a></li>"));

        // chapter pages: streamed body, heading, and the missing-content fallback.
        let ch1 = read_entry(&mut zip, "OEBPS/chapter_0001.xhtml");
        assert!(ch1.contains("<p>body one</p>"));
        assert!(ch1.contains("aria-hidden=\"true\">#1</h4>"));
        assert!(ch1.contains("<h1>Chapter &amp; One</h1>"));
        let ch3 = read_entry(&mut zip, "OEBPS/chapter_0003.xhtml");
        assert!(ch3.contains(NO_CONTENT));
        assert!(ch3.contains("<h1>Chapter &lt;Three&gt;</h1>"));

        // volume page.
        let vol = read_entry(&mut zip, "OEBPS/volume_001.xhtml");
        assert!(vol.contains("<div id=\"volume\"><h1>Volume 1</h1></div>"));

        drop(zip);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn no_cover_no_volume_still_valid() {
        let mut book = fixture();
        book.cover = None;
        book.chapters = vec![Chapter {
            title: "Solo".into(),
            url: "c1".into(),
            number: None,
            volume: None,
        }];
        let spool = Spool::create().unwrap();
        spool.write(0, "<p>only</p>").unwrap();
        let out =
            std::env::temp_dir().join(format!("papyfetch-epub-test2-{}.epub", std::process::id()));
        build_epub(&book, &spool, &out).unwrap();

        let mut zip = ZipArchive::new(File::open(&out).unwrap()).unwrap();
        let names: Vec<String> = zip.file_names().map(|s| s.to_string()).collect();
        assert_eq!(
            names,
            vec![
                "mimetype",
                "META-INF/container.xml",
                "META-INF/com.apple.ibooks.display-options.xml",
                "OEBPS/stylesheet.css",
                "OEBPS/title.xhtml",
                "OEBPS/chapter_0001.xhtml",
                "OEBPS/content.opf",
                "OEBPS/toc.ncx",
                "OEBPS/nav.xhtml",
                "OEBPS/toc.xhtml",
            ]
        );
        let opf = read_entry(&mut zip, "OEBPS/content.opf");
        assert!(!opf.contains("<meta name=\"cover\""));
        drop(zip);
        let _ = std::fs::remove_file(&out);
    }
}
