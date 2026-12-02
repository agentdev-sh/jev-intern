use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use unicode_normalization::UnicodeNormalization;

use crate::candidate::{ActionKind, Candidate};

/// Fast, deterministic fuzzy matcher used to prefilter the local index before anything is sent
/// to Jev, and as the complete ranking when Jev is off or unavailable.
pub struct Fuzzy;

const STOPWORDS_SLICE: &[&str] = &[
    "the", "a", "an", "i", "my", "me", "to", "of", "that", "just", "please", "open", "launch",
    "run", "go", "show", "find", "get", "up", "it", "ve", "s", "d", "ll", "re", "m", "in", "on",
    "from", "for", "with", "all", "every", "everything", "any", "and", "was", "were", "been",
    "have", "had", "ive", "did", "about", "at", "page", "pages", "site", "sites", "stuff",
    "thing", "things", "read", "looked", "saw", "some", "those", "these", "them", "this",
    "opened", "used", "last", "edited", "modified", "working", "worked",
];

pub fn stopwords() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| STOPWORDS_SLICE.iter().copied().collect())
}

#[derive(Debug, Clone)]
pub struct Term {
    pub text: String,
    pub count: usize,
    pub bytes: Vec<u8>,
}

impl Term {
    pub fn new(text: String) -> Self {
        let count = text.chars().count();
        let bytes = text.as_bytes().to_vec();
        Self { text, count, bytes }
    }
}

#[derive(Debug, Clone)]
pub struct Query {
    pub all: Vec<String>,
    pub meaningful: Vec<String>,
    pub directed: Vec<String>,
    pub joined: String,
    pub weighted_meaningful: Vec<(Term, usize)>,
    pub weighted_directed: Vec<(Term, usize)>,
}

impl Query {
    pub fn new(text: &str) -> Self {
        let all = Fuzzy::tokens(text);
        let sw = stopwords();
        let mut filtered: Vec<String> = all
            .iter()
            .filter(|w| !sw.contains(w.as_str()))
            .cloned()
            .collect();
        // A trailing token that is only the beginning of a filler word is still being typed;
        // scoring it as unmatched would empty the list until the word completes.
        if filtered.len() > 1 {
            if let Some(last) = all.last() {
                if filtered.last() == Some(last) && Fuzzy::is_stopword_prefix(last) {
                    filtered.pop();
                }
            }
        }
        let meaningful = if filtered.is_empty() {
            all.clone()
        } else {
            filtered
        };
        let directed: Vec<String> = all
            .iter()
            .filter(|w| !sw.contains(w.as_str()) || *w == "on" || *w == "show")
            .cloned()
            .collect();
        let joined = all.concat();
        let weighted_meaningful = Self::weighted(&meaningful);
        let weighted_directed = Self::weighted(&directed);
        Self {
            all,
            meaningful,
            directed,
            joined,
            weighted_meaningful,
            weighted_directed,
        }
    }

    fn weighted(words: &[String]) -> Vec<(Term, usize)> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let mut ordered: Vec<&str> = Vec::new();
        for w in words {
            let entry = counts.entry(w.as_str()).or_insert_with(|| {
                ordered.push(w.as_str());
                0
            });
            *entry += 1;
        }
        ordered
            .into_iter()
            .map(|w| (Term::new(w.to_string()), counts[w]))
            .collect()
    }
}

/// A candidate's searchable text, tokenized once so scoring a keystroke allocates nothing.
#[derive(Debug, Clone)]
pub struct Document {
    pub title_tokens: Vec<String>,
    pub first_title_token: String,
    pub joined_title: String,
    pub joined_title_bytes: Vec<u8>,
    pub terms: Vec<Term>,
    pub initials: String,
    pub longest_term: usize,
    pub is_toggle: bool,
}

impl Document {
    pub fn new(candidate: &Candidate) -> Self {
        let title_tokens = Fuzzy::tokens(&candidate.title);
        let first_title_token = title_tokens.first().cloned().unwrap_or_default();
        let joined_title = title_tokens.concat();
        let joined_title_bytes = joined_title.as_bytes().to_vec();
        let mut all_terms: Vec<String> = title_tokens.clone();
        for kw in &candidate.keywords {
            all_terms.extend(Fuzzy::tokens(kw));
        }
        for role in candidate.app_role_terms() {
            all_terms.push((*role).to_string());
        }
        let terms: Vec<Term> = all_terms.into_iter().map(Term::new).collect();
        let initials: String = title_tokens
            .iter()
            .filter_map(|t| t.chars().next())
            .collect();
        let longest_term = terms.iter().map(|t| t.bytes.len()).max().unwrap_or(0);
        let is_toggle = candidate.kind == ActionKind::SystemToggle;
        Self {
            title_tokens,
            first_title_token,
            joined_title,
            joined_title_bytes,
            terms,
            initials,
            longest_term,
            is_toggle,
        }
    }
}

