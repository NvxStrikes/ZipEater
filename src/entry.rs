//! Data structures representing what we read from a ZIP or ZIP64 archive.
//!
//! Before extracting a single file, we parse every entry into a `ZipEntry`
//! struct so our validation pass can inspect the entire archive at once.

/// Compression method stored in a ZIP entry.
///
/// v0.1 supports only `Stored` (no compression, method 0) and `Deflate` (method 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionMethod {
    /// Method 0: bytes are stored directly without compression.
    Stored,
    /// Method 8: bytes are compressed with the Deflate algorithm.
    Deflate,
    /// Any other method number (rejected during validation).
    Unsupported(u16),
}

impl CompressionMethod {
    /// Convert the raw 16-bit method number from the ZIP header.
    pub fn from_raw(raw: u16) -> Self {
        match raw {
            0 => CompressionMethod::Stored,
            8 => CompressionMethod::Deflate,
            other => CompressionMethod::Unsupported(other),
        }
    }

    /// Return the raw 16-bit method number.
    pub fn as_raw(self) -> u16 {
        match self {
            CompressionMethod::Stored => 0,
            CompressionMethod::Deflate => 8,
            CompressionMethod::Unsupported(other) => other,
        }
    }
}

/// Our own struct holding everything we need to know about one ZIP entry.
#[derive(Debug, Clone)]
pub struct ZipEntry {
    /// Position of this entry in the Central Directory (0-based).
    pub index: usize,
    /// File or directory path as recorded inside the ZIP archive.
    pub name: String,
    /// True if this entry represents a directory (name ends with `/` or `\`).
    pub is_dir: bool,
    /// Raw general-purpose bit flag from the Central Directory header.
    pub general_purpose_flags: u16,
    /// External file attributes (used to detect Unix symlinks).
    pub external_file_attributes: u32,
    /// Version made by (high byte identifies host OS; 3 = Unix).
    pub version_made_by: u16,
    /// Compression method (Stored, Deflate, or Unsupported).
    pub method: CompressionMethod,
    /// Expected CRC32 checksum of the uncompressed bytes.
    pub crc32: u32,
    /// Size of the compressed payload in bytes.
    pub compressed_size: u64,
    /// Expected size of the uncompressed file in bytes.
    pub uncompressed_size: u64,
    /// Byte offset where this entry's Local File Header begins in the ZIP file.
    pub header_offset: u64,
    /// Byte offset where this entry's actual file data begins in the ZIP file.
    pub data_offset: u64,
}

impl ZipEntry {
    /// Returns true if the ZIP flags or method indicate encryption.
    pub fn is_encrypted(&self) -> bool {
        let traditional_encrypted = (self.general_purpose_flags & 0x0001) != 0;
        let strong_encrypted = (self.general_purpose_flags & 0x0040) != 0;
        let winzip_aes = self.method.as_raw() == 99;
        traditional_encrypted || strong_encrypted || winzip_aes
    }

    /// Returns true if the entry uses a data descriptor (bit 3) after its data.
    pub fn has_data_descriptor(&self) -> bool {
        (self.general_purpose_flags & 0x0008) != 0
    }

    /// Returns true if the entry appears to be a Unix symbolic link.
    pub fn is_unix_symlink(&self) -> bool {
        let made_by_unix = (self.version_made_by >> 8) == 3;
        if !made_by_unix {
            return false;
        }
        let file_type = (self.external_file_attributes >> 16) & 0xF000;
        file_type == 0xA000
    }

    /// End byte offset (exclusive) of this entry's compressed payload.
    pub fn data_end(&self) -> Option<u64> {
        self.data_offset.checked_add(self.compressed_size)
    }
}

/// Summary of the entire parsed archive metadata.
#[derive(Debug, Clone)]
pub struct ArchiveInfo {
    /// Total length of the ZIP file on disk in bytes.
    pub file_len: u64,
    /// True if the archive uses ZIP64 structures.
    pub is_zip64: bool,
    /// Byte offset where the Central Directory starts.
    pub central_dir_offset: u64,
    /// Size of the Central Directory in bytes.
    pub central_dir_size: u64,
    /// Every entry parsed from the Central Directory and matched with its Local File Header.
    pub entries: Vec<ZipEntry>,
}
