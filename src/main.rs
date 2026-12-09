//! papyfetch — paste a novel URL, get an EPUB.
//!
//! Pipeline: fetch landing page -> detect site family -> extract metadata
//! (JSON-LD / family / OpenGraph / generic) -> collect the chapter list
//! (family selector or generic link scoring, with pagination) -> download +
//! clean chapters concurrently -> assemble the EPUB. Cleaned chapters are
//! cached in an embedded redb file so a re-run after a failure resumes
//! instead of refetching, and concurrent processes single-flight shared URLs.
//!
//! Every run writes a human-readable log (app version, commit, OS, args,
//! URL, phase timeline, per-request and per-chapter records, error-code
//! histogram, exit code). Failures carry stable `PF-*` codes; on a non-zero
//! exit the error, log path and codes are shown and a GitHub issue can be
//! filed interactively (see `report`).

mod cache;
mod chapters;
mod clean;
mod content;
mod epub;
mod log;
mod model;
mod net;
mod report;
mod site;
mod spool;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use scraper::Html;
use tokio::task::JoinSet;
use url::Url;

use cache::Cache;
use log::RunLog;
use model::{Book, Chapter, NovelInfo};
use net::Fetcher;
use site::Family;

#[derive(Parser)]
#[command(
    name = "papyfetch",
    version,
    about = "Download a novel from a URL into an EPUB — generic crawler, pure Rust."
)]
struct Args {
    /// Novel landing-page URL.
    url: String,

    /// Output EPUB path (default: <title>.epub).
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Download folder for the EPUB (created if missing). A relative -o
    /// filename is placed inside it; an absolute -o wins.
    #[arg(short, long)]
    folder: Option<PathBuf>,

    /// Parallel chapter downloads.
    #[arg(short, long, default_value_t = 4)]
    concurrency: usize,

    /// Requests per second per origin (0 = unlimited).
    #[arg(long, default_value_t = 2.0)]
    rate: f64,

    /// First chapter to download (1-based, inclusive).
    #[arg(long)]
    from: Option<usize>,

    /// Last chapter to download (1-based, inclusive).
    #[arg(long)]
    to: Option<usize>,

    /// Print detected metadata + chapter list; download nothing.
    #[arg(long)]
    dry_run: bool,

    /// Skip the cover.
    #[arg(long)]
    no_cover: bool,

    /// Cache cleaned chapters in this embedded redb file; re-runs skip
    /// completed work. An existing directory is treated as a legacy (<=0.1)
    /// cache dir: the db goes to <dir>/cache.redb and old files are imported.
    #[arg(long)]
    cache: Option<PathBuf>,

    /// Force a charset (overrides header/meta sniffing), e.g. gbk.
    #[arg(long)]
    encoding: Option<String>,

    /// Cap on chapter-list pagination pages (0 = unlimited).
    #[arg(long, default_value_t = 100)]
    max_pages: usize,

    /// Per-chapter progress output.
    #[arg(short, long)]
    verbose: bool,

    /// Write the run log to this directory
    /// (default: platform logs dir, e.g. %LOCALAPPDATA%\papyfetch\logs).
    #[arg(long)]
    log_dir: Option<PathBuf>,

    /// Disable the run log file (error reporting still works in-memory).
    #[arg(long)]
    no_log: bool,

    /// GitHub token for automatic issue creation on errors
    /// (or set GITHUB_TOKEN). Without one, a prefilled issue URL is shown.
    #[arg(long)]
    github_token: Option<String>,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();

    // The run log is always on unless --no-log; it survives every exit path
    // (including panics, via the hook) and feeds the error report.
    let run = if args.no_log {
        RunLog::disabled()
    } else {
        RunLog::init(log::InitOpts {
            log_dir: args.log_dir.clone(),
            args_line: masked_args(),
            url: args.url.clone(),
        })
    };
    log::install_panic_hook();
    log::set_global(run.clone());

