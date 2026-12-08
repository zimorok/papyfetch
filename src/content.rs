//! Chapter-body container detection: family selector -> common selectors ->
//! density scoring. No per-site code beyond the family presets.

use std::sync::OnceLock;

use regex::Regex;
use scraper::{ElementRef, Html, Selector};

use crate::site::Family;

/// Generic content-container selectors, tried in order (most specific first).
const COMMON: &[&str] = &[
    "#article",
    ".chapter-content",
    "#chapter-content",
    ".chapter-inner",
    ".reading-content",
    "#chr-content",
    ".entry-content",
    ".post-content",
    ".content-inner",
    ".show-chapter",
    ".m-read",
    "article",
    "#content",
    ".content",
    "main",
];

pub fn find_body<'a>(html: &'a Html, family: Option<&Family>) -> Option<ElementRef<'a>> {
    if let Some(sel) = family.and_then(|f| f.body)
        && let Some(el) = first_with_text(html, sel, 60)
    {
        return Some(el);
    }
    for sel in COMMON {
        if let Some(el) = first_with_text(html, sel, 200) {
            return Some(el);
        }
    }
    density_scan(html)
}

fn first_with_text<'a>(html: &'a Html, sel: &str, min_chars: usize) -> Option<ElementRef<'a>> {
    let selector = Selector::parse(sel).ok()?;
    html.select(&selector)
        .find(|el| el.text().collect::<String>().chars().count() >= min_chars)
}

/// Last resort: rank candidate containers by text mass minus link text,
/// penalising boilerplate classes, and prefer the tightest block holding most
/// of the best score.
fn density_scan<'a>(html: &'a Html) -> Option<ElementRef<'a>> {
    let penalty = penalty_re();
    let cand_sel = Selector::parse("div, article, section, main, td").ok()?;
    let a_sel = Selector::parse("a").ok()?;
    let mut cands: Vec<(usize, usize, ElementRef)> = Vec::new();
    for el in html.select(&cand_sel) {
        let sig = format!(
            " {} {}",
            el.value().attr("class").unwrap_or(""),
            el.value().attr("id").unwrap_or("")
        )
        .to_lowercase();
        if penalty.is_match(&sig) {
            continue;
        }
        let text_len = el.text().collect::<String>().chars().count();
        if text_len < 200 {
            continue;
        }
        let link_len: usize = el
            .select(&a_sel)
            .map(|a| a.text().collect::<String>().chars().count())
            .sum();
        let score = text_len.saturating_sub(link_len);
        if score < 200 {
            continue;
        }
        cands.push((score, depth_of(&el), el));
    }
    if cands.is_empty() {
        return None;
    }
    // Best score wins; ties prefer the deeper (more specific) container.
    cands.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let (best_score, _, best) = cands[0];
    // An outer container usually wraps nav/sidebar text the real content
    // block lacks; prefer a tighter descendant holding >=85% of the score.
    for (score, _, el) in cands.iter().skip(1) {
        if score * 20 >= best_score * 17 && is_descendant_of(el, &best) {
            return Some(*el);
        }
    }
    Some(best)
}

fn penalty_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(comment|nav|footer|header|sidebar|related|recommend|vote|report|share|social|\bads?\b|banner|menu|breadcrumb|pagination|reader-settings|toolbar)",
        )
        .unwrap()
    })
}

fn depth_of(el: &ElementRef) -> usize {
    let mut d = 0usize;
    let mut cur = el.parent();
    while let Some(p) = cur {
        d += 1;
        cur = p.parent();
    }
    d
}

fn is_descendant_of(el: &ElementRef, other: &ElementRef) -> bool {
    let mut cur = el.parent();
    while let Some(p) = cur {
        if p == **other {
            return true;
        }
        cur = p.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_selector_wins() {
        let html = Html::parse_document(
            r#"<html><body>
               <div class="m-read"><div id="article"><p>Story text one that is comfortably longer than the sixty character family threshold.</p><p>Story text two with even more filler words in it.</p></div></div>
               </body></html>"#,
        );
        let fam = crate::site::FAMILIES
            .iter()
            .find(|f| f.name == "freewebnovel")
            .unwrap();
        let el = find_body(&html, Some(fam)).unwrap();
        assert_eq!(el.value().id(), Some("article"));
    }

    #[test]
    fn density_scan_picks_content_not_chrome() {
        let paras = (0..30)
            .map(|i| {
                format!("<p>Paragraph number {i} with a reasonable amount of story text in it.</p>")
            })
            .collect::<String>();
        let html = Html::parse_document(&format!(
            r#"<html><body>
               <div id="wrapper">
                 <div class="nav-menu"><a href="/x">Home</a><a href="/y">Library</a></div>
                 <div class="chapter-box">{paras}
                   <div class="comments"><p>A comment.</p></div>
                 </div>
                 <div class="footer">site footer text here</div>
               </div>
               </body></html>"#
        ));
        let el = find_body(&html, None).unwrap();
        let text = el.text().collect::<String>();
        assert!(
            text.contains("Paragraph number 29"),
            "picked: {:?}",
            &el.html()[..el.html().len().min(120)]
        );
        assert!(!text.contains("site footer"), "footer leaked into body");
    }
}
