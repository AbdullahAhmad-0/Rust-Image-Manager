use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use eframe::egui;
use rayon::prelude::*;

use crate::engine::{
    analyze_duplicates, compute_blake3, compute_dhash, process_image,
    DuplicateGroup, FileAsset, ProcessConfig,
};

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Queue,
    FinderHub,
}

pub struct ImageManagerApp {
    // Ingestion
    path_input: String,

    // Assets Queue
    assets: Arc<Mutex<Vec<FileAsset>>>,
    selected_indices: HashSet<usize>,
    last_clicked_index: Option<usize>,

    // Mutation settings
    convert_format: String,
    compress_level: u32,
    resize_mode: String,
    crop_coords: String,
    suffix: String,
    skip_compressed: bool,
    keep_original: bool,
    retain_metadata: bool,
    memory_limit_mb: u32,

    // Background operations
    is_scanning: bool,
    is_processing: bool,
    is_finding_duplicates: bool,

    progress_current: usize,
    progress_total: usize,
    status_message: String,

    // Channels for communicating with background threads
    scan_rx: Option<Receiver<Vec<FileAsset>>>,
    progress_rx: Option<Receiver<(usize, String, Option<PathBuf>)>>,
    dup_rx: Option<Receiver<Vec<DuplicateGroup>>>,

    // Finder Hub
    active_tab: Tab,
    finder_min_size_kb: f64,
    finder_max_size_kb: f64,
    finder_format_filter: String,
    finder_groups: Vec<DuplicateGroup>,
    finder_checked_paths: HashSet<PathBuf>,

    // Async thumbnail loader channels and cache
    thumb_req_tx: Sender<PathBuf>,
    thumb_res_rx: Receiver<(PathBuf, egui::ColorImage)>,
    requested_thumbs: HashSet<PathBuf>,
    thumbnails: std::collections::HashMap<PathBuf, egui::TextureHandle>,
}