    match run_with_log(&args, &run).await {
        Ok(exit_code) => {
            run.finish(exit_code);
            if exit_code != log::EXIT_OK && run.has_errors() {
                let code = run
                    .first_error_code()
                    .unwrap_or_else(|| "PF-RUN-ERROR".to_string());
                let message = run.error_histogram();
                let tok = token(&args);
                report::report_failure(&run, &code, &message, tok.as_deref()).await;
            }
            std::process::exit(exit_code as i32);
        }
        Err(e) => {
            let code = log::classify(&e);
            let raw = e
                .chain()
                .next()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "error".to_string());
            let message = log::strip_code_marker(&code, &raw);
            run.error(&code, &message, Some(&e));
            let exit_code = log::exit_for_code(&code);
            run.finish(exit_code);
            let tok = token(&args);
            report::report_failure(&run, &code, &message, tok.as_deref()).await;
            std::process::exit(exit_code as i32);
        }
    }
}

/// GitHub token for automatic issue filing, from flag or environment.
fn token(args: &Args) -> Option<String> {
    if let Some(t) = args.github_token.as_deref().filter(|t| !t.is_empty()) {
        return Some(t.to_string());
    }
    std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty())
}

/// CLI line for the log header, with the GitHub token masked.
fn masked_args() -> String {
    let mut out: Vec<String> = Vec::new();
    let mut mask_next = false;
    for a in std::env::args() {
        if mask_next {
            out.push("***".to_string());
            mask_next = false;
            continue;
        }
        if a == "--github-token" {
            out.push(a);
            mask_next = true;
            continue;
        }
        if a.starts_with("--github-token=") {
            out.push("--github-token=***".to_string());
            continue;
        }
        out.push(a);
    }
    out.join(" ")
}

