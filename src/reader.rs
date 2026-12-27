//! Reads ZIP and ZIP64 headers (EOCD, Central Directory, and Local File Headers).
//!
//! This module never writes anything and never extracts file contents. Its only
//! job is to inspect the archive metadata and build an [`ArchiveInfo`] containing
//! a [`ZipEntry`] for every file and folder in the ZIP.

use std::io::{Read, Seek, SeekFrom};

use crate::entry::{ArchiveInfo, CompressionMethod, ZipEntry};
use crate::error::{ExtractorError, Result};

const SIG_LOCAL_FILE_HEADER: u32 = 0x0403_4B50;
const SIG_CENTRAL_DIR_HEADER: u32 = 0x0201_4B50;
const SIG_EOCD: u32 = 0x0605_4B50;
const SIG_ZIP64_EOCD_RECORD: u32 = 0x0606_4B50;
const SIG_ZIP64_EOCD_LOCATOR: u32 = 0x0706_4B50;

const EOCD_MIN_LEN: usize = 22;
const EOCD_MAX_COMMENT: usize = 65_535;
const ZIP64_LOCATOR_LEN: usize = 20;
const ZIP64_RECORD_MIN_LEN: usize = 56;
const CD_HEADER_FIXED_LEN: usize = 46;
const LOCAL_HEADER_FIXED_LEN: usize = 30;

const EXTRA_FIELD_ZIP64: u16 = 0x0001;
const SENTINEL_U16: u16 = 0xFFFF;
const SENTINEL_U32: u32 = 0xFFFF_FFFF;

/// Parsed End of Central Directory information (unified for ZIP and ZIP64).
#[derive(Debug, Clone, Copy)]
struct CentralDirLocation {
    is_zip64: bool,
    total_entries: u64,
    central_dir_size: u64,
    central_dir_offset: u64,
}

/// Read all archive metadata and every entry's header offset, data offset,
/// compressed size, uncompressed size, CRC32, and method into [`ArchiveInfo`].
pub fn read_archive_info<R: Read + Seek>(reader: &mut R) -> Result<ArchiveInfo> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len < EOCD_MIN_LEN as u64 {
        return Err(ExtractorError::InvalidArchive(
            "File is too small to be a valid ZIP archive".to_string(),
        ));
    }

    let loc = find_central_dir(reader, file_len)?;

    let cd_end = loc
        .central_dir_offset
        .checked_add(loc.central_dir_size)
        .ok_or_else(|| ExtractorError::IntegerOverflow {
            context: "central directory end offset".to_string(),
        })?;
    if cd_end > file_len {
        return Err(ExtractorError::InvalidArchive(
            "Central directory extends beyond the end of the file".to_string(),
        ));
    }

    let mut entries = parse_central_directory(reader, loc)?;
    read_local_data_offsets(reader, file_len, &mut entries)?;

    Ok(ArchiveInfo {
        file_len,
        is_zip64: loc.is_zip64,
        central_dir_offset: loc.central_dir_offset,
        central_dir_size: loc.central_dir_size,
        entries,
    })
}

