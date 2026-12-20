//! papyfetch GUI — a tiny axum server on a fixed localhost port that serves an
//! embedded single-page UI and drives the same `run_with_log` pipeline the CLI
//! uses, streaming progress over Server-Sent Events.
//!
//! The page is embedded with `include_str!`, so the binary stays self-contained
//! and works offline; the UI is opened in the system default browser.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::Path;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::log::{self, InitOpts, ProgressEvent, RunLog};
use crate::{Args, default_cache_path, run_with_log};

/// The single-page UI, embedded into the binary at compile time.
const GUI_HTML: &str = include_str!("gui.html");

/// App icons, embedded into the binary at compile time so the GUI stays fully
/// self-contained: the `.ico` browser favicon, the transparent `.png` raster
/// app icon, and the `.svg` logo rendered in the page header.
const FAVICON_ICO: &[u8] = include_bytes!("../assets/papyfetch_favicon.ico");
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/papyfetch_flat_icon.png");
const LOGO_SVG: &str = include_str!("../assets/papyfetch_flat_icon.svg");

/// How many finished/running jobs to keep in memory before pruning the oldest.
const JOB_HISTORY: usize = 100;

#[derive(Clone)]
struct AppState {
    jobs: Arc<Mutex<HashMap<String, Job>>>,
}

struct Job {
    run: RunLog,
    created: Instant,
}

#[derive(Deserialize)]
struct JobRequest {
    /// Novel landing-page URL. Required for downloads; optional for
    /// `update_novels` (omitted = update every novel in the library).
    url: Option<String>,
    /// Where to write the EPUB (None -> the default download folder).
    folder: Option<String>,
    /// Requests per second (0 = uncapped).
    rate: Option<f64>,
    from: Option<usize>,
    to: Option<usize>,
    /// `"update_novels"` runs the library update flow (diff against the
    /// recorded chapter list, fetch only new chapters) instead of a plain
    /// download.
    mode: Option<String>,
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------

pub(crate) async fn serve(port: u16, no_open: bool) -> anyhow::Result<()> {
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(_) => {
            // The port is taken: if it is an existing papyfetch GUI, reuse it
            // instead of failing, so a second `papyfetch --gui` just focuses.
            if probe_papyfetch(port) {
                let url = format!("http://127.0.0.1:{port}");
                println!("papyfetch GUI is already running at {url}");
                if !no_open {
                    let _ = webbrowser::open(&url);
                }
                return Ok(());
            }
            anyhow::bail!(
                "port {port} is held by another program (use --port to pick a different one)"
            );
        }
    };

    let url = format!("http://127.0.0.1:{port}");
    println!("papyfetch GUI listening on {url}");
    if !no_open {
        match webbrowser::open(&url) {
            Ok(_) => println!("opened {url} in your default browser"),
            Err(e) => eprintln!("warn: could not open the browser: {e}"),
        }
    }

    let state = AppState {
        jobs: Arc::new(Mutex::new(HashMap::new())),
    };
    log::install_panic_hook();
    let app = Router::new()
        .route("/", get(index))
        .route("/api/ping", get(ping))
        .route("/api/jobs", post(create_job))
        .route("/api/settings", get(get_settings).post(save_settings))
        .route("/api/library", get(library_list))
        .route("/api/update/check", get(update_check))
        .route("/api/update/apply", post(update_apply))
        .route("/api/jobs/{id}/events", get(job_events))
        .route("/api/jobs/{id}/result", get(job_result))
        .route("/api/jobs/{id}/cover", get(job_cover))
        .route("/api/jobs/{id}/download", get(job_download))
        .route("/favicon.ico", get(favicon_ico))
        .route("/icon.png", get(app_icon_png))
        .route("/logo.svg", get(logo_svg))
        .with_state(state);

    axum::serve(listener, app).await?;
    Ok(())
}

/// Detect an already-running papyfetch GUI on `port` by probing /api/ping.
fn probe_papyfetch(port: u16) -> bool {
    let Ok(addr) = format!("127.0.0.1:{port}").parse() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(750)));
    let req =
        format!("GET /api/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = String::new();
    if stream.read_to_string(&mut buf).is_err() {
        return false;
    }
    buf.to_lowercase().contains("papyfetch")
}

// ---------------------------------------------------------------------------
// handlers
// ---------------------------------------------------------------------------

/// Serve the embedded UI. `Html` sets `Content-Type: text/html`, so the browser
/// renders the page instead of showing its source. The running version is
/// injected into the `__VERSION__` placeholder so the page always shows it.
async fn index() -> axum::response::Response {
    (
        axum::http::StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        GUI_HTML.replace("__VERSION__", crate::update::CURRENT_VERSION),
    )
        .into_response()
}

