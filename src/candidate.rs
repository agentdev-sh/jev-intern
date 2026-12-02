use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::fuzzy::Fuzzy;
use crate::scope::FileRecency;

/// The kinds of action the launcher can take. The serialized strings match the Jev `action` choice options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionKind {
    #[serde(rename = "open_app")]
    OpenApp,
    #[serde(rename = "open_file")]
    OpenFile,
    #[serde(rename = "open_url")]
    OpenUrl,
    #[serde(rename = "web_search")]
    WebSearch,
    #[serde(rename = "calculate")]
    Calculate,
    #[serde(rename = "system_toggle")]
    SystemToggle,
    #[serde(rename = "run_shortcut")]
    RunShortcut,
    #[serde(rename = "unclear")]
    Unclear,
}

impl ActionKind {
    pub const ALL: [ActionKind; 8] = [
        ActionKind::OpenApp,
        ActionKind::OpenFile,
        ActionKind::OpenUrl,
        ActionKind::WebSearch,
        ActionKind::Calculate,
        ActionKind::SystemToggle,
        ActionKind::RunShortcut,
        ActionKind::Unclear,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            ActionKind::OpenApp => "open_app",
            ActionKind::OpenFile => "open_file",
            ActionKind::OpenUrl => "open_url",
            ActionKind::WebSearch => "web_search",
            ActionKind::Calculate => "calculate",
            ActionKind::SystemToggle => "system_toggle",
            ActionKind::RunShortcut => "run_shortcut",
            ActionKind::Unclear => "unclear",
        }
    }

    pub fn from_raw(value: &str) -> Option<Self> {
        match value {
            "open_app" => Some(ActionKind::OpenApp),
            "open_file" => Some(ActionKind::OpenFile),
            "open_url" => Some(ActionKind::OpenUrl),
            "web_search" => Some(ActionKind::WebSearch),
            "calculate" => Some(ActionKind::Calculate),
            "system_toggle" => Some(ActionKind::SystemToggle),
            "run_shortcut" => Some(ActionKind::RunShortcut),
            "unclear" => Some(ActionKind::Unclear),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ActionKind::OpenApp => "App",
            ActionKind::OpenFile => "File",
            ActionKind::OpenUrl => "Link",
            ActionKind::WebSearch => "Web",
            ActionKind::Calculate => "Calc",
            ActionKind::SystemToggle => "System",
            ActionKind::RunShortcut => "Script",
            ActionKind::Unclear => "?",
        }
    }

    /// One-line rubric sent to Jev for the `action` Choice question.
    pub fn rubric(self) -> &'static str {
        match self {
            ActionKind::OpenApp => "Launch or switch to an installed application.",
            ActionKind::OpenFile => "Open a document, folder or file from disk.",
            ActionKind::OpenUrl => "Open a web address or reopen a page from browser history.",
            ActionKind::WebSearch => {
                "Look something up on the web; a question or topic, not a local item."
            }
            ActionKind::Calculate => "Evaluate arithmetic, percentages or unit-free math.",
            ActionKind::SystemToggle => {
                "Change a system setting: appearance, wi-fi, focus, sleep, lock, trash, hidden files."
            }
            ActionKind::RunShortcut => "Run a user-created script or shortcut by name.",
            ActionKind::Unclear => {
                "Too little typed or too ambiguous to tell what kind of action is meant."
            }
        }
    }
}

/// Something the launcher can execute. Produced by the local index or synthesized from the query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: ActionKind,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub payload: Payload,
    /// Days since the item was last modified or visited; used to describe recency to Jev in words
    /// and to apply a time window such as "in the past 24 hours". None for timeless items.
    #[serde(default)]
    pub age_days: Option<f64>,
    #[serde(default)]
    pub modified_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_opened_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub added_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub visited_at: Option<DateTime<Utc>>,
    /// Browser visit count; a page visited often is a hub rather than one record inside it.
    #[serde(default)]
    pub visit_count: Option<u64>,
    /// Optional Freedesktop icon name or path (used by Linux desktop entries).
    #[serde(default)]
    pub icon: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Payload {
    App {
        path: PathBuf,
        #[serde(default)]
        exec: Option<String>,
        #[serde(default)]
        terminal: bool,
    },
    File {
        path: PathBuf,
    },
    Url {
        url: String,
    },
    WebSearch {
        query: String,
    },
    Calculation {
        expression: String,
        result: String,
    },
    Toggle {
        toggle: SystemToggle,
    },
    Shortcut {
        name: String,
        #[serde(default)]
        path: Option<PathBuf>,
    },
    Group {
        members: Vec<Candidate>,
    },
}

