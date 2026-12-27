//! Windows NTFS sparse file and hole-punching helpers for v0.4 huge single files.
//!
//! Uses only documented Win32 APIs (zero extra crates):
//! - `GetVolumeInformationW` with `FILE_SUPPORTS_SPARSE_FILES` to verify NTFS + sparse support
//! - `DeviceIoControl` with `FSCTL_SET_SPARSE` to mark a ZIP handle sparse
//! - `DeviceIoControl` with `FSCTL_SET_ZERO_DATA` (`FILE_ZERO_DATA_INFORMATION`) to punch holes
//! - `GetCompressedFileSizeW` to measure real allocated bytes on disk (used by tests)

use std::fs::File;
use std::io;
use std::path::Path;

use crate::error::{ExtractorError, Result};

/// Fixed 4 MiB chunk size for streaming + hole punching Stored entries.
pub const PUNCH_CHUNK_SIZE: u64 = 4 * 1024 * 1024;

/// Conservative 64 KiB alignment unit for NTFS sparse hole punching.
pub const SPARSE_UNIT_SIZE: u64 = 64 * 1024;

/// Round `offset` down to the nearest `SPARSE_UNIT_SIZE` boundary.
///
/// Always use round-DOWN for `BeyondFinalZero` so we never punch a byte past
/// what has already been safely written and synced to the output file.
pub fn align_down_sparse(offset: u64) -> u64 {
    offset & !(SPARSE_UNIT_SIZE - 1)
}

/// Round `offset` up to the nearest `SPARSE_UNIT_SIZE` boundary.
///
/// Always use round-UP for `FileOffset` so we never punch bytes belonging to
/// the Local File Header before `data_offset`.
pub fn align_up_sparse(offset: u64) -> u64 {
    let mask = SPARSE_UNIT_SIZE - 1;
    offset.saturating_add(mask) & !mask
}