/// Search backwards near the end of the file for the EOCD record,
/// then follow the ZIP64 locator if present or required.
fn find_central_dir<R: Read + Seek>(reader: &mut R, file_len: u64) -> Result<CentralDirLocation> {
    let max_tail = (EOCD_MIN_LEN + EOCD_MAX_COMMENT) as u64;
    let tail_len = file_len.min(max_tail) as usize;
    let tail_start = file_len - tail_len as u64;

    reader.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    reader.read_exact(&mut tail)?;

    // Scan backwards from the furthest valid EOCD start position.
    let mut pos = tail.len() - EOCD_MIN_LEN;
    let eocd_rel_offset = loop {
        if read_u32_le(&tail, pos) == SIG_EOCD {
            let comment_len = read_u16_le(&tail, pos + 20) as usize;
            if pos + EOCD_MIN_LEN + comment_len == tail.len() {
                break Some(pos);
            }
        }
        if pos == 0 {
            break None;
        }
        pos -= 1;
    }
    .ok_or_else(|| {
        ExtractorError::InvalidArchive(
            "Could not find End of Central Directory (EOCD) record".to_string(),
        )
    })?;

    let eocd = &tail[eocd_rel_offset..];
    let eocd_abs_offset = tail_start + eocd_rel_offset as u64;

    let disk_number = read_u16_le(eocd, 4);
    let cd_start_disk = read_u16_le(eocd, 6);
    let entries_on_disk = read_u16_le(eocd, 8);
    let total_entries = read_u16_le(eocd, 10);
    let cd_size = read_u32_le(eocd, 12);
    let cd_offset = read_u32_le(eocd, 16);

    let needs_zip64 = disk_number == SENTINEL_U16
        || cd_start_disk == SENTINEL_U16
        || entries_on_disk == SENTINEL_U16
        || total_entries == SENTINEL_U16
        || cd_size == SENTINEL_U32
        || cd_offset == SENTINEL_U32;

    // Check whether a ZIP64 EOCD locator sits immediately before the EOCD.
    if let Some(locator_offset) = eocd_abs_offset.checked_sub(ZIP64_LOCATOR_LEN as u64) {
        let mut loc_buf = [0u8; ZIP64_LOCATOR_LEN];
        reader.seek(SeekFrom::Start(locator_offset))?;
        reader.read_exact(&mut loc_buf)?;

        if read_u32_le(&loc_buf, 0) == SIG_ZIP64_EOCD_LOCATOR {
            return parse_zip64_eocd(reader, file_len, &loc_buf);
        }
    }

    if needs_zip64 {
        return Err(ExtractorError::InvalidArchive(
            "ZIP64 sentinel found in EOCD, but ZIP64 EOCD locator is missing".to_string(),
        ));
    }

    if disk_number != 0 || cd_start_disk != 0 || entries_on_disk != total_entries {
        return Err(ExtractorError::MultiDiskUnsupported);
    }

    Ok(CentralDirLocation {
        is_zip64: false,
        total_entries: total_entries as u64,
        central_dir_size: cd_size as u64,
        central_dir_offset: cd_offset as u64,
    })
}

/// Parse the ZIP64 EOCD locator and the ZIP64 EOCD record it points to.
fn parse_zip64_eocd<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    loc_buf: &[u8; ZIP64_LOCATOR_LEN],
) -> Result<CentralDirLocation> {
    let zip64_eocd_disk = read_u32_le(loc_buf, 4);
    let zip64_eocd_offset = read_u64_le(loc_buf, 8);
    let total_disks = read_u32_le(loc_buf, 16);

    if zip64_eocd_disk != 0 || total_disks > 1 {
        return Err(ExtractorError::MultiDiskUnsupported);
    }

    let record_end = zip64_eocd_offset
        .checked_add(ZIP64_RECORD_MIN_LEN as u64)
        .ok_or_else(|| ExtractorError::IntegerOverflow {
            context: "ZIP64 EOCD record end".to_string(),
        })?;
    if record_end > file_len {
        return Err(ExtractorError::InvalidArchive(
            "ZIP64 EOCD record offset is outside the file".to_string(),
        ));
    }

    let mut rec = [0u8; ZIP64_RECORD_MIN_LEN];
    reader.seek(SeekFrom::Start(zip64_eocd_offset))?;
    reader.read_exact(&mut rec)?;

    if read_u32_le(&rec, 0) != SIG_ZIP64_EOCD_RECORD {
        return Err(ExtractorError::InvalidArchive(
            "Invalid ZIP64 EOCD record signature".to_string(),
        ));
    }

    let size_of_record = read_u64_le(&rec, 4);
    if size_of_record < 44 {
        return Err(ExtractorError::InvalidArchive(
            "ZIP64 EOCD record size is smaller than the required minimum".to_string(),
        ));
    }

    let disk_number = read_u32_le(&rec, 16);
    let cd_start_disk = read_u32_le(&rec, 20);
    let entries_on_disk = read_u64_le(&rec, 24);
    let total_entries = read_u64_le(&rec, 32);
    let central_dir_size = read_u64_le(&rec, 40);
    let central_dir_offset = read_u64_le(&rec, 48);

    if disk_number != 0 || cd_start_disk != 0 || entries_on_disk != total_entries {
        return Err(ExtractorError::MultiDiskUnsupported);
    }

    Ok(CentralDirLocation {
        is_zip64: true,
        total_entries,
        central_dir_size,
        central_dir_offset,
    })
}

