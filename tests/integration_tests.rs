use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::write::DeflateEncoder;
use flate2::Compression;

use zipeater::crc::crc32;
use zipeater::entry::CompressionMethod;
use zipeater::error::ExtractorError;
use zipeater::{extract_zip, reader};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates a unique temporary directory per test and deletes it when dropped.
struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("zipeater_test_{label}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Minimal specification for one entry built by our in-memory ZIP test builder.
struct SpecEntry {
    name: String,
    data: Vec<u8>,
    method: u16,
    flags: u16,
    crc_override: Option<u32>,
    uncompressed_size_override: Option<u64>,
    header_offset_override: Option<u64>,
    use_zip64_extra: bool,
    extra_after_payload: Vec<u8>,
}

impl SpecEntry {
    fn stored(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            data: data.to_vec(),
            method: 0,
            flags: 0,
            crc_override: None,
            uncompressed_size_override: None,
            header_offset_override: None,
            use_zip64_extra: false,
            extra_after_payload: Vec::new(),
        }
    }

    fn deflate(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            data: data.to_vec(),
            method: 8,
            flags: 0,
            crc_override: None,
            uncompressed_size_override: None,
            header_offset_override: None,
            use_zip64_extra: false,
            extra_after_payload: Vec::new(),
        }
    }
}

fn deflate_bytes(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).expect("deflate write");
    encoder.finish().expect("deflate finish")
}

