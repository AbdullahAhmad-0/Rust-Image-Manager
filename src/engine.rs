use std::path::{Path, PathBuf};
use std::fs;
use std::io::{self, Read};
use image::{DynamicImage, GenericImageView, ImageFormat, imageops::FilterType};
use regex::Regex;
use walkdir::WalkDir;

#[derive(Clone, Debug)]
pub struct ProcessConfig {
    pub output_dir: Option<PathBuf>,
    pub convert_format: Option<String>,
    pub compress_level: Option<u32>, // quality 1-100 or compression 1-10
    pub resize_mode: Option<String>, // "0.5x", "800:600", "800:600!"
    pub crop_coords: Option<String>, // "x,y,w,h"
    pub skip_compressed: bool,
    pub keep_original: bool,
    #[allow(dead_code)]
    pub format_filter: Option<String>,
    #[allow(dead_code)]
    pub regex_pattern: Option<String>,
    pub suffix: Option<String>,
    pub retain_metadata: bool,
}

#[derive(Clone, Debug)]
pub struct FileAsset {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub dimensions: Option<(u32, u32)>,
    pub format: String,
    pub status: String,
    pub blake3_hash: Option<String>,
    pub dhash: Option<u64>,
}

pub enum ResizeMode {
    Multiplier(f32),
    CustomFit(u32, u32),     // Aspect lock
    CustomStretch(u32, u32), // Stretch
}

pub fn parse_resize(mode: &str) -> Option<ResizeMode> {
    let mode = mode.trim();
    if mode.ends_with('x') {
        let val: f32 = mode[..mode.len() - 1].parse().ok()?;
        Some(ResizeMode::Multiplier(val))
    } else if mode.ends_with('!') {
        let parts: Vec<&str> = mode[..mode.len() - 1].split(':').collect();
        if parts.len() == 2 {
            let w = parts[0].trim().parse().ok()?;
            let h = parts[1].trim().parse().ok()?;
            Some(ResizeMode::CustomStretch(w, h))
        } else {
            None
        }
    } else {
        let parts: Vec<&str> = mode.split(':').collect();
        if parts.len() == 2 {
            let w = parts[0].trim().parse().ok()?;
            let h = parts[1].trim().parse().ok()?;
            Some(ResizeMode::CustomFit(w, h))
        } else {
            None
        }
    }
}

pub fn parse_crop(coords: &str) -> Option<(u32, u32, u32, u32)> {
    let parts: Vec<&str> = coords.split(',').collect();
    if parts.len() == 4 {
        let x = parts[0].trim().parse().ok()?;
        let y = parts[1].trim().parse().ok()?;
        let w = parts[2].trim().parse().ok()?;
        let h = parts[3].trim().parse().ok()?;
        Some((x, y, w, h))
    } else {
        None
    }
}

/// Compute standard cryptographic SHA3/BLAKE3 hash of a file
pub fn compute_blake3(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024]; // 64KB read chunks
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Compute dHash (difference hash) for perceptual image similarity
pub fn compute_dhash(img: &DynamicImage) -> u64 {
    // 9x8 grayscale image
    let resized = img.resize_exact(9, 8, FilterType::Nearest);
    let gray = resized.into_luma8();
    let mut hash = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            let left = gray.get_pixel(x, y)[0];
            let right = gray.get_pixel(x + 1, y)[0];
            if left > right {
                hash |= 1 << (y * 8 + x);
            }
        }
    }
    hash
}

pub fn hamming_distance(h1: u64, h2: u64) -> u32 {
    (h1 ^ h2).count_ones()
}

/// Extract APP1 (EXIF) segment from JPEG bytes
fn extract_jpeg_app1(src_bytes: &[u8]) -> Option<Vec<u8>> {
    if src_bytes.len() < 4 || src_bytes[0] != 0xFF || src_bytes[1] != 0xD8 {
        return None;
    }
    let mut idx = 2;
    while idx + 4 <= src_bytes.len() {
        let marker = src_bytes[idx];
        let marker_type = src_bytes[idx + 1];
        if marker == 0xFF {
            if marker_type == 0xD9 || marker_type == 0xDA {
                break;
            }
            let len = ((src_bytes[idx + 2] as usize) << 8) | (src_bytes[idx + 3] as usize);
            if marker_type == 0xE1 {
                if idx + 2 + len <= src_bytes.len() {
                    return Some(src_bytes[idx..idx + 2 + len].to_vec());
                }
            }
            idx += 2 + len;
        } else {
            idx += 1;
        }
    }
    None
}

/// Insert APP1 segment right after JPEG SOI marker
fn insert_jpeg_app1(dest_bytes: &[u8], app1: &[u8]) -> Option<Vec<u8>> {
    if dest_bytes.len() < 4 || dest_bytes[0] != 0xFF || dest_bytes[1] != 0xD8 {
        return None;
    }
    let mut new_bytes = Vec::with_capacity(dest_bytes.len() + app1.len());
    new_bytes.extend_from_slice(&dest_bytes[0..2]); // FF D8
    new_bytes.extend_from_slice(app1);
    new_bytes.extend_from_slice(&dest_bytes[2..]);
    Some(new_bytes)
}