/// Verify that `path` resides on an NTFS volume that reports `FILE_SUPPORTS_SPARSE_FILES`.
///
/// Refuses FAT32, exFAT, and any non-NTFS or non-sparse filesystem early.
#[cfg(windows)]
pub fn ensure_ntfs_sparse_supported(path: &Path) -> Result<()> {
    use crate::extract::to_extended_length_wide;

    extern "system" {
        fn GetVolumePathNameW(
            lpsz_file_name: *const u16,
            lpsz_volume_path_name: *mut u16,
            cch_buffer_length: u32,
        ) -> i32;

        fn GetVolumeInformationW(
            lp_root_path_name: *const u16,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;
    }

    const FILE_SUPPORTS_SPARSE_FILES: u32 = 0x0000_0040;

    let wide = to_extended_length_wide(path)?;
    let mut root = vec![0u16; wide.len().max(260) + 16];
    let ok_root = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    if ok_root == 0 {
        return Err(ExtractorError::Io(io::Error::last_os_error()));
    }

    let mut fs_name = [0u16; 64];
    let mut fs_flags = 0u32;
    let ok_info = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut fs_flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok_info == 0 {
        return Err(ExtractorError::Io(io::Error::last_os_error()));
    }

    let nul = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
    let fs_str = String::from_utf16_lossy(&fs_name[..nul]);

    if !fs_str.eq_ignore_ascii_case("NTFS") {
        return Err(ExtractorError::InvalidArchive(format!(
            "Hole punching (--huge) requires NTFS, but '{}' is on '{fs_str}'",
            path.display()
        )));
    }
    if (fs_flags & FILE_SUPPORTS_SPARSE_FILES) == 0 {
        return Err(ExtractorError::InvalidArchive(format!(
            "Volume for '{}' does not report FILE_SUPPORTS_SPARSE_FILES",
            path.display()
        )));
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn ensure_ntfs_sparse_supported(_path: &Path) -> Result<()> {
    Err(ExtractorError::InvalidArchive(
        "Hole punching (--huge) requires Windows NTFS".to_string(),
    ))
}

/// Mark an open file handle as NTFS sparse (`FSCTL_SET_SPARSE`).
#[cfg(windows)]
pub fn set_sparse(file: &File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;

    extern "system" {
        fn DeviceIoControl(
            h_device: *mut std::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    let mut bytes_returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(ExtractorError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_sparse(_file: &File) -> Result<()> {
    Err(ExtractorError::InvalidArchive(
        "FSCTL_SET_SPARSE is only supported on Windows NTFS".to_string(),
    ))
}

/// Punch a hole in a sparse file over `[start, end)` using `FSCTL_SET_ZERO_DATA`.
///
/// Safety: Caller must guarantee every byte in `[start, end)` has ALREADY been
/// written, flushed, synced to the output file, and checkpointed in the journal.
#[cfg(windows)]
pub fn punch_hole(file: &File, start: u64, end: u64) -> Result<()> {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileZeroDataInformation {
        file_offset: i64,
        beyond_final_zero: i64,
    }

    extern "system" {
        fn DeviceIoControl(
            h_device: *mut std::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    const FSCTL_SET_ZERO_DATA: u32 = 0x0009_80C8;

    if end <= start {
        return Ok(());
    }

    let info = FileZeroDataInformation {
        file_offset: i64::try_from(start).map_err(|_| ExtractorError::IntegerOverflow {
            context: "FSCTL_SET_ZERO_DATA file_offset".to_string(),
        })?,
        beyond_final_zero: i64::try_from(end).map_err(|_| ExtractorError::IntegerOverflow {
            context: "FSCTL_SET_ZERO_DATA beyond_final_zero".to_string(),
        })?,
    };

    let mut bytes_returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_ZERO_DATA,
            (&info as *const FileZeroDataInformation).cast(),
            std::mem::size_of::<FileZeroDataInformation>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(ExtractorError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn punch_hole(_file: &File, _start: u64, _end: u64) -> Result<()> {
    Err(ExtractorError::InvalidArchive(
        "FSCTL_SET_ZERO_DATA is only supported on Windows NTFS".to_string(),
    ))
}

/// Return the actual allocated size on disk for a file (via `GetCompressedFileSizeW`).
///
/// For sparse files, this shrinks after `FSCTL_SET_ZERO_DATA` even though logical
/// file length (`metadata().len()`) stays unchanged.
#[cfg(windows)]
pub fn get_allocated_size(path: &Path) -> io::Result<u64> {
    use crate::extract::to_extended_length_wide;

    extern "system" {
        fn GetCompressedFileSizeW(lp_file_name: *const u16, lp_file_size_high: *mut u32) -> u32;
    }

    const INVALID_FILE_SIZE: u32 = 0xFFFF_FFFF;

    let wide = to_extended_length_wide(path)?;
    let mut high = 0u32;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(0) {
            return Err(err);
        }
    }
    Ok(((high as u64) << 32) | (low as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SPARSE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn alignment_helpers_round_safely() {
        assert_eq!(align_down_sparse(0), 0);
        assert_eq!(align_down_sparse(65_535), 0);
        assert_eq!(align_down_sparse(65_536), 65_536);
        assert_eq!(align_down_sparse(100_000), 65_536);

        assert_eq!(align_up_sparse(0), 0);
        assert_eq!(align_up_sparse(1), 65_536);
        assert_eq!(align_up_sparse(65_536), 65_536);
        assert_eq!(align_up_sparse(65_537), 131_072);
    }

    #[cfg(windows)]
    #[test]
    fn real_ntfs_hole_punching_frees_allocated_disk_space() {
        let id = SPARSE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "zipeater_sparse_test_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big_sparse.bin");

        // Write 8 MiB of non-zero data so NTFS allocates real clusters.
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let block = vec![0xABu8; 1024 * 1024];
        for _ in 0..8 {
            f.write_all(&block).unwrap();
        }
        f.flush().unwrap();
        f.sync_all().unwrap();

        ensure_ntfs_sparse_supported(&path).expect("temp dir should be on NTFS");
        let before = get_allocated_size(&path).unwrap();
        assert!(
            before >= 8 * 1024 * 1024,
            "expected >= 8 MiB allocated before punching, got {before}"
        );

        // Mark sparse and punch out the first 6 MiB.
        set_sparse(&f).expect("FSCTL_SET_SPARSE should succeed");
        punch_hole(&f, 0, 6 * 1024 * 1024).expect("FSCTL_SET_ZERO_DATA should succeed");
        f.sync_all().unwrap();
        drop(f);

        let after = get_allocated_size(&path).unwrap();
        assert!(
            after < before,
            "expected allocated size to drop after punching (before={before}, after={after})"
        );
        assert!(
            before - after >= 5 * 1024 * 1024,
            "expected at least ~5 MiB freed (before={before}, after={after})"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
