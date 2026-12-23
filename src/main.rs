mod cache;
mod capture;
mod codex;
mod grouping;
mod ipc;
mod lang;
mod models;
mod ocr;
mod overlay;
mod theme;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use gtk4::glib;
use gtk4::prelude::*;
use serde::Serialize;
use tokio::sync::{Mutex, mpsc, watch};

use crate::cache::{CacheLookupItem, CachedTranslation, MAX_CACHE_ROWS, TranslationCache};
use crate::capture::{MonitorInfo, Rect, WindowContext};
use crate::codex::{
    CodexClient, MODEL_SLUG, TranslateOutcome, TranslationRequestBlock,
};
use crate::grouping::{TextBlock, group_lines};
use crate::ipc::IpcCommand;
use crate::lang::{LangDecision, LangFilter};
use crate::models::{ensure_models};
use crate::ocr::OcrEngine;
use crate::overlay::{OverlayCard, OverlayController, OverlayEvent, UiAction};

#[derive(Parser)]
#[command(name = "omalate", version, about = "Omarchy screen translation overlay")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Toggle the translation overlay (auto-starts daemon if needed).
    Toggle,
    /// Run the warm background daemon holding OCR, Lingua, cache, and Codex.
    Daemon {
        /// Immediately trigger a translation overlay once the daemon starts.
        #[arg(long)]
        trigger_now: bool,
    },
    /// Dismiss an open overlay.
    Dismiss,
    /// Show daemon status.
    Status,
    /// Manage PaddleOCR PP-OCRv5 ONNX models.
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// Run the full OCR + language + cache + Codex pipeline headlessly on an image.
    TranslateImage {
        /// Path to PNG/JPEG image file.
        path: PathBuf,
        /// Output structured JSON.
        #[arg(long)]
        json: bool,
        /// Bypass SQLite cache lookup.
        #[arg(long)]
        no_cache: bool,
    },
}

#[derive(Subcommand)]
enum ModelsAction {
    /// Download and prepare PP-OCRv5 mobile ONNX models and character dictionary.
    Download {
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone)]
enum DaemonCmd {
    Toggle,
    Retranslate,
    Dismiss,
    Quit,
}

struct SharedBackend {
    ocr: Arc<OcrEngine>,
    lang: Arc<LangFilter>,
    cache: Arc<Mutex<TranslationCache>>,
    codex: Arc<Mutex<CodexClient>>,
}

#[derive(Debug, Serialize)]
struct HeadlessReport {
    image_width: u32,
    image_height: u32,
    ocr_lines: usize,
    grouped_blocks: usize,
    foreign_blocks: usize,
    cache_hits: usize,
    uncached_sent: usize,
    model: String,
    translations: Vec<HeadlessTranslation>,
}

#[derive(Debug, Serialize)]
struct HeadlessTranslation {
    id: usize,
    bbox: Rect,
    source_lang: String,
    lang_name: String,
    original: String,
    english: String,
    nuance: Option<String>,
    cached: bool,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Toggle) {
        Commands::Toggle => run_toggle(),
        Commands::Dismiss => {
            let resp = ipc::send_command(IpcCommand::Dismiss)?;
            println!("{resp}");
            Ok(())
        }
        Commands::Status => {
            let resp = ipc::send_command(IpcCommand::Status)?;
            println!("{resp}");
            Ok(())
        }
        Commands::Models { action } => match action {
            ModelsAction::Download { force } => {
                let paths = ensure_models(force, |msg| eprintln!("{msg}"))?;
                println!("det:  {}", paths.det_model.display());
                println!("rec:  {}", paths.rec_model.display());
                println!("dict: {}", paths.dict_file.display());
                Ok(())
            }
        },
        Commands::TranslateImage {
            path,
            json,
            no_cache,
        } => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_translate_image(path, json, no_cache))
        }
        Commands::Daemon { trigger_now } => run_daemon(trigger_now),
    }
}

