use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use rusqlite::Connection;
use tempfile::TempDir;

use intern::browser_history::{BrowserHistory, BrowserKind, DatabaseSource, HistoryEntry};
use intern::calculator::Calculator;
use intern::candidate::{ActionKind, Candidate, Payload, SystemToggle};
use intern::config::Settings;
use intern::deep_search::{DeepSearch, RecentlyUsedXbel};
use intern::executor::{expand_desktop_exec, parse_desktop_exec, Executor};
use intern::fuzzy::{Document, Fuzzy, Query};
use intern::hotkey::{patch_niri_kdl, HotkeySpec};
use intern::index_store::IndexStore;
use intern::ipc::IpcCommand;
use intern::jev_client::{JevClient, JevFailure, JevResult};
use intern::jev_questions::{
    JevAnswer, JevJudgment, JevQuestions, JevResponse, JevUsage, LaunchContext,
};
use intern::latency_stats::LatencyStats;
use intern::local_index::{parse_desktop_entry, LocalIndex};
use intern::model::{
    AsyncBackend, InternAction, InternModel, ModelEvent, NullBackend, RequestSignature,
};
use intern::personal_library::PersonalLibrary;
use intern::ranker::Ranker;
use intern::scope::{FileRecency, SearchScope};
use intern::time_window::TimeWindow;
use intern::ui::render::{panel_height, Renderer, PANEL_WIDTH};

// ---------------------------------------------------------------------------
// Calculator tests
// ---------------------------------------------------------------------------

#[test]
fn calculator_arithmetic_percentages_and_unicode() {
    assert_eq!(Calculator::evaluate("15% of 240").unwrap().formatted(), "36");
    assert_eq!(Calculator::evaluate("200 * 10%").unwrap().formatted(), "20");
    assert_eq!(Calculator::evaluate("calc 2 + 3 * 4").unwrap().formatted(), "14");
    assert_eq!(Calculator::evaluate("= (2 + 3) * 4").unwrap().formatted(), "20");
    assert_eq!(Calculator::evaluate("2^10").unwrap().formatted(), "1024");
    assert_eq!(Calculator::evaluate("sqrt(144)").unwrap().formatted(), "12");
    assert_eq!(Calculator::evaluate("√81").unwrap().formatted(), "9");
    assert_eq!(Calculator::evaluate("1,200 × 3 ÷ 4 − 100").unwrap().formatted(), "800");
    assert_eq!(Calculator::evaluate("1e3 + 250").unwrap().formatted(), "1250");
    assert_eq!(Calculator::evaluate("2(3+4)").unwrap().formatted(), "14");
    assert!(Calculator::evaluate("hello world").is_none());
    assert!(Calculator::evaluate("42").is_none()); // plain number without operator/prefix
    assert!(Calculator::evaluate("1 / 0").is_none());
    assert!(Calculator::evaluate(&"1+".repeat(3000)).is_none());
}

// ---------------------------------------------------------------------------
// Fuzzy matching tests
// ---------------------------------------------------------------------------

#[test]
fn fuzzy_exact_prefix_typos_diacritics_and_stopword_prefixes() {
    let safari = Candidate::new(
        "app:/usr/share/applications/firefox.desktop",
        "Firefox",
        "Web Browser",
        ActionKind::OpenApp,
        vec!["browser".into(), "web".into()],
        Payload::App {
            path: PathBuf::from("/usr/share/applications/firefox.desktop"),
            exec: Some("firefox %u".into()),
            terminal: false,
        },
    );
    let cafe = Candidate::new(
        "file:/tmp/café-menu.pdf",
        "café-menu.pdf",
        "PDF in ~/Downloads",
        ActionKind::OpenFile,
        vec!["pdf".into(), "downloads".into()],
        Payload::File {
            path: PathBuf::from("/tmp/café-menu.pdf"),
        },
    );

    assert_eq!(Fuzzy::score_candidate("firefox", &safari), 1.0);
    assert!(Fuzzy::score_candidate("fire", &safari) > 0.75);
    // Single-edit typo
    assert!(Fuzzy::score_candidate("firfeox", &safari) >= 0.65);
    // Diacritic folding
    assert!(Fuzzy::score_candidate("cafe menu", &cafe) > 0.7);
    // Stopword prefix while typing "the pdf I jus..."
    assert!(Fuzzy::is_stopword_prefix("j"));
    assert!(Fuzzy::is_stopword_prefix("ju"));
    assert!(Fuzzy::is_stopword_prefix("jus"));
    assert!(!Fuzzy::is_stopword_prefix("just"));
    assert!(Fuzzy::score_candidate("the pdf I jus", &cafe) > 0.5);

    // Directed toggle query keeps "on" / "off"
    let wifi_on = SystemToggle::WifiOn.candidate();
    let wifi_off = SystemToggle::WifiOff.candidate();
    assert!(
        Fuzzy::score_candidate("wifi off", &wifi_off)
            > Fuzzy::score_candidate("wifi off", &wifi_on)
    );
    assert!(
        Fuzzy::score_candidate("wifi on", &wifi_on) > Fuzzy::score_candidate("wifi on", &wifi_off)
    );
}

#[test]
fn fuzzy_document_parity() {
    let cand = SystemToggle::ToggleDarkMode.candidate();
    let q = Query::new("dark mode");
    let doc = Document::new(&cand);
    assert_eq!(
        Fuzzy::score(&q, &doc, None),
        Fuzzy::score_candidate("dark mode", &cand)
    );
}

// ---------------------------------------------------------------------------
// TimeWindow tests
// ---------------------------------------------------------------------------

