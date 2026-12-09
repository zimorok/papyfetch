//! Automatic error reporting: when a run ends non-zero, show the error,
//! the run-log path and the error-code histogram, then offer to file a
//! GitHub issue. With a token (`--github-token` or `GITHUB_TOKEN`) the
//! issue is created through the API; otherwise a prefilled issue URL is
//! printed. Non-interactive runs (piped stdin, scripts) just get the URL.

use std::io::{IsTerminal, Write};

use anyhow::{Result, bail};

use crate::log::RunLog;

/// Where issues are filed.
pub const REPORT_REPO: &str = "zimorok/papyfetch";

/// Show the failure summary and offer to create a GitHub issue.
pub async fn report_failure(run: &RunLog, code: &str, message: &str, token: Option<&str>) {
    // Error-chain messages may already carry their `[PF-XXX]` marker; the
    // report prints the code itself, so never double it.
    let detail = crate::log::strip_code_marker(code, message);
    let marker = format!("[{code}]");

    eprintln!();
    eprintln!("error: {marker} {detail}");
    match run.file_path() {
        Some(p) => eprintln!("log:   {}", p.display()),
        None => eprintln!("log:   (disabled via --no-log)"),
    }
    let hist = run.error_histogram();
    if !hist.is_empty() {
        eprintln!("codes: {hist}");
    }

    let title = format!("[{code}] {}", first_line(&detail, 100));
    let body = build_body(run, code, &detail);
    let url = prefilled_url(&title, &body);

    if !std::io::stdin().is_terminal() {
        // Scripts and CI: print the prefilled URL and move on.
        eprintln!("issue: {url}");
        return;
    }
    eprint!("create a GitHub issue for this? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        eprintln!("issue: {url}");
        return;
    }
    let answer = answer.trim().to_ascii_lowercase();
    if answer != "y" && answer != "yes" {
        eprintln!("issue: {url}");
        return;
    }

    let Some(token) = token.filter(|t| !t.is_empty()) else {
        eprintln!(
            "(no token: set GITHUB_TOKEN or pass --github-token *** file issues automatically)"
        );
        eprintln!("issue: {url}");
        return;
    };
    match create_issue(&title, &body, token).await {
        Ok(issue_url) => eprintln!("issue created: {issue_url}"),
        Err(e) => {
            eprintln!("warn: could not file issue: {e}");
            eprintln!("issue: {url}");
        }
    }
}

fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() > max {
        let cut: String = line.chars().take(max).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

fn build_body(run: &RunLog, code: &str, message: &str) -> String {
    let mut body = String::new();
    body.push_str(&format!("**{code}** — {message}\n\n"));
    body.push_str("### Run\n```\n");
    body.push_str(run.header_snapshot());
    body.push_str("```\n\n### Error codes\n```\n");
    let hist = run.error_histogram();
    body.push_str(if hist.is_empty() { "(none)" } else { &hist });
    body.push_str("\n```\n\n### Log tail\n```\n");
    body.push_str(&run.tail(4_000));
    body.push_str("\n```\n");
    body
}

async fn create_issue(title: &str, body: &str, token: &str) -> Result<String> {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("https://api.github.com/repos/{REPORT_REPO}/issues"))
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "papyfetch")
        .json(&serde_json::json!({ "title": title, "body": body }))
        .send()
        .await?;
    let status = resp.status();
    let value: serde_json::Value = resp.json().await?;
    if status.is_success() {
        Ok(value["html_url"]
            .as_str()
            .unwrap_or("https://github.com/issues")
            .to_string())
    } else {
        bail!(
            "GitHub API {status}: {}",
            value["message"].as_str().unwrap_or("?")
        )
    }
}

/// Percent-encode for a query-string component (RFC 3986 unreserved set).
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn prefilled_url(title: &str, body: &str) -> String {
    let body = clip_chars(body, 1_500);
    format!(
        "https://github.com/{REPORT_REPO}/issues/new?title={}&body={}",
        enc(title),
        enc(&body)
    )
}

fn clip_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let cut: String = s.chars().take(n).collect();
    format!("{cut}\n…(truncated)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encoding() {
        assert_eq!(enc("plain-Text_01~"), "plain-Text_01~");
        assert_eq!(enc("a b/c&d"), "a%20b%2Fc%26d");
        assert_eq!(enc("héllo"), "h%C3%A9llo");
    }

    #[test]
    fn prefilled_url_shape() {
        let url = prefilled_url("[PF-CH-429] boom", "line1\nline2");
        assert!(url.starts_with("https://github.com/zimorok/papyfetch/issues/new?title="));
        assert!(url.contains("&body=line1%0Aline2") || url.contains("line1%0Aline2"));
        assert!(!url.contains(' '));
    }

    #[test]
    fn first_line_truncation() {
        assert_eq!(first_line("one\ntwo", 100), "one");
        let long = "x".repeat(150);
        let cut = first_line(&long, 100);
        assert_eq!(cut.chars().count(), 101); // 100 + ellipsis
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn body_includes_code_and_histogram() {
        let run = RunLog::disabled();
        run.error("PF-NET-429", "rate limited", None);
        let body = build_body(&run, "PF-NET-429", "rate limited");
        assert!(body.contains("**PF-NET-429** — rate limited"));
        assert!(body.contains("PF-NET-429 x1"));
        assert!(body.contains("### Log tail"));
    }
}
