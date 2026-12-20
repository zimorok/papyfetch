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
mod cf;
mod chapters;
mod clean;
mod content;
mod epub;
mod library;
mod log;
mod model;
mod net;
mod report;
mod server;
mod settings;
mod site;
mod spool;
mod update;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use scraper::Html;
use tokio::task::JoinSet;
use url::Url;

use cache::Cache;
use log::{RunLog, RunResult};
use model::{Book, Chapter};
use net::Fetcher;
use site::Family;

#[derive(Parser)]
#[command(
    name = "papyfetch",
    version,
    disable_version_flag = true,
    about = "Download a novel from a URL into an EPUB — generic crawler, pure Rust."
)]
struct Args {
    /// Novel landing-page URL. Omit it to open the web GUI (the default mode).
    url: Option<String>,

    /// Open the web GUI in your default browser — the default when no URL is
    /// given.
    #[arg(long)]
    gui: bool,

    /// Port for the web GUI (fixed; default 6220).
    #[arg(long, default_value_t = 6220)]
    port: u16,

    /// Don't open the browser automatically.
    #[arg(long)]
    no_open: bool,

    /// Output EPUB path (default: <title>.epub inside the download folder).
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Download folder for the EPUB (created if missing). A relative -o
    /// filename is placed inside it; an absolute -o wins. Default:
    /// download_folder in settings.json, else <OS Downloads>/papyfetch.
    #[arg(short, long)]
    folder: Option<PathBuf>,

    /// Parallel chapter downloads (default: settings.json, else 4).
    #[arg(short, long)]
    concurrency: Option<usize>,

    /// Requests per second per origin, 0 = unlimited
    /// (default: settings.json, else 2.0).
    #[arg(long)]
    rate: Option<f64>,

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
    #[arg(long)]
    verbose: bool,

    /// Show the app version and exit.
    #[arg(short = 'v', long = "version", action = clap::ArgAction::Version)]
    version: (),

    /// Check GitHub releases for a newer papyfetch and report (no download).
    #[arg(long)]
    check_update: bool,

    /// Download, verify and install the newest papyfetch in place, then
    /// report (restart to run the new version).
    #[arg(long)]
    update: bool,

    /// Update known novels when their sites have new chapters: every novel
    /// in the library is re-checked (or just the given URL) and only the new
    /// chapters are downloaded, rewriting the EPUB in place. See the README.
    #[arg(long)]
    update_novels: bool,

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

    /// Flaresolverr-compatible Cloudflare solver endpoint
    /// (default: solver_host in settings.json). Without one, a Cloudflare
    /// challenge aborts the run instead of being solved.
    #[arg(long)]
    solver_host: Option<String>,

    /// User-Agent for all site fetches (default: user_agent in settings.json).
    #[arg(long)]
    user_agent: Option<String>,
}

/// The effective run configuration after merging CLI flags over `settings.json`.
/// CLI flags win; settings.json supplies the defaults; built-in constants are
/// the final fallback. Resolved once per run and persisted back afterwards so
/// whatever the user provided survives to the next run.
struct Config {
    rate: f64,
    concurrency: usize,
    encoding: Option<String>,
    folder: Option<PathBuf>,
    user_agent: Option<String>,
    solver_url: Option<String>,
}

impl Config {
    /// The folder EPUBs land in: the user's choice (`--folder` or
    /// `download_folder` in settings.json), else the built-in default —
    /// `<OS Downloads>/papyfetch` (see `settings::default_download_folder`).
    /// `None` only when neither exists and the OS Downloads directory cannot
    /// be determined (the run then falls back to the cwd, as before). The
    /// built-in default is deliberately NOT persisted, so a Downloads folder
    /// moved after the fact is never baked into settings.json.
    fn download_folder(&self) -> Option<PathBuf> {
        self.folder
            .clone()
            .or_else(settings::default_download_folder)
    }

