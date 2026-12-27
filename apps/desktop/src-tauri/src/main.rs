#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod instance;
mod notify;
mod wic;

use notify::{TauriNotifier, show_and_focus_main_window};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogResult};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use usb_sync_core::transport::{
    AuthState, DeviceDescriptor, RemoteEntry, ScanScope, TransportManager, TransportProvider,
};
use usb_sync_core::{
    EngineConfig, SessionRecord, StateStore, SyncEngine, SyncEvent, SyncReport, TransferMode,
    default_dest_root, default_state_db_path,
};
use usb_sync_sorter::{MediaCategory, PlannedAction, PlannerConfig, build_dry_run_plan};
use usb_sync_watcher::{WatcherConfig, WatcherDaemon};

/// Max file size auto-fetched for grid thumbnails (larger photos open on demand in the modal).
const MAX_GRID_THUMBNAIL_BYTES: u64 = 15 * 1024 * 1024;
/// Max video size pulled automatically on hover-to-preview (40 MB decimal).
const MAX_HOVER_VIDEO_BYTES: u64 = 40 * 1_000_000;
/// Max PDF size pulled automatically on hover-to-preview (25 MB decimal).
const MAX_HOVER_PDF_BYTES: u64 = 25 * 1_000_000;
const HQ_THUMB_MAX_PX: u32 = 480;
const HOVER_PHOTO_MAX_PX: u32 = 1200;
const PREVIEW_CACHE_SUBDIR: &str = "usb-sync-preview";
const THUMB_CACHE_SUBDIR: &str = "usb-sync-thumbs";

struct AppState {
    completed_destination: Mutex<Option<(String, PathBuf)>>,
    store: StateStore,
    state_db_path: PathBuf,
    preview_dir: Arc<Mutex<Option<PathBuf>>>,
    discovered_entries: Arc<Mutex<HashMap<String, (DeviceDescriptor, RemoteEntry)>>>,
    /// Caps concurrent USB thumbnail/preview workers to 2 so MTP stays responsive.
    thumb_sem: Arc<tokio::sync::Semaphore>,
    /// Serializes raw USB pulls per preview/thumb worker to prevent WPD driver contention.
    preview_lock: Arc<tokio::sync::Mutex<()>>,
    /// Set to `true` while a file transfer owns the USB/MTP endpoint so thumbnails,
    /// hover previews, and background watcher polling pause immediately.
    transfer_in_progress: Arc<AtomicBool>,
    /// Shared preemption flag checked inside background thumbnail/preview chunk-read loops
    /// so an incoming transfer aborts in-flight background I/O and acquires WPD immediately.
    cancel_background_io: Arc<AtomicBool>,
    /// Active cancellation token paired with `cancel_background_io` for chunk-read preemption.
    bg_cancel_token: Arc<Mutex<CancellationToken>>,
    /// Shared singleton ADB/WPD providers reused across commands and watcher daemon.
    adb_provider: Arc<dyn TransportProvider>,
    #[cfg(windows)]
    wpd_provider: Arc<dyn TransportProvider>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    watcher_cancel: CancellationToken,
}