impl Candidate {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        kind: ActionKind,
        keywords: Vec<String>,
        payload: Payload,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            kind,
            keywords,
            payload,
            age_days: None,
            modified_at: None,
            last_opened_at: None,
            added_at: None,
            visited_at: None,
            visit_count: None,
            icon: None,
        }
    }

    pub fn is_openable(&self) -> bool {
        matches!(
            self.payload,
            Payload::App { .. } | Payload::File { .. } | Payload::Url { .. }
        )
    }

    pub fn file_path(&self) -> Option<&Path> {
        match &self.payload {
            Payload::App { path, .. } | Payload::File { path } => Some(path.as_path()),
            _ => None,
        }
    }

    pub fn url_str(&self) -> Option<&str> {
        match &self.payload {
            Payload::Url { url } => Some(url.as_str()),
            _ => None,
        }
    }

    pub fn age(&self, intent: FileRecency, now: DateTime<Utc>) -> Option<f64> {
        let fallback = self.age_days.filter(|d| d.is_finite());
        if let Payload::Url { .. } = &self.payload {
            if let Some(visited_at) = self.visited_at {
                let age = (now - visited_at).num_milliseconds() as f64 / 86_400_000.0;
                return age.is_finite().then_some(age);
            }
            return fallback;
        }
        let Payload::File { .. } = &self.payload else {
            return fallback;
        };
        let date = match intent {
            FileRecency::Opened => self.last_opened_at,
            FileRecency::Added => self.added_at.or(self.modified_at),
            FileRecency::Modified => self.modified_at,
        };
        if let Some(date) = date {
            let age = (now - date).num_milliseconds() as f64 / 86_400_000.0;
            return age.is_finite().then_some(age);
        }
        if intent == FileRecency::Opened {
            None
        } else {
            fallback
        }
    }

    /// Lower-cased text the fuzzy matcher searches: title words plus keywords plus app roles.
    pub fn search_terms(&self) -> Vec<String> {
        let mut terms = Fuzzy::tokens(&self.title);
        for kw in &self.keywords {
            terms.extend(Fuzzy::tokens(kw));
        }
        terms.extend(self.app_role_terms().iter().map(|s| (*s).to_string()));
        terms
    }

    pub fn app_role_terms(&self) -> &'static [&'static str] {
        let Payload::App { .. } = &self.payload else {
            return &[];
        };
        match self.title.to_lowercase().as_str() {
            "firefox" | "google chrome" | "chromium" | "brave" | "brave browser" | "vivaldi"
            | "zen" | "zen browser" | "safari" | "microsoft edge" => &["web", "browser"],
            "terminal" | "ghostty" | "alacritty" | "kitty" | "foot" | "wezterm" | "konsole"
            | "gnome terminal" | "ptyxis" => &["command", "line", "shell", "terminal"],
            "visual studio code" | "code" | "zed" | "neovim" | "vim" | "helix" | "kate" => {
                &["code", "editor"]
            }
            "files" | "nautilus" | "dolphin" | "thunar" | "nemo" | "pcmanfm" => {
                &["files", "file", "manager", "finder"]
            }
            _ => &[],
        }
    }
}

/// A fixed system toggle executed directly in code. Never by Jev.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SystemToggle {
    ToggleDarkMode,
    WifiOn,
    WifiOff,
    DoNotDisturb,
    Sleep,
    LockScreen,
    EmptyTrash,
    ShowHiddenFiles,
    HideHiddenFiles,
}

