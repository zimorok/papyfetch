//! HTTP fetch + charset decode.
//!
//! Same observable logic as the port's `scraper-rs`:
//!   1. caller-supplied encoding (trusted),
//!   2. HTTP `Content-Type` charset (validated),
//!   3. `<meta charset>` sniff of the first 4 KiB,
//!   4. chardetng statistical detection (the port stops at UTF-8 here; many
//!      novel sites serve GBK/Shift-JIS/EUC-KR with no declared charset, so
//!      this is the one place the new tool is strictly better),
//!   5. UTF-8 fallback.
//!
//! Fully async (single `#[tokio::main]`), so the port's sync-bridge
//! (`http_rt()` + `block_on` on a dedicated OS thread) is gone. Cookies come
//! from reqwest's built-in jar (`cookie_store(true)`), not a separate crate.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::Encoding;
use regex::Regex;
use reqwest::header::{ACCEPT, COOKIE, HeaderMap, USER_AGENT};
use reqwest::{Client, redirect};
use tokio::sync::{Mutex, Semaphore};
use url::Url;

use crate::cf;
use crate::log;

pub const SNIFF_BYTES: usize = 4096;

/// Fallback User-Agent used when the user has not configured one in settings.
const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:145.0) Gecko/20100101 Firefox/145.0";
const ACCEPT_VALUE: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8";

fn meta_charset() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)<meta[^>]+charset\s*=\s*["']?\s*([a-z0-9_\-:.+]+)"#).unwrap()
    })
}

/// Resolve a charset label to an encoding, or `None` when unknown/empty.
pub fn usable_charset(name: Option<&str>) -> Option<&'static Encoding> {
    let name = name?.trim();
    if name.is_empty() {
        return None;
    }
    Encoding::for_label(name.as_bytes())
}

