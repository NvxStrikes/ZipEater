<p align="center">
  <img src="assets/zipeater-hero.svg" alt="ZipEater animated mascot eating a ZIP file" width="880" />
</p>

# ZipEater

A small, strict Windows command-line ZIP and ZIP64 extractor written in Rust by **NvxStrikes (NovaStrikes)**.

ZipEater is built with safety first: it reads and validates **every** entry in an archive before creating a single extracted file, streams each file to a temporary file, verifies its size and CRC32 checksum, and refuses to overwrite existing files.

> **Honest status (v0.1):** Right now, ZipEater **only extracts safely** and **never modifies, truncates, or deletes the source ZIP**. The future "shrink-while-extracting" mode is **planned**, not implemented yet.

---

## How it works

ZipEater opens the source archive in strictly read-only mode and runs a three-step pipeline:

1. **Read metadata (`src/reader.rs`)** — Parses the EOCD / ZIP64 EOCD, Central Directory, ZIP64 extra fields (`0x0001`), and each entry's Local File Header to collect `header_offset`, `data_offset`, `compressed_size`, `uncompressed_size`, `crc32`, and compression method into our own `ZipEntry` struct.
2. **Validate everything first (`src/validate.rs`)** — Checks all entries together before writing anything to disk. If entry #50 fails validation, entries #1–#49 are never extracted.
3. **Stream, verify, commit (`src/extract.rs`)** — Streams each file in 64 KiB chunks to a unique `.tmp` file in the destination folder, checks the declared uncompressed size and CRC32 checksum, flushes and syncs to disk, closes the file handle, and moves it into place without overwriting existing files.

## Safety checks

Before extraction starts, ZipEater refuses archives with:

- **Encrypted entries** (ZIP general-purpose flags bit 0 / bit 6, or WinZip AES method 99)
- **Unsupported compression methods** (anything other than `Stored` = 0 or `Deflate` = 8)
- **Overlapping entries** or entry data that extends past the Central Directory / end of file
- **Header mismatches** between the Local File Header and Central Directory
- **Paths that escape the output folder** (`..`, leading `/` or `\`, drive prefixes like `C:\`, NUL bytes, Unix symlinks)
- **Unsafe Windows names** (reserved device names `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, invalid characters `< > : " | ? *`, trailing spaces or dots)
- **Duplicate output paths** (case-insensitive for Windows)
- **Existing destination files** (never overwrites)
- **Multi-disk / split archives**

During extraction, ZipEater also:

- Reads strictly `compressed_size` bytes from `data_offset`
- Aborts immediately if a file decompresses to more bytes than declared
- Verifies CRC32 checksum before committing
- Automatically deletes leftover `.tmp` files if any step fails

## Build and usage

Requires Rust (`cargo` / `rustc`). No C compiler libraries are needed for compression because `flate2` uses the pure-Rust `rust_backend`.

```powershell
# Run the test suite
cargo test

# Build release binary
cargo build --release

# Extract a ZIP archive
.\target\release\zipeater.exe path\to\archive.zip path\to\output_folder
```

Or run directly with Cargo:

```powershell
cargo run -- path\to\archive.zip path\to\output_folder
```

## Current limits (v0.1)

- **Windows only**
- **ZIP and ZIP64 only**, supporting only **Stored (0)** and **Deflate (8)**
- **No encrypted ZIPs** (neither traditional ZipCrypto nor AES)
- **No shrink-while-extracting yet** — the source ZIP is strictly read-only in v0.1
- **Output folder currently needs NTFS** for the atomic no-overwrite commit (`hard_link` + removing the temp link; if a filesystem reports `Unsupported`, it falls back to checking non-existence and `rename`)
- **Single-file archives only** (multi-disk / split ZIPs are refused)
- **UTF-8 entry filenames only**

## Roadmap

- **v0.1 (current)** — Safe read-only extraction for ZIP/ZIP64 (Stored & Deflate), full pre-extraction validation, CRC32 & size verification, no-overwrite commit, tests including corrupted/malicious archives.
- **v0.2 (planned)** — More robust CLI flags (dry-run / inspect mode, verbose output, safer overwrite/skip policies) and broader archive edge-case testing.
- **v0.3 (planned)** — Opt-in crash-safe **shrink-while-extracting** prototype with strict safety checks and recovery journal (only after thorough design and testing).
- **v0.4 (planned)** — Hardened recovery workflow, clearer progress reporting, and expanded real-world archive compatibility.

## License

Free and open source under the [MIT License](LICENSE).  
Copyright (c) 2026 **NvxStrikes (NovaStrikes)**.
