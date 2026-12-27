//! Pure-Rust CRC32 checksum calculator (standard IEEE 802.3 polynomial used by ZIP).
//!
//! Having this in our own tiny module means zero extra dependencies and makes it
//! easy to feed data in small chunks while streaming a file to disk.

/// Standard reflected CRC32 polynomial used by ZIP, PNG, and gzip.
const CRC32_POLYNOMIAL: u32 = 0xEDB8_8320;

/// Build the 256-entry lookup table at compile time.
const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ CRC32_POLYNOMIAL;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = build_crc32_table();

/// Streaming CRC32 hasher.
///
/// Call [`Crc32::update`] as each chunk of decompressed bytes is written,
/// then call [`Crc32::finalize`] at the end to get the checksum.
#[derive(Debug, Clone, Copy)]
pub struct Crc32 {
    state: u32,
}

impl Crc32 {
    /// Start a new CRC32 calculation.
    pub fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Mix the next slice of bytes into the running checksum.
    pub fn update(&mut self, bytes: &[u8]) {
        let mut crc = self.state;
        for &byte in bytes {
            let index = ((crc ^ (byte as u32)) & 0xFF) as usize;
            crc = (crc >> 8) ^ CRC32_TABLE[index];
        }
        self.state = crc;
    }

    /// Finish the calculation and return the final CRC32 value.
    pub fn finalize(self) -> u32 {
        !self.state
    }

    /// Return the raw internal state so a streaming calculation can be checkpointed.
    pub fn state(&self) -> u32 {
        self.state
    }

    /// Restore a streaming calculation from a checkpointed raw internal state.
    pub fn from_state(state: u32) -> Self {
        Self { state }
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

/// Convenience helper to compute the CRC32 of an entire byte slice in one call.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Crc32::new();
    hasher.update(bytes);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_bytes_have_zero_crc() {
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn standard_check_value_matches() {
        // Well-known test vector for IEEE CRC32.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn streaming_matches_one_shot() {
        let mut hasher = Crc32::new();
        hasher.update(b"1234");
        hasher.update(b"56789");
        assert_eq!(hasher.finalize(), crc32(b"123456789"));
    }
}