#[test]
fn time_window_parsing_and_containment() {
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 15, 0, 0).unwrap();

    let w1 = TimeWindow::parse_in_tz("open links I visited in the past 24 hours", now, &Utc)
        .expect("should parse 24h window");
    assert_eq!(w1.remainder, "open links I visited");
    assert!(w1.contains(0.5, now));
    assert!(!w1.contains(1.5, now));

    let w2 = TimeWindow::parse_in_tz("files I modified yesterday", now, &Utc)
        .expect("should parse yesterday");
    assert_eq!(w2.remainder, "files I modified");
    assert!(w2.until.is_some());
    assert!(!w2.contains(0.1, now)); // today
    assert!(w2.contains(1.0, now)); // yesterday

    let w3 = TimeWindow::parse_in_tz("the deck from a couple of weeks ago", now, &Utc)
        .expect("should parse couple of weeks ago");
    assert_eq!(w3.remainder, "the deck");
    assert!(w3.until.is_some());

    let w4 = TimeWindow::parse_in_tz("files used since yesterday", now, &Utc)
        .expect("should parse since yesterday");
    assert!(w4.until.is_none());
    assert!(w4.contains(0.1, now));
    assert!(w4.contains(1.0, now));
}

// ---------------------------------------------------------------------------
// JevQuestions & JevClient tests
// ---------------------------------------------------------------------------

#[test]
fn jev_questions_request_and_tolerant_response_parsing() {
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 15, 0, 0).unwrap();
    let mut newest_pdf = Candidate::new(
        "file:/home/u/Downloads/Q3-Roadmap.pdf",
        "Q3-Roadmap.pdf",
        "PDF in ~/Downloads · added 5 min ago",
        ActionKind::OpenFile,
        vec!["pdf".into(), "downloads".into()],
        Payload::File {
            path: PathBuf::from("/home/u/Downloads/Q3-Roadmap.pdf"),
        },
    );
    newest_pdf.added_at = Some(now - chrono::Duration::minutes(5));
    newest_pdf.modified_at = Some(now - chrono::Duration::minutes(5));

    let mut older_pdf = Candidate::new(
        "file:/home/u/Downloads/invoice.pdf",
        "invoice.pdf",
        "PDF in ~/Downloads · added 2 days ago",
        ActionKind::OpenFile,
        vec!["pdf".into(), "downloads".into()],
        Payload::File {
            path: PathBuf::from("/home/u/Downloads/invoice.pdf"),
        },
    );
    older_pdf.added_at = Some(now - chrono::Duration::days(2));
    older_pdf.modified_at = Some(now - chrono::Duration::days(2));

    let web = Candidate::new(
        Ranker::WEB_SEARCH_ID,
        "Search the web",
        "Opens your default browser",
        ActionKind::WebSearch,
        vec![],
        Payload::WebSearch {
            query: "the pdf I just downloaded".into(),
        },
    );

    let cands = vec![newest_pdf.clone(), older_pdf.clone(), web.clone()];
    let ctx = LaunchContext {
        frontmost_app: "firefox".into(),
        recent_apps: vec!["firefox".into(), "ghostty".into()],
        clipboard_kind: "text".into(),
        time_of_day: "afternoon".into(),
        weekday: "Monday".into(),
    };

    let req = JevQuestions::build_request("the pdf I just downloaded", &ctx, &cands, None, now);
    assert_eq!(req.model, "jev-latest");
    assert_eq!(req.state.candidates.len(), 3);
    // Newest rank should be 1 for newest_pdf and 2 for older_pdf
    assert_eq!(req.state.candidates[0].recency.as_ref().unwrap().basis, "added");
    assert_eq!(req.state.candidates[0].recency.as_ref().unwrap().newest_rank, Some(1));
    assert_eq!(req.state.candidates[1].recency.as_ref().unwrap().newest_rank, Some(2));
    // Web search must NOT get a match_cN question
    assert!(req.questions.contains_key("match_c0"));
    assert!(req.questions.contains_key("match_c1"));
    assert!(!req.questions.contains_key("match_c2"));

    // Parse a response with slight rounding drift (sums to 0.99)
    let json = r#"{
        "model": "jev-1.13.0",
        "answers": {
            "target": { "type": "choice", "choice": "c0", "confidence": 0.98, "probabilities": { "c0": 0.97, "c1": 0.01, "c2": 0.0, "none": 0.01 } },
            "action": { "type": "choice", "choice": "open_file", "confidence": 0.95, "probabilities": { "open_file": 0.95, "web_search": 0.05 } },
            "ready": { "type": "noul", "noul": 0.88 },
            "scope": { "type": "choice", "choice": "one", "confidence": 0.99, "probabilities": { "one": 0.99, "all": 0.01 } },
            "match_c0": { "type": "noul", "noul": 0.95 },
            "match_c1": { "type": "noul", "noul": 0.12 },
            "unknown_future_q": { "type": "weird", "foo": 123 }
        },
        "usage": { "input_tokens": 1400, "output_tokens": 0 }
    }"#;
    let resp: JevResponse = serde_json::from_str(json).expect("valid response");
    let judgment = JevQuestions::parse(&resp, &cands).expect("valid judgment");
    assert!(judgment.target_probabilities[&newest_pdf.id] > 0.97);
    assert_eq!(judgment.action, ActionKind::OpenFile);
    assert_eq!(judgment.ready, 0.88);
    assert!((judgment.set_probability - 0.01).abs() < 1e-6);
}