impl ImageManagerApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        // Apply styling
        configure_styles(&_cc.egui_ctx);

        let (req_tx, req_rx) = channel::<PathBuf>();
        let (res_tx, res_rx) = channel::<(PathBuf, egui::ColorImage)>();

        thread::spawn(move || {
            while let Ok(path) = req_rx.recv() {
                if let Ok(img) = image::open(&path) {
                    let thumb = img.thumbnail(48, 48);
                    let size = [thumb.width() as usize, thumb.height() as usize];
                    let pixels = thumb.to_rgba8();
                    let color_image = egui::ColorImage::from_rgba_unmultiplied(
                        size,
                        pixels.as_flat_samples().as_slice(),
                    );
                    let _ = res_tx.send((path, color_image));
                }
            }
        });

        Self {
            path_input: String::new(),
            assets: Arc::new(Mutex::new(Vec::new())),
            selected_indices: HashSet::new(),
            last_clicked_index: None,
            convert_format: "Original".to_string(),
            compress_level: 85,
            resize_mode: "1x".to_string(),
            crop_coords: String::new(),
            suffix: "_optimized".to_string(),
            skip_compressed: false,
            keep_original: false,
            retain_metadata: true,
            memory_limit_mb: 512,
            is_scanning: false,
            is_processing: false,
            is_finding_duplicates: false,
            progress_current: 0,
            progress_total: 0,
            status_message: "Ready".to_string(),
            scan_rx: None,
            progress_rx: None,
            dup_rx: None,
            active_tab: Tab::Queue,
            finder_min_size_kb: 0.0,
            finder_max_size_kb: 102400.0, // 100MB default max
            finder_format_filter: "All".to_string(),
            finder_groups: Vec::new(),
            finder_checked_paths: HashSet::new(),
            thumb_req_tx: req_tx,
            thumb_res_rx: res_rx,
            requested_thumbs: HashSet::new(),
            thumbnails: std::collections::HashMap::new(),
        }
    }

    /// Trigger scanning folder/files in background
    fn start_ingestion(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.is_scanning = true;
        self.status_message = "Scanning files recursively...".to_string();

        let (tx, rx) = channel();
        self.scan_rx = Some(rx);

        let assets_clone = self.assets.clone();
        thread::spawn(move || {
            let mut new_assets = Vec::new();
            for p in paths {
                let inputs = vec![p.to_string_lossy().to_string()];
                let scanned = crate::engine::scan_paths(&inputs, None, None);
                for file_path in scanned {
                    let size = std::fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
                    let ext = file_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_lowercase();

                    // Fast check for dimensions without full read
                    let dims = image::image_dimensions(&file_path).ok();

                    new_assets.push(FileAsset {
                        path: file_path,
                        size_bytes: size,
                        dimensions: dims,
                        format: ext,
                        status: "Pending".to_string(),
                        blake3_hash: None,
                        dhash: None,
                    });
                }
            }

            // Append to existing assets
            let mut guard = assets_clone.lock().unwrap();
            // Prevent duplicates in queue by checking paths
            let existing_paths: HashSet<PathBuf> = guard.iter().map(|a| a.path.clone()).collect();
            for item in new_assets {
                if !existing_paths.contains(&item.path) {
                    guard.push(item);
                }
            }
            let _ = tx.send(guard.clone());
        });
    }

    /// Start processing queue in background
    fn start_processing(&mut self, targets: Vec<usize>) {
        if targets.is_empty() || self.is_processing {
            return;
        }

        self.is_processing = true;
        self.progress_current = 0;
        self.progress_total = targets.len();
        self.status_message = format!("Processing {} images...", targets.len());

        let (tx, rx) = channel();
        self.progress_rx = Some(rx);

        let assets_lock = self.assets.clone();
        let limit_mb = self.memory_limit_mb;

        // Build ProcessConfig
        let fmt = if self.convert_format == "Original" {
            None
        } else {
            Some(self.convert_format.to_lowercase())
        };
        let crop = if self.crop_coords.trim().is_empty() {
            None
        } else {
            Some(self.crop_coords.clone())
        };
        let suffix = if self.suffix.trim().is_empty() {
            None
        } else {
            Some(self.suffix.clone())
        };

        let config = ProcessConfig {
            output_dir: None, // saves in place/same folder
            convert_format: fmt,
            compress_level: Some(self.compress_level),
            resize_mode: Some(self.resize_mode.clone()),
            crop_coords: crop,
            skip_compressed: self.skip_compressed,
            keep_original: self.keep_original,
            format_filter: None,
            regex_pattern: None,
            suffix,
            retain_metadata: self.retain_metadata,
        };

        thread::spawn(move || {
            // Memory limit logic: configure global pool if needed
            let threads = std::cmp::max(1, limit_mb / 100) as usize;
            let threads = std::cmp::min(threads, num_cpus::get());
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();

            let tx_arc = Arc::new(Mutex::new(tx));

            pool.install(|| {
                targets.into_par_iter().for_each(|idx| {
                    let asset = {
                        let guard = assets_lock.lock().unwrap();
                        guard[idx].clone()
                    };

                    let res = process_image(&asset.path, &config);
                    let mut updated_status = "Completed".to_string();
                    let mut output_path = None;

                    match res {
                        Ok(p) => {
                            output_path = Some(p);
                        }
                        Err(e) => {
                            updated_status = format!("Error: {}", e);
                        }
                    }

                    // Update asset details
                    {
                        let mut guard = assets_lock.lock().unwrap();
                        guard[idx].status = updated_status.clone();
                    }

                    let tx_guard = tx_arc.lock().unwrap();
                    let _ = tx_guard.send((idx, updated_status, output_path));
                });
            });
        });
    }

    /// Trigger duplicate scan
    fn start_duplicate_scan(&mut self) {
        if self.is_finding_duplicates {
            return;
        }

        self.is_finding_duplicates = true;
        self.status_message = "Scanning for exact and perceptual duplicates...".to_string();

        let (tx, rx) = channel();
        self.dup_rx = Some(rx);

        let assets_lock = self.assets.clone();
        let limit_mb = self.memory_limit_mb;
        let min_size = self.finder_min_size_kb * 1024.0;
        let max_size = self.finder_max_size_kb * 1024.0;
        let fmt_filter = self.finder_format_filter.clone();

        thread::spawn(move || {
            let mut assets_list = {
                let guard = assets_lock.lock().unwrap();
                guard.clone()
            };

            // Clamp threads according to memory limit
            let threads = std::cmp::max(1, limit_mb / 100) as usize;
            let threads = std::cmp::min(threads, num_cpus::get());
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();

            // Perform cryptographic & perceptual hashing in parallel
            pool.install(|| {
                assets_list.par_iter_mut().for_each(|asset| {
                    // Fast size filter check
                    if (asset.size_bytes as f64) < min_size || (asset.size_bytes as f64) > max_size {
                        return;
                    }
                    if fmt_filter != "All" && asset.format != fmt_filter.to_lowercase() {
                        return;
                    }

                    // Blake3 cryptographic hash
                    if asset.blake3_hash.is_none() {
                        asset.blake3_hash = compute_blake3(&asset.path).ok();
                    }

                    // Perceptual dHash
                    if asset.dhash.is_none() {
                        if let Ok(img) = image::open(&asset.path) {
                            asset.dhash = Some(compute_dhash(&img));
                        }
                    }
                });
            });

            // Update in the central list
            {
                let mut guard = assets_lock.lock().unwrap();
                for asset in &assets_list {
                    if let Some(idx) = guard.iter().position(|a| a.path == asset.path) {
                        guard[idx].blake3_hash = asset.blake3_hash.clone();
                        guard[idx].dhash = asset.dhash;
                    }
                }
            }

            // Filter assets by current criteria and find duplicates
            let filtered_assets: Vec<FileAsset> = assets_list
                .into_iter()
                .filter(|a| {
                    let s = a.size_bytes as f64;
                    let matches_size = s >= min_size && s <= max_size;
                    let matches_fmt = fmt_filter == "All" || a.format == fmt_filter.to_lowercase();
                    matches_size && matches_fmt
                })
                .collect();

            // Find both exact and perceptual duplicates
            let groups = analyze_duplicates(&filtered_assets, false);
            let _ = tx.send(groups);
        });
    }
}

