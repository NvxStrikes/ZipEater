use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::write::DeflateEncoder;
use flate2::Compression;

use zipeater::crc::{crc32, Crc32};
use zipeater::entry::{CompressionMethod, ZipEntry};
use zipeater::error::ExtractorError;
use zipeater::journal::{self, JournalRecord, JournalWriter};
use zipeater::reader;
use zipeater::resume::resume_zip;
use zipeater::shrink::{
    calculate_shrink_space_with_punching, shrink_zip_huge,
    shrink_zip_huge_with_free_space_override,
};
use zipeater::sparse;

static HUGE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let id = HUGE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "zipeater_huge_test_{label}_{}_{id}",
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

/// Generate a deterministic non-zero payload so NTFS allocates real clusters.
fn make_payload(len: usize) -> Vec<u8> {
    let mut data = vec![0u8; len];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37).wrapping_add(17)) & 0xFF) as u8;
    }
    data
}

fn build_stored_zip(name: &str, data: &[u8], crc_override: Option<u32>) -> Vec<u8> {
    let mut out = Vec::new();
    let crc = crc_override.unwrap_or_else(|| crc32(data));
    let name_bytes = name.as_bytes();
    let size = data.len() as u32;

    // Local File Header
    out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // Stored = 0
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(data);

    let cd_offset = out.len() as u32;
    let mut cd = Vec::new();
    cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes()); // Stored = 0
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&crc.to_le_bytes());
    cd.extend_from_slice(&size.to_le_bytes());
    cd.extend_from_slice(&size.to_le_bytes());
    cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(name_bytes);

    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // EOCD
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn build_deflate_zip(name: &str, data: &[u8]) -> Vec<u8> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    let payload = enc.finish().unwrap();

    let mut out = Vec::new();
    let crc = crc32(data);
    let name_bytes = name.as_bytes();

    out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes()); // Deflate = 8
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(&payload);

    let cd_offset = out.len() as u32;
    let mut cd = Vec::new();
    cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&8u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&crc.to_le_bytes());
    cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
    cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(name_bytes);

    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(windows)]
#[test]
fn huge_pre_verifies_stored_crc_before_creating_journal_or_punching() {
    let dir = TestDir::new("pre_verify_crc");
    let zip_path = dir.path().join("bad.zip");
    let out_dir = dir.path().join("out");

    let data = make_payload(1024 * 1024);
    let zip_bytes = build_stored_zip("bad.bin", &data, Some(0xDEAD_BEEF));
    fs::write(&zip_path, &zip_bytes).unwrap();

    let err = shrink_zip_huge(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::CrcMismatch { .. }), "got {err:?}");
    // No journal created, ZIP untouched.
    assert!(!journal::journal_path_for(&zip_path).exists());
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), zip_bytes.len() as u64);
}

#[cfg(windows)]
#[test]
fn huge_extracts_large_stored_entry_with_4mib_chunks_and_checkpoints() {
    let dir = TestDir::new("chunked_ok");
    let zip_path = dir.path().join("huge.zip");
    let out_dir = dir.path().join("out");

    // 9 MiB -> 3 chunks (4 MiB + 4 MiB + 1 MiB).
    let data = make_payload(9 * 1024 * 1024);
    let zip_bytes = build_stored_zip("huge.bin", &data, None);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let summary = shrink_zip_huge(&zip_path, &out_dir).expect("huge shrink should succeed");
    assert_eq!(summary.files_extracted, 1);
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);
    assert_eq!(fs::read(out_dir.join("huge.bin")).unwrap(), data);

    let records = journal::read_journal(&summary.journal_path).unwrap();
    let chunk_written = records
        .iter()
        .filter(|r| matches!(r, JournalRecord::ChunkWritten { .. }))
        .count();
    let chunk_punched = records
        .iter()
        .filter(|r| matches!(r, JournalRecord::ChunkPunched { .. }))
        .count();
    assert_eq!(chunk_written, 3);
    assert!(chunk_punched >= 2);
}