impl AppState {
    fn current_bg_token(&self) -> CancellationToken {
        self.bg_cancel_token
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn background_io_blocked(&self) -> bool {
        self.transfer_in_progress.load(Ordering::Acquire)
            || self.cancel_background_io.load(Ordering::Acquire)
    }
}

struct TransferActiveGuard {
    active: Arc<Mutex<Option<CancellationToken>>>,
    token: CancellationToken,
    transfer_flag: Arc<AtomicBool>,
    cancel_bg_flag: Arc<AtomicBool>,
    bg_token: Arc<Mutex<CancellationToken>>,
}

impl TransferActiveGuard {
    fn acquire(state: &AppState) -> Result<Self, String> {
        // Reserve before opening a device. A rejected second request must never
        // resume background I/O or clear the first request's cancellation slot.
        let mut active = state.active_cancel.lock().map_err(|_| "lock poisoned")?;
        if QUITTING.load(Ordering::Acquire) {
            return Err("Transfer is closing.".into());
        }
        if active.is_some() {
            return Err("A sync transfer is already running.".to_string());
        }
        let token = CancellationToken::new();
        *active = Some(token.clone());
        state.transfer_in_progress.store(true, Ordering::SeqCst);
        state.cancel_background_io.store(true, Ordering::SeqCst);
        if let Ok(guard) = state.bg_cancel_token.lock() {
            guard.cancel();
        }
        Ok(Self {
            active: Arc::clone(&state.active_cancel),
            token,
            transfer_flag: Arc::clone(&state.transfer_in_progress),
            cancel_bg_flag: Arc::clone(&state.cancel_background_io),
            bg_token: Arc::clone(&state.bg_cancel_token),
        })
    }
}

impl Drop for TransferActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.bg_token.lock() {
            *guard = CancellationToken::new();
        }
        self.cancel_bg_flag.store(false, Ordering::SeqCst);
        self.transfer_flag.store(false, Ordering::SeqCst);
        if let Ok(mut active) = self.active.lock() {
            *active = None;
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct HoverPreviewResponse {
    path: Option<String>,
    mime_kind: String,
    too_large: bool,
    size_bytes: u64,
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    fallback_thumbnail: bool,
    #[serde(default)]
    codec_missing: bool,
}

#[derive(Debug, Clone, Serialize)]
struct HqThumbnailResponse {
    path: String,
    fallback_thumbnail: bool,
    codec_missing: bool,
}

#[derive(Debug, Clone, Serialize)]
struct FilePreviewResponse {
    path: String,
    fallback_thumbnail: bool,
    codec_missing: bool,
}

fn is_heic_ext(file_name: &str) -> bool {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "heic" | "heif")
}

/// Decodes `src_path` to JPEG using Windows WIC for `.heic`/`.heif` (zero `libheif` C++ deps),
/// or the pure-Rust `image` crate for standard formats (JPG/PNG/WebP/GIF/BMP).
/// Returns `(orig_w, orig_h)` on success, or `(codec_missing, error_message)`.
fn decode_photo_to_jpeg(
    file_name: &str,
    src_path: &Path,
    dst_path: &Path,
    max_px: u32,
    quality: u8,
) -> Result<(u32, u32), (bool, String)> {
    if is_heic_ext(file_name) {
        wic::decode_to_jpeg_wic(src_path, dst_path, max_px, quality as f32 / 100.0).map_err(|e| {
            match e {
                wic::WicError::CodecMissing(msg) => (true, msg),
                wic::WicError::Other(msg) => (false, msg),
            }
        })
    } else {
        resize_to_jpeg(src_path, dst_path, max_px, quality).map_err(|msg| (false, msg))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct SyncOptionsRequest {
    reviewed_ids: Option<HashSet<String>>,
    dest: String,
    device_id: Option<String>,
    /// `"copy"` (default) or `"cut"`
    mode: Option<String>,
    transport: Option<String>,
    limit: Option<usize>,
    /// Decimal MB (1 MB = 1,000,000 bytes)
    max_size_mb: Option<u64>,
    exclude_whatsapp_sent: Option<bool>,
    separate_screen_recordings: Option<bool>,
    /// Explicit approval flag required before destructive Cut deletion is allowed.
    confirm_delete: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct TransferSelectedRequest {
    file_ids: Vec<String>,
    dest: String,
    /// `"copy"` (default) or `"cut"`
    mode: Option<String>,
    device_id: Option<String>,
    transport: Option<String>,
    separate_screen_recordings: Option<bool>,
    confirm_delete: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct BrowserFileItem {
    id: String,
    name: String,
    rel_path: String,
    /// Display bucket: `"Photos"`, `"Videos"`, `"Screenshots"`, `"Apps"`, `"Documents"`
    category: String,
    app_name: Option<String>,
    size_bytes: u64,
    date_taken: Option<String>,
    already_synced: bool,
    planned_dest_path: Option<String>,
    /// `"image" | "video" | "audio" | "document"`
    mime_kind: String,
}

#[derive(Debug, Clone, Serialize)]
struct DeviceFilesResponse {
    device: DeviceDescriptor,
    usb_mode_label: String,
    files: Vec<BrowserFileItem>,
}

#[derive(Debug, Clone, Serialize)]
struct CategoryBucket {
    key: String,
    label: String,
    count: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
struct DryRunResponse {
    report: SyncReport,
    tree_text: String,
    categories: Vec<CategoryBucket>,
}

#[derive(Debug, Clone, Serialize)]
struct LiveProgressEvent {
    phase: String,
    files_done: u64,
    total_files: u64,
    bytes_done: u64,
    total_bytes: u64,
    percent: f64,
    speed_mb_s: f64,
    current_file: String,
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CompletedFileEvent {
    name: String,
    rel_path: String,
    abs_path: String,
    deduped: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SyncErrorEvent {
    file: String,
    error: String,
}

#[derive(Debug, Clone, Serialize)]
struct AppInfo {
    default_dest: String,
    state_db_path: String,
    autostart_enabled: bool,
    preview_cache_dir: String,
}

fn resolve_preview_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .cache_dir()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join(PREVIEW_CACHE_SUBDIR)
}

fn resolve_thumb_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .cache_dir()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join(THUMB_CACHE_SUBDIR)
}

fn cache_key_for_entry(device_id: &str, file_id: &str, entry: &RemoteEntry) -> String {
    let raw = format!(
        "{device_id:?}:{file_id}:{}",
        entry.modified_at_epoch.unwrap_or(0)
    );
    blake3::hash(raw.as_bytes()).to_hex().to_string()
}

/// Decodes `src_path`, returns original `(width, height)`, downscales to `max_px` (Lanczos3),
/// and writes a crisp RGB JPEG atomically to `dst_path`.
fn resize_to_jpeg(
    src_path: &Path,
    dst_path: &Path,
    max_px: u32,
    quality: u8,
) -> Result<(u32, u32), String> {
    use image::codecs::jpeg::JpegEncoder;
    use image::imageops::FilterType;
    use std::io::BufWriter;

    let img = image::open(src_path).map_err(|e| format!("image decode failed: {e}"))?;
    let orig_w = img.width();
    let orig_h = img.height();
    let resized = if orig_w > max_px || orig_h > max_px {
        img.resize(max_px, max_px, FilterType::Lanczos3)
    } else {
        img
    };
    let rgb = resized.to_rgb8();

    let tmp_path = dst_path.with_extension("jpg.tmp");
    let file = std::fs::File::create(&tmp_path).map_err(|e| e.to_string())?;
    let writer = BufWriter::new(file);
    let mut encoder = JpegEncoder::new_with_quality(writer, quality);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("jpeg encode failed: {e}")
        })?;
    std::fs::rename(&tmp_path, dst_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })?;
    Ok((orig_w, orig_h))
}

fn cleanup_preview_dir(preview_dir: &Arc<Mutex<Option<PathBuf>>>) {
    if let Ok(guard) = preview_dir.lock() {
        if let Some(ref dir) = *guard {
            if dir.exists() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

fn build_manager(state: &AppState, transport: Option<&str>) -> TransportManager {
    match transport.unwrap_or("auto") {
        "adb" => TransportManager::new(vec![Arc::clone(&state.adb_provider)]),
        #[cfg(windows)]
        "wpd" => TransportManager::new(vec![Arc::clone(&state.wpd_provider)]),
        _ => {
            let mut providers = vec![Arc::clone(&state.adb_provider)];
            #[cfg(windows)]
            providers.push(Arc::clone(&state.wpd_provider));
            TransportManager::new(providers)
        }
    }
}

async fn resolve_transport(
    manager: &TransportManager,
    device_id: Option<&str>,
) -> Result<(DeviceDescriptor, Arc<dyn usb_sync_core::DeviceTransport>), String> {
    let devices = manager.discover_all().await;
    let ready: Vec<_> = devices
        .into_iter()
        .filter(|d| d.auth_state == AuthState::Ready)
        .collect();

    let selected = if let Some(filter) = device_id.filter(|s| !s.trim().is_empty()) {
        ready
            .into_iter()
            .find(|d| d.id.0 == filter || d.serial_or_hw_id == filter || d.display_name == filter)
            .ok_or_else(|| format!("Authorized device '{filter}' not found."))?
    } else if ready.len() == 1 {
        ready.into_iter().next().unwrap()
    } else if ready.is_empty() {
        return Err(
            "No authorized Android device found. Enable USB Debugging (ADB) or unlock your phone in File/Photo Transfer mode."
                .to_string(),
        );
    } else {
        return Err(format!(
            "Multiple authorized devices detected ({}). Select one first.",
            ready
                .iter()
                .map(|d| d.display_name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };

    let transport = manager
        .open_device(&selected)
        .await
        .map_err(|e| e.to_string())?;
    Ok((selected, transport))
}

fn infer_mime_kind(file_name: &str, category: Option<MediaCategory>) -> &'static str {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" | "heif" | "avif"
    ) {
        return "image";
    }
    if matches!(
        ext.as_str(),
        "mp4" | "mov" | "m4v" | "3gp" | "mkv" | "webm" | "avi"
    ) {
        return "video";
    }
    if ext == "pdf" {
        return "pdf";
    }
    if matches!(
        ext.as_str(),
        "mp3" | "m4a" | "wav" | "flac" | "ogg" | "opus" | "aac"
    ) {
        return "audio";
    }
    match category {
        Some(MediaCategory::Photo | MediaCategory::Screenshot) => "image",
        Some(MediaCategory::Video | MediaCategory::ScreenRecording) => "video",
        Some(MediaCategory::Audio) => "audio",
        _ => "document",
    }
}

fn browser_category_label(cat: Option<MediaCategory>) -> &'static str {
    match cat {
        Some(MediaCategory::Photo) => "Photos",
        Some(MediaCategory::Video | MediaCategory::ScreenRecording) => "Videos",
        Some(MediaCategory::Screenshot) => "Screenshots",
        Some(MediaCategory::App) => "Apps",
        Some(MediaCategory::Document | MediaCategory::Audio) | None => "Documents",
    }
}

fn build_engine_config(
    req: &SyncOptionsRequest,
    state_db_path: PathBuf,
    dry_run: bool,
) -> EngineConfig {
    let dest = if req.dest.trim().is_empty() {
        default_dest_root()
    } else {
        PathBuf::from(req.dest.trim())
    };
    let mut cfg = EngineConfig::new(dest);
    cfg.state_db_path = state_db_path;
    cfg.transfer_mode = if matches!(req.mode.as_deref(), Some("cut") | Some("move")) {
        TransferMode::Cut
    } else {
        TransferMode::Copy
    };
    cfg.dry_run = dry_run;
    cfg.max_files = req.limit.filter(|&n| n > 0);
    cfg.planner.max_file_size_bytes = req
        .max_size_mb
        .filter(|&mb| mb > 0)
        .map(|mb| mb.saturating_mul(1_000_000));
    cfg.planner.include_whatsapp_sent = !req.exclude_whatsapp_sent.unwrap_or(false);
    cfg.planner.separate_screen_recordings = req.separate_screen_recordings.unwrap_or(false);
    cfg
}

fn summarize_categories(report: &SyncReport) -> Vec<CategoryBucket> {
    let mut photo = (0u64, 0u64);
    let mut video = (0u64, 0u64);
    let mut screenshot = (0u64, 0u64);
    let mut app = (0u64, 0u64);
    let mut doc = (0u64, 0u64);

    for item in &report.plan.items {
        if item.action != PlannedAction::Copy {
            continue;
        }
        let sz = item.entry.size_bytes;
        match item.category {
            Some(MediaCategory::Photo) => {
                photo.0 += 1;
                photo.1 += sz;
            }
            Some(MediaCategory::Video | MediaCategory::ScreenRecording) => {
                video.0 += 1;
                video.1 += sz;
            }
            Some(MediaCategory::Screenshot) => {
                screenshot.0 += 1;
                screenshot.1 += sz;
            }
            Some(MediaCategory::App) => {
                app.0 += 1;
                app.1 += sz;
            }
            Some(MediaCategory::Document | MediaCategory::Audio) | None => {
                doc.0 += 1;
                doc.1 += sz;
            }
        }
    }

    vec![
        CategoryBucket {
            key: "photo".into(),
            label: "Photos".into(),
            count: photo.0,
            bytes: photo.1,
        },
        CategoryBucket {
            key: "video".into(),
            label: "Videos".into(),
            count: video.0,
            bytes: video.1,
        },
        CategoryBucket {
            key: "screenshot".into(),
            label: "Screenshots".into(),
            count: screenshot.0,
            bytes: screenshot.1,
        },
        CategoryBucket {
            key: "app".into(),
            label: "Apps".into(),
            count: app.0,
            bytes: app.1,
        },
        CategoryBucket {
            key: "document".into(),
            label: "Documents".into(),
            count: doc.0,
            bytes: doc.1,
        },
    ]
}

#[tauri::command]
fn save_destination(state: State<'_, AppState>, destination: String) -> Result<(), String> {
    state
        .store
        .save_desktop_destination(&destination)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_app_info(app: AppHandle, state: State<'_, AppState>) -> Result<AppInfo, String> {
    let autostart_enabled = app.autolaunch().is_enabled().unwrap_or(false);
    let preview_cache_dir = resolve_preview_dir(&app).display().to_string();
    Ok(AppInfo {
        default_dest: state
            .store
            .desktop_destination()
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| default_dest_root().display().to_string()),
        state_db_path: state.state_db_path.display().to_string(),
        autostart_enabled,
        preview_cache_dir,
    })
}

#[tauri::command]
async fn list_devices(
    state: State<'_, AppState>,
    transport: Option<String>,
) -> Result<Vec<DeviceDescriptor>, String> {
    // Avoid touching WPD while an active transfer owns the MTP endpoint.
    let eff = if state.transfer_in_progress.load(Ordering::Acquire) {
        Some("adb")
    } else {
        transport.as_deref()
    };
    let manager = build_manager(&state, eff);
    Ok(manager.discover_all().await)
}

#[tauri::command]
async fn list_device_files(
    state: State<'_, AppState>,
    device_id: Option<String>,
    transport: Option<String>,
    dest: Option<String>,
    exclude_whatsapp_sent: Option<bool>,
    separate_screen_recordings: Option<bool>,
) -> Result<DeviceFilesResponse, String> {
    if state.transfer_in_progress.load(Ordering::Acquire) {
        return Err("Transfer in progress — wait for it to finish before refreshing.".to_string());
    }
    let manager = build_manager(&state, transport.as_deref());
    let (device, active_transport) = resolve_transport(&manager, device_id.as_deref()).await?;
    let usb_mode = active_transport.detect_mode().await.unwrap_or(device.mode);

    let (tx, mut rx) = mpsc::channel::<RemoteEntry>(256);
    let scope = ScanScope {
        mode: usb_mode,
        storage_ids: Vec::new(),
        include_whatsapp_sent: !exclude_whatsapp_sent.unwrap_or(false),
        exclude_globs: Vec::new(),
    };
    let t_scan = Arc::clone(&active_transport);
    let scan_task =
        tokio::spawn(async move { t_scan.scan_files(scope, tx, CancellationToken::new()).await });

    let mut discovered = Vec::new();
    while let Some(entry) = rx.recv().await {
        discovered.push(entry);
    }
    let scan_res = scan_task
        .await
        .map_err(|e| format!("scan task failed: {e}"))?;
    let _ = active_transport.close().await;
    scan_res.map_err(|e| e.to_string())?;

    let dest_root_str = dest
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_dest_root().display().to_string());
    let lookup = state
        .store
        .device_scoped_lookup(&device.id.0, &dest_root_str);
    let planner_cfg = PlannerConfig {
        include_whatsapp_sent: !exclude_whatsapp_sent.unwrap_or(false),
        separate_screen_recordings: separate_screen_recordings.unwrap_or(false),
        ..PlannerConfig::default()
    };
    let plan = build_dry_run_plan(&discovered, usb_mode, &planner_cfg, &lookup)
        .map_err(|e| e.to_string())?;

    let mut cache_map = HashMap::with_capacity(plan.items.len());
    let mut files = Vec::with_capacity(plan.items.len());

    for item in plan.items {
        if matches!(
            item.action,
            PlannedAction::SkipExcluded | PlannedAction::SkipOutOfScope
        ) {
            continue;
        }
        let already_synced = item.action == PlannedAction::SkipAlreadySynced;
        let mime_kind = infer_mime_kind(&item.entry.file_name, item.category).to_string();
        let category = browser_category_label(item.category).to_string();
        let date_taken = item.date.as_ref().map(|d| d.iso.clone());

        cache_map.insert(
            item.source_identity.clone(),
            (device.clone(), item.entry.clone()),
        );
        files.push(BrowserFileItem {
            id: item.source_identity,
            name: item.entry.file_name,
            rel_path: item.entry.logical_rel_path,
            category,
            app_name: item.app_name,
            size_bytes: item.entry.size_bytes,
            date_taken,
            already_synced,
            planned_dest_path: item.planned_rel_path,
            mime_kind,
        });
    }

    // Sort newest first so recent camera photos/videos appear at the top.
    files.sort_by(|a, b| {
        b.date_taken
            .as_deref()
            .unwrap_or("")
            .cmp(a.date_taken.as_deref().unwrap_or(""))
            .then_with(|| a.name.cmp(&b.name))
    });

    if let Ok(mut guard) = state.discovered_entries.lock() {
        *guard = cache_map;
    }

    Ok(DeviceFilesResponse {
        usb_mode_label: usb_mode.display_label().to_string(),
        device,
        files,
    })
}

#[tauri::command]
async fn get_fast_thumbnail(
    app: AppHandle,
    state: State<'_, AppState>,
    file_id: String,
) -> Result<Option<String>, String> {
    let (device, entry) = {
        let guard = state
            .discovered_entries
            .lock()
            .map_err(|_| "preview index poisoned")?;
        guard
            .get(&file_id)
            .cloned()
            .ok_or_else(|| "File not in current scan".to_string())?
    };

    let thumb_root = resolve_thumb_dir(&app);
    std::fs::create_dir_all(&thumb_root).map_err(|e| e.to_string())?;
    let key = cache_key_for_entry(&device.id.0, &file_id, &entry);
    let fast_path = thumb_root.join(format!("{key}_mtp.jpg"));
    if fast_path.exists() {
        return Ok(Some(fast_path.display().to_string()));
    }
    if state.transfer_in_progress.load(Ordering::Acquire) {
        return Ok(None);
    }

    let _permit = state
        .thumb_sem
        .acquire()
        .await
        .map_err(|_| "thumbnail worker stopped".to_string())?;
    if state.transfer_in_progress.load(Ordering::Acquire) {
        return Ok(None);
    }
    let manager = build_manager(
        &state,
        Some(match device.transport {
            usb_sync_core::TransportKind::Adb => "adb",
            _ => "wpd",
        }),
    );
    let transport = manager
        .open_device(&device)
        .await
        .map_err(|e| e.to_string())?;
    let res = transport.pull_thumbnail(&entry, &fast_path).await;
    let _ = transport.close().await;
    match res {
        Ok(Some(_)) => Ok(Some(fast_path.display().to_string())),
        _ => Ok(None),
    }
}

#[tauri::command]
async fn get_hq_thumbnail(
    app: AppHandle,
    state: State<'_, AppState>,
    file_id: String,
) -> Result<HqThumbnailResponse, String> {
    let (device, entry) = {
        let guard = state
            .discovered_entries
            .lock()
            .map_err(|_| "preview index poisoned")?;
        guard
            .get(&file_id)
            .cloned()
            .ok_or_else(|| "File not in current scan".to_string())?
    };

    let mime_kind = infer_mime_kind(&entry.file_name, None);
    if mime_kind != "image" {
        return Err("thumbnail_not_image".to_string());
    }

    let thumb_root = resolve_thumb_dir(&app);
    std::fs::create_dir_all(&thumb_root).map_err(|e| e.to_string())?;
    let key = cache_key_for_entry(&device.id.0, &file_id, &entry);
    let hq_path = thumb_root.join(format!("{key}_480.jpg"));
    if hq_path.exists() {
        return Ok(HqThumbnailResponse {
            path: hq_path.display().to_string(),
            fallback_thumbnail: false,
            codec_missing: false,
        });
    }

    if entry.size_bytes > MAX_GRID_THUMBNAIL_BYTES {
        // Too large for auto-grid raw pull: return MTP/PTP thumbnail if available.
        let fast_path = thumb_root.join(format!("{key}_mtp.jpg"));
        if fast_path.exists() {
            return Ok(HqThumbnailResponse {
                path: fast_path.display().to_string(),
                fallback_thumbnail: true,
                codec_missing: false,
            });
        }
        return Err("thumbnail_skipped_large".to_string());
    }

    if state.background_io_blocked() {
        return Err("transfer_in_progress".to_string());
    }

    // Cap concurrent USB thumbnail workers to 2 so MTP stays responsive (WPD lock serializes to 1).
    let _permit = state
        .thumb_sem
        .acquire()
        .await
        .map_err(|_| "thumbnail worker stopped".to_string())?;
    if hq_path.exists() {
        return Ok(HqThumbnailResponse {
            path: hq_path.display().to_string(),
            fallback_thumbnail: false,
            codec_missing: false,
        });
    }
    if state.background_io_blocked() {
        return Err("transfer_in_progress".to_string());
    }

    let preview_root = resolve_preview_dir(&app);
    if let Ok(mut slot) = state.preview_dir.lock() {
        *slot = Some(preview_root.clone());
    }
    std::fs::create_dir_all(&preview_root).map_err(|e| e.to_string())?;
    let ext = Path::new(&entry.file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "jpg".to_string());
    let raw_tmp = preview_root.join(format!("{key}_raw.{ext}"));

    let bg_tok = state.current_bg_token();
    let manager = build_manager(
        &state,
        Some(match device.transport {
            usb_sync_core::TransportKind::Adb => "adb",
            _ => "wpd",
        }),
    );
    let transport = manager
        .open_device(&device)
        .await
        .map_err(|e| e.to_string())?;
    let noop: usb_sync_core::ProgressSink = Arc::new(|_| {});
    let pull_res = transport.pull_file(&entry, &raw_tmp, 0, noop, bg_tok).await;
    let fast_fallback_path = thumb_root.join(format!("{key}_mtp.jpg"));
    let _ = pull_res.map_err(|e| {
        let _ = std::fs::remove_file(&raw_tmp);
        if matches!(e, usb_sync_core::TransportError::Cancelled) || state.background_io_blocked() {
            "transfer_in_progress".to_string()
        } else {
            e.to_string()
        }
    })?;
    if state.background_io_blocked() {
        let _ = std::fs::remove_file(&raw_tmp);
        return Err("transfer_in_progress".to_string());
    }

    let name_c = entry.file_name.clone();
    let src_c = raw_tmp.clone();
    let dst_c = hq_path.clone();
    let resize_res = tokio::task::spawn_blocking(move || {
        decode_photo_to_jpeg(&name_c, &src_c, &dst_c, HQ_THUMB_MAX_PX, 85)
    })
    .await
    .map_err(|e| e.to_string())?;

    match resize_res {
        Ok(_) => {
            let _ = std::fs::remove_file(&raw_tmp);
            let _ = transport.close().await;
            Ok(HqThumbnailResponse {
                path: hq_path.display().to_string(),
                fallback_thumbnail: false,
                codec_missing: false,
            })
        }
        Err((codec_missing, err)) => {
            tracing::debug!(file = %entry.file_name, codec_missing, error = %err, "HQ thumbnail decode skipped");
            // Fall back to cached or freshly pulled native WPD/PTP JPEG thumbnail.
            if fast_fallback_path.exists()
                || matches!(
                    transport.pull_thumbnail(&entry, &fast_fallback_path).await,
                    Ok(Some(_))
                )
            {
                let _ = std::fs::remove_file(&raw_tmp);
                let _ = transport.close().await;
                return Ok(HqThumbnailResponse {
                    path: fast_fallback_path.display().to_string(),
                    fallback_thumbnail: true,
                    codec_missing,
                });
            }
            let _ = transport.close().await;
            if is_heic_ext(&entry.file_name) {
                let _ = std::fs::remove_file(&raw_tmp);
                return Err(if codec_missing {
                    "heif_codec_missing".to_string()
                } else {
                    err
                });
            }
            // Last resort for formats WebView2 can decode natively.
            Ok(HqThumbnailResponse {
                path: raw_tmp.display().to_string(),
                fallback_thumbnail: false,
                codec_missing: false,
            })
        }
    }
}

#[tauri::command]
async fn get_hover_preview(
    app: AppHandle,
    state: State<'_, AppState>,
    file_id: String,
) -> Result<HoverPreviewResponse, String> {
    let (device, entry) = {
        let guard = state
            .discovered_entries
            .lock()
            .map_err(|_| "preview index poisoned")?;
        guard
            .get(&file_id)
            .cloned()
            .ok_or_else(|| "File not in current scan".to_string())?
    };

    let mime_kind = infer_mime_kind(&entry.file_name, None).to_string();
    let preview_root = resolve_preview_dir(&app);
    if let Ok(mut slot) = state.preview_dir.lock() {
        *slot = Some(preview_root.clone());
    }
    std::fs::create_dir_all(&preview_root).map_err(|e| e.to_string())?;
    let key = cache_key_for_entry(&device.id.0, &file_id, &entry);

    if mime_kind == "video" || mime_kind == "pdf" {
        let max_bytes = if mime_kind == "pdf" {
            MAX_HOVER_PDF_BYTES
        } else {
            MAX_HOVER_VIDEO_BYTES
        };
        if entry.size_bytes > max_bytes {
            return Ok(HoverPreviewResponse {
                path: None,
                mime_kind,
                too_large: true,
                size_bytes: entry.size_bytes,
                width: None,
                height: None,
                fallback_thumbnail: false,
                codec_missing: false,
            });
        }
        let default_ext = if mime_kind == "pdf" { "pdf" } else { "mp4" };
        let ext = Path::new(&entry.file_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| default_ext.to_string());
        let cache_path = preview_root.join(format!("{key}.{ext}"));
        if cache_path.exists() {
            if let Ok(meta) = std::fs::metadata(&cache_path) {
                if meta.len() == entry.size_bytes {
                    return Ok(HoverPreviewResponse {
                        path: Some(cache_path.display().to_string()),
                        mime_kind,
                        too_large: false,
                        size_bytes: entry.size_bytes,
                        width: None,
                        height: None,
                        fallback_thumbnail: false,
                        codec_missing: false,
                    });
                }
            }
        }
        if state.background_io_blocked() {
            return Err("transfer_in_progress".to_string());
        }
        let _guard = state.preview_lock.lock().await;
        if state.background_io_blocked() {
            return Err("transfer_in_progress".to_string());
        }
        let bg_tok = state.current_bg_token();
        let manager = build_manager(
            &state,
            Some(match device.transport {
                usb_sync_core::TransportKind::Adb => "adb",
                _ => "wpd",
            }),
        );
        let transport = manager
            .open_device(&device)
            .await
            .map_err(|e| e.to_string())?;
        let tmp_path = preview_root.join(format!("{key}.part"));
        let noop: usb_sync_core::ProgressSink = Arc::new(|_| {});
        let pull_res = transport
            .pull_file(&entry, &tmp_path, 0, noop, bg_tok)
            .await;
        let _ = transport.close().await;
        let _ = pull_res.map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            if matches!(e, usb_sync_core::TransportError::Cancelled)
                || state.background_io_blocked()
            {
                "transfer_in_progress".to_string()
            } else {
                e.to_string()
            }
        })?;
        std::fs::rename(&tmp_path, &cache_path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            e.to_string()
        })?;
        return Ok(HoverPreviewResponse {
            path: Some(cache_path.display().to_string()),
            mime_kind,
            too_large: false,
            size_bytes: entry.size_bytes,
            width: None,
            height: None,
            fallback_thumbnail: false,
            codec_missing: false,
        });
    }

    if mime_kind != "image" {
        return Ok(HoverPreviewResponse {
            path: None,
            mime_kind,
            too_large: false,
            size_bytes: entry.size_bytes,
            width: None,
            height: None,
            fallback_thumbnail: false,
            codec_missing: false,
        });
    }

    let hover_path = preview_root.join(format!("{key}_1200.jpg"));
    let dim_path = preview_root.join(format!("{key}_1200.dim"));
    if hover_path.exists() {
        let dims = std::fs::read_to_string(&dim_path).ok().and_then(|s| {
            let (w, h) = s.trim().split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        });
        return Ok(HoverPreviewResponse {
            path: Some(hover_path.display().to_string()),
            mime_kind,
            too_large: false,
            size_bytes: entry.size_bytes,
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            fallback_thumbnail: false,
            codec_missing: false,
        });
    }

    if state.background_io_blocked() {
        return Err("transfer_in_progress".to_string());
    }
    let _permit = state
        .thumb_sem
        .acquire()
        .await
        .map_err(|_| "preview worker stopped".to_string())?;
    if state.background_io_blocked() {
        return Err("transfer_in_progress".to_string());
    }
    let ext = Path::new(&entry.file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "jpg".to_string());
    let raw_tmp = preview_root.join(format!("{key}_hover_raw.{ext}"));

    let bg_tok = state.current_bg_token();
    let manager = build_manager(
        &state,
        Some(match device.transport {
            usb_sync_core::TransportKind::Adb => "adb",
            _ => "wpd",
        }),
    );
    let transport = manager
        .open_device(&device)
        .await
        .map_err(|e| e.to_string())?;
    let noop: usb_sync_core::ProgressSink = Arc::new(|_| {});
    let pull_res = transport.pull_file(&entry, &raw_tmp, 0, noop, bg_tok).await;
    let _ = pull_res.map_err(|e| {
        let _ = std::fs::remove_file(&raw_tmp);
        if matches!(e, usb_sync_core::TransportError::Cancelled) || state.background_io_blocked() {
            "transfer_in_progress".to_string()
        } else {
            e.to_string()
        }
    })?;
    if state.background_io_blocked() {
        let _ = std::fs::remove_file(&raw_tmp);
        let _ = transport.close().await;
        return Err("transfer_in_progress".to_string());
    }

    let name_c = entry.file_name.clone();
    let src_c = raw_tmp.clone();
    let dst_c = hover_path.clone();
    let resize_res = tokio::task::spawn_blocking(move || {
        decode_photo_to_jpeg(&name_c, &src_c, &dst_c, HOVER_PHOTO_MAX_PX, 88)
    })
    .await
    .map_err(|e| e.to_string())?;

    match resize_res {
        Ok((w, h)) => {
            let _ = std::fs::remove_file(&raw_tmp);
            let _ = transport.close().await;
            let _ = std::fs::write(&dim_path, format!("{w}x{h}"));
            Ok(HoverPreviewResponse {
                path: Some(hover_path.display().to_string()),
                mime_kind,
                too_large: false,
                size_bytes: entry.size_bytes,
                width: Some(w),
                height: Some(h),
                fallback_thumbnail: false,
                codec_missing: false,
            })
        }
        Err((codec_missing, err)) => {
            tracing::debug!(file = %entry.file_name, codec_missing, error = %err, "hover photo decode skipped");
            let thumb_root = resolve_thumb_dir(&app);
            let _ = std::fs::create_dir_all(&thumb_root);
            let fast_fallback_path = thumb_root.join(format!("{key}_mtp.jpg"));
            if fast_fallback_path.exists()
                || matches!(
                    transport.pull_thumbnail(&entry, &fast_fallback_path).await,
                    Ok(Some(_))
                )
            {
                let _ = std::fs::remove_file(&raw_tmp);
                let _ = transport.close().await;
                return Ok(HoverPreviewResponse {
                    path: Some(fast_fallback_path.display().to_string()),
                    mime_kind,
                    too_large: false,
                    size_bytes: entry.size_bytes,
                    width: None,
                    height: None,
                    fallback_thumbnail: true,
                    codec_missing,
                });
            }
            let _ = transport.close().await;
            if is_heic_ext(&entry.file_name) {
                let _ = std::fs::remove_file(&raw_tmp);
                return Ok(HoverPreviewResponse {
                    path: None,
                    mime_kind,
                    too_large: false,
                    size_bytes: entry.size_bytes,
                    width: None,
                    height: None,
                    fallback_thumbnail: false,
                    codec_missing,
                });
            }
            Ok(HoverPreviewResponse {
                path: Some(raw_tmp.display().to_string()),
                mime_kind,
                too_large: false,
                size_bytes: entry.size_bytes,
                width: None,
                height: None,
                fallback_thumbnail: false,
                codec_missing: false,
            })
        }
    }
}

#[tauri::command]
async fn get_file_preview(
    app: AppHandle,
    state: State<'_, AppState>,
    file_id: String,
    thumbnail: Option<bool>,
) -> Result<FilePreviewResponse, String> {
    let is_thumb = thumbnail.unwrap_or(false);
    let (device, entry) = {
        let guard = state
            .discovered_entries
            .lock()
            .map_err(|_| "preview index poisoned")?;
        guard
            .get(&file_id)
            .cloned()
            .ok_or_else(|| "File not in current device scan. Click Refresh first.".to_string())?
    };

    let mime_kind = infer_mime_kind(&entry.file_name, None);
    if is_thumb && mime_kind != "image" {
        return Err("thumbnail_not_image".to_string());
    }
    if is_thumb && entry.size_bytes > MAX_GRID_THUMBNAIL_BYTES {
        return Err("thumbnail_skipped_large".to_string());
    }

    let preview_root = resolve_preview_dir(&app);
    if let Ok(mut slot) = state.preview_dir.lock() {
        *slot = Some(preview_root.clone());
    }
    std::fs::create_dir_all(&preview_root).map_err(|e| e.to_string())?;

    let ext = Path::new(&entry.file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "bin".to_string());
    // Share the same `{file_id:mtime}.{ext}` key with `get_hover_preview` so clicking
    // an already-hovered PDF/video opens instantaneously with zero second USB pull.
    let key_hash = cache_key_for_entry(&device.id.0, &file_id, &entry);
    let is_heic = is_heic_ext(&entry.file_name);
    let cache_path = preview_root.join(format!("{key_hash}.{ext}"));
    let heic_jpg_path = preview_root.join(format!("{key_hash}_modal.jpg"));

    // Instant disk cache hit.
    if is_heic && heic_jpg_path.exists() {
        return Ok(FilePreviewResponse {
            path: heic_jpg_path.display().to_string(),
            fallback_thumbnail: false,
            codec_missing: false,
        });
    }
    if !is_heic && cache_path.exists() {
        if let Ok(meta) = std::fs::metadata(&cache_path) {
            if meta.len() == entry.size_bytes {
                return Ok(FilePreviewResponse {
                    path: cache_path.display().to_string(),
                    fallback_thumbnail: false,
                    codec_missing: false,
                });
            }
        }
    }

    if state.transfer_in_progress.load(Ordering::Acquire) {
        return Err(
            "Transfer in progress — wait for it to finish before previewing another file."
                .to_string(),
        );
    }
    let _serial = state.preview_lock.lock().await;
    // Re-check cache after acquiring lock (avoids duplicate pulls while scrolling).
    if is_heic && heic_jpg_path.exists() {
        return Ok(FilePreviewResponse {
            path: heic_jpg_path.display().to_string(),
            fallback_thumbnail: false,
            codec_missing: false,
        });
    }
    if !is_heic && cache_path.exists() {
        if let Ok(meta) = std::fs::metadata(&cache_path) {
            if meta.len() == entry.size_bytes {
                return Ok(FilePreviewResponse {
                    path: cache_path.display().to_string(),
                    fallback_thumbnail: false,
                    codec_missing: false,
                });
            }
        }
    }
    if state.transfer_in_progress.load(Ordering::Acquire) {
        return Err(
            "Transfer in progress — wait for it to finish before previewing another file."
                .to_string(),
        );
    }

    let manager = build_manager(
        &state,
        Some(match device.transport {
            usb_sync_core::TransportKind::Adb => "adb",
            _ => "wpd",
        }),
    );
    let transport = manager
        .open_device(&device)
        .await
        .map_err(|e| e.to_string())?;

    let tmp_path = preview_root.join(format!("{key_hash}.part"));
    let noop: usb_sync_core::ProgressSink = Arc::new(|_| {});
    let pull_res = transport
        .pull_file(&entry, &tmp_path, 0, noop, CancellationToken::new())
        .await;
    let _ = pull_res.map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })?;