/// Walk every Central Directory File Header and build our list of [`ZipEntry`] items.
fn parse_central_directory<R: Read + Seek>(
    reader: &mut R,
    loc: CentralDirLocation,
) -> Result<Vec<ZipEntry>> {
    reader.seek(SeekFrom::Start(loc.central_dir_offset))?;
    let cd_end = loc.central_dir_offset + loc.central_dir_size;

    let mut entries = Vec::new();
    let mut current_pos = loc.central_dir_offset;

    for index in 0..loc.total_entries {
        let fixed_end =
            current_pos
                .checked_add(CD_HEADER_FIXED_LEN as u64)
                .ok_or_else(|| ExtractorError::IntegerOverflow {
                    context: "central directory header position".to_string(),
                })?;
        if fixed_end > cd_end {
            return Err(ExtractorError::InvalidArchive(format!(
                "Central directory truncated before entry {index}"
            )));
        }

        let mut hdr = [0u8; CD_HEADER_FIXED_LEN];
        reader.read_exact(&mut hdr)?;
        if read_u32_le(&hdr, 0) != SIG_CENTRAL_DIR_HEADER {
            return Err(ExtractorError::InvalidArchive(format!(
                "Invalid Central Directory header signature at entry {index}"
            )));
        }

        let version_made_by = read_u16_le(&hdr, 4);
        let flags = read_u16_le(&hdr, 8);
        let method_raw = read_u16_le(&hdr, 10);
        let crc32 = read_u32_le(&hdr, 16);
        let mut compressed_size = read_u32_le(&hdr, 20) as u64;
        let mut uncompressed_size = read_u32_le(&hdr, 24) as u64;
        let name_len = read_u16_le(&hdr, 28) as usize;
        let extra_len = read_u16_le(&hdr, 30) as usize;
        let comment_len = read_u16_le(&hdr, 32) as usize;
        let mut disk_start = read_u16_le(&hdr, 34) as u32;
        let external_file_attributes = read_u32_le(&hdr, 38);
        let mut header_offset = read_u32_le(&hdr, 42) as u64;

        let var_len = (name_len as u64) + (extra_len as u64) + (comment_len as u64);
        let next_pos = fixed_end
            .checked_add(var_len)
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: "central directory entry end".to_string(),
            })?;
        if next_pos > cd_end {
            return Err(ExtractorError::InvalidArchive(format!(
                "Central directory entry {index} extends past end of directory"
            )));
        }

        let mut name_bytes = vec![0u8; name_len];
        reader.read_exact(&mut name_bytes)?;
        let name = String::from_utf8(name_bytes).map_err(|_| {
            ExtractorError::InvalidArchive(format!(
                "Entry {index} filename is not valid UTF-8"
            ))
        })?;

        let mut extra_bytes = vec![0u8; extra_len];
        reader.read_exact(&mut extra_bytes)?;

        if comment_len > 0 {
            reader.seek(SeekFrom::Current(comment_len as i64))?;
        }

        // Apply ZIP64 extended information extra field (0x0001) if any field uses a sentinel.
        let need_uncomp = uncompressed_size == SENTINEL_U32 as u64;
        let need_comp = compressed_size == SENTINEL_U32 as u64;
        let need_offset = header_offset == SENTINEL_U32 as u64;
        let need_disk = disk_start == SENTINEL_U16 as u32;

        if need_uncomp || need_comp || need_offset || need_disk {
            apply_zip64_extra(
                &name,
                &extra_bytes,
                need_uncomp,
                need_comp,
                need_offset,
                need_disk,
                &mut uncompressed_size,
                &mut compressed_size,
                &mut header_offset,
                &mut disk_start,
            )?;
        }

        if disk_start != 0 {
            return Err(ExtractorError::MultiDiskUnsupported);
        }

        let is_dir = name.ends_with('/') || name.ends_with('\\');

        entries.push(ZipEntry {
            index: index as usize,
            name,
            is_dir,
            general_purpose_flags: flags,
            external_file_attributes,
            version_made_by,
            method: CompressionMethod::from_raw(method_raw),
            crc32,
            compressed_size,
            uncompressed_size,
            header_offset,
            data_offset: 0, // Filled in next by `read_local_data_offsets`.
        });

        current_pos = next_pos;
    }

    if current_pos != cd_end {
        return Err(ExtractorError::InvalidArchive(
            "Central directory size does not match parsed entries".to_string(),
        ));
    }

    Ok(entries)
}

