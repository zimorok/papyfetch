//! Chapter-list detection: family selector -> generic link scoring, plus
//! pagination (declared `data-total-page` loop, then `rel=next` / Next-text
//! chains), chapter-number extraction and ordering.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use anyhow::Result;
use regex::Regex;
use scraper::{Html, Selector};
use url::Url;

use crate::log;
use crate::model::Chapter;
use crate::net::{Fetcher, Page};
use crate::site::{self, Family};

/// Collect the full chapter list, following pagination.
pub async fn collect_chapters(
    fetcher: &Fetcher,
    page: &Page,
    family: Option<&Family>,
    max_pages: usize,
) -> Result<Vec<Chapter>> {
    let base = Url::parse(&page.url)?;
    // Parse the landing page and pull out everything we need in one synchronous
    // block. The scraper::Html document is !Send (tendril stores a Cell), so
    // scoping it here drops it before the pagination awaits below — keeping
    // collect_chapters' future Send so the GUI server can spawn the run.
    let (mut chapters, declared, mut next, mut seen) = {
        let html0 = Html::parse_document(&page.html);
        let chapters = extract_chapters(&html0, &base, family);
        let declared = declared_pages(&html0);
        let seen: HashSet<String> = chapters.iter().map(|c| c.url.clone()).collect();
        let next = find_next_page(&html0, &base, &seen);
        (chapters, declared, next, seen)
    };
    eprintln!("  chapter list page 1: {} chapters", chapters.len());

    // Strategy A: declared pagination (data-current-page / data-total-page).
    if let Some((cur, total)) = declared
        && total > cur
    {
        eprintln!("  pagination: {total} declared pages");
        let mut fetched = cur;
        let mut stagnant = 0;
        let mut stalled = false;
        let mut list_fail = false;
        while fetched < total && (max_pages == 0 || fetched - cur < max_pages) {
            fetched += 1;
            let next = page_url(&base, fetched);
            let p = match fetcher.fetch(&next).await {
                Ok(p) => p,
                Err(e) => {
                    list_fail = true;
                    if let Some(l) = log::global() {
                        l.warn(
                            "PF-SITE-LISTPAGE",
                            &format!("list page {fetched}/{total} failed: {e}"),
                        );
                    }
                    eprintln!("  warn: list page {fetched} failed: {e}");
                    break;
                }
            };
            let h = Html::parse_document(&p.html);
            let found = extract_chapters(&h, &Url::parse(&p.url)?, family);
            let before = chapters.len();
            for c in found {
                if seen.insert(c.url.clone()) {
                    chapters.push(c);
                }
            }
            let added = chapters.len() - before;
            eprintln!(
                "  chapter list page {fetched}/{total}: +{added} (total {})",
                chapters.len()
            );
            if added == 0 {
                stagnant += 1;
                if stagnant >= 2 {
                    stalled = true;
                    if let Some(l) = log::global() {
                        l.warn(
                            "PF-SITE-PAGESTALL",
                            &format!(
                                "declared {total} pages but only {fetched} produced new chapters"
                            ),
                        );
                    }
                    break;
                }
            } else {
                stagnant = 0;
            }
        }
        // Stopped short of the declared total without a fetch error or a
        // stall: --max-pages cut the run short (recorded for diagnosis).
        if !stalled
            && !list_fail
            && fetched < total
            && let Some(l) = log::global()
        {
            l.warn(
                "PF-SITE-MAXPAGES",
                &format!("stopped at {fetched}/{total} pages (--max-pages {max_pages})"),
            );
        }
        order_chapters(&mut chapters);
        return Ok(chapters);
    }

    // Strategy B: rel=next / Next-text link chain. The first "next" link was
    // already resolved from the landing page in the block above.
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(page.url.clone());
    let mut pages = 1usize;
    while let Some(nurl) = next {
        if pages >= max_pages || !visited.insert(nurl.clone()) {
            break;
        }
        let p = match fetcher.fetch(&nurl).await {
            Ok(p) => p,
            Err(e) => {
                if let Some(l) = log::global() {
                    l.warn("PF-SITE-LISTPAGE", &format!("list page {nurl} failed: {e}"));
                }
                eprintln!("  warn: list page failed: {e}");
                break;
            }
        };
        let h = Html::parse_document(&p.html);
        let burl = Url::parse(&p.url)?;
        let found = extract_chapters(&h, &burl, family);
        let before = chapters.len();
        for c in found {
            if seen.insert(c.url.clone()) {
                chapters.push(c);
            }
        }
        eprintln!(
            "  chapter list page {}: +{} (total {})",
            pages + 1,
            chapters.len() - before,
            chapters.len()
        );
        if chapters.len() == before {
            break;
        }
        next = find_next_page(&h, &burl, &seen);
        pages += 1;
    }
    order_chapters(&mut chapters);
    Ok(chapters)
}

