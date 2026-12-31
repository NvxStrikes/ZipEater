#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_opener::OpenerExt;

use zipeater::error::ExtractorError;
use zipeater::journal::{self, JournalRecord};
use zipeater::progress::{ProgressEvent, RunHooks};
use zipeater::shrink::AutoHugeDecision;
use zipeater::{
    extract_zip_with_hooks, inspect_resume, reader, recommend_auto_huge, resume_zip_with_hooks,
    shrink_zip_huge_with_hooks, shrink_zip_with_hooks,
};

/// Strip Windows extended-length `\\?\` prefix for display only.
fn display_path(path: &Path) -> String {
    display_path_str(&path.to_string_lossy())
}

fn display_path_str(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

struct ActiveJob {
    stop_flag: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

struct AppState {
    job: Mutex<Option<ActiveJob>>,
}

impl AppState {
    fn new() -> Self {
        Self {
            job: Mutex::new(None),
        }
    }
}

#[derive(Serialize)]
struct PathInspection {
    kind: String, // "zip" | "unfinished_journal" | "finished_journal"
    zip_path: String,
    zip_size: u64,
    suggested_output_dir: Option<String>,
    journal_path: Option<String>,
    output_dir: Option<String>,
    total_entries: usize,
    remaining_entries: usize,
}

#[derive(Serialize)]
struct ShrinkPlanResponse {
    decision: String, // "normal" | "use_huge" | "insufficient_space"
    reason: String,
}

#[derive(Clone, Serialize)]
struct FinishPayload {
    kind: String, // "success" | "stopped_safe" | "existing_files" | "error"
    mode: String, // "safe" | "shrink" | "resume"
    message: String,
    files_extracted: usize,
    total_files: Option<usize>,
    bytes_written: u64,
    output_dir: Option<String>,
    journal_path: Option<String>,
}

fn friendly_error(err: &ExtractorError) -> (String, String, Option<String>) {
    match err {
        ExtractorError::TargetAlreadyExists { path } => (
            "existing_files".to_string(),
            format!(
                "That folder already contains a file named '{}'. ZipEater never overwrites existing files — please choose a different folder.",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            ),
            None,
        ),
        ExtractorError::EncryptedEntry { name } => (
            "error".to_string(),
            format!(
                "This ZIP contains an encrypted file ('{name}'). ZipEater does not support password-protected ZIPs yet."
            ),
            None,
        ),
        ExtractorError::UnsupportedMethod { name, method } => (
            "error".to_string(),
            format!(
                "'{name}' uses an unsupported compression method (#{method}). ZipEater supports Stored and Deflate only."
            ),
            None,
        ),
        ExtractorError::OverlappingEntries {
            first_name,
            second_name,
        } => (
            "error".to_string(),
            format!(
                "This ZIP looks damaged or unsafe: '{first_name}' and '{second_name}' overlap inside the archive."
            ),
            None,
        ),
        ExtractorError::UnsafePath { name, reason } => (
            "error".to_string(),
            format!(
                "Blocked an unsafe file path inside the ZIP ('{name}'): {reason}."
            ),
            None,
        ),
        ExtractorError::DuplicatePath { name } => (
            "error".to_string(),
            format!("This ZIP contains duplicate filenames ('{name}'). Stopping to keep your files safe."),
            None,
        ),
        ExtractorError::MultiDiskUnsupported => (
            "error".to_string(),
            "Split (multi-disk) ZIP archives are not supported yet.".to_string(),
            None,
        ),
        ExtractorError::CrcMismatch { name, .. } => (
            "error".to_string(),
            format!(
                "'{name}' did not pass its integrity check (CRC32 mismatch). The ZIP file may be corrupted."
            ),
            None,
        ),
        ExtractorError::SizeMismatch { name, .. } => (
            "error".to_string(),
            format!(
                "'{name}' extracted to a different size than the ZIP header claimed. Stopping for safety."
            ),
            None,
        ),
        ExtractorError::InsufficientSpace {
            location,
            required,
            available,
        } => (
            "error".to_string(),
            format!(
                "Not enough free disk space on {}. Need about {} MB, but only {} MB is free.",
                display_path_str(location),
                required / (1024 * 1024) + 1,
                available / (1024 * 1024)
            ),
            None,
        ),
        ExtractorError::Cancelled => (
            "stopped_safe".to_string(),
            "Stopped safely before the next file was finalized.".to_string(),
            None,
        ),
        ExtractorError::ShrinkPartialFailure {
            journal_path,
            cause,
            ..
        } => {
            if matches!(**cause, ExtractorError::Cancelled) {
                (
                    "stopped_safe".to_string(),
                    "Stopped safely at a verified checkpoint. You can resume later from the journal.".to_string(),
                    Some(display_path(journal_path)),
                )
            } else {
                let (_, msg, _) = friendly_error(cause);
                (
                    "error".to_string(),
                    format!("{msg} The ZIP is now partial, so keep the journal file to resume."),
                    Some(display_path(journal_path)),
                )
            }
        }
        other => ("error".to_string(), other.to_string(), None),
    }
}

fn inspect_journal_file(jpath: &Path) -> Result<PathInspection, String> {
    match inspect_resume(jpath) {
        Ok(preview) => {
            if preview.remaining_entries == 0 {
                Ok(PathInspection {
                    kind: "finished_journal".to_string(),
                    zip_path: display_path(&preview.zip_path),
                    zip_size: 0,
                    suggested_output_dir: Some(display_path(&preview.output_dir)),
                    journal_path: Some(display_path(&preview.journal_path)),
                    output_dir: Some(display_path(&preview.output_dir)),
                    total_entries: preview.total_entries,
                    remaining_entries: 0,
                })
            } else {
                Ok(PathInspection {
                    kind: "unfinished_journal".to_string(),
                    zip_path: display_path(&preview.zip_path),
                    zip_size: fs::metadata(&preview.zip_path).map(|m| m.len()).unwrap_or(0),
                    suggested_output_dir: Some(display_path(&preview.output_dir)),
                    journal_path: Some(display_path(&preview.journal_path)),
                    output_dir: Some(display_path(&preview.output_dir)),
                    total_entries: preview.total_entries,
                    remaining_entries: preview.remaining_entries,
                })
            }
        }
        Err(err) => Err(friendly_error(&err).1),
    }
}

#[tauri::command]
fn inspect_selected_path(path: String) -> Result<PathInspection, String> {
    let p = PathBuf::from(&path);
    if path.ends_with(".zipeater.journal") {
        return inspect_journal_file(&p);
    }

    // Check if an existing journal sits next to this ZIP before parsing it.
    let sibling_journal = journal::journal_path_for(&p);
    if sibling_journal.exists() {
        return inspect_journal_file(&sibling_journal);
    }

    let meta = fs::metadata(&p).map_err(|e| format!("Could not read that file: {e}"))?;
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "extracted".to_string());
    let suggested_output_dir = p
        .parent()
        .filter(|par| !par.as_os_str().is_empty())
        .map(|par| par.join(stem).display().to_string());

    Ok(PathInspection {
        kind: "zip".to_string(),
        zip_path: path,
        zip_size: meta.len(),
        suggested_output_dir,
        journal_path: None,
        output_dir: None,
        total_entries: 0,
        remaining_entries: 0,
    })
}

#[tauri::command]
fn check_shrink_plan(zip_path: String, output_dir: String) -> Result<ShrinkPlanResponse, String> {
    let zp = PathBuf::from(&zip_path);
    let op = PathBuf::from(&output_dir);

    let mut f = File::open(&zp).map_err(|e| format!("Could not open ZIP: {e}"))?;
    let info = reader::read_archive_info(&mut f).map_err(|e| friendly_error(&e).1)?;

    if !op.exists() {
        fs::create_dir_all(&op).map_err(|e| format!("Could not create output folder: {e}"))?;
    }
    let canonical_out =
        fs::canonicalize(&op).map_err(|e| format!("Could not read output folder: {e}"))?;
    let canonical_zip =
        fs::canonicalize(&zp).map_err(|e| format!("Could not read ZIP path: {e}"))?;

    let mut entries_desc: Vec<&zipeater::entry::ZipEntry> = info.entries.iter().collect();
    entries_desc.sort_by(|a, b| b.header_offset.cmp(&a.header_offset));

    let jrn_bytes = journal::estimate_journal_bytes(&canonical_zip, &canonical_out, &info)
        .map_err(|e| friendly_error(&e).1)?;

    let same_volume = cfg!(windows) && {
        // Use library helper via simple check: if NTFS sparse is unsupported, default false.
        let vol_a = canonical_zip.to_string_lossy().chars().next();
        let vol_b = canonical_out.to_string_lossy().chars().next();
        vol_a == vol_b
    };

    let ntfs_sparse_ok = zipeater::sparse::ensure_ntfs_sparse_supported(&canonical_zip).is_ok();
    let avail = free_space_bytes(&canonical_out).unwrap_or(u64::MAX);

    let decision = recommend_auto_huge(
        info.file_len,
        &entries_desc,
        jrn_bytes,
        same_volume,
        4096,
        4096,
        avail,
        ntfs_sparse_ok,
    )
    .map_err(|e| friendly_error(&e).1)?;

    let (label, reason) = match decision {
        AutoHugeDecision::Normal => ("normal", String::new()),
        AutoHugeDecision::UseHuge { reason, .. } => ("use_huge", reason),
        AutoHugeDecision::InsufficientSpace { reason, .. } => ("insufficient_space", reason),
    };

    Ok(ShrinkPlanResponse {
        decision: label.to_string(),
        reason,
    })
}

#[cfg(windows)]
fn free_space_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut avail = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok != 0 { Some(avail) } else { None }
}

