//! Always-on human-readable run log + the PF-* error-code taxonomy.
//!
//! Every run writes a text log under the platform logs directory holding:
//! app version + commit, OS/arch, masked CLI args, the target URL, a phase
//! timeline, per-request records, per-chapter results, and a summary with an
//! error-code histogram and the exit code. Failures carry stable codes
//! (`PF-NET-429`, `PF-SITE-NOCHAPS`, …) embedded in anyhow context as
//! `[PF-XXX]`; [`classify`] falls back to string heuristics for unmarked
//! errors. [`install_panic_hook`] routes panics (with backtrace) into the
//! log too.
//!
//! The log is best-effort: when the file cannot be created, events keep
//! accumulating in a capped in-memory mirror so error reporting still works
//! (`--no-log` runs in this mode from the start).

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, Once, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Error;
use serde::Serialize;
use tokio::sync::broadcast;

/// Exit-code taxonomy (documented in README "Error reporting").
pub const EXIT_OK: u8 = 0;
pub const EXIT_PARTIAL: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_NET: u8 = 3;
pub const EXIT_EXTRACT: u8 = 4;
pub const EXIT_CACHE: u8 = 5;
pub const EXIT_EPUB: u8 = 6;
pub const EXIT_CF: u8 = 7;
pub const EXIT_PANIC: u8 = 101;
pub const EXIT_INTERRUPT: u8 = 130;

pub fn exit_meaning(code: u8) -> &'static str {
    match code {
        EXIT_OK => "success",
        EXIT_PARTIAL => "partial chapter failure (EPUB still written)",
        EXIT_USAGE => "usage error",
        EXIT_NET => "network fatal",
        EXIT_EXTRACT => "extraction fatal (no chapters found)",
        EXIT_CACHE => "cache fatal",
        EXIT_EPUB => "epub write fatal",
        EXIT_CF => "cloudflare challenge detected",
        EXIT_PANIC => "panic",
        EXIT_INTERRUPT => "interrupted (Ctrl-C)",
        _ => "unknown",
    }
}

/// Map a top-level error code to its exit code. Per-chapter failures never
/// reach this (they are counted and exit [`EXIT_PARTIAL`]).
pub fn exit_for_code(code: &str) -> u8 {
    if code.starts_with("PF-NET-403CF") || code == "PF-CF" {
        EXIT_CF
    } else if code.starts_with("PF-NET")
        || code.starts_with("PF-DECODE")
        || code.starts_with("PF-UPD")
    {
        EXIT_NET
    } else if code.starts_with("PF-SITE") {
        EXIT_EXTRACT
    } else if code.starts_with("PF-CACHE") {
        EXIT_CACHE
    } else if code.starts_with("PF-EPUB") {
        EXIT_EPUB
    } else if code.starts_with("PF-USE") {
        EXIT_USAGE
    } else if code.starts_with("PF-RUN-PANIC") {
        EXIT_PANIC
    } else if code.starts_with("PF-RUN-INTERRUPT") {
        EXIT_INTERRUPT
    } else {
        EXIT_PARTIAL
    }
}

const COMMIT: &str = env!("PAPYFETCH_COMMIT");
const VERSION: &str = env!("CARGO_PKG_VERSION");
const KEEP_LOGS: usize = 20;
const MEM_CAP: usize = 500;
const EVENTS_CAP: usize = 5000;

// ── Timestamps (pure std: epoch → UTC civil date) ────────────────────────

pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Full UTC stamp, e.g. `2026-12-09T05:20:31Z`.
pub fn utc_stamp(epoch: u64) -> String {
    let days = (epoch / 86_400) as i64;
    let tod = epoch % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        tod / 3_600,
        (tod % 3_600) / 60,
        tod % 60
    )
}

/// Time-of-day with milliseconds, e.g. `13:05:01.234` (UTC).
fn time_of_day(epoch_ms: u64) -> String {
    let tod = epoch_ms % 86_400_000;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        tod / 3_600_000,
        (tod % 3_600_000) / 60_000,
        (tod % 60_000) / 1_000,
        tod % 1_000
    )
}

