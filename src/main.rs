//! papyfetch — paste a novel URL, get an EPUB.
//!
//! Pipeline: fetch landing page -> detect site family -> extract metadata
//! (JSON-LD / family / OpenGraph / generic) -> collect the chapter list
//! (family selector or generic link scoring, with pagination) -> download +
//! clean chapters concurrently -> assemble the EPUB. Cleaned chapters are
//! cached in an embedded redb file so a re-run after a failure resumes
//! instead of refetching, and concurrent processes single-flight shared URLs.

mod cache;
mod chapters;
mod clean;
mod content;
mod epub;
mod model;
mod net;
mod site;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use scraper::Html;
use tokio::task::JoinSet;
use url::Url;

use cache::Cache;
use model::{Book, Chapter, ChapterBody, NovelInfo};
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
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let fetcher = Arc::new(Fetcher::new(args.rate, args.concurrency, args.encoding)?);
    let started = Instant::now();

    eprintln!("-> fetching {}", args.url);
    let page = fetcher.fetch(&args.url).await?;
    let base = Url::parse(&page.url).context("final url")?;
    let html = Html::parse_document(&page.html);
    eprintln!(
        "-> decoded as {} ({} bytes)",
        page.encoding,
        page.html.len()
    );

    let family = site::detect_family(&html, &base);
    eprintln!(
        "-> site family: {}",
        family.map(|f| f.name).unwrap_or("generic (heuristic path)")
    );

    let mut info: NovelInfo = site::extract_metadata(&html, &base, family);
    info.source_url = page.url.clone();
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

    let mut chapter_list =
        chapters::collect_chapters(&fetcher, &page, family, args.max_pages).await?;
    eprintln!("-> chapters detected: {}", chapter_list.len());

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
                "empty chapter range {}..={} of {}",
                from + 1,
                to,
                chapter_list.len()
            );
        }
        let sliced: Vec<Chapter> = chapter_list.drain(from..to).collect();
        chapter_list = sliced;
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
        return Ok(());
    }

    let cover = if args.no_cover {
        None
    } else {
        match info.cover_url.as_deref() {
            Some(u) => match fetcher.fetch_bytes(u).await {
                Ok((bytes, mime)) => {
                    eprintln!("-> cover: {} bytes ({mime})", bytes.len());
                    Some((bytes, mime))
                }
                Err(e) => {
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
            let c = Arc::new(Cache::open(&db_path)?);
            if let Some(dir) = legacy_dir {
                let n = c.import_legacy(&chapter_list, &dir)?;
                if n > 0 {
                    eprintln!("-> migrated {n} chapters from legacy file cache");
                }
            }
            eprintln!(
                "-> cache: {} ({} chapters stored)",
                db_path.display(),
                c.len()?
            );
            Some(c)
        }
    };

    eprintln!(
        "-> downloading {} chapters (concurrency {}, rate {} req/s)…",
        chapter_list.len(),
        args.concurrency,
        args.rate
    );
    let mut bodies: Vec<Option<ChapterBody>> = vec![None; chapter_list.len()];
    let mut failed = 0usize;
    let mut set: JoinSet<(usize, Result<String>)> = JoinSet::new();
    for (i, ch) in chapter_list.iter().enumerate() {
        let fetcher = fetcher.clone();
        let ch = ch.clone();
        let cache = cache.clone();
        let verbose = args.verbose;
        set.spawn(async move {
            let r = download_clean(&fetcher, &ch, family, cache.as_deref(), verbose).await;
            (i, r)
        });
    }
    let total = chapter_list.len();
    let mut done = 0usize;
    while let Some(joined) = set.join_next().await {
        let (i, r) = joined.context("chapter task panicked")?;
        done += 1;
        match r {
            Ok(html) => bodies[i] = Some(ChapterBody { html }),
            Err(e) => {
                failed += 1;
                eprintln!("warn: [{}] {}: {e}", i + 1, chapter_list[i].title);
            }
        }
        if args.verbose || done.is_multiple_of(25) || done == total {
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
        bodies,
    };
    if let Some(folder) = args.folder.as_deref() {
        std::fs::create_dir_all(folder)
            .with_context(|| format!("create download folder {}", folder.display()))?;
    }
    let out = resolve_output(
        args.output.as_deref(),
        args.folder.as_deref(),
        &book.info.title,
    );
    epub::build_epub(&book, &out)?;
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "OK wrote {} ({} bytes; {}/{} chapters ok, {} failed) in {:.0}s",
        out.display(),
        size,
        book.completed_count(),
        book.chapters.len(),
        failed,
        started.elapsed().as_secs_f64()
    );
    if failed > 0 {
        eprintln!(
            "   re-run to retry; pass --cache <path> to keep the {} successful chapters",
            book.completed_count()
        );
        // Non-zero exit so orchestrators (scripts, server mode) can detect
        // partial failures even though the EPUB was still written.
        std::process::exit(1);
    }
    Ok(())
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
    if let Some(html) = cache.get(&ch.url)? {
        if verbose {
            eprintln!("   cache hit: {}", ch.title);
        }
        return Ok(html);
    }
    let mut owned = cache.claim(&ch.url)?;
    if !owned {
        // Someone else is fetching it: poll for their result, stealing the
        // claim if their process dies (claim goes stale past the TTL).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Some(html) = cache.get(&ch.url)? {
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
    cache.put(&ch.url, &body)?;
    let _ = cache.release(&ch.url);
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
        bail!("no content container found");
    };
    let body = clean::extract_contents(&container, &cbase);
    if body.trim().is_empty() {
        bail!("content container produced no text");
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
}
