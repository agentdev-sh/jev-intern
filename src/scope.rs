use std::collections::HashSet;

use crate::candidate::{ActionKind, Candidate, Payload};
use crate::fuzzy::Fuzzy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchScope {
    All,
    Files,
    Apps,
    Links,
    Workspaces,
}

impl SearchScope {
    pub const ALL: [SearchScope; 5] = [
        SearchScope::All,
        SearchScope::Files,
        SearchScope::Apps,
        SearchScope::Links,
        SearchScope::Workspaces,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SearchScope::All => "All",
            SearchScope::Files => "Files",
            SearchScope::Apps => "Apps",
            SearchScope::Links => "Links",
            SearchScope::Workspaces => "Workspaces",
        }
    }

    pub fn includes(self, candidate: &Candidate) -> bool {
        match self {
            SearchScope::All => true,
            SearchScope::Files => {
                matches!(candidate.payload, Payload::File { .. })
                    && candidate.kind == ActionKind::OpenFile
            }
            SearchScope::Apps => {
                matches!(candidate.payload, Payload::App { .. })
                    && candidate.kind == ActionKind::OpenApp
            }
            SearchScope::Links => {
                matches!(candidate.payload, Payload::Url { .. })
                    && candidate.kind == ActionKind::OpenUrl
            }
            SearchScope::Workspaces => {
                matches!(candidate.payload, Payload::Group { .. })
                    && candidate.id.starts_with("workspace:")
            }
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileRecency {
    Modified,
    Opened,
    Added,
}

impl FileRecency {
    pub fn from_query(query: &str) -> Self {
        let words: HashSet<String> = Fuzzy::tokens(query).into_iter().collect();
        if ["opened", "used", "working", "worked"]
            .iter()
            .any(|w| words.contains(*w))
        {
            FileRecency::Opened
        } else if ["downloaded", "download", "added"]
            .iter()
            .any(|w| words.contains(*w))
        {
            FileRecency::Added
        } else {
            FileRecency::Modified
        }
    }

    pub fn raw_value(self) -> &'static str {
        match self {
            FileRecency::Modified => "modified",
            FileRecency::Opened => "opened",
            FileRecency::Added => "added",
        }
    }
}