/// `base` with its `page` query param set to `page` (other params kept).
fn page_url(base: &Url, page: usize) -> String {
    let mut u = base.clone();
    let keep: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| k != "page")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    u.query_pairs_mut().clear();
    for (k, v) in keep {
        u.query_pairs_mut().append_pair(&k, &v);
    }
    u.query_pairs_mut().append_pair("page", &page.to_string());
    u.to_string()
}

/// `(data-current-page, data-total-page)` from any element declaring both.
fn declared_pages(html: &Html) -> Option<(usize, usize)> {
    let sel = Selector::parse("[data-total-page][data-current-page]").ok()?;
    let el = html.select(&sel).next()?;
    let cur: usize = el.value().attr("data-current-page")?.parse().ok()?;
    let total: usize = el.value().attr("data-total-page")?.parse().ok()?;
    if total > 0 { Some((cur, total)) } else { None }
}

fn find_next_page(html: &Html, base: &Url, chapters: &HashSet<String>) -> Option<String> {
    // 1. rel=next
    if let Ok(sel) = Selector::parse(r#"a[rel~="next"]"#)
        && let Some(el) = html.select(&sel).next()
        && let Some(u) = site::resolve_url(base, el.value().attr("href")?)
        && !chapters.contains(&u)
    {
        return Some(u);
    }
    // 2. page-pattern links, or a bare "next" text link, that are not known
    //    chapter URLs already.
    let re = page_link_re();
    let sel = Selector::parse("a[href]").ok()?;
    for el in html.select(&sel) {
        let Some(u) = site::resolve_url(base, el.value().attr("href").unwrap_or("")) else {
            continue;
        };
        if chapters.contains(&u) {
            continue;
        }
        let text: String = el.text().collect();
        let text = text.trim().to_lowercase();
        if re.is_match(&u) || matches!(text.as_str(), "next" | "next page" | "next »" | "»") {
            return Some(u);
        }
    }
    None
}

fn page_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)([?&](?:page|p)=\d+|/page/\d+|/\d+\.html?$)").unwrap())
}

/// Family selector first; generic link scoring when it yields < 3 chapters.
pub fn extract_chapters(html: &Html, base: &Url, family: Option<&Family>) -> Vec<Chapter> {
    let mut chapters = family
        .and_then(|f| f.chapter_list)
        .and_then(|sel| select_links(html, sel, base))
        .unwrap_or_default();
    if chapters.len() < 3 {
        let generic = generic_scan(html, base);
        if generic.len() > chapters.len() {
            if family.is_some()
                && let Some(l) = log::global()
            {
                l.warn(
                    "PF-SITE-FALLBACK",
                    &format!(
                        "family selector found {} chapters; generic scan found {}",
                        chapters.len(),
                        generic.len()
                    ),
                );
            }
            chapters = generic;
        }
    }
    // A `/pdf/` download stub duplicates its reading-page twin (the TS-LN
    // theme lists both per chapter); drop the stub when the twin is also a
    // candidate so the chapter count is not doubled.
    let norm: HashSet<String> = chapters
        .iter()
        .map(|c| c.url.as_str().trim_end_matches('/').to_string())
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for mut c in chapters {
        let bare = c.url.as_str().trim_end_matches('/');
        if bare.ends_with("/pdf") && norm.contains(bare.strip_suffix("/pdf").unwrap_or(bare)) {
            continue;
        }
        if !seen.insert(c.url.clone()) {
            continue;
        }
        let t = site::normalize_ws(&c.title);
        c.title = if t.is_empty() {
            title_from_url(&c.url)
        } else {
            t
        };
        c.number = chapter_number(&c.title, &c.url);
        out.push(c);
    }
    out
}

