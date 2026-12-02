use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

use crate::candidate::{ActionKind, Candidate, Payload};
use crate::fuzzy::Fuzzy;
use crate::local_index::LocalIndex;
use crate::ranker::{RankedHit, Ranker};
use crate::scope::SearchScope;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryRecord {
    pub candidate: Candidate,
    #[serde(default)]
    pub count: u32,
    #[serde(default)]
    pub last_opened: Option<DateTime<Utc>>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub queries: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub members: Vec<Candidate>,
}

impl Workspace {
    pub fn candidate(&self) -> Candidate {
        let preview = self
            .members
            .iter()
            .take(3)
            .map(|m| m.title.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut keywords = vec![
            "workspace".to_string(),
            "project".to_string(),
            "session".to_string(),
        ];
        keywords.extend(self.members.iter().map(|m| m.title.clone()));
        Candidate::new(
            self.id.clone(),
            self.name.clone(),
            format!("{} items · {preview} · Saved workspace", self.members.len()),
            ActionKind::OpenFile,
            keywords,
            Payload::Group {
                members: self.members.clone(),
            },
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LibrarySnapshot {
    #[serde(default)]
    pub records: HashMap<String, LibraryRecord>,
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
}

pub struct PersonalLibrary {
    pub snapshot: LibrarySnapshot,
    path: Option<PathBuf>,
}

impl PersonalLibrary {
    pub fn standard_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("intern")
            .join("library.json")
    }

    pub fn load_default() -> Self {
        Self::load(Some(Self::standard_path()))
    }

    pub fn in_memory() -> Self {
        Self {
            snapshot: LibrarySnapshot::default(),
            path: None,
        }
    }

    pub fn load(path: Option<PathBuf>) -> Self {
        let decoded = path
            .as_deref()
            .and_then(|p| fs::read(p).ok())
            .and_then(|data| Self::decode_lossy(&data))
            .unwrap_or_default();
        let sanitized = Self::sanitize(&decoded);
        let mut lib = Self {
            snapshot: sanitized.clone(),
            path,
        };
        if sanitized != decoded {
            lib.save();
        }
        lib
    }

    fn decode_lossy(data: &[u8]) -> Option<LibrarySnapshot> {
        let val: serde_json::Value = serde_json::from_slice(data).ok()?;
        let obj = val.as_object()?;
        let mut records = HashMap::new();
        if let Some(recs) = obj.get("records").and_then(|v| v.as_object()) {
            for (k, v) in recs {
                if let Ok(rec) = serde_json::from_value::<LibraryRecord>(v.clone()) {
                    records.insert(k.clone(), rec);
                }
            }
        }
        let mut workspaces = Vec::new();
        if let Some(ws) = obj.get("workspaces").and_then(|v| v.as_array()) {
            for v in ws {
                if let Ok(w) = serde_json::from_value::<Workspace>(v.clone()) {
                    workspaces.push(w);
                }
            }
        }
        Some(LibrarySnapshot {
            records,
            workspaces,
        })
    }

    pub fn is_pinned(&self, candidate: &Candidate) -> bool {
        self.snapshot
            .records
            .get(&candidate.id)
            .is_some_and(|r| r.pinned)
    }

    pub fn toggle_pin(&mut self, candidate: &Candidate) {
        let Some(persisted) = self.persistable_candidate(candidate) else {
            return;
        };
        let entry = self
            .snapshot
            .records
            .entry(persisted.id.clone())
            .or_insert_with(|| LibraryRecord {
                candidate: persisted.clone(),
                count: 0,
                last_opened: None,
                pinned: false,
                queries: Vec::new(),
            });
        entry.candidate = persisted;
        entry.pinned = !entry.pinned;
        self.save();
    }

    pub fn record(&mut self, candidate: &Candidate, query: &str, now: DateTime<Utc>) {
        if let Payload::Group { members } = &candidate.payload {
            for member in members {
                self.record(member, "", now);
            }
            if !candidate.id.starts_with("workspace:") {
                return;
            }
        }
        let Some(persisted) = self.persistable_candidate(candidate) else {
            return;
        };
        let entry = self
            .snapshot
            .records
            .entry(persisted.id.clone())
            .or_insert_with(|| LibraryRecord {
                candidate: persisted.clone(),
                count: 0,
                last_opened: None,
                pinned: false,
                queries: Vec::new(),
            });
        entry.candidate = persisted;
        entry.count = entry.count.saturating_add(1).min(1_000_000);
        entry.last_opened = Some(now);
        let normalized = Self::normalize(query);
        if !normalized.is_empty() {
            entry.queries.retain(|q| q != &normalized);
            entry.queries.insert(0, normalized);
            entry.queries.truncate(8);
        }
        self.save();
    }

    pub fn save_workspace(&mut self, name: &str, members: &[Candidate]) -> bool {
        let name = name.trim();
        let mut seen = HashSet::new();
        let members: Vec<Candidate> = members
            .iter()
            .filter(|m| Self::is_safe(m) && seen.insert(m.id.clone()))
            .cloned()
            .collect();
        if name.is_empty()
            || members.len() < 2
            || members.len() > Ranker::MAXIMUM_SET_SIZE
            || self.snapshot.workspaces.len() >= 20
        {
            return false;
        }
        let trimmed_name: String = name.chars().take(80).collect();
        self.snapshot.workspaces.push(Workspace {
            id: format!("workspace:{}", Uuid::new_v4()),
            name: trimmed_name,
            members,
        });
        self.save();
        true
    }

    pub fn delete_workspace(&mut self, id: &str) {
        self.snapshot.workspaces.retain(|w| w.id != id);
        self.snapshot.records.remove(id);
        self.save();
    }

    pub fn clear_history(&mut self) {
        self.snapshot.records.retain(|_, r| r.pinned);
        for rec in self.snapshot.records.values_mut() {
            rec.count = 0;
            rec.last_opened = None;
            rec.queries.clear();
        }
        self.save();
    }

    pub fn candidates(&self, now: DateTime<Utc>) -> Vec<Candidate> {
        let mut items = Vec::new();
        for rec in self.snapshot.records.values() {
            if rec.candidate.id.starts_with("workspace:") {
                continue;
            }
            if let Some(path) = rec.candidate.file_path() {
                if !path.exists() {
                    continue;
                }
                if rec.candidate.kind == ActionKind::OpenFile {
                    let folder = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    let mut fresh = LocalIndex::file_candidate(path, folder, now, None);
                    let opened = [rec.candidate.last_opened_at, rec.last_opened]
                        .into_iter()
                        .flatten()
                        .max();
                    if let Some(date) = opened {
                        let age_days = ((now - date).num_milliseconds() as f64 / 86_400_000.0).max(0.0);
                        fresh.subtitle.push_str(" · ");
                        fresh.subtitle.push_str(
                            &LocalIndex::recency(age_days).replace("modified", "opened"),
                        );
                    }
                    fresh.last_opened_at = opened;
                    fresh.added_at = fresh.added_at.or(rec.candidate.added_at);
                    items.push(fresh);
                    continue;
                }
            }
            items.push(Self::without_historical_age(&rec.candidate));
        }
        for ws in &self.snapshot.workspaces {
            items.push(Self::without_historical_age(&ws.candidate()));
        }
        items
    }

    pub fn home(&self, candidates: &[Candidate], scope: SearchScope) -> Vec<RankedHit> {
        let mut filtered: Vec<Candidate> = candidates
            .iter()
            .filter(|c| {
                scope.includes(c)
                    && (self.snapshot.records.contains_key(&c.id)
                        || c.id.starts_with("workspace:"))
            })
            .cloned()
            .collect();
        filtered.sort_by(|a, b| {
            let lhs = self.snapshot.records.get(&a.id);
            let rhs = self.snapshot.records.get(&b.id);
            let lhs_pinned = lhs.is_some_and(|r| r.pinned);
            let rhs_pinned = rhs.is_some_and(|r| r.pinned);
            rhs_pinned
                .cmp(&lhs_pinned)
                .then_with(|| {
                    rhs.and_then(|r| r.last_opened)
                        .cmp(&lhs.and_then(|r| r.last_opened))
                })
                .then_with(|| a.title.cmp(&b.title))
        });
        filtered
            .into_iter()
            .take(8)
            .map(|candidate| RankedHit {
                candidate,
                fuzzy: 0.0,
                jev_probability: None,
                match_probability: None,
                in_set: false,
                score: 0.0,
            })
            .collect()
    }

    pub fn boosts(&self, query: &str, now: DateTime<Utc>) -> HashMap<String, f64> {
        let normalized = Self::normalize(query);
        self.snapshot
            .records
            .iter()
            .map(|(id, record)| {
                if !normalized.is_empty() && record.queries.contains(&normalized) {
                    return (id.clone(), Ranker::MAXIMUM_BOOST);
                }
                let age = record
                    .last_opened
                    .map(|dt| (now - dt).num_milliseconds() as f64 / 86_400_000.0)
                    .unwrap_or(10_000.0);
                let mut boost = (if record.pinned { 0.04 } else { 0.0 })
                    + 0.06 * (-age.max(0.0) / 7.0).exp()
                    + ((record.count as f64) * 0.005).min(0.04);
                if normalized.chars().count() >= 2
                    && record.queries.iter().any(|q| {
                        !q.contains(' ')
                            && q.starts_with(&normalized)
                            && q.chars().count() <= normalized.chars().count() + 6
                    })
                {
                    boost = boost.max(0.25);
                }
                (id.clone(), boost)
            })
            .collect()
    }

    pub fn normalize(query: &str) -> String {
        let normalized = Fuzzy::tokens(query).join(" ");
        if normalized.chars().count() <= 160 {
            normalized
        } else {
            String::new()
        }
    }

    fn sanitize(decoded: &LibrarySnapshot) -> LibrarySnapshot {
        let mut ws_ids = HashSet::new();
        let mut workspaces = Vec::new();
        for ws in &decoded.workspaces {
            if workspaces.len() >= 20 {
                break;
            }
            if !ws.id.starts_with("workspace:") || !ws_ids.insert(ws.id.clone()) {
                continue;
            }
            let name = ws.name.trim();
            let mut member_ids = HashSet::new();
            let members: Vec<Candidate> = ws
                .members
                .iter()
                .filter(|m| Self::is_safe(m) && member_ids.insert(m.id.clone()))
                .cloned()
                .collect();
            if name.is_empty() || members.len() < 2 || members.len() > Ranker::MAXIMUM_SET_SIZE {
                continue;
            }
            workspaces.push(Workspace {
                id: ws.id.clone(),
                name: name.chars().take(80).collect(),
                members,
            });
        }

        let ws_candidates: HashMap<String, Candidate> = workspaces
            .iter()
            .map(|w| (w.id.clone(), w.candidate()))
            .collect();

        let mut records: HashMap<String, LibraryRecord> = HashMap::new();
        for original in decoded.records.values() {
            let mut rec = original.clone();
            if rec.candidate.id.starts_with("workspace:") {
                let Some(ws_cand) = ws_candidates.get(&rec.candidate.id) else {
                    continue;
                };
                rec.candidate = ws_cand.clone();
            } else if !Self::is_safe(&rec.candidate) {
                continue;
            }
            rec.count = rec.count.min(1_000_000);
            rec.queries = dedup_queries(rec.queries.iter().map(|q| Self::normalize(q)));
            if let Some(existing) = records.get(&rec.candidate.id) {
                rec.pinned = rec.pinned || existing.pinned;
                rec.count = rec.count.saturating_add(existing.count).min(1_000_000);
                rec.last_opened = [rec.last_opened, existing.last_opened]
                    .into_iter()
                    .flatten()
                    .max();
                rec.queries = dedup_queries(
                    rec.queries
                        .iter()
                        .chain(existing.queries.iter())
                        .cloned(),
                );
            }
            records.insert(rec.candidate.id.clone(), rec);
        }

        let mut ordered: Vec<(String, LibraryRecord)> = records.into_iter().collect();
        ordered.sort_by(|a, b| {
            b.1.pinned
                .cmp(&a.1.pinned)
                .then_with(|| b.1.last_opened.cmp(&a.1.last_opened))
                .then_with(|| a.0.cmp(&b.0))
        });
        ordered.truncate(200);
        LibrarySnapshot {
            records: ordered.into_iter().collect(),
            workspaces,
        }
    }

    fn without_historical_age(candidate: &Candidate) -> Candidate {
        match &candidate.payload {
            Payload::Url { url } => {
                let host = Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(ToString::to_string))
                    .unwrap_or_default();
                let mut c = Candidate::new(
                    candidate.id.clone(),
                    candidate.title.clone(),
                    format!("{host} · Saved link"),
                    candidate.kind,
                    candidate.keywords.clone(),
                    candidate.payload.clone(),
                );
                c.visited_at = candidate.visited_at;
                c
            }
            Payload::Group { members } => {
                let mut c = candidate.clone();
                c.payload = Payload::Group {
                    members: members.iter().map(Self::without_historical_age).collect(),
                };
                c
            }
            _ => candidate.clone(),
        }
    }

    fn persistable_candidate(&self, candidate: &Candidate) -> Option<Candidate> {
        if candidate.id.starts_with("workspace:") {
            return self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.id == candidate.id)
                .map(Workspace::candidate);
        }
        Self::is_safe(candidate).then(|| candidate.clone())
    }

    pub fn is_safe(candidate: &Candidate) -> bool {
        if candidate.id.is_empty() {
            return false;
        }
        match &candidate.payload {
            Payload::App { path, .. } | Payload::File { path } => path.is_absolute(),
            Payload::Url { url } => Url::parse(url).ok().is_some_and(|u| {
                matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
            }),
            _ => false,
        }
    }

    fn save(&mut self) {
        let mut ordered: Vec<(String, LibraryRecord)> = self.snapshot.records.drain().collect();
        ordered.sort_by(|a, b| {
            b.1.pinned
                .cmp(&a.1.pinned)
                .then_with(|| b.1.last_opened.cmp(&a.1.last_opened))
                .then_with(|| a.0.cmp(&b.0))
        });
        ordered.truncate(200);
        self.snapshot.records = ordered.into_iter().collect();

        let Some(path) = self.path.as_deref() else {
            return;
        };
        let _ = write_atomic_json(path, &self.snapshot, 0o600);
    }
}

fn dedup_queries<I: IntoIterator<Item = String>>(iter: I) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for q in iter {
        if !q.is_empty() && seen.insert(q.clone()) {
            out.push(q);
            if out.len() == 8 {
                break;
            }
        }
    }
    out
}

pub fn write_atomic_json<T: Serialize>(path: &Path, value: &T, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let bytes = serde_json::to_vec(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
    fs::write(&tmp, &bytes)?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    fs::rename(&tmp, path)?;
    Ok(())
}
