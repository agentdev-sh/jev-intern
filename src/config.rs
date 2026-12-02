use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::personal_library::write_atomic_json;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub typesafe_api_key: String,
    #[serde(default = "default_true")]
    pub include_deep_search: bool,
    #[serde(default = "default_true")]
    pub include_browser_history: bool,
    #[serde(default)]
    pub local_only: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            typesafe_api_key: String::new(),
            include_deep_search: true,
            include_browser_history: true,
            local_only: false,
        }
    }
}

impl Settings {
    pub fn standard_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("intern")
            .join("settings.json")
    }

    pub fn load_default() -> Self {
        Self::load(&Self::standard_path())
    }

    pub fn load(path: &PathBuf) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save_default(&self) -> std::io::Result<()> {
        self.save(&Self::standard_path())
    }

    pub fn save(&self, path: &PathBuf) -> std::io::Result<()> {
        write_atomic_json(path, self, 0o600)
    }
}
