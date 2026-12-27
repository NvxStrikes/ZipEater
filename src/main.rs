//! Command-line entry point for the v0.1 ZIP extractor.
//!
//! Usage:
//!   zipeater <input.zip> <output_dir>

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = env::args_os();
    let program = args
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "zipeater".to_string());

    let (Some(zip_arg), Some(out_arg), None) = (args.next(), args.next(), args.next()) else {
        eprintln!("Usage: {program} <input.zip> <output_dir>");
        return ExitCode::from(2);
    };

    let zip_path = PathBuf::from(zip_arg);
    let output_dir = PathBuf::from(out_arg);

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