fn run_toggle() -> Result<()> {
    match ipc::send_command(IpcCommand::Toggle) {
        Ok(resp) => {
            tracing::debug!(%resp, "toggle sent to daemon");
            Ok(())
        }
        Err(_) => {
            // Spawn daemon detached with --trigger-now.
            let exe = std::env::current_exe().context("cannot determine omalate binary path")?;
            let log_path = dirs::state_dir()
                .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
                .map(|d| d.join("omalate").join("daemon.log"));
            let stdout_cfg = if let Some(ref p) = log_path {
                if let Some(parent) = p.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .map(Stdio::from)
                    .unwrap_or_else(|_| Stdio::null())
            } else {
                Stdio::null()
            };
            let stderr_cfg = if let Some(ref p) = log_path {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .map(Stdio::from)
                    .unwrap_or_else(|_| Stdio::null())
            } else {
                Stdio::null()
            };

            let mut cmd = StdCommand::new(exe);
            cmd.args(["daemon", "--trigger-now"])
                .stdin(Stdio::null())
                .stdout(stdout_cfg)
                .stderr(stderr_cfg);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                unsafe {
                    cmd.pre_exec(|| {
                        let _ = libc_setsid();
                        Ok(())
                    });
                }
            }
            cmd.spawn().context("failed to spawn omalate daemon")?;
            Ok(())
        }
    }
}

#[cfg(unix)]
unsafe fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

async fn run_translate_image(path: PathBuf, json_out: bool, no_cache: bool) -> Result<()> {
    let models = ensure_models(false, |msg| eprintln!("{msg}"))?;
    let ocr = OcrEngine::load(&models)?;
    let lang = LangFilter::new();
    let mut cache = TranslationCache::open_default()?;
    let mut codex = CodexClient::new();

    let img_bytes =
        fs::read(&path).with_context(|| format!("failed to read image {}", path.display()))?;
    let (img_w, img_h, ocr_lines) = ocr.recognize_png(&img_bytes)?;
    let grouped = group_lines(&ocr_lines);

    let foreign: Vec<(TextBlock, String, String)> = grouped
        .iter()
        .filter_map(|b| match lang.classify(&b.text) {
            LangDecision::Foreign {
                lang_code,
                lang_name,
            } => Some((b.clone(), lang_code, lang_name)),
            LangDecision::Skip => None,
        })
        .collect();

    let lookup_items: Vec<CacheLookupItem<'_>> = foreign
        .iter()
        .map(|(b, code, _)| CacheLookupItem {
            id: b.id,
            source_lang: code.as_str(),
            text: b.text.as_str(),
        })
        .collect();

    let (hits, misses) = if no_cache {
        (HashMap::new(), foreign.iter().map(|(b, _, _)| b.id).collect())
    } else {
        cache.lookup_batch(MODEL_SLUG, &lookup_items)?
    };
    let cache_hits = hits.len();
    let uncached_sent = misses.len();

    let mut final_map: HashMap<usize, (String, String, Option<String>, bool)> = HashMap::new();
    for (b, code, _) in &foreign {
        if let Some(c) = hits.get(&b.id) {
            final_map.insert(
                b.id,
                (
                    code.clone(),
                    c.english_text.clone(),
                    c.nuance_note.clone(),
                    true,
                ),
            );
        }
    }

    if !misses.is_empty() {
        let miss_set: std::collections::HashSet<usize> = misses.into_iter().collect();
        let req_blocks: Vec<TranslationRequestBlock> = foreign
            .iter()
            .filter(|(b, _, _)| miss_set.contains(&b.id))
            .map(|(b, code, _)| TranslationRequestBlock {
                id: b.id,
                detected_lang: code.clone(),
                text: b.text.clone(),
            })
            .collect();
        let surrounding = build_surrounding_snippets(&grouped);
        let window_ctx = WindowContext {
            app_class: Some("headless-test".to_string()),
            window_title: path.file_name().map(|s| s.to_string_lossy().to_string()),
        };

        let (_tx, rx) = watch::channel(false);
        match codex
            .translate_blocks(&req_blocks, &window_ctx, &surrounding, rx)
            .await?
        {
            TranslateOutcome::Completed(results) => {
                let mut to_store = Vec::new();
                for r in results {
                    if r.skip || r.english.is_empty() {
                        continue;
                    }
                    if let Some((b, detected_code, _)) = foreign.iter().find(|(b, _, _)| b.id == r.id) {
                        to_store.push(CachedTranslation {
                            source_text: b.text.clone(),
                            source_lang: detected_code.clone(),
                            english_text: r.english.clone(),
                            nuance_note: r.nuance.clone(),
                            model: MODEL_SLUG.to_string(),
                        });
                        final_map.insert(r.id, (detected_code.clone(), r.english, r.nuance, false));
                    }
                }
                cache.upsert_batch(MODEL_SLUG, &to_store)?;
                let _ = cache.prune(MAX_CACHE_ROWS);
            }
            TranslateOutcome::Cancelled => {
                return Err(anyhow!("translation cancelled"));
            }
        }
    }

    let mut translations = Vec::new();
    for (b, _code, lang_name) in &foreign {
        if let Some((src_lang, english, nuance, cached)) = final_map.remove(&b.id) {
            translations.push(HeadlessTranslation {
                id: b.id,
                bbox: b.bbox,
                source_lang: src_lang,
                lang_name: lang_name.clone(),
                original: b.text.clone(),
                english,
                nuance,
                cached,
            });
        }
    }

    let report = HeadlessReport {
        image_width: img_w,
        image_height: img_h,
        ocr_lines: ocr_lines.len(),
        grouped_blocks: grouped.len(),
        foreign_blocks: foreign.len(),
        cache_hits,
        uncached_sent,
        model: MODEL_SLUG.to_string(),
        translations,
    };

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "OCR: {} lines → {} blocks → {} foreign ({} cached, {} sent to {})",
            report.ocr_lines,
            report.grouped_blocks,
            report.foreign_blocks,
            report.cache_hits,
            report.uncached_sent,
            report.model
        );
        for t in &report.translations {
            let tag = if t.cached { "cached" } else { "fresh" };
            println!("[{} | {}] {} -> {}", t.lang_name, tag, t.original, t.english);
            if let Some(ref n) = t.nuance {
                println!("   ✦ {n}");
            }
        }
    }
    Ok(())
}

