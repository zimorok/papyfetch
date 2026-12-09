# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Planned

- AI harness: LLM-assisted selector detection for unknown sites
- GUI & server mode (HTTP API + web UI)
- Cloudflare bypass support
- `--proxy` flag for HTTP/SOCKS proxying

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