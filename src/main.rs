//! Command-line entry point for ZipEater.
//!
//! Usage:
//!   zipeater <input.zip> <output_dir>
//!   zipeater --shrink <input.zip> <output_dir>
//!   zipeater --resume <journal>

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

fn prompt_yes() -> Result<bool, io::Error> {
    print!("Type YES (exact, uppercase) to continue: ");
    let _ = io::stdout().flush();
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(zipeater::shrink::is_confirmed(&input))
}

fn main() -> ExitCode {
    let mut args = env::args_os();
    let program = args
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "zipeater".to_string());

    let mut shrink_mode = false;
    let mut huge_mode = false;
    let mut resume_journal: Option<PathBuf> = None;
    let mut positionals: Vec<PathBuf> = Vec::new();

    while let Some(arg) = args.next() {
        if arg == "--shrink" {
            shrink_mode = true;
        } else if arg == "--huge" {
            huge_mode = true;
        } else if arg == "--resume" {
            let Some(jpath) = args.next() else {
                eprintln!("--resume requires a <journal> path.");
                eprintln!("Usage: {program} --resume <journal>");
                return ExitCode::from(2);
            };
            resume_journal = Some(PathBuf::from(jpath));
        } else if arg.to_string_lossy().starts_with('-') {
            eprintln!("Unknown flag: {}", arg.to_string_lossy());
            eprintln!("Usage: {program} [--shrink [--huge]] <input.zip> <output_dir>");
            eprintln!("       {program} --resume <journal>");
            return ExitCode::from(2);
        } else {
            positionals.push(PathBuf::from(arg));
        }
    }

    if huge_mode && !shrink_mode {
        eprintln!("Error: --huge requires --shrink.");
        return ExitCode::from(2);
    }

    if shrink_mode && resume_journal.is_some() {
        eprintln!("Error: --shrink and --resume cannot be used together.");
        return ExitCode::from(2);
    }

    if let Some(journal_path) = resume_journal {
        if !positionals.is_empty() {
            eprintln!("Usage: {program} --resume <journal>");
            return ExitCode::from(2);
        }

        let preview = match zipeater::inspect_resume(&journal_path) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("Error: {err}");
                return ExitCode::FAILURE;
            }
        };

        println!("RESUME: continuing interrupted --shrink run.");
        println!("  Journal    : {}", preview.journal_path.display());
        println!("  Source ZIP : {}", preview.zip_path.display());
        println!("  Output dir : {}", preview.output_dir.display());
        println!(
            "  Remaining  : {} of {} entry/entries",
            preview.remaining_entries, preview.total_entries
        );

        match prompt_yes() {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("Aborted: confirmation was not exact 'YES'. Nothing was changed.");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                eprintln!("Error reading confirmation: {err}");
                return ExitCode::FAILURE;
            }
        }

        match zipeater::resume_zip(&journal_path) {
            Ok(summary) => {
                println!(
                    "Resume done! Extracted {} file(s), created {} folder(s), wrote {} byte(s).",
                    summary.files_extracted, summary.dirs_created, summary.bytes_written
                );
                println!(
                    "ZIP size: {} byte(s). Journal: {}",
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
        if positionals.len() != 2 {
            eprintln!("Usage: {program} [--shrink] <input.zip> <output_dir>");
            eprintln!("       {program} --resume <journal>");
            return ExitCode::from(2);
        }

        let zip_path = positionals.remove(0);
        let output_dir = positionals.remove(0);

        if shrink_mode {
            println!("WARNING: --shrink will progressively truncate the source ZIP after each verified file.");
            println!("  Source ZIP : {}", zip_path.display());
            println!("  Output dir : {}", output_dir.display());
            println!("  A backup journal will be created next to the ZIP before modifying it.");

            match prompt_yes() {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!("Aborted: confirmation was not exact 'YES'. Source ZIP was not touched.");
                    return ExitCode::FAILURE;
                }
                Err(err) => {
                    eprintln!("Error reading confirmation: {err}");
                    return ExitCode::FAILURE;
                }
            }

            let shrink_result = if huge_mode {
            zipeater::shrink_zip_huge(&zip_path, &output_dir)
        } else {
            zipeater::shrink_zip(&zip_path, &output_dir)
        };
        match shrink_result {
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
}