/// Read the ZIP64 extended information extra field (tag `0x0001`) from a Central Directory entry.
#[allow(clippy::too_many_arguments)]
fn apply_zip64_extra(
    entry_name: &str,
    extra: &[u8],
    need_uncomp: bool,
    need_comp: bool,
    need_offset: bool,
    need_disk: bool,
    uncompressed_size: &mut u64,
    compressed_size: &mut u64,
    header_offset: &mut u64,
    disk_start: &mut u32,
) -> Result<()> {
    let mut cursor = 0usize;
    while cursor + 4 <= extra.len() {
        let header_id = read_u16_le(extra, cursor);
        let data_size = read_u16_le(extra, cursor + 2) as usize;
        cursor += 4;

        let field_end = cursor + data_size;
        if field_end > extra.len() {
            return Err(ExtractorError::InvalidArchive(format!(
                "Truncated extra field in entry '{entry_name}'"
            )));
        }

        if header_id == EXTRA_FIELD_ZIP64 {
            let field = &extra[cursor..field_end];
            let mut pos = 0usize;

            if need_uncomp {
                if pos + 8 > field.len() {
                    return Err(ExtractorError::InvalidArchive(format!(
                        "ZIP64 extra field missing uncompressed size for '{entry_name}'"
                    )));
                }
                *uncompressed_size = read_u64_le(field, pos);
                pos += 8;
            }
            if need_comp {
                if pos + 8 > field.len() {
                    return Err(ExtractorError::InvalidArchive(format!(
                        "ZIP64 extra field missing compressed size for '{entry_name}'"
                    )));
                }
                *compressed_size = read_u64_le(field, pos);
                pos += 8;
            }
            if need_offset {
                if pos + 8 > field.len() {
                    return Err(ExtractorError::InvalidArchive(format!(
                        "ZIP64 extra field missing local header offset for '{entry_name}'"
                    )));
                }
                *header_offset = read_u64_le(field, pos);
                pos += 8;
            }
            if need_disk {
                if pos + 4 > field.len() {
                    return Err(ExtractorError::InvalidArchive(format!(
                        "ZIP64 extra field missing disk number for '{entry_name}'"
                    )));
                }
                *disk_start = read_u32_le(field, pos);
            }
            return Ok(());
        }

        cursor = field_end;
    }

    Err(ExtractorError::InvalidArchive(format!(
        "Entry '{entry_name}' requires ZIP64 extra field (0x0001), but it is missing"
    )))
}

/// For each entry, seek to its Local File Header to calculate the exact `data_offset`
/// and cross-check key header fields against the Central Directory.
fn read_local_data_offsets<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    entries: &mut [ZipEntry],
) -> Result<()> {
    for entry in entries.iter_mut() {
        let lfh_fixed_end = entry
            .header_offset
            .checked_add(LOCAL_HEADER_FIXED_LEN as u64)
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: format!("local header offset for '{}'", entry.name),
            })?;
        if lfh_fixed_end > file_len {
            return Err(ExtractorError::InvalidArchive(format!(
                "Local file header for '{}' is outside the file",
                entry.name
            )));
        }

        let mut lfh = [0u8; LOCAL_HEADER_FIXED_LEN];
        reader.seek(SeekFrom::Start(entry.header_offset))?;
        reader.read_exact(&mut lfh)?;

        if read_u32_le(&lfh, 0) != SIG_LOCAL_FILE_HEADER {
            return Err(ExtractorError::InvalidArchive(format!(
                "Invalid local file header signature for '{}'",
                entry.name
            )));
        }

        let lfh_flags = read_u16_le(&lfh, 6);
        let lfh_method = read_u16_le(&lfh, 8);
        let lfh_crc = read_u32_le(&lfh, 14);
        let lfh_name_len = read_u16_le(&lfh, 26) as u64;
        let lfh_extra_len = read_u16_le(&lfh, 28) as u64;

        // Combine encryption flags from local header too, in case headers disagree.
        entry.general_purpose_flags |= lfh_flags & (0x0001 | 0x0040);

        if lfh_method != entry.method.as_raw() {
            return Err(ExtractorError::HeaderMismatch {
                name: entry.name.clone(),
                detail: format!(
                    "compression method {} in local header != {} in central directory",
                    lfh_method,
                    entry.method.as_raw()
                ),
            });
        }

        // When bit 3 (data descriptor) is NOT set, local header CRC must match central directory.
        if !entry.has_data_descriptor() && (lfh_flags & 0x0008) == 0 && lfh_crc != entry.crc32 {
            return Err(ExtractorError::HeaderMismatch {
                name: entry.name.clone(),
                detail: format!(
                    "CRC32 0x{lfh_crc:08x} in local header != 0x{:08x} in central directory",
                    entry.crc32
                ),
            });
        }

        let data_offset = lfh_fixed_end
            .checked_add(lfh_name_len)
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| ExtractorError::IntegerOverflow {
                context: format!("data offset for '{}'", entry.name),
            })?;

        if data_offset > file_len {
            return Err(ExtractorError::InvalidArchive(format!(
                "Data offset for '{}' is outside the file",
                entry.name
            )));
        }

        entry.data_offset = data_offset;
    }

    Ok(())
}