#[cfg(not(windows))]
fn free_space_bytes(_dir: &Path) -> Option<u64> {
    None
}

fn ensure_no_active_job(state: &AppState) -> Result<(), String> {
    let mut guard = state.job.lock().map_err(|_| "Internal lock error".to_string())?;
    if let Some(active) = guard.as_ref() {
        if active
            .handle
            .as_ref()
            .map(|h| !h.is_finished())
            .unwrap_or(false)
        {
            return Err("Another extraction is already running.".to_string());
        }
    }
    *guard = None;
    Ok(())
}

fn spawn_job<F>(app: AppHandle, state: &State<'_, AppState>, work: F) -> Result<(), String>
where
    F: FnOnce(&AtomicBool, &mut dyn FnMut(ProgressEvent)) -> FinishPayload + Send + 'static,
{
    ensure_no_active_job(state)?;
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop_flag);
    let app_for_thread = app.clone();

    let handle = thread::spawn(move || {
        let mut last_chunk_emit = Instant::now() - Duration::from_secs(1);
        let mut emit_cb = |ev: ProgressEvent| {
            // Throttle high-frequency chunk progress so WebView2 never stalls.
            if matches!(ev, ProgressEvent::ChunkProgress { .. }) {
                if last_chunk_emit.elapsed() < Duration::from_millis(90) {
                    return;
                }
                last_chunk_emit = Instant::now();
            }
            let _ = app_for_thread.emit("zipeater-progress", &ev);
        };

        let payload = work(&stop_for_thread, &mut emit_cb);
        let _ = app_for_thread.emit("zipeater-finished", payload);
    });

    let mut guard = state.job.lock().map_err(|_| "Internal lock error".to_string())?;
    *guard = Some(ActiveJob {
        stop_flag,
        handle: Some(handle),
    });
    Ok(())
}

