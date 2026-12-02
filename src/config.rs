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
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
}

fn default_true() -> bool {
    true
}

pub const DEFAULT_DEBOUNCE_MS: u64 = 350;
pub const MIN_DEBOUNCE_MS: u64 = 50;
pub const MAX_DEBOUNCE_MS: u64 = 2_000;
pub const DEFAULT_HOTKEY: &str = "Alt+Space";

fn default_debounce_ms() -> u64 {
    DEFAULT_DEBOUNCE_MS
}

fn default_hotkey() -> String {
    DEFAULT_HOTKEY.to_string()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            typesafe_api_key: String::new(),
            include_deep_search: true,
            include_browser_history: true,
            local_only: false,
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            hotkey: DEFAULT_HOTKEY.to_string(),
        }
    }
}

impl Settings {
    pub fn clamped_debounce_ms(&self) -> u64 {
        self.debounce_ms.clamp(MIN_DEBOUNCE_MS, MAX_DEBOUNCE_MS)
    }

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
