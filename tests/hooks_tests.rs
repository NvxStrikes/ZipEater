use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use flate2::write::DeflateEncoder;
use flate2::Compression;

use zipeater::crc::crc32;
use zipeater::entry::{CompressionMethod, ZipEntry};
use zipeater::error::ExtractorError;
use zipeater::journal::{self, JournalRecord};
use zipeater::progress::{ProgressEvent, RunHooks, RunPhase};
use zipeater::resume::{resume_zip, resume_zip_with_hooks};
use zipeater::shrink::{
    recommend_auto_huge, shrink_zip_huge_with_hooks, shrink_zip_with_hooks, AutoHugeDecision,
};
use zipeater::extract_zip_with_hooks;

static HOOKS_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let id = HOOKS_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "zipeater_hooks_test_{label}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_payload(len: usize, seed: usize) -> Vec<u8> {
    let mut data = vec![0u8; len];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31).wrapping_add(seed)) & 0xFF) as u8;
    }
    data
}

struct SpecEntry {
    name: String,
    data: Vec<u8>,
    method: u16,
}

fn build_zip(entries: &[SpecEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for spec in entries {
        let local_offset = out.len() as u64;
        let payload = if spec.method == 8 {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&spec.data).unwrap();
            enc.finish().unwrap()
        } else {
            spec.data.clone()
        };
        let crc = crc32(&spec.data);
        let name_bytes = spec.name.as_bytes();

        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&spec.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&spec.method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(local_offset as u32).to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&cd);

    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn has_tmp_files(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        })
        .unwrap_or(false)
}

