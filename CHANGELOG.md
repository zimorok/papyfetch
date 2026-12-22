# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Planned

- AI harness: LLM-assisted selector detection for unknown sites
- `--proxy` flag for HTTP/SOCKS proxying

## [0.4.11] - 2026-12-20

### Changed

- **README condensed** into a short summary (quick start, feature overview,
  key options, exit codes); the full TODO list is retained. The version badge
  (stale at 0.4.4) now tracks the released version.

## [0.4.10] - 2026-12-20

### Added

- **Novel library + `--update-novels`**: every successful run now records the
  novel (URL, title, EPUB path, cache path, successfully downloaded chapter
  URLs) in `library.json` beside settings.json. `papyfetch --update-novels`
  re-checks every library novel against its site and downloads only the new
  chapters — the recorded cache makes the old ones free — then rewrites the
  EPUB in place. Pass a URL (`papyfetch --update-novels <url>`) to check a
  single novel; an unknown URL is downloaded in full and recorded. Failed
  chapters are left out of the record, so the next update retries them.
  Combine with `--dry-run` to see what is new without downloading.
- **GUI library card**: the web UI lists every downloaded novel (📚 Library)
  with chapter counts, last-update stamps and per-novel **Update** buttons,
  plus **Update all** (`GET /api/library`; update jobs reuse the normal job
  stream with `mode: "update_novels"`).

### Changed

- EPUBs now land in `<OS Downloads>/papyfetch` by default instead of the
  current directory (Windows: `SHGetKnownFolderPath(FOLDERID_Downloads)`, so
  a redirected Downloads folder resolves correctly; macOS: `~/Downloads`;
  Linux: the XDG download dir, else `~/Downloads`). `--folder` and
  `download_folder` in settings.json still win; the built-in default is not
  persisted, so moving the Downloads folder later is never baked in.

## [0.4.9] - 2026-12-17

### Added

- **Update checker + self-update against the GitHub releases**
  (`src/update.rs`). `--check-update` reports whether a newer release exists;
  `--update` downloads the platform asset, verifies it against the release's
  `.sha256` sidecar (releases ship one from 0.4.9 on) and replaces the running
  executable in place — restart to run the new version. Latest-version
  detection takes the highest valid version from the GitHub releases list
  (GitHub's own "latest release" is time-ordered and can lag a parallel
  release), with the rate-limit-free `releases/latest` redirect as fallback.
  A passive check runs at most
  once per 24 h (cached in `update-check.json`) and announces each new version
  once; disable it with `"update_check": false` in settings.json or the GUI
  checkbox. Failures carry `PF-UPD-*` codes (exit 3).
- The GUI shows the running version in its header and footer, and offers an
  update banner with a one-click **Update now** button
  (`GET /api/update/check`, `POST /api/update/apply`).

### Changed

- `-v` / `--version` now print the app version (was `-V`); `--verbose` keeps
  its long form.

## [0.4.8] - 2026-12-17

### Changed

- **GUI cleanup: one place for every option.** The job form's duplicated
  "Save folder" and "Rate limit" inputs are gone — folder, rate,
  concurrency, encoding, solver host and user-agent now live only in the
  Settings panel (settings.json), which every run uses. The per-job form
  keeps just the URL and the optional chapter range.

## [0.4.7] - 2026-12-17

### Changed

- **The web GUI now opens by default.** Running `papyfetch` with no URL starts
  the web UI (and opens the browser tab) instead of printing a usage error.
  `papyfetch <URL>` still downloads from the command line; `--gui` remains as
  an explicit way to request the GUI.

## [0.4.6] - 2026-12-17

### Fixed

- **Chapter lists on TS-LN-theme sites no longer double-count.** These sites
  (e.g. centralnovel.com) list each chapter twice: the reading-page link plus
  a `/pdf/` download stub — a tiny JS redirect page with no readable body,
  which failed extraction with `PF-BODY-NOTFOUND`. The mangastream family
  selector now takes only the direct-child chapter links (`.eplister li > a`),
  and a general guard in `extract_chapters` drops any `/pdf/` stub whose
  reading-page twin is also a candidate — covering the family and generic
  paths alike.

