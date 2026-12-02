use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use url::Url;

use crate::candidate::{ActionKind, Candidate, Payload};
use crate::calculator::Calculator;
use crate::fuzzy::{Document, Fuzzy, Query};
use crate::jev_questions::JevJudgment;
use crate::scope::{FileRecency, SearchScope};
use crate::time_window::TimeWindow;

/// One row in the results list.
#[derive(Debug, Clone, PartialEq)]
pub struct RankedHit {
    pub candidate: Candidate,
    pub fuzzy: f64,
    /// Jev's probability that this candidate is the intended target; None when Jev did not answer.
    pub jev_probability: Option<f64>,
    /// Jev's probability that this candidate fits the description in the query on its own.
    pub match_probability: Option<f64>,
    /// True when the row belongs to the set the group row would open.
    pub in_set: bool,
    pub score: f64,
}

impl RankedHit {
    pub fn id(&self) -> &str {
        &self.candidate.id
    }

    pub fn is_group(&self) -> bool {
        matches!(self.candidate.payload, Payload::Group { .. })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Prefiltered {
    pub candidates: Vec<Candidate>,
    pub fuzzy: HashMap<String, f64>,
    pub window: Option<TimeWindow>,
}

/// A candidate with its searchable text tokenized once, so each keystroke only compares.
#[derive(Debug, Clone)]
pub struct Entry {
    pub candidate: Candidate,
    pub document: Document,
}

impl Entry {
    pub fn new(candidate: Candidate) -> Self {
        let document = Document::new(&candidate);
        Self {
            candidate,
            document,
        }
    }
}

fn file_types_map() -> &'static HashMap<&'static str, &'static [&'static str]> {
    static MAP: OnceLock<HashMap<&'static str, &'static [&'static str]>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m: HashMap<&'static str, &'static [&'static str]> = HashMap::new();
        m.insert("pdf", &["pdf"]);
        m.insert("paper", &["pdf"]);
        m.insert("image", &["png", "jpg", "jpeg", "gif", "heic", "webp", "svg", "avif"]);
        m.insert("picture", &["png", "jpg", "jpeg", "gif", "heic", "webp", "svg"]);
        m.insert("photo", &["png", "jpg", "jpeg", "gif", "heic", "webp"]);
        m.insert("screenshot", &["png", "jpg", "jpeg", "heic", "webp"]);
        m.insert("video", &["mov", "mp4", "m4v", "mkv", "webm"]);
        m.insert("movie", &["mov", "mp4", "m4v", "mkv", "webm"]);
        m.insert("spreadsheet", &["csv", "xlsx", "xls", "numbers", "ods"]);
        m.insert("presentation", &["ppt", "pptx", "key", "odp"]);
        m.insert("deck", &["ppt", "pptx", "key", "odp"]);
        m.insert("archive", &["zip", "tar", "gz", "bz2", "xz", "zst", "7z"]);
        m.insert("installer", &["dmg", "pkg", "deb", "rpm", "appimage", "flatpak"]);
        m
    })
}

fn file_extensions_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        let mut s: HashSet<&'static str> = file_types_map()
            .values()
            .flat_map(|exts| exts.iter().copied())
            .collect();
        for ext in [
            "doc", "docx", "odt", "rtf", "rtfd", "txt", "md", "swift", "rs", "toml", "json",
            "app", "html", "css", "js", "ts", "py", "rb", "sh", "yml", "yaml", "xml", "plist",
            "desktop",
        ] {
            s.insert(ext);
        }
        s
    })
}

const RECENCY_WORDS: &[&str] = &[
    "latest",
    "newest",
    "recent",
    "recently",
    "most",
    "downloaded",
    "download",
    "added",
    "opened",
    "used",
    "modified",
    "edited",
    "visited",
];

const FILE_WORDS: &[&str] = &["file", "files", "document", "documents"];
const LINK_WORDS: &[&str] = &["link", "links", "page", "pages", "site", "sites"];

/// Deterministic prefilter and ranking. Jev only ever sees the output of `prefilter`.
pub struct Ranker;

impl Ranker {
    pub const PREFILTER_LIMIT: usize = 13;
    pub const WINDOWED_PREFILTER_LIMIT: usize = 30;
    pub const MINIMUM_FUZZY: f64 = 0.15;
    pub const WINDOWED_MINIMUM_FUZZY: f64 = 0.05;
    pub const WEB_SEARCH_ID: &'static str = "web:search";
    pub const CALCULATION_ID: &'static str = "calc:result";
    pub const GROUP_ID: &'static str = "group:all";

