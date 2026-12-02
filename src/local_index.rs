use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};

use crate::browser_history::{self, BrowserHistory, FileStamp, HistoryEntry};
use crate::candidate::{ActionKind, Candidate, Payload, SystemToggle};
use crate::deep_search::RecentlyUsedXbel;
use crate::fuzzy::Fuzzy;

/// Builds the local candidate index: `.desktop` applications, recent user files, system toggles,
/// user scripts and browser history. Pure code, no model involved.
#[derive(Debug, Clone)]
pub struct LocalIndex {
    pub candidates: Vec<Candidate>,
}

const SKIPPED_FOLDER_NAMES: &[&str] = &[
    "library",
    "node_modules",
    "cache",
    "caches",
    "log",
    "logs",
    "tmp",
    "temp",
    "__pycache__",
    "venv",
    ".venv",
    "target",
    "deriveddata",
    "derived data",
];

impl LocalIndex {
    pub const MAX_FILES_PER_DIRECTORY: usize = 400;
    pub const MAX_SCANNED_ENTRIES: usize = 4_000;
    pub const MAX_SCAN_DEPTH: usize = 8;
    pub const MAX_ENTRIES_PER_FOLDER: usize = 250;

    pub fn build(now: DateTime<Utc>, include_history: bool, cancel: &AtomicBool) -> Self {
        if cancel.load(Ordering::Relaxed) {
            return Self {
                candidates: Vec::new(),
            };
        }
        let mut candidates = Vec::new();
        candidates.extend(Self::scan_apps(cancel));
        candidates.extend(Self::scan_files(now, cancel));
        if cancel.load(Ordering::Relaxed) {
            return Self { candidates };
        }
        candidates.extend(SystemToggle::ALL.iter().map(|t| t.candidate()));
        candidates.extend(Self::scan_scripts(cancel));
        if include_history && !cancel.load(Ordering::Relaxed) {
            let entries = BrowserHistory::load(now, cancel);
            candidates.extend(BrowserHistory::candidates(&entries, now, cancel));
        }
        Self { candidates }
    }

    /// XDG desktop application directories in priority order (user overrides system).
    pub fn app_directories() -> Vec<PathBuf> {
        let mut dirs_list = Vec::new();
        if let Some(data_local) = dirs::data_local_dir() {
            dirs_list.push(data_local.join("applications"));
            dirs_list.push(data_local.join("flatpak/exports/share/applications"));
        }
        if let Ok(xdg_data_dirs) = std::env::var("XDG_DATA_DIRS") {
            for entry in xdg_data_dirs.split(':').filter(|s| !s.is_empty()) {
                let p = PathBuf::from(entry).join("applications");
                if !dirs_list.contains(&p) {
                    dirs_list.push(p);
                }
            }
        }
        for standard in [
            "/var/lib/flatpak/exports/share/applications",
            "/usr/local/share/applications",
            "/usr/share/applications",
        ] {
            let p = PathBuf::from(standard);
            if !dirs_list.contains(&p) {
                dirs_list.push(p);
            }
        }
        dirs_list
    }

    pub fn scan_apps(cancel: &AtomicBool) -> Vec<Candidate> {
        let current_desktops: HashSet<String> = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
            .collect();
        Self::scan_apps_in(&Self::app_directories(), &current_desktops, cancel)
    }

    pub fn scan_apps_in(
        directories: &[PathBuf],
        current_desktops: &HashSet<String>,
        cancel: &AtomicBool,
    ) -> Vec<Candidate> {
        let mut seen_ids = HashSet::new();
        let mut seen_names = HashSet::new();
        let mut apps = Vec::new();

        for root in directories {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let desktop_files = collect_desktop_files(root, cancel);
            for (desktop_id, path) in desktop_files {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if desktop_id.is_empty() || !seen_ids.insert(desktop_id) {
                    continue;
                }
                if let Some(candidate) = parse_desktop_entry(&path, current_desktops) {
                    // Avoid duplicate visible entries with the exact same title + exec
                    let dedup_key = format!(
                        "{}:{}",
                        candidate.title.to_lowercase(),
                        match &candidate.payload {
                            Payload::App { exec, .. } => exec.as_deref().unwrap_or(""),
                            _ => "",
                        }
                    );
                    if seen_names.insert(dedup_key) {
                        apps.push(candidate);
                    }
                }
            }
        }
        apps
    }