impl Fuzzy {
    pub fn tokens(text: &str) -> Vec<String> {
        if text.is_ascii() {
            let mut result = Vec::new();
            let mut current = String::new();
            for b in text.bytes() {
                if b.is_ascii_alphanumeric() {
                    current.push((b as char).to_ascii_lowercase());
                } else if !current.is_empty() {
                    result.push(std::mem::take(&mut current));
                }
            }
            if !current.is_empty() {
                result.push(current);
            }
            return result;
        }
        // Diacritic- and width-insensitive folding using NFKD, stripping combining marks.
        let mut result = Vec::new();
        let mut current = String::new();
        for ch in text.nfkd() {
            if unicode_normalization::char::is_combining_mark(ch) {
                continue;
            }
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    current.push(lower);
                }
            } else if !current.is_empty() {
                result.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            result.push(current);
        }
        result
    }

    /// True for an incomplete filler word: "j", "ju" and "jus" on the way to "just".
    pub fn is_stopword_prefix(word: &str) -> bool {
        !word.is_empty()
            && !stopwords().contains(word)
            && STOPWORDS_SLICE.iter().any(|sw| sw.starts_with(word))
    }

    pub fn score_candidate(query: &str, candidate: &Candidate) -> f64 {
        let q = Query::new(query);
        let doc = Document::new(candidate);
        Self::score(&q, &doc, None)
    }

    /// Score in 0..=1. Zero means the candidate should not be shown for this query.
    pub fn score(query: &Query, document: &Document, exact_query: Option<&Query>) -> f64 {
        if query.all.is_empty() && exact_query.is_none() {
            return 0.0;
        }
        let meaningful = if document.is_toggle {
            &query.directed
        } else {
            &query.meaningful
        };
        let exact = exact_query.unwrap_or(query);
        let exact_words = if document.is_toggle {
            &exact.directed
        } else {
            &exact.meaningful
        };
        if !document.title_tokens.is_empty()
            && (exact.all == document.title_tokens
                || exact_words == &document.title_tokens
                || exact.joined == document.joined_title)
        {
            return 1.0;
        }
        if meaningful.is_empty() {
            return 0.0;
        }

        let mut total = 0.0;
        let mut unmatched = 0usize;
        let weighted = if document.is_toggle {
            &query.weighted_directed
        } else {
            &query.weighted_meaningful
        };
        for (term, count) in weighted {
            let best = Self::best_match(term, document);
            if best == 0.0 {
                unmatched += *count;
            }
            total += best * (*count as f64);
        }
        if total <= 0.0 {
            return 0.0;
        }
        let mut score = total / (meaningful.len() as f64);
        if unmatched > 0 {
            score *= 0.5;
        }
        score.min(0.95)
    }

    fn best_match(token: &Term, document: &Document) -> f64 {
        let length = token.count;
        if length > document.joined_title_bytes.len() && length > document.longest_term + 1 {
            return 0.0;
        }
        let mut best = 0.0_f64;
        for term in &document.terms {
            if term.text == token.text {
                return 0.9;
            }
            if token.text.ends_with('s')
                && token.bytes.len() > 1
                && token.bytes[..token.bytes.len() - 1] == term.bytes[..]
            {
                best = best.max(0.88);
            }
            if term.text.starts_with(&token.text) {
                let lead = if term.text == document.first_title_token {
                    0.03
                } else {
                    0.0
                };
                let ratio = (length as f64) / (term.count.max(1) as f64);
                best = best.max(0.72 + 0.15 * ratio + lead);
            }
        }
        if best > 0.0 {
            return best;
        }
        if length >= 2 && document.initials.starts_with(&token.text) {
            return 0.7;
        }
        if document.joined_title.contains(&token.text) {
            return 0.55;
        }
        if length >= 4
            && document
                .terms
                .iter()
                .any(|t| t.count >= 4 && Self::is_single_edit(&token.bytes, &t.bytes))
        {
            return 0.65;
        }
        if length >= 3 {
            if let Some(contiguity) =
                Self::subsequence_contiguity_bytes(&token.bytes, &document.joined_title_bytes)
            {
                return 0.2 + 0.2 * contiguity;
            }
        }
        0.0
    }

    pub fn is_single_edit(a: &[u8], b: &[u8]) -> bool {
        if a.len().abs_diff(b.len()) > 1 {
            return false;
        }
        if a.len() == b.len() {
            let mut first: Option<usize> = None;
            let mut second: Option<usize> = None;
            for idx in 0..a.len() {
                if a[idx] != b[idx] {
                    if first.is_none() {
                        first = Some(idx);
                    } else if second.is_none() {
                        second = Some(idx);
                    } else {
                        return false;
                    }
                }
            }
            let Some(f) = first else { return false };
            let Some(s) = second else { return true };
            return s == f + 1 && a[f] == b[s] && a[s] == b[f];
        }
        let (shorter, longer) = if a.len() < b.len() { (a, b) } else { (b, a) };
        let mut idx = 0;
        while idx < shorter.len() && shorter[idx] == longer[idx] {
            idx += 1;
        }
        shorter[idx..] == longer[idx + 1..]
    }

    pub fn subsequence_contiguity(needle: &str, haystack: &str) -> Option<f64> {
        Self::subsequence_contiguity_bytes(needle.as_bytes(), haystack.as_bytes())
    }

    pub fn subsequence_contiguity_bytes(needle: &[u8], haystack: &[u8]) -> Option<f64> {
        if needle.is_empty() {
            return Some(1.0);
        }
        let mut needle_idx = 0usize;
        let mut last_match: isize = -2;
        let mut adjacent = 0usize;
        for (idx, &b) in haystack.iter().enumerate() {
            if needle_idx >= needle.len() {
                break;
            }
            if b == needle[needle_idx] {
                if last_match == (idx as isize) - 1 {
                    adjacent += 1;
                }
                last_match = idx as isize;
                needle_idx += 1;
            }
        }
        if needle_idx != needle.len() {
            return None;
        }
        if needle.len() > 1 {
            Some((adjacent as f64) / ((needle.len() - 1) as f64))
        } else {
            Some(1.0)
        }
    }
}
