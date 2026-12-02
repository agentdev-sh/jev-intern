use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use tiny_skia::{Pixmap, Transform};

/// Caches rasterized Freedesktop application and file icons as premultiplied RGBA pixmaps.
pub struct IconCache {
    cache: HashMap<String, Option<Pixmap>>,
    search_roots: Vec<PathBuf>,
    max_entries: usize,
}

impl IconCache {
    pub fn new() -> Self {
        let mut roots = Vec::new();
        if let Some(data_local) = dirs::data_local_dir() {
            roots.push(data_local.join("icons"));
            roots.push(data_local.join("flatpak/exports/share/icons"));
        }
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join(".icons"));
        }
        roots.push(PathBuf::from("/var/lib/flatpak/exports/share/icons"));
        roots.push(PathBuf::from("/usr/local/share/icons"));
        roots.push(PathBuf::from("/usr/share/icons"));
        roots.push(PathBuf::from("/usr/share/pixmaps"));
        Self {
            cache: HashMap::new(),
            search_roots: roots,
            max_entries: 512,
        }
    }

    /// Look up and rasterize a Freedesktop icon name or absolute path at `size_px x size_px`.
    pub fn get(&mut self, name: &str, size_px: u32) -> Option<&Pixmap> {
        let key = format!("{name}@{size_px}");
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= self.max_entries {
                self.cache.clear();
            }
            let loaded = self.resolve_path(name).and_then(|p| load_pixmap(&p, size_px));
            self.cache.insert(key.clone(), loaded);
        }
        self.cache.get(&key).and_then(|opt| opt.as_ref())
    }

    /// Load a preview image file scaled to fit within `(max_w, max_h)`.
    pub fn load_preview_image(path: &Path, max_w: u32, max_h: u32) -> Option<Pixmap> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        if ext == "svg" {
            return load_svg_fit(path, max_w, max_h);
        }
        let img = image::open(path).ok()?;
        let resized = img.thumbnail(max_w.max(1), max_h.max(1)).to_rgba8();
        rgba_to_pixmap(&resized)
    }

    fn resolve_path(&self, name: &str) -> Option<PathBuf> {
        let p = Path::new(name);
        if p.is_absolute() && p.is_file() {
            return Some(p.to_path_buf());
        }
        let themes = ["Papirus-Dark", "Papirus", "Adwaita", "breeze-dark", "breeze", "hicolor"];
        let sizes = [
            "scalable/apps",
            "48x48/apps",
            "64x64/apps",
            "128x128/apps",
            "256x256/apps",
            "32x32/apps",
            "scalable/mimetypes",
            "48x48/mimetypes",
            "scalable/places",
            "48x48/places",
        ];
        let exts = ["svg", "png"];

        for root in &self.search_roots {
            if !root.is_dir() {
                continue;
            }
            if root.ends_with("pixmaps") {
                for ext in exts {
                    let cand = root.join(format!("{name}.{ext}"));
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
                let direct = root.join(name);
                if direct.is_file() {
                    return Some(direct);
                }
                continue;
            }
            for theme in themes {
                let theme_dir = root.join(theme);
                if !theme_dir.is_dir() {
                    continue;
                }
                for sub in sizes {
                    let dir = theme_dir.join(sub);
                    if !dir.is_dir() {
                        continue;
                    }
                    for ext in exts {
                        let cand = dir.join(format!("{name}.{ext}"));
                        if cand.is_file() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
        None
    }
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new()
    }
}

fn load_pixmap(path: &Path, size: u32) -> Option<Pixmap> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .unwrap_or_default();
    if ext == "svg" {
        load_svg_fit(path, size, size)
    } else {
        let img = image::open(path).ok()?;
        let resized = img
            .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        rgba_to_pixmap(&resized)
    }
}

fn load_svg_fit(path: &Path, max_w: u32, max_h: u32) -> Option<Pixmap> {
    let data = fs::read(path).ok()?;
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(&data, &opt).ok()?;
    let svg_size = tree.size();
    if svg_size.width() <= 0.0 || svg_size.height() <= 0.0 {
        return None;
    }
    let scale = (max_w as f32 / svg_size.width()).min(max_h as f32 / svg_size.height());
    let out_w = (svg_size.width() * scale).round().max(1.0) as u32;
    let out_h = (svg_size.height() * scale).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(out_w, out_h)?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(pixmap)
}

fn rgba_to_pixmap(img: &image::RgbaImage) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(img.width(), img.height())?;
    let dst = pixmap.data_mut();
    for (i, px) in img.pixels().enumerate() {
        let [r, g, b, a] = px.0;
        let a_f = a as u16;
        let off = i * 4;
        dst[off] = ((r as u16 * a_f + 127) / 255) as u8;
        dst[off + 1] = ((g as u16 * a_f + 127) / 255) as u8;
        dst[off + 2] = ((b as u16 * a_f + 127) / 255) as u8;
        dst[off + 3] = a;
    }
    Some(pixmap)
}

/// Suggest a Freedesktop MIME icon name for a file path.
pub fn file_icon_name(path: &Path) -> &'static str {
    if path.is_dir() {
        return "folder";
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application-pdf",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "heic" | "avif" => "image-x-generic",
        "mp4" | "mov" | "mkv" | "webm" | "m4v" => "video-x-generic",
        "mp3" | "wav" | "flac" | "ogg" | "opus" | "m4a" | "aac" => "audio-x-generic",
        "zip" | "tar" | "gz" | "xz" | "bz2" | "zst" | "7z" | "rar" => "package-x-generic",
        "csv" | "xlsx" | "xls" | "ods" => "x-office-spreadsheet",
        "ppt" | "pptx" | "odp" => "x-office-presentation",
        "doc" | "docx" | "odt" => "x-office-document",
        "rs" | "py" | "js" | "ts" | "swift" | "c" | "cpp" | "go" | "sh" | "json" | "toml"
        | "yaml" | "yml" => "text-x-script",
        "md" | "txt" | "rtf" => "text-x-generic",
        _ => "text-x-generic",
    }
}