/// Build a small valid (or intentionally broken) ZIP/ZIP64 archive in memory.
fn build_zip(entries: &[SpecEntry], force_zip64_eocd: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for spec in entries {
        let local_offset = out.len() as u64;
        let payload = if spec.method == 8 {
            deflate_bytes(&spec.data)
        } else {
            spec.data.clone()
        };

        let crc = spec.crc_override.unwrap_or_else(|| crc32(&spec.data));
        let comp_size = payload.len() as u64;
        let uncomp_size = spec
            .uncompressed_size_override
            .unwrap_or(spec.data.len() as u64);
        let cd_header_offset = spec.header_offset_override.unwrap_or(local_offset);
        let name_bytes = spec.name.as_bytes();

        // Local File Header (30 bytes + name)
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&(if spec.use_zip64_extra { 45u16 } else { 20u16 }).to_le_bytes());
        out.extend_from_slice(&spec.flags.to_le_bytes());
        out.extend_from_slice(&spec.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp_size as u32).to_le_bytes());
        out.extend_from_slice(&(uncomp_size as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);
        out.extend_from_slice(&spec.extra_after_payload);

        // Optional ZIP64 extra field in Central Directory
        let mut cd_extra = Vec::new();
        let (cd_uncomp, cd_comp, cd_off) = if spec.use_zip64_extra {
            cd_extra.extend_from_slice(&0x0001u16.to_le_bytes());
            cd_extra.extend_from_slice(&24u16.to_le_bytes());
            cd_extra.extend_from_slice(&uncomp_size.to_le_bytes());
            cd_extra.extend_from_slice(&comp_size.to_le_bytes());
            cd_extra.extend_from_slice(&cd_header_offset.to_le_bytes());
            (0xFFFF_FFFFu32, 0xFFFF_FFFFu32, 0xFFFF_FFFFu32)
        } else {
            (uncomp_size as u32, comp_size as u32, cd_header_offset as u32)
        };

        // Central Directory File Header (46 bytes + name + extra)
        central_dir.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central_dir.extend_from_slice(&(if spec.use_zip64_extra { 45u16 } else { 20u16 }).to_le_bytes());
        central_dir.extend_from_slice(&(if spec.use_zip64_extra { 45u16 } else { 20u16 }).to_le_bytes());
        central_dir.extend_from_slice(&spec.flags.to_le_bytes());
        central_dir.extend_from_slice(&spec.method.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&cd_comp.to_le_bytes());
        central_dir.extend_from_slice(&cd_uncomp.to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&(cd_extra.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attr
        central_dir.extend_from_slice(&cd_off.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
        central_dir.extend_from_slice(&cd_extra);
    }

    let cd_offset = out.len() as u64;
    let cd_size = central_dir.len() as u64;
    let entry_count = entries.len() as u64;
    out.extend_from_slice(&central_dir);

    if force_zip64_eocd {
        let zip64_eocd_offset = out.len() as u64;

        // ZIP64 End of Central Directory Record (56 bytes)
        out.extend_from_slice(&0x0606_4B50u32.to_le_bytes());
        out.extend_from_slice(&44u64.to_le_bytes()); // size of remaining record
        out.extend_from_slice(&45u16.to_le_bytes()); // version made by
        out.extend_from_slice(&45u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u32.to_le_bytes()); // disk number
        out.extend_from_slice(&0u32.to_le_bytes()); // cd start disk
        out.extend_from_slice(&entry_count.to_le_bytes());
        out.extend_from_slice(&entry_count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());

        // ZIP64 End of Central Directory Locator (20 bytes)
        out.extend_from_slice(&0x0706_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // disk containing zip64 eocd
        out.extend_from_slice(&zip64_eocd_offset.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // total disks

        // Standard EOCD with sentinel values pointing to ZIP64 structures
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    } else {
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number
        out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        out.extend_from_slice(&(entry_count as u16).to_le_bytes());
        out.extend_from_slice(&(entry_count as u16).to_le_bytes());
        out.extend_from_slice(&(cd_size as u32).to_le_bytes());
        out.extend_from_slice(&(cd_offset as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    }

    out
}

fn write_zip(dir: &Path, filename: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(filename);
    fs::write(&path, bytes).expect("write test zip");
    path
}

fn has_temp_files(dir: &Path) -> bool {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return false;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") {
            return true;
        }
    }
    false
}

#[test]
fn reader_populates_all_entry_metadata_fields() {
    let content = b"hello world from zip";
    let zip_bytes = build_zip(
        &[
            SpecEntry::stored("stored.txt", content),
            SpecEntry::deflate("sub/deflated.txt", b"aaaaaaaaaaaaaabbbbbbbbbbbbbb"),
        ],
        false,
    );

    let mut cursor = Cursor::new(&zip_bytes);
    let info = reader::read_archive_info(&mut cursor).expect("parse archive");

    assert!(!info.is_zip64);
    assert_eq!(info.entries.len(), 2);

    let first = &info.entries[0];
    assert_eq!(first.name, "stored.txt");
    assert_eq!(first.header_offset, 0);
    assert_eq!(first.data_offset, 30 + "stored.txt".len() as u64);
    assert_eq!(first.compressed_size, content.len() as u64);
    assert_eq!(first.crc32, crc32(content));
    assert_eq!(first.method, CompressionMethod::Stored);

    let second = &info.entries[1];
    assert_eq!(second.name, "sub/deflated.txt");
    assert_eq!(second.method, CompressionMethod::Deflate);
    assert!(second.data_offset > second.header_offset);
}

#[test]
fn extracts_stored_and_deflate_without_modifying_source() {
    let dir = TestDir::new("valid_zip");
    let out_dir = dir.path().join("out");

    let stored_data = b"plain text stored entry";
    let deflate_data = b"deflate me! ".repeat(50);
    let zip_bytes = build_zip(
        &[
            SpecEntry::stored("folder/", b""),
            SpecEntry::stored("hello.txt", stored_data),
            SpecEntry::deflate("folder/nested.txt", &deflate_data),
        ],
        false,
    );
    let zip_path = write_zip(dir.path(), "valid.zip", &zip_bytes);

    let summary = extract_zip(&zip_path, &out_dir).expect("extract valid zip");
    assert_eq!(summary.files_extracted, 2);
    assert_eq!(summary.dirs_created, 1);

    assert_eq!(fs::read(out_dir.join("hello.txt")).unwrap(), stored_data);
    assert_eq!(
        fs::read(out_dir.join("folder").join("nested.txt")).unwrap(),
        deflate_data
    );

    // Source ZIP must remain completely untouched.
    assert_eq!(fs::read(&zip_path).unwrap(), zip_bytes);
    assert!(!has_temp_files(&out_dir));
}

#[test]
fn extracts_valid_zip64_archive() {
    let dir = TestDir::new("valid_zip64");
    let out_dir = dir.path().join("out");

    let mut entry = SpecEntry::deflate("big_info.txt", &b"zip64 test payload ".repeat(20));
    entry.use_zip64_extra = true;

    let zip_bytes = build_zip(&[entry], true);
    let zip_path = write_zip(dir.path(), "valid64.zip", &zip_bytes);

    let mut cursor = Cursor::new(&zip_bytes);
    let info = reader::read_archive_info(&mut cursor).expect("read zip64 info");
    assert!(info.is_zip64);

    let summary = extract_zip(&zip_path, &out_dir).expect("extract zip64");
    assert_eq!(summary.files_extracted, 1);
    assert_eq!(
        fs::read(out_dir.join("big_info.txt")).unwrap(),
        b"zip64 test payload ".repeat(20)
    );
}

#[test]
fn rejects_corrupted_crc_and_leaves_no_temp_or_final_file() {
    let dir = TestDir::new("bad_crc");
    let out_dir = dir.path().join("out");

    let mut bad = SpecEntry::stored("corrupt.txt", b"real data");
    bad.crc_override = Some(0xDEADBEEF);
    let zip_bytes = build_zip(&[bad], false);
    let zip_path = write_zip(dir.path(), "bad_crc.zip", &zip_bytes);

    let err = extract_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::CrcMismatch { .. }));
    assert!(!out_dir.join("corrupt.txt").exists());
    assert!(!has_temp_files(&out_dir));
}

#[test]
fn rejects_truncated_archive() {
    let dir = TestDir::new("truncated");
    let out_dir = dir.path().join("out");

    let zip_bytes = build_zip(&[SpecEntry::stored("a.txt", b"hello")], false);
    let truncated = &zip_bytes[..zip_bytes.len() - 10];
    let zip_path = write_zip(dir.path(), "truncated.zip", truncated);

    let err = extract_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::InvalidArchive(_)));
}

