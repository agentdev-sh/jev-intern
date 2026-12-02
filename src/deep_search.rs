use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use percent_encoding::percent_decode_str;

use crate::candidate::Candidate;
use crate::fuzzy::Fuzzy;
use crate::local_index::LocalIndex;
use crate::scope::FileRecency;
use crate::time_window::TimeWindow;

/// Parses Freedesktop `~/.local/share/recently-used.xbel` for last-opened timestamps on Linux
/// (the Linux desktop counterpart to macOS Spotlight's `kMDItemLastUsedDate`).
#[derive(Debug, Clone, Default)]
pub struct RecentlyUsedXbel {
    pub opened_times: HashMap<PathBuf, DateTime<Utc>>,
}

impl RecentlyUsedXbel {
    pub fn standard_path() -> Option<PathBuf> {
        dirs::data_local_dir().map(|d| d.join("recently-used.xbel"))
    }

    pub fn load_default() -> Self {
        let Some(path) = Self::standard_path() else {
            return Self::default();
        };
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&content)
    }

    pub fn parse(xml: &str) -> Self {
        let mut opened_times: HashMap<PathBuf, DateTime<Utc>> = HashMap::new();
        let mut pos = 0;
        while let Some(start) = xml[pos..].find("<bookmark ") {
            let tag_start = pos + start;
            let Some(tag_end_rel) = xml[tag_start..].find('>') else {
                break;
            };
            let tag = &xml[tag_start..tag_start + tag_end_rel + 1];
            pos = tag_start + tag_end_rel + 1;

            let Some(href) = extract_attr(tag, "href") else {
                continue;
            };
            let Some(raw_path) = href.strip_prefix("file://") else {
                continue;
            };
            let decoded = percent_decode_str(raw_path).decode_utf8_lossy();
            let path = PathBuf::from(decoded.as_ref());
            if !path.is_absolute() {
                continue;
            }
            let ts_str = extract_attr(tag, "visited")
                .or_else(|| extract_attr(tag, "modified"))
                .or_else(|| extract_attr(tag, "added"));
            let Some(ts_str) = ts_str else {
                continue;
            };
            let Ok(dt) = DateTime::parse_from_rfc3339(&ts_str) else {
                continue;
            };
            let utc = dt.with_timezone(&Utc);
            opened_times
                .entry(path)
                .and_modify(|e| {
                    if utc > *e {
                        *e = utc;
                    }
                })
                .or_insert(utc);
        }
        Self { opened_times }
    }

    pub fn last_opened(&self, path: &Path) -> Option<DateTime<Utc>> {
        self.opened_times.get(path).copied()
    }

    /// Files opened in the last `RECENTLY_USED_DAYS` days anywhere under `$HOME`.
    pub fn recent_candidates(
        &self,
        home: &Path,
        now: DateTime<Utc>,
        max_days: i64,
        limit: usize,
    ) -> Vec<Candidate> {
        let cutoff = now - chrono::Duration::days(max_days);
        let mut pairs: Vec<(&PathBuf, DateTime<Utc>)> = self
            .opened_times
            .iter()
            .filter(|(p, dt)| **dt >= cutoff && DeepSearch::allowed(p, home) && p.exists())
            .map(|(p, dt)| (p, *dt))
            .collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (path, opened) in pairs {
            let folder = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let cand = LocalIndex::file_candidate_with_home(path, folder, home, now, Some(opened));
            if seen.insert(cand.id.clone()) {
                out.push(cand);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(
        rest[..end]
            .replace("&amp;", "&")
            .replace("&apos;", "'")
            .replace("&quot;", "\"")
            .replace("&lt;", "<")
            .replace("&gt;", ">"),
    )
}

/// Cancellable deep file search across `$HOME` (Linux counterpart to macOS `SpotlightSearch`).
pub struct DeepSearch;

impl DeepSearch {
    pub const RECENTLY_USED_DAYS: i64 = 30;
    pub const RECENTLY_USED_LIMIT: usize = 200;
    pub const SEARCH_LIMIT: usize = 150;
    pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(1);
    pub const MAX_INSPECTED: usize = 12_000;
    pub const MAX_DEPTH: usize = 8;

    pub fn allowed(path: &Path, home: &Path) -> bool {
        if !allowed_components(path, home) {
            return false;
        }
        if let (Ok(canon_path), Ok(canon_home)) = (fs::canonicalize(path), fs::canonicalize(home)) {
            return allowed_components(&canon_path, &canon_home);
        }
        true
    }

    pub fn search(
        query: &str,
        home: &Path,
        xbel: &RecentlyUsedXbel,
        now: DateTime<Utc>,
        cancel: &AtomicBool,
    ) -> Vec<Candidate> {
        let trimmed = query.trim();
        if trimmed.is_empty() || cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let window = TimeWindow::parse(trimmed, now);
        let remainder = window
            .as_ref()
            .map(|w| w.remainder.as_str())
            .unwrap_or(trimmed);
        let recency = FileRecency::from_query(trimmed);

        let ignored: HashSet<&str> = crate::fuzzy::stopwords()
            .iter()
            .copied()
            .chain([
                "last",
                "latest",
                "recent",
                "recently",
                "opened",
                "used",
                "modified",
                "edited",
                "downloaded",
                "download",
                "downloads",
                "added",
                "file",
                "files",
                "document",
                "documents",
            ])
            .collect();

        let type_exts: HashMap<&str, &[&str]> = HashMap::from([
            ("pdf", &["pdf"][..]),
            ("paper", &["pdf"][..]),
            ("image", &["png", "jpg", "jpeg", "gif", "heic", "webp", "svg"][..]),
            ("photo", &["png", "jpg", "jpeg", "gif", "heic", "webp"][..]),
            ("picture", &["png", "jpg", "jpeg", "gif", "heic", "webp"][..]),
            ("video", &["mov", "mp4", "m4v", "mkv", "webm"][..]),
            ("movie", &["mov", "mp4", "m4v", "mkv", "webm"][..]),
            ("spreadsheet", &["csv", "xlsx", "xls", "ods"][..]),
            ("presentation", &["ppt", "pptx", "odp"][..]),
            ("slide", &["ppt", "pptx", "odp"][..]),
            ("deck", &["ppt", "pptx", "odp"][..]),
            ("audio", &["mp3", "m4a", "wav", "flac", "ogg", "opus"][..]),
            ("music", &["mp3", "m4a", "wav", "flac", "ogg", "opus"][..]),
            ("archive", &["zip", "tar", "gz", "bz2", "xz", "zst", "7z"][..]),
            ("text", &["txt", "md", "rtf", "org"][..]),
        ]);

        let raw_tokens = Fuzzy::tokens(remainder);
        let mut exts: HashSet<&str> = HashSet::new();
        let mut wants_folder = false;
        let mut words: Vec<String> = Vec::new();
        for tok in raw_tokens {
            let sing = tok.strip_suffix('s').unwrap_or(&tok);
            if sing == "folder" {
                wants_folder = true;
            } else if let Some(list) = type_exts.get(sing) {
                exts.extend(list.iter().copied());
            } else if !ignored.contains(tok.as_str()) && tok.chars().count() >= 2 {
                words.push(tok);
            }
        }
        words.truncate(6);

        // If query asks for "opened" files, searching XBEL directly is fast and exact!
        if recency == FileRecency::Opened {
            let mut hits = Vec::new();
            for (path, &opened) in &xbel.opened_times {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if !Self::allowed(path, home) || !path.exists() {
                    continue;
                }
                if !matches_filters(path, &exts, wants_folder, &words) {
                    continue;
                }
                if let Some(ref win) = window {
                    let age = ((now - opened).num_milliseconds() as f64 / 86_400_000.0).max(0.0);
                    if !win.contains(age, now) {
                        continue;
                    }
                }
                let folder = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                hits.push(LocalIndex::file_candidate_with_home(
                    path,
                    folder,
                    home,
                    now,
                    Some(opened),
                ));
            }
            hits.sort_by(|a, b| b.last_opened_at.cmp(&a.last_opened_at));
            hits.truncate(Self::SEARCH_LIMIT);
            return hits;
        }

        if words.is_empty() && exts.is_empty() && !wants_folder && window.is_none() {
            return Vec::new();
        }

        let deadline = Instant::now() + Self::SEARCH_TIMEOUT;
        let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
        queue.push_back((home.to_path_buf(), 0));
        let mut inspected = 0usize;
        let mut matched: Vec<Candidate> = Vec::new();
        let mut seen = HashSet::new();

        while let Some((dir, depth)) = queue.pop_front() {
            if inspected >= Self::MAX_INSPECTED
                || Instant::now() >= deadline
                || cancel.load(Ordering::Relaxed)
            {
                break;
            }
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in read_dir.flatten() {
                if inspected >= Self::MAX_INSPECTED
                    || Instant::now() >= deadline
                    || cancel.load(Ordering::Relaxed)
                {
                    break;
                }
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if is_excluded_name(&name) {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                let ft = meta.file_type();
                if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
                    continue;
                }
                inspected += 1;
                if ft.is_dir() && depth < Self::MAX_DEPTH {
                    queue.push_back((path.clone(), depth + 1));
                }
                if !matches_filters(&path, &exts, wants_folder, &words) {
                    continue;
                }
                let folder = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let cand = LocalIndex::file_candidate_with_home(
                    &path,
                    folder,
                    home,
                    now,
                    xbel.last_opened(&path),
                );
                if let Some(ref win) = window {
                    let Some(age) = cand.age(recency, now) else {
                        continue;
                    };
                    if !win.contains(age, now) {
                        continue;
                    }
                }
                if seen.insert(cand.id.clone()) {
                    matched.push(cand);
                    if matched.len() >= Self::SEARCH_LIMIT * 2 {
                        break;
                    }
                }
            }
        }

        matched.sort_by(|a, b| {
            let da = a.age(recency, now).unwrap_or(f64::INFINITY);
            let db = b.age(recency, now).unwrap_or(f64::INFINITY);
            da.total_cmp(&db).then_with(|| a.id.cmp(&b.id))
        });
        matched.truncate(Self::SEARCH_LIMIT);
        matched
    }
}

fn matches_filters(
    path: &Path,
    exts: &HashSet<&str>,
    wants_folder: bool,
    words: &[String],
) -> bool {
    if wants_folder && !path.is_dir() {
        return false;
    }
    if !exts.is_empty() {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        if !exts.contains(ext.as_str()) {
            return false;
        }
    }
    if !words.is_empty() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        if !words.iter().all(|w| name.contains(w.as_str())) {
            return false;
        }
    }
    true
}

fn is_excluded_name(lower: &str) -> bool {
    lower.starts_with('.')
        || lower.ends_with(".app")
        || matches!(
            lower,
            "library"
                | "node_modules"
                | "target"
                | "cache"
                | "caches"
                | "__pycache__"
                | "venv"
                | "go"
                | "snap"
        )
}

fn allowed_components(path: &Path, root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    for comp in rel.components() {
        let name = comp.as_os_str().to_string_lossy().to_lowercase();
        if name.starts_with('.')
            || name.ends_with(".app")
            || name == "library"
            || name == "node_modules"
        {
            return false;
        }
    }
    true
}