    pub const MAXIMUM_BOOST: f64 = 0.35;
    pub const ALIAS_BOOST: f64 = 0.30;

    pub const SET_THRESHOLD: f64 = 0.50;
    pub const MEMBER_THRESHOLD: f64 = 0.60;
    pub const OFFER_THRESHOLD: f64 = 0.15;
    pub const MINIMUM_SET_SIZE: usize = 2;
    pub const MAXIMUM_SET_SIZE: usize = 25;

    pub const TARGET_WEIGHT: f64 = 0.65;
    pub const ACTION_WEIGHT: f64 = 0.20;
    pub const FUZZY_WEIGHT: f64 = 0.15;
    pub const SET_MEMBER_WEIGHT: f64 = 0.25;
    pub const STALE_WEIGHT: f64 = 0.50;

    pub fn prefilter_candidates(
        query: &str,
        index: &[Candidate],
        now: DateTime<Utc>,
        scope: SearchScope,
        boosts: &HashMap<String, f64>,
    ) -> Prefiltered {
        let entries: Vec<Entry> = index.iter().cloned().map(Entry::new).collect();
        Self::prefilter(query, &entries, now, scope, boosts)
    }

    pub fn prefilter(
        query: &str,
        entries: &[Entry],
        now: DateTime<Utc>,
        scope: SearchScope,
        boosts: &HashMap<String, f64>,
    ) -> Prefiltered {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Prefiltered {
                candidates: Vec::new(),
                fuzzy: HashMap::new(),
                window: None,
            };
        }
        let window = TimeWindow::parse(trimmed, now);
        let match_query = window
            .as_ref()
            .map(|w| w.remainder.trim())
            .unwrap_or(trimmed);
        let full_query = Query::new(trimmed);
        let words = Fuzzy::tokens(match_query);
        let ft_map = file_types_map();

        let mut type_words: HashSet<String> = HashSet::new();
        let mut extensions: HashSet<&'static str> = HashSet::new();
        for w in &words {
            let sing = singular(w);
            if let Some(exts) = ft_map.get(sing) {
                type_words.insert(w.clone());
                extensions.extend(exts.iter().copied());
            }
        }
        let word_set: HashSet<&str> = words.iter().map(String::as_str).collect();
        let wants_files = !extensions.is_empty()
            || (FILE_WORDS.iter().any(|w| word_set.contains(w)) && !word_set.contains("hidden"));
        let wants_links = !wants_files && LINK_WORDS.iter().any(|w| word_set.contains(w));
        let has_recency =
            window.is_some() || RECENCY_WORDS.iter().any(|w| word_set.contains(w));
        let structured = wants_files || wants_links || has_recency;

        let sw = crate::fuzzy::stopwords();
        let mut descriptive_words: Vec<String> = if structured {
            words
                .iter()
                .filter(|w| {
                    let s = w.as_str();
                    !sw.contains(s)
                        && !type_words.contains(s)
                        && !RECENCY_WORDS.contains(&s)
                        && !FILE_WORDS.contains(&s)
                        && !LINK_WORDS.contains(&s)
                })
                .cloned()
                .collect()
        } else {
            words.clone()
        };
        if structured {
            if let (Some(last_desc), Some(last_word)) = (descriptive_words.last(), words.last()) {
                if last_desc == last_word && Fuzzy::is_stopword_prefix(last_desc) {
                    descriptive_words.pop();
                }
            }
        }
        let prepared = Query::new(&descriptive_words.join(" "));
        let window_only = window.is_some() && descriptive_words.is_empty();
        let limit = if window.is_none() {
            Self::PREFILTER_LIMIT
        } else {
            Self::WINDOWED_PREFILTER_LIMIT
        };
        let floor = if window.is_none() {
            Self::MINIMUM_FUZZY
        } else {
            Self::WINDOWED_MINIMUM_FUZZY
        };

        let recency = FileRecency::from_query(trimmed);
        let mut scored: Vec<(Candidate, f64, f64)> = Vec::with_capacity(entries.len().min(256));

