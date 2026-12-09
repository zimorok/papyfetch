//! Text cleaning + paragraph extraction — the observable logic of the port's
//! `crawler-rs/src/cleaner.rs`, re-implemented as a read-only walk over the
//! scraper tree (no bs4 mutation layer).
//!
//! Kept verbatim from the port: the 170-entry `Cf` table, the bad-tag and
//! bad-CSS lists, the attribute/paragraph-wrapping rules, the br/hr
//! duplicate-sibling rule, and the lazy-load image src fallback order
//! (`data-src` -> `data-lazy-src` -> `src`).
//!
//! Deviations (documented): `pre`/`canvas` serialization uses html5ever
//! output instead of bs4-style attribute sorting; the per-source
//! `bad_text_regex` list is dropped (its default was empty); and a leading
//! heading inside the container is removed because the binder renders the
//! chapter title itself.

use std::sync::OnceLock;

use ego_tree::NodeRef;
use scraper::{ElementRef, Node, Selector};
use url::Url;

/// Unicode `Cf` (format) code points — the `invisible_chars` list from the
/// port (Python `unicodedata.category(chr(c)) == "Cf"`). `Cc` controls are
/// covered by the explicit 0x00-0x1F / 0x7F-0x9F ranges in `is_nonprintable`.
const CF: [u32; 170] = [
    173, 1536, 1537, 1538, 1539, 1540, 1541, 1564, 1757, 1807, 2192, 2193, 2274, 6158, 8203, 8204,
    8205, 8206, 8207, 8234, 8235, 8236, 8237, 8238, 8288, 8289, 8290, 8291, 8292, 8294, 8295, 8296,
    8297, 8298, 8299, 8300, 8301, 8302, 8303, 65279, 65529, 65530, 65531, 69821, 69837, 78896,
    78897, 78898, 78899, 78900, 78901, 78902, 78903, 78904, 78905, 78906, 78907, 78908, 78909,
    78910, 78911, 113824, 113825, 113826, 113827, 119155, 119156, 119157, 119158, 119159, 119160,
    119161, 119162, 917505, 917536, 917537, 917538, 917539, 917540, 917541, 917542, 917543, 917544,
    917545, 917546, 917547, 917548, 917549, 917550, 917551, 917552, 917553, 917554, 917555, 917556,
    917557, 917558, 917559, 917560, 917561, 917562, 917563, 917564, 917565, 917566, 917567, 917568,
    917569, 917570, 917571, 917572, 917573, 917574, 917575, 917576, 917577, 917578, 917579, 917580,
    917581, 917582, 917583, 917584, 917585, 917586, 917587, 917588, 917589, 917590, 917591, 917592,
    917593, 917594, 917595, 917596, 917597, 917598, 917599, 917600, 917601, 917602, 917603, 917604,
    917605, 917606, 917607, 917608, 917609, 917610, 917611, 917612, 917613, 917614, 917615, 917616,
    917617, 917618, 917619, 917620, 917621, 917622, 917623, 917624, 917625, 917626, 917627, 917628,
    917629, 917630, 917631,
];

const BAD_TAGS: &[&str] = &[
    "address",
    "amp-auto-ads",
    "audio",
    "button",
    "figcaption",
    "footer",
    "form",
    "header",
    "iframe",
    "input",
    "ins",
    "map",
    "nav",
    "noscript",
    "object",
    "output",
    "pirate",
    "script",
    "select",
    "source",
    "style",
    "textarea",
    "tfoot",
    "video",
];

const BAD_CSS: &str = ".adblock-service,.sharedaddy,.saboxplugin-wrap,.adbox,.ads-middle,.ads,.adsbygoogle,.adsense-code,.cb_p6_patreon_button,.code-block,.ezoic-ad-adaptive,.ezoic-ad,.ezoic-adpicker-ad,.googlepublisherads,.inline-ad-slot,.jp-relatedposts,.wp-post-navigation,a[href*='patreon.com'],a[href*='paypal.me']";