    std::fs::rename(&tmp_path, &cache_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })?;

    if is_heic {
        let src_c = cache_path.clone();
        let dst_c = heic_jpg_path.clone();
        let decode_res = tokio::task::spawn_blocking(move || {
            wic::decode_to_jpeg_wic(&src_c, &dst_c, 2400, 0.90)
        })
        .await
        .map_err(|e| e.to_string())?;

        match decode_res {
            Ok(_) => {
                let _ = std::fs::remove_file(&cache_path);
                let _ = transport.close().await;
                return Ok(FilePreviewResponse {
                    path: heic_jpg_path.display().to_string(),
                    fallback_thumbnail: false,
                    codec_missing: false,
                });
            }
            Err(wic_err) => {
                let codec_missing = matches!(wic_err, wic::WicError::CodecMissing(_));
                let thumb_root = resolve_thumb_dir(&app);
                let _ = std::fs::create_dir_all(&thumb_root);
                let fast_fallback_path = thumb_root.join(format!("{key_hash}_mtp.jpg"));
                if fast_fallback_path.exists()
                    || matches!(
                        transport.pull_thumbnail(&entry, &fast_fallback_path).await,
                        Ok(Some(_))
                    )
                {
                    let _ = std::fs::remove_file(&cache_path);
                    let _ = transport.close().await;
                    return Ok(FilePreviewResponse {
                        path: fast_fallback_path.display().to_string(),
                        fallback_thumbnail: true,
                        codec_missing,
                    });
                }
                let _ = std::fs::remove_file(&cache_path);
                let _ = transport.close().await;
                return Err(if codec_missing {
                    "Install free 'HEIF Image Extensions' from Microsoft Store for full-res HEIC previews.".to_string()
                } else {
                    wic_err.to_string()
                });
            }
        }
    }

    let _ = transport.close().await;
    Ok(FilePreviewResponse {
        path: cache_path.display().to_string(),
        fallback_thumbnail: false,
        codec_missing: false,
    })
}