        for entry in entries {
            if !scope.includes(&entry.candidate) {
                continue;
            }
            let candidate = &entry.candidate;
            let lexical = Fuzzy::score(&prepared, &entry.document, Some(&full_query));
            if lexical < 1.0 {
                if wants_files && !SearchScope::Files.includes(candidate) {
                    continue;
                }
                if wants_links && !SearchScope::Links.includes(candidate) {
                    continue;
                }
                if !extensions.is_empty() {
                    let ext = candidate
                        .file_path()
                        .and_then(|p| p.extension())
                        .and_then(|e| e.to_str())
                        .map(str::to_lowercase)
                        .unwrap_or_default();
                    if !extensions.contains(ext.as_str()) {
                        continue;
                    }
                }
            }
            let age = candidate.age(recency, now);
            if lexical < 1.0 {
                if recency == FileRecency::Opened
                    && SearchScope::Files.includes(candidate)
                    && age.is_none()
                {
                    continue;
                }
                if has_recency && age.is_some_and(|a| a < 0.0) {
                    continue;
                }
                if let Some(ref win) = window {
                    if let Some(a) = age {
                        if !win.contains(a, now) {
                            continue;
                        }
                    } else if SearchScope::Files.includes(candidate)
                        || SearchScope::Links.includes(candidate)
                    {
                        continue;
                    }
                }
            }
            let supplied_boost = boosts.get(&candidate.id).copied().unwrap_or(0.0);
            let boost = if supplied_boost.is_finite() {
                supplied_boost.clamp(0.0, Self::MAXIMUM_BOOST)
            } else {
                0.0
            };
            let score = if structured && descriptive_words.is_empty() && lexical < 1.0 {
                if (window_only || has_recency) && age.is_none() {
                    continue;
                }
                0.8
            } else {
                if lexical <= 0.0 && boost < Self::ALIAS_BOOST {
                    continue;
                }
                let relevance = lexical.max(if boost >= Self::ALIAS_BOOST { 0.7 } else { 0.0 });
                if lexical == 1.0 {
                    1.0
                } else {
                    (relevance + boost).min(0.99)
                }
            };
            if score >= floor {
                scored.push((candidate.clone(), score, age.unwrap_or(f64::INFINITY)));
            }
        }

        scored.sort_by(|lhs, rhs| {
            rhs.1
                .total_cmp(&lhs.1)
                .then_with(|| lhs.2.total_cmp(&rhs.2))
                .then_with(|| lhs.0.title.cmp(&rhs.0.title))
                .then_with(|| lhs.0.id.cmp(&rhs.0.id))
        });

        if !has_recency {
            Self::prefer_hubs(&mut scored);
        }

        let mut candidates = Vec::new();
        let mut fuzzy = HashMap::new();

        if scope == SearchScope::All {
            if let Some(eval) = Calculator::evaluate(trimmed) {
                let formatted = eval.formatted();
                let calc = Candidate::new(
                    Self::CALCULATION_ID,
                    format!("= {formatted}"),
                    format!("{} · Enter copies the result", eval.expression),
                    ActionKind::Calculate,
                    Vec::new(),
                    Payload::Calculation {
                        expression: eval.expression,
                        result: formatted,
                    },
                );
                fuzzy.insert(calc.id.clone(), 0.95);
                candidates.push(calc);
            }
        }

        let mut seen: HashSet<String> = candidates.iter().map(|c| c.id.clone()).collect();
        let mut retained = 0usize;
        for (cand, score, _) in scored {
            if !seen.insert(cand.id.clone()) {
                continue;
            }
            if retained >= limit {
                break;
            }
            fuzzy.insert(cand.id.clone(), score);
            candidates.push(cand);
            retained += 1;
        }

        if scope == SearchScope::All || scope == SearchScope::Links {
            if let Some(url) = Self::direct_url(trimmed) {
                let has_exact_non_url = candidates
                    .iter()
                    .any(|c| c.kind != ActionKind::OpenUrl && fuzzy.get(&c.id) == Some(&1.0));
                if !has_exact_non_url {
                    let id = format!("url:{}", url.as_str());
                    candidates.retain(|c| c.id != id);
                    candidates.insert(
                        0,
                        Candidate::new(
                            id.clone(),
                            url.as_str(),
                            "Open website",
                            ActionKind::OpenUrl,
                            Vec::new(),
                            Payload::Url {
                                url: url.as_str().to_string(),
                            },
                        ),
                    );
                    fuzzy.insert(id, 1.0);
                }
            }
            let web = Candidate::new(
                Self::WEB_SEARCH_ID,
                format!("Search the web for “{trimmed}”"),
                "Opens your default browser",
                ActionKind::WebSearch,
                Vec::new(),
                Payload::WebSearch {
                    query: trimmed.to_string(),
                },
            );
            fuzzy.insert(web.id.clone(), 0.1);
            candidates.push(web);
        }

