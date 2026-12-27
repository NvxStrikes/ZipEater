//! Command-line entry point for ZipEater.
//!
//! Usage:
//!   zipeater <input.zip> <output_dir>
//!   zipeater --shrink <input.zip> <output_dir>

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = env::args_os();
    let program = args
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "zipeater".to_string());

    let mut shrink_mode = false;
    let mut positionals: Vec<PathBuf> = Vec::new();

    for arg in args {
        if arg == "--shrink" {
            shrink_mode = true;
        } else if arg.to_string_lossy().starts_with('-') {
            eprintln!("Unknown flag: {}", arg.to_string_lossy());
            eprintln!("Usage: {program} [--shrink] <input.zip> <output_dir>");
            return ExitCode::from(2);
        } else {
            positionals.push(PathBuf::from(arg));
        }
    }

    if positionals.len() != 2 {
        eprintln!("Usage: {program} [--shrink] <input.zip> <output_dir>");
        return ExitCode::from(2);
    }

    let zip_path = positionals.remove(0);
    let output_dir = positionals.remove(0);

    if shrink_mode {
        println!("WARNING: --shrink will progressively truncate the source ZIP after each verified file.");
        println!("  Source ZIP : {}", zip_path.display());
        println!("  Output dir : {}", output_dir.display());
        println!("  A backup journal will be created next to the ZIP before modifying it.");
        print!("Type YES (exact, uppercase) to continue: ");
        let _ = io::stdout().flush();

        let mut input = String::new();
        if let Err(err) = io::stdin().read_line(&mut input) {
            eprintln!("Error reading confirmation: {err}");
            return ExitCode::FAILURE;
        }
        if !zipeater::shrink::is_confirmed(&input) {
            eprintln!("Aborted: confirmation was not exact 'YES'. Source ZIP was not touched.");
            return ExitCode::FAILURE;
        }

        match zipeater::shrink_zip(&zip_path, &output_dir) {
            Ok(summary) => {
                println!(
                    "Done! Extracted {} file(s), created {} folder(s), wrote {} byte(s).",
                    summary.files_extracted, summary.dirs_created, summary.bytes_written
                );
                println!(
                    "ZIP shrunk: {} -> {} byte(s). Journal: {}",
                    summary.original_zip_bytes,
                    summary.final_zip_bytes,
                    summary.journal_path.display()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Error: {err}");
                ExitCode::FAILURE
            }
        }
    } else {
        match zipeater::extract_zip(&zip_path, &output_dir) {
            Ok(summary) => {
                println!(
                    "Done! Extracted {} file(s), created {} folder(s), wrote {} byte(s).",
                    summary.files_extracted, summary.dirs_created, summary.bytes_written
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Error: {err}");
                ExitCode::FAILURE
            }
        }
    }
}