/// Extract the `charset` parameter of a `Content-Type` header value.
pub fn charset_from_content_type(content_type: Option<&str>) -> Option<String> {
    let ct = content_type?;
    for part in ct.split(';').skip(1) {
        let part = part.trim();
        let (key, value) = part.split_once('=')?;
        if key.trim().eq_ignore_ascii_case("charset") {
            let value = value.trim().trim_matches('"').trim_matches('\'').trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Sniff a `<meta charset>` from the first [`SNIFF_BYTES`] bytes.
pub fn sniff_charset(data: &[u8]) -> Option<&'static Encoding> {
    let head = &data[..data.len().min(SNIFF_BYTES)];
    let text = String::from_utf8_lossy(head);
    let label = meta_charset().captures(&text)?.get(1)?.as_str();
    usable_charset(Some(label))
}

/// Statistical detection via chardetng. `tld` must be lower-case ASCII with no
/// dots (chardetng asserts otherwise); `None` is always safe.
fn detect_charset(data: &[u8], tld: Option<&str>) -> Option<&'static Encoding> {
    let tld_bytes: Option<Vec<u8>> = tld.map(|s| s.to_ascii_lowercase().into_bytes());
    let tld_slice = tld_bytes.as_deref();
    let mut det = EncodingDetector::new(Iso2022JpDetection::Deny);
    det.feed(data, true);
    // Utf8Detection::Allow: chardetng may return UTF-8, which is the correct
    // answer whenever the bytes are valid UTF-8.
    let enc = det.guess(tld_slice, Utf8Detection::Allow);
    Some(enc)
}

/// Decode bytes with the full precedence chain. Returns `(text, encoding_name)`.
pub fn decode(
    data: &[u8],
    caller: Option<&str>,
    header: Option<&str>,
    tld: Option<&str>,
) -> (String, &'static str) {
    let declared = usable_charset(caller).or_else(|| usable_charset(header));
    let sniffed = sniff_charset(data);
    let encoding = match declared.or(sniffed) {
        Some(e) => e,
        // No declaration: trust the bytes only if they are valid UTF-8,
        // otherwise run chardetng.
        None => {
            if std::str::from_utf8(data).is_ok() {
                encoding_rs::UTF_8
            } else {
                detect_charset(data, tld).unwrap_or(encoding_rs::UTF_8)
            }
        }
    };

    // Match the port: keep a leading BOM as U+FEFF (only "utf-8-sig" strips
    // it), and prefer the without-replacement decoder; fall back to replacing
    // malformed sequences when the bytes are not valid in the chosen encoding.
    if let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(data) {
        return (text.into_owned(), encoding.name());
    }
    (
        encoding.decode_without_bom_handling(data).0.into_owned(),
        encoding.name(),
    )
}

/// Per-origin request pacing + a global concurrency cap.
#[derive(Clone)]
pub struct Pacer {
    intervals: Arc<Mutex<HashMap<String, Instant>>>,
    min_interval: Duration,
    permits: Arc<Semaphore>,
}

impl Pacer {
    pub fn new(rate_per_sec: f64, concurrency: usize) -> Self {
        let min_interval = if rate_per_sec > 0.0 {
            Duration::from_secs_f64(1.0 / rate_per_sec)
        } else {
            Duration::ZERO
        };
        Self {
            intervals: Arc::new(Mutex::new(HashMap::new())),
            min_interval,
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
        }
    }

    async fn acquire(&self) -> tokio::sync::OwnedSemaphorePermit {
        // Clone the Arc so the permit outlives this call's borrow.
        self.permits
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore closed")
    }

    /// Wait until at least `min_interval` has elapsed since the last request to
    /// `origin`.
    async fn pace(&self, origin: &str) {
        if self.min_interval.is_zero() {
            return;
        }
        let mut map = self.intervals.lock().await;
        let now = Instant::now();
        if let Some(last) = map.get(origin) {
            let elapsed = now.duration_since(*last);
            if elapsed < self.min_interval {
                let sleep_for = self.min_interval - elapsed;
                drop(map);
                tokio::time::sleep(sleep_for).await;
                *self
                    .intervals
                    .lock()
                    .await
                    .entry(origin.to_string())
                    .or_insert_with(Instant::now) = Instant::now();
                return;
            }
        }
        map.insert(origin.to_string(), now);
    }
}

/// A configured HTTP fetcher: cookies on, gzip/brotli/deflate on, capped
/// concurrency, per-origin pacing, retries with backoff, and an optional
/// Cloudflare solver sidecar.
pub struct Fetcher {
    client: Client,
    pacer: Pacer,
    encoding: Option<String>,
    max_retries: u32,
    /// Effective User-Agent (from settings, else the built-in default).
    user_agent: String,
    /// Flaresolverr endpoint; `None` disables Cloudflare solving.
    solver_url: Option<String>,
    /// `maxTimeout` forwarded to the solver, in milliseconds.
    solver_timeout_ms: u64,
    /// Per-origin Cloudflare clearances harvested from solved challenges.
    cf: Arc<Mutex<HashMap<String, CfClearance>>>,
}

/// A stored Cloudflare clearance for one origin: the solver's cookies as a
/// `Cookie` header value, plus a dedicated cookieless client bound to the
/// solver's User-Agent. Cloudflare ties `cf_clearance` to IP *and* User-Agent,
/// so both must be reused together on subsequent requests to the origin.
#[derive(Clone)]
struct CfClearance {
    cookie_header: String,
    client: Client,
}

/// A fetched page: decoded HTML + the final URL after redirects.
pub struct Page {
    pub html: String,
    pub url: String,
    pub encoding: &'static str,
}

impl Fetcher {
    pub fn new(
        rate_per_sec: f64,
        concurrency: usize,
        encoding: Option<String>,
        user_agent: Option<String>,
        solver_url: Option<String>,
    ) -> Result<Self> {
        // A user-supplied UA wins; fall back to the built-in default. A UA that
        // is not a valid header value is rejected in favour of the default.
        let ua = user_agent
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());
        let ua = if reqwest::header::HeaderValue::from_str(&ua).is_ok() {
            ua
        } else {
            DEFAULT_USER_AGENT.to_string()
        };

        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, ua.parse().unwrap());
        headers.insert(ACCEPT, ACCEPT_VALUE.parse().unwrap());

        let client = Client::builder()
            .default_headers(headers)
            .cookie_store(true)
            .gzip(true)
            .brotli(true)
            .deflate(true)
            .http2_adaptive_window(true)
            .redirect(redirect::Policy::limited(10))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .user_agent(&ua)
            .build()
            .context("build http client")?;

        Ok(Self {
            client,
            pacer: Pacer::new(rate_per_sec, concurrency),
            encoding,
            max_retries: 3,
            user_agent: ua,
            solver_url,
            solver_timeout_ms: 60_000,
            cf: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn origin_of(url: &Url) -> String {
        format!("{}://{}", url.scheme(), url.host_str().unwrap_or("unknown"))
    }

    /// The client + clearance cookie header to use for `origin`. A CF-solved
    /// origin uses its dedicated cookieless client (bound to the solver's UA)
    /// plus the stored cookies; every other origin uses the shared client.
    async fn client_for(&self, origin: &str) -> (Client, Option<String>) {
        let guard = self.cf.lock().await;
        if let Some(c) = guard.get(origin) {
            return (c.client.clone(), Some(c.cookie_header.clone()));
        }
        drop(guard);
        (self.client.clone(), None)
    }

    /// A Cloudflare challenge was hit. With a solver configured, clear it via
    /// the sidecar and remember the clearance for this origin; without one,
    /// abort with the message that names the protected URL.
    async fn solve_or_abort(&self, url: &str, parsed: &Url) -> Result<Page> {
        let Some(solver_url) = self.solver_url.clone() else {
            return Err(anyhow!(
                "[PF-NET-403CF] Cloudflare protection detected on {url}"
            ));
        };
        if let Some(l) = log::global() {
            l.request(url, "Cloudflare challenge — solving via sidecar");
        }
        let solved = cf::solve(&solver_url, url, self.solver_timeout_ms).await?;
        let origin = Self::origin_of(parsed);
        // Cloudflare binds the clearance to the solver's User-Agent, so the
        // reuse client carries that exact UA and no cookie jar (the clearance
        // cookies are sent explicitly instead of being managed by the jar).
        let cf_ua = if solved.user_agent.is_empty() {
            self.user_agent.clone()
        } else {
            solved.user_agent.clone()
        };
        let cf_client = Client::builder()
            .user_agent(&cf_ua)
            .cookie_store(false)
            .gzip(true)
            .brotli(true)
            .deflate(true)
            .http2_adaptive_window(true)
            .redirect(redirect::Policy::limited(10))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .build()
            .context("[PF-CF] build clearance client")?;
        self.cf.lock().await.insert(
            origin,
            CfClearance {
                cookie_header: solved.cookie_header,
                client: cf_client,
            },
        );
        if let Some(l) = log::global() {
            l.request(
                url,
                &format!(
                    "challenge solved ({} bytes, HTTP {})",
                    solved.html.len(),
                    solved.status
                ),
            );
        }
        Ok(Page {
            html: solved.html,
            url: solved.final_url,
            encoding: "UTF-8",
        })
    }

    /// Fetch + decode a URL into a [`Page`], with retries and pacing.
    pub async fn fetch(&self, url: &str) -> Result<Page> {
        let parsed = Url::parse(url).context("[PF-USE-URL] parse url")?;
        let origin = Self::origin_of(&parsed);
        let tld = parsed.host_str().and_then(|h| h.rsplit('.').next());

        let _permit = self.pacer.acquire().await;
        self.pacer.pace(&origin).await;

        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..=self.max_retries {
            if attempt > 0 {
                let backoff = Duration::from_millis(500 * 2u64.pow(attempt - 1));
                if let Some(l) = log::global() {
                    l.request(
                        url,
                        &format!("retry {} in {}ms", attempt + 1, backoff.as_millis()),
                    );
                }
                tokio::time::sleep(backoff).await;
                self.pacer.pace(&origin).await;
            }
            let (client, clearance_cookie) = self.client_for(&origin).await;
            let mut req = client.get(parsed.as_str());
            if let Some(cookie) = clearance_cookie.as_deref().filter(|c| !c.is_empty()) {
                req = req.header(COOKIE, cookie);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(classify_send_error(url, &e));
                    continue;
                }
            };
            let status = resp.status();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                if let Some(l) = log::global() {
                    l.request(
                        url,
                        &format!("{status}, attempt {} — retrying", attempt + 1),
                    );
                }
                last_err = Some(coded_status_error(url, status.as_u16()));
                continue;
            }
            if !status.is_success() {
                // Read the body so a 403 can be told apart from a Cloudflare
                // challenge (the silent-failure case this tool must name).
                let body = resp.text().await.unwrap_or_default();
                if let Some(l) = log::global() {
                    l.request(url, &format!("{status} ({} bytes)", body.len()));
                }
                if status.as_u16() == 403 && looks_like_challenge(&body) {
                    // Cloudflare challenge: solve it, or abort naming the URL.
                    return self.solve_or_abort(url, &parsed).await;
                }
                let code = status_code(status.as_u16());
                let snippet: String = body.chars().take(300).collect();
                return Err(anyhow!("[{code}] {url}: HTTP {status}: {snippet}"));
            }
            let final_url = resp.url().to_string();
            let header_charset = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| charset_from_content_type(Some(v)));
            let bytes = resp
                .bytes()
                .await
                .with_context(|| format!("[PF-NET-ERROR] read body {url}"))?;
            if let Some(l) = log::global() {
                l.request(
                    url,
                    &format!("{status} ({} bytes, attempt {})", bytes.len(), attempt + 1),
                );
            }
            let (html, encoding) = decode(
                &bytes,
                self.encoding.as_deref(),
                header_charset.as_deref(),
                tld,
            );
            if html.trim().is_empty() {
                return Err(anyhow!(
                    "[PF-NET-EMPTY] {url}: 200 with an empty body (content-type {})",
                    header_charset.as_deref().unwrap_or("?")
                ));
            }
            // A 200 that still looks like a challenge: solve it when a solver
            // is configured; otherwise hand the page back and let the caller's
            // empty-chapter check report it.
            if looks_like_challenge(&html) && self.solver_url.is_some() {
                return self.solve_or_abort(url, &parsed).await;
            }
            return Ok(Page {
                html,
                url: final_url,
                encoding,
            });
        }
        Err(last_err.unwrap_or_else(|| anyhow!("[PF-NET-RETRY] {url}: exhausted retries")))
    }

    /// Fetch raw bytes (for the cover image), with retries and pacing.
    pub async fn fetch_bytes(&self, url: &str) -> Result<(Vec<u8>, String)> {
        let parsed = Url::parse(url).context("[PF-USE-URL] parse url")?;
        let origin = Self::origin_of(&parsed);
        let _permit = self.pacer.acquire().await;
        self.pacer.pace(&origin).await;

        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..=self.max_retries {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(attempt - 1))).await;
            }
            let (client, clearance_cookie) = self.client_for(&origin).await;
            let mut req = client.get(parsed.as_str());
            if let Some(cookie) = clearance_cookie.as_deref().filter(|c| !c.is_empty()) {
                req = req.header(COOKIE, cookie);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(classify_send_error(url, &e));
                    continue;
                }
            };
            if !resp.status().is_success() {
                let status = resp.status();
                return Err(anyhow!(
                    "[{}] {url}: HTTP {status}",
                    status_code(status.as_u16())
                ));
            }
            let mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/jpeg")
                .split(';')
                .next()
                .unwrap_or("image/jpeg")
                .trim()
                .to_string();
            let bytes = resp
                .bytes()
                .await
                .with_context(|| format!("[PF-NET-ERROR] read cover {url}"))?;
            return Ok((bytes.to_vec(), mime));
        }
        Err(last_err.unwrap_or_else(|| anyhow!("[PF-NET-RETRY] {url}: exhausted retries")))
    }
}