/// Collect `a[href]` (and `option[value]`, for select-based lists) in
/// document order.
fn select_links(html: &Html, sel: &str, base: &Url) -> Option<Vec<Chapter>> {
    let selector = Selector::parse(sel).ok()?;
    let inner_a = Selector::parse("a[href]").ok()?;
    let mut out = Vec::new();
    for el in html.select(&selector) {
        let name = el.value().name();
        let (href, text): (String, String) = if name == "a" || name == "option" {
            (
                el.value()
                    .attr("href")
                    .or_else(|| el.value().attr("value"))
                    .unwrap_or("")
                    .to_string(),
                el.text().collect(),
            )
        } else if let Some(a) = el.select(&inner_a).next() {
            (
                a.value().attr("href").unwrap_or("").to_string(),
                a.text().collect(),
            )
        } else {
            continue;
        };
        let Some(url) = site::resolve_url(base, &href) else {
            continue;
        };
        out.push(Chapter {
            title: text,
            url,
            number: None,
            volume: None,
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Generic fallback: score every link for chapter-likeness, then keep the
/// largest group of scored links sharing a URL path prefix.
fn generic_scan(html: &Html, base: &Url) -> Vec<Chapter> {
    let re_text = chapter_text_re();
    let re_url = chapter_url_re();
    let Ok(sel) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut scored: Vec<(i32, usize, Chapter)> = Vec::new();
    let mut order = 0usize;
    for el in html.select(&sel) {
        order += 1;
        let Some(url) = site::resolve_url(base, el.value().attr("href").unwrap_or("")) else {
            continue;
        };
        let text: String = el.text().collect();
        let tl = text.to_lowercase();
        let mut score = 0;
        if re_text.is_match(&tl) {
            score += 3;
            if tl.chars().any(|c| c.is_ascii_digit()) {
                score += 1;
            }
        }
        if re_url.is_match(&url) {
            score += 2;
        }
        if score >= 2 {
            scored.push((
                score,
                order,
                Chapter {
                    title: text,
                    url,
                    number: None,
                    volume: None,
                },
            ));
        }
    }
    let mut groups: BTreeMap<String, Vec<(i32, usize, Chapter)>> = BTreeMap::new();
    for item in scored.iter().cloned() {
        groups
            .entry(prefix_key(&item.2.url))
            .or_default()
            .push(item);
    }
    let best = groups
        .values()
        .max_by_key(|g| g.len())
        .cloned()
        .unwrap_or_default();
    let chosen = if best.len() >= 3 {
        best
    } else {
        let mut all = scored;
        all.sort_by_key(|(_, order, _)| *order);
        all
    };
    chosen.into_iter().map(|(_, _, c)| c).collect()
}

fn prefix_key(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => u
            .path_segments()
            .map(|segs| segs.take(3).collect::<Vec<_>>().join("/"))
            .unwrap_or_default(),
        Err(_) => url.to_string(),
    }
}

fn chapter_text_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(chapter|chap\b|ch\.|chương|\bch\b|章|回|episode|\bep\b|part\b|bab\b|program\b|kei\b|kapitel|cap[ií]tulo|chapitre|篇)",
        )
        .unwrap()
    })
}

fn chapter_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(chapter|chap|chuong|program|episode|part|kei|kapitel|cap[ií]tulo|read|ch)[-/_.]?\d+|\d{2,}\.s?html?$",
        )
        .unwrap()
    })
}