#[tauri::command]
fn start_extract(
    app: AppHandle,
    state: State<'_, AppState>,
    zip_path: String,
    output_dir: String,
) -> Result<(), String> {
    let zp = PathBuf::from(zip_path);
    let op = PathBuf::from(output_dir);
    let out_display = op.display().to_string();

    spawn_job(app, &state, move |stop, cb| {
        let mut hooks = RunHooks {
            stop_flag: Some(stop),
            on_progress: Some(cb),
        };
        match extract_zip_with_hooks(&zp, &op, &mut hooks) {
            Ok(summary) => FinishPayload {
                kind: "success".to_string(),
                mode: "safe".to_string(),
                message: String::new(),
                files_extracted: summary.files_extracted,
                total_files: None,
                bytes_written: summary.bytes_written,
                output_dir: Some(display_path_str(&out_display)),
                journal_path: None,
            },
            Err(err) => {
                let (kind, message, journal_path) = friendly_error(&err);
                FinishPayload {
                    kind,
                    mode: "safe".to_string(),
                    message,
                    files_extracted: 0,
                    total_files: None,
                    bytes_written: 0,
                    output_dir: Some(display_path_str(&out_display)),
                    journal_path,
                }
            }
        }
    })
}

#[tauri::command]
fn start_shrink(
    app: AppHandle,
    state: State<'_, AppState>,
    zip_path: String,
    output_dir: String,
    use_huge: bool,
) -> Result<(), String> {
    let zp = PathBuf::from(zip_path);
    let op = PathBuf::from(output_dir);
    let out_display = op.display().to_string();

    spawn_job(app, &state, move |stop, cb| {
        let mut hooks = RunHooks {
            stop_flag: Some(stop),
            on_progress: Some(cb),
        };
        let res = if use_huge {
            shrink_zip_huge_with_hooks(&zp, &op, &mut hooks)
        } else {
            shrink_zip_with_hooks(&zp, &op, &mut hooks)
        };
        match res {
            Ok(summary) => FinishPayload {
                kind: "success".to_string(),
                mode: "shrink".to_string(),
                message: String::new(),
                files_extracted: summary.files_extracted,
                total_files: None,
                bytes_written: summary.bytes_written,
                output_dir: Some(display_path_str(&out_display)),
                journal_path: Some(display_path(&summary.journal_path)),
            },
            Err(err) => {
                let (kind, message, journal_path) = friendly_error(&err);
                FinishPayload {
                    kind,
                    mode: "shrink".to_string(),
                    message,
                    files_extracted: 0,
                    total_files: None,
                    bytes_written: 0,
                    output_dir: Some(display_path_str(&out_display)),
                    journal_path,
                }
            }
        }
    })
}