/// Check if an extension is a supported image format
pub fn is_supported_image(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "png" | "webp" | "avif" | "bmp" | "gif" | "tiff" | "tga"
    )
}

/// Scan files recursively or flat
pub fn scan_paths(
    inputs: &[String],
    format_filter: Option<&str>,
    regex_pattern: Option<&str>,
) -> Vec<PathBuf> {
    let regex = regex_pattern.and_then(|pat| Regex::new(pat).ok());
    let fmt_filter = format_filter.map(|f| f.trim_start_matches('.').to_lowercase());

    let mut paths = Vec::new();
    for input in inputs {
        let root = Path::new(input);
        if root.is_file() {
            if let Some(ext) = root.extension().and_then(|e| e.to_str()) {
                let ext_lower = ext.to_lowercase();
                if is_supported_image(&ext_lower) {
                    if let Some(ref fmt) = fmt_filter {
                        if ext_lower != *fmt {
                            continue;
                        }
                    }
                    if let Some(ref re) = regex {
                        if !re.is_match(&root.to_string_lossy()) {
                            continue;
                        }
                    }
                    paths.push(root.to_path_buf());
                }
            }
        } else if root.is_dir() {
            for entry in WalkDir::new(root).into_iter().flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                        let ext_lower = ext.to_lowercase();
                        if is_supported_image(&ext_lower) {
                            if let Some(ref fmt) = fmt_filter {
                                if ext_lower != *fmt {
                                    continue;
                                }
                            }
                            if let Some(ref re) = regex {
                                if !re.is_match(&path.to_string_lossy()) {
                                    continue;
                                }
                            }
                            paths.push(path.to_path_buf());
                        }
                    }
                }
            }
        }
    }
    paths
}

/// Process a single image path with the given configuration
pub fn process_image(path: &Path, config: &ProcessConfig) -> Result<PathBuf, String> {
    // 1. Resolve output path
    let original_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    let original_ext = path.extension().and_then(|e| e.to_str()).unwrap_or("png").to_lowercase();

    let target_ext = config
        .convert_format
        .as_ref()
        .map(|f| f.to_lowercase())
        .unwrap_or(original_ext.clone());

    let final_ext = match target_ext.as_str() {
        "jpg" | "jpeg" => "jpg",
        "png" => "png",
        "webp" => "webp",
        "avif" => "avif",
        other => other,
    };

    let suffix_str = config.suffix.as_deref().unwrap_or("");
    let new_filename = format!("{}{}.{}", original_name, suffix_str, final_ext);

    let dest_dir = config
        .output_dir
        .clone()
        .unwrap_or_else(|| path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf());

    let out_path = dest_dir.join(new_filename);

    // Safeguard: skip-compressed
    if config.skip_compressed && out_path.exists() {
        return Ok(out_path);
    }

    // 2. Open file and read source bytes (we might need APP1 EXIF segment)
    let src_bytes = fs::read(path).map_err(|e| format!("Failed to read file: {}", e))?;
    let mut img = image::load_from_memory(&src_bytes)
        .map_err(|e| format!("Failed to decode image: {}", e))?;

    // 3. Crop
    if let Some(ref crop_str) = config.crop_coords {
        if let Some((x, y, w, h)) = parse_crop(crop_str) {
            // Clamp crop box within bounds
            let (img_w, img_h) = img.dimensions();
            let crop_x = std::cmp::min(x, img_w);
            let crop_y = std::cmp::min(y, img_h);
            let crop_w = std::cmp::min(w, img_w - crop_x);
            let crop_h = std::cmp::min(h, img_h - crop_y);
            if crop_w > 0 && crop_h > 0 {
                img = img.crop_imm(crop_x, crop_y, crop_w, crop_h);
            }
        }
    }

    // 4. Resize
    if let Some(ref resize_str) = config.resize_mode {
        if let Some(mode) = parse_resize(resize_str) {
            let (img_w, img_h) = img.dimensions();
            match mode {
                ResizeMode::Multiplier(factor) => {
                    let nw = (img_w as f32 * factor).round() as u32;
                    let nh = (img_h as f32 * factor).round() as u32;
                    if nw > 0 && nh > 0 {
                        img = img.resize(nw, nh, FilterType::Lanczos3);
                    }
                }
                ResizeMode::CustomFit(w, h) => {
                    img = img.resize(w, h, FilterType::Lanczos3);
                }
                ResizeMode::CustomStretch(w, h) => {
                    img = img.resize_exact(w, h, FilterType::Lanczos3);
                }
            }
        }
    }

    // 5. Encode image to temp buffer
    let mut temp_encoded = Vec::new();
    let format = match final_ext {
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "png" => ImageFormat::Png,
        "webp" => ImageFormat::WebP,
        "avif" => ImageFormat::Avif,
        _ => ImageFormat::Png,
    };

    let q = config.compress_level.unwrap_or(85); // Default quality 85

    match format {
        ImageFormat::Jpeg => {
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut temp_encoded, q as u8);
            encoder
                .encode_image(&img)
                .map_err(|e| format!("JPEG encode failed: {}", e))?;

            // JPEG EXIF metadata retention
            if config.retain_metadata && original_ext == "jpeg" || original_ext == "jpg" {
                if let Some(app1) = extract_jpeg_app1(&src_bytes) {
                    if let Some(combined) = insert_jpeg_app1(&temp_encoded, &app1) {
                        temp_encoded = combined;
                    }
                }
            }
        }
        ImageFormat::Png => {
            // PNG compression level mapping: map 1-10 to standard PNG options
            // Standard image crate uses fdeflate for PNG, let's use write_to
            let mut cursor = io::Cursor::new(&mut temp_encoded);
            img.write_to(&mut cursor, ImageFormat::Png)
                .map_err(|e| format!("PNG encode failed: {}", e))?;
        }
        ImageFormat::WebP => {
            // WebP lossless encoding
            let mut cursor = io::Cursor::new(&mut temp_encoded);
            img.write_to(&mut cursor, ImageFormat::WebP)
                .map_err(|e| format!("WebP encode failed: {}", e))?;
        }
        ImageFormat::Avif => {
            let mut cursor = io::Cursor::new(&mut temp_encoded);
            img.write_to(&mut cursor, ImageFormat::Avif)
                .map_err(|e| format!("AVIF encode failed: {}", e))?;
        }
        _ => {
            let mut cursor = io::Cursor::new(&mut temp_encoded);
            img.write_to(&mut cursor, ImageFormat::Png)
                .map_err(|e| format!("Format encode failed: {}", e))?;
        }
    }

    // 6. Write out output safely
    if config.keep_original && out_path.exists() {
        let mut bak_path = out_path.clone();
        bak_path.set_extension(format!("{}.bak", out_path.extension().and_then(|e| e.to_str()).unwrap_or("")));
        let _ = fs::rename(&out_path, &bak_path);
    }

    // Ensure directory exists
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create parent dir: {}", e))?;
    }

    fs::write(&out_path, &temp_encoded).map_err(|e| format!("Failed to write file: {}", e))?;

    Ok(out_path)
}