fn run_daemon(trigger_now: bool) -> Result<()> {
    let listener = ipc::bind_listener()?;

    let app = gtk4::Application::builder()
        .application_id("com.omarchy.omalate")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let (ui_tx, ui_rx) = async_channel::unbounded::<OverlayEvent>();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<DaemonCmd>();

    let status_text = Arc::new(std::sync::Mutex::new("starting".to_string()));
    let status_for_ipc = status_text.clone();
    let cmd_tx_ipc = cmd_tx.clone();
    let cmd_tx_ui = cmd_tx.clone();

    // Spawn Tokio runtime on dedicated thread for IPC, OCR, SQLite, and Codex.
    thread::Builder::new()
        .name("omalate-backend".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            rt.block_on(daemon_backend_loop(
                listener,
                ui_tx,
                cmd_tx_ipc,
                cmd_rx,
                status_for_ipc,
                trigger_now,
            ));
        })
        .context("failed to spawn backend thread")?;

    let app_clone = app.clone();
    app.connect_activate(move |app| {
        // Keep the GTK4 main loop alive with no visible window.
        let _hold = app.hold();
        let hold = Box::leak(Box::new(_hold));
        let _ = hold;

        let cmd_tx_cb = cmd_tx_ui.clone();
        let overlay = OverlayController::new(app, move |action| match action {
            UiAction::Dismissed => {
                let _ = cmd_tx_cb.send(DaemonCmd::Dismiss);
            }
            UiAction::Retranslate => {
                let _ = cmd_tx_cb.send(DaemonCmd::Retranslate);
            }
        });

        let ui_rx = ui_rx.clone();
        let app_quit = app_clone.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = ui_rx.recv().await {
                overlay.handle_event(event);
            }
            app_quit.quit();
        });
    });

    app.run_with_args::<&str>(&[]);
    Ok(())
}