#[tauri::command]
fn start_resume(
    app: AppHandle,
    state: State<'_, AppState>,
    journal_path: String,
) -> Result<(), String> {
    let jp = PathBuf::from(&journal_path);
    let (out_dir, total_files) = match journal::read_journal(&jp) {
        Ok(recs) => {
            let mut od = None;
            let mut files = 0usize;
            for r in recs {
                match r {
                    JournalRecord::Header { output_dir, .. } => {
                        od = Some(display_path_str(&output_dir));
                    }
                    JournalRecord::Entry(e) if !e.is_dir => {
                        files += 1;
                    }
                    _ => {}
                }
            }
            (od, Some(files))
        }
        Err(_) => (None, None),
    };

    spawn_job(app, &state, move |stop, cb| {
        let mut hooks = RunHooks {
            stop_flag: Some(stop),
            on_progress: Some(cb),
        };
        match resume_zip_with_hooks(&jp, &mut hooks) {
            Ok(summary) => FinishPayload {
                kind: "success".to_string(),
                mode: "resume".to_string(),
                message: String::new(),
                files_extracted: summary.files_extracted,
                total_files,
                bytes_written: summary.bytes_written,
                output_dir: out_dir,
                journal_path: Some(display_path(&summary.journal_path)),
            },
            Err(err) => {
                let (kind, message, jpath) = friendly_error(&err);
                FinishPayload {
                    kind,
                    mode: "resume".to_string(),
                    message,
                    files_extracted: 0,
                    total_files,
                    bytes_written: 0,
                    output_dir: out_dir,
                    journal_path: jpath.or_else(|| Some(display_path(&jp))),
                }
            }
        }
    })
}

#[tauri::command]
fn request_stop(state: State<'_, AppState>) {
    if let Ok(guard) = state.job.lock() {
        if let Some(active) = guard.as_ref() {
            active.stop_flag.store(true, Ordering::Relaxed);
        }
    }
}

#[tauri::command]
fn open_folder(app: AppHandle, path: String) -> Result<(), String> {
    app.opener()
        .open_path(path, None::<&str>)
        .map_err(|e| format!("Could not open folder: {e}"))
}

#[tauri::command]
fn open_external_url(app: AppHandle, url: String) -> Result<(), String> {
    let allowed = [
        "https://github.com/NvxStrikes/ZipEater",
        "https://novastrikes.gumroad.com/coffee",
    ];
    if !allowed.contains(&url.as_str()) {
        return Err("Refused to open an unrecognized link.".to_string());
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| format!("Could not open link: {e}"))
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(AppState::new())
        .on_window_event(|window, event| {
            // If the user closes the window while a job is running, request a safe stop
            // and wait for the worker to reach a safe boundary before exiting.
            if matches!(event, WindowEvent::CloseRequested { .. }) {
                let state = window.state::<AppState>();
                if let Ok(mut guard) = state.job.lock() {
                    if let Some(mut active) = guard.take() {
                        active.stop_flag.store(true, Ordering::Relaxed);
                        if let Some(handle) = active.handle.take() {
                            let _ = handle.join();
                        }
                    }
                };
            }
        })
        .invoke_handler(tauri::generate_handler![
            inspect_selected_path,
            check_shrink_plan,
            start_extract,
            start_shrink,
            start_resume,
            request_stop,
            open_folder,
            open_external_url,
        ])
        .run(tauri::generate_context!())
        .expect("error while running ZipEater GUI");
}