/// The whole pipeline; returns the exit code (fatal errors go through `?`).
async fn run_with_log(args: &Args, run: &RunLog) -> Result<u8> {
    let started = Instant::now();
    let fetcher = Arc::new(
        Fetcher::new(args.rate, args.concurrency, args.encoding.clone())
            .context("[PF-USE-CLIENT] build http client")?,
    );

    run.phase("INDEX", &format!("fetching {}", args.url));
    eprintln!("-> fetching {}", args.url);
    let page = fetcher.fetch(&args.url).await?;
    let base = Url::parse(&page.url).context("[PF-USE-URL] final url")?;
    let html = Html::parse_document(&page.html);
    run.phase(
        "INDEX",
        &format!("decoded as {} ({} bytes)", page.encoding, page.html.len()),
    );
    eprintln!(
        "-> decoded as {} ({} bytes)",
        page.encoding,
        page.html.len()
    );

    let family = site::detect_family(&html, &base);
    match family {
        Some(f) => run.phase("SITE", &format!("family={}", f.name)),
        None => {
            run.warn(
                "PF-SITE-NOFAMILY",
                "no signature match — generic heuristics",
            );
            run.phase("SITE", "family=generic (heuristic path)");
        }
    }
    eprintln!(
        "-> site family: {}",
        family.map(|f| f.name).unwrap_or("generic (heuristic path)")
    );

    let mut info: NovelInfo = site::extract_metadata(&html, &base, family);
    info.source_url = page.url.clone();
    if info
        .title
        .eq_ignore_ascii_case(base.host_str().unwrap_or("\0"))
    {
        run.warn(
            "PF-SITE-TITLE-FALLBACK",
            &format!("title fell back to host \"{}\"", info.title),
        );
    }
    let mut missing: Vec<&str> = Vec::new();
    if info.author.is_empty() {
        missing.push("author");
    }
    if info.cover_url.is_none() && !args.no_cover {
        missing.push("cover");
    }
    if !missing.is_empty() {
        run.warn(
            "PF-SITE-MISSING",
            &format!("metadata missing: {}", missing.join(", ")),
        );
    }
    eprintln!("-> title:  {}", info.title);
    eprintln!(
        "-> author: {}",
        if info.author.is_empty() {
            "(unknown)".to_string()
        } else {
            info.author.clone()
        }
    );
    eprintln!(
        "-> cover:  {}",
        info.cover_url.clone().unwrap_or_else(|| "(none)".into())
    );
    if !info.synopsis.is_empty() {
        let s: String = info.synopsis.chars().take(90).collect();
        eprintln!("-> synopsis: {s}…");
    }

    run.phase("CHAPTERS", "collecting chapter list");
    let mut chapter_list =
        chapters::collect_chapters(&fetcher, &page, family, args.max_pages).await?;
    run.phase("CHAPTERS", &format!("{} detected", chapter_list.len()));
    eprintln!("-> chapters detected: {}", chapter_list.len());

    if chapter_list.is_empty() {
        // An empty list with a challenge-looking page is almost always
        // Cloudflare, not a real "no chapters" site — say so explicitly.
        if net::looks_like_challenge(&page.html) {
            run.error(
                "PF-NET-403CF",
                &format!(
                    "no chapters; page looks like a Cloudflare challenge ({} bytes)",
                    page.html.len()
                ),
                None,
            );
            bail!(
                "[PF-NET-403CF] no chapters found — the page looks like a Cloudflare challenge, not the novel"
            );
        }
        run.error(
            "PF-SITE-NOCHAPS",
            &format!("0 chapters from {} bytes", page.html.len()),
            None,
        );
        bail!("[PF-SITE-NOCHAPS] no chapters found on the page");
    }

    if args.from.is_some() || args.to.is_some() {
        let from = args
            .from
            .unwrap_or(1)
            .saturating_sub(1)
            .min(chapter_list.len());
        let to = args
            .to
            .unwrap_or(chapter_list.len())
            .min(chapter_list.len());
        if from >= to {
            bail!(
                "[PF-USE-RANGE] empty chapter range {}..={} of {}",
                from + 1,
                to,
                chapter_list.len()
            );
        }
        let sliced: Vec<Chapter> = chapter_list.drain(from..to).collect();
        chapter_list = sliced;
        run.phase(
            "CHAPTERS",
            &format!("{} after range filter", chapter_list.len()),
        );
        eprintln!("-> chapters after range filter: {}", chapter_list.len());
    }

    if args.dry_run {
        for (i, c) in chapter_list.iter().enumerate() {
            println!("{:>4}. {} [{}]", i + 1, c.title, c.url);
        }
        eprintln!(
            "-> {} chapters (dry run, nothing downloaded)",
            chapter_list.len()
        );
        return Ok(log::EXIT_OK);
    }

    let cover = if args.no_cover {
        None
    } else {
        match info.cover_url.as_deref() {
            Some(u) => match fetcher.fetch_bytes(u).await {
                Ok((bytes, mime)) => {
                    run.phase("COVER", &format!("{} bytes ({mime})", bytes.len()));
                    eprintln!("-> cover: {} bytes ({mime})", bytes.len());
                    Some((bytes, mime))
                }
                Err(e) => {
                    let code = log::classify(&e);
                    run.warn(
                        "PF-EPUB-COVER",
                        &format!("cover fetch failed [{code}]: {e}"),
                    );
                    eprintln!("warn: cover fetch failed: {e}");
                    None
                }
            },
            None => None,
        }
    };

    let cache: Option<Arc<Cache>> = match args.cache.as_deref() {
        None => None,
        Some(p) => {
            let (db_path, legacy_dir) = if p.is_dir() {
                (p.join("cache.redb"), Some(p.to_path_buf()))
            } else {
                (p.to_path_buf(), None)
            };
            let c = Arc::new(
                Cache::open(&db_path)
                    .with_context(|| format!("[PF-CACHE-OPEN] open {}", db_path.display()))?,
            );
            if let Some(dir) = legacy_dir {
                let n = c.import_legacy(&chapter_list, &dir).with_context(|| {
                    format!("[PF-CACHE-IO] import legacy cache {}", dir.display())
                })?;
                if n > 0 {
                    run.phase("CACHE", &format!("migrated {n} chapters from legacy cache"));
                    eprintln!("-> migrated {n} chapters from legacy file cache");
                }
            }
            run.phase(
                "CACHE",
                &format!("{} ({} chapters stored)", db_path.display(), c.len()?),
            );
            eprintln!(
                "-> cache: {} ({} chapters stored)",
                db_path.display(),
                c.len()?
            );
            Some(c)
        }
    };

    run.phase(
        "CHAPTERS",
        &format!(
            "downloading {} chapters (concurrency {}, rate {} req/s)",
            chapter_list.len(),
            args.concurrency,
            args.rate
        ),
    );
    eprintln!(
        "-> downloading {} chapters (concurrency {}, rate {} req/s)…",
        chapter_list.len(),
        args.concurrency,
        args.rate
    );
    // Chapter bodies spill to a temp spool as each download completes instead
    // of accumulating in RAM — the dominant memory win for long novels.
    let spool = Arc::new(spool::Spool::create().context("[PF-EPUB-SPOOL] create chapter spool")?);
    let mut ok_count = 0usize;
    let mut failed = 0usize;
    let mut set: JoinSet<(usize, Result<()>)> = JoinSet::new();
    for (i, ch) in chapter_list.iter().enumerate() {
        let fetcher = fetcher.clone();
        let ch = ch.clone();
        let cache = cache.clone();
        let spool = spool.clone();
        let verbose = args.verbose;
        set.spawn(async move {
            let r = download_clean(&fetcher, &ch, family, cache.as_deref(), verbose)
                .await
                .and_then(|body| {
                    spool
                        .write(i, &body)
                        .with_context(|| format!("[PF-EPUB-SPOOL] spool chapter {}", i + 1))
                });
            (i, r)
        });
    }
    let total = chapter_list.len();
    let mut done = 0usize;
    while let Some(joined) = set.join_next().await {
        let (i, r) = match joined {
            Ok(pair) => pair,
            // A chapter task panicked: the hook already logged it; count it
            // as a chapter failure and keep the rest of the run alive.
            Err(join_err) => {
                failed += 1;
                run.note_failed();
                run.error(
                    "PF-RUN-PANIC",
                    &format!("chapter task panicked: {join_err}"),
                    None,
                );
                eprintln!("warn: chapter task panicked: {join_err}");
                continue;
            }
        };
        done += 1;
        match r {
            Ok(()) => {
                ok_count += 1;
                run.note_ok();
            }
            Err(e) => {
                failed += 1;
                run.note_failed();
                let code = log::classify(&e);
                let raw = e
                    .chain()
                    .next()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "chapter failed".to_string());
                let msg = log::strip_code_marker(&code, &raw);
                run.error(&code, &format!("chapter {}: {msg}", i + 1), Some(&e));
                eprintln!("warn: [{code}] [{}] {}", i + 1, chapter_list[i].title);
                eprintln!("      {e}");
            }
        }
        if args.verbose || done.is_multiple_of(25) || done == total {
            run.phase(
                "CHAPTERS",
                &format!(
                    "{done}/{total} chapters elapsed {:.0}s",
                    started.elapsed().as_secs_f64()
                ),
            );
            eprintln!(
                "   {done}/{total} chapters ({}%) elapsed {:.0}s",
                done * 100 / total.max(1),
                started.elapsed().as_secs_f64()
            );
        }
    }

    let book = Book {
        info,
        cover,
        chapters: chapter_list,
    };
    if let Some(folder) = args.folder.as_deref() {
        std::fs::create_dir_all(folder).with_context(|| {
            format!(
                "[PF-EPUB-FOLDER] create download folder {}",
                folder.display()
            )
        })?;
    }
    let out = resolve_output(
        args.output.as_deref(),
        args.folder.as_deref(),
        &book.info.title,
    );
    if cfg!(windows) && out.to_string_lossy().chars().count() > 250 {
        run.warn(
            "PF-EPUB-PATH",
            &format!(
                "output path is {} chars (Windows limit ~260): {}",
                out.to_string_lossy().chars().count(),
                out.display()
            ),
        );
    }
    run.phase("EPUB", &format!("writing {}", out.display()));
    epub::build_epub(&book, &spool, &out)
        .with_context(|| format!("[PF-EPUB-WRITE] write {}", out.display()))?;
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    run.set_epub(&out, size);
    eprintln!(
        "OK wrote {} ({} bytes; {}/{} chapters ok, {} failed) in {:.0}s",
        out.display(),
        size,
        ok_count,
        book.chapters.len(),
        failed,
        started.elapsed().as_secs_f64()
    );
    if failed > 0 {
        eprintln!(
            "   re-run to retry; pass --cache <path> to keep the {} successful chapters",
            ok_count
        );
        // Non-zero exit so orchestrators (scripts, server mode) can detect
        // partial failures even though the EPUB was still written.
        return Ok(log::EXIT_PARTIAL);
    }
    Ok(log::EXIT_OK)
}

