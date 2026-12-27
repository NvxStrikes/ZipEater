<p align="center">
  <img src="assets/zipeater-hero.svg" alt="ZipEater animated mascot eating a ZIP file" width="880" />
</p>

# ZipEater

A small, strict Windows command-line ZIP and ZIP64 extractor written in Rust by **NvxStrikes (NovaStrikes)**.

ZipEater is built with safety first: it reads and validates **every** entry in an archive before creating a single extracted file, streams each file to a temporary file, verifies its size and CRC32 checksum, and refuses to overwrite existing files.

> **Honest status (v0.3):**
> - **Default mode** opens the source ZIP read-only and **never** modifies, truncates, or deletes it.
> - **`--shrink` mode is still EXPERIMENTAL.** Keep a backup copy of any important archive before using it.
> - **`--resume <journal>`** recovers an interrupted `--shrink` run. Real **Ctrl+C** recovery has been tested (16 of 20 files resumed cleanly with matching hashes); **real power loss has NOT been tested yet**.

---

## How it works

### Default mode (read-only)

1. **Read metadata (`src/reader.rs`)** — Parses the EOCD / ZIP64 EOCD, Central Directory, ZIP64 extra fields (`0x0001`), and each entry's Local File Header to collect `header_offset`, `data_offset`, `compressed_size`, `uncompressed_size`, `crc32`, and compression method into our own `ZipEntry` struct.
2. **Validate everything first (`src/validate.rs`)** — Checks all entries together before writing anything to disk. If entry #50 fails validation, entries #1–#49 are never extracted.
3. **Stream, verify, commit (`src/extract.rs`)** — Streams each file in 64 KiB chunks to a unique `.tmp` file in the destination folder, checks the declared uncompressed size and CRC32 checksum, flushes and syncs to disk, closes the file handle, and moves it into place without overwriting existing files.

### Shrink mode (`--shrink`, EXPERIMENTAL)

1. Checks if `<zip>.zipeater.journal` already exists **before** trying to parse the ZIP (if unfinished, prints the exact `--resume` command; if finished, says so).
2. Opens the source ZIP with **exclusive access** (`share_mode(0)` on Windows).
3. Runs all validation checks above and **simulates free disk space** across the entire run (accounting for same vs. different volume, cluster rounding, journal size, and a safety margin).
4. Writes an append-only `serde_json` backup journal (`<zip>.zipeater.journal`) with the absolute ZIP path, absolute `output_dir`, and every entry's full metadata, flushed and synced to disk **before** touching the ZIP. Never overwrites an existing journal.
5. Processes entries from **highest `header_offset` to lowest**: extract → verify CRC32 & size → flush/sync → finalize with `MOVEFILE_WRITE_THROUGH` (never overwriting) → log `extracted` → truncate ZIP to `entry.header_offset` & sync → log `truncated`.
6. On any error, stops immediately without truncating further. If any truncation already happened, prints the journal path and warns that the ZIP is partial and the journal must not be deleted.

### Crash recovery (`--resume <journal>`)

1. Resolves the ZIP path directly from the journal filename (stripping `.zipeater.journal`).
2. Shows the ZIP path, output folder, and remaining count, then asks you to type exact `YES`.
3. Never trusts the journal alone: checks that progress records form a gapless prefix of descending `header_offset` order, checks the real ZIP length, re-verifies every remaining Local File Header, and cleans up **only** ZipEater's own leftover `.tmp` files (`.zip_extract_<digits>_<digits>.tmp`).
4. Handles a crash between every step:
   - Incomplete journal + untouched ZIP → tells you it is safe to start over.
   - File already on disk but not logged → accepts it **only** if both size and CRC32 match; otherwise stops without overwriting.
   - Half-written last journal line → cuts it off and syncs **before** appending new records.
5. Redoes the free-space simulation for the remaining entries and finishes extracting/truncating.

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

Requires Rust (`cargo` / `rustc`). No C compiler libraries are needed because `flate2` uses the pure-Rust `rust_backend`.

```powershell
# Run the test suite
cargo test

# Build release binary
cargo build --release

# Default mode (read-only — never touches the source ZIP)
.\target\release\zipeater.exe path\to\archive.zip path\to\output_folder

# Experimental shrink mode (asks you to type exact YES before starting)
.\target\release\zipeater.exe --shrink path\to\archive.zip path\to\output_folder

# Resume an interrupted --shrink run (asks you to type exact YES before starting)
.\target\release\zipeater.exe --resume path\to\archive.zip.zipeater.journal
```

Or run directly with Cargo:

```powershell
cargo run -- path\to\archive.zip path\to\output_folder
cargo run -- --shrink path\to\archive.zip path\to\output_folder
cargo run -- --resume path\to\archive.zip.zipeater.journal
```

## Current limits (v0.3)

- **Windows only**
- **ZIP and ZIP64 only**, supporting only **Stored (0)** and **Deflate (8)**
- **No encrypted ZIPs** (neither traditional ZipCrypto nor AES)
- **`--shrink` is experimental** — keep a backup copy of important archives
- **Real Ctrl+C recovery is tested; real power loss is NOT tested yet**
- **Output folder uses Windows `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`** so finalizing never overwrites existing files on NTFS, exFAT, or FAT32 (exFAT/FAT32 are not tested on real drives yet)
- **Single-file archives only** (multi-disk / split ZIPs are refused)
- **UTF-8 entry filenames only**

## Roadmap

- **v0.1 (done)** — Safe read-only extraction for ZIP/ZIP64 (Stored & Deflate), full pre-extraction validation, CRC32 & size verification, no-overwrite commit, tests including corrupted/malicious archives.
- **v0.2 (done, experimental)** — Opt-in `--shrink` mode with exclusive lock, full-run space simulation, `MOVEFILE_WRITE_THROUGH`, and append-only `serde_json` backup journal of the zip index.
- **v0.3 (current, experimental)** — Crash recovery with `--resume <journal>`, gapless prefix validation, local header verification, leftover `.tmp` cleanup, and half-written journal truncation.
- **v0.4 (planned)** — Huge single files.

## License

Free and open source under the [MIT License](LICENSE).  
Copyright (c) 2026 **NvxStrikes (NovaStrikes)**.