const BLOCK_TAGS: &[&str] = &[
    "article", "aside", "div", "h1", "h2", "h3", "h4", "h5", "h6", "main", "p", "section",
];
const PLAIN_TAGS: &[&str] = &["a", "abbr", "acronym", "label", "span", "time"];

/// The port's line separator (a literal `<br>` string used as a marker).
const SEP: &str = "<br>";

fn bad_css() -> Option<&'static Selector> {
    static SEL: OnceLock<Option<Selector>> = OnceLock::new();
    SEL.get_or_init(|| Selector::parse(BAD_CSS).ok()).as_ref()
}

fn is_nonprintable(c: char) -> bool {
    let code = c as u32;
    code < 0x20 || (0x7F..0xA0).contains(&code) || CF.binary_search(&code).is_ok()
}

/// Port `clean_text`: trim, drop non-printables, escape `<` and `>`.
/// One pass over the trimmed slice — a single allocation instead of three.
fn clean_text(text: &str) -> String {
    let trimmed = text.trim();
    let mut out = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        if is_nonprintable(c) {
            continue;
        }
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

/// Port `clean_image`: first truthy of `data-src`, `data-lazy-src`, `src`,
/// resolved against the page URL.
fn image_src(el: &ElementRef, base: &Url) -> Option<String> {
    for attr in ["data-src", "data-lazy-src", "src"] {
        if let Some(v) = el.value().attr(attr) {
            let v = v.trim();
            if !v.is_empty() {
                let joined = base
                    .join(v)
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| v.to_string());
                return Some(joined.replace('&', "&amp;").replace('"', "&quot;"));
            }
        }
    }
    None
}

/// Clean + extract the story text of `root` into `<p>…</p>` fragments.
pub fn extract_contents<'a>(root: &ElementRef<'a>, base: &Url) -> String {
    let nodes: Vec<NodeRef<'a, Node>> = root.children().collect();
    // The binder renders the chapter title itself; drop a leading heading so
    // sites that repeat it inside the content container don't duplicate it.
    // Whitespace text, comments and script/style/iframe junk before the
    // heading do not count as content.
    let mut start = 0;
    while start < nodes.len() {
        let skip = match nodes[start].value() {
            Node::Text(t) => t.text.trim().is_empty(),
            Node::Element(e) => matches!(e.name(), "script" | "style" | "iframe" | "ins" | "nav"),
            _ => true,
        };
        if !skip {
            break;
        }
        start += 1;
    }
    let rest = &nodes[start..];
    let rest = match rest.first().and_then(|n| n.value().as_element()) {
        Some(e) if is_heading(e.name()) => &rest[1..],
        _ => rest,
    };
    let mut body: Vec<String> = Vec::new();
    extract_paragraphs(rest, base, &mut body);
    let joined = body.join(" ");
    joined
        .split(SEP)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| format!("<p>{p}</p>"))
        .collect()
}