#[test]
fn rejects_wrong_uncompressed_size() {
    let dir = TestDir::new("bad_size");
    let out_dir = dir.path().join("out");

    let mut bad = SpecEntry::stored("size.txt", b"12345");
    bad.uncompressed_size_override = Some(99);
    let zip_bytes = build_zip(&[bad], false);
    let zip_path = write_zip(dir.path(), "bad_size.zip", &zip_bytes);

    let err = extract_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::SizeMismatch { .. }));
    assert!(!out_dir.join("size.txt").exists());
    assert!(!has_temp_files(&out_dir));
}

#[test]
fn refuses_encrypted_entry_before_extracting_anything() {
    let dir = TestDir::new("encrypted");
    let out_dir = dir.path().join("out");

    let mut enc = SpecEntry::stored("secret.txt", b"cipher");
    enc.flags = 0x0001; // general purpose encryption flag bit 0

    let zip_bytes = build_zip(&[SpecEntry::stored("good.txt", b"ok"), enc], false);
    let zip_path = write_zip(dir.path(), "enc.zip", &zip_bytes);

    let err = extract_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::EncryptedEntry { .. }));
    // Because all entries are checked first, good.txt must NOT have been extracted.
    assert!(!out_dir.join("good.txt").exists());
}

#[test]
fn refuses_unsupported_method_before_extracting_anything() {
    let dir = TestDir::new("unsupported");
    let out_dir = dir.path().join("out");

    let mut bzip2 = SpecEntry::stored("file.bz2", b"fake");
    bzip2.method = 12; // BZip2 (unsupported in v0.1)

    let zip_bytes = build_zip(&[SpecEntry::stored("good.txt", b"ok"), bzip2], false);
    let zip_path = write_zip(dir.path(), "bzip2.zip", &zip_bytes);

    let err = extract_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(
        err,
        ExtractorError::UnsupportedMethod { method: 12, .. }
    ));
    assert!(!out_dir.join("good.txt").exists());
}

#[test]
fn refuses_overlapping_entries() {
    let dir = TestDir::new("overlap");
    let out_dir = dir.path().join("out");

    let first = SpecEntry::stored("first.txt", b"0123456789");
    let mut second = SpecEntry::stored("second.txt", b"0123456789");
    // Point second entry's Central Directory offset back to the first entry's Local Header.
    second.header_offset_override = Some(0);

    let zip_bytes = build_zip(&[first, second], false);
    let zip_path = write_zip(dir.path(), "overlap.zip", &zip_bytes);

    let err = extract_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::OverlappingEntries { .. }));
    assert!(!out_dir.join("first.txt").exists());
}

#[test]
fn refuses_paths_that_escape_output_folder_or_use_reserved_names() {
    let bad_names = [
        "../evil.txt",
        "sub/../../evil.txt",
        "C:\\evil.txt",
        "/absolute.txt",
        "CON.txt",
    ];

    for (idx, bad_name) in bad_names.iter().enumerate() {
        let dir = TestDir::new(&format!("unsafe_path_{idx}"));
        let out_dir = dir.path().join("out");

        let zip_bytes = build_zip(
            &[
                SpecEntry::stored("good.txt", b"ok"),
                SpecEntry::stored(bad_name, b"nope"),
            ],
            false,
        );
        let zip_path = write_zip(dir.path(), "unsafe.zip", &zip_bytes);

        let err = extract_zip(&zip_path, &out_dir).unwrap_err();
        assert!(
            matches!(err, ExtractorError::UnsafePath { .. }),
            "expected UnsafePath for '{bad_name}', got {err:?}"
        );
        assert!(!out_dir.join("good.txt").exists());
    }
}

#[test]
fn refuses_to_overwrite_existing_file() {
    let dir = TestDir::new("no_overwrite");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();

    let existing = out_dir.join("keep.txt");
    fs::write(&existing, b"original content").unwrap();

    let zip_bytes = build_zip(
        &[
            SpecEntry::stored("new.txt", b"should not appear"),
            SpecEntry::stored("keep.txt", b"new content"),
        ],
        false,
    );
    let zip_path = write_zip(dir.path(), "overwrite.zip", &zip_bytes);

    let err = extract_zip(&zip_path, &out_dir).unwrap_err();
    assert!(matches!(err, ExtractorError::TargetAlreadyExists { .. }));
    assert_eq!(fs::read(&existing).unwrap(), b"original content");
    assert!(!out_dir.join("new.txt").exists());
}
