# papyfetch

[![version 0.3.0](https://img.shields.io/badge/version-0.3.0-blue)](CHANGELOG.md)

**Paste a novel URL, get an EPUB.**

papyfetch is a single-purpose, pure-Rust web crawler. Give it the URL of an
online novel — the landing page that lists the chapters — and it downloads
every chapter, cleans the text, and assembles an EPUB containing the title,
author, cover, synopsis, and a navigable table of contents. No per-site
plugins, no external binaries: one Rust program.


## How it works

1. **Fetch & decode** — async HTTP (tokio + reqwest) with a cookie store,
   browser user-agent, per-origin rate limiting, and automatic retry with
   backoff on 429/5xx. Text is decoded through a charset cascade: explicit
   `--encoding` → HTTP `Content-Type` → `<meta charset>` sniff → statistical
   detection (chardetng) → UTF-8, so legacy encodings (GBK, Shift-JIS, …)
   work too.
2. **Site detection** — known site *families* are applied as inert selector
   presets; unknown sites fall through to generic heuristics.
3. **Metadata** — title / author / synopsis / cover are extracted through a
   priority cascade: JSON-LD (schema.org `Book`) → family selectors →
   OpenGraph → generic `<title>`/`<h1>`/meta tags. First non-empty value
   wins per field.
4. **Chapter list** — family selector, or generic link scoring (chapter
   keywords + digits + URL patterns, grouped by URL path prefix, largest
   coherent group wins). Pagination follows the site's declared page count
   (`data-total-page` & friends) or `rel=next` links. Chapter numbers are
   parsed (including CJK `第N章` forms) and newest-first lists are flipped
   automatically.
5. **Download & clean** — chapters download concurrently (bounded); the
   story container is located via family selector → common selectors →
   density scoring (text mass minus link text, boilerplate-class penalty).
   The cleaner strips ads, navigation, scripts, invisible Unicode, and
   reader chrome while preserving paragraphs, lazy-loaded images, and
   emphasis.
6. **EPUB assembly** — cover page, title page, inline table of contents, one
   XHTML file per chapter, optional volume grouping, deterministic UUID.
   Hand-rolled streaming writer on the pure-Rust `zip` crate — every entry is
   compressed and flushed to disk as it is produced, so peak memory stays flat
   regardless of book length. Nothing external is shelled out.

## Build

Requires a recent stable Rust toolchain (edition 2024, i.e. 1.85+).

```sh
git clone https://github.com/zimorok/papyfetch.git
cd papyfetch
cargo build --release
# binary: target/release/papyfetch  (papyfetch.exe on Windows)
```

## Usage

```sh
papyfetch "https://freewebnovel.com/novel/becoming-a-russian-oligarch-after-rebirth"
```

writes `Becoming a Russian Oligarch After Rebirth.epub` into the current
directory.

### Options

| Option | Description |
| --- | --- |
| `-o, --output <FILE>` | Output EPUB path (default: `<title>.epub`) |
| `-f, --folder <DIR>` | Download folder for the EPUB, created if missing. A relative `-o` filename is placed inside it; an absolute `-o` wins |
| `-c, --concurrency <N>` | Parallel chapter downloads (default: 4) |
| `--rate <RPS>` | Requests per second per origin (default: 2) |
| `--from <N>` / `--to <N>` | Chapter range, 1-based, inclusive |
| `--dry-run` | Print detected metadata + full chapter list; download nothing |
| `--cache <PATH>` | Embedded redb cache file (ACID, single file); re-runs skip finished work. Pointing it at an old cache *directory* migrates it automatically |
| `--no-cover` | Skip the cover |
| `--encoding <NAME>` | Force a charset (e.g. `gbk`), overriding detection |
| `--max-pages <N>` | Cap chapter-list pagination pages (default: 100; 0 = unlimited) |
| `-v, --verbose` | Per-chapter progress output |
| `--log-dir <DIR>` | Write the run log here (default: `%LOCALAPPDATA%\papyfetch\logs` on Windows, `~/Library/Logs/papyfetch` on macOS, `$XDG_DATA_HOME/papyfetch/logs` on Linux) |
| `--no-log` | Disable the run log file (errors are still reported in-memory) |
| `--github-token <TOK>` | File a GitHub issue automatically when a run fails (or set `GITHUB_TOKEN`) |

### Error reporting

Every run writes a human-readable log file — app version, embedded git
commit, OS/architecture, the full command line (token masked), the target
URL, a phase timeline, every HTTP request, and a summary with chapter
counts, an error-code histogram, the output EPUB and the exit code:

```text
========================================
papyfetch run log
========================================
run_id:    6f2b…
started:   2026-12-09T05:20:31Z (all event times are UTC)
app:       papyfetch 0.3.0 (commit 46d7dfe)
os:        windows x86_64
args:      papyfetch https://example.test/novel --cache .cache
url:       https://example.test/novel
----------------------------------------
[13:20:31.204] PHASE  INDEX   fetching https://example.test/novel
[13:20:33.011] REQ     https://example.test/novel — 200 (412331 bytes, attempt 1)
[13:20:41.882] WARN    PF-SITE-NOFAMILY  no signature match — generic heuristics
[13:21:02.117] ERROR   PF-CH-429  chapter 42: [PF-NET-429] …: HTTP 429 Too Many Requests
----------------------------------------
summary
----------------------------------------
chapters:  41 ok, 1 failed
codes:     PF-CH-429 x1, PF-SITE-NOFAMILY x1
epub:      novel.epub (2140881 bytes)
exit:      1 — partial chapter failure (EPUB still written)
```

Every failure carries a stable `PF-<DOMAIN>-<CODE>` identifier (`PF-NET-*`
network, `PF-SITE-*` extraction, `PF-CH-*` per chapter, `PF-CACHE-*`,
`PF-EPUB-*`, `PF-RUN-*`) so any report can be pinned to an exact cause.
When a run ends non-zero, the error, the log path and the codes are printed
automatically, and papyfetch offers to file a GitHub issue pre-filled with
the log tail:

```text
error: [PF-SITE-NOCHAPS] no chapters found on the page
log:   C:\Users\you\AppData\Local\papyfetch\logs\run-20261209-052031-6f2b9c1a.log
codes: PF-SITE-NOCHAPS x1
create a GitHub issue for this? [y/N]
```

Answering `y` files the issue via the API when a token is available
(`--github-token` or `GITHUB_TOKEN`); otherwise a prefilled issue URL is
printed. Exit codes: `0` success, `1` partial chapter failure, `2` usage,
`3` network, `4` extraction, `5` cache, `6` EPUB write, `7` Cloudflare
challenge detected, `101` panic, `130` interrupted.

### Examples

```sh
# Inspect before committing: what was detected, how many chapters, in what order?
papyfetch --dry-run "<novel URL>"

# Download into a specific folder under a custom name
papyfetch -f "D:\Books" -o "my-novel.epub" "<novel URL>"

# Only chapters 100–200, politely, resumable
papyfetch --from 100 --to 200 --cache .cache --rate 1 "<novel URL>"

# A Chinese site that serves GBK without declaring it properly
papyfetch --encoding gbk "<novel URL>"
```

## Tips

- **Start with `--dry-run`.** It validates the chapter count against the
  site's own declared total, and lets you check order and titles before a
  long download.
- **Use `--cache` for long books.** Cleaned chapters are stored in a single
  embedded redb file (atomic writes — no partial chapters) as they finish, so
  an interrupted run — or chapters that fail with HTTP 429 — can be completed
  by re-running the exact same command; only the missing ones are fetched.
  Concurrent runs sharing one cache also coordinate per URL: when two users
  fetch the same novel, only one process hits the site and the other takes
  the stored result. A pre-0.2 cache *directory* passed to `--cache` is
  migrated into the database file automatically.
- **Be polite with `--rate`.** The 2 req/s default is safe on most sites.
  Some (the freewebnovel family) start answering 429 above ~3 req/s, and the
  retry backoff makes "fast" runs slower than polite ones.
- **Unreadable chapters are skipped, not fatal.** A page with no recognizable
  story container is reported as failed and gets a placeholder; the rest of
  the book still builds.

## Site support

The idea behind papyfetch is to remove the dependence on site-specific
crawlers entirely. For any URL it tries to detect the page's HTML structure
on its own and extract the relevant information — title, author, chapter
list, cover, synopsis, language — with per-family presets acting only as a
precision boost for known templates.

Selector presets ship for these families (detected automatically):

| Family | Recognizes |
| --- | --- |
| `freewebnovel` | freewebnovel.com and template mirrors |
| `madara` | WordPress sites running the Madara theme |
| `wordpress-dashbox` | WordPress installs using the dashbox chapter template |
| `novelfull` | NovelFull and its many clones |
| `novelmtl` | NovelMTL-style chapter-list sites |
| `novelpub` | NovelPub-style sites |
| `mangastream` | MangaStream-template sites |
| `blogger` | any `*.blogspot.com` |

Everything else works through the generic heuristics described above — the
presets only make known sites faster and more precise. Adding a new family
is ~10 lines of inert data in `src/site.rs`, no code.

## TODO List

- **AI harness** — wire an OpenAI-compatible API endpoint into the detection
  pipeline: when the generic heuristics are uncertain (ambiguous chapter
  list, no story container found), the page structure is sent to the model,
  which proposes the right selectors. Confirmed presets then live as ordinary
  site-family data, so unknown sites get supported without shipping
  per-site code.
- **GUI & server mode** — a small HTTP API (submit URL → poll job → download
  EPUB) plus a web UI, so papyfetch can be deployed on a server and used
  from anywhere, not just a local machine.
- **Cloudflare-protected sites** — the challenge page parses as a valid page
  that contains no chapters; as of 0.3.0 that failure is named explicitly
  (`PF-NET-403CF` instead of a silent "0 chapters"). A Cloudflare-bypass
  proxy would fix it outright but requires external tooling; to be
  implemented in a future version.
- **Proxy support** — crawling through an HTTP/SOCKS proxy is not supported
  in this version. Planned as a `--proxy` flag; the fetcher already owns its
  HTTP client, so wiring it through is small.

## Versioning

Current version: **0.3.0** — history in [CHANGELOG.md](CHANGELOG.md).
The version in `Cargo.toml` is the single source of truth; the binary
reports it via `papyfetch --version`; releases are tagged `vX.Y.Z`.

Versioning rules (x.y.z):

- **z** (patch) — bumped for any minor improvement: bug fixes, small
  tweaks, documentation, dependency updates.
- **y** (minor) — bumped for any major improvement: new features or
  significant reworks (e.g. 0.1.0 → 0.2.0 for the redb cache).
- **x** (major) — reserved for breaking changes to the CLI or output.

## License

MIT