/// Find exact and perceptually similar duplicates
#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    #[allow(dead_code)]
    pub representative_path: PathBuf,
    pub files: Vec<FileAsset>,
}

pub fn analyze_duplicates(assets: &[FileAsset], exact_only: bool) -> Vec<DuplicateGroup> {
    if exact_only {
        // Group by BLAKE3 hash
        let mut hash_map: std::collections::HashMap<String, Vec<FileAsset>> = std::collections::HashMap::new();
        for asset in assets {
            if let Some(ref hash) = asset.blake3_hash {
                hash_map.entry(hash.clone()).or_default().push(asset.clone());
            }
        }
        hash_map
            .into_iter()
            .filter(|(_, files)| files.len() > 1)
            .map(|(_, files)| DuplicateGroup {
                representative_path: files[0].path.clone(),
                files,
            })
            .collect()
    } else {
        // Group by dHash similarity (Hamming distance <= 10)
        let mut groups: Vec<DuplicateGroup> = Vec::new();
        for asset in assets {
            if let Some(hash) = asset.dhash {
                let mut found_group = false;
                for group in &mut groups {
                    if let Some(rep_hash) = group.files[0].dhash {
                        if hamming_distance(hash, rep_hash) <= 10 {
                            group.files.push(asset.clone());
                            found_group = true;
                            break;
                        }
                    }
                }
                if !found_group {
                    groups.push(DuplicateGroup {
                        representative_path: asset.path.clone(),
                        files: vec![asset.clone()],
                    });
                }
            }
        }
        groups.into_iter().filter(|g| g.files.len() > 1).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_resize() {
        let m1 = parse_resize("0.5x").unwrap();
        match m1 {
            ResizeMode::Multiplier(f) => assert_eq!(f, 0.5),
            _ => panic!("Expected Multiplier"),
        }

        let m2 = parse_resize("800:600").unwrap();
        match m2 {
            ResizeMode::CustomFit(w, h) => {
                assert_eq!(w, 800);
                assert_eq!(h, 600);
            }
            _ => panic!("Expected CustomFit"),
        }

        let m3 = parse_resize("1024:768!").unwrap();
        match m3 {
            ResizeMode::CustomStretch(w, h) => {
                assert_eq!(w, 1024);
                assert_eq!(h, 768);
            }
            _ => panic!("Expected CustomStretch"),
        }

        assert!(parse_resize("abc").is_none());
    }

    #[test]
    fn test_parse_crop() {
        let crop = parse_crop("10,20,300,400").unwrap();
        assert_eq!(crop, (10, 20, 300, 400));
        assert!(parse_crop("10,20,300").is_none());
    }

    #[test]
    fn test_hamming_distance() {
        assert_eq!(hamming_distance(0b0101, 0b1010), 4);
        assert_eq!(hamming_distance(0b1111, 0b1111), 0);
        assert_eq!(hamming_distance(0xFFFFFFFFFFFFFFFF, 0x0000000000000000), 64);
    }
}
