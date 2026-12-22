<p align="center">
  <img src="assets/papyfetch_flat_icon.svg" alt="papyfetch" width="120">
</p>

# papyfetch

[![version 0.4.11](https://img.shields.io/badge/version-0.4.11-blue)](CHANGELOG.md)

**Paste a novel URL, get an EPUB.**

papyfetch is a single-purpose, pure-Rust web crawler: give it the URL of an
online novel and it downloads every chapter, cleans the text, and assembles an
EPUB with title, author, cover, synopsis, and a navigable table of contents.
No per-site plugins, no external binaries — one Rust program. Running
`papyfetch` with no URL opens a local web GUI that runs the same pipeline.

## Quick start

Requires a recent stable Rust toolchain (edition 2024, i.e. 1.85+).

```sh
cargo build --release          # binary: target/release/papyfetch

papyfetch "https://freewebnovel.com/novel/becoming-a-russian-oligarch-after-rebirth"
# → <OS Downloads>/papyfetch/Becoming a Russian Oligarch After Rebirth.epub

papyfetch                      # no URL → web GUI on http://127.0.0.1:6220
papyfetch --update-novels      # refresh every library novel with new chapters
papyfetch --dry-run "<url>"    # preview metadata + chapter list, download nothing
```

## What it does

- **Fetch & decode** — async HTTP (tokio + reqwest) with per-origin rate
  limiting and retry/backoff; a charset cascade (explicit → Content-Type →
  meta sniff → statistical detection → UTF-8) so legacy encodings (GBK,
  Shift-JIS, …) work too.
- **Site detection** — known site *families* apply inert selector presets;
  unknown sites fall through to generic heuristics (chapter-link scoring,
  body density scan, pagination following, CJK chapter-number parsing).
  Selector presets ship for: `freewebnovel` (+ mirrors), `madara` (WordPress),
  `wordpress-dashbox`, `novelfull` (+ clones), `novelmtl`, `novelpub`,
  `mangastream`, `blogger` (`*.blogspot.com`). Adding a family is ~10 lines
  of data in `src/site.rs`, no code.
- **EPUB out** — cover page, title page, inline TOC, one XHTML file per
  chapter, optional volume grouping, deterministic UUID; a hand-rolled
  streaming zip writer keeps peak memory flat on long books.
- **Resumable & polite** — a single redb cache file stores cleaned chapters
  as they finish; re-runs skip finished work, concurrent runs coordinate per
  URL, and unreadable chapters get placeholders instead of aborting the book.
- **Keep novels current** — every successful download is recorded in a novel
  library (`library.json`); `--update-novels` diffs the site's chapter list,
  downloads only the new chapters, and rewrites the EPUB in place. Failed
  chapters stay out of the record, so the next update retries them. The web
  GUI lists the library (📚) with per-novel **Update** buttons and
  **Update all**.
- **Self-updating** — `--check-update` reports newer GitHub releases;
  `--update` downloads, SHA-256-verifies, and installs in place.
- **Always-on logging** — every run writes a human-readable log (timeline,
  every request, error-code histogram, exit code). Failures carry stable
  `PF-*` codes and offer a pre-filled GitHub issue.

## Key options

`papyfetch --help` lists everything; these are the ones you will use most:

| Option | Description |
| --- | --- |
| `-o, --output <FILE>` / `-f, --folder <DIR>` | Output EPUB / download folder (default: `<OS Downloads>/papyfetch`, created on demand) |
| `--from <N>` / `--to <N>` | Chapter range, 1-based, inclusive |
| `--dry-run` | Print detected metadata + full chapter list; download nothing |
| `--cache <PATH>` | Embedded redb cache file; re-runs resume instead of refetching |
| `--rate <RPS>` / `-c, --concurrency <N>` | Requests per second per origin / parallel downloads (defaults: 2 / 4) |
| `--encoding <NAME>` | Force a charset (e.g. `gbk`), overriding detection |
| `--update-novels [URL]` | Update library novels (or one URL) with new chapters; combine with `--dry-run` to preview |
| `--solver-host <URL>` | Flaresolverr-compatible endpoint that clears Cloudflare challenges |
| `--check-update` / `--update` | Check for / install the newest release |

Persistent defaults (solver host, user agent, download folder, rate,
concurrency, encoding, update-check toggle) live in `settings.json` in the
platform config dir — shared with the GUI's ⚙ Settings panel; CLI flags
override them and effective values persist after each run. The built-in
`<OS Downloads>/papyfetch` default is never written to settings.json, so
moving your Downloads folder later is not baked in.

The web GUI binds a **fixed port** (`127.0.0.1:6220`, not the network) and
streams the same phases/requests/progress as the CLI over SSE, ending in a
result card with a one-click EPUB download. The UI is embedded in the binary
— no static files, works offline.

**Exit codes:** `0` ok · `1` partial chapter failure (EPUB still written) ·
`2` usage · `3` network · `4` extraction · `5` cache · `6` EPUB write ·
`7` Cloudflare challenge · `101` panic · `130` interrupted.

## TODO List

Progress to date — shipped:

- **0.4.10** — novel library (`library.json`) + `--update-novels`: update
  known novels when their sites publish new chapters, EPUBs rewritten in
  place; GUI 📚 Library card; EPUBs default to `<OS Downloads>/papyfetch`.
- **0.4.2–0.4.9** — versioned release assets, `probe` source-registry
  reachability checker, app icon on all surfaces, Flaresolverr Cloudflare
  solver + `settings.json`, TS-LN chapter-list double-count fix, the web GUI
  as the default mode, the settings panel as the single source of options,
  and GitHub self-update with SHA-256 sidecar verification.
- **0.4.1** — web GUI (`--gui`): fixed-port local server, live progress over
  SSE (phase timeline, per-request detail, per-chapter bar), success card with
  title/cover/synopsis/chapter count, one-click EPUB download.
- **0.4.0** — streaming EPUB writer (hand-rolled zip), single-file chapter
  spool; peak memory down ~35% on long books.
- **0.3.0** — always-on human-readable run log, stable `PF-*` error codes,
  automatic failure report + GitHub issue offer.
- **0.2.0** — redb embedded cache with cross-process single-flight claims and
  legacy file-cache migration.
- **0.1.x** — generic URL → EPUB crawler: site-family detection, chapter-list
  extraction + pagination, body density scan, cover/synopsis metadata.

Remaining:

- **AI harness** — wire an OpenAI-compatible API endpoint into the detection
  pipeline: when the generic heuristics are uncertain (ambiguous chapter
  list, no story container found), the page structure is sent to the model,
  which proposes the right selectors. Confirmed presets then live as ordinary
  site-family data, so unknown sites get supported without shipping
  per-site code.
- **Remote / server deployment** — the local web GUI shipped in 0.4.1
  (`--gui`, fixed port, opens your browser). What remains is running papyfetch
  on a server and reaching it from anywhere (binding beyond `127.0.0.1`,
  auth, multiple users), not just a local machine.
- **Cloudflare-protected sites** — solved since 0.4.5 with an optional
  [Flaresolverr](https://github.com/FlareSolverr/FlareSolverr) sidecar: set
  `solver_host` (in `settings.json`, `--solver-host`, or the GUI ⚙ Settings
  panel) and papyfetch clears a challenge on `PF-NET-403CF`, then reuses the
  returned `cf_clearance` cookie **and** the solver's User-Agent for that origin,
  so chapter fetches ride the clearance instead of re-solving. Without a solver,
  a challenge still aborts the run, naming the URL. As of the 2026-12-20
  crawl, 39 of the 446 tracked sources hit a challenge and 39 sit offline at
  403. Remaining: a dependency-free native solver
  ([cfsolve](https://github.com/chris124567/cfsolve)
  — vendored, runs Cloudflare's challenge JS in a native VM over an impersonated
  browser TLS fingerprint) so no sidecar is needed; it drags in a BoringSSL build
  (CMake + C/C++ + libclang), which is why the sidecar shipped first.
- **Proxy support** — crawling through an HTTP/SOCKS proxy is not supported
  in this version. Planned as a `--proxy` flag; the fetcher already owns its
  HTTP client, so wiring it through is small.

## License

MIT