/// Map a transport error to a coded anyhow error (DNS/timeout/connect).
/// reqwest surfaces the concrete cause (dns error, timed out, connection
/// refused) in the error's source chain, so the whole chain is inspected.
fn classify_send_error(url: &str, e: &reqwest::Error) -> anyhow::Error {
    use std::error::Error as _;
    let mut msg = String::new();
    let mut src: Option<&dyn std::error::Error> = e.source();
    while let Some(s) = src {
        msg.push_str(&s.to_string().to_lowercase());
        msg.push(' ');
        src = s.source();
    }
    let top = e.to_string().to_lowercase();
    let code = if msg.contains("dns") || msg.contains("resolve") || top.contains("dns") {
        "PF-NET-DNS"
    } else if e.is_timeout() || msg.contains("timed out") {
        "PF-NET-TIMEOUT"
    } else if e.is_connect() {
        "PF-NET-CONNECT"
    } else {
        "PF-NET-ERROR"
    };
    anyhow!("[{code}] request {url}: {e}")
}

/// Code for a retriable HTTP status used as `last_err`.
fn coded_status_error(url: &str, status: u16) -> anyhow::Error {
    anyhow!("[{}] {url}: HTTP {status}", status_code(status))
}

/// Stable code for an HTTP status (403 needs body inspection; handled by
/// the caller with `looks_like_challenge`).
fn status_code(status: u16) -> &'static str {
    match status {
        403 => "PF-NET-403",
        404 => "PF-NET-404",
        410 => "PF-NET-410",
        429 => "PF-NET-429",
        s if (500..600).contains(&s) => "PF-NET-5XX",
        _ => "PF-NET-HTTP",
    }
}

