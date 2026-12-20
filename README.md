<p align="center">
  <img src="assets/papyfetch_flat_icon.svg" alt="papyfetch" width="120">
</p>

# papyfetch

[![version 0.4.4](https://img.shields.io/badge/version-0.4.4-blue)](CHANGELOG.md)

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
# no URL → the web GUI opens in your browser (the default mode)
papyfetch

# with a URL → download straight to an EPUB
papyfetch "https://freewebnovel.com/novel/becoming-a-russian-oligarch-after-rebirth"
```

The second form writes `Becoming a Russian Oligarch After Rebirth.epub` into
the download folder (`<OS Downloads>/papyfetch` by default; see
[Settings](#settings)).

### Options

| Option | Description |
| --- | --- |
| `--gui` | Open the web GUI in your default browser on a fixed port — the default when no URL is given (see [Web GUI](#web-gui)) |
| `--port <N>` | Port for the web GUI (default: 6220) |
| `--no-open` | Start the web GUI without opening the browser |
| `-o, --output <FILE>` | Output EPUB path (default: `<title>.epub` inside the download folder) |
| `-f, --folder <DIR>` | Download folder for the EPUB, created if missing. A relative `-o` filename is placed inside it; an absolute `-o` wins. Default: `download_folder` in settings.json, else `<OS Downloads>/papyfetch` |
| `-c, --concurrency <N>` | Parallel chapter downloads (default: settings.json, else 4) |
| `--rate <RPS>` | Requests per second per origin (default: settings.json, else 2) |
| `--from <N>` / `--to <N>` | Chapter range, 1-based, inclusive |
| `--dry-run` | Print detected metadata + full chapter list; download nothing |
| `--cache <PATH>` | Embedded redb cache file (ACID, single file); re-runs skip finished work. Pointing it at an old cache *directory* migrates it automatically |
| `--no-cover` | Skip the cover |
| `--encoding <NAME>` | Force a charset (e.g. `gbk`), overriding detection |
| `--max-pages <N>` | Cap chapter-list pagination pages (default: 100; 0 = unlimited) |
| `--verbose` | Per-chapter progress output |
| `-v, --version` | Print the app version and exit |
| `--check-update` | Check GitHub releases for a newer papyfetch and report (no download) |
| `--update` | Download, SHA-256-verify and install the newest papyfetch in place; restart to run it |
| `--update-novels` | Update known novels when their sites have new chapters: re-checks every novel in the library (or just the given URL) and downloads only the new chapters, rewriting the EPUB in place (see [Novel updates](#novel-updates)) |
| `--log-dir <DIR>` | Write the run log here (default: `%LOCALAPPDATA%\papyfetch\logs` on Windows, `~/Library/Logs/papyfetch` on macOS, `$XDG_DATA_HOME/papyfetch/logs` on Linux) |
| `--no-log` | Disable the run log file (errors are still reported in-memory) |
| `--github-token <TOK>` | File a GitHub issue automatically when a run fails (or set `GITHUB_TOKEN`) |
| `--solver-host <URL>` | Flaresolverr-compatible Cloudflare solver endpoint (e.g. `http://host:8191`); default: `solver_host` in settings.json. Without one, a Cloudflare challenge aborts the run |
| `--user-agent <UA>` | User-Agent for all site fetches; default: `user_agent` in settings.json |

### Settings

Persistent defaults live in `settings.json` in the platform config dir —
`%LOCALAPPDATA%\papyfetch\settings.json` on Windows,
`~/Library/Application Support/papyfetch` on macOS, `$XDG_DATA_HOME/papyfetch`
elsewhere (the same folder as the cache and run logs). It stores the Cloudflare
`solver_host`, a custom `user_agent`, the default `download_folder`, and the
default `rate` / `concurrency` / `encoding`. CLI flags override these, and
whatever you set is written back after each run so it persists to the next one.
The web GUI reads and writes the same file (its ⚙ Settings panel), including
the `update_check` toggle (default on). When no `download_folder` is set,
EPUBs go to `<OS Downloads>/papyfetch` (created on demand) — that built-in
default is not written to settings.json, so moving your Downloads folder
later is never baked in.

### Updates

papyfetch checks the GitHub releases itself. `--check-update` reports whether
a newer release exists; `--update` downloads the platform asset, verifies it
against the release's `.sha256` sidecar and replaces the running executable in
place — restart to run the new version. A passive check runs at most once per
24 h (cached in `update-check.json` beside settings.json) and announces each
new version once; `"update_check": false` in settings.json (or the GUI
checkbox) turns it off. The GUI shows the running version in its header and
offers an **Update now** button when a newer release exists.

### Novel updates

Every successful download is recorded in the novel library — `library.json`
in the same config dir as settings.json (URL, title, EPUB path, cache path
and the chapter URLs already downloaded). `--update-novels` uses that record
to bring your EPUBs up to date when the site publishes new chapters:

```sh
# check every novel in the library; download only what is new
papyfetch --update-novels

# check a single novel (an unknown URL is downloaded in full and recorded)
papyfetch --update-novels "https://example.com/novel/my-story"

# see what is new without downloading anything
papyfetch --update-novels --dry-run
```

For each novel the site's current chapter list is diffed against the record.
Chapters you already have are served from the recorded cache (no refetch);
only genuinely new chapters hit the network, and the EPUB is rewritten in
place with the full, updated book. Failed chapters stay out of the record, so
the next `--update-novels` retries them. The web GUI lists the library with
per-novel **Update** buttons and **Update all** (📚 Library card).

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
`PF-EPUB-*`, `PF-UPD-*` self-update, `PF-RUN-*`) so any report can be pinned
to an exact cause.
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

## Web GUI

Prefer a browser to the command line? The web GUI is the default — running
`papyfetch` with no URL starts it:

```sh
papyfetch          # opens http://127.0.0.1:6220 in your browser
papyfetch --gui    # explicit equivalent; --port <N> / --no-open adjust it
```

papyfetch starts a small local web server on a **fixed port**
(`http://127.0.0.1:6220`) and opens it in your default browser. Paste a novel
URL and it runs the exact same pipeline as the CLI, streaming progress live:

- a **phase timeline** — index fetch, site-family detection, chapter-list
  collection, cover, cache, EPUB write;
- a **per-request record** for every HTTP fetch (status, bytes, retries);
- a **per-chapter progress bar** with ok/failed counts;
- and, when the book is done, a **result card** with the novel's title, cover,
  synopsis and chapter count, plus a one-click **EPUB download**.

Notes:

- The port is fixed, not random. Starting `papyfetch --gui` again while one is
  already running just re-opens the existing one; if another program holds the
  port, papyfetch says so instead of picking a random one. Use `--port` to
  choose a different port and `--no-open` to start the server without opening
  a browser.
- The whole UI is embedded in the binary (one self-contained HTML page), so it
  works offline and there are no static files to deploy.
- The server binds to `127.0.0.1` only — it is not exposed to the network.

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

Progress to date — shipped:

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
  a challenge still aborts the run, naming the URL. As of this crawl, 32 of the
  446 tracked sources hit a challenge and 30 sit offline at 403. Remaining: a
  dependency-free native solver ([cfsolve](https://github.com/chris124567/cfsolve)
  — vendored, runs Cloudflare's challenge JS in a native VM over an impersonated
  browser TLS fingerprint) so no sidecar is needed; it drags in a BoringSSL build
  (CMake + C/C++ + libclang), which is why the sidecar shipped first.
- **Proxy support** — crawling through an HTTP/SOCKS proxy is not supported
  in this version. Planned as a `--proxy` flag; the fetcher already owns its
  HTTP client, so wiring it through is small.

## License

MIT