#[test]
fn jev_client_retry_delay_bounds() {
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 15, 0, 0).unwrap();
    assert_eq!(JevClient::retry_delay(None, now), Duration::from_secs(15));
    assert_eq!(JevClient::retry_delay(Some("45"), now), Duration::from_secs(45));
    assert_eq!(JevClient::retry_delay(Some("0"), now), Duration::from_secs(1));
    assert_eq!(JevClient::retry_delay(Some("999999"), now), Duration::from_secs(3600));
    assert_eq!(
        JevClient::retry_delay(Some("Mon, 15 Jun 2026 15:01:00 GMT"), now),
        Duration::from_secs(60)
    );
    assert!(JevClient::is_op_reference("op://Daniel/TYPESAFE_API_KEY/credential"));
    assert!(!JevClient::is_op_reference("ts_live_123"));
}

// ---------------------------------------------------------------------------
// Ranker tests: hubs, direct URLs, recency, sets
// ---------------------------------------------------------------------------

#[test]
fn ranker_prefers_hubs_and_direct_urls_and_groups() {
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 15, 0, 0).unwrap();
    let mut hub = Candidate::new(
        "url:https://dashboard.stripe.com/",
        "Stripe Dashboard",
        "dashboard.stripe.com · visited 1 day ago",
        ActionKind::OpenUrl,
        vec!["stripe".into(), "dashboard".into(), "link".into()],
        Payload::Url {
            url: "https://dashboard.stripe.com/".into(),
        },
    );
    hub.visited_at = Some(now - chrono::Duration::days(1));
    hub.visit_count = Some(50);

    let mut deep = Candidate::new(
        "url:https://dashboard.stripe.com/coupons/promo_123?tab=active",
        "Stripe Dashboard",
        "dashboard.stripe.com · visited 5 min ago",
        ActionKind::OpenUrl,
        vec!["stripe".into(), "dashboard".into(), "coupons".into(), "link".into()],
        Payload::Url {
            url: "https://dashboard.stripe.com/coupons/promo_123?tab=active".into(),
        },
    );
    deep.visited_at = Some(now - chrono::Duration::minutes(5));
    deep.visit_count = Some(1);

    // Non-recency query: hub comes first even though deep link is newer
    let pre = Ranker::prefilter_candidates(
        "stripe dashboard",
        &[deep.clone(), hub.clone()],
        now,
        SearchScope::All,
        &HashMap::new(),
    );
    assert_eq!(pre.candidates[0].id, hub.id);

    // Direct URL detection ignores file extensions like report.pdf
    assert!(Ranker::direct_url("docs.typesafe.ai").is_some());
    assert!(Ranker::direct_url("report.pdf").is_none());
    assert!(Ranker::direct_url("Cargo.toml").is_none());

    // Group row placement when P(all) >= 0.5
    let judgment = JevJudgment {
        target_probabilities: HashMap::from([(hub.id.clone(), 0.4), (deep.id.clone(), 0.4)]),
        none_probability: 0.2,
        target_confidence: 0.4,
        action: ActionKind::OpenUrl,
        action_probabilities: HashMap::from([(ActionKind::OpenUrl, 0.95)]),
        action_confidence: 0.95,
        ready: 0.2,
        set_probability: 0.92,
        match_probabilities: HashMap::from([(hub.id.clone(), 0.9), (deep.id.clone(), 0.85)]),
    };
    let ranked = Ranker::rank(&pre, Some(&judgment), true);
    assert_eq!(ranked[0].id(), Ranker::GROUP_ID);
    assert_eq!(ranked[0].candidate.title, "Open all 2 links");
    assert!(ranked[1].in_set);
    assert!(ranked[2].in_set);
}

// ---------------------------------------------------------------------------
// Linux .desktop parsing, XBEL, and Browser History SQLite tests
// ---------------------------------------------------------------------------

#[test]
fn desktop_entry_and_exec_parsing() {
    let tmp = TempDir::new().unwrap();
    let desktop = tmp.path().join("org.example.Editor.desktop");
    fs::write(
        &desktop,
        r#"[Desktop Entry]
Type=Application
Name=Code Studio
GenericName=Text Editor
Comment=Fast code editor
Exec=/usr/bin/code --reuse-window %F
Icon=code
Categories=Development;IDE;TextEditor;
MimeType=text/plain;
"#,
    )
    .unwrap();

    let cand = parse_desktop_entry(&desktop, &HashSet::new()).expect("parsed desktop entry");
    assert_eq!(cand.title, "Code Studio");
    assert_eq!(cand.kind, ActionKind::OpenApp);
    assert_eq!(cand.icon.as_deref(), Some("code"));
    assert!(cand.keywords.contains(&"editor".to_string()));
    assert_eq!(
        parse_desktop_exec("/usr/bin/code --reuse-window %F"),
        vec!["/usr/bin/code", "--reuse-window"]
    );
    assert_eq!(
        parse_desktop_exec("env FOO=\"a b\" /usr/bin/app %u"),
        vec!["env", "FOO=a b", "/usr/bin/app"]
    );
}

#[test]
fn xbel_recently_used_and_deep_search_filtering() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let docs = home.join("Documents");
    let hidden = home.join(".secret");
    fs::create_dir_all(&docs).unwrap();
    fs::create_dir_all(&hidden).unwrap();
    let pdf = docs.join("Roadmap Q3.pdf");
    let secret = hidden.join("Roadmap Q3.pdf");
    fs::write(&pdf, b"%PDF-1.7").unwrap();
    fs::write(&secret, b"%PDF-1.7").unwrap();

    assert!(DeepSearch::allowed(&pdf, home));
    assert!(!DeepSearch::allowed(&secret, home));

    let now = Utc.with_ymd_and_hms(2026, 6, 15, 15, 0, 0).unwrap();
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0">
  <bookmark href="file://{}" added="2026-06-15T14:50:00Z" modified="2026-06-15T14:55:00Z" visited="2026-06-15T14:58:00Z"/>