/// Does this HTML look like an anti-bot interstitial rather than content?
pub fn looks_like_challenge(html: &str) -> bool {
    let low = html.to_ascii_lowercase();
    low.contains("just a moment")
        || low.contains("checking your browser")
        || low.contains("cf-chl")
        || low.contains("cf-wrapper")
        || low.contains("attention required")
        || (low.contains("cloudflare") && low.contains("enable javascript"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_charset_parsing() {
        assert_eq!(
            charset_from_content_type(Some("text/html; charset=UTF-8")),
            Some("UTF-8".into())
        );
        assert_eq!(
            charset_from_content_type(Some("text/html; boundary=x; charset=\"iso-8859-1\"")),
            Some("iso-8859-1".into())
        );
        assert_eq!(charset_from_content_type(Some("text/html")), None);
        assert_eq!(charset_from_content_type(None), None);
    }

    #[test]
    fn unknown_labels_are_not_usable() {
        assert!(usable_charset(Some("not-a-real-charset")).is_none());
        assert!(usable_charset(Some("")).is_none());
        assert!(usable_charset(Some("utf8")).is_some());
        assert!(usable_charset(Some("latin1")).is_some());
    }

    #[test]
    fn meta_sniff_matches_http_equiv_content_too() {
        let html = br#"<html><head><meta charset="shift_jis"></head></html>"#;
        assert_eq!(sniff_charset(html).map(|e| e.name()), Some("Shift_JIS"));
        let equiv = br#"<meta http-equiv="Content-Type" content="text/html; charset=shift_jis">"#;
        assert_eq!(sniff_charset(equiv).map(|e| e.name()), Some("Shift_JIS"));
    }

    #[test]
    fn decode_gbk_bytes_without_declaration() {
        // "中文" in GBK: D6 D0 CE C4
        let gbk = [0xD6, 0xD0, 0xCE, 0xC4];
        let (text, enc) = decode(&gbk, None, None, Some("com"));
        assert_eq!(text, "中文");
        assert_eq!(enc, "GBK");
    }

    #[test]
    fn decode_prefers_header_charset() {
        let html = b"<html><head><meta charset=\"utf-8\"></head><body>caf\xc3\xa9</body></html>";
        let (text, enc) = decode(html, None, Some("utf-8"), None);
        assert_eq!(enc, "UTF-8");
        assert!(text.contains("café"));
    }

    #[test]
    fn decode_valid_utf8_without_declaration_stays_utf8() {
        let html = "héllo 中文".as_bytes();
        let (text, enc) = decode(html, None, None, None);
        assert_eq!(enc, "UTF-8");
        assert_eq!(text, "héllo 中文");
    }

    #[test]
    fn challenge_pages_are_detected() {
        assert!(looks_like_challenge(
            "<html><title>Just a moment...</title></html>"
        ));
        assert!(looks_like_challenge("<div id=\"cf-wrapper\">x</div>"));
        assert!(looks_like_challenge(
            "Cloudflare<br>Enable JavaScript and cookies to continue"
        ));
        assert!(!looks_like_challenge(
            "<html><body><div id=\"article\"><p>Chapter one text.</p></div></body></html>"
        ));
    }

    #[test]
    fn status_codes_are_stable() {
        assert_eq!(status_code(403), "PF-NET-403");
        assert_eq!(status_code(404), "PF-NET-404");
        assert_eq!(status_code(429), "PF-NET-429");
        assert_eq!(status_code(503), "PF-NET-5XX");
        assert_eq!(status_code(418), "PF-NET-HTTP");
    }
}
