//! Cloudflare clearance through a Flaresolverr-compatible sidecar.
//!
//! papyfetch POSTs `{cmd:"request.get", url, maxTimeout}` to the solver's
//! `/v1` endpoint. The response envelope is
//! `{status, message, solution:{url, status, cookies[], userAgent, response}}`,
//! where `solution.response` is the cleared page HTML (a string, already
//! decoded by the solver's browser) and `solution.cookies` carries the
//! `cf_clearance` cookie. The caller reuses `userAgent` + those cookies for the
//! same origin, because Cloudflare binds the clearance to both.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

/// The subset of a Flaresolverr `request.get` response papyfetch needs.
#[derive(Debug, Deserialize)]
pub struct SolveResponse {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub solution: Option<Solution>,
}

/// The `solution` object of a successful solve.
#[derive(Debug, Deserialize)]
pub struct Solution {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub cookies: Vec<SolverCookie>,
    #[serde(rename = "userAgent", default)]
    pub user_agent: Option<String>,
    /// The cleared page HTML (Flaresolverr returns it as a string).
    #[serde(default)]
    pub response: Option<String>,
}

/// One cookie from the solver's browser jar.
#[derive(Debug, Clone, Deserialize, Default)]
#[allow(dead_code)]
pub struct SolverCookie {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

/// The result of a successful solve, ready to be used as a fetched page.
pub struct Solved {
    /// Cleared page HTML.
    pub html: String,
    /// Final URL after the solver's redirects.
    pub final_url: String,
    /// User-Agent the solver's browser used — must be reused with the clearance.
    pub user_agent: String,
    /// All solver cookies joined into a `Cookie` header value (`name=value; …`).
    pub cookie_header: String,
    /// HTTP status the solver observed.
    pub status: u16,
}

impl Solved {
    fn from_solution(sol: Solution, fallback_url: &str) -> Result<Self> {
        let html = sol
            .response
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| anyhow!("[PF-CF-EMPTY] solver returned an empty page"))?;
        let cookie_header = sol
            .cookies
            .iter()
            .filter_map(|c| c.value.as_deref().map(|v| format!("{}={}", c.name, v)))
            .collect::<Vec<_>>()
            .join("; ");
        Ok(Self {
            html,
            final_url: sol
                .url
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| fallback_url.to_string()),
            user_agent: sol.user_agent.unwrap_or_default(),
            cookie_header,
            status: sol.status.unwrap_or(200),
        })
    }
}

/// Solve `url` through the Flaresolverr sidecar at `solver_url`.
///
/// `timeout_ms` is forwarded to the solver as `maxTimeout`; the HTTP client
/// gets extra headroom so a solver-side timeout surfaces as a solver message
/// rather than a bare transport error.
pub async fn solve(solver_url: &str, url: &str, timeout_ms: u64) -> Result<Solved> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms.saturating_add(15_000)))
        .build()
        .context("[PF-CF-CONNECT] build solver client")?;
    let body = serde_json::json!({
        "cmd": "request.get",
        "url": url,
        "maxTimeout": timeout_ms,
    });
    let resp = client
        .post(solver_url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("[PF-CF-CONNECT] solver request to {solver_url}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let snippet: String = text.chars().take(200).collect();
        bail!("[PF-CF] solver HTTP {status}: {snippet}");
    }
    let parsed: SolveResponse = serde_json::from_str(&text).with_context(|| {
        let snippet: String = text.chars().take(200).collect();
        format!("[PF-CF] solver response was not valid JSON: {snippet}")
    })?;
    if !parsed.status.eq_ignore_ascii_case("ok") {
        bail!(
            "[PF-CF] solver reported failure: {}",
            parsed
                .message
                .unwrap_or_else(|| "unknown error".to_string())
        );
    }
    let sol = parsed
        .solution
        .ok_or_else(|| anyhow!("[PF-CF] solver returned no solution object"))?;
    Solved::from_solution(sol, url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_successful_solve() {
        let json = serde_json::json!({
            "status": "ok",
            "message": "Challenge solved!",
            "solution": {
                "url": "https://example.com/novel",
                "status": 200,
                "cookies": [
                    {"name": "cf_clearance", "value": "abc123", "domain": ".example.com", "path": "/"},
                    {"name": "__cf_bm", "value": "xyz", "domain": ".example.com", "path": "/"}
                ],
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64) Chrome/137.0.0.0",
                "headers": [],
                "response": "<html><body>real chapter</body></html>"
            },
            "version": "3.3.25"
        });
        let parsed: SolveResponse = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.status, "ok");
        let sol = parsed.solution.unwrap();
        let solved = Solved::from_solution(sol, "https://example.com/novel").unwrap();
        assert!(solved.html.contains("real chapter"));
        assert_eq!(solved.status, 200);
        assert_eq!(solved.cookie_header, "cf_clearance=abc123; __cf_bm=xyz");
        assert!(solved.user_agent.contains("Chrome/137"));
    }

    #[test]
    fn empty_page_is_an_error() {
        let sol = Solution {
            url: None,
            status: Some(200),
            cookies: vec![],
            user_agent: None,
            response: Some("   ".into()),
        };
        assert!(Solved::from_solution(sol, "https://example.com").is_err());
    }

    #[test]
    fn missing_cookies_and_ua_are_tolerated() {
        let json = serde_json::json!({
            "status": "ok",
            "solution": {"response": "<html>ok</html>"}
        });
        let parsed: SolveResponse = serde_json::from_value(json).unwrap();
        let solved = Solved::from_solution(parsed.solution.unwrap(), "https://e.com").unwrap();
        assert!(solved.cookie_header.is_empty());
        assert!(solved.user_agent.is_empty());
        assert_eq!(solved.final_url, "https://e.com");
    }
}