#[tauri::command]
async fn run_dry_run(
    state: State<'_, AppState>,
    request: SyncOptionsRequest,
) -> Result<DryRunResponse, String> {
    let transfer_guard = TransferActiveGuard::acquire(&state)?;
    let manager = build_manager(&state, request.transport.as_deref());
    let (_desc, transport) = resolve_transport(&manager, request.device_id.as_deref()).await?;
    let cfg = build_engine_config(&request, state.state_db_path.clone(), true);
    let report = SyncEngine::new(state.store.clone(), cfg)
        .run(transport.clone(), None, transfer_guard.token.clone())
        .await;
    let _ = transport.close().await;
    let report = report.map_err(|e| e.to_string())?;
    let tree_text = report.plan.render_before_after_tree();
    let categories = summarize_categories(&report);
    Ok(DryRunResponse {
        report,
        tree_text,
        categories,
    })
}

#[tauri::command]
async fn start_sync(
    app: AppHandle,
    state: State<'_, AppState>,
    request: SyncOptionsRequest,
) -> Result<SyncReport, String> {
    let is_cut = matches!(request.mode.as_deref(), Some("cut") | Some("move"));
    if is_cut && !request.confirm_delete.unwrap_or(false) {
        return Err(
            "Cut / Move mode requires explicit confirmation before deleting verified originals."
                .to_string(),
        );
    }

    let transfer_guard = TransferActiveGuard::acquire(&state)?;
    let manager = build_manager(&state, request.transport.as_deref());
    let (desc, transport) = resolve_transport(&manager, request.device_id.as_deref()).await?;
    if is_cut && desc.device_kind.as_deref() == Some("iphone_ptp") {
        let _ = transport.close().await;
        return Err("Cut mode is not supported on iPhone PTP — switch to Copy mode.".to_string());
    }
    if request.device_id.as_deref() != Some(desc.id.0.as_str())
        || request.reviewed_ids.as_ref().is_none_or(HashSet::is_empty)
    {
        let _ = transport.close().await;
        return Err("Review the device and files in a new dry run before starting.".into());
    }
    let mut cfg = build_engine_config(&request, state.state_db_path.clone(), false);
    cfg.selected_source_identities = request.reviewed_ids;
    execute_sync_with_progress(
        app,
        state,
        transport,
        cfg,
        None,
        None,
        transfer_guard.token.clone(),
    )
    .await
}