/// Days-since-epoch → (year, month, day). Howard Hinnant's `civil_from_days`.
fn civil_from_days(z0: i64) -> (i64, u64, u64) {
    let z = z0 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Last `n` bytes of `s`, snapped to a UTF-8 character boundary.
fn clip(s: &str, n: usize) -> String {
    let mut start = s.len().saturating_sub(n);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

// ── Error codes ───────────────────────────────────────────────────────────

/// Is `t` a well-formed PF-* code token?
fn is_code_token(t: &str) -> bool {
    t.starts_with("PF-")
        && (5..=32).contains(&t.len())
        && t.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-')
}

/// Extract the first `[PF-XXX]` marker anywhere in an anyhow error chain.
pub fn code_of(err: &Error) -> Option<String> {
    for cause in err.chain() {
        let s = cause.to_string();
        let mut rest: &str = &s;
        while let Some(i) = rest.find("[PF-") {
            let after = &rest[i + 1..];
            if let Some(j) = after.find(']') {
                let tok = &after[..j];
                if is_code_token(tok) {
                    return Some(tok.to_string());
                }
            }
            rest = &rest[i + 4..];
        }
    }
    None
}

/// Strip a leading `[PF-XXX]` marker from an error-chain message (the
/// logger prints the code separately, so the marker would be doubled).
pub fn strip_code_marker(code: &str, msg: &str) -> String {
    let msg = msg.trim();
    let marker = format!("[{code}]");
    match msg.strip_prefix(&marker) {
        Some(rest) => rest.trim().to_string(),
        None => msg.to_string(),
    }
}

/// Classify an error: marked `[PF-XXX]` context wins, then string
/// heuristics, then a generic fallback.
pub fn classify(err: &Error) -> String {
    if let Some(c) = code_of(err) {
        return c;
    }
    let mut s = String::new();
    for cause in err.chain() {
        s.push_str(&cause.to_string());
        s.push('\n');
    }
    let l = s.to_lowercase();
    for &(needle, code) in FALLBACKS {
        if l.contains(needle) {
            return code.to_string();
        }
    }
    "PF-RUN-ERROR".to_string()
}

const FALLBACKS: &[(&str, &str)] = &[
    ("dns", "PF-NET-DNS"),
    ("could not resolve", "PF-NET-DNS"),
    ("name resolution", "PF-NET-DNS"),
    ("timed out", "PF-NET-TIMEOUT"),
    ("timeout", "PF-NET-TIMEOUT"),
    ("cloudflare", "PF-NET-403CF"),
    ("just a moment", "PF-NET-403CF"),
    ("429", "PF-NET-429"),
    ("too many requests", "PF-NET-429"),
    ("404", "PF-NET-404"),
    ("no content container", "PF-BODY-NOTFOUND"),
    ("produced no text", "PF-BODY-EMPTY"),
    ("panicked", "PF-RUN-PANIC"),
    ("redb", "PF-CACHE-IO"),
    ("cache", "PF-CACHE-IO"),
    ("epub", "PF-EPUB-WRITE"),
];

// ── Log directory ─────────────────────────────────────────────────────────

/// Platform logs directory for run logs (no `dirs` crate needed).
pub fn default_log_dir() -> PathBuf {
    let candidate: Option<PathBuf> = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|d| Path::new(&d).join("papyfetch").join("logs"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(|h| Path::new(&h).join("Library").join("Logs").join("papyfetch"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(|d| Path::new(&d).join("papyfetch").join("logs"))
            .or_else(|| {
                std::env::var_os("HOME").map(|h| {
                    Path::new(&h)
                        .join(".local")
                        .join("share")
                        .join("papyfetch")
                        .join("logs")
                })
            })
    };
    candidate.unwrap_or_else(|| std::env::temp_dir().join("papyfetch-logs"))
}

/// Keep only the newest `keep` run logs (names sort chronologically).
fn prune(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("run-") && n.ends_with(".log"))
        })
        .collect();
    if logs.len() <= keep {
        return;
    }
    logs.sort();
    for old in &logs[..logs.len() - keep] {
        let _ = std::fs::remove_file(old);
    }
}

// ── RunLog ────────────────────────────────────────────────────────────────

/// A live progress event streamed to the GUI over SSE.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProgressEvent {
    Phase {
        phase: String,
        message: String,
    },
    Info {
        message: String,
    },
    Warn {
        code: String,
        message: String,
    },
    Error {
        code: String,
        message: String,
    },
    Chapter {
        done: usize,
        total: usize,
        title: String,
        ok: usize,
        failed: usize,
    },
    Done {
        exit_code: u8,
        title: String,
        author: String,
        synopsis: String,
        chapter_count: usize,
        ok_count: usize,
        failed_count: usize,
        detected_count: usize,
        has_cover: bool,
        epub_name: String,
        epub_bytes: u64,
    },
    Failed {
        code: String,
        message: String,
    },
}