        Prefiltered {
            candidates,
            fuzzy,
            window,
        }
    }

    fn prefer_hubs(scored: &mut [(Candidate, f64, f64)]) {
        let slots: Vec<usize> = scored
            .iter()
            .enumerate()
            .filter_map(|(i, item)| matches!(item.0.payload, Payload::Url { .. }).then_some(i))
            .collect();
        if slots.len() <= 1 {
            return;
        }
        let mut links: Vec<(Candidate, f64, f64)> =
            slots.iter().map(|&i| scored[i].clone()).collect();
        links.sort_by(|lhs, rhs| {
            rhs.1
                .total_cmp(&lhs.1)
                .then_with(|| Self::depth(&lhs.0).cmp(&Self::depth(&rhs.0)))
                .then_with(|| {
                    rhs.0
                        .visit_count
                        .unwrap_or(0)
                        .cmp(&lhs.0.visit_count.unwrap_or(0))
                })
                .then_with(|| lhs.2.total_cmp(&rhs.2))
                .then_with(|| lhs.0.title.cmp(&rhs.0.title))
                .then_with(|| lhs.0.id.cmp(&rhs.0.id))
        });
        for (slot, link) in slots.into_iter().zip(links) {
            scored[slot] = link;
        }
    }

    /// How far a link is from its site's front door: path segments, plus two for a query string
    /// and one for a fragment.
    pub fn depth(candidate: &Candidate) -> usize {
        let Payload::Url { url } = &candidate.payload else {
            return 0;
        };
        let Ok(parsed) = Url::parse(url) else {
            return 0;
        };
        let segments = parsed
            .path_segments()
            .map(|s| s.filter(|seg| !seg.is_empty()).count())
            .unwrap_or(0);
        segments
            + if parsed.query().is_some() { 2 } else { 0 }
            + if parsed.fragment().is_some() { 1 } else { 0 }
    }

    pub fn direct_url(text: &str) -> Option<Url> {
        if text.chars().any(char::is_whitespace) {
            return None;
        }
        let explicit = text.contains("://");
        let candidate_str = if explicit {
            text.to_string()
        } else {
            format!("https://{text}")
        };
        let parsed = Url::parse(&candidate_str).ok()?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return None;
        }
        let host = parsed.host_str()?;
        if host.is_empty() {
            return None;
        }
        if let Some(port) = parsed.port() {
            if port == 0 {
                return None;
            }
        }
        if !explicit {
            let labels: Vec<&str> = host.split('.').collect();
            if labels.len() < 2 || labels.iter().any(|l| l.is_empty()) {
                return None;
            }
            let suffix = *labels.last()?;
            if suffix.len() < 2
                || !suffix.chars().all(|c| c.is_ascii_alphabetic())
                || file_extensions_set().contains(suffix.to_lowercase().as_str())
            {
                return None;
            }
        }
        Some(parsed)
    }

    pub fn is_exact_name(hit: &RankedHit) -> bool {
        hit.fuzzy == 1.0
            && (hit.candidate.is_openable() || hit.candidate.kind == ActionKind::SystemToggle)
    }

    pub fn rank(
        prefiltered: &Prefiltered,
        judgment: Option<&JevJudgment>,
        fresh: bool,
    ) -> Vec<RankedHit> {
        let members = if fresh {
            Self::set_members(prefiltered, judgment)
        } else {
            HashSet::new()
        };
        let candidates = Self::unique_candidates(&prefiltered.candidates);
        let positions: HashMap<&str, usize> = candidates
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.as_str(), i))
            .collect();

        let online_weight = if let Some(j) = judgment {
            let mut probs: Vec<f64> = j.target_probabilities.values().copied().collect();
            probs.sort_by(|a, b| b.total_cmp(a));
            let lead = probs.first().copied().unwrap_or(0.0) - probs.get(1).copied().unwrap_or(0.0);
            (2.0 * j.target_confidence.max(lead)).min(1.0)
                * if fresh { 1.0 } else { Self::STALE_WEIGHT }
        } else {
            0.0
        };

        let mut hits: Vec<RankedHit> = candidates
            .iter()
            .map(|candidate| {
                let fuzzy = prefiltered.fuzzy.get(&candidate.id).copied().unwrap_or(0.0);
                let Some(j) = judgment else {
                    return RankedHit {
                        candidate: candidate.clone(),
                        fuzzy,
                        jev_probability: None,
                        match_probability: None,
                        in_set: false,
                        score: fuzzy,
                    };
                };
                let target = j.target_probabilities.get(&candidate.id).copied().unwrap_or(0.0);
                let action = j.action_probabilities.get(&candidate.kind).copied().unwrap_or(0.0);
                let m = j.match_probabilities.get(&candidate.id).copied();
                let in_set = members.contains(&candidate.id);
                let mut score = online_weight
                    * (Self::TARGET_WEIGHT * target + Self::ACTION_WEIGHT * action)
                    + (1.0 - online_weight * (1.0 - Self::FUZZY_WEIGHT)) * fuzzy;
                if in_set {
                    score += Self::SET_MEMBER_WEIGHT * j.set_probability * m.unwrap_or(0.0);
                }
                RankedHit {
                    candidate: candidate.clone(),
                    fuzzy,
                    jev_probability: Some(target),
                    match_probability: m,
                    in_set,
                    score,
                }
            })
            .collect();

        hits.sort_by(|lhs, rhs| {
            Self::is_exact_name(rhs)
                .cmp(&Self::is_exact_name(lhs))
                .then_with(|| rhs.score.total_cmp(&lhs.score))
                .then_with(|| {
                    positions
                        .get(lhs.id())
                        .copied()
                        .unwrap_or(0)
                        .cmp(&positions.get(rhs.id()).copied().unwrap_or(0))
                })
        });

        let Some(j) = judgment else {
            return hits;
        };
        if members.is_empty() {
            return hits;
        }
        let ordered: Vec<Candidate> = hits
            .iter()
            .filter(|h| members.contains(h.id()))
            .map(|h| h.candidate.clone())
            .collect();
        let group = RankedHit {
            candidate: Self::group_candidate(&ordered),
            fuzzy: 0.0,
            jev_probability: Some(j.set_probability),
            match_probability: None,
            in_set: false,
            score: j.set_probability,
        };
        if j.set_probability >= Self::SET_THRESHOLD {
            let mut reordered = Vec::with_capacity(hits.len() + 1);
            reordered.push(group);
            reordered.extend(hits.iter().filter(|h| h.in_set).cloned());
            reordered.extend(
                hits.iter()
                    .filter(|h| !h.in_set && h.id() != Self::WEB_SEARCH_ID)
                    .cloned(),
            );
            reordered.extend(hits.into_iter().filter(|h| h.id() == Self::WEB_SEARCH_ID));
            reordered
        } else {
            let insert_at = 1.min(hits.len());
            hits.insert(insert_at, group);
            hits
        }
    }

    pub fn set_members(prefiltered: &Prefiltered, judgment: Option<&JevJudgment>) -> HashSet<String> {
        let Some(j) = judgment else {
            return HashSet::new();
        };
        if j.set_probability < Self::OFFER_THRESHOLD {
            return HashSet::new();
        }
        let mut eligible: Vec<Candidate> = Self::unique_candidates(&prefiltered.candidates)
            .into_iter()
            .filter(|c| {
                c.is_openable()
                    && j.match_probabilities.get(&c.id).copied().unwrap_or(0.0)
                        >= Self::MEMBER_THRESHOLD
            })
            .collect();
        eligible.sort_by(|a, b| {
            let pa = j.match_probabilities.get(&a.id).copied().unwrap_or(0.0);
            let pb = j.match_probabilities.get(&b.id).copied().unwrap_or(0.0);
            pb.total_cmp(&pa)
        });
        if eligible.len() < Self::MINIMUM_SET_SIZE {
            return HashSet::new();
        }
        eligible
            .into_iter()
            .take(Self::MAXIMUM_SET_SIZE)
            .map(|c| c.id)
            .collect()
    }

    fn unique_candidates(candidates: &[Candidate]) -> Vec<Candidate> {
        let mut seen = HashSet::new();
        candidates
            .iter()
            .filter(|c| seen.insert(c.id.clone()))
            .cloned()
            .collect()
    }

    pub fn group_candidate(members: &[Candidate]) -> Candidate {
        let kinds: HashSet<ActionKind> = members.iter().map(|m| m.kind).collect();
        let kind = if kinds.len() == 1 {
            *kinds.iter().next().unwrap()
        } else {
            ActionKind::Unclear
        };
        let noun = match kind {
            ActionKind::OpenUrl => "link",
            ActionKind::OpenFile => "file",
            ActionKind::OpenApp => "app",
            _ => "item",
        };
        let names = members
            .iter()
            .take(3)
            .map(|m| m.title.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let more = if members.len() > 3 {
            format!(" and {} more", members.len() - 3)
        } else {
            String::new()
        };
        let title = if members.len() == 1 {
            format!("Open 1 {noun}")
        } else {
            format!("Open all {} {noun}s", members.len())
        };
        Candidate::new(
            Self::GROUP_ID,
            title,
            format!("{names}{more}"),
            kind,
            Vec::new(),
            Payload::Group {
                members: members.to_vec(),
            },
        )
    }
}

fn singular(word: &str) -> &str {
    word.strip_suffix('s').unwrap_or(word)
}