</xbel>"#,
        pdf.to_string_lossy().replace(' ', "%20")
    );
    let xbel = RecentlyUsedXbel::parse(&xml);
    assert!(xbel.last_opened(&pdf).is_some());

    let cancel = AtomicBool::new(false);
    let found = DeepSearch::search("the last pdf I opened", home, &xbel, now, &cancel);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].title, "Roadmap Q3.pdf");
    assert!(found[0].last_opened_at.is_some());
    assert_eq!(FileRecency::from_query("the last pdf I opened"), FileRecency::Opened);
}

#[test]
fn browser_history_chromium_and_firefox_sqlite() {
    let tmp = TempDir::new().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 15, 0, 0).unwrap();
    let recent = now - chrono::Duration::hours(2);
    let old = now - chrono::Duration::days(120);

    // Chromium DB
    let chrome_db = tmp.path().join("History");
    {
        let conn = Connection::open(&chrome_db).unwrap();
        conn.execute(
            "CREATE TABLE urls (id INTEGER PRIMARY KEY, url TEXT, title TEXT, visit_count INTEGER, hidden INTEGER, last_visit_time INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO urls (url, title, visit_count, hidden, last_visit_time) VALUES (?1, ?2, ?3, 0, ?4)",
            (
                "https://docs.typesafe.ai/quickstart",
                "TypeSafe Quickstart",
                5,
                BrowserHistory::chrome_time_from_date(recent),
            ),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO urls (url, title, visit_count, hidden, last_visit_time) VALUES (?1, ?2, ?3, 0, ?4)",
            (
                "https://old.example.com/page",
                "Old Page",
                1,
                BrowserHistory::chrome_time_from_date(old),
            ),
        )
        .unwrap();
    }

    let cancel = AtomicBool::new(false);
    let chrome_entries = BrowserHistory::read_source(
        &DatabaseSource {
            path: chrome_db,
            kind: BrowserKind::Chromium,
        },
        now,
        &cancel,
    );
    assert_eq!(chrome_entries.len(), 1);
    assert_eq!(chrome_entries[0].title, "TypeSafe Quickstart");
    assert_eq!(chrome_entries[0].visit_count, 5);

    // Firefox DB
    let ff_db = tmp.path().join("places.sqlite");
    {
        let conn = Connection::open(&ff_db).unwrap();
        conn.execute(
            "CREATE TABLE moz_places (id INTEGER PRIMARY KEY, url TEXT, title TEXT, visit_count INTEGER, hidden INTEGER, last_visit_date INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_places (url, title, visit_count, hidden, last_visit_date) VALUES (?1, ?2, ?3, 0, ?4)",
            (
                "https://niri.example.org/docs",
                "Niri Docs",
                3,
                BrowserHistory::firefox_time_from_date(recent),
            ),
        )
        .unwrap();
    }
    let ff_entries = BrowserHistory::read_source(
        &DatabaseSource {
            path: ff_db,
            kind: BrowserKind::Firefox,
        },
        now,
        &cancel,
    );
    assert_eq!(ff_entries.len(), 1);
    assert_eq!(ff_entries[0].title, "Niri Docs");

    let merged = BrowserHistory::merge(vec![chrome_entries, ff_entries], &cancel);
    assert_eq!(merged.len(), 2);
}

// ---------------------------------------------------------------------------
// PersonalLibrary, IndexStore, Settings, LatencyStats, Executor tests
// ---------------------------------------------------------------------------

#[test]
fn personal_library_persistence_workspaces_and_boosts() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("library.json");
    let f1 = tmp.path().join("notes.md");
    let f2 = tmp.path().join("plan.pdf");
    fs::write(&f1, "hello").unwrap();
    fs::write(&f2, "pdf").unwrap();

    let now = Utc::now();
    let c1 = LocalIndex::file_candidate(&f1, "Documents", now, None);
    let c2 = LocalIndex::file_candidate(&f2, "Documents", now, None);

    let mut lib = PersonalLibrary::load(Some(lib_path.clone()));
    lib.toggle_pin(&c1);
    assert!(lib.is_pinned(&c1));
    lib.record(&c1, "my notes", now);
    assert!(lib.save_workspace("Writing mode", &[c1.clone(), c2.clone()]));
    assert!(!lib.save_workspace("Too small", &[c1.clone()]));

    // Reload from disk
    let mut reloaded = PersonalLibrary::load(Some(lib_path));
    assert!(reloaded.is_pinned(&c1));
    assert_eq!(reloaded.snapshot.workspaces.len(), 1);
    assert_eq!(reloaded.snapshot.workspaces[0].name, "Writing mode");
    let boosts = reloaded.boosts("my notes", now);
    assert_eq!(boosts[&c1.id], Ranker::MAXIMUM_BOOST);

    // Clear history keeps pins & workspaces
    reloaded.clear_history();
    assert!(reloaded.is_pinned(&c1));
    assert_eq!(reloaded.snapshot.workspaces.len(), 1);
    assert_eq!(reloaded.snapshot.records[&c1.id].count, 0);
}