/// The final result of a run, kept for the GUI success card + downloads.
#[derive(Clone, Debug)]
pub struct RunResult {
    pub exit_code: u8,
    pub title: String,
    pub author: String,
    pub synopsis: String,
    pub chapter_count: usize,
    pub ok_count: usize,
    pub failed_count: usize,
    pub detected_count: usize,
    pub cover: Option<(Vec<u8>, String)>,
    pub epub_path: PathBuf,
    pub epub_bytes: u64,
}

pub struct InitOpts {
    pub log_dir: Option<PathBuf>,
    pub args_line: String,
    pub url: String,
}

struct Inner {
    file: Mutex<Option<BufWriter<File>>>,
    path: Option<PathBuf>,
    header: String,
    started: Instant,
    mem: Mutex<VecDeque<String>>,
    codes: Mutex<BTreeMap<String, usize>>,
    first_error: Mutex<Option<String>>,
    epub: Mutex<Option<(PathBuf, u64)>>,
    ch_ok: AtomicUsize,
    ch_fail: AtomicUsize,
    finished: AtomicBool,
    events: Mutex<VecDeque<ProgressEvent>>,
    observer: Mutex<Option<broadcast::Sender<ProgressEvent>>>,
    result: Mutex<Option<RunResult>>,
}

#[derive(Clone)]
pub struct RunLog {
    inner: Arc<Inner>,
}

static GLOBAL: RwLock<Option<RunLog>> = RwLock::new(None);

/// Store the process-wide run log so library modules can record events. The
/// GUI calls this once per job (it is overwritable), so library progress
/// always lands in the log of the job currently running.
pub fn set_global(run: RunLog) {
    if let Ok(mut g) = GLOBAL.write() {
        *g = Some(run);
    }
}

/// The active run log, if one was initialised (tests: `None`).
pub fn global() -> Option<RunLog> {
    GLOBAL.read().ok().and_then(|g| g.clone())
}

impl RunLog {
    /// Create the run log file (or degrade to memory-only) and write the
    /// header. Prunes old logs first.
    pub fn init(opts: InitOpts) -> RunLog {
        let run_id = uuid::Uuid::new_v4().to_string();
        let start_epoch = now_epoch();
        let dir = opts.log_dir.clone().unwrap_or_else(default_log_dir);
        let header = build_header(&run_id, start_epoch, &opts.args_line, &opts.url);

        let mut path = None;
        let mut file = None;
        match prepare_log_file(&dir, &run_id, start_epoch) {
            Ok(p) => match OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(f) => {
                    path = Some(p);
                    file = Some(BufWriter::new(f));
                }
                Err(e) => eprintln!("warn: run log unavailable: {e}"),
            },
            Err(e) => eprintln!("warn: run log unavailable: {e}"),
        }