async fn daemon_backend_loop(
    std_listener: std::os::unix::net::UnixListener,
    ui_tx: async_channel::Sender<OverlayEvent>,
    cmd_tx: mpsc::UnboundedSender<DaemonCmd>,
    mut cmd_rx: mpsc::UnboundedReceiver<DaemonCmd>,
    status_text: Arc<std::sync::Mutex<String>>,
    trigger_now: bool,
) {
    let listener = tokio::net::UnixListener::from_std(std_listener)
        .expect("failed to convert std UnixListener to tokio UnixListener");
    // Spawn IPC accept loop right away so status/toggle never block on warm-up.
    let status_ipc = status_text.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let cmd_tx = cmd_tx.clone();
                    let status_ipc = status_ipc.clone();
                    tokio::spawn(async move {
                        let _ = ipc::handle_connection(stream, move |cmd| match cmd {
                            IpcCommand::Toggle => {
                                let _ = cmd_tx.send(DaemonCmd::Toggle);
                                "ok".to_string()
                            }
                            IpcCommand::Retranslate => {
                                let _ = cmd_tx.send(DaemonCmd::Retranslate);
                                "ok".to_string()
                            }
                            IpcCommand::Dismiss => {
                                let _ = cmd_tx.send(DaemonCmd::Dismiss);
                                "ok".to_string()
                            }
                            IpcCommand::Status => {
                                status_ipc.lock().map(|s| s.clone()).unwrap_or_default()
                            }
                            IpcCommand::Quit => {
                                let _ = cmd_tx.send(DaemonCmd::Quit);
                                "ok".to_string()
                            }
                        })
                        .await;
                    });
                }
                Err(err) => {
                    tracing::warn!(%err, "IPC accept error");
                }
            }
        }
    });

    // Warm up OCR, Lingua, SQLite cache, and Codex App Server.
    set_status(&status_text, "loading_models");
    let backend_res = tokio::task::spawn_blocking(|| -> Result<(OcrEngine, LangFilter, TranslationCache)> {
        let models = ensure_models(false, |msg| tracing::info!("{msg}"))?;
        let ocr = OcrEngine::load(&models)?;
        let lang = LangFilter::new();
        let cache = TranslationCache::open_default()?;
        Ok((ocr, lang, cache))
    })
    .await;

    let (ocr, lang, cache) = match backend_res {
        Ok(Ok(parts)) => parts,
        Ok(Err(err)) => {
            tracing::error!(%err, "daemon startup failed");
            set_status(&status_text, &format!("error: {err}"));
            let _ = ui_tx
                .send(OverlayEvent::SessionError {
                    session_id: 0,
                    message: format!("Omalate init failed: {err}"),
                })
                .await;
            return;
        }
        Err(err) => {
            tracing::error!(%err, "daemon startup join failed");
            return;
        }
    };

    let mut codex = CodexClient::new();
    let codex_ready = match codex.ensure_started().await {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(%err, "codex pre-warm failed; will retry on first trigger");
            false
        }
    };

    let backend = Arc::new(SharedBackend {
        ocr: Arc::new(ocr),
        lang: Arc::new(lang),
        cache: Arc::new(Mutex::new(cache)),
        codex: Arc::new(Mutex::new(codex)),
    });

    set_status(
        &status_text,
        if codex_ready {
            "ready (ocr=warm, lingua=warm, codex=ready)"
        } else {
            "ready (ocr=warm, lingua=warm, codex=deferred)"
        },
    );

    let mut session_id: u64 = 0;
    let mut overlay_open = false;
    let mut cancel_tx: Option<watch::Sender<bool>> = None;
    let mut last_capture: Option<(MonitorInfo, WindowContext, Vec<u8>)> = None;

    if trigger_now {
        session_id += 1;
        start_session(
            session_id,
            false,
            &backend,
            &ui_tx,
            &mut cancel_tx,
            &mut last_capture,
            &mut overlay_open,
        )
        .await;
    }

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            DaemonCmd::Toggle => {
                if overlay_open {
                    overlay_open = false;
                    if let Some(tx) = cancel_tx.take() {
                        let _ = tx.send(true);
                    }
                    let _ = ui_tx.send(OverlayEvent::Dismiss).await;
                } else {
                    session_id += 1;
                    start_session(
                        session_id,
                        false,
                        &backend,
                        &ui_tx,
                        &mut cancel_tx,
                        &mut last_capture,
                        &mut overlay_open,
                    )
                    .await;
                }
            }
            DaemonCmd::Retranslate => {
                if let Some((monitor, window_ctx, png_bytes)) = last_capture.clone() {
                    if let Some(tx) = cancel_tx.take() {
                        let _ = tx.send(true);
                    }
                    session_id += 1;
                    let (new_cancel_tx, new_cancel_rx) = watch::channel(false);
                    cancel_tx = Some(new_cancel_tx);
                    overlay_open = true;
                    let backend_c = backend.clone();
                    let ui_tx_c = ui_tx.clone();
                    tokio::spawn(async move {
                        run_overlay_pipeline(
                            session_id,
                            monitor,
                            window_ctx,
                            png_bytes,
                            true,
                            backend_c,
                            ui_tx_c,
                            new_cancel_rx,
                        )
                        .await;
                    });
                }
            }
            DaemonCmd::Dismiss => {
                overlay_open = false;
                if let Some(tx) = cancel_tx.take() {
                    let _ = tx.send(true);
                }
            }
            DaemonCmd::Quit => {
                if let Some(tx) = cancel_tx.take() {
                    let _ = tx.send(true);
                }
                break;
            }
        }
    }
}

