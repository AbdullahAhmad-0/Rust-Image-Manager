use clap::Parser;

#[derive(Parser, Debug, Clone, Default)]
#[command(name = "imgmanager", about = "Optimized Image Processing CLI & GUI Asset Manager", version)]
pub struct CliArgs {
    /// Input paths: files, directories, or mixed
    #[arg(short, long, num_args = 1..)]
    pub input: Vec<String>,

    /// Destination folder path. If not specified, saves in-place/same-folder.
    #[arg(short, long)]
    pub output: Option<String>,

    /// Convert format: jpg (or jpeg), png, webp, avif
    #[arg(short, long)]
    pub convert: Option<String>,

    /// Compression quality (1-100) or compression level (1-10)
    #[arg(long)]
    pub compress: Option<u32>,

    /// Resize mode: 0.25x, 0.5x, 1x, 2x, 3x, or custom width:height. Use '!' suffix for freestyle stretching (e.g. 800:600!)
    #[arg(long)]
    pub resize: Option<String>,

    /// Crop coordinates: x,y,width,height bounding box (e.g. 100,100,400,300)
    #[arg(long)]
    pub crop: Option<String>,

    /// Skip if output file already exists
    #[arg(long)]
    pub skip_compressed: bool,

    /// Keep original files as backup (rename original to .bak)
    #[arg(long)]
    pub keep_original: bool,

    /// Only process files with specific extension (e.g. jpg, png)
    #[arg(long)]
    pub format_filter: Option<String>,

    /// Filter input filenames by regex matching
    #[arg(long)]
    pub regex: Option<String>,

    /// Custom suffix added to the output filename (e.g., _edited)
    #[arg(long)]
    pub suffix: Option<String>,

    /// Memory limit cap in MB (clamps rayon thread count)
    #[arg(long)]
    pub memory_limit: Option<u32>,

    /// Triggers checking and listing exact or perceptual duplicates
    #[arg(long)]
    pub find_duplicates: bool,

    /// Register right-click shell context menu on Windows Explorer
    #[arg(long)]
    pub register: bool,

    /// Unregister right-click shell context menu on Windows Explorer
    #[arg(long)]
    pub unregister: bool,
}

impl CliArgs {
    /// Check if CLI args are empty (means we should launch GUI)
    pub fn is_empty(&self) -> bool {
        self.input.is_empty() && !self.find_duplicates && !self.register && !self.unregister
    }
}
