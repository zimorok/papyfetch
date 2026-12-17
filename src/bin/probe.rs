//! probe — source-site reachability checker built on papyfetch's real network
//! stack (`net::Fetcher`: reqwest + rustls + HTTP/2 + cookies + gzip/brotli +
//! retries + Cloudflare-challenge detection).
//!
//! Reads one URL per line from a file and prints TSV to stdout:
//!
//! ```text
//! url <TAB> status <TAB> http <TAB> challenge <TAB> final_url <TAB> sample
//! ```
//!
//! `status` is one of `online` / `redirect` / `offline`. `challenge` is `cf`
//! when the response (or a 403 body) looks like an anti-bot interstitial, else
//! `-`. `sample` is a plausible novel URL found on the page, else `-`.
//!
//! Usage: `cargo run --release --bin probe -- <urls-file> [concurrency]`

// The probe reuses the crate's `net`/`log` modules wholesale but only calls a
// subset, so the unused remainder is expected — silence dead-code lints.
#![allow(dead_code)]

#[path = "../cf.rs"]
mod cf;
#[path = "../log.rs"]
mod log;
#[path = "../net.rs"]
mod net;

use std::sync::Arc;

use anyhow::{Context, Result};
use net::Fetcher;
use regex::Regex;
use tokio::task::JoinSet;
use url::Url;

fn nav_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(about|contact|privacy|terms|cookie|login|register|sign-?up|search|faq|dmca|sitemap|/page/|categor|genre|archive|author|forum|help|policy|disclaimer|release|wiki|cdn-cgi|mailto|#|\.css|\.js|\.png|\.jpe?g|\.gif|\.svg|\.ico|\.webp)",
        )
        .unwrap()
    })
}

fn novel_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)/(novels?|books?|chapters?|series|reads?|titles?|volumes?)/").unwrap()
    })
}

fn href_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)<a\b[^>]*href\s*=\s*["']([^"']+)["']"#).unwrap())
}

/// Find a plausible sample novel URL inside `html`, resolved against `base`.
fn sample_novel(html: &str, base: &str) -> Option<String> {
    let base_url = Url::parse(base).ok()?;
    let netloc = base_url.host_str()?.to_string();
    let mut cands: Vec<String> = Vec::new();
    for cap in href_re().captures_iter(html) {
        let h = cap.get(1)?.as_str().trim();
        if h.is_empty() {
            continue;
        }
        let lower = h.to_ascii_lowercase();
        if lower.starts_with('#')
            || lower.starts_with("javascript:")
            || lower.starts_with("mailto:")
            || lower.starts_with("tel:")
            || lower.starts_with("data:")
        {
            continue;
        }
        if nav_re().is_match(h) {
            continue;
        }
        let Ok(abs) = base_url.join(h) else { continue };
        if abs.host_str() != Some(netloc.as_str()) {
            continue;
        }
        let path = abs.path();
        if path.is_empty() || path == "/" {
            continue;
        }
        cands.push(abs.to_string());
    }
    for c in &cands {
        if novel_re().is_match(c) {
            return Some(c.clone());
        }
    }
    for c in &cands {
        let Ok(u) = Url::parse(c) else { continue };
        if u.path_segments().map_or(0, |s| s.count()) >= 2 {
            return Some(c.clone());
        }
    }
    cands.into_iter().next()
}

/// Strip a trailing slash so redirect comparison is not fooled by it.
fn norm(u: &str) -> String {
    u.trim_end_matches('/').to_string()
}

/// Pull the first `[PF-NET-*]` code out of an error message (searches the whole
/// anyhow chain rendered with `{:#}`).
fn err_code(msg: &str) -> String {
    const TAG: &str = "[PF-NET-";
    if let Some(start) = msg.find(TAG) {
        let rest = &msg[start + TAG.len()..];
        if let Some(end) = rest.find(']') {
            return format!("PF-NET-{}", &rest[..end]);
        }
    }
    String::new()
}

/// Map a PF-NET code to an HTTP status code; `None` for transport-level faults.
fn code_http(code: &str) -> Option<u16> {
    match code {
        "PF-NET-403" | "PF-NET-403CF" => Some(403),
        "PF-NET-404" => Some(404),
        "PF-NET-410" => Some(410),
        "PF-NET-429" => Some(429),
        "PF-NET-5XX" => Some(500),
        "PF-NET-EMPTY" => Some(200),
        _ => None,
    }
}

fn san(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

struct Row {
    url: String,
    status: &'static str,
    http: Option<u16>,
    challenge: bool,
    final_url: String,
    sample: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args
        .first()
        .context("usage: probe <urls-file> [concurrency]")?;
    let concurrency: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50);

    let content = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
    let urls: Vec<String> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    eprintln!(
        "probe: {} URLs, concurrency {} (papyfetch net::Fetcher)",
        urls.len(),
        concurrency
    );

    let fetcher =
        Arc::new(Fetcher::new(0.0, concurrency, None, None, None).context("build fetcher")?);

    let total = urls.len();
    let mut set: JoinSet<Row> = JoinSet::new();
    for url in urls {
        let f = Arc::clone(&fetcher);
        set.spawn(async move {
            let (status, http, challenge, final_url, sample) = match f.fetch(&url).await {
                Ok(page) => {
                    let redirected = norm(&page.url) != norm(&url);
                    let st = if redirected { "redirect" } else { "online" };
                    let challenge = net::looks_like_challenge(&page.html);
                    (
                        st,
                        Some(200u16),
                        challenge,
                        page.url.clone(),
                        sample_novel(&page.html, &page.url),
                    )
                }
                Err(e) => {
                    let code = err_code(&format!("{e:#}"));
                    let challenge = code == "PF-NET-403CF";
                    ("offline", code_http(&code), challenge, String::new(), None)
                }
            };
            Row {
                url,
                status,
                http,
                challenge,
                final_url,
                sample,
            }
        });
    }

    println!("url\tstatus\thttp\tchallenge\tfinal_url\tsample");
    let mut n = 0usize;
    while let Some(row) = set.join_next().await {
        let row = row.context("probe task panicked")?;
        let http = row
            .http
            .map(|h| h.to_string())
            .unwrap_or_else(|| "-".into());
        let challenge = if row.challenge { "cf" } else { "-" };
        let sample = row.sample.unwrap_or_else(|| "-".into());
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            san(&row.url),
            row.status,
            http,
            challenge,
            san(&row.final_url),
            san(&sample)
        );
        n += 1;
        if n.is_multiple_of(50) {
            eprintln!("probe: {n}/{total}");
        }
    }
    eprintln!("probe: done ({n} rows)");
    Ok(())
}