/// Verify a single entry's Local File Header in the real ZIP matches the metadata
/// recorded in a recovery journal (used by `--resume` when no Central Directory exists).
pub fn verify_local_header_matches<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    entry: &ZipEntry,
) -> Result<()> {
    let lfh_fixed_end = entry
        .header_offset
        .checked_add(LOCAL_HEADER_FIXED_LEN as u64)
        .ok_or_else(|| ExtractorError::IntegerOverflow {
            context: format!("local header offset for '{}'", entry.name),
        })?;
    if lfh_fixed_end > file_len {
        return Err(ExtractorError::ResumeMismatch(format!(
            "Local file header for '{}' is outside the ZIP (offset {}, zip len {})",
            entry.name, entry.header_offset, file_len
        )));
    }

    let mut lfh = [0u8; LOCAL_HEADER_FIXED_LEN];
    reader.seek(SeekFrom::Start(entry.header_offset))?;
    reader.read_exact(&mut lfh)?;

    if read_u32_le(&lfh, 0) != SIG_LOCAL_FILE_HEADER {
        return Err(ExtractorError::ResumeMismatch(format!(
            "Invalid local file header signature for '{}' at offset {}",
            entry.name, entry.header_offset
        )));
    }

    let lfh_flags = read_u16_le(&lfh, 6);
    let lfh_method = read_u16_le(&lfh, 8);
    let lfh_crc = read_u32_le(&lfh, 14);
    let lfh_name_len = read_u16_le(&lfh, 26) as u64;
    let lfh_extra_len = read_u16_le(&lfh, 28) as u64;

    if (lfh_flags & (0x0001 | 0x0040)) != 0 {
        return Err(ExtractorError::EncryptedEntry {
            name: entry.name.clone(),
        });
    }

    if lfh_method != entry.method.as_raw() {
        return Err(ExtractorError::ResumeMismatch(format!(
            "Method mismatch for '{}': local header has {}, journal has {}",
            entry.name,
            lfh_method,
            entry.method.as_raw()
        )));
    }

    if !entry.has_data_descriptor() && (lfh_flags & 0x0008) == 0 && lfh_crc != entry.crc32 {
        return Err(ExtractorError::ResumeMismatch(format!(
            "CRC32 mismatch for '{}': local header has 0x{lfh_crc:08x}, journal has 0x{:08x}",
            entry.name, entry.crc32
        )));
    }

    let computed_data_offset = lfh_fixed_end
        .checked_add(lfh_name_len)
        .and_then(|v| v.checked_add(lfh_extra_len))
        .ok_or_else(|| ExtractorError::IntegerOverflow {
            context: format!("data offset for '{}'", entry.name),
        })?;
    if computed_data_offset != entry.data_offset {
        return Err(ExtractorError::ResumeMismatch(format!(
            "Data offset mismatch for '{}': local header computes {}, journal has {}",
            entry.name, computed_data_offset, entry.data_offset
        )));
    }

    let data_end = entry
        .data_end()
        .ok_or_else(|| ExtractorError::IntegerOverflow {
            context: format!("data end for '{}'", entry.name),
        })?;
    if data_end > file_len {
        return Err(ExtractorError::ResumeMismatch(format!(
            "Entry '{}' extends past current ZIP length ({} > {})",
            entry.name, data_end, file_len
        )));
    }

    Ok(())
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn read_u64_le(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ])
}