impl eframe::App for ImageManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drain loaded thumbnails
        while let Ok((path, color_img)) = self.thumb_res_rx.try_recv() {
            let name = path.to_string_lossy().to_string();
            let texture = ctx.load_texture(name, color_img, Default::default());
            self.thumbnails.insert(path, texture);
        }

        // Receive dropped files
        ctx.input(|i| {
            if !i.raw.dropped_files.is_empty() {
                let paths: Vec<PathBuf> = i
                    .raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect();
                self.start_ingestion(paths);
            }
        });

        // Drain background channel receivers
        if let Some(ref rx) = self.scan_rx {
            if let Ok(updated_assets) = rx.try_recv() {
                self.is_scanning = false;
                self.status_message = format!("Ingested {} assets.", updated_assets.len());
                self.scan_rx = None;
            }
        }

        if let Some(ref rx) = self.progress_rx {
            while let Ok((_idx, _status, _out_path)) = rx.try_recv() {
                self.progress_current += 1;
                self.status_message = format!(
                    "Processed {} / {} images.",
                    self.progress_current, self.progress_total
                );
                if self.progress_current >= self.progress_total {
                    self.is_processing = false;
                    self.status_message = "Batch processing finished successfully!".to_string();
                    self.progress_rx = None;
                    break;
                }
            }
            ctx.request_repaint(); // smooth progression bar animation
        }

        if let Some(ref rx) = self.dup_rx {
            if let Ok(groups) = rx.try_recv() {
                self.is_finding_duplicates = false;
                self.finder_groups = groups;
                self.status_message = format!("Discovered {} duplicate groups.", self.finder_groups.len());
                self.dup_rx = None;
            }
        }

        // GUI Panels Layout
        egui::TopBottomPanel::top("header_panel").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.heading("⚡ Image Manager");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("Assets Loaded: {}", self.assets.lock().unwrap().len()));
                });
            });
            ui.add_space(8.0);
        });

        egui::TopBottomPanel::bottom("footer_panel").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(format!("System State: {}", self.status_message));
                if self.is_processing {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let pct = self.progress_current as f32 / self.progress_total as f32;
                        ui.add(egui::ProgressBar::new(pct).text(format!("{}%", (pct * 100.0) as u32)));
                    });
                }
            });
            ui.add_space(4.0);
        });

        // Left sidebar for Mutation Parameters & Ingestion Controls
        egui::SidePanel::left("control_panel").width_range(280.0..=350.0).show(ctx, |ui| {
            ui.add_space(10.0);
            ui.heading("Ingestion");
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.path_input).hint_text("Enter directory or file path"));
                if ui.button("➕ Ingest").clicked() {
                    let path = PathBuf::from(self.path_input.trim());
                    if path.exists() {
                        self.start_ingestion(vec![path]);
                        self.path_input.clear();
                    } else {
                        self.status_message = "Error: Input path does not exist.".to_string();
                    }
                }
            });

            ui.horizontal(|ui| {
                if ui.button("📁 Pick Files").clicked() {
                    if let Some(files) = rfd::FileDialog::new()
                        .add_filter("Images", &["jpg", "jpeg", "png", "webp", "avif", "bmp", "gif", "tiff", "tga"])
                        .pick_files()
                    {
                        self.start_ingestion(files);
                    }
                }
                if ui.button("📁 Pick Folder").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.start_ingestion(vec![folder]);
                    }
                }
            });

            ui.add_space(16.0);
            ui.separator();
            ui.add_space(10.0);

            ui.heading("Settings & Transformations");
            ui.add_space(8.0);

            // Convert Format Selection
            ui.label("Convert Format:");
            egui::ComboBox::from_id_source("convert_combobox")
                .selected_text(&self.convert_format)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.convert_format, "Original".to_string(), "Original");
                    ui.selectable_value(&mut self.convert_format, "JPG".to_string(), "JPG");
                    ui.selectable_value(&mut self.convert_format, "PNG".to_string(), "PNG");
                    ui.selectable_value(&mut self.convert_format, "WebP".to_string(), "WebP");
                    ui.selectable_value(&mut self.convert_format, "AVIF".to_string(), "AVIF");
                });

            ui.add_space(6.0);

            // Quality level
            ui.label("Compression Quality (1-100):");
            ui.add(egui::Slider::new(&mut self.compress_level, 1..=100));

            ui.add_space(6.0);

            // Resize mode
            ui.label("Resize Mode (e.g. 0.5x, 800:600, 800:600!):");
            ui.add(egui::TextEdit::singleline(&mut self.resize_mode));

            ui.add_space(6.0);

            // Crop
            ui.label("Crop Bounding Box (x,y,w,h):");
            ui.add(egui::TextEdit::singleline(&mut self.crop_coords).hint_text("e.g. 10,10,400,400"));

            ui.add_space(6.0);

            // Suffix
            ui.label("Edited Filename Suffix:");
            ui.add(egui::TextEdit::singleline(&mut self.suffix));

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);

            // Advanced Toggles
            ui.heading("System Configuration");
            ui.add_space(6.0);
            ui.checkbox(&mut self.skip_compressed, "Skip if Output Exists");
            ui.checkbox(&mut self.keep_original, "Keep Original (backup to .bak)");
            ui.checkbox(&mut self.retain_metadata, "Retain JPEG EXIF Metadata");

            ui.add_space(6.0);
            ui.label("Memory limit cap (MB):");
            ui.add(egui::Slider::new(&mut self.memory_limit_mb, 128..=8192).step_by(128.0));

            #[cfg(target_os = "windows")]
            {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);
                ui.heading("Explorer Integration");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("➕ Register Context Menu").clicked() {
                        match crate::register_context_menu() {
                            Ok(_) => self.status_message = "Windows Explorer right-click menu registered successfully!".to_string(),
                            Err(e) => self.status_message = format!("Registration error: {}", e),
                        }
                    }
                    if ui.button("➖ Remove Context Menu").clicked() {
                        match crate::unregister_context_menu() {
                            Ok(_) => self.status_message = "Windows Explorer right-click menu removed successfully!".to_string(),
                            Err(e) => self.status_message = format!("Removal error: {}", e),
                        }
                    }
                });
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(10.0);
            ui.heading("About Developer");
            ui.add_space(4.0);
            ui.vertical_centered(|ui| {
                ui.strong("Developer: Abdullah Ahmad");
                ui.weak("GitHub:");
                ui.hyperlink_to("github.com/AbdullahAhmad-0", "https://github.com/AbdullahAhmad-0");
            });
        });

        // Main Center Area
        egui::CentralPanel::default().show(ctx, |ui| {
            // Tabs Bar
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.active_tab, Tab::Queue, "📋 Queue Manager");
                ui.selectable_value(&mut self.active_tab, Tab::FinderHub, "🔍 Finder Hub & Duplicates");
            });
            ui.add_space(10.0);

            match self.active_tab {
                Tab::Queue => {
                    // Queue options
                    ui.horizontal(|ui| {
                        if ui.button("Select All").clicked() {
                            let len = self.assets.lock().unwrap().len();
                            self.selected_indices = (0..len).collect();
                        }
                        if ui.button("Deselect All").clicked() {
                            self.selected_indices.clear();
                        }
                        if ui.button("❌ Clear Queue").clicked() {
                            self.assets.lock().unwrap().clear();
                            self.selected_indices.clear();
                            self.last_clicked_index = None;
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let btn_label = if self.selected_indices.is_empty() {
                                "Process All Assets"
                            } else {
                                "Process Selected Assets"
                            };

                            let clicked = ui.add_enabled(!self.is_processing, egui::Button::new(btn_label)).clicked();
                            if clicked {
                                let targets = if self.selected_indices.is_empty() {
                                    (0..self.assets.lock().unwrap().len()).collect()
                                } else {
                                    self.selected_indices.iter().copied().collect()
                                };
                                self.start_processing(targets);
                            }
                        });
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // List table
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        let assets_guard = self.assets.lock().unwrap();
                        if assets_guard.is_empty() {
                            ui.vertical_centered(|ui| {
                                ui.add_space(100.0);
                                ui.label("Drag and drop images/folders here, or pick files/folders on the left panel.");
                            });
                        } else {
                            egui::Grid::new("assets_grid")
                                .num_columns(6)
                                .spacing([20.0, 10.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    // Headers
                                    ui.strong("Preview");
                                    ui.strong("Filename");
                                    ui.strong("Resolution");
                                    ui.strong("Size");
                                    ui.strong("Format");
                                    ui.strong("Status");
                                    ui.end_row();

                                    for (idx, asset) in assets_guard.iter().enumerate() {
                                        // 1. Preview Column
                                        if let Some(texture) = self.thumbnails.get(&asset.path) {
                                            ui.add(egui::Image::new(texture).max_width(32.0).max_height(32.0));
                                        } else {
                                            ui.allocate_space(egui::vec2(32.0, 32.0));
                                            if !self.requested_thumbs.contains(&asset.path) {
                                                self.requested_thumbs.insert(asset.path.clone());
                                                let _ = self.thumb_req_tx.send(asset.path.clone());
                                            }
                                        }

                                        let filename = asset.path.file_name().and_then(|n| n.to_str()).unwrap_or("unknown");
                                        let is_selected = self.selected_indices.contains(&idx);

                                        let mut label_text = egui::RichText::new(filename);
                                        if is_selected {
                                            label_text = label_text.color(egui::Color32::from_rgb(124, 77, 255)).strong();
                                        }

                                        let label = ui.add(egui::Label::new(label_text).sense(egui::Sense::click()));
                                        
                                        // Shift + Ctrl clicking multi select mechanism
                                        if label.clicked() {
                                            let is_ctrl = ui.input(|i| i.modifiers.command);
                                            let is_shift = ui.input(|i| i.modifiers.shift);

                                            if is_ctrl {
                                                if self.selected_indices.contains(&idx) {
                                                    self.selected_indices.remove(&idx);
                                                } else {
                                                    self.selected_indices.insert(idx);
                                                }
                                                self.last_clicked_index = Some(idx);
                                            } else if is_shift {
                                                if let Some(start) = self.last_clicked_index {
                                                    let low = std::cmp::min(start, idx);
                                                    let high = std::cmp::max(start, idx);
                                                    for i in low..=high {
                                                        self.selected_indices.insert(i);
                                                    }
                                                } else {
                                                    self.selected_indices.insert(idx);
                                                    self.last_clicked_index = Some(idx);
                                                }
                                            } else {
                                                self.selected_indices.clear();
                                                self.selected_indices.insert(idx);
                                                self.last_clicked_index = Some(idx);
                                            }
                                        }

                                        let dims_str = match asset.dimensions {
                                            Some((w, h)) => format!("{}x{}", w, h),
                                            None => "unknown".to_string(),
                                        };
                                        ui.label(dims_str);

                                        let kb = asset.size_bytes as f64 / 1024.0;
                                        let size_str = if kb > 1024.0 {
                                            format!("{:.2} MB", kb / 1024.0)
                                        } else {
                                            format!("{:.1} KB", kb)
                                        };
                                        ui.label(size_str);

                                        ui.label(&asset.format);
                                        
                                        let status_color = match asset.status.as_str() {
                                            "Completed" => egui::Color32::from_rgb(0, 200, 83),
                                            s if s.starts_with("Error") => egui::Color32::from_rgb(213, 0, 0),
                                            _ => egui::Color32::GRAY,
                                        };
                                        ui.add(egui::Label::new(
                                            egui::RichText::new(&asset.status).color(status_color)
                                        ));

                                        ui.end_row();
                                    }
                                });
                        }
                    });
                }

                Tab::FinderHub => {
                    ui.heading("The Finder Hub");
                    ui.label("Search and clean duplicates based on file size, type, or visual matching rules.");
                    ui.add_space(8.0);

                    // Filters
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label("Size filtering (KB):");
                            ui.add(egui::DragValue::new(&mut self.finder_min_size_kb).prefix("Min: "));
                            ui.add(egui::DragValue::new(&mut self.finder_max_size_kb).prefix("Max: "));

                            ui.label("Format filter:");
                            egui::ComboBox::from_id_source("finder_format_combobox")
                                .selected_text(&self.finder_format_filter)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.finder_format_filter, "All".to_string(), "All");
                                    ui.selectable_value(&mut self.finder_format_filter, "PNG".to_string(), "PNG");
                                    ui.selectable_value(&mut self.finder_format_filter, "JPG".to_string(), "JPG");
                                    ui.selectable_value(&mut self.finder_format_filter, "WebP".to_string(), "WebP");
                                    ui.selectable_value(&mut self.finder_format_filter, "AVIF".to_string(), "AVIF");
                                });
                        });

                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            let clicked = ui.add_enabled(!self.is_finding_duplicates, egui::Button::new("🔍 Scan for Duplicates")).clicked();
                            if clicked {
                                self.start_duplicate_scan();
                            }

                            if !self.finder_groups.is_empty() {
                                // Smart automated rules buttons
                                if ui.button("⚖️ Auto Keep Smallest Size").clicked() {
                                    self.apply_smart_rule_smallest_size();
                                }
                                if ui.button("⚖️ Auto Keep Largest Resolution").clicked() {
                                    self.apply_smart_rule_largest_resolution();
                                }
                                if ui.button("Select All Discovered").clicked() {
                                    for group in &self.finder_groups {
                                        for f in &group.files {
                                            self.finder_checked_paths.insert(f.path.clone());
                                        }
                                    }
                                }
                                if ui.button("Deselect All").clicked() {
                                    self.finder_checked_paths.clear();
                                }

                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let del_btn = ui.add(
                                        egui::Button::new("🗑️ Remove Selected")
                                            .fill(egui::Color32::from_rgb(213, 0, 0))
                                    );
                                    if del_btn.clicked() {
                                        self.remove_checked_files();
                                    }
                                });
                            }
                        });
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Duplicate results view
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        if self.finder_groups.is_empty() {
                            ui.vertical_centered(|ui| {
                                ui.add_space(80.0);
                                ui.label("No duplicates scanned or discovered yet. Select criteria and click 'Scan for Duplicates'.");
                            });
                        } else {
                            for (g_idx, group) in self.finder_groups.iter().enumerate() {
                                ui.group(|ui| {
                                    ui.strong(format!("Duplicate Group #{} (Similarity <= 10 dHash)", g_idx + 1));
                                    ui.add_space(4.0);

                                    for f in &group.files {
                                        ui.horizontal(|ui| {
                                            let mut is_checked = self.finder_checked_paths.contains(&f.path);
                                            if ui.checkbox(&mut is_checked, "").changed() {
                                                if is_checked {
                                                    self.finder_checked_paths.insert(f.path.clone());
                                                } else {
                                                    self.finder_checked_paths.remove(&f.path);
                                                }
                                            }

                                            // Render duplicate thumbnail preview
                                            if let Some(texture) = self.thumbnails.get(&f.path) {
                                                ui.add(egui::Image::new(texture).max_width(24.0).max_height(24.0));
                                            } else {
                                                ui.allocate_space(egui::vec2(24.0, 24.0));
                                                if !self.requested_thumbs.contains(&f.path) {
                                                    self.requested_thumbs.insert(f.path.clone());
                                                    let _ = self.thumb_req_tx.send(f.path.clone());
                                                }
                                            }

                                            let name = f.path.file_name().and_then(|n| n.to_str()).unwrap_or("unknown");
                                            ui.label(name);

                                            let kb = f.size_bytes as f64 / 1024.0;
                                            ui.weak(format!("({:.1} KB)", kb));

                                            if let Some((w, h)) = f.dimensions {
                                                ui.weak(format!("{}x{}", w, h));
                                            }

                                            ui.weak(f.path.to_string_lossy().as_ref());
                                        });
                                    }
                                });
                                ui.add_space(6.0);
                            }
                        }
                    });
                }
            }
        });
    }
}