async fn start_session(
    session_id: u64,
    bypass_cache: bool,
    backend: &Arc<SharedBackend>,
    ui_tx: &async_channel::Sender<OverlayEvent>,
    cancel_tx: &mut Option<watch::Sender<bool>>,
    last_capture: &mut Option<(MonitorInfo, WindowContext, Vec<u8>)>,
    overlay_open: &mut bool,
) {
    if let Some(tx) = cancel_tx.take() {
        let _ = tx.send(true);
    }

    let capture_res = tokio::task::spawn_blocking(|| -> Result<(MonitorInfo, WindowContext, Vec<u8>)> {
        let monitor = capture::query_focused_monitor()?;
        let window_ctx = capture::query_active_window();
        let png = capture::capture_monitor_png(&monitor.name)?;
        Ok((monitor, window_ctx, png))
    })
    .await;

    let (monitor, window_ctx, png_bytes) = match capture_res {
        Ok(Ok(data)) => data,
        Ok(Err(err)) => {
            tracing::error!(%err, "screen capture failed");
            return;
        }
        Err(err) => {
            tracing::error!(%err, "screen capture task failed");
            return;
        }
    };

    *last_capture = Some((monitor.clone(), window_ctx.clone(), png_bytes.clone()));
    *overlay_open = true;

    let (new_cancel_tx, new_cancel_rx) = watch::channel(false);
    *cancel_tx = Some(new_cancel_tx);

    let backend_c = backend.clone();
    let ui_tx_c = ui_tx.clone();
    tokio::spawn(async move {
        run_overlay_pipeline(
            session_id,
            monitor,
            window_ctx,
            png_bytes,
            bypass_cache,
            backend_c,
            ui_tx_c,
            new_cancel_rx,
        )
        .await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_overlay_pipeline(
    session_id: u64,
    monitor: MonitorInfo,
    window_ctx: WindowContext,
    png_bytes: Vec<u8>,
    bypass_cache: bool,
    backend: Arc<SharedBackend>,
    ui_tx: async_channel::Sender<OverlayEvent>,
    cancel_rx: watch::Receiver<bool>,
) {
    // 1. Show frozen backdrop immediately.
    let _ = ui_tx
        .send(OverlayEvent::BeginSession {
            session_id,
            monitor: monitor.clone(),
            png_bytes: png_bytes.clone(),
        })
        .await;

    // 2. Run PaddleOCR + grouping + language filter on blocking pool.
    struct OcrBatch {
        img_w: u32,
        img_h: u32,
        grouped: Vec<TextBlock>,
        foreign: Vec<(TextBlock, String, String)>,
    }

    let ocr = backend.ocr.clone();
    let lang = backend.lang.clone();
    let ocr_res = tokio::task::spawn_blocking(move || -> Result<OcrBatch> {
        let (img_w, img_h, lines) = ocr.recognize_png(&png_bytes)?;
        let grouped = group_lines(&lines);
        let foreign = grouped
            .iter()
            .filter_map(|b| match lang.classify(&b.text) {
                LangDecision::Foreign {
                    lang_code,
                    lang_name,
                } => Some((b.clone(), lang_code, lang_name)),
                LangDecision::Skip => None,
            })
            .collect();
        Ok(OcrBatch {
            img_w,
            img_h,
            grouped,
            foreign,
        })
    })
    .await;

    if *cancel_rx.borrow() {
        return;
    }

    let OcrBatch {
        img_w,
        img_h,
        grouped,
        foreign,
    } = match ocr_res {
        Ok(Ok(data)) => data,
        Ok(Err(err)) => {
            let _ = ui_tx
                .send(OverlayEvent::SessionError {
                    session_id,
                    message: format!("OCR failed: {err}"),
                })
                .await;
            return;
        }
        Err(err) => {
            let _ = ui_tx
                .send(OverlayEvent::SessionError {
                    session_id,
                    message: format!("OCR task failed: {err}"),
                })
                .await;
            return;
        }
    };

    let tx = monitor.pixel_to_logical(img_w, img_h);

    // 3. Look up cached translations in SQLite.
    let lookup_items: Vec<CacheLookupItem<'_>> = foreign
        .iter()
        .map(|(b, code, _)| CacheLookupItem {
            id: b.id,
            source_lang: code.as_str(),
            text: b.text.as_str(),
        })
        .collect();

    let (hits, misses) = if bypass_cache {
        (HashMap::new(), foreign.iter().map(|(b, _, _)| b.id).collect())
    } else {
        let cache = backend.cache.lock().await;
        cache
            .lookup_batch(MODEL_SLUG, &lookup_items)
            .unwrap_or_else(|_| (HashMap::new(), foreign.iter().map(|(b, _, _)| b.id).collect()))
    };

    let mut cards: Vec<OverlayCard> = foreign
        .iter()
        .map(|(b, code, lang_name)| {
            let cached = hits.get(&b.id);
            OverlayCard {
                id: b.id,
                logical_rect: tx.map_rect(&b.bbox),
                avg_line_height: b.avg_line_height * tx.scale_y,
                source_lang: cached
                    .map(|c| c.source_lang.clone())
                    .unwrap_or_else(|| code.clone()),
                lang_name: lang_name.clone(),
                original_text: b.text.clone(),
                english_text: cached.map(|c| c.english_text.clone()),
                nuance_note: cached.and_then(|c| c.nuance_note.clone()),
            }
        })
        .collect();

    let _ = ui_tx
        .send(OverlayEvent::OcrComplete {
            session_id,
            cards: cards.clone(),
            cache_hits: hits.len(),
            pending_count: misses.len(),
        })
        .await;

    if misses.is_empty() || *cancel_rx.borrow() {
        return;
    }

    // 4. Translate uncached blocks via persistent Codex App Server.
    let miss_set: std::collections::HashSet<usize> = misses.into_iter().collect();
    let req_blocks: Vec<TranslationRequestBlock> = foreign
        .iter()
        .filter(|(b, _, _)| miss_set.contains(&b.id))
        .map(|(b, code, _)| TranslationRequestBlock {
            id: b.id,
            detected_lang: code.clone(),
            text: b.text.clone(),
        })
        .collect();
    let surrounding = build_surrounding_snippets(&grouped);

    let outcome = {
        let mut codex = backend.codex.lock().await;
        codex
            .translate_blocks(&req_blocks, &window_ctx, &surrounding, cancel_rx)
            .await
    };

    match outcome {
        Ok(TranslateOutcome::Cancelled) => {}
        Ok(TranslateOutcome::Completed(results)) => {
            let mut result_map: HashMap<usize, codex::BlockTranslation> =
                results.into_iter().map(|r| (r.id, r)).collect();

            let mut to_store = Vec::new();
            let mut updated_cards = Vec::with_capacity(cards.len());
            for mut card in cards.drain(..) {
                if let Some(res) = result_map.remove(&card.id) {
                    if res.skip || res.english.is_empty() {
                        continue;
                    }
                    to_store.push(CachedTranslation {
                        source_text: card.original_text.clone(),
                        source_lang: card.source_lang.clone(),
                        english_text: res.english.clone(),
                        nuance_note: res.nuance.clone(),
                        model: MODEL_SLUG.to_string(),
                    });
                    card.english_text = Some(res.english);
                    card.nuance_note = res.nuance;
                    updated_cards.push(card);
                } else if card.english_text.is_some() {
                    updated_cards.push(card);
                }
            }

            if !to_store.is_empty() {
                let mut cache = backend.cache.lock().await;
                if let Err(err) = cache.upsert_batch(MODEL_SLUG, &to_store) {
                    tracing::warn!(%err, "failed to store translations in SQLite cache");
                }
                let _ = cache.prune(MAX_CACHE_ROWS);
            }

            let _ = ui_tx
                .send(OverlayEvent::TranslationsUpdated {
                    session_id,
                    cards: updated_cards,
                    error: None,
                })
                .await;
        }
        Err(err) => {
            tracing::error!(%err, "codex translation failed");
            // Keep any cached cards visible while surfacing the error in the HUD.
            cards.retain(|c| c.english_text.is_some());
            let _ = ui_tx
                .send(OverlayEvent::TranslationsUpdated {
                    session_id,
                    cards,
                    error: Some(format!("Codex error: {err}")),
                })
                .await;
        }
    }
}

fn build_surrounding_snippets(blocks: &[TextBlock]) -> Vec<String> {
    blocks
        .iter()
        .map(|b| b.text.trim())
        .filter(|t| t.chars().count() >= 2 && !grouping::is_standalone_handle(t))
        .map(str::to_string)
        .collect()
}

fn set_status(slot: &Arc<std::sync::Mutex<String>>, text: &str) {
    if let Ok(mut guard) = slot.lock() {
        *guard = text.to_string();
    }
}
