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