/// Fetch one chapter, find its content container, clean it.
///
/// With a cache: check -> claim -> fetch -> store -> release. When another
/// process holds a fresh claim for the same URL, wait for its stored result
/// instead of duplicating the request (cross-process single flight).
async fn download_clean(
    fetcher: &Fetcher,
    ch: &Chapter,
    family: Option<&'static Family>,
    cache: Option<&Cache>,
    verbose: bool,
) -> Result<String> {
    let Some(cache) = cache else {
        return fetch_clean(fetcher, ch, family).await;
    };
    if let Some(html) = cache
        .get(&ch.url)
        .with_context(|| format!("[PF-CACHE-IO] read {}", ch.url))?
    {
        if let Some(l) = log::global() {
            l.info(&format!("cache hit: {}", ch.title));
        }
        if verbose {
            eprintln!("   cache hit: {}", ch.title);
        }
        return Ok(html);
    }
    let mut owned = cache
        .claim(&ch.url)
        .with_context(|| format!("[PF-CACHE-IO] claim {}", ch.url))?;
    if !owned {
        // Someone else is fetching it: poll for their result, stealing the
        // claim if their process dies (claim goes stale past the TTL).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Some(html) = cache.get(&ch.url)? {
                if let Some(l) = log::global() {
                    l.info(&format!(
                        "cache hit (fetched by another process): {}",
                        ch.title
                    ));
                }
                if verbose {
                    eprintln!("   cache hit (another user fetched it): {}", ch.title);
                }
                return Ok(html);
            }
            if cache.claim(&ch.url)? {
                owned = true;
                break;
            }
        }
        if !owned && let Some(l) = log::global() {
            l.warn(
                "PF-CACHE-CLAIM-TIMEOUT",
                &format!(
                    "waited 240s for another process, fetching anyway: {}",
                    ch.title
                ),
            );
        }
    }
    let body = match fetch_clean(fetcher, ch, family).await {
        Ok(b) => b,
        Err(e) => {
            if owned {
                let _ = cache.release(&ch.url);
            }
            return Err(e);
        }
    };
    cache
        .store_and_release(&ch.url, &body)
        .with_context(|| format!("[PF-CACHE-IO] store {}", ch.url))?;
    if verbose {
        eprintln!("   cached: {}", ch.title);
    }
    Ok(body)
}