/// Configure the visual look to make the dashboard premium dark mode
fn configure_styles(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = egui::Color32::from_rgb(18, 18, 18);
    visuals.window_fill = egui::Color32::from_rgb(26, 26, 26);
    visuals.override_text_color = Some(egui::Color32::from_rgb(240, 240, 240));

    // Custom inactive widgets
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(32, 32, 32);
    visuals.widgets.inactive.rounding = egui::Rounding::same(6.0);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(180, 180, 180));

    // Hovered widgets
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(46, 46, 46);
    visuals.widgets.hovered.rounding = egui::Rounding::same(6.0);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5, egui::Color32::from_rgb(124, 77, 255)); // Violet Accent

    // Active widgets
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(124, 77, 255);
    visuals.widgets.active.rounding = egui::Rounding::same(6.0);

    // Accent selection coloring
    visuals.selection.bg_fill = egui::Color32::from_rgb(124, 77, 255);

    ctx.set_visuals(visuals);
}

// Automated smart rules and cleaning implementation
impl ImageManagerApp {
    fn apply_smart_rule_smallest_size(&mut self) {
        self.finder_checked_paths.clear();
        for group in &self.finder_groups {
            // Find smallest size file
            if let Some(smallest) = group.files.iter().min_by_key(|f| f.size_bytes) {
                for f in &group.files {
                    if f.path != smallest.path {
                        self.finder_checked_paths.insert(f.path.clone());
                    }
                }
            }
        }
        self.status_message = "Auto-checked larger files in duplicate groups.".to_string();
    }

    fn apply_smart_rule_largest_resolution(&mut self) {
        self.finder_checked_paths.clear();
        for group in &self.finder_groups {
            // Find file with largest resolution (w * h)
            let largest = group.files.iter().max_by_key(|f| {
                if let Some((w, h)) = f.dimensions {
                    w * h
                } else {
                    0
                }
            });

            if let Some(target) = largest {
                for f in &group.files {
                    if f.path != target.path {
                        self.finder_checked_paths.insert(f.path.clone());
                    }
                }
            }
        }
        self.status_message = "Auto-checked lower-resolution clones for deletion.".to_string();
    }

    fn remove_checked_files(&mut self) {
        let mut deleted_count = 0;
        let paths_to_delete: Vec<PathBuf> = self.finder_checked_paths.iter().cloned().collect();

        for path in &paths_to_delete {
            if std::fs::remove_file(path).is_ok() {
                deleted_count += 1;
            }
        }

        // Remove from assets list
        {
            let mut guard = self.assets.lock().unwrap();
            guard.retain(|a| !paths_to_delete.contains(&a.path));
        }

        self.finder_checked_paths.clear();
        self.finder_groups.clear();
        self.status_message = format!("Successfully deleted {} files.", deleted_count);
    }
}