        let run = RunLog {
            inner: Arc::new(Inner {
                file: Mutex::new(file),
                path,
                header,
                started: Instant::now(),
                mem: Mutex::new(VecDeque::new()),
                codes: Mutex::new(BTreeMap::new()),
                first_error: Mutex::new(None),
                epub: Mutex::new(None),
                ch_ok: AtomicUsize::new(0),
                ch_fail: AtomicUsize::new(0),
                finished: AtomicBool::new(false),
                events: Mutex::new(VecDeque::new()),
                observer: Mutex::new(None),
                result: Mutex::new(None),
            }),
        };
        if let Ok(mut f) = run.inner.file.lock()
            && let Some(fh) = f.as_mut()
        {
            let _ = fh.write_all(run.inner.header.as_bytes());
            let _ = fh.flush();
        }
        run.mem_push(run.inner.header.clone());
        prune(&dir, KEEP_LOGS);
        run
    }

    /// Memory-only log (`--no-log`): events accumulate for error reporting
    /// but nothing touches disk.
    pub fn disabled() -> RunLog {
        RunLog {
            inner: Arc::new(Inner {
                file: Mutex::new(None),
                path: None,
                header: String::new(),
                started: Instant::now(),
                mem: Mutex::new(VecDeque::new()),
                codes: Mutex::new(BTreeMap::new()),
                first_error: Mutex::new(None),
                epub: Mutex::new(None),
                ch_ok: AtomicUsize::new(0),
                ch_fail: AtomicUsize::new(0),
                finished: AtomicBool::new(false),
                events: Mutex::new(VecDeque::new()),
                observer: Mutex::new(None),
                result: Mutex::new(None),
            }),
        }
    }

    pub fn file_path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    pub fn header_snapshot(&self) -> &str {
        &self.inner.header
    }

    fn mem_push(&self, line: String) {
        if let Ok(mut mem) = self.inner.mem.lock() {
            if mem.len() >= MEM_CAP {
                mem.pop_front();
            }
            mem.push_back(line);
        }
    }

    fn write_raw(&self, body: &str) {
        let ts = time_of_day(now_millis());
        let line = format!("[{ts}] {body}");
        if let Ok(mut guard) = self.inner.file.lock()
            && let Some(f) = guard.as_mut()
        {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
        self.mem_push(line);
    }

    /// Record a progress event for the GUI: keep a bounded copy for replay
    /// and fan it out to the live observer (SSE), if one is attached.
    pub(crate) fn emit(&self, ev: ProgressEvent) {
        if let Ok(mut events) = self.inner.events.lock() {
            if events.len() >= EVENTS_CAP {
                events.pop_front();
            }
            events.push_back(ev.clone());
        }
        if let Ok(obs) = self.inner.observer.lock()
            && let Some(tx) = obs.as_ref()
        {
            let _ = tx.send(ev);
        }
    }

    /// Panic-safe write: never blocks on a lock the panicking thread holds.
    fn write_panic_safe(&self, text: &str) {
        let mut wrote = false;
        if let Ok(mut guard) = self.inner.file.try_lock()
            && let Some(f) = guard.as_mut()
        {
            let _ = f.write_all(text.as_bytes());
            let _ = f.write_all(b"\n");
            let _ = f.flush();
            wrote = true;
        }
        self.mem_push(text.to_string());
        if !wrote {
            eprintln!("{text}");
        }
    }

    pub fn phase(&self, phase: &str, msg: &str) {
        self.write_raw(&format!("{:<6}  {phase}  {msg}", "PHASE"));
        self.emit(ProgressEvent::Phase {
            phase: phase.to_string(),
            message: msg.to_string(),
        });
    }

    pub fn request(&self, url: &str, detail: &str) {
        self.write_raw(&format!("{:<6}  {url} — {detail}", "REQ"));
        // Stream per-request records to the GUI as well ("getting data"
        // verbosity: fetches, retries, HTTP statuses).
        self.emit(ProgressEvent::Info {
            message: format!("REQ  {url} — {detail}"),
        });
    }

    pub fn info(&self, msg: &str) {
        self.write_raw(&format!("{:<6}  {msg}", "INFO"));
        self.emit(ProgressEvent::Info {
            message: msg.to_string(),
        });
    }

    pub fn warn(&self, code: &str, msg: &str) {
        self.record_code(code);
        self.write_raw(&format!("{:<6}  {code}  {msg}", "WARN"));
        self.emit(ProgressEvent::Warn {
            code: code.to_string(),
            message: msg.to_string(),
        });
    }

    /// Record a failure with its code and the full anyhow chain.
    pub fn error(&self, code: &str, msg: &str, chain: Option<&Error>) {
        self.record_code(code);
        {
            let mut first = self
                .inner
                .first_error
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if first.is_none() {
                *first = Some(format!("[{code}] {msg}"));
            }
        }
        self.write_raw(&format!("{:<6}  {code}  {msg}", "ERROR"));
        if let Some(e) = chain {
            for cause in e.chain().skip(1).take(5) {
                let s = cause.to_string();
                let s = if s.len() > 400 {
                    format!("{}…", &s[..400])
                } else {
                    s
                };
                self.write_raw(&format!("         caused by: {s}"));
            }
        }
        self.emit(ProgressEvent::Error {
            code: code.to_string(),
            message: msg.to_string(),
        });
        // Errors must survive a hard crash, so flush now rather than waiting
        // for the next phase boundary or the end-of-run summary.
        self.flush_file();
    }

    /// Flush the buffered log file (best effort).
    fn flush_file(&self) {
        if let Ok(mut guard) = self.inner.file.lock()
            && let Some(f) = guard.as_mut()
        {
            let _ = f.flush();
        }
    }

    fn record_code(&self, code: &str) {
        if let Ok(mut codes) = self.inner.codes.lock() {
            *codes.entry(code.to_string()).or_default() += 1;
        }
    }

    pub fn note_ok(&self) {
        self.inner.ch_ok.fetch_add(1, Ordering::SeqCst);
    }

    pub fn note_failed(&self) {
        self.inner.ch_fail.fetch_add(1, Ordering::SeqCst);
    }

    /// Per-chapter progress for the GUI (streamed live; ignored by the CLI).
    #[allow(clippy::too_many_arguments)]
    pub fn chapter_progress(
        &self,
        done: usize,
        total: usize,
        title: &str,
        ok: usize,
        failed: usize,
    ) {
        self.emit(ProgressEvent::Chapter {
            done,
            total,
            title: title.to_string(),
            ok,
            failed,
        });
    }

    /// Attach a live progress observer (the GUI server subscribes to this).
    pub fn set_observer(&self, tx: broadcast::Sender<ProgressEvent>) {
        if let Ok(mut o) = self.inner.observer.lock() {
            *o = Some(tx);
        }
    }

    /// Subscribe to live progress events (for the SSE endpoint).
    pub fn subscribe(&self) -> Option<broadcast::Receiver<ProgressEvent>> {
        self.inner
            .observer
            .lock()
            .ok()
            .and_then(|o| o.as_ref().map(|tx| tx.subscribe()))
    }

    /// All progress events recorded so far (replay for a new SSE client).
    pub fn events_snapshot(&self) -> Vec<ProgressEvent> {
        self.inner
            .events
            .lock()
            .map(|e| e.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Store the final run result (read by the GUI for the success card).
    pub fn set_result(&self, r: RunResult) {
        if let Ok(mut res) = self.inner.result.lock() {
            *res = Some(r);
        }
    }

    /// The stored run result, if the run completed.
    pub fn result(&self) -> Option<RunResult> {
        self.inner.result.lock().ok().and_then(|r| r.clone())
    }

    /// Emit the terminal Done event from a stored result (GUI job wrapper).
    pub fn emit_done(&self, r: &RunResult) {
        self.emit(ProgressEvent::Done {
            exit_code: r.exit_code,
            title: r.title.clone(),
            author: r.author.clone(),
            synopsis: r.synopsis.clone(),
            chapter_count: r.chapter_count,
            ok_count: r.ok_count,
            failed_count: r.failed_count,
            detected_count: r.detected_count,
            has_cover: r.cover.is_some(),
            epub_name: r
                .epub_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            epub_bytes: r.epub_bytes,
        });
    }

    pub fn set_epub(&self, path: &Path, bytes: u64) {
        if let Ok(mut e) = self.inner.epub.lock() {
            *e = Some((path.to_path_buf(), bytes));
        }
    }

    pub fn first_error_code(&self) -> Option<String> {
        self.inner
            .first_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|s| {
                s.split(']')
                    .next()
                    .map(|t| t.trim_start_matches('[').to_string())
            })
    }

    /// "PF-CH-429 x1, PF-BODY-NOTFOUND x3" (counts descending, then alpha).
    pub fn error_histogram(&self) -> String {
        let Ok(codes) = self.inner.codes.lock() else {
            return String::new();
        };
        let mut v: Vec<_> = codes.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        v.iter()
            .map(|(c, n)| format!("{c} x{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn has_errors(&self) -> bool {
        self.inner
            .first_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Last `n` characters of the log (file wins over the memory mirror).
    pub fn tail(&self, n: usize) -> String {
        if let Some(p) = self.inner.path.as_ref()
            && let Ok(all) = std::fs::read_to_string(p)
        {
            return clip(&all, n);
        }
        if let Ok(mem) = self.inner.mem.lock() {
            let joined = mem
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            return clip(&joined, n);
        }
        String::new()
    }

    /// Write the summary block and mark the run finished (idempotent).
    pub fn finish(&self, exit_code: u8) {
        if self.inner.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        let ok = self.inner.ch_ok.load(Ordering::SeqCst);
        let fail = self.inner.ch_fail.load(Ordering::SeqCst);
        let mut s = String::new();
        s.push_str("----------------------------------------\n");
        s.push_str("summary\n");
        s.push_str("----------------------------------------\n");
        if ok + fail > 0 {
            s.push_str(&format!("chapters:  {ok} ok, {fail} failed\n"));
        }
        let hist = self.error_histogram();
        s.push_str(&format!(
            "codes:     {}\n",
            if hist.is_empty() { "(none)" } else { &hist }
        ));
        if let Ok(e) = self.inner.epub.lock()
            && let Some((p, n)) = e.as_ref()
        {
            s.push_str(&format!("epub:      {} ({n} bytes)\n", p.display()));
        }
        s.push_str(&format!(
            "exit:      {} — {}\n",
            exit_code,
            exit_meaning(exit_code)
        ));
        s.push_str(&format!(
            "ended:     {} (duration {}s)\n",
            utc_stamp(now_epoch()),
            self.inner.started.elapsed().as_secs()
        ));
        // Summary lines carry no per-event timestamp.
        for line in s.lines() {
            if !line.is_empty() {
                self.write_raw_plain(line);
            }
        }
        if let Ok(mut guard) = self.inner.file.lock()
            && let Some(f) = guard.as_mut()
        {
            let _ = f.flush();
        }
    }

    fn write_raw_plain(&self, line: &str) {
        self.mem_push(line.to_string());
        if let Ok(mut guard) = self.inner.file.lock()
            && let Some(f) = guard.as_mut()
        {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
    }
}

fn build_header(run_id: &str, start_epoch: u64, args_line: &str, url: &str) -> String {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "?".into());
    format!(
        "========================================\npapyfetch run log\n========================================\nrun_id:    {run_id}\nstarted:   {} (all event times are UTC)\napp:       papyfetch {VERSION} (commit {COMMIT})\nos:        {} {}\ncpu:       {cpus} threads\nargs:      {args_line}\nurl:       {url}\n----------------------------------------\n",
        utc_stamp(start_epoch),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// Create the logs directory and return the unique path for this run.
fn prepare_log_file(dir: &Path, run_id: &str, start_epoch: u64) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let days = (start_epoch / 86_400) as i64;
    let tod = start_epoch % 86_400;
    let (y, m, d) = civil_from_days(days);
    let stamp = format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        tod / 3_600,
        (tod % 3_600) / 60,
        tod % 60
    );
    let short_id: String = run_id.chars().take(8).collect();
    Ok(dir.join(format!("run-{stamp}-{short_id}.log")))
}

/// Route panics into the run log with a backtrace.
pub fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let payload = info.payload();
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".to_string());
            let loc = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_default();
            let bt = std::backtrace::Backtrace::force_capture();
            let text = format!("PF-RUN-PANIC at {loc}: {msg}\n{bt}");
            match GLOBAL.try_read() {
                Ok(guard) => match guard.as_ref() {
                    Some(run) => run.write_panic_safe(&text),
                    None => eprintln!("{text}"),
                },
                Err(_) => eprintln!("{text}"),
            }
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamps_match_known_values() {
        assert_eq!(utc_stamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29T00:00:00Z"); // leap day
        assert_eq!(utc_stamp(1_765_296_000), "2025-12-09T16:00:00Z");
    }

    #[test]
    fn code_marker_extraction() {
        let e = anyhow::anyhow!("outer").context("[PF-CH-429] chapter 42: HTTP 429");
        assert_eq!(code_of(&e).as_deref(), Some("PF-CH-429"));
        let plain = anyhow::anyhow!("something went wrong");
        assert_eq!(code_of(&plain), None);
        // non-code bracketed tokens are ignored
        let noise = anyhow::anyhow!("[PFA-1] not a code [PF-SITE-NOCHAPS] real");
        assert_eq!(code_of(&noise).as_deref(), Some("PF-SITE-NOCHAPS"));
    }

    #[test]
    fn classify_prefers_marks_then_heuristics() {
        let marked = anyhow::anyhow!("x").context("[PF-EPOCH-1] boom");
        assert_eq!(classify(&marked), "PF-EPOCH-1");
        assert_eq!(
            classify(&anyhow::anyhow!("dns error resolving host")),
            "PF-NET-DNS"
        );
        assert_eq!(
            classify(&anyhow::anyhow!("connection timed out")),
            "PF-NET-TIMEOUT"
        );
        assert_eq!(
            classify(&anyhow::anyhow!("no content container found")),
            "PF-BODY-NOTFOUND"
        );
        assert_eq!(classify(&anyhow::anyhow!("mystery")), "PF-RUN-ERROR");
    }

    #[test]
    fn code_marker_stripping() {
        assert_eq!(
            strip_code_marker("PF-NET-DNS", "[PF-NET-DNS] request x: boom"),
            "request x: boom"
        );
        assert_eq!(
            strip_code_marker("PF-NET-DNS", "  [PF-NET-DNS] spaced  "),
            "spaced"
        );
        // A different marker is left alone.
        assert_eq!(
            strip_code_marker("PF-NET-429", "[PF-NET-DNS] other"),
            "[PF-NET-DNS] other"
        );
    }

    #[test]
    fn exit_code_mapping() {
        assert_eq!(exit_for_code("PF-NET-403CF"), EXIT_CF);
        assert_eq!(exit_for_code("PF-NET-DNS"), EXIT_NET);
        assert_eq!(exit_for_code("PF-SITE-NOCHAPS"), EXIT_EXTRACT);
        assert_eq!(exit_for_code("PF-CACHE-OPEN"), EXIT_CACHE);
        assert_eq!(exit_for_code("PF-EPUB-WRITE"), EXIT_EPUB);
        assert_eq!(exit_for_code("PF-USE-RANGE"), EXIT_USAGE);
        assert_eq!(exit_for_code("PF-CH-429"), EXIT_PARTIAL);
        assert_eq!(exit_for_code("PF-RUN-PANIC"), EXIT_PANIC);
    }

    #[test]
    fn retention_prunes_to_keep() {
        let dir = std::env::temp_dir().join(format!("papyfetch-logtest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..25 {
            std::fs::write(dir.join(format!("run-2026010{i}-00000{i}-{i:08}.log")), "x").unwrap();
        }
        std::fs::write(dir.join("other.txt"), "keep-me").unwrap();
        prune(&dir, 20);
        let logs: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.path()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .ends_with(".log")
            })
            .collect();
        assert_eq!(logs.len(), 20);
        assert!(dir.join("other.txt").exists());
        for e in logs {
            let _ = std::fs::remove_file(e.path());
        }
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn log_file_records_events_and_summary() {
        let dir = std::env::temp_dir().join(format!("papyfetch-logtest-{}", uuid::Uuid::new_v4()));
        let run = RunLog::init(InitOpts {
            log_dir: Some(dir.clone()),
            args_line: "papyfetch https://example.test/novel".to_string(),
            url: "https://example.test/novel".to_string(),
        });
        run.phase("INDEX", "fetching");
        run.warn("PF-SITE-NOFAMILY", "no signature match");
        let e = anyhow::anyhow!("HTTP 429").context("[PF-CH-429] chapter 7");
        run.error("PF-CH-429", "chapter 7 failed", Some(&e));
        run.note_ok();
        run.note_failed();
        run.finish(EXIT_PARTIAL);

        let path = run.file_path().expect("log file created").to_path_buf();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("papyfetch run log"));
        assert!(text.contains("url:       https://example.test/novel"));
        assert!(text.contains("WARN    PF-SITE-NOFAMILY"));
        assert!(text.contains("ERROR   PF-CH-429  chapter 7 failed"));
        assert!(text.contains("caused by: HTTP 429"));
        assert!(text.contains("chapters:  1 ok, 1 failed"));
        assert!(text.contains("codes:     PF-CH-429 x1, PF-SITE-NOFAMILY x1"));
        assert!(text.contains("exit:      1 — partial chapter failure"));
        assert!(run.has_errors());
        assert_eq!(run.first_error_code().as_deref(), Some("PF-CH-429"));
        assert!(run.error_histogram().contains("PF-CH-429 x1"));

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn disabled_log_keeps_memory_mirror() {
        let run = RunLog::disabled();
        run.error("PF-RUN-ERROR", "boom", None);
        assert!(run.file_path().is_none());
        assert!(run.has_errors());
        assert!(!run.tail(100).is_empty());
    }
}