fn cjk_number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"第\s*(\d+(?:\.\d+)?)\s*[章回话篇]").unwrap())
}

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:chapter|chap|ch\.|chương|episode|ep|part|bab|program|kei|kapitel|cap[ií]tulo|chapitre)\s*[:#.\-]?\s*(\d+(?:\.\d+)?)",
        )
        .unwrap()
    })
}

fn url_number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:chapter|chap|chuong|program|episode|part|kei|kapitel|cap[ií]tulo|read|ch)[-/_.]?(\d+(?:\.\d+)?)(?:\D|$)",
        )
        .unwrap()
    })
}

fn bare_number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|/)(\d+(?:\.\d+)?)(?:\.s?html?)?(?:/|$|\?|#)").unwrap())
}

fn parse_cap(c: Option<regex::Captures<'_>>, idx: usize) -> Option<f64> {
    c?.get(idx)?.as_str().parse::<f64>().ok()
}

/// Best-effort chapter number from the CJK title form, the keyword title
/// form, the URL, or a bare trailing path number — in that order.
pub fn chapter_number(title: &str, url: &str) -> Option<f64> {
    parse_cap(cjk_number_re().captures(title), 1)
        .or_else(|| parse_cap(number_re().captures(title), 1))
        .or_else(|| parse_cap(url_number_re().captures(url), 1))
        .or_else(|| parse_cap(bare_number_re().captures(url), 1))
}

/// If >=70% of chapters carry numbers and they run strictly descending, the
/// site lists newest-first: flip. Otherwise trust document order.
fn order_chapters(chapters: &mut [Chapter]) {
    let nums: Vec<f64> = chapters.iter().filter_map(|c| c.number).collect();
    if nums.len() * 10 < chapters.len() * 7 {
        return;
    }
    let descending = nums.windows(2).all(|w| w[0] > w[1]);
    let ascending = nums.windows(2).all(|w| w[0] < w[1]);
    if descending && !ascending {
        chapters.reverse();
    }
}

