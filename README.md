<p align="center">
  <img src="assets/zipeater-hero.svg" alt="ZipEater animated mascot eating a ZIP file" width="880" />
</p>

# ZipEater

A small, strict Windows command-line ZIP and ZIP64 extractor written in Rust by **NvxStrikes (NovaStrikes)**.

ZipEater is built with safety first: it reads and validates **every** entry in an archive before creating a single extracted file, streams each file to a temporary file, verifies its size and CRC32 checksum, and refuses to overwrite existing files.

> **Honest status (v0.4):**
> - **Default mode** opens the source ZIP read-only and **never** modifies, truncates, or deletes it.
> - **`--shrink` and `--shrink --huge` are EXPERIMENTAL.** Keep a backup copy of any important archive before using them.
> - **`--shrink --huge`** uses NTFS sparse hole punching (`FSCTL_SET_ZERO_DATA`) in 4 MiB chunks for **Stored** entries only. **Huge Deflate files are NOT supported** (Deflate keeps the v0.3 whole-file path and needs full extracted space).
> - **What has been tested for real:** Ctrl+C recovery on a multi-file archive (16 of 20 files resumed, hashes matched), a **1000 MiB (~1 GB) Stored file** (stopped after 58 of 250 chunks, resumed, hash matched), and a **5 GB Stored file** with `--shrink --huge` (stopped after 1077 of 1250 chunks, resumed, hash matched). **Real power loss, much larger files (like 50 GB+), and exFAT/FAT32 on real drives have NOT been tested yet.**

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

### Huge single files (`--shrink --huge`, EXPERIMENTAL)

- **NTFS only:** checks `GetVolumeInformationW` for `NTFS` and `FILE_SUPPORTS_SPARSE_FILES`, and refuses early on non-NTFS volumes.
- **Stored entries only:** pre-verifies each Stored entry's CRC32 from the ZIP **before** creating the journal or punching any holes.
- Processes each Stored entry in **4 MiB chunks**: write chunk → flush & sync output → checkpoint `chunk_written` (with exact `crc_state` and `bytes_written`) → punch aligned 64 KiB-bounded hole behind the read position with `FSCTL_SET_ZERO_DATA` + sync → log `chunk_punched`.
- **Deflate entries are NOT hole-punched** — they keep the v0.3 whole-file path and show a clear message if space is insufficient.

### Crash recovery (`--resume <journal>`)

1. Resolves the ZIP path directly from the journal filename (stripping `.zipeater.journal`).
2. Shows the ZIP path, output folder, and remaining count, then asks you to type exact `YES`.
3. Never trusts the journal alone: checks that progress records form a gapless prefix of descending `header_offset` order, checks the real ZIP length, re-verifies every remaining Local File Header, and cleans up **only** ZipEater's own leftover `.tmp` files (never deleting the active partial file referenced by a chunk checkpoint).
4. Handles a crash between every step:
   - Incomplete journal + untouched ZIP → tells you it is safe to start over.
   - Partial huge file with extra uncheckpointed bytes → truncates back to checkpoint, restores exact `crc_state`, re-punches any safe aligned range, and continues.
   - Partial huge file missing → checks for a matching final file (size + CRC32) before giving up.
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
- Automatically deletes leftover `.tmp` files if regular extraction fails (in `--huge` mode, partial files are preserved for `--resume`)

## Desktop app (Windows GUI)

ZipEater **v0.5.0** includes a lightweight offline Tauri v2 desktop app (plain HTML/CSS/JS, calls the Rust library directly).

1. **Download:** Grab `ZipEater_0.5.0_x64-setup.exe` (installer) from the [GitHub Releases](https://github.com/NvxStrikes/ZipEater/releases) page.
2. **SmartScreen note:** Releases are not code-signed, so Windows may show *"Windows protected your PC"*. Only click **More info → Run anyway** if you downloaded the file directly from the official GitHub Releases page.
3. **How to use:**
   - **Keep ZIP** (default, Safe): extracts read-only without changing your ZIP.
   - **Shrink ZIP** (Experimental): shows a warning screen and requires checking the backup confirmation box before starting. Automatically detects unfinished `.zipeater.journal` files and opens the **Resume** screen.
   - **Stop safely:** pauses cleanly at the next safe checkpoint (never between finalizing a file and truncating the ZIP).
   - **About:** click the `About` link on the main screen (or the top `ZipEater` pill) for version info, GitHub link, license, and optional tip link.
4. **Honest note:** **Huge mode (`--shrink --huge`) has NOT been tested through the GUI yet** (only through the CLI and automated tests).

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

# Experimental huge single-file mode (NTFS only, hole punching for Stored entries only)
.\target\release\zipeater.exe --shrink --huge path\to\archive.zip path\to\output_folder

# Resume an interrupted --shrink or --shrink --huge run
.\target\release\zipeater.exe --resume path\to\archive.zip.zipeater.journal
```

Or run directly with Cargo:

```powershell
cargo run -- path\to\archive.zip path\to\output_folder
cargo run -- --shrink path\to\archive.zip path\to\output_folder
cargo run -- --shrink --huge path\to\archive.zip path\to\output_folder
cargo run -- --resume path\to\archive.zip.zipeater.journal
```

## Current limits (v0.4)

- **Windows only**
- **ZIP and ZIP64 only**, supporting only **Stored (0)** and **Deflate (8)**
- **No encrypted ZIPs** (neither traditional ZipCrypto nor AES)
- **`--shrink` and `--shrink --huge` are experimental** — keep a backup copy of important archives
- **`--shrink --huge` is NTFS only and supports hole punching for Stored entries only** (huge Deflate files are NOT supported because `flate2`/`miniz_oxide` do not support serializing decoder state to disk)
- **Not yet tested:** real power loss, much larger files (like 50 GB+), and exFAT/FAT32 on real drives
- **Single-file archives only** (multi-disk / split ZIPs are refused)
- **UTF-8 entry filenames only**

## Roadmap

- **v0.1 (done)** — Safe read-only extraction for ZIP/ZIP64 (Stored & Deflate), full pre-extraction validation, CRC32 & size verification, no-overwrite commit, tests including corrupted/malicious archives.
- **v0.2 (done, experimental)** — Opt-in `--shrink` mode with exclusive lock, full-run space simulation, `MOVEFILE_WRITE_THROUGH`, and append-only `serde_json` backup journal of the zip index.
- **v0.3 (done, experimental)** — Crash recovery with `--resume <journal>`, gapless prefix validation, local header verification, leftover `.tmp` cleanup, and half-written journal truncation.
- **v0.4 (done, experimental)** — Huge single-file mode (`--shrink --huge`) with NTFS sparse hole punching in 4 MiB chunks for Stored entries, CRC32 pre-verification, and resumable chunk checkpoints.
- **v0.5 (current, experimental)** — Offline Tauri v2 Windows desktop GUI (plain HTML/CSS/JS), progress reporting, cooperative safe Stop, automatic resume detection, plain-English errors, and About screen. *(Huge mode is not yet tested through the GUI.)*

## License

Free and open source under the [MIT License](LICENSE).  
Copyright (c) 2026 **NvxStrikes (NovaStrikes)**.

If ZipEater saved your disk space, you can [buy me a coffee](https://novastrikes.gumroad.com/coffee).
