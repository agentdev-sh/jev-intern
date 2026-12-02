use std::fs;
use std::path::PathBuf;

use crate::candidate::Candidate;
use crate::personal_library::write_atomic_json;

/// Keeps the last built index on disk so the launcher answers instantly after launch, before the
/// background rebuild finishes. Items whose files have disappeared are dropped when loading.
#[derive(Debug, Clone)]
pub struct IndexStore {
    pub path: PathBuf,
}

impl IndexStore {
    pub fn standard() -> Self {
        let base = dirs::cache_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        Self {
            path: base.join("intern").join("index.json"),
        }
    }

    pub fn load(&self) -> Option<Vec<Candidate>> {
        let data = fs::read(&self.path).ok()?;
        let candidates: Vec<Candidate> = serde_json::from_slice(&data).ok()?;
        Some(
            candidates
                .into_iter()
                .filter(|c| match c.file_path() {
                    Some(path) => path.exists(),
                    None => true,
                })
                .collect(),
        )
    }

    pub fn save(&self, candidates: &[Candidate]) {
        let _ = write_atomic_json(&self.path, &candidates, 0o600);
    }
}