#[test]
fn index_store_settings_stats_and_executor_validation() {
    let tmp = TempDir::new().unwrap();
    let live = tmp.path().join("live.txt");
    let gone = tmp.path().join("gone.txt");
    fs::write(&live, "ok").unwrap();
    let now = Utc::now();
    let c_live = LocalIndex::file_candidate(&live, "Docs", now, None);
    let c_gone = LocalIndex::file_candidate(&gone, "Docs", now, None);

    let store = IndexStore {
        path: tmp.path().join("index.json"),
    };
    store.save(&[c_live.clone(), c_gone.clone()]);
    let loaded = store.load().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, c_live.id);

    // Settings round-trip
    let cfg_path = tmp.path().join("settings.json");
    let cfg = Settings {
        typesafe_api_key: "ts_test_key".into(),
        include_deep_search: false,
        include_browser_history: true,
        local_only: true,
        debounce_ms: 450,
        hotkey: "Super+Space".into(),
    };
    cfg.save(&cfg_path).unwrap();
    assert_eq!(Settings::load(&cfg_path), cfg);

    // LatencyStats
    let mut stats = LatencyStats::default();
    stats.record_success(95.0, 1500, 0, 100.0);
    stats.record_success(120.0, 2500, 0, 101.0);
    assert_eq!(stats.last_ms(), Some(120.0));
    assert!(stats.estimated_cost_usd() > 0.0);
    assert_eq!(stats.tokens_per_decision(), 2000.0);

    // Executor validation & copy text
    assert!(Executor::validation_error(&c_live).is_none());
    assert!(Executor::validation_error(&c_gone).is_some());
    assert_eq!(
        Executor::copy_text(&c_live).as_deref(),
        Some(live.to_string_lossy().as_ref())
    );
    let bad_url = Candidate::new(
        "url:javascript:alert(1)",
        "Bad",
        "Bad",
        ActionKind::OpenUrl,
        vec![],
        Payload::Url {
            url: "javascript:alert(1)".into(),
        },
    );
    assert!(Executor::validation_error(&bad_url).is_some());
    assert_eq!(IpcCommand::parse("toggle\n"), Some(IpcCommand::Toggle));
}

// ---------------------------------------------------------------------------
// InternModel state machine + headless Renderer tests
// ---------------------------------------------------------------------------

#[test]
fn model_state_machine_and_headless_rendering() {
    let tmp = TempDir::new().unwrap();
    let f1 = tmp.path().join("Q3-Roadmap.pdf");
    let f2 = tmp.path().join("Q3-Budget.pdf");
    fs::write(&f1, "roadmap").unwrap();
    fs::write(&f2, "budget").unwrap();

    let now = Utc::now();
    let c1 = LocalIndex::file_candidate(&f1, "Downloads", now, None);
    let c2 = LocalIndex::file_candidate(&f2, "Downloads", now, None);

    let mut model = InternModel::new(
        Settings {
            typesafe_api_key: String::new(),
            include_deep_search: true,
            include_browser_history: true,
            local_only: false,
            ..Settings::default()
        },
        Some(tmp.path().join("settings.json")),
        PersonalLibrary::in_memory(),
        None,
        Arc::new(NullBackend),
    );
    model.replace_index(vec![
        c1.clone(),
        c2.clone(),
        SystemToggle::EmptyTrash.candidate(),
        SystemToggle::ToggleDarkMode.candidate(),
    ]);

    // 1. Empty Trash requires two-step confirmation
    model.set_query("empty trash".into());
    assert_eq!(model.top_hit().unwrap().candidate.title, "Empty Trash");
    model.execute_selection();
    assert!(model.confirmation.is_some());
    assert!(!model.is_executing);
    assert!(model.cancel_overlay());
    assert!(model.confirmation.is_none());

    // 2. Manual selection survives Jev reply reordering
    model.set_query("q3".into());
    assert!(model.hits.len() >= 2);
    model.select(1);
    let chosen_id = model.top_hit().unwrap().id().to_string();
    let first_id = model.hits[0].id().to_string();
    model.request_judgment();
    let resp = JevResponse {
        model: "jev-1.13.0".into(),
        answers: HashMap::from([
            (
                "target".into(),
                JevAnswer {
                    kind: "choice".into(),
                    choice: Some("c0".into()),
                    confidence: Some(0.95),
                    probabilities: Some(HashMap::from([
                        ("c0".into(), 0.95),
                        ("c1".into(), 0.04),
                        ("c2".into(), 0.0),
                        ("none".into(), 0.01),
                    ])),
                    noul: None,
                },
            ),
            (
                "ready".into(),
                JevAnswer {
                    kind: "noul".into(),
                    choice: None,
                    confidence: None,
                    probabilities: None,
                    noul: Some(0.92),
                },
            ),
        ]),
        usage: JevUsage {
            input_tokens: 1200,
            output_tokens: 0,
        },
    };
    let sent = model.hits.iter().map(|h| h.candidate.clone()).collect::<Vec<_>>();
    let seq = model.current_sequence();
    model.handle_event(ModelEvent::JevReply {
        sequence: seq,
        signature: RequestSignature {
            query: "q3".into(),
            candidate_ids: sent.iter().map(|c| c.id.clone()).collect(),
        },
        sent,
        result: Ok(JevResult {
            response: resp,
            latency_ms: 88.0,
        }),
    });
    assert_eq!(model.top_hit().unwrap().id(), chosen_id);
    assert_eq!(model.hits[0].id(), first_id);

    // 3. Manual group creation + workspace save
    model.toggle_member(&c1);
    model.toggle_member(&c2);
    assert_eq!(model.hits[0].id(), Ranker::GROUP_ID);
    assert_eq!(model.selected_members().len(), 2);
    model.perform_action(InternAction::SaveWorkspace);
    assert!(model.saving_workspace);
    model.workspace_name = "Q3 Docs".into();
    model.save_workspace();
    assert!(!model.saving_workspace);
    assert_eq!(model.library.snapshot.workspaces.len(), 1);

    // 4. Rate limit failure records failure and sets cooldown
    model.set_query("dark".into());
    model.request_judgment();
    let sig_ids: Vec<String> = model.hits.iter().map(|h| h.id().to_string()).collect();
    let seq = model.current_sequence();
    model.handle_event(ModelEvent::JevReply {
        sequence: seq,
        signature: RequestSignature {
            query: "dark".into(),
            candidate_ids: sig_ids,
        },
        sent: vec![],
        result: Err(JevFailure::RateLimited(Duration::from_secs(20))),
    });
    assert_eq!(
        model.last_error.as_deref(),
        Some(InternModel::COOLDOWN_MESSAGE)
    );

    // 5. Headless UI rendering produces valid non-empty pixmaps & hit regions for all screens
    let mut renderer = Renderer::new();
    let h = panel_height(&model);
    let (pm, regions) = renderer.render(&model, PANEL_WIDTH, h, 2.0, 0.0, None, true);
    assert_eq!(pm.width(), (PANEL_WIDTH * 2.0) as u32);
    assert!(!regions.is_empty());

    // Settings view renders cleanly
    model.open_settings();
    let sh = panel_height(&model);
    let (spm, sregions) = renderer.render(&model, PANEL_WIDTH, sh, 1.0, 0.0, None, true);
    assert_eq!(spm.height(), sh as u32);
    assert!(sregions.len() >= 5);

    // Preview view renders cleanly
    model.settings_visible = false;
    model.preview_path = Some(f1);
    let ph = panel_height(&model);
    let (ppm, _) = renderer.render(&model, PANEL_WIDTH, ph, 1.0, 0.0, None, false);
    assert_eq!(ppm.height(), ph as u32);
}

