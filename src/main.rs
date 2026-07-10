mod cli;
mod engine;
mod gui;

use clap::Parser;
use cli::CliArgs;
use engine::{
    analyze_duplicates, compute_blake3, compute_dhash, process_image, scan_paths, FileAsset,
    ProcessConfig,
};
use gui::ImageManagerApp;
use rayon::prelude::*;
use std::path::PathBuf;

fn main() {
    // Parse CLI arguments
    let args = CliArgs::parse();

    // Handle registration commands
    if args.register {
        #[cfg(target_os = "windows")]
        {
            match register_context_menu() {
                Ok(_) => println!("Successfully registered Windows Explorer context menu!"),
                Err(e) => eprintln!("Error: {}", e),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            println!("Registration is only supported on Windows.");
        }
        return;
    }

    if args.unregister {
        #[cfg(target_os = "windows")]
        {
            match unregister_context_menu() {
                Ok(_) => println!("Successfully removed Windows Explorer context menu!"),
                Err(e) => eprintln!("Error: {}", e),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            println!("Unregistration is only supported on Windows.");
        }
        return;
    }

    if args.is_empty() {
        // Run in GUI mode
        let native_options = eframe::NativeOptions {
            viewport: eframe::egui::ViewportBuilder::default()
                .with_title("⚡ Image Manager")
                .with_inner_size([1100.0, 700.0]),
            ..Default::default()
        };

        if let Err(e) = eframe::run_native(
            "Image Manager",
            native_options,
            Box::new(|cc| Ok(Box::new(ImageManagerApp::new(cc)))),
        ) {
            eprintln!("Failed to launch GUI: {}", e);
        }
    } else {
        // Run in pure CLI mode
        println!("⚡ Image Manager - CLI Engine");

        // Clamping thread pool size if memory limit is set
        if let Some(limit_mb) = args.memory_limit {
            let threads = std::cmp::max(1, limit_mb / 100) as usize;
            let threads = std::cmp::min(threads, num_cpus::get());
            println!(
                "Configuring Rayon thread pool to {} threads (RAM cap {} MB)",
                threads, limit_mb
            );
            let _ = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build_global();
        }

        // 1. Duplicate Finder Engine
        if args.find_duplicates {
            println!("Scanning inputs for duplicates: {:?}", args.input);
            let paths = scan_paths(
                &args.input,
                args.format_filter.as_deref(),
                args.regex.as_deref(),
            );

            if paths.is_empty() {
                println!("No matching images found for duplicate detection.");
                return;
            }

            println!("Found {} candidate image files. Analysing hashes...", paths.len());

            let assets: Vec<FileAsset> = paths
                .into_par_iter()
                .filter_map(|p| {
                    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    let ext = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_lowercase();
                    let dims = image::image_dimensions(&p).ok();
                    let bh = compute_blake3(&p).ok();
                    let dh = if let Ok(img) = image::open(&p) {
                        Some(compute_dhash(&img))
                    } else {
                        None
                    };

                    Some(FileAsset {
                        path: p,
                        size_bytes: size,
                        dimensions: dims,
                        format: ext,
                        status: "Pending".to_string(),
                        blake3_hash: bh,
                        dhash: dh,
                    })
                })
                .collect();

            let groups = analyze_duplicates(&assets, false);
            println!("\n=== Duplicate Detection Results ===");
            if groups.is_empty() {
                println!("No exact or perceptual duplicates found.");
            } else {
                for (g_idx, group) in groups.iter().enumerate() {
                    println!("\nDuplicate Group #{} (similarity threshold):", g_idx + 1);
                    for f in &group.files {
                        let kb = f.size_bytes as f64 / 1024.0;
                        let dims = f
                            .dimensions
                            .map(|(w, h)| format!("{}x{}", w, h))
                            .unwrap_or_else(|| "unknown".to_string());
                        println!(
                            "  - [{}] Size: {:.2} KB | Resolution: {} | Path: {}",
                            f.format,
                            kb,
                            dims,
                            f.path.to_string_lossy()
                        );
                    }
                }
            }
            return;
        }

        // 2. Standard Batch processing Mutation
        let paths = scan_paths(
            &args.input,
            args.format_filter.as_deref(),
            args.regex.as_deref(),
        );

        if paths.is_empty() {
            println!("No matching image files found to process.");
            return;
        }

        println!("Processing {} image assets in parallel...", paths.len());

        let out_dir = args.output.as_ref().map(PathBuf::from);

        let config = ProcessConfig {
            output_dir: out_dir,
            convert_format: args.convert.clone(),
            compress_level: args.compress,
            resize_mode: args.resize.clone(),
            crop_coords: args.crop.clone(),
            skip_compressed: args.skip_compressed,
            keep_original: args.keep_original,
            format_filter: None,
            regex_pattern: None,
            suffix: args.suffix.clone(),
            retain_metadata: true,
        };

        let results: Vec<(PathBuf, Result<PathBuf, String>)> = paths
            .into_par_iter()
            .map(|p| {
                let res = process_image(&p, &config);
                (p, res)
            })
            .collect();

        let mut success = 0;
        let mut fail = 0;
        for (p, res) in results {
            match res {
                Ok(out) => {
                    println!(
                        "Processed: {} -> {}",
                        p.to_string_lossy(),
                        out.to_string_lossy()
                    );
                    success += 1;
                }
                Err(e) => {
                    eprintln!("Error processing {}: {}", p.to_string_lossy(), e);
                    fail += 1;
                }
            }
        }

        println!(
            "\nBatch Processing Finished: {} succeeded, {} failed.",
            success, fail
        );
    }
}

#[cfg(target_os = "windows")]
pub fn register_context_menu() -> Result<(), String> {
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Failed to get executable path: {}", e))?;
    let exe_str = exe_path.to_string_lossy();

    // 1. Register for images under SystemFileAssociations
    run_reg_command(&[
        "add",
        "HKCU\\Software\\Classes\\SystemFileAssociations\\image\\shell\\ImgManager",
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        "Optimize Image",
        "/f",
    ])?;

    let cmd_val = format!("\"{}\" --input \"%1\"", exe_str);
    run_reg_command(&[
        "add",
        "HKCU\\Software\\Classes\\SystemFileAssociations\\image\\shell\\ImgManager\\command",
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &cmd_val,
        "/f",
    ])?;

    // 2. Register for directories
    run_reg_command(&[
        "add",
        "HKCU\\Software\\Classes\\Directory\\shell\\ImgManager",
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        "Optimize Folder",
        "/f",
    ])?;

    run_reg_command(&[
        "add",
        "HKCU\\Software\\Classes\\Directory\\shell\\ImgManager\\command",
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &cmd_val,
        "/f",
    ])?;

    Ok(())
}

#[cfg(target_os = "windows")]
pub fn unregister_context_menu() -> Result<(), String> {
    let _ = run_reg_command(&[
        "delete",
        "HKCU\\Software\\Classes\\SystemFileAssociations\\image\\shell\\ImgManager",
        "/f",
    ]);
    let _ = run_reg_command(&[
        "delete",
        "HKCU\\Software\\Classes\\Directory\\shell\\ImgManager",
        "/f",
    ]);
    Ok(())
}

#[cfg(target_os = "windows")]
fn run_reg_command(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("reg")
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run reg: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&output.stderr);
        Err(format!("reg command failed: {}", err))
    }
}