    /// Resolve XDG Downloads, Desktop, Documents directories.
    pub fn file_directories(home: &Path) -> Vec<(String, PathBuf)> {
        let mut dirs_out = Vec::new();
        let candidates = [
            ("Downloads", dirs::download_dir().unwrap_or_else(|| home.join("Downloads"))),
            ("Desktop", dirs::desktop_dir().unwrap_or_else(|| home.join("Desktop"))),
            ("Documents", dirs::document_dir().unwrap_or_else(|| home.join("Documents"))),
        ];
        let mut seen = HashSet::new();
        for (label, path) in candidates {
            if seen.insert(path.clone()) {
                dirs_out.push((label.to_string(), path));
            }
        }
        dirs_out
    }

    pub fn scan_files(now: DateTime<Utc>, cancel: &AtomicBool) -> Vec<Candidate> {
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        let xbel = RecentlyUsedXbel::load_default();
        let roots = Self::file_directories(&home);
        Self::scan_files_in(&roots, &home, &xbel, now, cancel)
    }

    pub fn scan_files_in(
        roots: &[(String, PathBuf)],
        home: &Path,
        xbel: &RecentlyUsedXbel,
        now: DateTime<Utc>,
        cancel: &AtomicBool,
    ) -> Vec<Candidate> {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        for (folder, root) in roots {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(meta) = fs::symlink_metadata(root) {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    let cand = Self::file_candidate_with_home(
                        root,
                        folder,
                        home,
                        now,
                        xbel.last_opened(root),
                    );
                    if seen.insert(cand.id.clone()) {
                        files.push(cand);
                    }
                }
            }
            let urls = Self::scan_paths(root, cancel);
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let mut candidates = Vec::with_capacity(urls.len());
            for path in urls {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let opened = xbel.last_opened(&path);
                candidates.push(Self::file_candidate_with_home(&path, folder, home, now, opened));
            }
            for cand in Self::recent_files(candidates) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if seen.insert(cand.id.clone()) {
                    files.push(cand);
                }
            }
        }
        files
    }

    pub fn scan_paths(root: &Path, cancel: &AtomicBool) -> Vec<PathBuf> {
        let Ok(root_meta) = fs::symlink_metadata(root) else {
            return Vec::new();
        };
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Vec::new();
        }
        let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
        queue.push_back((root.to_path_buf(), 0));
        let mut inspected = 0usize;
        let mut results = Vec::new();
        let trim_threshold = Self::MAX_ENTRIES_PER_FOLDER * 2;

        while let Some((dir, depth)) = queue.pop_front() {
            if inspected >= Self::MAX_SCANNED_ENTRIES || cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<(PathBuf, bool, SystemTime)> =
                Vec::with_capacity(Self::MAX_ENTRIES_PER_FOLDER.min(64));
            for entry in read_dir.flatten() {
                if inspected >= Self::MAX_SCANNED_ENTRIES || cancel.load(Ordering::Relaxed) {
                    break;
                }
                inspected += 1;
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name.starts_with('.') || SKIPPED_FOLDER_NAMES.contains(&name.as_str()) {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                let ft = meta.file_type();
                if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
                    continue;
                }
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                entries.push((path, ft.is_dir(), modified));
                if entries.len() >= trim_threshold {
                    entries.sort_by(|a, b| b.2.cmp(&a.2));
                    entries.truncate(Self::MAX_ENTRIES_PER_FOLDER);
                }
            }
            if entries.len() > Self::MAX_ENTRIES_PER_FOLDER {
                entries.sort_by(|a, b| b.2.cmp(&a.2));
                entries.truncate(Self::MAX_ENTRIES_PER_FOLDER);
            }
            for (path, is_dir, _) in entries {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                results.push(path.clone());
                if is_dir && depth < Self::MAX_SCAN_DEPTH {
                    queue.push_back((path, depth + 1));
                }
            }
        }
        results
    }

    pub fn recent_files(mut candidates: Vec<Candidate>) -> Vec<Candidate> {
        candidates.sort_by(|a, b| {
            let lhs = [a.modified_at, a.added_at, a.last_opened_at]
                .into_iter()
                .flatten()
                .max();
            let rhs = [b.modified_at, b.added_at, b.last_opened_at]
                .into_iter()
                .flatten()
                .max();
            rhs.cmp(&lhs).then_with(|| a.id.cmp(&b.id))
        });
        candidates.truncate(Self::MAX_FILES_PER_DIRECTORY);
        candidates
    }

    pub fn file_candidate(
        path: &Path,
        folder: &str,
        now: DateTime<Utc>,
        last_opened: Option<DateTime<Utc>>,
    ) -> Candidate {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        Self::file_candidate_with_home(path, folder, &home, now, last_opened)
    }

    pub fn file_candidate_with_home(
        path: &Path,
        folder: &str,
        home: &Path,
        now: DateTime<Utc>,
        last_opened: Option<DateTime<Utc>>,
    ) -> Candidate {
        let meta = fs::metadata(path).ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let modified: Option<DateTime<Utc>> = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(DateTime::<Utc>::from);
        let added: Option<DateTime<Utc>> = meta
            .as_ref()
            .and_then(|m| m.created().ok())
            .map(DateTime::<Utc>::from);
        let age_days = modified
            .map(|m| ((now - m).num_milliseconds() as f64 / 86_400_000.0).max(0.0));
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        let title = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        let mut keywords = vec![folder.to_lowercase(), "file".to_string()];
        let in_downloads = folder.eq_ignore_ascii_case("Downloads")
            || path
                .parent()
                .map(|p| {
                    p.components()
                        .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("downloads"))
                })
                .unwrap_or(false);
        if in_downloads {
            keywords.extend(["downloads", "downloaded", "download"].map(ToString::to_string));
        }
        if is_dir {
            keywords.push("folder".to_string());
        } else if !ext.is_empty() {
            keywords.push(ext.clone());
            keywords.extend(Self::file_type_words(&ext).iter().map(|s| (*s).to_string()));
        }
        if age_days.is_some_and(|d| d < 1.0) {
            keywords.extend(["recent", "latest", "new", "today"].map(ToString::to_string));
        }
        if !is_dir && Self::file_type_words(&ext).contains(&"image") {
            let lower = title.to_lowercase();
            if lower.contains("screenshot") || lower.contains("screen shot") {
                keywords.push("screenshot".to_string());
            }
        }

        let parent_str = path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let home_str = home.to_string_lossy();
        let location = if let Some(rel) = parent_str.strip_prefix(home_str.as_ref()) {
            if rel.is_empty() {
                "~".to_string()
            } else if rel.starts_with('/') {
                format!("~{rel}")
            } else {
                parent_str.clone()
            }
        } else {
            parent_str.clone()
        };

        // The two enclosing folder names are searchable too.
        let parts: Vec<&str> = location.split('/').filter(|s| !s.is_empty()).collect();
        let skip_first = if parts.first() == Some(&"~") { 1 } else { 0 };
        let tail = &parts[skip_first..];
        let start = tail.len().saturating_sub(2);
        for component in &tail[start..] {
            for word in Fuzzy::tokens(component) {
                if word.chars().count() >= 2 && !keywords.contains(&word) {
                    keywords.push(word);
                }
            }
        }

        let mut subtitle = format!(
            "{} in {location}",
            if is_dir {
                "Folder".to_string()
            } else {
                Self::file_type_label(&ext)
            }
        );
        if let Some(opened) = last_opened {
            let d = ((now - opened).num_milliseconds() as f64 / 86_400_000.0).max(0.0);
            subtitle.push_str(" · ");
            subtitle.push_str(&Self::recency(d).replace("modified", "opened"));
        }
        if let Some(added_dt) = added {
            let d = ((now - added_dt).num_milliseconds() as f64 / 86_400_000.0).max(0.0);
            subtitle.push_str(" · ");
            subtitle.push_str(&Self::recency(d).replace("modified", "added"));
        }
        if let Some(d) = age_days {
            subtitle.push_str(" · ");
            subtitle.push_str(&Self::recency(d));
        }

        let mut cand = Candidate::new(
            format!("file:{}", path.to_string_lossy()),
            title,
            subtitle,
            ActionKind::OpenFile,
            keywords,
            Payload::File {
                path: path.to_path_buf(),
            },
        );
        cand.age_days = age_days;
        cand.modified_at = modified;
        cand.last_opened_at = last_opened;
        cand.added_at = added;
        cand
    }

    pub fn file_type_words(ext: &str) -> &'static [&'static str] {
        match ext.to_lowercase().as_str() {
            "pdf" => &["document", "paper"],
            "doc" | "docx" | "pages" | "odt" => &["document", "text"],
            "ppt" | "pptx" | "key" | "odp" => &["presentation", "slides", "deck"],
            "png" | "jpg" | "jpeg" | "gif" | "heic" | "webp" | "tif" | "tiff" | "svg" | "avif" => {
                &["image", "picture", "photo"]
            }
            "mov" | "mp4" | "m4v" | "mkv" | "webm" => &["video", "movie", "recording"],
            "mp3" | "m4a" | "wav" | "aiff" | "flac" | "aac" | "ogg" | "opus" => {
                &["audio", "music", "recording"]
            }
            "zip" | "tar" | "gz" | "bz2" | "xz" | "zst" | "7z" | "rar" => {
                &["archive", "compressed"]
            }
            "dmg" | "pkg" | "deb" | "rpm" | "appimage" | "flatpak" => &["installer"],
            "md" | "txt" | "rtf" | "rtfd" | "org" => &["document", "text", "notes"],
            "csv" | "xls" | "xlsx" | "numbers" | "ods" => &["spreadsheet", "data"],
            "swift" | "rs" | "ts" | "js" | "py" | "go" | "c" | "cpp" | "h" | "sh" => {
                &["code", "source"]
            }
            _ => &[],
        }
    }

    pub fn file_type_label(ext: &str) -> String {
        if ext.is_empty() {
            "File".to_string()
        } else {
            ext.to_uppercase()
        }
    }

    pub fn recency(age_days: f64) -> String {
        let minutes = age_days * 24.0 * 60.0;
        if minutes < 2.0 {
            return "modified just now".to_string();
        }
        if minutes < 60.0 {
            return format!("modified {} min ago", minutes as u64);
        }
        if age_days < 1.0 {
            return format!("modified {} h ago", (minutes / 60.0) as u64);
        }
        if age_days < 2.0 {
            return "modified yesterday".to_string();
        }
        if age_days < 30.0 {
            return format!("modified {} ago", plural(age_days as u64, "day"));
        }
        if age_days < 365.0 {
            return format!("modified {} ago", plural((age_days / 30.0) as u64, "month"));
        }
        "modified over a year ago".to_string()
    }

    /// Scans user executable scripts in `~/.local/share/intern/scripts` and `~/.config/intern/scripts`.
    pub fn scan_scripts(cancel: &AtomicBool) -> Vec<Candidate> {
        let mut dirs_to_scan = Vec::new();
        if let Some(data) = dirs::data_local_dir() {
            dirs_to_scan.push(data.join("intern").join("scripts"));
        }
        if let Some(cfg) = dirs::config_dir() {
            dirs_to_scan.push(cfg.join("intern").join("scripts"));
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for dir in dirs_to_scan {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in read_dir.flatten() {
                if cancel.load(Ordering::Relaxed) || out.len() >= 200 {
                    break;
                }
                let path = entry.path();
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let name = stem.replace(['-', '_'], " ");
                if name.is_empty() || !seen.insert(name.clone()) {
                    continue;
                }
                out.push(Candidate::new(
                    format!("shortcut:{name}"),
                    name.clone(),
                    format!("Script · {}", path.file_name().unwrap_or_default().to_string_lossy()),
                    ActionKind::RunShortcut,
                    vec!["shortcut".into(), "script".into(), "automation".into()],
                    Payload::Shortcut {
                        name,
                        path: Some(path),
                    },
                ));
            }
        }
        out
    }
}

