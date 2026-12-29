//! Progress reporting and cooperative stop hooks for ZipEater library callers (e.g. Tauri GUI).
//!
//! All existing CLI entry points (`extract_zip`, `shrink_zip`, `shrink_zip_huge`,
//! `resume_zip`) continue to work unchanged by passing [`RunHooks::none()`].

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// High-level phase emitted during extraction, shrink, or resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Scanning,
    Validating,
    PreVerifyingCrc,
    Extracting,
    Truncating,
    Punching,
    Resuming,
    Done,
    Stopped,
}

/// Structured progress event emitted to GUI or other frontends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ProgressEvent {
    PhaseChanged {
        phase: RunPhase,
    },
    EntryStarted {
        index: usize,
        total: usize,
        name: String,
        size: u64,
        method: String,
    },
    ChunkProgress {
        entry_name: String,
        bytes_done: u64,
        bytes_total: u64,
        total_bytes_done: u64,
        total_bytes_total: u64,
        zip_len_remaining: u64,
    },
    EntryCompleted {
        index: usize,
        total: usize,
        name: String,
        zip_len_remaining: u64,
    },
    AutoHugeSelected {
        reason: String,
    },
}

/// Optional cooperative cancellation flag and progress callback.
pub struct RunHooks<'a> {
    /// Set to `true` from another thread to request a safe stop.
    pub stop_flag: Option<&'a AtomicBool>,
    /// Callback invoked with structured [`ProgressEvent`] updates.
    pub on_progress: Option<&'a mut dyn FnMut(ProgressEvent)>,
}

impl<'a> RunHooks<'a> {
    /// Empty hooks (used by the existing CLI and non-interactive callers).
    pub fn none() -> Self {
        Self {
            stop_flag: None,
            on_progress: None,
        }
    }

    /// Returns `true` if a caller has requested a safe stop.
    pub fn is_stopped(&self) -> bool {
        self.stop_flag
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Emit a progress event if a callback was registered.
    pub fn emit(&mut self, event: ProgressEvent) {
        if let Some(cb) = self.on_progress.as_deref_mut() {
            cb(event);
        }
    }
}