#[test]
fn render_visual_snapshot() {
    let tmp = TempDir::new().unwrap();
    let f1 = tmp.path().join("Q3-Roadmap-Review.pdf");
    let f2 = tmp.path().join("invoice-2026-08.pdf");
    fs::write(&f1, "%PDF-1.7").unwrap();
    fs::write(&f2, "%PDF-1.7").unwrap();

    let now = Utc::now();
    let mut c1 = LocalIndex::file_candidate(&f1, "Downloads", now, None);
    c1.subtitle = "PDF in ~/Downloads · added 6 min ago · modified 6 min ago".into();
    let mut c2 = LocalIndex::file_candidate(&f2, "Downloads", now, None);
    c2.subtitle = "PDF in ~/Downloads · modified 1 month ago".into();

    let mut model = InternModel::new(
        Settings::default(),
        None,
        PersonalLibrary::in_memory(),
        None,
        Arc::new(NullBackend),
    );
    model.replace_index(vec![c1.clone(), c2.clone()]);
    model.set_query("the pdf I just downloaded".into());
    model.request_judgment();
    let sent: Vec<Candidate> = model.hits.iter().map(|h| h.candidate.clone()).collect();
    let seq = model.current_sequence();
    let resp = JevResponse {
        model: "jev-1.13.0".into(),
        answers: HashMap::from([
            (
                "target".into(),
                JevAnswer {
                    kind: "choice".into(),
                    choice: Some("c0".into()),
                    confidence: Some(0.99),
                    probabilities: Some(HashMap::from([
                        ("c0".into(), 0.99),
                        ("c1".into(), 0.01),
                        ("c2".into(), 0.0),
                        ("none".into(), 0.0),
                    ])),
                    noul: None,
                },
            ),
            (
                "ready".into(),
                JevAnswer {
                    kind: "noul".into(),
                    choice: None,
                    confidence: None,
                    probabilities: None,
                    noul: Some(0.88),
                },
            ),
        ]),
        usage: JevUsage {
            input_tokens: 1420,
            output_tokens: 0,
        },
    };
    model.handle_event(ModelEvent::JevReply {
        sequence: seq,
        signature: RequestSignature {
            query: "the pdf i just downloaded".into(),
            candidate_ids: sent.iter().map(|c| c.id.clone()).collect(),
        },
        sent,
        result: Ok(JevResult {
            response: resp,
            latency_ms: 98.0,
        }),
    });
    assert!(model.is_ready());

    let mut renderer = Renderer::new();
    let h = panel_height(&model);
    let (pm, _) = renderer.render(&model, PANEL_WIDTH, h, 2.0, 0.0, None, true);
    assert!(pm.pixels().iter().any(|p| p.alpha() > 200));

    if std::env::var_os("INTERN_DUMP_SNAPSHOTS").is_some() {
        pm.save_png("/tmp/intern-hud.png").unwrap();
        model.open_settings();
        let sh = panel_height(&model);
        let (spm, _) = renderer.render(&model, PANEL_WIDTH, sh, 2.0, 0.0, None, true);
        spm.save_png("/tmp/intern-settings.png").unwrap();
    }
}

#[test]
fn history_entry_candidate_host_words() {
    let now = Utc::now();
    let entry = HistoryEntry {
        url: "https://www.github.com/agentdev-sh/jev-intern".into(),
        title: "jev-intern".into(),
        last_visit: now - chrono::Duration::minutes(10),
        visit_count: 12,
    };
    let cand = BrowserHistory::candidate(&entry, now);
    assert!(cand.subtitle.starts_with("github.com · visited 10 min ago"));
    assert!(cand.keywords.contains(&"github.com".to_string()));
    assert!(cand.keywords.contains(&"github".to_string()));
    assert_eq!(cand.visit_count, Some(12));
}