fn title_from_url(url: &str) -> String {
    let last = url.rsplit(['/', '?', '#']).next().unwrap_or(url);
    let t = site::normalize_ws(&last.replace(['-', '_'], " "));
    if t.is_empty() {
        "Chapter".to_string()
    } else {
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_from_real_site_data() {
        // Verbatim data from freewebnovel.com (Becoming a Russian Oligarch…).
        assert_eq!(
            chapter_number(
                "Chapter 1 Turning off the Lights and Eating Noodles_1",
                "https://freewebnovel.com/novel/becoming-a-russian-oligarch-after-rebirth/chapter-1"
            ),
            Some(1.0)
        );
        assert_eq!(
            chapter_number(
                "Chapter 1496: Side Story: The Last Tsar_3",
                "https://freewebnovel.com/novel/becoming-a-russian-oligarch-after-rebirth/chapter-1496"
            ),
            Some(1496.0)
        );
        assert_eq!(
            chapter_number("第12章 回归", "https://x/novel/s/chapter-12"),
            Some(12.0)
        );
        assert_eq!(
            chapter_number("No number here", "https://x/novel/s/1234.html"),
            Some(1234.0)
        );
    }

    #[test]
    fn page_url_sets_page_param() {
        let u = Url::parse("https://x/novel/s?page=3").unwrap();
        assert_eq!(page_url(&u, 7), "https://x/novel/s?page=7");
        let u2 = Url::parse("https://x/novel/s").unwrap();
        assert_eq!(page_url(&u2, 2), "https://x/novel/s?page=2");
        let u3 = Url::parse("https://x/novel/s?a=1").unwrap();
        assert_eq!(page_url(&u3, 4), "https://x/novel/s?a=1&page=4");
    }

    #[test]
    fn descending_lists_get_flipped() {
        let mk = |n: &str| Chapter {
            title: n.to_string(),
            url: format!("https://x/{n}"),
            number: n.parse().ok(),
            volume: None,
        };
        let mut v = vec![mk("3"), mk("2"), mk("1")];
        order_chapters(&mut v);
        assert_eq!(
            v.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(),
            ["1", "2", "3"]
        );
    }

    #[test]
    fn extract_from_family_selector() {
        let html = Html::parse_document(
            r#"<html><body><ul id="idData">
               <li><a href="/novel/s/chapter-1" class="con">Chapter 1 One</a></li>
               <li><a href="/novel/s/chapter-2" class="con">Chapter 2 Two</a></li>
               <li><a href="/novel/s/chapter-3" class="con">Chapter 3 Three</a></li>
               </ul></body></html>"#,
        );
        let base = Url::parse("https://example.com/novel/s").unwrap();
        let fam = crate::site::FAMILIES
            .iter()
            .find(|f| f.name == "freewebnovel")
            .unwrap();
        let chapters = extract_chapters(&html, &base, Some(fam));
        assert_eq!(chapters.len(), 3);
        assert_eq!(chapters[0].url, "https://example.com/novel/s/chapter-1");
        assert_eq!(chapters[0].title, "Chapter 1 One");
        assert_eq!(chapters[0].number, Some(1.0));
    }

    #[test]
    fn eplister_pdf_download_links_are_not_chapters() {
        // TS-LN theme structure: each <li> holds the chapter link (direct
        // child) plus a /pdf/ download stub nested in div/epl-pdf. The family
        // selector must take only the direct-child links.
        let html = Html::parse_document(
            r#"<html><body><div class="eplister"><ul>
               <li data-id="1"><a href="/s/capitulo-1/"><div class="epl-num">Vol. 1 Cap. 1</div><div class="epl-title">One</div></a>
               <div class="epl-pdf"><a href="/s/capitulo-1/pdf/" class="dlpdf"><i class="fas"></i></a></div></li>
               <li data-id="2"><a href="/s/capitulo-2/"><div class="epl-num">Vol. 1 Cap. 2</div><div class="epl-title">Two</div></a>
               <div class="epl-pdf"><a href="/s/capitulo-2/pdf/" class="dlpdf"><i class="fas"></i></a></div></li>
               <li data-id="3"><a href="/s/capitulo-3/"><div class="epl-num">Vol. 1 Cap. 3</div><div class="epl-title">Three</div></a>
               <div class="epl-pdf"><a href="/s/capitulo-3/pdf/" class="dlpdf"><i class="fas"></i></a></div></li>
               </ul></div></body></html>"#,
        );
        let base = Url::parse("https://example.com/s").unwrap();
        let fam = crate::site::FAMILIES
            .iter()
            .find(|f| f.name == "mangastream")
            .unwrap();
        let chapters = extract_chapters(&html, &base, Some(fam));
        assert_eq!(chapters.len(), 3, "pdf stubs must not double the list");
        assert!(chapters.iter().all(|c| !c.url.ends_with("/pdf/")));
        assert_eq!(chapters[0].url, "https://example.com/s/capitulo-1/");
    }

    #[test]
    fn generic_scan_drops_pdf_stubs_with_a_reading_twin() {
        let html = Html::parse_document(
            r#"<html><body><ul>
               <li><a href="/s/chapter-1">Chapter 1 One</a> <a href="/s/chapter-1/pdf/"><i></i></a></li>
               <li><a href="/s/chapter-2">Chapter 2 Two</a> <a href="/s/chapter-2/pdf/"><i></i></a></li>
               <li><a href="/s/chapter-3">Chapter 3 Three</a> <a href="/s/chapter-3/pdf/"><i></i></a></li>
               </ul></body></html>"#,
        );
        let base = Url::parse("https://example.com/s").unwrap();
        let chapters = extract_chapters(&html, &base, None);
        assert_eq!(chapters.len(), 3);
        assert!(chapters.iter().all(|c| !c.url.ends_with("/pdf/")));
    }
}
