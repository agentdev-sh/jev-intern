use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::candidate::{ActionKind, Candidate, Payload, SystemToggle};
use crate::config::{Settings, MAX_DEBOUNCE_MS, MIN_DEBOUNCE_MS};
use crate::context::capture_context;
use crate::deep_search::{DeepSearch, RecentlyUsedXbel};
use crate::executor::{Executor, Outcome};
use crate::fuzzy::Document;
use crate::hotkey::{apply_compositor_hotkey, HotkeySpec};
use crate::index_store::IndexStore;
use crate::jev_client::{JevClient, JevFailure, JevResult};
use crate::jev_questions::{JevJudgment, JevQuestions, JevRequest, LaunchContext};
use crate::latency_stats::LatencyStats;
use crate::local_index::{LocalIndex, LocalIndexScanner};
use crate::personal_library::PersonalLibrary;
use crate::ranker::{Entry, Prefiltered, RankedHit, Ranker};
use crate::scope::SearchScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternAction {
    Open,
    Preview,
    Reveal,
    Copy,
    Pin,
    Member,
    ReviewGroup,
    SaveWorkspace,
    DeleteWorkspace,
}

impl InternAction {
    pub fn title(self, pinned: bool) -> &'static str {
        match self {
            InternAction::Open => "Open",
            InternAction::Preview => "Quick Preview",
            InternAction::Reveal => "Reveal in File Manager",
            InternAction::Copy => "Copy path, link or result",
            InternAction::Pin => {
                if pinned {
                    "Unpin"
                } else {
                    "Pin for quick access"
                }
            }
            InternAction::Member => "Include or exclude from group",
            InternAction::ReviewGroup => "Review and edit items",
            InternAction::SaveWorkspace => "Save group as workspace",
            InternAction::DeleteWorkspace => "Delete workspace",
        }
    }

    pub fn keys(self) -> &'static str {
        match self {
            InternAction::Open => "↵",
            InternAction::Preview => "Ctrl+Y",
            InternAction::Reveal => "Ctrl+R",
            InternAction::Copy => "Ctrl+Shift+C",
            InternAction::Pin => "Ctrl+P",
            InternAction::Member => "Ctrl+Shift+Space",
            InternAction::ReviewGroup
            | InternAction::SaveWorkspace
            | InternAction::DeleteWorkspace => "",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ModelEvent {
    LoadedCachedIndex(Vec<Candidate>),
    IndexBuilt {
        generation: u64,
        candidates: Vec<Candidate>,
    },
    RecentsLoaded(Vec<Candidate>),
    DeepSearchDone {
        generation: u64,
        effective_query: String,
        candidates: Vec<Candidate>,
    },
    JevReply {
        sequence: u64,
        signature: RequestSignature,
        sent: Vec<Candidate>,
        result: Result<JevResult, JevFailure>,
    },
    ExecutionDone {
        execution: u64,
        query_generation: u64,
        candidate: Candidate,
        executed_query: String,
        outcome: Outcome,
    },
    DebounceJudgment(u64),
    DebounceDeepSearch(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestSignature {
    pub query: String,
    pub candidate_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DocumentKey {
    id: String,
    title: String,
    keywords: Vec<String>,
}

impl DocumentKey {
    fn from_candidate(c: &Candidate) -> Self {
        Self {
            id: c.id.clone(),
            title: c.title.clone(),
            keywords: c.keywords.clone(),
        }
    }
}

/// Asynchronous dispatcher that the UI wires to tokio + calloop. Tests can inject a mock or no-op.
pub trait AsyncBackend: Send + Sync {
    fn spawn_load_cache(&self, store: IndexStore);
    fn spawn_build_index(
        &self,
        generation: u64,
        include_history: bool,
        scanner: Arc<LocalIndexScanner>,
        cancel: Arc<AtomicBool>,
    );
    fn spawn_load_recents(&self);
    fn spawn_deep_search(&self, generation: u64, query: String, cancel: Arc<AtomicBool>);
    fn spawn_jev_request(
        &self,
        sequence: u64,
        signature: RequestSignature,
        sent: Vec<Candidate>,
        request: JevRequest,
        api_key: Option<String>,
        cancel: Arc<AtomicBool>,
    );
    fn spawn_execute(
        &self,
        execution: u64,
        query_generation: u64,
        candidate: Candidate,
        executed_query: String,
    );
    fn schedule_debounce_judgment(&self, generation: u64, delay: Duration);
    fn schedule_debounce_deep_search(&self, generation: u64, delay: Duration);
    fn save_index_cache(&self, store: IndexStore, candidates: Vec<Candidate>);
}

/// No-op backend for synchronous unit tests.
pub struct NullBackend;
impl AsyncBackend for NullBackend {
    fn spawn_load_cache(&self, _: IndexStore) {}
    fn spawn_build_index(&self, _: u64, _: bool, _: Arc<LocalIndexScanner>, _: Arc<AtomicBool>) {}
    fn spawn_load_recents(&self) {}
    fn spawn_deep_search(&self, _: u64, _: String, _: Arc<AtomicBool>) {}
    fn spawn_jev_request(
        &self,
        _: u64,
        _: RequestSignature,
        _: Vec<Candidate>,
        _: JevRequest,
        _: Option<String>,
        _: Arc<AtomicBool>,
    ) {
    }
    fn spawn_execute(&self, _: u64, _: u64, _: Candidate, _: String) {}
    fn schedule_debounce_judgment(&self, _: u64, _: Duration) {}
    fn schedule_debounce_deep_search(&self, _: u64, _: Duration) {}
    fn save_index_cache(&self, _: IndexStore, _: Vec<Candidate>) {}
}

/// Production Tokio backend sending results back to the Wayland UI thread.
pub struct TokioBackend {
    rt: tokio::runtime::Handle,
    client: JevClient,
    tx: Arc<dyn Fn(ModelEvent) + Send + Sync>,
    judgment_timer: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    deep_search_timer: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
}

impl TokioBackend {
    pub fn new(
        rt: tokio::runtime::Handle,
        tx: impl Fn(ModelEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            rt,
            client: JevClient::new(),
            tx: Arc::new(tx),
            judgment_timer: std::sync::Mutex::new(None),
            deep_search_timer: std::sync::Mutex::new(None),
        }
    }
}

impl AsyncBackend for TokioBackend {
    fn spawn_load_cache(&self, store: IndexStore) {
        let tx = Arc::clone(&self.tx);
        self.rt.spawn_blocking(move || {
            if let Some(candidates) = store.load() {
                tx(ModelEvent::LoadedCachedIndex(candidates));
            }
        });
    }

    fn spawn_build_index(
        &self,
        generation: u64,
        include_history: bool,
        scanner: Arc<LocalIndexScanner>,
        cancel: Arc<AtomicBool>,
    ) {
        let tx = Arc::clone(&self.tx);
        self.rt.spawn_blocking(move || {
            let built = scanner.build(include_history, &cancel);
            if !cancel.load(Ordering::Relaxed) {
                tx(ModelEvent::IndexBuilt {
                    generation,
                    candidates: built.candidates,
                });
            }
        });
    }

    fn spawn_load_recents(&self) {
        let tx = Arc::clone(&self.tx);
        self.rt.spawn_blocking(move || {
            if let Some(home) = dirs::home_dir() {
                let xbel = RecentlyUsedXbel::load_default();
                let candidates = xbel.recent_candidates(
                    &home,
                    Utc::now(),
                    DeepSearch::RECENTLY_USED_DAYS,
                    DeepSearch::RECENTLY_USED_LIMIT,
                );
                tx(ModelEvent::RecentsLoaded(candidates));
            }
        });
    }

    fn spawn_deep_search(&self, generation: u64, query: String, cancel: Arc<AtomicBool>) {
        let tx = Arc::clone(&self.tx);
        self.rt.spawn_blocking(move || {
            if let Some(home) = dirs::home_dir() {
                let xbel = RecentlyUsedXbel::load_default();
                let candidates = DeepSearch::search(&query, &home, &xbel, Utc::now(), &cancel);
                if !cancel.load(Ordering::Relaxed) {
                    tx(ModelEvent::DeepSearchDone {
                        generation,
                        effective_query: query.trim().to_lowercase(),
                        candidates,
                    });
                }
            }
        });
    }

    fn spawn_jev_request(
        &self,
        sequence: u64,
        signature: RequestSignature,
        sent: Vec<Candidate>,
        request: JevRequest,
        api_key: Option<String>,
        cancel: Arc<AtomicBool>,
    ) {
        let client = self.client.clone();
        let tx = Arc::clone(&self.tx);
        self.rt.spawn(async move {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let result = client.ask(&request, api_key.as_deref()).await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            tx(ModelEvent::JevReply {
                sequence,
                signature,
                sent,
                result,
            });
        });
    }

    fn spawn_execute(
        &self,
        execution: u64,
        query_generation: u64,
        candidate: Candidate,
        executed_query: String,
    ) {
        let tx = Arc::clone(&self.tx);
        self.rt.spawn_blocking(move || {
            let outcome = Executor::perform(&candidate);
            tx(ModelEvent::ExecutionDone {
                execution,
                query_generation,
                candidate,
                executed_query,
                outcome,
            });
        });
    }

    fn schedule_debounce_judgment(&self, generation: u64, delay: Duration) {
        let tx = Arc::clone(&self.tx);
        let handle = self.rt.spawn(async move {
            tokio::time::sleep(delay).await;
            tx(ModelEvent::DebounceJudgment(generation));
        });
        if let Ok(mut guard) = self.judgment_timer.lock() {
            if let Some(prev) = guard.replace(handle.abort_handle()) {
                prev.abort();
            }
        }
    }

    fn schedule_debounce_deep_search(&self, generation: u64, delay: Duration) {
        let tx = Arc::clone(&self.tx);
        let handle = self.rt.spawn(async move {
            tokio::time::sleep(delay).await;
            tx(ModelEvent::DebounceDeepSearch(generation));
        });
        if let Ok(mut guard) = self.deep_search_timer.lock() {
            if let Some(prev) = guard.replace(handle.abort_handle()) {
                prev.abort();
            }
        }
    }

    fn save_index_cache(&self, store: IndexStore, candidates: Vec<Candidate>) {
        self.rt.spawn_blocking(move || {
            store.save(&candidates);
        });
    }
}

/// Core launcher state machine, faithful to Intern's Swift `InternModel`.
pub struct InternModel {
    pub query: String,
    pub scope: SearchScope,
    pub hits: Vec<RankedHit>,
    pub selection: usize,
    pub judgment: Option<JevJudgment>,
    pub judgment_is_fresh: bool,
    pub stats: LatencyStats,
    pub in_flight: usize,
    pub last_error: Option<String>,
    pub status: Option<String>,
    pub index_size: usize,
    pub is_indexing: bool,

    pub actions_visible: bool,
    pub action_selection: usize,
    pub workspace_name: String,
    pub saving_workspace: bool,
    pub confirmation: Option<Candidate>,
    pub is_executing: bool,

    // Embedded Settings & Preview overlays (native Wayland HUD)
    pub settings_visible: bool,
    pub settings_api_key_draft: String,
    pub settings_history_cleared: bool,
    pub settings_recording_hotkey: bool,
    pub settings_hotkey_status: Option<String>,
    pub preview_path: Option<PathBuf>,

    pub settings: Settings,
    pub settings_path: Option<PathBuf>,
    pub library: PersonalLibrary,

    pub judgment_delay: Duration,
    pub deep_search_delay: Duration,

    // Signals for the host UI
    pub should_hide: bool,
    pub should_quit: bool,

    // Internal caches & generations
    index: Vec<Candidate>,
    deep_candidates: Vec<Candidate>,
    recent_candidates: Vec<Candidate>,
    library_candidates: Vec<Candidate>,
    merged_entries: Option<Vec<Entry>>,
    documents: HashMap<DocumentKey, Document>,

    deep_query: String,
    prefiltered: Prefiltered,
    judged_query: String,
    last_request: Option<RequestSignature>,

    sequence: u64,
    query_generation: u64,
    index_generation: u64,
    execution_generation: u64,

    index_cancel: Arc<AtomicBool>,
    deep_cancel: Arc<AtomicBool>,
    request_cancel: Arc<AtomicBool>,
    judgment_debounce_pending: bool,

    manually_selected_id: Option<String>,
    member_selection: Option<HashSet<String>>,
    selected_member_candidates: HashMap<String, Candidate>,
    reviewed_group: Option<Vec<Candidate>>,

    retry_after: Option<Instant>,
    backoff_secs: f64,
    recents_refreshed: Option<Instant>,
    persisted_ids: HashSet<String>,
    persisted_at: Option<Instant>,

    pub is_showing: bool,
    context: LaunchContext,
    scanner: Arc<LocalIndexScanner>,
    index_store: Option<IndexStore>,
    backend: Arc<dyn AsyncBackend>,
}

impl InternModel {
    pub const READY_THRESHOLD: f64 = 0.60;
    pub const CERTAIN_TARGET_THRESHOLD: f64 = 0.90;
    pub const CERTAIN_SET_THRESHOLD: f64 = 0.75;
    pub const MISSING_API_KEY_MESSAGE: &'static str =
        "Add a TypeSafe key in Settings. Local search is available.";
    pub const COOLDOWN_MESSAGE: &'static str =
        "Online ranking is busy. Using local search until the cooldown ends.";
    pub const OVERSIZED_QUERY_MESSAGE: &'static str =
        "Query is too long for online ranking. Local results are available.";
    pub const RECENTS_INTERVAL: Duration = Duration::from_secs(30);
    pub const PERSIST_INTERVAL: Duration = Duration::from_secs(300);

    pub fn new(
        settings: Settings,
        settings_path: Option<PathBuf>,
        library: PersonalLibrary,
        index_store: Option<IndexStore>,
        backend: Arc<dyn AsyncBackend>,
    ) -> Self {
        let draft = settings.typesafe_api_key.clone();
        let debounce_ms = settings.clamped_debounce_ms();
        let deep_ms = (debounce_ms / 2).clamp(50, 500);
        let mut model = Self {
            query: String::new(),
            scope: SearchScope::All,
            hits: Vec::new(),
            selection: 0,
            judgment: None,
            judgment_is_fresh: false,
            stats: LatencyStats::default(),
            in_flight: 0,
            last_error: None,
            status: None,
            index_size: 0,
            is_indexing: false,
            actions_visible: false,
            action_selection: 0,
            workspace_name: String::new(),
            saving_workspace: false,
            confirmation: None,
            is_executing: false,
            settings_visible: false,
            settings_api_key_draft: draft,
            settings_history_cleared: false,
            settings_recording_hotkey: false,
            settings_hotkey_status: None,
            preview_path: None,
            settings,
            settings_path,
            library,
            judgment_delay: Duration::from_millis(debounce_ms),
            deep_search_delay: Duration::from_millis(deep_ms),
            should_hide: false,
            should_quit: false,
            index: Vec::new(),
            deep_candidates: Vec::new(),
            recent_candidates: Vec::new(),
            library_candidates: Vec::new(),
            merged_entries: None,
            documents: HashMap::new(),
            deep_query: String::new(),
            prefiltered: Prefiltered {
                candidates: Vec::new(),
                fuzzy: HashMap::new(),
                window: None,
            },
            judged_query: String::new(),
            last_request: None,
            sequence: 0,
            query_generation: 0,
            index_generation: 0,
            execution_generation: 0,
            index_cancel: Arc::new(AtomicBool::new(false)),
            deep_cancel: Arc::new(AtomicBool::new(false)),
            request_cancel: Arc::new(AtomicBool::new(false)),
            judgment_debounce_pending: false,
            manually_selected_id: None,
            member_selection: None,
            selected_member_candidates: HashMap::new(),
            reviewed_group: None,
            retry_after: None,
            backoff_secs: 0.0,
            recents_refreshed: None,
            persisted_ids: HashSet::new(),
            persisted_at: None,
            is_showing: false,
            context: LaunchContext::default(),
            scanner: Arc::new(LocalIndexScanner::new()),
            index_store: index_store.clone(),
            backend: Arc::clone(&backend),
        };
        model.library_candidates = model.visible_library_candidates();
        if let Some(store) = index_store {
            backend.spawn_load_cache(store);
        }
        model
    }

    pub fn is_local_only(&self) -> bool {
        self.settings.local_only
    }

    pub fn current_sequence(&self) -> u64 {
        self.sequence
    }

    pub fn current_query_generation(&self) -> u64 {
        self.query_generation
    }

    pub fn is_debouncing(&self) -> bool {
        self.judgment_debounce_pending
    }

    pub fn is_empty_query(&self) -> bool {
        self.query.trim().is_empty()
    }

    pub fn effective_query(&self) -> String {
        self.query.trim().to_lowercase()
    }

    pub fn needs_api_key(&self) -> bool {
        self.last_error.as_deref() == Some(Self::MISSING_API_KEY_MESSAGE)
    }

    pub fn has_api_key(&self) -> bool {
        JevClient::resolve_api_key(&self.settings.typesafe_api_key).is_some()
    }

    pub fn has_unsaved_api_key(&self) -> bool {
        self.settings_api_key_draft != self.settings.typesafe_api_key
    }

    pub fn top_hit(&self) -> Option<&RankedHit> {
        self.hits.get(self.selection).or_else(|| self.hits.first())
    }

    pub fn has_editable_group(&self) -> bool {
        self.member_selection.is_some() || self.hits.iter().any(|h| h.id() == Ranker::GROUP_ID)
    }

    pub fn selected_members(&self) -> Vec<Candidate> {
        if let Some(hit) = self.top_hit() {
            if let Payload::Group { members } = &hit.candidate.payload {
                return members.clone();
            }
        }
        if let Some(group) = self.hits.iter().find(|h| h.id() == Ranker::GROUP_ID) {
            if let Payload::Group { members } = &group.candidate.payload {
                return members.clone();
            }
        }
        Vec::new()
    }

    pub fn available_actions(&self) -> Vec<InternAction> {
        let Some(cand) = self.top_hit().map(|h| &h.candidate) else {
            return Vec::new();
        };
        let mut actions = vec![InternAction::Open];
        if matches!(cand.payload, Payload::File { .. }) {
            actions.push(InternAction::Preview);
        }
        if cand.file_path().is_some() {
            actions.push(InternAction::Reveal);
        }
        if Executor::copy_text(cand).is_some() {
            actions.push(InternAction::Copy);
        }
        if cand.is_openable() || cand.id.starts_with("workspace:") {
            actions.push(InternAction::Pin);
        }
        if cand.is_openable() {
            actions.push(InternAction::Member);
        }
        if matches!(cand.payload, Payload::Group { .. }) {
            actions.push(InternAction::ReviewGroup);
        }
        if self.selected_members().len() >= 2 {
            actions.push(InternAction::SaveWorkspace);
        }
        if cand.id.starts_with("workspace:") {
            actions.push(InternAction::DeleteWorkspace);
        }
        actions
    }

    pub fn is_ready(&self) -> bool {
        let Some(ref judgment) = self.judgment else {
            return false;
        };
        if !self.judgment_is_fresh
            || self.selection != 0
            || self.is_executing
            || self.confirmation.is_some()
            || judgment.none_probability >= 0.5
        {
            return false;
        }
        let Some(top) = self.hits.first() else {
            return false;
        };
        if top.id() == Ranker::GROUP_ID {
            return self.member_selection.is_none()
                && judgment.set_probability >= Self::CERTAIN_SET_THRESHOLD;
        }
        let jev_top = judgment
            .target_probabilities
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, _)| k.as_str());
        (judgment.ready >= Self::READY_THRESHOLD && jev_top == Some(top.id()))
            || top.jev_probability.unwrap_or(0.0) >= Self::CERTAIN_TARGET_THRESHOLD
    }

    pub fn is_refinement(judged: &str, current: &str) -> bool {
        if judged.is_empty() || current.is_empty() {
            return false;
        }
        current.starts_with(judged) || judged.starts_with(current)
    }

    pub fn panel_will_show(&mut self) {
        self.is_showing = true;
        self.should_hide = false;
        self.context = capture_context();
        self.status = None;
        self.library_candidates = self.visible_library_candidates();
        self.merged_entries = None;
        self.refresh_results();
        self.rebuild_index();
        self.refresh_recents();
    }

    pub fn reset(&mut self) {
        self.is_showing = false;
        self.should_hide = false;
        self.execution_generation += 1;
        self.is_executing = false;
        self.index_generation += 1;
        self.index_cancel.store(true, Ordering::Relaxed);
        self.is_indexing = false;
        self.query.clear();
        self.query_generation += 1;
        self.cancel_requests();
        self.hits.clear();
        self.selection = 0;
        self.judgment = None;
        self.judgment_is_fresh = false;
        self.judged_query.clear();
        self.last_request = None;
        self.confirmation = None;
        self.reviewed_group = None;
        self.member_selection = None;
        self.selected_member_candidates.clear();
        self.manually_selected_id = None;
        self.actions_visible = false;
        self.saving_workspace = false;
        self.settings_visible = false;
        self.settings_recording_hotkey = false;
        self.settings_hotkey_status = None;
        self.preview_path = None;
        self.workspace_name.clear();
        self.status = None;
        self.last_error = None;
    }

    pub fn set_query(&mut self, query: String) {
        if self.query != query {
            self.query = query;
            self.query_changed();
        }
    }

    pub fn set_scope(&mut self, scope: SearchScope) {
        if self.scope != scope {
            self.scope = scope;
            self.query_changed();
        }
    }

    pub fn cycle_scope(&mut self, backward: bool) {
        let next = if backward {
            self.scope.prev()
        } else {
            self.scope.next()
        };
        self.set_scope(next);
    }

    pub fn toggle_actions(&mut self) {
        if self.top_hit().is_none() {
            return;
        }
        self.actions_visible = !self.actions_visible;
        if self.actions_visible {
            self.action_selection = 0;
            self.manually_selected_id = self.top_hit().map(|h| h.id().to_string());
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.hits.is_empty() {
            return;
        }
        let max_idx = self.hits.len().saturating_sub(1) as isize;
        let next = (self.selection as isize + delta).clamp(0, max_idx) as usize;
        self.select(next);
    }

    pub fn select(&mut self, index: usize) {
        if index < self.hits.len() {
            self.selection = index;
            self.manually_selected_id = Some(self.hits[index].id().to_string());
            self.confirmation = None;
        }
    }

    pub fn move_action_selection(&mut self, delta: isize) {
        let count = self.available_actions().len();
        if count == 0 {
            self.action_selection = 0;
            return;
        }
        let max_idx = (count - 1) as isize;
        self.action_selection = (self.action_selection as isize + delta).clamp(0, max_idx) as usize;
    }

    pub fn perform_selected_action(&mut self) {
        let actions = self.available_actions();
        if let Some(&action) = actions.get(self.action_selection) {
            self.perform_action(action);
        }
    }

    pub fn perform_action(&mut self, action: InternAction) {
        match action {
            InternAction::Open => self.execute_selection(),
            InternAction::Preview => self.preview_selection(),
            InternAction::Reveal => self.reveal_selection(),
            InternAction::Copy => self.copy_selection(),
            InternAction::Pin => self.toggle_pin(),
            InternAction::Member => {
                if let Some(cand) = self.top_hit().map(|h| h.candidate.clone()) {
                    self.toggle_member(&cand);
                }
                self.actions_visible = false;
            }
            InternAction::ReviewGroup => self.review_group(),
            InternAction::SaveWorkspace => {
                self.workspace_name.clear();
                self.saving_workspace = true;
                self.actions_visible = false;
            }
            InternAction::DeleteWorkspace => self.delete_workspace(),
        }
    }

    pub fn open_settings(&mut self) {
        self.settings_api_key_draft = self.settings.typesafe_api_key.clone();
        self.settings_history_cleared = false;
        self.settings_recording_hotkey = false;
        self.settings_hotkey_status = None;
        self.settings_visible = true;
        self.actions_visible = false;
        self.saving_workspace = false;
        self.confirmation = None;
        self.preview_path = None;
    }

    pub fn adjust_debounce_ms(&mut self, delta: i64) {
        let current = self.settings.clamped_debounce_ms() as i64;
        let next = (current + delta).clamp(MIN_DEBOUNCE_MS as i64, MAX_DEBOUNCE_MS as i64) as u64;
        self.set_debounce_ms(next);
    }

    pub fn set_debounce_ms(&mut self, ms: u64) {
        let clamped = ms.clamp(MIN_DEBOUNCE_MS, MAX_DEBOUNCE_MS);
        self.settings.debounce_ms = clamped;
        self.judgment_delay = Duration::from_millis(clamped);
        self.deep_search_delay = Duration::from_millis((clamped / 2).clamp(50, 500));
        self.persist_settings();
    }

    pub fn set_hotkey(&mut self, raw: &str, apply_to_compositor: bool) {
        self.settings_recording_hotkey = false;
        let Some(spec) = HotkeySpec::parse(raw) else {
            self.settings_hotkey_status = Some("Invalid keybinding.".to_string());
            return;
        };
        let display = spec.display();
        self.settings.hotkey = display.clone();
        self.persist_settings();
        if apply_to_compositor {
            match apply_compositor_hotkey(&display) {
                Ok(msg) => self.settings_hotkey_status = Some(msg),
                Err(err) => self.settings_hotkey_status = Some(err),
            }
        } else {
            self.settings_hotkey_status = Some(format!("Saved {display}"));
        }
    }

    pub fn save_api_key(&mut self) {
        if !self.has_unsaved_api_key() {
            return;
        }
        let trimmed = self.settings_api_key_draft.trim().to_string();
        self.settings.typesafe_api_key = trimmed.clone();
        self.settings_api_key_draft = trimmed;
        self.retry_after = None;
        self.backoff_secs = 0.0;
        self.persist_settings();
        self.query_changed();
    }

    pub fn toggle_deep_search(&mut self) {
        self.settings.include_deep_search = !self.settings.include_deep_search;
        if !self.settings.include_deep_search {
            self.deep_candidates.clear();
            self.recent_candidates.clear();
            self.merged_entries = None;
        }
        self.persist_settings();
        self.query_changed();
    }

    pub fn toggle_browser_history(&mut self) {
        self.settings.include_browser_history = !self.settings.include_browser_history;
        self.index.clear();
        self.merged_entries = None;
        self.index_generation += 1;
        self.index_cancel.store(true, Ordering::Relaxed);
        self.is_indexing = false;
        self.library_candidates = self.visible_library_candidates();
        self.persist_settings();
        self.query_changed();
        if self.is_showing {
            self.rebuild_index();
        }
    }

    pub fn toggle_local_only(&mut self) {
        self.settings.local_only = !self.settings.local_only;
        self.persist_settings();
        self.query_changed();
    }

    fn persist_settings(&self) {
        if let Some(ref path) = self.settings_path {
            let _ = self.settings.save(path);
        }
    }

    pub fn toggle_member(&mut self, candidate: &Candidate) {
        if !candidate.is_openable() {
            return;
        }
        if self.member_selection.is_none() {
            self.selected_member_candidates = self
                .hits
                .iter()
                .filter(|h| h.in_set)
                .map(|h| (h.id().to_string(), h.candidate.clone()))
                .collect();
        }
        let mut members = self.member_selection.clone().unwrap_or_else(|| {
            self.hits
                .iter()
                .filter(|h| h.in_set)
                .map(|h| h.id().to_string())
                .collect()
        });
        if members.contains(&candidate.id) {
            members.remove(&candidate.id);
            self.selected_member_candidates.remove(&candidate.id);
        } else if members.len() < Ranker::MAXIMUM_SET_SIZE {
            members.insert(candidate.id.clone());
            self.selected_member_candidates
                .insert(candidate.id.clone(), candidate.clone());
        }
        self.member_selection = Some(members);
        self.confirmation = None;
        self.update_hits();
    }

    pub fn review_group(&mut self) {
        let members = match self.top_hit().map(|h| &h.candidate.payload) {
            Some(Payload::Group { members }) => members.clone(),
            _ => return,
        };
        self.sequence += 1;
        self.request_cancel.store(true, Ordering::Relaxed);
        self.in_flight = 0;
        self.judgment = None;
        self.judgment_is_fresh = false;
        self.member_selection = Some(members.iter().map(|m| m.id.clone()).collect());
        self.selected_member_candidates = members
            .iter()
            .map(|m| (m.id.clone(), m.clone()))
            .collect();
        self.reviewed_group = Some(members);
        self.manually_selected_id = Some(Ranker::GROUP_ID.to_string());
        self.actions_visible = false;
        self.refresh_results();
    }

    pub fn toggle_pin(&mut self) {
        let Some(cand) = self.top_hit().map(|h| h.candidate.clone()) else {
            return;
        };
        self.library.toggle_pin(&cand);
        self.library_candidates = self.visible_library_candidates();
        self.merged_entries = None;
        self.actions_visible = false;
        self.refresh_results();
        if !self.is_empty_query() {
            self.request_judgment();
        }
    }

    pub fn save_workspace(&mut self) {
        let members = self.selected_members();
        if !self.library.save_workspace(&self.workspace_name, &members) {
            self.status =
                Some("Use a name and 2–25 items. Up to 20 workspaces can be saved.".to_string());
            return;
        }
        self.saving_workspace = false;
        self.actions_visible = false;
        self.workspace_name.clear();
        self.status = Some("Workspace saved".to_string());
        self.library_candidates = self.visible_library_candidates();
        self.merged_entries = None;
        self.refresh_results();
        if !self.is_empty_query() {
            self.request_judgment();
        }
    }

    pub fn delete_workspace(&mut self) {
        let Some(cand) = self.top_hit().map(|h| h.candidate.clone()) else {
            return;
        };
        if !cand.id.starts_with("workspace:") {
            return;
        }
        self.library.delete_workspace(&cand.id);
        self.index.retain(|c| c.id != cand.id);
        self.deep_candidates.retain(|c| c.id != cand.id);
        self.library_candidates = self.visible_library_candidates();
        self.merged_entries = None;
        self.actions_visible = false;
        self.refresh_results();
        if !self.is_empty_query() {
            self.request_judgment();
        }
    }

    pub fn clear_history(&mut self) {
        self.library.clear_history();
        self.settings_history_cleared = true;
        self.library_candidates = self.visible_library_candidates();
        self.merged_entries = None;
        self.refresh_results();
        if !self.is_empty_query() {
            self.request_judgment();
        }
    }

    pub fn reveal_selection(&mut self) {
        let Some(cand) = self.top_hit().map(|h| h.candidate.clone()) else {
            return;
        };
        let Some(path) = cand.file_path().map(PathBuf::from) else {
            return;
        };
        if let Some(err) = Executor::validation_error(&cand) {
            self.actions_visible = false;
            self.last_error = Some(err);
            return;
        }
        let outcome = Executor::reveal_file(&path);
        self.actions_visible = false;
        if outcome.succeeded {
            self.status = Some(outcome.message);
            self.should_hide = true;
        } else {
            self.last_error = Some(outcome.message);
        }
    }

    pub fn preview_selection(&mut self) {
        let Some(cand) = self.top_hit().map(|h| h.candidate.clone()) else {
            return;
        };
        let Payload::File { path } = cand.payload else {
            return;
        };
        if !path.exists() {
            self.last_error = Some(format!("{} is no longer at its saved location.", cand.title));
            self.actions_visible = false;
            return;
        }
        self.actions_visible = false;
        self.preview_path = Some(path);
    }

    pub fn copy_selection(&mut self) {
        let Some(cand) = self.top_hit().map(|h| h.candidate.clone()) else {
            return;
        };
        let Some(text) = Executor::copy_text(&cand) else {
            return;
        };
        self.actions_visible = false;
        if Executor::copy_to_clipboard(&text) {
            self.last_error = None;
            self.status = Some("Copied".to_string());
        } else {
            self.status = None;
            self.last_error = Some("Couldn't write to the clipboard. Try again.".to_string());
        }
    }

    pub fn cancel_overlay(&mut self) -> bool {
        if self.preview_path.is_some() {
            self.preview_path = None;
            return true;
        }
        if self.settings_visible {
            self.settings_visible = false;
            return true;
        }
        if self.confirmation.is_some() {
            self.confirmation = None;
            return true;
        }
        if self.saving_workspace {
            self.saving_workspace = false;
            return true;
        }
        if self.actions_visible {
            self.actions_visible = false;
            return true;
        }
        false
    }

    pub fn execute_selection(&mut self) {
        if self.is_executing {
            return;
        }
        let Some(hit) = self.top_hit().cloned() else {
            return;
        };
        let candidate = self.confirmation.clone().unwrap_or(hit.candidate);
        if matches!(
            candidate.payload,
            Payload::Toggle {
                toggle: SystemToggle::EmptyTrash
            }
        ) && self.confirmation.as_ref().map(|c| &c.id) != Some(&candidate.id)
        {
            self.manually_selected_id = Some(candidate.id.clone());
            self.confirmation = Some(candidate);
            return;
        }
        self.confirmation = None;
        let executed_query = self.query.clone();
        let query_at_execution = self.query_generation;
        self.execution_generation += 1;
        let execution = self.execution_generation;
        self.is_executing = true;
        self.backend
            .spawn_execute(execution, query_at_execution, candidate, executed_query);
    }

    pub fn rebuild_index(&mut self) {
        self.index_generation += 1;
        let generation = self.index_generation;
        self.index_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.index_cancel = Arc::clone(&cancel);
        self.is_indexing = true;
        self.backend.spawn_build_index(
            generation,
            self.settings.include_browser_history,
            Arc::clone(&self.scanner),
            cancel,
        );
    }

    fn refresh_recents(&mut self) {
        if !self.settings.include_deep_search {
            if !self.recent_candidates.is_empty() {
                self.recent_candidates.clear();
                self.merged_entries = None;
            }
            return;
        }
        if let Some(last) = self.recents_refreshed {
            if last.elapsed() < Self::RECENTS_INTERVAL {
                return;
            }
        }
        self.recents_refreshed = Some(Instant::now());
        self.backend.spawn_load_recents();
    }

    pub fn replace_index(&mut self, candidates: Vec<Candidate>) {
        if candidates == self.index {
            return;
        }
        self.index_size = candidates.len();
        self.index = candidates;
        self.merged_entries = None;
        self.refresh_results();
        if !self.is_empty_query() && !self.judgment_debounce_pending {
            self.request_judgment();
        }
    }

    pub fn handle_event(&mut self, event: ModelEvent) {
        match event {
            ModelEvent::LoadedCachedIndex(candidates) => {
                if self.index.is_empty() {
                    let filtered = if self.settings.include_browser_history {
                        candidates
                    } else {
                        candidates
                            .into_iter()
                            .filter(|c| c.kind != ActionKind::OpenUrl)
                            .collect()
                    };
                    self.replace_index(filtered);
                }
            }
            ModelEvent::IndexBuilt {
                generation,
                candidates,
            } => {
                if generation != self.index_generation {
                    return;
                }
                self.is_indexing = false;
                self.persist_index_if_needed(&candidates);
                self.replace_index(candidates);
            }
            ModelEvent::RecentsLoaded(candidates) => {
                if candidates != self.recent_candidates {
                    self.recent_candidates = candidates;
                    self.merged_entries = None;
                    self.refresh_results();
                    if !self.is_empty_query() && !self.judgment_debounce_pending {
                        self.request_judgment();
                    }
                }
            }
            ModelEvent::DeepSearchDone {
                generation,
                effective_query,
                candidates,
            } => {
                if generation != self.query_generation {
                    return;
                }
                self.deep_query = effective_query;
                if candidates != self.deep_candidates {
                    self.deep_candidates = candidates;
                    self.merged_entries = None;
                }
                self.refresh_results();
                // Do not bypass the keystroke debounce while the user is still typing/backspacing.
                if !self.judgment_debounce_pending {
                    self.request_judgment();
                }
            }
            ModelEvent::DebounceJudgment(generation) => {
                if generation == self.query_generation {
                    self.judgment_debounce_pending = false;
                    self.request_judgment();
                }
            }
            ModelEvent::DebounceDeepSearch(generation) => {
                if generation == self.query_generation
                    && self.settings.include_deep_search
                    && matches!(self.scope, SearchScope::All | SearchScope::Files)
                    && !self.is_empty_query()
                {
                    self.deep_cancel.store(true, Ordering::Relaxed);
                    let cancel = Arc::new(AtomicBool::new(false));
                    self.deep_cancel = Arc::clone(&cancel);
                    self.backend
                        .spawn_deep_search(generation, self.query.clone(), cancel);
                }
            }
            ModelEvent::JevReply {
                sequence,
                signature,
                sent,
                result,
            } => {
                if sequence != self.sequence {
                    if result.is_ok() {
                        self.stats.record_stale();
                    }
                    return;
                }
                self.in_flight = 0;
                match result {
                    Ok(res) => {
                        let now_secs = Utc::now().timestamp_millis() as f64 / 1000.0;
                        self.stats.record_success(
                            res.latency_ms,
                            res.response.usage.input_tokens,
                            res.response.usage.output_tokens,
                            now_secs,
                        );
                        let Some(parsed) = JevQuestions::parse(&res.response, &sent) else {
                            self.judgment = None;
                            self.judgment_is_fresh = false;
                            self.last_error = Some(
                                "No usable online ranking returned. Local results are available."
                                    .to_string(),
                            );
                            self.update_hits();
                            return;
                        };
                        self.judgment = Some(parsed);
                        self.judged_query = signature.query;
                        self.backoff_secs = 0.0;
                        self.judgment_is_fresh = true;
                        self.last_error = None;
                        self.update_hits();
                    }
                    Err(failure) => {
                        self.stats.record_failure();
                        self.judgment_is_fresh = false;
                        if let JevFailure::RateLimited(delay) = &failure {
                            let delay_s = delay.as_secs_f64();
                            self.backoff_secs = delay_s.max((self.backoff_secs * 2.0).max(15.0).min(60.0));
                            self.retry_after =
                                Some(Instant::now() + Duration::from_secs_f64(self.backoff_secs));
                        }
                        self.last_error = Some(failure.to_string());
                        self.update_hits();
                    }
                }
            }
            ModelEvent::ExecutionDone {
                execution,
                query_generation,
                candidate,
                executed_query,
                outcome,
            } => {
                if execution == self.execution_generation {
                    self.is_executing = false;
                }
                if outcome.succeeded {
                    self.library.record(&candidate, &executed_query, Utc::now());
                    self.library_candidates = self.visible_library_candidates();
                    self.merged_entries = None;
                }
                if execution != self.execution_generation
                    || query_generation != self.query_generation
                {
                    return;
                }
                if outcome.succeeded {
                    self.status = Some(outcome.message);
                    self.last_error = None;
                    self.should_hide = true;
                } else {
                    self.status = None;
                    self.last_error = Some(outcome.message);
                    self.sequence += 1;
                    self.request_cancel.store(true, Ordering::Relaxed);
                    self.in_flight = 0;
                    self.judgment = None;
                    self.judgment_is_fresh = false;
                    if let Some(path) = candidate.file_path() {
                        if !path.exists() {
                            self.index.retain(|c| c.id != candidate.id);
                            self.deep_candidates.retain(|c| c.id != candidate.id);
                            self.recent_candidates.retain(|c| c.id != candidate.id);
                            self.library_candidates.retain(|c| c.id != candidate.id);
                            if let Some(ref mut ms) = self.member_selection {
                                ms.remove(&candidate.id);
                            }
                            self.selected_member_candidates.remove(&candidate.id);
                            if let Some(ref mut rg) = self.reviewed_group {
                                rg.retain(|c| c.id != candidate.id);
                            }
                            self.merged_entries = None;
                        }
                    }
                    self.refresh_results();
                }
            }
        }
    }

    fn persist_index_if_needed(&mut self, candidates: &[Candidate]) {
        let Some(ref store) = self.index_store else {
            return;
        };
        if candidates.is_empty() {
            return;
        }
        let ids: HashSet<String> = candidates.iter().map(|c| c.id.clone()).collect();
        let expired = self
            .persisted_at
            .map(|t| t.elapsed() >= Self::PERSIST_INTERVAL)
            .unwrap_or(true);
        if ids != self.persisted_ids || expired {
            self.persisted_ids = ids;
            self.persisted_at = Some(Instant::now());
            self.backend.save_index_cache(store.clone(), candidates.to_vec());
        }
    }

    fn query_changed(&mut self) {
        self.query_generation += 1;
        let generation = self.query_generation;
        self.manually_selected_id = None;
        self.member_selection = None;
        self.selected_member_candidates.clear();
        self.reviewed_group = None;
        self.confirmation = None;
        self.actions_visible = false;
        self.saving_workspace = false;
        self.status = None;
        self.last_error = None;
        self.selection = 0;
        self.cancel_requests();

        let eff = self.effective_query();
        let refining = Self::is_refinement(&self.judged_query, &eff);
        if self.judgment.is_some() && refining {
            self.judgment_is_fresh = false;
        } else {
            self.judgment = None;
            self.judgment_is_fresh = false;
        }
        if !self.deep_candidates.is_empty()
            && (self.is_empty_query() || !Self::is_refinement(&self.deep_query, &eff))
        {
            self.deep_candidates.clear();
            self.merged_entries = None;
        }
        self.refresh_results();
        if self.is_empty_query() {
            self.judgment_debounce_pending = false;
            return;
        }
        self.judgment_debounce_pending = true;
        if !self.is_local_only() {
            if self.query.len() > JevQuestions::MAX_QUERY_BYTES {
                self.last_error = Some(Self::OVERSIZED_QUERY_MESSAGE.to_string());
            } else if self.retry_after.is_some_and(|t| Instant::now() < t) {
                self.last_error = Some(Self::COOLDOWN_MESSAGE.to_string());
            }
        }
        self.backend
            .schedule_debounce_judgment(generation, self.judgment_delay);
        if self.settings.include_deep_search
            && matches!(self.scope, SearchScope::All | SearchScope::Files)
        {
            self.backend
                .schedule_debounce_deep_search(generation, self.deep_search_delay);
        }
    }

    fn cancel_requests(&mut self) {
        self.judgment_debounce_pending = false;
        self.deep_cancel.store(true, Ordering::Relaxed);
        self.sequence += 1;
        self.request_cancel.store(true, Ordering::Relaxed);
        self.in_flight = 0;
    }

    fn ensure_merged_entries(&mut self) {
        if self.merged_entries.is_some() {
            return;
        }
        let now = Utc::now();
        let mut candidates: HashMap<String, Candidate> = HashMap::new();
        for item in self
            .library_candidates
            .iter()
            .chain(self.index.iter())
            .chain(self.recent_candidates.iter())
            .chain(self.deep_candidates.iter())
        {
            if matches!(item.payload, Payload::File { .. }) {
                if let Some(opened) = self
                    .library
                    .snapshot
                    .records
                    .get(&item.id)
                    .and_then(|r| r.last_opened)
                {
                    if item.last_opened_at.is_none_or(|existing| opened > existing) {
                        let mut updated = item.clone();
                        let age_days =
                            ((now - opened).num_milliseconds() as f64 / 86_400_000.0).max(0.0);
                        updated.subtitle.push_str(" · ");
                        updated.subtitle.push_str(
                            &LocalIndex::recency(age_days)
                                .replace("modified", "opened in launcher"),
                        );
                        updated.last_opened_at = Some(opened);
                        candidates.insert(updated.id.clone(), updated);
                        continue;
                    }
                }
            }
            candidates.insert(item.id.clone(), item.clone());
        }

        let mut all: Vec<Candidate> = candidates
            .values()
            .map(|c| match &c.payload {
                Payload::Group { members } => {
                    let mut updated = c.clone();
                    updated.payload = Payload::Group {
                        members: members
                            .iter()
                            .map(|m| candidates.get(&m.id).cloned().unwrap_or_else(|| m.clone()))
                            .collect(),
                    };
                    updated
                }
                _ => c.clone(),
            })
            .collect();
        all.sort_by(|a, b| a.id.cmp(&b.id));

        let mut retained = HashMap::with_capacity(all.len());
        let mut entries = Vec::with_capacity(all.len());
        for cand in all {
            let key = DocumentKey::from_candidate(&cand);
            let doc = self
                .documents
                .get(&key)
                .cloned()
                .unwrap_or_else(|| Document::new(&cand));
            retained.insert(key, doc.clone());
            entries.push(Entry {
                candidate: cand,
                document: doc,
            });
        }
        self.documents = retained;
        self.merged_entries = Some(entries);
    }

    pub fn refresh_results(&mut self) {
        if let Some(ref reviewed) = self.reviewed_group {
            let fuzzy: HashMap<String, f64> =
                reviewed.iter().map(|c| (c.id.clone(), 1.0)).collect();
            self.prefiltered = Prefiltered {
                candidates: reviewed.clone(),
                fuzzy,
                window: None,
            };
            self.update_hits();
            return;
        }
        self.ensure_merged_entries();
        let entries = self.merged_entries.as_ref().unwrap();
        if self.is_empty_query() {
            let all_cands: Vec<Candidate> = entries.iter().map(|e| e.candidate.clone()).collect();
            self.hits = self.library.home(&all_cands, self.scope);
            self.selection = self
                .manually_selected_id
                .as_deref()
                .and_then(|id| self.hits.iter().position(|h| h.id() == id))
                .unwrap_or_else(|| self.selection.min(self.hits.len().saturating_sub(1)));
            return;
        }
        let now = Utc::now();
        let boosts = self.library.boosts(&self.query, now);
        self.prefiltered = Ranker::prefilter(&self.query, entries, now, self.scope, &boosts);
        self.update_hits();
    }

    fn update_hits(&mut self) {
        let mut ranked = Ranker::rank(
            &self.prefiltered,
            self.judgment.as_ref(),
            self.judgment_is_fresh,
        );
        if let Some(ref member_selection) = self.member_selection {
            ranked.retain(|h| h.id() != Ranker::GROUP_ID);
            let visible: HashSet<String> = ranked.iter().map(|h| h.id().to_string()).collect();
            let mut extra: Vec<&Candidate> = self
                .selected_member_candidates
                .values()
                .filter(|c| !visible.contains(&c.id))
                .collect();
            extra.sort_by(|a, b| a.id.cmp(&b.id));
            for cand in extra {
                ranked.push(RankedHit {
                    candidate: cand.clone(),
                    fuzzy: 0.0,
                    jev_probability: None,
                    match_probability: None,
                    in_set: true,
                    score: 0.0,
                });
            }
            for hit in &mut ranked {
                hit.in_set = member_selection.contains(hit.id());
            }
            let members: Vec<Candidate> = ranked
                .iter()
                .filter(|h| h.in_set)
                .map(|h| h.candidate.clone())
                .collect();
            if !members.is_empty() {
                ranked.insert(
                    0,
                    RankedHit {
                        candidate: Ranker::group_candidate(&members),
                        fuzzy: 0.0,
                        jev_probability: None,
                        match_probability: None,
                        in_set: false,
                        score: 1.0,
                    },
                );
            }
        }
        self.hits = ranked;
        self.selection = self
            .manually_selected_id
            .as_deref()
            .and_then(|id| self.hits.iter().position(|h| h.id() == id))
            .unwrap_or(0);
    }

    pub fn request_judgment(&mut self) {
        let signature = RequestSignature {
            query: self.effective_query(),
            candidate_ids: self
                .prefiltered
                .candidates
                .iter()
                .map(|c| c.id.clone())
                .collect(),
        };
        if !self.is_empty_query()
            && self.reviewed_group.is_none()
            && self.judgment.is_some()
            && self.judged_query == signature.query
            && self.last_request.as_ref() == Some(&signature)
        {
            if !self.judgment_is_fresh {
                self.judgment_is_fresh = true;
                self.update_hits();
            }
            return;
        }
        if self.in_flight > 0 && self.last_request.as_ref() == Some(&signature) {
            return;
        }
        self.sequence += 1;
        let seq = self.sequence;
        self.request_cancel.store(true, Ordering::Relaxed);
        self.in_flight = 0;

        if self.is_empty_query()
            || self.reviewed_group.is_some()
            || self.prefiltered.candidates.is_empty()
            || self.is_local_only()
        {
            return;
        }
        if self.retry_after.is_some_and(|t| Instant::now() < t) {
            self.last_error = Some(Self::COOLDOWN_MESSAGE.to_string());
            return;
        }
        if self.query.len() > JevQuestions::MAX_QUERY_BYTES {
            self.last_error = Some(Self::OVERSIZED_QUERY_MESSAGE.to_string());
            return;
        }

        let api_key = JevClient::resolve_api_key(&self.settings.typesafe_api_key);
        let request = JevQuestions::build_request(
            &self.query,
            &self.context,
            &self.prefiltered.candidates,
            self.prefiltered.window.as_ref(),
            Utc::now(),
        );
        let sent = self.prefiltered.candidates.clone();
        self.last_request = Some(signature.clone());
        self.in_flight = 1;
        if self.judgment.is_some() && self.judgment_is_fresh {
            self.judgment_is_fresh = false;
            self.update_hits();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.request_cancel = Arc::clone(&cancel);
        self.backend
            .spawn_jev_request(seq, signature, sent, request, api_key, cancel);
    }

    fn visible_library_candidates(&self) -> Vec<Candidate> {
        self.library
            .candidates(Utc::now())
            .into_iter()
            .filter(|c| {
                self.settings.include_browser_history
                    || c.kind != ActionKind::OpenUrl
                    || self.library.is_pinned(c)
            })
            .collect()
    }
}