## [0.4.5] - 2026-12-17

### Added

- **Cloudflare challenge solving via a Flaresolverr sidecar** (optional). Point
  `solver_host` at a [Flaresolverr](https://github.com/FlareSolverr/FlareSolverr)
  endpoint — in `settings.json`, via `--solver-host`, or in the GUI settings
  panel. When a fetch hits a Cloudflare challenge (a 403 interstitial, or a 200
  page `looks_like_challenge()` recognises), papyfetch asks the solver to clear
  it (`POST /v1`, `cmd: request.get`) and reuses the returned `cf_clearance`
  cookie **and** the solver's User-Agent for that origin, so chapter fetches ride
  the clearance instead of re-solving. With no solver configured a challenge still
  aborts the run, now naming the URL: `[PF-NET-403CF] Cloudflare protection
  detected on <url>` (exit code 7).
- **`settings.json`** in the platform config dir (next to `cache.redb` and the run
  logs): `%LOCALAPPDATA%\papyfetch\settings.json` on Windows,
  `~/Library/Application Support/papyfetch` on macOS, `$XDG_DATA_HOME/papyfetch`
  elsewhere. Stores the solver host, a custom User-Agent, the default download
  folder, and the default rate / concurrency / encoding. CLI flags take
  precedence, and the effective values are written back after each run so they
  persist. The GUI reads and writes the same file via `GET`/`POST /api/settings`.
- **Configurable User-Agent** (`--user-agent` / `settings.json:user_agent`); the
  previously hardcoded Firefox UA is now only a fallback.
- **GUI settings panel** — a collapsible "⚙ Settings" section on the local web GUI
  to view and edit `settings.json`.

## [0.4.4] - 2026-12-17

### Added

- **App icon** across all surfaces. New `assets/papyfetch_flat_icon.svg`,
  `assets/papyfetch_flat_icon.png`, and `assets/papyfetch_favicon.ico`:
  - The SVG is the logo at the top of `README.md`.
  - The GUI serves the icons from bytes embedded at compile time: `/favicon.ico`
    (browser tab), `/logo.svg` (header logo rendered in the page body), and
    `/icon.png` (the transparent raster app icon, wired as `apple-touch-icon`).
  - The Windows executable now carries an embedded icon via `winres` in
    `build.rs`; Windows requires the `.ico` format for exe icons, so the
    multi-size favicon is embedded.

## [0.4.3] - 2026-12-16

### Added

- **`probe` binary** (`src/bin/probe.rs`). A source-site reachability checker
  built on the crate's real network stack (`net::Fetcher`: reqwest + rustls +
  HTTP/2 + cookies + retries + Cloudflare-challenge detection). Reads a list of
  URLs and reports each as `online` / `redirect` / `offline`, capturing the
  HTTP status, the final URL after redirects, and a sample novel URL. Uses
  `looks_like_challenge()` to tell a hard 403 apart from a Cloudflare
  interstitial. Used to validate the lightnovel-crawler source registry.

## [0.4.2] - 2026-12-10

### Changed

- Release asset filenames now carry the version number:
  `papyfetch-<version>-<platform>` (e.g. `papyfetch-0.4.2-linux-x86_64`,
  `papyfetch-0.4.2-windows-x86_64.exe`), instead of `papyfetch-<platform>`.
- `cargo fmt` applied to the GUI modules; no behavior change.

## [0.4.1] - 2026-12-10

### Added

- **Web GUI (`--gui`).** A single self-contained HTML page is embedded into
  the binary and served by a small axum server on a fixed port
  (`127.0.0.1:6220`, override with `--port`); papyfetch opens it in the
  system default browser (`--no-open` to suppress). Paste a novel URL and the
  same `run_with_log` pipeline the CLI uses runs, streaming progress live over
  Server-Sent Events:
  - a phase timeline (index fetch → site-family detection → chapter-list
    collection → cover → cache → EPUB write),
  - a per-request record for every HTTP fetch (status, byte count, retry
    count) — the "getting data" detail,
  - a per-chapter progress bar with ok/failed counts,
  - and, on success, a result card with the novel's title, cover, synopsis and
    chapter count plus a one-click EPUB download.