#[test]
fn extract_stop_mid_file_deletes_temp_and_leaves_zip_untouched() {
    let dir = TestDir::new("extract_stop");
    let zip_path = dir.path().join("safe.zip");
    let out_dir = dir.path().join("out");

    let data = make_payload(512 * 1024, 3);
    let zip_bytes = build_zip(&[SpecEntry {
        name: "big.bin".to_string(),
        data,
        method: 0,
    }]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let stop = AtomicBool::new(false);
    let mut progress_cb = |ev: ProgressEvent| {
        if matches!(ev, ProgressEvent::ChunkProgress { .. }) {
            stop.store(true, Ordering::Relaxed);
        }
    };
    let mut hooks = RunHooks {
        stop_flag: Some(&stop),
        on_progress: Some(&mut progress_cb),
    };

    let err = extract_zip_with_hooks(&zip_path, &out_dir, &mut hooks).unwrap_err();
    assert!(matches!(err, ExtractorError::Cancelled), "got {err:?}");
    assert!(!out_dir.join("big.bin").exists());
    assert!(!has_tmp_files(&out_dir));
    assert_eq!(fs::read(&zip_path).unwrap(), zip_bytes);
}

#[test]
fn shrink_stop_mid_file_deletes_temp_preserves_prior_and_resumes_cleanly() {
    let dir = TestDir::new("shrink_stop_mid");
    let zip_path = dir.path().join("shrink.zip");
    let out_dir = dir.path().join("out");

    let a_data = make_payload(256 * 1024, 1);
    let b_data = make_payload(256 * 1024, 2);
    let c_data = make_payload(128 * 1024, 3);
    let zip_bytes = build_zip(&[
        SpecEntry {
            name: "a.bin".to_string(),
            data: a_data.clone(),
            method: 8,
        },
        SpecEntry {
            name: "b.bin".to_string(),
            data: b_data.clone(),
            method: 0,
        },
        SpecEntry {
            name: "c.bin".to_string(),
            data: c_data.clone(),
            method: 0,
        },
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let stop = AtomicBool::new(false);
    let mut progress_cb = |ev: ProgressEvent| {
        // Trigger stop while streaming b.bin (after c.bin is already finalized & truncated).
        if let ProgressEvent::ChunkProgress { entry_name, .. } = ev {
            if entry_name == "b.bin" {
                stop.store(true, Ordering::Relaxed);
            }
        }
    };
    let mut hooks = RunHooks {
        stop_flag: Some(&stop),
        on_progress: Some(&mut progress_cb),
    };

    let err = shrink_zip_with_hooks(&zip_path, &out_dir, &mut hooks).unwrap_err();
    let jpath = match &err {
        ExtractorError::ShrinkPartialFailure {
            journal_path,
            cause,
            ..
        } => {
            assert!(matches!(**cause, ExtractorError::Cancelled));
            journal_path.clone()
        }
        other => panic!("expected ShrinkPartialFailure(Cancelled), got {other:?}"),
    };

    // c.bin completed; b.bin was stopped mid-stream so its `.tmp` MUST be deleted.
    assert_eq!(crc32(&fs::read(out_dir.join("c.bin")).unwrap()), crc32(&c_data));
    assert!(!out_dir.join("b.bin").exists());
    assert!(!out_dir.join("a.bin").exists());
    assert!(!has_tmp_files(&out_dir));

    // Resume must complete b.bin and a.bin with exact matching hashes.
    let summary = resume_zip(&jpath).expect("resume after mid-file stop should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(crc32(&fs::read(out_dir.join("a.bin")).unwrap()), crc32(&a_data));
    assert_eq!(crc32(&fs::read(out_dir.join("b.bin")).unwrap()), crc32(&b_data));
    assert_eq!(crc32(&fs::read(out_dir.join("c.bin")).unwrap()), crc32(&c_data));
}

#[test]
fn shrink_stop_between_entries_and_resumes_cleanly() {
    let dir = TestDir::new("shrink_stop_between");
    let zip_path = dir.path().join("between.zip");
    let out_dir = dir.path().join("out");

    let a_data = make_payload(64 * 1024, 10);
    let b_data = make_payload(64 * 1024, 20);
    let zip_bytes = build_zip(&[
        SpecEntry {
            name: "a.bin".to_string(),
            data: a_data.clone(),
            method: 0,
        },
        SpecEntry {
            name: "b.bin".to_string(),
            data: b_data.clone(),
            method: 0,
        },
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let stop = AtomicBool::new(false);
    let mut progress_cb = |ev: ProgressEvent| {
        if let ProgressEvent::EntryCompleted { name, .. } = ev {
            if name == "b.bin" {
                stop.store(true, Ordering::Relaxed);
            }
        }
    };
    let mut hooks = RunHooks {
        stop_flag: Some(&stop),
        on_progress: Some(&mut progress_cb),
    };

    let err = shrink_zip_with_hooks(&zip_path, &out_dir, &mut hooks).unwrap_err();
    let jpath = match &err {
        ExtractorError::ShrinkPartialFailure {
            journal_path,
            cause,
            ..
        } => {
            assert!(matches!(**cause, ExtractorError::Cancelled));
            journal_path.clone()
        }
        other => panic!("expected ShrinkPartialFailure(Cancelled), got {other:?}"),
    };

    assert!(out_dir.join("b.bin").exists());
    assert!(!out_dir.join("a.bin").exists());

    let summary = resume_zip(&jpath).expect("resume after between-entry stop should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(crc32(&fs::read(out_dir.join("a.bin")).unwrap()), crc32(&a_data));
    assert_eq!(crc32(&fs::read(out_dir.join("b.bin")).unwrap()), crc32(&b_data));
}

#[cfg(windows)]
#[test]
fn huge_stop_during_crc_pre_verify_creates_no_journal_and_leaves_zip_untouched() {
    let dir = TestDir::new("huge_stop_preverify");
    let zip_path = dir.path().join("huge.zip");
    let out_dir = dir.path().join("out");

    let data = make_payload(1024 * 1024, 5);
    let zip_bytes = build_zip(&[SpecEntry {
        name: "huge.bin".to_string(),
        data,
        method: 0,
    }]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let stop = AtomicBool::new(false);
    let mut progress_cb = |ev: ProgressEvent| {
        if matches!(
            ev,
            ProgressEvent::PhaseChanged {
                phase: RunPhase::PreVerifyingCrc
            }
        ) {
            stop.store(true, Ordering::Relaxed);
        }
    };
    let mut hooks = RunHooks {
        stop_flag: Some(&stop),
        on_progress: Some(&mut progress_cb),
    };

    let err = shrink_zip_huge_with_hooks(&zip_path, &out_dir, &mut hooks).unwrap_err();
    assert!(matches!(err, ExtractorError::Cancelled), "got {err:?}");
    assert!(!journal::journal_path_for(&zip_path).exists());
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), zip_bytes.len() as u64);
}

#[cfg(windows)]
#[test]
fn huge_stop_after_chunk_checkpoint_keeps_partial_and_resumes_to_exact_hash() {
    let dir = TestDir::new("huge_stop_chunk");
    let zip_path = dir.path().join("huge.zip");
    let out_dir = dir.path().join("out");

    let data = make_payload(9 * 1024 * 1024, 42);
    let zip_bytes = build_zip(&[SpecEntry {
        name: "huge.bin".to_string(),
        data: data.clone(),
        method: 0,
    }]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let stop = AtomicBool::new(false);
    let mut progress_cb = |ev: ProgressEvent| {
        if matches!(ev, ProgressEvent::PhaseChanged { phase: RunPhase::Punching }) {
            stop.store(true, Ordering::Relaxed);
        }
    };
    let mut hooks = RunHooks {
        stop_flag: Some(&stop),
        on_progress: Some(&mut progress_cb),
    };

    let err = shrink_zip_huge_with_hooks(&zip_path, &out_dir, &mut hooks).unwrap_err();
    assert!(matches!(err, ExtractorError::Cancelled), "got {err:?}");

    // Partial `.tmp` file MUST be kept (never deleted once punching started!).
    assert!(has_tmp_files(&out_dir), "partial temp file must be preserved!");
    assert!(!out_dir.join("huge.bin").exists());

    let jpath = journal::journal_path_for(&zip_path);
    let records = journal::read_journal(&jpath).unwrap();
    assert!(records.iter().any(|r| matches!(r, JournalRecord::ChunkWritten { .. })));
    assert!(records.iter().any(|r| matches!(r, JournalRecord::ChunkPunched { .. })));

    // Resume must finish cleanly with exact matching CRC32 and bytes.
    let summary = resume_zip(&jpath).expect("resume huge stopped after chunk 1 should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    let extracted = fs::read(out_dir.join("huge.bin")).unwrap();
    assert_eq!(extracted.len(), data.len());
    assert_eq!(crc32(&extracted), crc32(&data));
    assert_eq!(extracted, data);
}

#[test]
fn resume_stop_mid_file_and_resume_again_to_exact_hash() {
    let dir = TestDir::new("resume_stop_twice");
    let zip_path = dir.path().join("twice.zip");
    let out_dir = dir.path().join("out");

    let a_data = make_payload(192 * 1024, 7);
    let b_data = make_payload(192 * 1024, 8);
    let c_data = make_payload(64 * 1024, 9);
    let zip_bytes = build_zip(&[
        SpecEntry {
            name: "a.bin".to_string(),
            data: a_data.clone(),
            method: 0,
        },
        SpecEntry {
            name: "b.bin".to_string(),
            data: b_data.clone(),
            method: 0,
        },
        SpecEntry {
            name: "c.bin".to_string(),
            data: c_data.clone(),
            method: 0,
        },
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    // First stop: after c.bin completes.
    let stop1 = AtomicBool::new(false);
    let mut cb1 = |ev: ProgressEvent| {
        if let ProgressEvent::EntryCompleted { name, .. } = ev {
            if name == "c.bin" {
                stop1.store(true, Ordering::Relaxed);
            }
        }
    };
    let mut hooks1 = RunHooks {
        stop_flag: Some(&stop1),
        on_progress: Some(&mut cb1),
    };
    let err1 = shrink_zip_with_hooks(&zip_path, &out_dir, &mut hooks1).unwrap_err();
    let jpath = match err1 {
        ExtractorError::ShrinkPartialFailure { journal_path, .. } => journal_path,
        other => panic!("unexpected err1: {other:?}"),
    };

    // Second stop: during resume, mid-stream on a.bin (after b.bin completes).
    let stop2 = AtomicBool::new(false);
    let mut cb2 = |ev: ProgressEvent| {
        if let ProgressEvent::ChunkProgress { entry_name, .. } = ev {
            if entry_name == "a.bin" {
                stop2.store(true, Ordering::Relaxed);
            }
        }
    };
    let mut hooks2 = RunHooks {
        stop_flag: Some(&stop2),
        on_progress: Some(&mut cb2),
    };
    let err2 = resume_zip_with_hooks(&jpath, &mut hooks2).unwrap_err();
    assert!(matches!(
        err2,
        ExtractorError::ShrinkPartialFailure { ref cause, .. } if matches!(**cause, ExtractorError::Cancelled)
    ));
    assert!(!has_tmp_files(&out_dir));

    // Final resume completes a.bin cleanly.
    let summary = resume_zip(&jpath).expect("final resume should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(crc32(&fs::read(out_dir.join("a.bin")).unwrap()), crc32(&a_data));
    assert_eq!(crc32(&fs::read(out_dir.join("b.bin")).unwrap()), crc32(&b_data));
    assert_eq!(crc32(&fs::read(out_dir.join("c.bin")).unwrap()), crc32(&c_data));
}

#[test]
fn recommend_auto_huge_only_when_normal_fails_and_huge_fits() {
    let hundred_mib = 100 * 1024 * 1024u64;
    let stored = ZipEntry {
        index: 0,
        name: "huge.bin".to_string(),
        is_dir: false,
        general_purpose_flags: 0,
        external_file_attributes: 0,
        version_made_by: 20,
        method: CompressionMethod::Stored,
        crc32: 0,
        compressed_size: hundred_mib,
        uncompressed_size: hundred_mib,
        header_offset: 0,
        data_offset: 64,
    };
    let deflate = ZipEntry {
        method: CompressionMethod::Deflate,
        ..stored.clone()
    };

    // Normal fits -> Normal
    let d1 = recommend_auto_huge(hundred_mib + 200, &[&stored], 1024, true, 4096, 4096, 200 * 1024 * 1024, true).unwrap();
    assert!(matches!(d1, AutoHugeDecision::Normal));

    // Normal doesn't fit, huge DOES fit (NTFS + Stored) -> UseHuge
    let d2 = recommend_auto_huge(hundred_mib + 200, &[&stored], 1024, true, 4096, 4096, 10 * 1024 * 1024, true).unwrap();
    assert!(matches!(d2, AutoHugeDecision::UseHuge { .. }));

    // Neither fits -> InsufficientSpace
    let d3 = recommend_auto_huge(hundred_mib + 200, &[&stored], 1024, true, 4096, 4096, 1024 * 1024, true).unwrap();
    assert!(matches!(d3, AutoHugeDecision::InsufficientSpace { .. }));

    // Deflate only -> InsufficientSpace (cannot hole punch Deflate)
    let d4 = recommend_auto_huge(hundred_mib + 200, &[&deflate], 1024, true, 4096, 4096, 10 * 1024 * 1024, true).unwrap();
    assert!(matches!(d4, AutoHugeDecision::InsufficientSpace { .. }));

    // Non-NTFS -> InsufficientSpace
    let d5 = recommend_auto_huge(hundred_mib + 200, &[&stored], 1024, true, 4096, 4096, 10 * 1024 * 1024, false).unwrap();
    assert!(matches!(d5, AutoHugeDecision::InsufficientSpace { .. }));
}

#[test]
fn extract_and_shrink_emit_expected_progress_events() {
    let dir = TestDir::new("progress_events");
    let zip_path = dir.path().join("ev.zip");
    let out_dir = dir.path().join("out");

    let zip_bytes = build_zip(&[SpecEntry {
        name: "hello.txt".to_string(),
        data: b"hello progress".to_vec(),
        method: 0,
    }]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let mut events = Vec::new();
    let mut cb = |ev: ProgressEvent| events.push(ev);
    let mut hooks = RunHooks {
        stop_flag: None,
        on_progress: Some(&mut cb),
    };
    extract_zip_with_hooks(&zip_path, &out_dir, &mut hooks).unwrap();

    assert!(events.iter().any(|e| matches!(e, ProgressEvent::PhaseChanged { phase: RunPhase::Scanning })));
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::PhaseChanged { phase: RunPhase::Validating })));
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::EntryStarted { .. })));
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::ChunkProgress { .. })));
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::EntryCompleted { .. })));
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::PhaseChanged { phase: RunPhase::Done })));
}