fn lookup_cached_selected_entries(
    cache: &HashMap<String, (DeviceDescriptor, RemoteEntry)>,
    unique_ids: &[String],
    requested_device_id: Option<&str>,
) -> Option<(DeviceDescriptor, Vec<RemoteEntry>)> {
    if cache.is_empty() || unique_ids.is_empty() {
        return None;
    }
    let filter = requested_device_id.filter(|s| !s.trim().is_empty());
    let mut device: Option<DeviceDescriptor> = None;
    let mut entries = Vec::with_capacity(unique_ids.len());

    for id in unique_ids {
        let (dev, entry) = cache.get(id)?;
        if let Some(f) = filter {
            if dev.id.0 != f && dev.serial_or_hw_id != f && dev.display_name != f {
                return None;
            }
        }
        match &device {
            None => device = Some(dev.clone()),
            Some(first) if first.id != dev.id => return None,
            Some(_) => {}
        }
        entries.push(entry.clone());
    }

    device.map(|d| (d, entries))
}

#[tauri::command]
async fn transfer_selected_files(
    app: AppHandle,
    state: State<'_, AppState>,
    request: TransferSelectedRequest,
) -> Result<SyncReport, String> {
    if request.file_ids.is_empty() {
        return Err("No files selected.".to_string());
    }
    let is_cut = matches!(request.mode.as_deref(), Some("cut") | Some("move"));
    if is_cut && !request.confirm_delete.unwrap_or(false) {
        return Err(
            "Cut / Move mode requires explicit confirmation before deleting verified originals."
                .to_string(),
        );
    }

    // Deduplicate requested file IDs while preserving user selection order.
    let mut seen = HashSet::with_capacity(request.file_ids.len());
    let unique_ids: Vec<String> = request
        .file_ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();

    // Fast path: look up ONLY the requested IDs from the cached scan index so we never re-scan.
    let cached_hit = state.discovered_entries.lock().ok().and_then(|guard| {
        lookup_cached_selected_entries(&guard, &unique_ids, request.device_id.as_deref())
    });

    let dest = if request.dest.trim().is_empty() {
        default_dest_root()
    } else {
        PathBuf::from(request.dest.trim())
    };
    let mut cfg = EngineConfig::new(dest);
    cfg.state_db_path = state.state_db_path.clone();
    cfg.transfer_mode = if is_cut {
        TransferMode::Cut
    } else {
        TransferMode::Copy
    };
    cfg.planner.separate_screen_recordings = request.separate_screen_recordings.unwrap_or(false);
    cfg.selected_source_identities = Some(seen);

    let Some((cached_dev, selected_entries)) = cached_hit else {
        // Never silently re-scan the device on a selected-file transfer.
        return Err("File not in cache, please refresh".to_string());
    };
    if is_cut && cached_dev.device_kind.as_deref() == Some("iphone_ptp") {
        return Err("Cut mode is not supported on iPhone PTP — switch to Copy mode.".to_string());
    }

    let transfer_guard = TransferActiveGuard::acquire(&state)?;
    let total_files = selected_entries.len() as u64;
    let total_bytes: u64 = selected_entries.iter().map(|e| e.size_bytes).sum();
    let copying_label = selected_entries
        .first()
        .map(|e| format!("Copying {}...", e.file_name))
        .unwrap_or_else(|| format!("Copying {total_files} file(s)..."));

    // Emit "Preparing..." immediately (never "Scanning...") with exact selected totals.
    let _ = app.emit(
        "sync-progress",
        LiveProgressEvent {
            phase: "transferring".into(),
            files_done: 0,
            total_files,
            bytes_done: 0,
            total_bytes,
            percent: 0.0,
            speed_mb_s: 0.0,
            current_file: "Preparing...".into(),
            message: None,
        },
    );

    let manager = build_manager(&state, request.transport.as_deref());
    let transport = match manager.open_device(&cached_dev).await {
        Ok(t) => t,
        Err(e) => {
            let msg = format!("Error: {e}");
            let _ = app.emit(
                "sync-progress",
                LiveProgressEvent {
                    phase: "failed".into(),
                    files_done: 0,
                    total_files,
                    bytes_done: 0,
                    total_bytes,
                    percent: 0.0,
                    speed_mb_s: 0.0,
                    current_file: copying_label.clone(),
                    message: Some(msg.clone()),
                },
            );
            let _ = app.emit(
                "sync-error",
                SyncErrorEvent {
                    file: copying_label,
                    error: e.to_string(),
                },
            );
            return Err(msg);
        }
    };

    let _ = app.emit(
        "sync-progress",
        LiveProgressEvent {
            phase: "transferring".into(),
            files_done: 0,
            total_files,
            bytes_done: 0,
            total_bytes,
            percent: 0.0,
            speed_mb_s: 0.0,
            current_file: copying_label.clone(),
            message: None,
        },
    );

    execute_sync_with_progress(
        app,
        state,
        transport,
        cfg,
        Some(selected_entries),
        Some(copying_label),
        transfer_guard.token.clone(),
    )
    .await
}

