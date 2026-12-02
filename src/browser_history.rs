use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use url::Url;
use uuid::Uuid;

use crate::candidate::{ActionKind, Candidate, Payload};
use crate::fuzzy::Fuzzy;
use crate::local_index::LocalIndex;

/// Reads Chromium-family and Firefox-family browser history on Linux without writing to the
/// browser's database. Only title, URL, visit count and last-visit time leave this module.
pub struct BrowserHistory;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Chromium,
    Firefox,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseSource {
    pub path: PathBuf,
    pub kind: BrowserKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub last_visit: DateTime<Utc>,
    pub visit_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    pub inode: u64,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

static READ_LOCK: Mutex<()> = Mutex::new(());

impl BrowserHistory {
    pub const MAX_ENTRIES: usize = 3_000;
    pub const MAX_AGE_DAYS: f64 = 90.0;
    pub const MAX_SNAPSHOT_BYTES: u64 = 256 * 1_024 * 1_024;
    /// Chrome stores times as microseconds since 1601-01-01 UTC (the Windows epoch).
    pub const CHROME_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;

    pub fn date_from_chrome_time(micros: i64) -> DateTime<Utc> {
        let secs = micros.div_euclid(1_000_000) - Self::CHROME_EPOCH_OFFSET_SECS;
        let sub_nanos = (micros.rem_euclid(1_000_000) as u32) * 1_000;
        DateTime::from_timestamp(secs, sub_nanos).unwrap_or(DateTime::UNIX_EPOCH)
    }

    pub fn chrome_time_from_date(dt: DateTime<Utc>) -> i64 {
        (dt.timestamp() + Self::CHROME_EPOCH_OFFSET_SECS) * 1_000_000
            + (dt.timestamp_subsec_micros() as i64)
    }

    pub fn date_from_firefox_time(micros: i64) -> DateTime<Utc> {
        let secs = micros.div_euclid(1_000_000);
        let sub_nanos = (micros.rem_euclid(1_000_000) as u32) * 1_000;
        DateTime::from_timestamp(secs, sub_nanos).unwrap_or(DateTime::UNIX_EPOCH)
    }

    pub fn firefox_time_from_date(dt: DateTime<Utc>) -> i64 {
        dt.timestamp() * 1_000_000 + (dt.timestamp_subsec_micros() as i64)
    }

    pub fn database_sources(cancel: &AtomicBool) -> Vec<DatabaseSource> {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        let config = dirs::config_dir().unwrap_or_else(|| home.join(".config"));

        let chromium_roots = [
            config.join("google-chrome"),
            config.join("google-chrome-beta"),
            config.join("google-chrome-unstable"),
            config.join("chromium"),
            config.join("BraveSoftware/Brave-Browser"),
            config.join("vivaldi"),
            config.join("microsoft-edge"),
            home.join(".var/app/com.google.Chrome/config/google-chrome"),
            home.join(".var/app/org.chromium.Chromium/config/chromium"),
            home.join(".var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser"),
        ];

        let mut sources = Vec::new();
        for root in &chromium_roots {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            for db in Self::chromium_database_paths(root, cancel) {
                sources.push(DatabaseSource {
                    path: db,
                    kind: BrowserKind::Chromium,
                });
            }
        }

        let firefox_roots = [
            home.join(".mozilla/firefox"),
            home.join(".zen"),
            home.join(".librewolf"),
            home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
            home.join(".var/app/app.zen_browser.zen/.zen"),
        ];
        for root in &firefox_roots {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            for db in Self::firefox_database_paths(root, cancel) {
                sources.push(DatabaseSource {
                    path: db,
                    kind: BrowserKind::Firefox,
                });
            }
        }
        sources
    }

    /// Regular Chrome/Chromium profiles, including named profiles registered in Local State.
    pub fn chromium_database_paths(root: &Path, cancel: &AtomicBool) -> Vec<PathBuf> {
        if cancel.load(Ordering::Relaxed) || !root.is_dir() {
            return Vec::new();
        }
        let Ok(read_dir) = fs::read_dir(root) else {
            return Vec::new();
        };
        let mut profiles: HashSet<String> = read_dir
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name == "Default" || name.starts_with("Profile "))
            .collect();

        if !cancel.load(Ordering::Relaxed) {
            if let Ok(data) = fs::read(root.join("Local State")) {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&data) {
                    if let Some(info_cache) = val
                        .get("profile")
                        .and_then(|p| p.get("info_cache"))
                        .and_then(|c| c.as_object())
                    {
                        profiles.extend(info_cache.keys().cloned());
                    }
                }
            }
        }

        let Ok(canonical_root) = fs::canonicalize(root) else {
            return Vec::new();
        };

        let mut names: Vec<String> = profiles
            .into_iter()
            .filter(|n| {
                !n.is_empty()
                    && !n.starts_with('.')
                    && !n.contains('/')
                    && n != "Guest Profile"
                    && n != "System Profile"
            })
            .collect();
        names.sort();

        names
            .into_iter()
            .map(|p| root.join(p).join("History"))
            .filter(|db| {
                !cancel.load(Ordering::Relaxed)
                    && db.is_file()
                    && fs::canonicalize(db)
                        .map(|c| c.starts_with(&canonical_root))
                        .unwrap_or(false)
            })
            .collect()
    }

    pub fn firefox_database_paths(root: &Path, cancel: &AtomicBool) -> Vec<PathBuf> {
        if cancel.load(Ordering::Relaxed) || !root.is_dir() {
            return Vec::new();
        }
        let Ok(read_dir) = fs::read_dir(root) else {
            return Vec::new();
        };
        let Ok(canonical_root) = fs::canonicalize(root) else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        for entry in read_dir.flatten() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let p = entry.path().join("places.sqlite");
            if p.is_file()
                && fs::canonicalize(&p)
                    .map(|c| c.starts_with(&canonical_root))
                    .unwrap_or(false)
            {
                paths.push(p);
            }
        }
        paths.sort();
        paths
    }

    pub fn load(now: DateTime<Utc>, cancel: &AtomicBool) -> Vec<HistoryEntry> {
        let sources = Self::database_sources(cancel);
        let groups: Vec<Vec<HistoryEntry>> = sources
            .iter()
            .map(|src| Self::read_source(src, now, cancel))
            .collect();
        Self::merge(groups, cancel)
    }

    /// Newest visit per URL across profiles, bounded to `MAX_ENTRIES`.
    pub fn merge(groups: Vec<Vec<HistoryEntry>>, cancel: &AtomicBool) -> Vec<HistoryEntry> {
        let mut merged: HashMap<String, HistoryEntry> = HashMap::new();
        for entries in groups {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            for entry in entries {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(existing) = merged.get(&entry.url) {
                    if existing.last_visit >= entry.last_visit {
                        continue;
                    }
                }
                merged.insert(entry.url.clone(), entry);
            }
            if merged.len() > Self::MAX_ENTRIES {
                let mut vals: Vec<HistoryEntry> = merged.into_values().collect();
                vals.sort_by(newest_first);
                vals.truncate(Self::MAX_ENTRIES);
                merged = vals.into_iter().map(|e| (e.url.clone(), e)).collect();
            }
        }
        let mut vals: Vec<HistoryEntry> = merged.into_values().collect();
        vals.sort_by(newest_first);
        vals
    }

    pub fn read_source(
        source: &DatabaseSource,
        now: DateTime<Utc>,
        cancel: &AtomicBool,
    ) -> Vec<HistoryEntry> {
        let _guard = READ_LOCK.lock().ok();
        if cancel.load(Ordering::Relaxed) || !source.path.is_file() {
            return Vec::new();
        }
        let (entries, locked) = query_result(&source.path, source.kind, now, false, cancel);
        if !locked || cancel.load(Ordering::Relaxed) {
            return entries;
        }
        // Snapshot fallback when browser holds an exclusive lock.
        let tmp_dir = std::env::temp_dir().join(format!("InternHistory-{}", Uuid::new_v4()));
        if fs::create_dir_all(&tmp_dir).is_err() {
            return Vec::new();
        }
        let _ = fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o700));
        let _cleanup = TempDirGuard(tmp_dir.clone());

        let sidecars = ["", "-wal", "-journal"];
        let base_str = source.path.to_string_lossy();
        let src_paths: Vec<PathBuf> = sidecars
            .iter()
            .map(|suf| PathBuf::from(format!("{base_str}{suf}")))
            .collect();

        for attempt in 0..2 {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let Ok(before) = src_paths.iter().map(|p| file_stamp(p)).collect::<Result<Vec<_>, _>>()
            else {
                return Vec::new();
            };
            let total_size: u64 = before.iter().flatten().map(|s| s.size).sum();
            if before[0].is_none() || total_size > Self::MAX_SNAPSHOT_BYTES {
                return Vec::new();
            }
            let snap_dir = tmp_dir.join(attempt.to_string());
            if fs::create_dir(&snap_dir).is_err() {
                return Vec::new();
            }
            let mut copy_ok = true;
            for (src, stamp) in src_paths.iter().zip(before.iter()) {
                if stamp.is_none() {
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    return Vec::new();
                }
                let Some(fname) = src.file_name() else {
                    copy_ok = false;
                    break;
                };
                if fs::copy(src, snap_dir.join(fname)).is_err() {
                    copy_ok = false;
                    break;
                }
            }
            if !copy_ok {
                return Vec::new();
            }
            let Ok(after) = src_paths.iter().map(|p| file_stamp(p)).collect::<Result<Vec<_>, _>>()
            else {
                return Vec::new();
            };
            if after != before {
                continue;
            }
            let snap_db = snap_dir.join(source.path.file_name().unwrap_or_default());
            return query_result(&snap_db, source.kind, now, true, cancel).0;
        }
        Vec::new()
    }

    pub fn query_chromium(path: &Path, now: DateTime<Utc>) -> Vec<HistoryEntry> {
        let cancel = AtomicBool::new(false);
        let _guard = READ_LOCK.lock().ok();
        query_result(path, BrowserKind::Chromium, now, false, &cancel).0
    }

    pub fn candidates(
        entries: &[HistoryEntry],
        now: DateTime<Utc>,
        cancel: &AtomicBool,
    ) -> Vec<Candidate> {
        let mut out = Vec::with_capacity(entries.len().min(Self::MAX_ENTRIES));
        for entry in entries.iter().take(Self::MAX_ENTRIES) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            out.push(Self::candidate(entry, now));
        }
        out
    }

    pub fn candidate(entry: &HistoryEntry, now: DateTime<Utc>) -> Candidate {
        let parsed = Url::parse(&entry.url).ok();
        let host = parsed
            .as_ref()
            .map(Self::display_host)
            .unwrap_or_else(|| entry.url.clone());
        let trimmed_title = entry.title.trim();
        let title = if trimmed_title.is_empty() {
            host.clone()
        } else {
            trimmed_title.to_string()
        };
        let age_days = ((now - entry.last_visit).num_milliseconds() as f64 / 86_400_000.0).max(0.0);
        let mut keywords: Vec<String> = [
            "link", "links", "page", "site", "website", "url", "tab", "tabs", "visited", "history",
            "browser", "chrome", "firefox", "web",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        keywords.extend(Self::host_words(&host));
        if let Some(ref u) = parsed {
            for tok in Fuzzy::tokens(u.path()) {
                if tok.chars().count() >= 3 {
                    keywords.push(tok);
                }
            }
        }
        if age_days < 1.0 {
            keywords.extend(["recent", "latest", "today"].map(ToString::to_string));
        }

        let mut cand = Candidate::new(
            format!("url:{}", entry.url),
            title,
            format!("{host} · {}", Self::recency(age_days)),
            ActionKind::OpenUrl,
            keywords,
            Payload::Url {
                url: entry.url.clone(),
            },
        );
        cand.age_days = Some(age_days);
        cand.visited_at = Some(entry.last_visit);
        cand.visit_count = Some(entry.visit_count);
        cand
    }

    pub fn display_host(url: &Url) -> String {
        let host = url.host_str().unwrap_or(url.as_str());
        host.strip_prefix("www.").unwrap_or(host).to_string()
    }

    pub fn host_words(host: &str) -> Vec<String> {
        let parts: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
        if parts.len() < 2 {
            return parts.into_iter().map(ToString::to_string).collect();
        }
        let mut out: Vec<String> = parts[..parts.len() - 1]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        out.push(format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]));
        out
    }

    pub fn recency(age_days: f64) -> String {
        LocalIndex::recency(age_days).replace("modified", "visited")
    }
}