impl SystemToggle {
    pub const ALL: [SystemToggle; 9] = [
        SystemToggle::ToggleDarkMode,
        SystemToggle::WifiOn,
        SystemToggle::WifiOff,
        SystemToggle::DoNotDisturb,
        SystemToggle::Sleep,
        SystemToggle::LockScreen,
        SystemToggle::EmptyTrash,
        SystemToggle::ShowHiddenFiles,
        SystemToggle::HideHiddenFiles,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            SystemToggle::ToggleDarkMode => "toggleDarkMode",
            SystemToggle::WifiOn => "wifiOn",
            SystemToggle::WifiOff => "wifiOff",
            SystemToggle::DoNotDisturb => "doNotDisturb",
            SystemToggle::Sleep => "sleep",
            SystemToggle::LockScreen => "lockScreen",
            SystemToggle::EmptyTrash => "emptyTrash",
            SystemToggle::ShowHiddenFiles => "showHiddenFiles",
            SystemToggle::HideHiddenFiles => "hideHiddenFiles",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            SystemToggle::ToggleDarkMode => "Toggle Dark Mode",
            SystemToggle::WifiOn => "Turn Wi-Fi On",
            SystemToggle::WifiOff => "Turn Wi-Fi Off",
            SystemToggle::DoNotDisturb => "Do Not Disturb",
            SystemToggle::Sleep => "Sleep",
            SystemToggle::LockScreen => "Lock Screen",
            SystemToggle::EmptyTrash => "Empty Trash",
            SystemToggle::ShowHiddenFiles => "Show Hidden Files",
            SystemToggle::HideHiddenFiles => "Hide Hidden Files",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            SystemToggle::ToggleDarkMode => "Switch desktop appearance between light and dark",
            SystemToggle::WifiOn => "Enable the Wi-Fi radio",
            SystemToggle::WifiOff => "Disable the Wi-Fi radio",
            SystemToggle::DoNotDisturb => "Toggle notification Do Not Disturb mode",
            SystemToggle::Sleep => "Suspend this computer now",
            SystemToggle::LockScreen => "Lock the current Wayland session immediately",
            SystemToggle::EmptyTrash => "Permanently delete everything in the Trash",
            SystemToggle::ShowHiddenFiles => "Reveal dotfiles and hidden items in file dialogs",
            SystemToggle::HideHiddenFiles => "Hide dotfiles and hidden items in file dialogs",
        }
    }

    pub fn keywords(self) -> Vec<String> {
        let slice: &[&str] = match self {
            SystemToggle::ToggleDarkMode => {
                &["dark", "light", "theme", "appearance", "night", "mode"]
            }
            SystemToggle::WifiOn => &[
                "wifi", "wi-fi", "wireless", "network", "on", "enable", "connect",
            ],
            SystemToggle::WifiOff => &[
                "wifi", "wi-fi", "wireless", "network", "off", "disable", "airplane",
            ],
            SystemToggle::DoNotDisturb => {
                &["dnd", "focus", "quiet", "silence", "notifications", "mute"]
            }
            SystemToggle::Sleep => &["sleep", "nap", "rest", "suspend", "standby"],
            SystemToggle::LockScreen => &["lock", "afk", "away", "secure", "screen"],
            SystemToggle::EmptyTrash => &["trash", "bin", "delete", "clean", "purge"],
            SystemToggle::ShowHiddenFiles => {
                &["hidden", "dotfiles", "invisible", "reveal", "files", "finder"]
            }
            SystemToggle::HideHiddenFiles => {
                &["hidden", "dotfiles", "invisible", "conceal", "files", "finder"]
            }
        };
        slice.iter().map(|s| (*s).to_string()).collect()
    }

    pub fn candidate(self) -> Candidate {
        Candidate::new(
            format!("toggle:{}", self.raw_value()),
            self.title(),
            self.subtitle(),
            ActionKind::SystemToggle,
            self.keywords(),
            Payload::Toggle { toggle: self },
        )
    }
}