/// Fetch one chapter page, extract and clean its story text.
async fn fetch_clean(
    fetcher: &Fetcher,
    ch: &Chapter,
    family: Option<&'static Family>,
) -> Result<String> {
    let page = fetcher.fetch(&ch.url).await?;
    // Relative image URLs on the chapter must resolve against the chapter's
    // own (possibly redirected) URL, not the landing page.
    let cbase = Url::parse(&page.url)?;
    let doc = Html::parse_document(&page.html);
    let Some(container) = content::find_body(&doc, family) else {
        bail!(
            "[PF-BODY-NOTFOUND] no content container found (page {} bytes)",
            page.html.len()
        );
    };
    let body = clean::extract_contents(&container, &cbase);
    if body.trim().is_empty() {
        bail!("[PF-BODY-EMPTY] content container produced no text");
    }
    Ok(body)
}

fn default_output(title: &str) -> PathBuf {
    let mut slug: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    let slug = slug
        .trim_matches(|c: char| c == '_' || c == '-' || c == ' ')
        .to_string();
    let slug = if slug.is_empty() { "novel" } else { &slug };
    PathBuf::from(format!("{slug}.epub"))
}

/// Where the EPUB lands: `--folder` wins for relative `-o` names and for the
/// default `<title>.epub`; an absolute `-o` bypasses the folder entirely.
fn resolve_output(output: Option<&Path>, folder: Option<&Path>, title: &str) -> PathBuf {
    let Some(folder) = folder else {
        return output
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_output(title));
    };
    match output {
        Some(o) if o.is_absolute() => o.to_path_buf(),
        Some(o) => folder.join(o),
        None => folder.join(default_output(title)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_output_folder_semantics() {
        let f = Path::new("downloads");
        assert_eq!(
            resolve_output(None, Some(f), "My Novel"),
            f.join("My Novel.epub")
        );
        assert_eq!(
            resolve_output(Some(Path::new("b.epub")), Some(f), "T"),
            f.join("b.epub")
        );
        assert_eq!(
            resolve_output(Some(Path::new("sub/b.epub")), Some(f), "T"),
            f.join("sub/b.epub")
        );
        let abs = if cfg!(windows) {
            Path::new("C:/abs/b.epub")
        } else {
            Path::new("/abs/b.epub")
        };
        assert_eq!(resolve_output(Some(abs), Some(f), "T"), abs);
        assert_eq!(
            resolve_output(None, None, "My Novel"),
            Path::new("My Novel.epub")
        );
        assert_eq!(
            resolve_output(Some(Path::new("x.epub")), None, "T"),
            Path::new("x.epub")
        );
    }

    #[test]
    fn masked_args_hides_token() {
        // Exercise the masking rules directly (env::args is process-wide).
        let mask = |input: Vec<String>| -> String {
            let mut out: Vec<String> = Vec::new();
            let mut mask_next = false;
            for a in input {
                if mask_next {
                    out.push("***".to_string());
                    mask_next = false;
                    continue;
                }
                if a == "--github-token" {
                    out.push(a);
                    mask_next = true;
                    continue;
                }
                if a.starts_with("--github-token=") {
                    out.push("--github-token=***".to_string());
                    continue;
                }
                out.push(a);
            }
            out.join(" ")
        };
        assert_eq!(
            mask(vec![
                "papyfetch".into(),
                "--github-token".into(),
                "sekrit".into()
            ]),
            "papyfetch --github-token ***"
        );
        assert_eq!(
            mask(vec!["papyfetch".into(), "--github-token=***".into()]),
            "papyfetch --github-token=***"
        );
        assert_eq!(
            mask(vec!["papyfetch".into(), "https://x.test".into()]),
            "papyfetch https://x.test"
        );
    }

    #[test]
    fn challenge_detection() {
        assert!(net::looks_like_challenge(
            "<html><title>Just a moment...</title><div id=\"cf-chl\">x</div></html>"
        ));
        assert!(net::looks_like_challenge(
            "<html><body>Checking your browser before accessing.</body></html>"
        ));
        assert!(!net::looks_like_challenge(
            "<html><body><div id=\"article\"><p>Chapter one text.</p></div></body></html>"
        ));
    }
}