struct CountingBackend {
    jev_requests: AtomicUsize,
}

impl AsyncBackend for CountingBackend {
    fn spawn_load_cache(&self, _: IndexStore) {}
    fn spawn_build_index(
        &self,
        _: u64,
        _: bool,
        _: Arc<intern::local_index::LocalIndexScanner>,
        _: Arc<AtomicBool>,
    ) {
    }
    fn spawn_load_recents(&self) {}
    fn spawn_deep_search(&self, _: u64, _: String, _: Arc<AtomicBool>) {}
    fn spawn_jev_request(
        &self,
        _: u64,
        _: RequestSignature,
        _: Vec<Candidate>,
        _: intern::jev_questions::JevRequest,
        _: Option<String>,
        _: Arc<AtomicBool>,
    ) {
        self.jev_requests.fetch_add(1, Ordering::SeqCst);
    }
    fn spawn_execute(&self, _: u64, _: u64, _: Candidate, _: String) {}
    fn schedule_debounce_judgment(&self, _: u64, _: Duration) {}
    fn schedule_debounce_deep_search(&self, _: u64, _: Duration) {}
    fn save_index_cache(&self, _: IndexStore, _: Vec<Candidate>) {}
}

#[test]
fn keystroke_debounce_prevents_mid_typing_and_backspace_requests() {
    let backend = Arc::new(CountingBackend {
        jev_requests: AtomicUsize::new(0),
    });
    let mut model = InternModel::new(
        Settings::default(),
        None,
        PersonalLibrary::in_memory(),
        None,
        backend.clone(),
    );
    model.replace_index(vec![
        SystemToggle::ToggleDarkMode.candidate(),
        SystemToggle::WifiOff.candidate(),
    ]);

    // Rapid typing and backspacing must send 0 Jev requests while inside the debounce window
    for q in ["d", "da", "dar", "dark", "dar", "da", "d", "da", "dar", "dark"] {
        model.set_query(q.into());
        assert!(model.is_debouncing());
    }
    assert_eq!(backend.jev_requests.load(Ordering::SeqCst), 0);

    // DeepSearchDone arriving during debounce updates local results without bypassing debounce
    let gen_now = model.current_query_generation();
    model.handle_event(ModelEvent::DeepSearchDone {
        generation: gen_now,
        effective_query: "dark".into(),
        candidates: vec![],
    });
    assert_eq!(backend.jev_requests.load(Ordering::SeqCst), 0);

    // Stale debounce timers from earlier keystrokes must not fire
    model.handle_event(ModelEvent::DebounceJudgment(gen_now - 1));
    assert_eq!(backend.jev_requests.load(Ordering::SeqCst), 0);

    // Only the final debounce timer after typing pauses sends exactly ONE Jev request
    model.handle_event(ModelEvent::DebounceJudgment(gen_now));
    assert!(!model.is_debouncing());
    assert_eq!(backend.jev_requests.load(Ordering::SeqCst), 1);
}

#[test]
fn configurable_debounce_and_hotkey_compositor_patching() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let mut model = InternModel::new(
        Settings::default(),
        Some(cfg_path.clone()),
        PersonalLibrary::in_memory(),
        None,
        Arc::new(NullBackend),
    );
    assert_eq!(model.judgment_delay, Duration::from_millis(350));

    model.adjust_debounce_ms(150);
    assert_eq!(model.settings.debounce_ms, 500);
    assert_eq!(model.judgment_delay, Duration::from_millis(500));
    assert_eq!(model.deep_search_delay, Duration::from_millis(250));

    model.adjust_debounce_ms(-1000);
    assert_eq!(model.settings.debounce_ms, 50);
    assert_eq!(model.judgment_delay, Duration::from_millis(50));

    model.set_hotkey("super+shift+space", false);
    assert_eq!(model.settings.hotkey, "Super+Shift+Space");
    let reloaded = Settings::load(&cfg_path);
    assert_eq!(reloaded.debounce_ms, 50);
    assert_eq!(reloaded.hotkey, "Super+Shift+Space");

    let spec = HotkeySpec::parse("Super+Space").unwrap();
    assert_eq!(spec.to_niri_chord(), "Mod+Space");
    assert_eq!(
        spec.to_hyprland_bind(),
        "bind = SUPER, SPACE, exec, intern toggle # intern-hotkey"
    );
    assert_eq!(
        spec.to_sway_bind(),
        "bindsym Mod4+space exec intern toggle # intern-hotkey"
    );

    let kdl = "binds {\n    Mod+T { spawn \"alacritty\"; }\n}\n";
    let patched = patch_niri_kdl(kdl, "    Mod+Space { spawn \"intern\" \"toggle\"; } // intern-hotkey");
    assert!(patched.contains("Mod+T { spawn \"alacritty\"; }"));
    assert!(patched.contains("Mod+Space { spawn \"intern\" \"toggle\"; } // intern-hotkey"));

    let updated = patch_niri_kdl(
        &patched,
        "    Alt+Space { spawn \"intern\" \"toggle\"; } // intern-hotkey",
    );
    assert!(!updated.contains("Mod+Space"));
    assert!(updated.contains("Alt+Space { spawn \"intern\" \"toggle\"; } // intern-hotkey"));

    // Rejects injection attempts in hotkey key names
    assert!(HotkeySpec::parse("Alt+Space { spawn \"bad\"; }").is_none());
    assert!(HotkeySpec::parse("Alt+Space\nMod+Q").is_none());
}