- Re-running `papyfetch --gui` while one is already up reuses the existing
  server (opens the browser and exits) instead of failing; a foreign program
  holding the port is reported clearly. No random-port fallback — the port
  stays deterministic.
- Each GUI job writes its own run log (the same always-on log as the CLI) and
  keeps its result in memory so the cover and EPUB are served back to the
  browser (`/api/jobs/<id>/cover`, `/api/jobs/<id>/download`).
- New HTTP endpoints: `POST /api/jobs`, `GET /api/jobs/<id>/events` (SSE),
  `GET /api/jobs/<id>/result`, `GET /api/jobs/<id>/cover`,
  `GET /api/jobs/<id>/download`, `GET /api/ping` and `GET /`.

### Changed

- `run_with_log` is now `pub(crate)` and instrumented with progress events;
  the CLI path and its output are unchanged.
- The process-wide run log is overwritable per job, so library-level progress
  (retries, pagination, cache hits) always lands in the log of the job that is
  currently running.
- `scraper::Html` is scoped so the crawl future is `Send` and the GUI can run
  jobs on the multi-threaded runtime.

### Dependencies

- Added `axum`, `tokio-stream` and `webbrowser`; enabled tokio's `net`
  feature. The GUI server adds ~1 MB to the release binary.

## [0.4.0] - 2026-12-10

### Changed

- **EPUB assembly rewritten as a streaming writer.** `epub-builder` (which
  buffered the entire package in RAM behind a private zip backend) is gone;
  `src/epub.rs` now drives `zip::ZipWriter` directly behind a 64 KB write
  buffer (the zip crate does no internal buffering — without it every small
  deflate chunk became its own `WriteFile` syscall). Chapter bodies are read
  from the on-disk spool one at a time and written straight into the archive;
  the four package documents are rendered one at a time and dropped. Peak
  memory during EPUB writing no longer scales with book length.
- **Chapter spool is a single append-only temp file.** One file per chapter
  cost ~1 s of kernel time per 1,500-chapter run (NTFS create/delete churn);
  appending to one file and seeking back by recorded offset cuts that to
  ~0.03 s (microbenchmark). Spooled bodies are freed from RAM as soon as each
  download completes.
- **Dependency diet:** `epub-builder` (+ `zopfli`, `chrono`, `time`, and its
  transitive tree) replaced by `zip` with only the `deflate-flate2-zlib-rs`
  feature. Release binary shrinks ~430 KB; the `time`/`chrono` crates are no
  longer compiled at all.
- **CPU:** compression now uses the `zlib-rs` backend (vectorised deflate),
  and escaping avoids allocation entirely for strings with no special
  characters (`Cow`-based single-pass escapers).

### Added

- **Deterministic zip timestamps:** every entry in a run shares one captured
  UTC stamp, replacing 0.3.0's per-entry wall-clock stamps (which spread
  across seconds and broke byte-reproducibility). Re-running over the same
  input now produces byte-identical EPUBs apart from that stamp.
- Byte-exact fidelity tests for the hand-rolled package writer: entry order,
  manifest/spine/guide format, `upon` template whitespace debris, NCX
  playOrder nesting, nav `<ol>`/`<ul>` output, and the missing-content
  fallback — all verified against a real 0.3.0 artifact (1,507/1,507 entries
  byte-identical after the change).

## [0.3.0] - 2026-12-09

### Added

- Always-on, human-readable run log (`src/log.rs`). Every run writes a text
  file under the platform logs directory (override with `--log-dir`, disable
  with `--no-log`) recording the app version, embedded git commit, OS and
  architecture, the full command line with the GitHub token masked, the
  target URL, a phase timeline, every HTTP request, per-chapter results, and
  a summary with chapter counts, an error-code histogram, the output EPUB and
  the exit code. The log is retained across runs (newest 20 kept).