    fn resolve(args: &Args, settings: &settings::Settings) -> Self {
        let rate = args.rate.unwrap_or_else(|| settings.rate.unwrap_or(2.0));
        let concurrency = args.concurrency.or(settings.concurrency).unwrap_or(4);
        let encoding = args
            .encoding
            .clone()
            .or_else(|| settings.encoding.clone())
            .filter(|e| !e.trim().is_empty());
        let folder = args.folder.clone().or_else(|| {
            settings
                .download_folder
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
        let user_agent = args
            .user_agent
            .clone()
            .or_else(|| settings.user_agent.clone())
            .filter(|u| !u.trim().is_empty());
        let solver_url = settings::normalize_solver_host(
            args.solver_host
                .as_deref()
                .or(settings.solver_host.as_deref()),
        );
        Self {
            rate,
            concurrency,
            encoding,
            folder,
            user_agent,
            solver_url,
        }
    }

    /// Merge the effective values back into `settings` so the user's choices
    /// persist. A field the user did not touch keeps its existing value.
    fn persist_into(&self, args: &Args, base: &settings::Settings) -> settings::Settings {
        let mut s = base.clone();
        s.rate = Some(self.rate);
        s.concurrency = Some(self.concurrency);
        s.encoding = self.encoding.clone();
        // Only the user's explicit choice persists; the built-in default is
        // applied at run time (see `download_folder`).
        if let Some(f) = self.folder.as_deref()
            && !f.to_string_lossy().is_empty()
        {
            s.download_folder = Some(f.to_string_lossy().into_owned());
        }
        if self.user_agent.is_some() {
            s.user_agent = self.user_agent.clone();
        }
        if let Some(sh) = args
            .solver_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            s.solver_host = Some(sh.to_string());
        }
        s
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();

    // Update flows: pure maintenance ops — no crawl, no run log. Checked
    // before the GUI default so `papyfetch --check-update` never serves.
    if args.check_update || args.update {
        if let Err(e) = update::cli_flow(args.update).await {
            let code = log::exit_for_code(&log::classify(&e));
            eprintln!("error: {e:#}");
            std::process::exit(code as i32);
        }
        return;
    }

    // Novel-update flow: diff library novels against their sites and fetch
    // only the new chapters. Checked before the GUI default so
    // `papyfetch --update-novels` (no URL) never serves.
    if args.update_novels {
        let run = if args.no_log {
            RunLog::disabled()
        } else {
            RunLog::init(log::InitOpts {
                log_dir: args.log_dir.clone(),
                args_line: masked_args(),
                url: args
                    .url
                    .clone()
                    .unwrap_or_else(|| "(library update)".to_string()),
            })
        };
        log::install_panic_hook();
        log::set_global(run.clone());
        match update_novels_flow(&args, &run).await {
            Ok(code) => {
                run.finish(code);
                if code != log::EXIT_OK && run.has_errors() {
                    let code = run
                        .first_error_code()
                        .unwrap_or_else(|| "PF-RUN-ERROR".to_string());
                    let message = run.error_histogram();
                    let tok = token(&args);
                    report::report_failure(&run, &code, &message, tok.as_deref()).await;
                }
                std::process::exit(code as i32);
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

    // GUI mode: serve the web UI on a fixed port, open the browser, and keep
    // serving until the user stops it. Each job gets its own run log. It is
    // the default whenever no URL is given; --gui requests it explicitly.
    if args.gui || args.url.is_none() {
        if let Err(e) = server::serve(args.port, args.no_open).await {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    // Passive update notice: at most one network check per 24 h (cached in
    // update-check.json beside settings.json), each new version announced
    // once, silent on failure. Opt out with "update_check": false.
    if let Some(msg) = update::passive_notice().await {
        eprintln!("{msg}");
    }

    // CLI mode. The URL is required (clap enforces it unless --gui is set).
    let url = match args.url.clone() {
        Some(u) => u,
        None => {
            eprintln!("error: a novel URL is required (or use --gui)");
            std::process::exit(log::EXIT_USAGE as i32);
        }
    };

    // The run log is always on unless --no-log; it survives every exit path
    // (including panics, via the hook) and feeds the error report.
    let run = if args.no_log {
        RunLog::disabled()
    } else {
        RunLog::init(log::InitOpts {
            log_dir: args.log_dir.clone(),
            args_line: masked_args(),
            url: url.clone(),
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
pub(crate) async fn run_with_log(args: &Args, run: &RunLog) -> Result<u8> {
    let started = Instant::now();
    // Merge CLI flags over settings.json, then persist the effective values so
    // the user's choices survive to the next run.
    let settings = settings::Settings::load();
    let cfg = Config::resolve(args, &settings);
    let _ = cfg.persist_into(args, &settings).save();

    let target = args.url.as_deref().unwrap_or("");
    if target.is_empty() {
        bail!("[PF-USE-URL] no URL given");
    }
    let fetcher = Arc::new(
        Fetcher::new(
            cfg.rate,
            cfg.concurrency,
            cfg.encoding.clone(),
            cfg.user_agent.clone(),
            cfg.solver_url.clone(),
        )
        .context("[PF-USE-CLIENT] build http client")?,
    );

    run.phase("INDEX", &format!("fetching {target}"));
    eprintln!("-> fetching {target}");
    let page = fetcher.fetch(target).await?;
    let base = Url::parse(&page.url).context("[PF-USE-URL] final url")?;
    run.phase(
        "INDEX",
        &format!("decoded as {} ({} bytes)", page.encoding, page.html.len()),
    );
    eprintln!(
        "-> decoded as {} ({} bytes)",
        page.encoding,
        page.html.len()
    );

    // All scraper::Html work happens in this synchronous block. The parsed
    // document is !Send (tendril stores a Cell), so scoping it here guarantees
    // it is dropped before the first await below — keeping run_with_log's
    // future Send so the GUI server can spawn it on the multi-thread runtime.
    let (family, mut info) = {
        let html = Html::parse_document(&page.html);
        let family = site::detect_family(&html, &base);
        let info = site::extract_metadata(&html, &base, family);
        (family, info)
    };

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
    let detected_count = chapter_list.len();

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
                "[PF-NET-403CF] Cloudflare protection detected on {}",
                page.url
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
        run.set_result(RunResult {
            exit_code: log::EXIT_OK,
            title: info.title.clone(),
            author: info.author.clone(),
            synopsis: info.synopsis.clone(),
            chapter_count: chapter_list.len(),
            ok_count: 0,
            failed_count: 0,
            detected_count,
            cover: None,
            epub_path: PathBuf::new(),
            epub_bytes: 0,
        });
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
            cfg.concurrency,
            cfg.rate
        ),
    );
    eprintln!(
        "-> downloading {} chapters (concurrency {}, rate {} req/s)…",
        chapter_list.len(),
        cfg.concurrency,
        cfg.rate
    );
    // Chapter bodies spill to a temp spool as each download completes instead
    // of accumulating in RAM — the dominant memory win for long novels.
    let spool = Arc::new(spool::Spool::create().context("[PF-EPUB-SPOOL] create chapter spool")?);
    let mut ok_count = 0usize;
    // Indices of the chapters that downloaded OK, for the library record:
    // failed chapters stay out, so the next `--update-novels` retries them.
    let mut ok_indices: Vec<usize> = Vec::new();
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
                ok_indices.push(i);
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
        run.chapter_progress(done, total, &chapter_list[i].title, ok_count, failed);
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
    let folder = cfg.download_folder();
    if let Some(folder) = folder.as_deref() {
        std::fs::create_dir_all(folder).with_context(|| {
            format!(
                "[PF-EPUB-FOLDER] create download folder {}",
                folder.display()
            )
        })?;
    }
    let out = resolve_output(args.output.as_deref(), folder.as_deref(), &book.info.title);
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
    run.set_result(RunResult {
        exit_code: if failed > 0 {
            log::EXIT_PARTIAL
        } else {
            log::EXIT_OK
        },
        title: book.info.title.clone(),
        author: book.info.author.clone(),
        synopsis: book.info.synopsis.clone(),
        chapter_count: book.chapters.len(),
        ok_count,
        failed_count: failed,
        detected_count,
        cover: book.cover.clone(),
        epub_path: out.clone(),
        epub_bytes: size,
    });
    record_in_library(args, &book, &out, &ok_indices, run);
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

/// Remember this novel in the library so `--update-novels` can diff against
/// it later. Keyed by the URL the user gave (falling back to the final page
/// URL); only chapters that downloaded OK are recorded, so a failed chapter
/// is retried by the next update. Chapter URLs merge with any previous
/// record, so a range download (`--from/--to`) does not make the rest of
/// the book look new later. Best effort: a library that cannot be written
/// warns but never fails the run.
fn record_in_library(args: &Args, book: &Book, out: &Path, ok_indices: &[usize], run: &RunLog) {
    let cache_db = args.cache.as_deref().map(|p| {
        if p.is_dir() {
            p.join("cache.redb")
        } else {
            p.to_path_buf()
        }
    });
    let epub_abs = std::path::absolute(out)
        .or_else(|_| std::fs::canonicalize(out))
        .unwrap_or_else(|_| out.to_path_buf());
    let key = args
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(book.info.source_url.as_str())
        .to_string();
    let mut lib = library::Library::load();
    let mut known: Vec<String> = match lib.find(&key) {
        Some(r) => r.chapter_urls.clone(),
        None => Vec::new(),
    };
    let mut seen: std::collections::HashSet<String> = known.iter().cloned().collect();
    for &i in ok_indices {
        let url = book.chapters[i].url.clone();
        if seen.insert(url.clone()) {
            known.push(url);
        }
    }
    lib.upsert(library::NovelRecord {
        url: key,
        title: book.info.title.clone(),
        author: book.info.author.clone(),
        epub_path: epub_abs.to_string_lossy().into_owned(),
        cache_path: cache_db.map(|p| p.to_string_lossy().into_owned()),
        chapter_urls: known,
        updated_at: log::now_epoch(),
    });
    if let Err(e) = lib.save() {
        run.warn(
            "PF-LIB-SAVE",
            &format!("could not save the novel library: {e}"),
        );
    }
}

/// `--update-novels [URL]`: check the library novels (or one given URL)
/// against their sites and download only the chapters that are new. The
/// recorded cache makes the old chapters free; the EPUB is rewritten in
/// place with the full, updated book.
pub(crate) async fn update_novels_flow(args: &Args, run: &RunLog) -> Result<u8> {
    let settings = settings::Settings::load();
    let cfg = Config::resolve(args, &settings);
    let lib = library::Library::load();

    let explicit = args
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    let targets: Vec<library::NovelRecord> = match &explicit {
        Some(u) => lib.find(u).cloned().into_iter().collect(),
        None => lib.novels.clone(),
    };

    // A URL that is not in the library yet: do the ordinary full download,
    // which records the novel for future updates.
    if let Some(u) = &explicit
        && targets.is_empty()
    {
        eprintln!("-> {u} is not in the library yet — downloading it in full");
        run.phase("LIBRARY", &format!("{u} not in library — full download"));
        return run_with_log(args, run).await;
    }
    if targets.is_empty() {
        eprintln!("-> the library is empty — download a novel first, or pass a URL");
        run.phase("LIBRARY", "library is empty");
        run.set_result(RunResult {
            exit_code: log::EXIT_OK,
            title: "Library update".to_string(),
            author: String::new(),
            synopsis: "The library is empty — download a novel first.".to_string(),
            chapter_count: 0,
            ok_count: 0,
            failed_count: 0,
            detected_count: 0,
            cover: None,
            epub_path: PathBuf::new(),
            epub_bytes: 0,
        });
        return Ok(log::EXIT_OK);
    }

    eprintln!("-> checking {} novel(s) for new chapters…", targets.len());
    run.phase(
        "LIBRARY",
        &format!("checking {} novel(s) for new chapters", targets.len()),
    );

    let mut updated = 0usize;
    let mut up_to_date = 0usize;
    let mut failed = 0usize;
    let mut partial = 0usize;
    let mut new_total = 0usize;
    for rec in &targets {
        let label = if rec.title.is_empty() {
            rec.url.clone()
        } else {
            rec.title.clone()
        };
        match update_one_novel(args, &cfg, run, rec).await {
            Ok(None) => up_to_date += 1,
            Ok(Some((n, code))) => {
                updated += 1;
                new_total += n;
                if code != log::EXIT_OK {
                    partial += 1;
                }
            }
            Err(e) => {
                failed += 1;
                let code = log::classify(&e);
                let raw = e
                    .chain()
                    .next()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "update failed".to_string());
                let msg = log::strip_code_marker(&code, &raw);
                run.error(&code, &format!("{label}: {msg}"), Some(&e));
                eprintln!("warn: [{code}] {label}: {e}");
            }
        }
    }

    let mut summary = format!(
        "{updated} updated ({new_total} new chapters), {up_to_date} up to date, {failed} failed"
    );
    if partial > 0 {
        summary.push_str(&format!(", {partial} partial"));
    }
    run.info(&summary);
    eprintln!("OK library update: {summary}");
    // Guarantee a result for the GUI even when no novel was re-downloaded
    // (run_with_log already set one for each novel it ran).
    if updated == 0 {
        run.set_result(RunResult {
            exit_code: if failed > 0 || partial > 0 {
                log::EXIT_PARTIAL
            } else {
                log::EXIT_OK
            },
            title: "Library update".to_string(),
            author: String::new(),
            synopsis: summary,
            chapter_count: new_total,
            ok_count: new_total,
            failed_count: failed + partial,
            detected_count: new_total,
            cover: None,
            epub_path: PathBuf::new(),
            epub_bytes: 0,
        });
    }
    if failed > 0 || partial > 0 {
        Ok(log::EXIT_PARTIAL)
    } else {
        Ok(log::EXIT_OK)
    }
}

/// Check one novel for new chapters; if there are any, run the ordinary
/// pipeline over it (the recorded cache makes the old chapters free) and
/// rewrite its EPUB in place. `Ok(None)` = up to date, `Ok(Some((n, code)))`
/// = updated with n new chapters and the run's exit code.
async fn update_one_novel(
    args: &Args,
    cfg: &Config,
    run: &RunLog,
    rec: &library::NovelRecord,
) -> Result<Option<(usize, u8)>> {
    let fetcher = Arc::new(
        Fetcher::new(
            cfg.rate,
            cfg.concurrency,
            cfg.encoding.clone(),
            cfg.user_agent.clone(),
            cfg.solver_url.clone(),
        )
        .context("[PF-USE-CLIENT] build http client")?,
    );
    eprintln!("-> fetching {}", rec.url);
    let page = fetcher.fetch(&rec.url).await?;
    let base = Url::parse(&page.url).context("[PF-USE-URL] final url")?;
    let family = {
        let html = Html::parse_document(&page.html);
        site::detect_family(&html, &base)
    };
    let chapters = chapters::collect_chapters(&fetcher, &page, family, args.max_pages).await?;
    if chapters.is_empty() {
        if net::looks_like_challenge(&page.html) {
            bail!("[PF-NET-403CF] Cloudflare challenge on {}", page.url);
        }
        bail!("[PF-SITE-NOCHAPS] no chapters found on {}", page.url);
    }
    let label = if rec.title.is_empty() {
        page.url.as_str()
    } else {
        rec.title.as_str()
    };
    let new = library::new_chapters(&chapters, &rec.chapter_urls);
    if new.is_empty() {
        eprintln!("-> {label}: up to date ({} chapters)", chapters.len());
        run.info(&format!(
            "{label}: up to date ({} chapters)",
            chapters.len()
        ));
        return Ok(None);
    }
    eprintln!("-> {label}: {} new chapter(s), updating…", new.len());
    for c in new.iter().take(10) {
        eprintln!("   + {}", c.title);
    }
    if new.len() > 10 {
        eprintln!("   + {} more", new.len() - 10);
    }
    run.phase("LIBRARY", &format!("{label}: {} new chapters", new.len()));
    if args.dry_run {
        run.info(&format!(
            "{label}: {} new chapter(s) (dry run — nothing downloaded)",
            new.len()
        ));
        return Ok(Some((new.len(), log::EXIT_OK)));
    }

    // Rebuild through the ordinary pipeline: the recorded cache (or the
    // shared default cache) makes the old chapters free, the new ones are
    // downloaded, and the EPUB is rewritten at the recorded path.
    let cache = args
        .cache
        .clone()
        .or_else(|| rec.cache_path.as_deref().map(PathBuf::from))
        .or_else(|| Some(default_cache_path()));
    let output = if rec.epub_path.is_empty() {
        None
    } else {
        Some(PathBuf::from(&rec.epub_path))
    };
    let mut job = Args::job(rec.url.clone(), None, None, None, None, cache);
    job.output = output;
    job.verbose = args.verbose;
    job.no_cover = args.no_cover;
    job.max_pages = args.max_pages;
    job.encoding = args.encoding.clone();
    job.rate = args.rate;
    job.concurrency = args.concurrency;
    job.log_dir = args.log_dir.clone();
    job.no_log = args.no_log;
    job.github_token = args.github_token.clone();
    job.solver_host = args.solver_host.clone();
    job.user_agent = args.user_agent.clone();
    let code = run_with_log(&job, run).await?;
    Ok(Some((new.len(), code)))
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

impl Args {
    /// Build an Args for a GUI job (CLI-only flags get inert defaults; the
    /// solver / user-agent / rate / concurrency / folder defaults come from
    /// settings.json, merged in by `run_with_log`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn job(
        url: String,
        folder: Option<PathBuf>,
        rate: Option<f64>,
        from: Option<usize>,
        to: Option<usize>,
        cache: Option<PathBuf>,
    ) -> Args {
        Args {
            url: Some(url),
            gui: false,
            port: 6220,
            no_open: false,
            output: None,
            folder,
            concurrency: None,
            rate,
            from,
            to,
            dry_run: false,
            no_cover: false,
            cache,
            encoding: None,
            max_pages: 100,
            verbose: true,
            version: (),
            check_update: false,
            update: false,
            update_novels: false,
            log_dir: None,
            no_log: false,
            github_token: None,
            solver_host: None,
            user_agent: None,
        }
    }
}

/// Platform data directory for the shared GUI chapter cache (no `dirs` crate).
pub(crate) fn default_cache_path() -> PathBuf {
    let candidate: Option<PathBuf> = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|d| Path::new(&d).join("papyfetch").join("cache.redb"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| {
            Path::new(&h)
                .join("Library")
                .join("Application Support")
                .join("papyfetch")
                .join("cache.redb")
        })
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(|d| Path::new(&d).join("papyfetch").join("cache.redb"))
            .or_else(|| {
                std::env::var_os("HOME").map(|h| {
                    Path::new(&h)
                        .join(".local")
                        .join("share")
                        .join("papyfetch")
                        .join("cache.redb")
                })
            })
    };
    candidate.unwrap_or_else(|| std::env::temp_dir().join("papyfetch-cache.redb"))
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