pub fn stamps(database: &Path) -> Vec<Option<FileStamp>> {
    let base = database.to_string_lossy();
    ["", "-wal", "-journal"]
        .iter()
        .map(|suf| file_stamp(&PathBuf::from(format!("{base}{suf}"))).ok().flatten())
        .collect()
}

fn file_stamp(path: &Path) -> Result<Option<FileStamp>, ()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(());
            }
            Ok(Some(FileStamp {
                inode: meta.ino(),
                size: meta.size(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn newest_first(lhs: &HistoryEntry, rhs: &HistoryEntry) -> std::cmp::Ordering {
    rhs.last_visit
        .cmp(&lhs.last_visit)
        .then_with(|| lhs.url.cmp(&rhs.url))
}

fn query_result(
    path: &Path,
    kind: BrowserKind,
    now: DateTime<Utc>,
    recover_snapshot: bool,
    cancel: &AtomicBool,
) -> (Vec<HistoryEntry>, bool) {
    if cancel.load(Ordering::Relaxed) {
        return (Vec::new(), false);
    }
    let flags = if recover_snapshot {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let conn = match Connection::open_with_flags(path, flags) {
        Ok(c) => c,
        Err(e) => return (Vec::new(), is_locked_error(&e)),
    };
    let _ = conn.busy_timeout(Duration::from_millis(50));
    let deadline = Instant::now() + Duration::from_secs(2);

    if recover_snapshot {
        let ok: Result<String, _> = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0));
        if ok.as_deref() != Ok("ok") {
            return (Vec::new(), false);
        }
    }

    let oldest = now - chrono::Duration::seconds((BrowserHistory::MAX_AGE_DAYS * 86_400.0) as i64);
    let (sql, oldest_ts, now_ts) = match kind {
        BrowserKind::Chromium => (
            "SELECT url, title, last_visit_time, visit_count FROM urls
             WHERE last_visit_time > ?1 AND last_visit_time <= ?2 AND hidden = 0
               AND (url LIKE 'https://_%' OR url LIKE 'http://_%')
             ORDER BY last_visit_time DESC, url ASC LIMIT ?3",
            BrowserHistory::chrome_time_from_date(oldest),
            BrowserHistory::chrome_time_from_date(now),
        ),
        BrowserKind::Firefox => (
            "SELECT url, COALESCE(title, ''), last_visit_date, visit_count FROM moz_places
             WHERE last_visit_date > ?1 AND last_visit_date <= ?2 AND hidden = 0
               AND (url LIKE 'https://_%' OR url LIKE 'http://_%')
             ORDER BY last_visit_date DESC, url ASC LIMIT ?3",
            BrowserHistory::firefox_time_from_date(oldest),
            BrowserHistory::firefox_time_from_date(now),
        ),
    };

    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(e) => return (Vec::new(), is_locked_error(&e)),
    };

    let mut rows = match stmt.query((oldest_ts, now_ts, BrowserHistory::MAX_ENTRIES as i64)) {
        Ok(r) => r,
        Err(e) => return (Vec::new(), is_locked_error(&e)),
    };

    let mut entries = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return (Vec::new(), false);
        }
        match rows.next() {
            Ok(Some(row)) => {
                let raw_url: String = match row.get(0) {
                    Ok(u) => u,
                    Err(_) => continue,
                };
                let Ok(parsed) = Url::parse(&raw_url) else {
                    continue;
                };
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host_str().is_none_or(|h| h.is_empty())
                {
                    continue;
                }
                let title: String = row.get(1).unwrap_or_default();
                let ts: i64 = row.get(2).unwrap_or(0);
                let visits: i64 = row.get(3).unwrap_or(0);
                let last_visit = match kind {
                    BrowserKind::Chromium => BrowserHistory::date_from_chrome_time(ts),
                    BrowserKind::Firefox => BrowserHistory::date_from_firefox_time(ts),
                };
                entries.push(HistoryEntry {
                    url: raw_url,
                    title,
                    last_visit,
                    visit_count: visits.max(0) as u64,
                });
            }
            Ok(None) => break,
            Err(e) => return (Vec::new(), is_locked_error(&e)),
        }
    }
    (entries, false)
}

fn is_locked_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked,
                ..
            },
            _
        )
    )
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