fn collect_desktop_files(root: &Path, cancel: &AtomicBool) -> Vec<(String, PathBuf)> {
    const MAX_APP_SCAN_DEPTH: usize = 6;
    const MAX_APP_ENTRIES: usize = 4_000;
    let Ok(root_meta) = fs::metadata(root) else {
        return Vec::new();
    };
    if !root_meta.is_dir() {
        return Vec::new();
    }
    let mut queue = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0usize));
    let mut inspected = 0usize;
    let mut found = Vec::new();

    while let Some((dir, depth)) = queue.pop_front() {
        if inspected >= MAX_APP_ENTRIES || cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = Vec::new();
        for entry in read_dir.flatten() {
            if inspected >= MAX_APP_ENTRIES || cancel.load(Ordering::Relaxed) {
                break;
            }
            inspected += 1;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            children.push(entry.path());
        }
        children.sort();
        for path in children {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_dir() && !ft.is_symlink() {
                if depth < MAX_APP_SCAN_DEPTH {
                    queue.push_back((path, depth + 1));
                }
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) == Some("desktop") {
                if let Ok(rel) = path.strip_prefix(root) {
                    let desktop_id = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("-");
                    found.push((desktop_id, path));
                }
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

fn plural(count: u64, unit: &str) -> String {
    if count == 1 {
        format!("1 {unit}")
    } else {
        format!("{count} {unit}s")
    }
}

/// Parse a Freedesktop `.desktop` file into an OpenApp `Candidate`.
pub fn parse_desktop_entry(path: &Path, current_desktops: &HashSet<String>) -> Option<Candidate> {
    let contents = fs::read_to_string(path).ok()?;
    let mut in_main = false;
    let mut entry_type = String::new();
    let mut name = String::new();
    let mut generic_name = String::new();
    let mut comment = String::new();
    let mut exec = String::new();
    let mut icon = String::new();
    let mut categories = String::new();
    let mut keywords_raw = String::new();
    let mut mime_type = String::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut terminal = false;
    let mut only_show_in: Option<String> = None;
    let mut not_show_in: Option<String> = None;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "Type" => entry_type = val.to_string(),
            "Name" => name = val.to_string(),
            "GenericName" => generic_name = val.to_string(),
            "Comment" => comment = val.to_string(),
            "Exec" => exec = val.to_string(),
            "Icon" => icon = val.to_string(),
            "Categories" => categories = val.to_string(),
            "Keywords" => keywords_raw = val.to_string(),
            "MimeType" => mime_type = val.to_string(),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            "Terminal" => terminal = val.eq_ignore_ascii_case("true"),
            "OnlyShowIn" => only_show_in = Some(val.to_string()),
            "NotShowIn" => not_show_in = Some(val.to_string()),
            _ => {}
        }
    }

    if entry_type != "Application" || no_display || hidden || name.is_empty() || exec.is_empty() {
        return None;
    }

    if !current_desktops.is_empty() {
        if let Some(only) = &only_show_in {
            let allowed = only
                .split(';')
                .filter(|s| !s.is_empty())
                .any(|d| current_desktops.contains(&d.to_lowercase()));
            if !allowed {
                return None;
            }
        }
        if let Some(not) = &not_show_in {
            let excluded = not
                .split(';')
                .filter(|s| !s.is_empty())
                .any(|d| current_desktops.contains(&d.to_lowercase()));
            if excluded {
                return None;
            }
        }
    }

    let mut keywords = vec!["app".to_string(), "application".to_string()];
    for part in categories.split(';').chain(keywords_raw.split(';')) {
        let p = part.trim();
        if !p.is_empty() {
            keywords.push(p.to_lowercase());
        }
    }
    if !generic_name.is_empty() {
        keywords.push(generic_name.to_lowercase());
    }
    let mimes: Vec<&str> = mime_type.split(';').filter(|s| !s.is_empty()).collect();
    if mimes.contains(&"x-scheme-handler/http") || mimes.contains(&"x-scheme-handler/https") {
        keywords.extend(["browser", "web"].map(ToString::to_string));
    }
    if mimes.contains(&"x-scheme-handler/mailto") {
        keywords.extend(["email", "mail"].map(ToString::to_string));
    }
    let cat_lower = categories.to_lowercase();
    if cat_lower.contains("development") || cat_lower.contains("ide") || cat_lower.contains("texteditor")
    {
        keywords.extend(["code", "editor", "development"].map(ToString::to_string));
    }
    if cat_lower.contains("terminalemulator") {
        keywords.extend(["terminal", "shell", "command", "line"].map(ToString::to_string));
    }

    let subtitle = if !comment.is_empty() {
        comment
    } else if !generic_name.is_empty() {
        generic_name
    } else {
        "Application".to_string()
    };

    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut cand = Candidate::new(
        format!("app:{}", canonical.to_string_lossy()),
        name,
        subtitle,
        ActionKind::OpenApp,
        keywords,
        Payload::App {
            path: canonical,
            exec: Some(exec),
            terminal,
        },
    );
    if !icon.is_empty() {
        cand.icon = Some(icon);
    }
    Some(cand)
}

/// Serializes index builds and caches expensive scans. Folder and app scans are reused for
/// `SCAN_INTERVAL`; browser history is re-read only when database files change.
pub struct LocalIndexScanner {
    state: Mutex<ScannerState>,
}

struct ScannerState {
    local_scan: Option<(Instant, Vec<Candidate>)>,
    history: HashMap<PathBuf, (Vec<Option<FileStamp>>, Vec<HistoryEntry>)>,
}

impl LocalIndexScanner {
    pub const SCAN_INTERVAL: Duration = Duration::from_secs(90);

    pub fn new() -> Self {
        Self {
            state: Mutex::new(ScannerState {
                local_scan: None,
                history: HashMap::new(),
            }),
        }
    }

    pub fn invalidate(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.local_scan = None;
            guard.history.clear();
        }
    }

    pub fn build(&self, include_history: bool, cancel: &AtomicBool) -> LocalIndex {
        let now = Utc::now();
        let mut candidates = self.local_candidates(now, cancel);
        if cancel.load(Ordering::Relaxed) {
            return LocalIndex { candidates };
        }
        if include_history {
            let entries = self.history_entries(now, cancel);
            candidates.extend(BrowserHistory::candidates(&entries, now, cancel));
        }
        LocalIndex { candidates }
    }

    fn local_candidates(&self, now: DateTime<Utc>, cancel: &AtomicBool) -> Vec<Candidate> {
        if let Ok(guard) = self.state.lock() {
            if let Some((built, ref cached)) = guard.local_scan {
                if built.elapsed() < Self::SCAN_INTERVAL {
                    return cached.clone();
                }
            }
        }
        let mut candidates = LocalIndex::scan_apps(cancel);
        if cancel.load(Ordering::Relaxed) {
            return candidates;
        }
        candidates.extend(LocalIndex::scan_files(now, cancel));
        if cancel.load(Ordering::Relaxed) {
            return candidates;
        }
        candidates.extend(SystemToggle::ALL.iter().map(|t| t.candidate()));
        candidates.extend(LocalIndex::scan_scripts(cancel));
        if cancel.load(Ordering::Relaxed) {
            return candidates;
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.local_scan = Some((Instant::now(), candidates.clone()));
        }
        candidates
    }

    fn history_entries(&self, now: DateTime<Utc>, cancel: &AtomicBool) -> Vec<HistoryEntry> {
        let sources = BrowserHistory::database_sources(cancel);
        let source_paths: HashSet<PathBuf> = sources.iter().map(|s| s.path.clone()).collect();
        if let Ok(mut guard) = self.state.lock() {
            guard.history.retain(|k, _| source_paths.contains(k));
        }
        let mut groups = Vec::new();
        for src in sources {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let stamps = browser_history::stamps(&src.path);
            let cached = self.state.lock().ok().and_then(|g| {
                g.history
                    .get(&src.path)
                    .filter(|(s, _)| s == &stamps)
                    .map(|(_, e)| e.clone())
            });
            if let Some(entries) = cached {
                groups.push(entries);
                continue;
            }
            let entries = BrowserHistory::read_source(&src, now, cancel);
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(mut guard) = self.state.lock() {
                guard.history.insert(src.path.clone(), (stamps, entries.clone()));
            }
            groups.push(entries);
        }
        BrowserHistory::merge(groups, cancel)
    }
}

impl Default for LocalIndexScanner {
    fn default() -> Self {
        Self::new()
    }
}