- Stable `PF-<DOMAIN>-<CODE>` error identifiers emitted at every failure
  site (`PF-NET-*`, `PF-SITE-*`, `PF-CH-*`, `PF-CACHE-*`, `PF-EPUB-*`,
  `PF-RUN-*`), so any report pins an error to an exact cause. Codes are also
  the hook points the planned AI harness will reuse.
- Automatic error report: on any non-zero exit the error, the run-log path
  and the code histogram are printed, and papyfetch offers to file a GitHub
  issue pre-filled with the log tail. `--github-token` (or `GITHUB_TOKEN`)
  files it through the API; otherwise a prefilled issue URL is printed.
- Panic hook: a panic (including one inside a chapter task) is captured into
  the run log with a backtrace and a `PF-RUN-PANIC` code instead of vanishing.
- Explicit Cloudflare-challenge detection (`PF-NET-403CF`): a challenge page
  that yields no chapters is now named as such rather than reported as a
  silent empty result.
- `build.rs` embeds the git commit (with a `-dirty` marker) into the binary
  for the log header.
- Exit-code taxonomy: `0` success, `1` partial chapter failure, `2` usage,
  `3` network, `4` extraction, `5` cache, `6` EPUB write, `7` Cloudflare
  challenge, `101` panic, `130` interrupted.

### Changed

- HTTP errors are classified (DNS / timeout / connect / 404 / 410 / 429 /
  5xx / Cloudflare) and carry their code; every request is logged with its
  status, byte count and attempt number.
- Chapter-list pagination records why it stopped short: declared-page stall
  (`PF-SITE-PAGESTALL`), a failed list page (`PF-SITE-LISTPAGE`), or the
  `--max-pages` cap (`PF-SITE-MAXPAGES`).

## [0.2.0] - 2026-12-09

### Added

- redb-backed chapter cache (`--cache`): one embedded, ACID database file
  replaces the per-chapter hash-named file cache — atomic writes, no
  partial-file corruption, ~20x faster cache writes in a 1,496-chapter
  benchmark.
- Cross-process single flight: concurrent papyfetch processes sharing a
  cache coordinate per URL with TTL claims; duplicates wait for the stored
  result instead of refetching.
- Automatic legacy migration: `--cache <dir>` pointing at a pre-0.2 cache
  directory imports its chapters into `<dir>/cache.redb`.

### Fixed

- Partial chapter failures now exit with code 1 (the EPUB is still written),
  so scripts and server-mode orchestrators can detect them.

## [0.1.0] - 2026-12-09

Initial release.

### Added

- Generic novel crawler: paste any novel URL, get an EPUB — pure Rust, no
  per-site plugins, no external binaries.
- Site-family presets (freewebnovel, madara, wordpress-dashbox, novelfull,
  novelmtl, novelpub, mangastream, blogger) plus a generic heuristic
  fallback for unknown sites.
- Metadata extraction cascade: JSON-LD → family selectors → OpenGraph →
  generic tags (title, author, synopsis, cover, language).
- Chapter-list detection with pagination (declared `data-total-page` loops,
  `rel=next` chains), chapter-number parsing including CJK `第N章` forms,
  and automatic newest-first list flipping.
- Concurrent chapter downloads with per-origin rate limiting, cookie store,
  and retry with backoff on 429/5xx.
- Charset decoding cascade: forced `--encoding` → Content-Type → meta
  sniff → chardetng statistical detection → UTF-8.
- Text cleaner: ad/navigation/script removal, invisible-Unicode stripping,
  paragraph preservation, lazy-loaded image support.
- EPUB assembly: cover page, title page, inline table of contents,
  per-chapter XHTML, optional volume grouping, deterministic UUID, pure-Rust
  zip backend.
- CLI: `--dry-run`, `--from/--to` chapter ranges, `--cache` resume,
  `-o/--output`, `-f/--folder`, `--rate`, `--concurrency`, `--encoding`,
  `--no-cover`, `--max-pages`, `--verbose`.

### Verified

- End-to-end run against freewebnovel.com: 1496/1496 chapters, 0 failures,
  valid 5.6 MB EPUB.
- 21 unit tests (cleaner, chapter ordering, metadata extraction, decoding
  chain, output-path resolution).