#[cfg(windows)]
#[test]
fn huge_stop_between_entries_and_resumes_to_exact_hash() {
    let dir = TestDir::new("huge_stop_between");
    let zip_path = dir.path().join("huge_multi.zip");
    let out_dir = dir.path().join("out");

    let a_data = make_payload(128 * 1024, 11);
    let b_data = make_payload(5 * 1024 * 1024, 22);
    let zip_bytes = build_zip(&[
        SpecEntry {
            name: "a.bin".to_string(),
            data: a_data.clone(),
            method: 0,
        },
        SpecEntry {
            name: "b.bin".to_string(),
            data: b_data.clone(),
            method: 0,
        },
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    // Stop right after b.bin (highest offset, chunked) finishes and truncates.
    let stop = AtomicBool::new(false);
    let mut cb = |ev: ProgressEvent| {
        if let ProgressEvent::EntryCompleted { name, .. } = ev {
            if name == "b.bin" {
                stop.store(true, Ordering::Relaxed);
            }
        }
    };
    let mut hooks = RunHooks {
        stop_flag: Some(&stop),
        on_progress: Some(&mut cb),
    };

    let err = shrink_zip_huge_with_hooks(&zip_path, &out_dir, &mut hooks).unwrap_err();
    let jpath = match err {
        ExtractorError::ShrinkPartialFailure {
            journal_path,
            cause,
            ..
        } => {
            assert!(matches!(*cause, ExtractorError::Cancelled));
            journal_path
        }
        other => panic!("expected ShrinkPartialFailure(Cancelled), got {other:?}"),
    };

    assert_eq!(crc32(&fs::read(out_dir.join("b.bin")).unwrap()), crc32(&b_data));
    assert!(!out_dir.join("a.bin").exists());

    let summary = resume_zip(&jpath).expect("resume after huge between-entry stop should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(crc32(&fs::read(out_dir.join("a.bin")).unwrap()), crc32(&a_data));
    assert_eq!(crc32(&fs::read(out_dir.join("b.bin")).unwrap()), crc32(&b_data));
}

#[test]
fn resume_stop_between_entries_and_resume_again_to_exact_hash() {
    let dir = TestDir::new("resume_stop_between");
    let zip_path = dir.path().join("rb.zip");
    let out_dir = dir.path().join("out");

    let a_data = make_payload(64 * 1024, 31);
    let b_data = make_payload(64 * 1024, 32);
    let c_data = make_payload(64 * 1024, 33);
    let zip_bytes = build_zip(&[
        SpecEntry {
            name: "a.bin".to_string(),
            data: a_data.clone(),
            method: 0,
        },
        SpecEntry {
            name: "b.bin".to_string(),
            data: b_data.clone(),
            method: 0,
        },
        SpecEntry {
            name: "c.bin".to_string(),
            data: c_data.clone(),
            method: 0,
        },
    ]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    // Stop #1 after c.bin.
    let stop1 = AtomicBool::new(false);
    let mut cb1 = |ev: ProgressEvent| {
        if let ProgressEvent::EntryCompleted { name, .. } = ev {
            if name == "c.bin" {
                stop1.store(true, Ordering::Relaxed);
            }
        }
    };
    let mut hooks1 = RunHooks {
        stop_flag: Some(&stop1),
        on_progress: Some(&mut cb1),
    };
    let err1 = shrink_zip_with_hooks(&zip_path, &out_dir, &mut hooks1).unwrap_err();
    let jpath = match err1 {
        ExtractorError::ShrinkPartialFailure { journal_path, .. } => journal_path,
        other => panic!("unexpected err1: {other:?}"),
    };

    // Stop #2 during resume right after b.bin completes.
    let stop2 = AtomicBool::new(false);
    let mut cb2 = |ev: ProgressEvent| {
        if let ProgressEvent::EntryCompleted { name, .. } = ev {
            if name == "b.bin" {
                stop2.store(true, Ordering::Relaxed);
            }
        }
    };
    let mut hooks2 = RunHooks {
        stop_flag: Some(&stop2),
        on_progress: Some(&mut cb2),
    };
    let err2 = resume_zip_with_hooks(&jpath, &mut hooks2).unwrap_err();
    assert!(matches!(
        err2,
        ExtractorError::ShrinkPartialFailure { ref cause, .. } if matches!(**cause, ExtractorError::Cancelled)
    ));
    assert!(out_dir.join("b.bin").exists());
    assert!(!out_dir.join("a.bin").exists());

    let summary = resume_zip(&jpath).expect("final resume should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(crc32(&fs::read(out_dir.join("a.bin")).unwrap()), crc32(&a_data));
    assert_eq!(crc32(&fs::read(out_dir.join("b.bin")).unwrap()), crc32(&b_data));
    assert_eq!(crc32(&fs::read(out_dir.join("c.bin")).unwrap()), crc32(&c_data));
}

#[cfg(windows)]
#[test]
fn resume_huge_stop_after_chunk_checkpoint_and_resume_again_to_exact_hash() {
    let dir = TestDir::new("resume_huge_chunk");
    let zip_path = dir.path().join("rh.zip");
    let out_dir = dir.path().join("out");

    // 13 MiB -> 4 chunks (4 + 4 + 4 + 1 MiB) so we can stop after chunk 1 AND after chunk 2!
    let data = make_payload(13 * 1024 * 1024, 99);
    let zip_bytes = build_zip(&[SpecEntry {
        name: "huge.bin".to_string(),
        data: data.clone(),
        method: 0,
    }]);
    fs::write(&zip_path, &zip_bytes).unwrap();

    // First stop: after chunk 1 is punched.
    let stop1 = AtomicBool::new(false);
    let mut cb1 = |ev: ProgressEvent| {
        if matches!(ev, ProgressEvent::PhaseChanged { phase: RunPhase::Punching }) {
            stop1.store(true, Ordering::Relaxed);
        }
    };
    let mut hooks1 = RunHooks {
        stop_flag: Some(&stop1),
        on_progress: Some(&mut cb1),
    };
    let err1 = shrink_zip_huge_with_hooks(&zip_path, &out_dir, &mut hooks1).unwrap_err();
    assert!(matches!(err1, ExtractorError::Cancelled));
    assert!(has_tmp_files(&out_dir));

    // Second stop: during resume, after chunk 2 is punched!
    let jpath = journal::journal_path_for(&zip_path);
    let stop2 = AtomicBool::new(false);
    let mut cb2 = |ev: ProgressEvent| {
        if matches!(ev, ProgressEvent::PhaseChanged { phase: RunPhase::Punching }) {
            stop2.store(true, Ordering::Relaxed);
        }
    };
    let mut hooks2 = RunHooks {
        stop_flag: Some(&stop2),
        on_progress: Some(&mut cb2),
    };
    let err2 = resume_zip_with_hooks(&jpath, &mut hooks2).unwrap_err();
    assert!(matches!(err2, ExtractorError::Cancelled));
    assert!(has_tmp_files(&out_dir), "partial file must survive second stop!");

    // Final resume must finish all 13 MiB with exact matching hash.
    let summary = resume_zip(&jpath).expect("final huge resume should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    let extracted = fs::read(out_dir.join("huge.bin")).unwrap();
    assert_eq!(extracted.len(), data.len());
    assert_eq!(crc32(&extracted), crc32(&data));
}