async fn execute_sync_with_progress(
    app: AppHandle,
    state: State<'_, AppState>,
    transport: Arc<dyn usb_sync_core::DeviceTransport>,
    cfg: EngineConfig,
    pre_discovered: Option<Vec<RemoteEntry>>,
    initial_copy_label: Option<String>,
    cancel: CancellationToken,
) -> Result<SyncReport, String> {
    let (ev_tx, mut ev_rx) = mpsc::channel::<SyncEvent>(256);
    let app_ev = app.clone();
    let dest_root_ev = cfg.dest_root.clone();
    let relay = tokio::spawn(async move {
        let mut started_at = Instant::now();
        let mut total_files = 0u64;
        let mut total_bytes = 0u64;
        let mut files_done = 0u64;
        let mut committed_bytes = 0u64;
        let mut current_bytes = 0u64;
        let mut current_file = String::new();
        let mut last_error: Option<String> = None;

        while let Some(ev) = ev_rx.recv().await {
            let payload = match ev {
                SyncEvent::ScanProgress {
                    files_discovered,
                    total_bytes: scan_bytes,
                } => {
                    if initial_copy_label.is_some() {
                        None
                    } else {
                        Some(LiveProgressEvent {
                            phase: "scanning".into(),
                            files_done: 0,
                            total_files: files_discovered,
                            bytes_done: 0,
                            total_bytes: scan_bytes,
                            percent: 0.0,
                            speed_mb_s: 0.0,
                            current_file: format!("Scanning {files_discovered} items…"),
                            message: None,
                        })
                    }
                }
                SyncEvent::PlanReady { summary } => {
                    started_at = Instant::now();
                    total_files = summary.to_copy;
                    total_bytes = summary.to_copy_bytes;
                    let (phase, label) = if let Some(ref copy_label) = initial_copy_label {
                        ("transferring", copy_label.clone())
                    } else {
                        ("starting", format!("Starting ({total_files} files)…"))
                    };
                    Some(LiveProgressEvent {
                        phase: phase.into(),
                        files_done: 0,
                        total_files,
                        bytes_done: 0,
                        total_bytes,
                        percent: 0.0,
                        speed_mb_s: 0.0,
                        current_file: label,
                        message: None,
                    })
                }
                SyncEvent::FileStarted {
                    logical_rel_path,
                    resumed_from,
                    ..
                } => {
                    current_file = logical_rel_path.clone();
                    current_bytes = resumed_from;
                    let label = if initial_copy_label.is_some() {
                        let name = Path::new(&logical_rel_path)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| logical_rel_path.clone());
                        format!("Copying {name}...")
                    } else {
                        current_file.clone()
                    };
                    let done = (committed_bytes + current_bytes).min(total_bytes);
                    Some(build_progress(
                        "transferring",
                        files_done,
                        total_files,
                        done,
                        total_bytes,
                        started_at,
                        &label,
                        None,
                    ))
                }
                SyncEvent::FileProgress {
                    logical_rel_path,
                    bytes_done,
                    ..
                } => {
                    current_file = logical_rel_path.clone();
                    current_bytes = bytes_done;
                    let label = if initial_copy_label.is_some() {
                        let name = Path::new(&logical_rel_path)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| logical_rel_path.clone());
                        format!("Copying {name}...")
                    } else {
                        current_file.clone()
                    };
                    let done = (committed_bytes + current_bytes).min(total_bytes);
                    Some(build_progress(
                        "transferring",
                        files_done,
                        total_files,
                        done,
                        total_bytes,
                        started_at,
                        &label,
                        None,
                    ))
                }
                SyncEvent::FileVerifyingSource { logical_rel_path } => {
                    current_file = logical_rel_path;
                    let done = (committed_bytes + current_bytes).min(total_bytes);
                    Some(build_progress(
                        "verifying",
                        files_done,
                        total_files,
                        done,
                        total_bytes,
                        started_at,
                        &current_file,
                        Some("Verifying source BLAKE3…".into()),
                    ))
                }
                SyncEvent::FileCommitted {
                    size_bytes,
                    dest_rel_path,
                    ..
                } => {
                    files_done += 1;
                    committed_bytes += size_bytes;
                    current_bytes = 0;
                    let abs = usb_sync_core::engine::staging::join_rel_path(
                        &dest_root_ev,
                        &dest_rel_path,
                    );
                    let name = Path::new(&dest_rel_path)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| dest_rel_path.clone());
                    let _ = app_ev.emit(
                        "sync-item-completed",
                        CompletedFileEvent {
                            name,
                            rel_path: dest_rel_path.clone(),
                            abs_path: abs.display().to_string(),
                            deduped: false,
                        },
                    );
                    Some(build_progress(
                        "transferring",
                        files_done,
                        total_files,
                        committed_bytes.min(total_bytes),
                        total_bytes,
                        started_at,
                        &dest_rel_path,
                        None,
                    ))
                }
                SyncEvent::FileDeduplicated {
                    logical_rel_path,
                    canonical_rel_path,
                    ..
                } => {
                    files_done += 1;
                    current_bytes = 0;
                    let abs = usb_sync_core::engine::staging::join_rel_path(
                        &dest_root_ev,
                        &canonical_rel_path,
                    );
                    let name = Path::new(&canonical_rel_path)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| canonical_rel_path.clone());
                    let _ = app_ev.emit(
                        "sync-item-completed",
                        CompletedFileEvent {
                            name,
                            rel_path: canonical_rel_path,
                            abs_path: abs.display().to_string(),
                            deduped: true,
                        },
                    );
                    Some(build_progress(
                        "transferring",
                        files_done,
                        total_files,
                        committed_bytes.min(total_bytes),
                        total_bytes,
                        started_at,
                        &logical_rel_path,
                        Some("Deduplicated".into()),
                    ))
                }
                SyncEvent::FileFailed {
                    logical_rel_path,
                    error,
                } => {
                    files_done += 1;
                    current_bytes = 0;
                    let detail = format!("Error: {logical_rel_path}: {error}");
                    last_error = Some(detail.clone());
                    let _ = app_ev.emit(
                        "sync-error",
                        SyncErrorEvent {
                            file: logical_rel_path.clone(),
                            error: error.clone(),
                        },
                    );
                    Some(build_progress(
                        "transferring",
                        files_done,
                        total_files,
                        committed_bytes.min(total_bytes),
                        total_bytes,
                        started_at,
                        &logical_rel_path,
                        Some(detail),
                    ))
                }
                SyncEvent::SessionFinished { status, .. } => {
                    let phase = match status.as_str() {
                        "completed" | "paused" => "complete",
                        "interrupted" => "cancelled",
                        _ => "failed",
                    };
                    let (label, msg) = if matches!(status.as_str(), "completed" | "paused") {
                        ("Complete".to_string(), Some("Complete".to_string()))
                    } else {
                        let err_msg = last_error
                            .clone()
                            .unwrap_or_else(|| format!("Error: {status}"));
                        (current_file.clone(), Some(err_msg))
                    };
                    Some(build_progress(
                        phase,
                        files_done,
                        total_files,
                        committed_bytes.min(total_bytes),
                        total_bytes,
                        started_at,
                        &label,
                        msg,
                    ))
                }
                _ => None,
            };
            if let Some(p) = payload {
                let _ = app_ev.emit("sync-progress", p);
            }
        }
    });

    let destination = cfg.dest_root.clone();
    let engine = SyncEngine::new(state.store.clone(), cfg);
    let res = if let Some(cached_entries) = pre_discovered {
        engine
            .run_with_entries(transport.clone(), cached_entries, Some(ev_tx), cancel)
            .await
    } else {
        engine.run(transport.clone(), Some(ev_tx), cancel).await
    };
    let _ = relay.await;
    let _ = transport.close().await;

    if let Ok(report) = &res {
        if matches!(report.status.as_str(), "completed" | "paused") && report.files_failed == 0 {
            *state
                .completed_destination
                .lock()
                .map_err(|_| "Destination unavailable")? =
                Some((report.session_id.clone(), destination));
        }
    }
    if let Err(ref err) = res {
        let _ = app.emit(
            "sync-error",
            SyncErrorEvent {
                file: String::new(),
                error: err.to_string(),
            },
        );
    }

    res.map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_progress(
    phase: &str,
    files_done: u64,
    total_files: u64,
    bytes_done: u64,
    total_bytes: u64,
    started_at: Instant,
    current_file: &str,
    message: Option<String>,
) -> LiveProgressEvent {
    let elapsed = started_at.elapsed().as_secs_f64();
    let speed_mb_s = if elapsed > 0.001 {
        (bytes_done as f64 / 1_000_000.0) / elapsed
    } else {
        0.0
    };
    let percent = if total_bytes > 0 {
        ((bytes_done as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0)
    } else if total_files > 0 {
        ((files_done as f64 / total_files as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    LiveProgressEvent {
        phase: phase.to_string(),
        files_done,
        total_files,
        bytes_done,
        total_bytes,
        percent,
        speed_mb_s,
        current_file: current_file.to_string(),
        message,
    }
}

// Accept only the session identifier. The webview cannot supply a path or program.
fn transfer_folder(record: Option<(String, PathBuf)>, session_id: &str) -> Result<PathBuf, String> {
    let (_, destination) = record
        .filter(|(id, _)| id == session_id)
        .ok_or("No completed transfer for this session.")?;
    if !destination.is_dir() {
        return Err(
            "The destination folder is unavailable. Check that the drive is connected.".into(),
        );
    }
    std::path::absolute(destination).map_err(|e| e.to_string())
}

#[tauri::command]
async fn open_transfer_folder(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    let record = state
        .completed_destination
        .lock()
        .map_err(|_| "Destination unavailable")?
        .clone();
    tauri::async_runtime::spawn_blocking(move || {
        let folder = transfer_folder(record, &session_id)?;
        tauri_plugin_opener::open_path(folder, None::<&str>).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_sync(state: State<'_, AppState>) -> Result<bool, String> {
    let slot = state.active_cancel.lock().map_err(|_| "lock poisoned")?;
    if let Some(ref token) = *slot {
        token.cancel();
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tauri::command]
fn get_history(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Result<Vec<SessionRecord>, String> {
    state
        .store
        .list_sessions(None, limit.unwrap_or(25))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn toggle_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let mgr = app.autolaunch();
    if enabled {
        mgr.enable().map_err(|e| e.to_string())?;
    } else {
        mgr.disable().map_err(|e| e.to_string())?;
    }
    mgr.is_enabled().map_err(|e| e.to_string())
}

static PROMPT_OPEN: AtomicBool = AtomicBool::new(false);
static QUITTING: AtomicBool = AtomicBool::new(false);

fn request_quit(app: &AppHandle) {
    if QUITTING.swap(true, Ordering::SeqCst) {
        return;
    }
    let state = app.state::<AppState>();
    state.watcher_cancel.cancel();
    if let Ok(slot) = state.active_cancel.lock() {
        if let Some(token) = slot.as_ref() {
            token.cancel();
        }
    }
    let busy = Arc::clone(&state.transfer_in_progress);
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        // Let the engine finish the current checkpoint before closing SQLite.
        while busy.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let quit = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            drop(quit.remove_tray_by_id("main-tray"));
            quit.exit(0);
        });
    });
}

#[derive(Debug, PartialEq)]
enum CloseChoice {
    Tray,
    Quit,
    Cancel,
}
fn close_choice(result: MessageDialogResult) -> CloseChoice {
    match result {
        MessageDialogResult::Yes => CloseChoice::Tray,
        MessageDialogResult::No => CloseChoice::Quit,
        MessageDialogResult::Custom(label) if label == "Minimize to tray" => CloseChoice::Tray,
        MessageDialogResult::Custom(label) if label == "Quit" => CloseChoice::Quit,
        _ => CloseChoice::Cancel,
    }
}

fn ask_before_close(window: &tauri::Window) {
    if QUITTING.load(Ordering::Acquire) || PROMPT_OPEN.swap(true, Ordering::SeqCst) {
        return;
    }
    let win = window.clone();
    let active = window
        .state::<AppState>()
        .transfer_in_progress
        .load(Ordering::Acquire);
    let message = if active {
        "Minimize to keep your transfer running. Quitting will cancel the transfer."
    } else {
        "Minimize to keep watching for connected devices, or quit Transfer completely."
    };
    window
        .dialog()
        .message(message)
        .title("Close Transfer?")
        .parent(window)
        .buttons(MessageDialogButtons::YesNoCancelCustom(
            "Minimize to tray".into(),
            "Quit".into(),
            "Cancel".into(),
        ))
        .show_with_result(move |result| {
            match close_choice(result) {
                CloseChoice::Tray => {
                    let _ = win.hide();
                }
                CloseChoice::Quit => request_quit(win.app_handle()),
                CloseChoice::Cancel => {}
            }
            PROMPT_OPEN.store(false, Ordering::SeqCst);
        });
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open", "Open Transfer", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open_item, &quit_item])?;

    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))?;
    TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("Transfer — Offline USB Sync")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_and_focus_main_window(app),
            "quit" => request_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_and_focus_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    let start_silent = std::env::args().any(|a| a == "--silent");
    #[cfg(windows)]
    let instance =
        match instance::Instance::claim(r"Local\com.repo1.transfer.activate", start_silent) {
            Ok(Some(handle)) => handle,
            Ok(None) => return,
            Err(err) => {
                tracing::error!("Single-instance check failed: {err}");
                return;
            }
        };
    let state_db_path = default_state_db_path();
    let store = StateStore::open(&state_db_path).expect("failed to open SQLite state DB");
    let watcher_cancel = CancellationToken::new();
    let preview_dir = Arc::new(Mutex::new(None));
    let preview_dir_exit = Arc::clone(&preview_dir);

    let transfer_in_progress = Arc::new(AtomicBool::new(false));
    let cancel_background_io = Arc::new(AtomicBool::new(false));
    let bg_cancel_token = Arc::new(Mutex::new(CancellationToken::new()));
    let adb_provider: Arc<dyn TransportProvider> =
        Arc::new(usb_sync_core::transport::adb::AdbProvider::new(None));
    #[cfg(windows)]
    let wpd_handle = Arc::new(
        usb_sync_core::transport::wpd::WpdProvider::with_pause_and_cancel(
            Arc::clone(&transfer_in_progress),
            Arc::clone(&cancel_background_io),
        ),
    );
    #[cfg(windows)]
    let wpd_provider: Arc<dyn TransportProvider> = wpd_handle.clone();
    #[cfg(windows)]
    let wpd_exit_handle = Arc::clone(&wpd_handle);

    let w_adb = Arc::clone(&adb_provider);
    #[cfg(windows)]
    let w_wpd: Option<Arc<dyn TransportProvider>> = Some(Arc::clone(&wpd_provider));
    #[cfg(not(windows))]
    let w_wpd: Option<Arc<dyn TransportProvider>> = None;
    let w_pause = Arc::clone(&transfer_in_progress);

    let app_state = AppState {
        completed_destination: Mutex::new(None),
        store: store.clone(),
        state_db_path: state_db_path.clone(),
        preview_dir,
        discovered_entries: Arc::new(Mutex::new(HashMap::new())),
        thumb_sem: Arc::new(tokio::sync::Semaphore::new(2)),
        preview_lock: Arc::new(tokio::sync::Mutex::new(())),
        transfer_in_progress,
        cancel_background_io,
        bg_cancel_token,
        adb_provider,
        #[cfg(windows)]
        wpd_provider,
        active_cancel: Arc::new(Mutex::new(None)),
        watcher_cancel: watcher_cancel.clone(),
    };

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--silent"]),
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            get_app_info,
            save_destination,
            list_devices,
            list_device_files,
            get_fast_thumbnail,
            get_hq_thumbnail,
            get_hover_preview,
            get_file_preview,
            run_dry_run,
            start_sync,
            transfer_selected_files,
            cancel_sync,
            open_transfer_folder,
            get_history,
            toggle_autostart,
        ])
        .setup(move |app| {
            setup_tray(app.handle())?;

            let pdir = resolve_preview_dir(app.handle());
            if let Some(st) = app.try_state::<AppState>() {
                if let Ok(mut guard) = st.preview_dir.lock() {
                    *guard = Some(pdir);
                }
            }

            if start_silent {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            }

            #[cfg(windows)]
            instance.listen(app.handle().clone());
            let handle = app.handle().clone();
            let w_store = store.clone();
            let w_db = state_db_path.clone();
            let w_cancel = watcher_cancel.clone();
            let cli_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("usb-sync"));
            let w_notifier_pause = Arc::clone(&w_pause);
            tauri::async_runtime::spawn(async move {
                let daemon = WatcherDaemon::with_notifier(
                    w_store,
                    WatcherConfig {
                        dest_root: default_dest_root(),
                        state_db_path: w_db,
                        cli_exe_path: cli_exe,
                        adb_path: None,
                        include_whatsapp_sent: true,
                        cooldown_secs: 30,
                        preview_timeout: Duration::from_secs(10),
                        pause_flag: Some(w_pause),
                    },
                    Box::new(TauriNotifier::with_pause_flag(handle, w_notifier_pause)),
                )
                .follow_desktop_destination();
                if let Err(err) = daemon.run_with_providers(w_adb, w_wpd, w_cancel).await {
                    tracing::warn!(error = %err, "background watcher exited with error");
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                ask_before_close(window);
            }
        })
        .build(tauri::generate_context!())
        .expect("error building Tauri app");

    app.run(move |_handle, event| {
        if let RunEvent::Exit = event {
            #[cfg(windows)]
            {
                let h = Arc::clone(&wpd_exit_handle);
                tauri::async_runtime::block_on(h.close_all());
            }
            cleanup_preview_dir(&preview_dir_exit);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_only_accepts_completed_directory() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let entry = || Some(("finished".to_string(), root.clone()));
        assert_eq!(transfer_folder(entry(), "finished").unwrap(), root);
        assert!(transfer_folder(entry(), "stale").is_err());
        assert!(transfer_folder(None, "finished").is_err());
        assert!(
            transfer_folder(
                Some(("finished".into(), root.join("Cargo.toml"))),
                "finished"
            )
            .is_err()
        );
        assert!(
            transfer_folder(
                Some(("finished".into(), root.join("absent-fixture"))),
                "finished"
            )
            .is_err()
        );
    }

    #[test]
    fn exit_dialog_actions() {
        assert_eq!(
            close_choice(MessageDialogResult::Custom("Minimize to tray".into())),
            CloseChoice::Tray
        );
        assert_eq!(
            close_choice(MessageDialogResult::Custom("Quit".into())),
            CloseChoice::Quit
        );
        assert_eq!(
            close_choice(MessageDialogResult::Cancel),
            CloseChoice::Cancel
        );
        assert_eq!(
            close_choice(MessageDialogResult::Custom("Cancel".into())),
            CloseChoice::Cancel
        );
    }

    #[test]
    fn preview_keys_are_unique_per_phone() {
        let entry = RemoteEntry {
            storage_id: "primary".into(),
            logical_rel_path: "DCIM/a.jpg".into(),
            backend_handle: "1".into(),
            file_name: "a.jpg".into(),
            size_bytes: 5,
            modified_at_epoch: Some(1_700_000_000),
            mime_hint: None,
        };
        assert_ne!(
            cache_key_for_entry("phoneA", "a", &entry),
            cache_key_for_entry("phoneB", "a", &entry)
        );
    }
}