#[test]
fn huge_space_simulation_needs_far_less_space_for_stored_than_deflate() {
    let hundred_mib = 100 * 1024 * 1024u64;
    let stored = ZipEntry {
        index: 0,
        name: "huge_stored.bin".to_string(),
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

    let stored_plan =
        calculate_shrink_space_with_punching(hundred_mib + 200, &[&stored], 1024, true, 4096, 4096, true)
            .unwrap();
    let deflate_plan =
        calculate_shrink_space_with_punching(hundred_mib + 200, &[&deflate], 1024, true, 4096, 4096, true)
            .unwrap();

    assert!(
        stored_plan.peak_bytes <= sparse::PUNCH_CHUNK_SIZE + sparse::SPARSE_UNIT_SIZE + 4096,
        "stored peak should stay ~4 MiB, got {}",
        stored_plan.peak_bytes
    );
    assert!(deflate_plan.peak_bytes >= hundred_mib);
}

#[cfg(windows)]
#[test]
fn huge_deflate_insufficient_space_gives_clear_message() {
    let dir = TestDir::new("deflate_msg");
    let zip_path = dir.path().join("comp.zip");
    let out_dir = dir.path().join("out");

    let data = vec![0u8; 500_000];
    let zip_bytes = build_deflate_zip("big_deflate.bin", &data);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let err = shrink_zip_huge_with_free_space_override(
        &zip_path,
        &out_dir,
        Some((true, 100_000, 4096, 100_000, 4096)),
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(matches!(err, ExtractorError::InsufficientSpace { .. }));
    assert!(
        msg.contains("Deflate entries cannot be hole-punched"),
        "expected clear Deflate message, got: {msg}"
    );
}

#[cfg(windows)]
#[test]
fn huge_resume_after_chunk_written_and_extra_uncheckpointed_bytes() {
    let dir = TestDir::new("resume_chunk_extra");
    let zip_path = dir.path().join("huge.zip");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let data = make_payload(9 * 1024 * 1024);
    let zip_bytes = build_stored_zip("huge.bin", &data, None);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let mut f = File::open(&zip_path).unwrap();
    let info = reader::read_archive_info(&mut f).unwrap();
    drop(f);

    let canonical_zip = fs::canonicalize(&zip_path).unwrap();
    let canonical_out = fs::canonicalize(&out_dir).unwrap();
    let mut jw = JournalWriter::create(&canonical_zip, &canonical_out, &info).unwrap();
    let jpath = jw.path().to_path_buf();

    // Simulate chunk 1 (4 MiB) written + checkpointed, PLUS 512 KiB of uncheckpointed
    // garbage written right before a crash!
    let temp_name = ".zip_extract_55555_0.tmp";
    let temp_path = out_dir.join(temp_name);
    let first_chunk = &data[..4 * 1024 * 1024];
    let mut hasher = Crc32::new();
    hasher.update(first_chunk);

    let mut tf = File::create(&temp_path).unwrap();
    tf.write_all(first_chunk).unwrap();
    tf.write_all(&vec![0xFFu8; 512 * 1024]).unwrap(); // extra uncheckpointed bytes
    tf.flush().unwrap();
    drop(tf);

    jw.record_chunk_written(
        0,
        temp_name,
        first_chunk.len() as u64,
        hasher.state(),
        info.entries[0].data_offset,
    )
    .unwrap();
    drop(jw);

    // Resume must keep the partial file, truncate back to 4 MiB, restore CRC state,
    // punch, and finish the remaining 5 MiB cleanly.
    let summary = resume_zip(&jpath).expect("resume chunked entry should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::metadata(&zip_path).unwrap().len(), 0);
    let extracted = fs::read(out_dir.join("huge.bin")).unwrap();
    assert_eq!(extracted.len(), data.len());
    assert_eq!(crc32(&extracted), crc32(&data));
    assert_eq!(extracted, data);
}

#[cfg(windows)]
#[test]
fn huge_resume_after_punch_before_logging_chunk_punched() {
    let dir = TestDir::new("resume_post_punch");
    let zip_path = dir.path().join("huge.zip");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let data = make_payload(9 * 1024 * 1024);
    let zip_bytes = build_stored_zip("huge.bin", &data, None);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let mut f = File::open(&zip_path).unwrap();
    let info = reader::read_archive_info(&mut f).unwrap();
    drop(f);

    let canonical_zip = fs::canonicalize(&zip_path).unwrap();
    let canonical_out = fs::canonicalize(&out_dir).unwrap();
    let mut jw = JournalWriter::create(&canonical_zip, &canonical_out, &info).unwrap();
    let jpath = jw.path().to_path_buf();

    let temp_name = ".zip_extract_77777_0.tmp";
    let first_chunk = &data[..4 * 1024 * 1024];
    let mut hasher = Crc32::new();
    hasher.update(first_chunk);
    fs::write(out_dir.join(temp_name), first_chunk).unwrap();

    jw.record_chunk_written(
        0,
        temp_name,
        first_chunk.len() as u64,
        hasher.state(),
        info.entries[0].data_offset,
    )
    .unwrap();
    drop(jw);

    // Punch the first aligned chunk WITHOUT logging `chunk_punched`.
    let zf = OpenOptions::new().read(true).write(true).open(&zip_path).unwrap();
    sparse::set_sparse(&zf).unwrap();
    let start = sparse::align_up_sparse(info.entries[0].data_offset);
    let end = sparse::align_down_sparse(info.entries[0].data_offset + first_chunk.len() as u64);
    sparse::punch_hole(&zf, start, end).unwrap();
    zf.sync_all().unwrap();
    drop(zf);

    let summary = resume_zip(&jpath).expect("resume after punch should succeed");
    assert_eq!(summary.final_zip_bytes, 0);
    let extracted = fs::read(out_dir.join("huge.bin")).unwrap();
    assert_eq!(extracted, data);
}

#[cfg(windows)]
#[test]
fn huge_resume_accepts_final_file_when_partial_is_missing_and_crc_matches() {
    let dir = TestDir::new("resume_final_exists");
    let zip_path = dir.path().join("huge.zip");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let data = make_payload(5 * 1024 * 1024);
    let zip_bytes = build_stored_zip("huge.bin", &data, None);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let mut f = File::open(&zip_path).unwrap();
    let info = reader::read_archive_info(&mut f).unwrap();
    drop(f);

    let canonical_zip = fs::canonicalize(&zip_path).unwrap();
    let canonical_out = fs::canonicalize(&out_dir).unwrap();
    let mut jw = JournalWriter::create(&canonical_zip, &canonical_out, &info).unwrap();
    let jpath = jw.path().to_path_buf();

    // Checkpoint points to a partial file that is already renamed to final `huge.bin`,
    // simulating a crash right after `MoveFileExW` and before logging `extracted`.
    jw.record_chunk_written(
        0,
        ".zip_extract_99999_0.tmp",
        4 * 1024 * 1024,
        0,
        info.entries[0].data_offset,
    )
    .unwrap();
    drop(jw);

    fs::write(out_dir.join("huge.bin"), &data).unwrap();

    let summary = resume_zip(&jpath).expect("resume should accept matching final file");
    assert_eq!(summary.final_zip_bytes, 0);
    assert_eq!(fs::read(out_dir.join("huge.bin")).unwrap(), data);
}

#[cfg(windows)]
#[test]
fn huge_resume_refuses_when_partial_and_final_are_both_missing() {
    let dir = TestDir::new("resume_both_missing");
    let zip_path = dir.path().join("huge.zip");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let data = make_payload(5 * 1024 * 1024);
    let zip_bytes = build_stored_zip("huge.bin", &data, None);
    fs::write(&zip_path, &zip_bytes).unwrap();

    let mut f = File::open(&zip_path).unwrap();
    let info = reader::read_archive_info(&mut f).unwrap();
    drop(f);

    let canonical_zip = fs::canonicalize(&zip_path).unwrap();
    let canonical_out = fs::canonicalize(&out_dir).unwrap();
    let mut jw = JournalWriter::create(&canonical_zip, &canonical_out, &info).unwrap();
    let jpath = jw.path().to_path_buf();

    jw.record_chunk_written(
        0,
        ".zip_extract_11111_0.tmp",
        4 * 1024 * 1024,
        0,
        info.entries[0].data_offset,
    )
    .unwrap();
    drop(jw);

    let err = resume_zip(&jpath).unwrap_err();
    assert!(matches!(err, ExtractorError::ResumeMismatch(_)), "got {err:?}");
}