#[test]
fn pr_review_regressions_trash_uri_exec_pipes_cache_apps_and_time_window() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Trash cleanup stops before removing info/ when files/ deletion fails
    let tmp = TempDir::new().unwrap();
    let trash = tmp.path().join("Trash");
    let files_dir = trash.join("files");
    let info_dir = trash.join("info");
    fs::create_dir_all(&files_dir).unwrap();
    fs::create_dir_all(&info_dir).unwrap();
    let trapped_dir = files_dir.join("locked");
    fs::create_dir_all(&trapped_dir).unwrap();
    fs::write(trapped_dir.join("keep.txt"), b"data").unwrap();
    let meta_file = info_dir.join("locked.trashinfo");
    fs::write(&meta_file, b"[Trash Info]\nPath=/tmp/locked\n").unwrap();
    // Make locked dir non-writable so removing files/locked fails (for non-root)
    fs::set_permissions(&trapped_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let res = Executor::empty_trash_dir(&trash);
    // Restore permissions immediately for TempDir cleanup
    let _ = fs::set_permissions(&trapped_dir, fs::Permissions::from_mode(0o700));
    if unsafe { libc::geteuid() } != 0 {
        assert!(!res.succeeded);
        assert!(meta_file.exists(), "info metadata must be preserved if files/ deletion fails");
    }

    // 2. Cached browser history is filtered when include_browser_history is false,
    //    while pinned links from PersonalLibrary remain visible.
    let cached_url = Candidate::new(
        "url:https://secret.example.com/page",
        "Secret History Page",
        "secret.example.com · visited 5 min ago",
        ActionKind::OpenUrl,
        vec!["secret".into(), "link".into()],
        Payload::Url {
            url: "https://secret.example.com/page".into(),
        },
    );
    let pinned_url = Candidate::new(
        "url:https://pinned.example.com/",
        "Pinned Docs",
        "pinned.example.com · Saved link",
        ActionKind::OpenUrl,
        vec!["pinned".into(), "link".into()],
        Payload::Url {
            url: "https://pinned.example.com/".into(),
        },
    );
    let mut lib = PersonalLibrary::in_memory();
    lib.toggle_pin(&pinned_url);
    let mut model = InternModel::new(
        Settings {
            include_browser_history: false,
            ..Settings::default()
        },
        None,
        lib,
        None,
        Arc::new(NullBackend),
    );
    model.handle_event(ModelEvent::LoadedCachedIndex(vec![
        cached_url.clone(),
        SystemToggle::ToggleDarkMode.candidate(),
    ]));
    model.set_query("secret".into());
    assert!(!model.hits.iter().any(|h| h.id() == cached_url.id));
    model.set_query("pinned".into());
    assert!(model.hits.iter().any(|h| h.id() == pinned_url.id));

    // 3. URI encoding escapes #, ?, and % in filenames
    let special = tmp.path().join("report#final?v=1%20.pdf");
    let uri = Executor::file_uri(&special).unwrap();
    assert!(uri.contains("report%23final%3Fv=1%2520.pdf"), "uri was: {uri}");

    // 4. Desktop Exec expansion handles %c, %k, %i, and %%
    let desktop_path = tmp.path().join("org.example.App.desktop");
    let expanded = expand_desktop_exec(
        "myapp --title %c --desktop %k %i --fmt 100%% %U",
        "My App",
        &desktop_path,
        Some("my-app-icon"),
    );
    assert_eq!(
        expanded,
        vec![
            "myapp",
            "--title",
            "My App",
            "--desktop",
            desktop_path.to_string_lossy().as_ref(),
            "--icon",
            "my-app-icon",
            "--fmt",
            "100%",
        ]
    );

    // 5. run_process drains large stdout/stderr concurrently without pipe deadlock
    let out = Executor::run_process(
        "/bin/sh",
        &[
            "-c",
            "head -c 200000 /dev/zero | tr '\\0' 'a'; head -c 200000 /dev/zero | tr '\\0' 'b' >&2",
        ],
        Duration::from_secs(5),
        "Drained",
    );
    assert!(out.succeeded, "expected success, got: {}", out.message);

    // 6. Nested .desktop directories and Freedesktop '-' desktop ID overrides
    let user_apps = tmp.path().join("user_apps");
    let sys_apps = tmp.path().join("sys_apps");
    let nested_sys = sys_apps.join("wine/Programs");
    fs::create_dir_all(&user_apps).unwrap();
    fs::create_dir_all(&nested_sys).unwrap();
    fs::write(
        nested_sys.join("Notepad.desktop"),
        "[Desktop Entry]\nType=Application\nName=System Notepad\nExec=wine notepad\n",
    )
    .unwrap();
    fs::write(
        user_apps.join("wine-Programs-Notepad.desktop"),
        "[Desktop Entry]\nType=Application\nName=User Notepad\nExec=wine notepad\n",
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let found_apps = LocalIndex::scan_apps_in(
        &[user_apps, sys_apps],
        &HashSet::new(),
        &cancel,
    );
    assert_eq!(found_apps.len(), 1);
    assert_eq!(found_apps[0].title, "User Notepad");

    // 7. `since two days ago` leaves `until` unset so yesterday and today match
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 15, 0, 0).unwrap();
    let win = TimeWindow::parse_in_tz("files opened since two days ago", now, &Utc)
        .expect("should parse since two days ago");
    assert!(win.until.is_none());
    assert_eq!(win.remainder, "files opened");
    assert!(win.contains(0.1, now)); // today
    assert!(win.contains(1.0, now)); // yesterday
    assert!(win.contains(2.0, now)); // two days ago
    assert!(!win.contains(4.0, now)); // four days ago
}