fn extract_paragraphs<'a>(nodes: &[NodeRef<'a, Node>], base: &Url, out: &mut Vec<String>) {
    for (i, child) in nodes.iter().enumerate() {
        match child.value() {
            Node::Text(t) => out.push(clean_text(&t.text)),
            Node::Element(_) => {
                let Some(el) = ElementRef::wrap(*child) else {
                    continue;
                };
                let name = el.value().name();
                if BAD_TAGS.contains(&name) {
                    continue;
                }
                if bad_css().is_some_and(|sel| sel.matches(&el)) {
                    continue;
                }
                if name == "img" {
                    if let Some(src) = image_src(&el, base) {
                        out.push(format!(r#"<img src="{src}"/>"#));
                    }
                    continue;
                }
                if name == "br" || name == "hr" {
                    // Port rule: drop a br/hr whose next sibling has the
                    // same name (duplicate-separator cleanup).
                    let dup = nodes
                        .get(i + 1)
                        .and_then(|n| n.value().as_element())
                        .map(|e| e.name() == name)
                        .unwrap_or(false);
                    if !dup {
                        out.push(SEP.to_string());
                    }
                    continue;
                }
                if name == "pre" {
                    out.push(format!("<pre>{}</pre>", el.inner_html()));
                    continue;
                }
                if name == "canvas" {
                    out.push(el.html());
                    continue;
                }
                let child_nodes: Vec<NodeRef<'a, Node>> = el.children().collect();
                let mut inner: Vec<String> = Vec::new();
                extract_paragraphs(&child_nodes, base, &mut inner);
                let content = inner.join(" ");
                let is_block = BLOCK_TAGS.contains(&name);
                let is_plain = PLAIN_TAGS.contains(&name);
                if is_block {
                    out.push(SEP.to_string());
                }
                for line in content.split(SEP) {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    // Inline tags survive as `<name>line</name>`; block and
                    // plain-text tags contribute their text only.
                    let line = if !(is_plain || is_block) {
                        format!("<{name}>{line}</{name}>")
                    } else {
                        line.to_string()
                    };
                    out.push(line);
                    out.push(SEP.to_string());
                }
                if !is_block && out.last().is_some_and(|s| s == SEP) {
                    out.pop();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_strips_invisible_and_escapes() {
        // zero-width space + soft hyphen are Cf; < > get escaped; trim.
        assert_eq!(clean_text("  a\u{200b}b\u{ad}c  "), "abc");
        assert_eq!(clean_text(" a <b> "), "a &lt;b&gt;");
        assert_eq!(clean_text("\u{200b}x\u{feff}"), "x");
    }

    #[test]
    fn extract_wraps_paragraphs_drops_junk_and_leading_heading() {
        let frag = scraper::Html::parse_fragment(
            r#"<div>
               <script>var boot();</script>
               <h4>Chapter 1: Title</h4>
               <p>One</p><p>Two<br>Three</p><script>bad()</script><div class="ads">AD</div><em>emph</em><br><br><p>Four</p>
             </div>"#,
        );
        let root = frag
            .select(&Selector::parse("div").unwrap())
            .next()
            .unwrap();
        let base = Url::parse("https://example.com/novel/x/chapter-1").unwrap();
        let out = extract_contents(&root, &base);
        assert!(out.contains("<p>One</p>"), "{out}");
        assert!(out.contains("<p>Two</p>"), "{out}");
        assert!(out.contains("<p>Three</p>"), "{out}");
        assert!(out.contains("<p>Four</p>"), "{out}");
        assert!(out.contains("<p><em>emph</em></p>"), "{out}");
        assert!(!out.contains("bad()"), "{out}");
        assert!(!out.contains("AD"), "{out}");
        assert!(
            !out.contains("Chapter 1: Title"),
            "leading heading leaked: {out}"
        );
        // order preserved
        let one = out.find("<p>One</p>").unwrap();
        let two = out.find("<p>Two</p>").unwrap();
        let four = out.find("<p>Four</p>").unwrap();
        assert!(one < two && two < four, "{out}");
    }

    #[test]
    fn duplicate_separators_collapse() {
        let frag = scraper::Html::parse_fragment("<div><p>A</p><br><br><br><p>B</p></div>");
        let root = frag
            .select(&Selector::parse("div").unwrap())
            .next()
            .unwrap();
        let base = Url::parse("https://example.com/x").unwrap();
        let out = extract_contents(&root, &base);
        assert_eq!(out, "<p>A</p><p>B</p>");
    }

    #[test]
    fn lazy_loaded_images_resolve_to_absolute() {
        let frag = scraper::Html::parse_fragment(
            r#"<div><img data-src="//cdn.example.com/a.jpg" data-lazy-src="ignored"><p>t</p></div>"#,
        );
        let root = frag
            .select(&Selector::parse("div").unwrap())
            .next()
            .unwrap();
        let base = Url::parse("https://example.com/novel/x/chapter-1").unwrap();
        let out = extract_contents(&root, &base);
        assert!(
            out.contains(r#"<img src="https://cdn.example.com/a.jpg"/>"#),
            "{out}"
        );
    }
}