/// Report whether a newer papyfetch release exists. Uses the 24 h cache when
/// fresh; otherwise checks GitHub (redirect trick, API as fallback).
async fn update_check() -> axum::response::Response {
    match crate::update::check(false).await {
        Ok(info) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!(info)),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::BAD_GATEWAY,
            axum::Json(serde_json::json!({ "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

/// Download + verify + replace the running executable on demand (the GUI's
/// Update button). The server keeps serving the old image until restarted.
async fn update_apply() -> axum::response::Response {
    match crate::update::apply().await {
        Ok(report) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({
                "ok": true,
                "updated": report.updated,
                "from": report.from,
                "to": report.to,
            })),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "ok": false, "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

/// Identity probe used to recognise an existing papyfetch GUI on the port.
async fn ping() -> &'static str {
    "papyfetch-gui"
}

/// Read the persisted settings (`settings.json`) for the GUI settings panel.
async fn get_settings() -> Response {
    let settings = crate::settings::Settings::load();
    let path = crate::settings::Settings::path();
    (
        StatusCode::OK,
        Json(json!({
            "settings": settings,
            "path": path.to_string_lossy(),
        })),
    )
        .into_response()
}

/// Persist settings edited in the GUI to `settings.json`.
async fn save_settings(Json(settings): Json<crate::settings::Settings>) -> Response {
    let path = crate::settings::Settings::path();
    match settings.save() {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "path": path.to_string_lossy() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// The novel library for the GUI's library card: every novel papyfetch has
/// downloaded, with chapter counts and last-update stamps. Each row's Update
/// button starts an `update_novels` job for that URL.
async fn library_list() -> Response {
    let lib = crate::library::Library::load();
    let novels: Vec<_> = lib
        .novels
        .iter()
        .map(|n| {
            json!({
                "url": n.url,
                "title": n.title,
                "author": n.author,
                "chapters": n.chapter_urls.len(),
                "epub": std::path::Path::new(&n.epub_path)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default(),
                "updated": log::utc_stamp(n.updated_at),
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({ "novels": novels }))).into_response()
}

/// Browser-tab icon, served from the embedded `.ico`.
async fn favicon_ico() -> Response {
    ([(header::CONTENT_TYPE, "image/x-icon")], FAVICON_ICO).into_response()
}

/// Raster app icon (transparent `.png`), served from the embedded bytes.
async fn app_icon_png() -> Response {
    ([(header::CONTENT_TYPE, "image/png")], APP_ICON_PNG).into_response()
}

/// Scalable logo (`.svg`) rendered in the page header, served from the embedded SVG.
async fn logo_svg() -> Response {
    (
        [(header::CONTENT_TYPE, "image/svg+xml")],
        LOGO_SVG.as_bytes(),
    )
        .into_response()
}

async fn create_job(State(state): State<AppState>, Json(req): Json<JobRequest>) -> Response {
    let is_update = req.mode.as_deref() == Some("update_novels");
    let url = req.url.unwrap_or_default().trim().to_string();
    if url.is_empty() && !is_update {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "url is required" })),
        )
            .into_response();
    }

    let id = uuid::Uuid::new_v4().to_string();
    let (tx, _rx) = broadcast::channel::<ProgressEvent>(4096);
    let run = RunLog::init(InitOpts {
        log_dir: None,
        args_line: format!("papyfetch --gui (job {id})"),
        url: if url.is_empty() {
            "(library update)".to_string()
        } else {
            url.clone()
        },
    });
    run.set_observer(tx);
    // Make this job's log the process-wide target so library-level progress
    // (retries, pagination, cache hits) streams to this job too.
    log::set_global(run.clone());

    let mut args = Args::job(
        url.clone(),
        req.folder.map(std::path::PathBuf::from),
        req.rate,
        req.from,
        req.to,
        Some(default_cache_path()),
    );
    if is_update {
        // Update mode: the URL (when given) filters to one novel; omitted
        // updates the whole library. The recorded per-novel caches win over
        // the shared default inside the flow.
        args.update_novels = true;
        args.url = if url.is_empty() { None } else { Some(url) };
    }

    {
        let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.insert(
            id.clone(),
            Job {
                run: run.clone(),
                created: Instant::now(),
            },
        );
        prune(&mut jobs);
    }

    let run_bg = run.clone();
    let handle = tokio::spawn(async move {
        let outcome = if args.update_novels {
            crate::update_novels_flow(&args, &run_bg).await
        } else {
            run_with_log(&args, &run_bg).await
        };
        match outcome {
            Ok(code) => {
                if let Some(result) = run_bg.result() {
                    run_bg.emit_done(&result);
                }
                run_bg.finish(code);
            }
            Err(e) => {
                let code = log::classify(&e);
                let exit_code = log::exit_for_code(&code);
                let message = e
                    .chain()
                    .next()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown error".to_string());
                let message = log::strip_code_marker(&code, &message);
                run_bg.emit(ProgressEvent::Failed { code, message });
                run_bg.finish(exit_code);
            }
        }
    });
    // If the job task panicked, the match above never ran: record it and emit
    // a terminal event so the GUI stream closes instead of hanging.
    let run_w = run.clone();
    tokio::spawn(async move {
        if let Err(join_err) = handle.await {
            let message = format!("job task panicked: {join_err}");
            run_w.error("PF-RUN-PANIC", &message, None);
            run_w.emit(ProgressEvent::Failed {
                code: "PF-RUN-PANIC".to_string(),
                message,
            });
            run_w.finish(log::EXIT_PANIC);
        }
    });

    (StatusCode::OK, Json(json!({ "id": id }))).into_response()
}

/// Drop the oldest jobs once the history cap is exceeded.
fn prune(jobs: &mut HashMap<String, Job>) {
    if jobs.len() <= JOB_HISTORY {
        return;
    }
    while jobs.len() > JOB_HISTORY {
        if let Some(oldest) = jobs
            .iter()
            .min_by_key(|(_, j)| j.created)
            .map(|(k, _)| k.clone())
        {
            jobs.remove(&oldest);
        } else {
            break;
        }
    }
}

fn get_run(state: &AppState, id: &str) -> Option<RunLog> {
    state
        .jobs
        .lock()
        .ok()
        .and_then(|jobs| jobs.get(id).map(|job| job.run.clone()))
}

/// Server-Sent Events: replay the buffered history, then stream live progress
/// until the job finishes (Done/Failed) or the client disconnects.
async fn job_events(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(run) = get_run(&state, &id) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(512);
    // Subscribe first so nothing between snapshot and subscribe is lost; a
    // duplicate in the tiny overlap window is harmless for a progress feed.
    let live = run.subscribe();
    let snapshot = run.events_snapshot();

    tokio::spawn(async move {
        for ev in snapshot {
            if !push_event(&tx, ev).await {
                return;
            }
        }
        if let Some(mut live) = live {
            loop {
                match live.recv().await {
                    Ok(ev) => {
                        let terminal = matches!(
                            ev,
                            ProgressEvent::Done { .. } | ProgressEvent::Failed { .. }
                        );
                        if !push_event(&tx, ev).await {
                            return;
                        }
                        if terminal {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Send one event as SSE; returns false when the client went away or the event
/// is terminal (Done/Failed), meaning the stream should close.
async fn push_event(tx: &mpsc::Sender<Result<Event, Infallible>>, ev: ProgressEvent) -> bool {
    let terminal = matches!(
        ev,
        ProgressEvent::Done { .. } | ProgressEvent::Failed { .. }
    );
    let data = serde_json::to_string(&ev).unwrap_or_default();
    if tx.send(Ok(Event::default().data(data))).await.is_err() {
        return false;
    }
    !terminal
}

/// Final result of a job (the success card data), or a running marker.
async fn job_result(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(run) = get_run(&state, &id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown job" })),
        )
            .into_response();
    };
    match run.result() {
        Some(r) => (
            StatusCode::OK,
            Json(json!({
                "status": "done",
                "exit_code": r.exit_code,
                "title": r.title,
                "author": r.author,
                "synopsis": r.synopsis,
                "chapter_count": r.chapter_count,
                "ok_count": r.ok_count,
                "failed_count": r.failed_count,
                "detected_count": r.detected_count,
                "has_cover": r.cover.is_some(),
                "epub_name": r.epub_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                "epub_bytes": r.epub_bytes,
            })),
        )
            .into_response(),
        None => (StatusCode::OK, Json(json!({ "status": "running" }))).into_response(),
    }
}

/// The novel cover image, once the job has finished.
async fn job_cover(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(run) = get_run(&state, &id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match run.result().and_then(|r| r.cover) {
        Some((bytes, mime)) => {
            let ctype = header::HeaderValue::from_str(&mime)
                .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream"));
            ([(header::CONTENT_TYPE, ctype)], bytes).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Download the generated EPUB.
async fn job_download(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(run) = get_run(&state, &id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(result) = run.result() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "job not finished" })),
        )
            .into_response();
    };
    let path = &result.epub_path;
    if !path.exists() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "novel.epub".to_string());
    let name = name.replace('"', "_");
    match tokio::fs::read(path).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/epub+zip".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{name}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
