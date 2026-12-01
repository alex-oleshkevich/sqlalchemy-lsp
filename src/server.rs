use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use dashmap::{DashMap, mapref::entry::Entry};
use serde::{Deserialize, Serialize};
use tokio::{sync::mpsc, task::JoinHandle};
use tower_lsp_server::{
    Client, LanguageServer,
    jsonrpc::{Error as RpcError, Result},
    ls_types::{
        CodeAction, CodeActionKind, CodeActionOptions, CodeActionOrCommand, CodeActionParams,
        CodeActionProviderCapability, CodeLens, CodeLensOptions, CodeLensParams, CompletionOptions,
        CompletionParams, CompletionResponse, Diagnostic, DiagnosticOptions,
        DiagnosticServerCapabilities, DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
        DidChangeWatchedFilesRegistrationOptions, DidChangeWorkspaceFoldersParams,
        DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
        DocumentDiagnosticParams, DocumentDiagnosticReport, DocumentDiagnosticReportResult,
        DocumentLink, DocumentLinkOptions, DocumentLinkParams, ExecuteCommandOptions,
        ExecuteCommandParams, FileChangeType, FileEvent, FileSystemWatcher,
        FullDocumentDiagnosticReport, GlobPattern, GotoDefinitionParams, GotoDefinitionResponse,
        Hover, HoverParams, InitializeParams, InitializeResult, InitializedParams, InlayHint,
        InlayHintParams, Location, MessageType, NumberOrString, OneOf, Position,
        PositionEncodingKind, PrepareRenameResponse, ProgressParams, ProgressParamsValue, Range,
        ReferenceParams, Registration, RelatedFullDocumentDiagnosticReport,
        RelatedUnchangedDocumentDiagnosticReport, RenameOptions, RenameParams, SaveOptions,
        ServerCapabilities, ServerInfo, SignatureHelpOptions, SignatureHelpParams,
        TextDocumentContentChangeEvent, TextDocumentPositionParams, TextDocumentSyncCapability,
        TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions,
        UnchangedDocumentDiagnosticReport, Uri, WorkDoneProgress, WorkDoneProgressBegin,
        WorkDoneProgressCreateParams, WorkDoneProgressEnd, WorkDoneProgressReport,
        WorkspaceDiagnosticParams, WorkspaceDiagnosticReport,
        WorkspaceDiagnosticReportPartialResult, WorkspaceDiagnosticReportResult,
        WorkspaceDocumentDiagnosticReport, WorkspaceEdit, WorkspaceFoldersServerCapabilities,
        WorkspaceFullDocumentDiagnosticReport, WorkspaceServerCapabilities, WorkspaceSymbolOptions,
        WorkspaceSymbolParams, WorkspaceSymbolResponse, WorkspaceUnchangedDocumentDiagnosticReport,
        notification::Notification,
    },
};

use crate::{
    features::{
        code_action, code_lens, completion, definition, document_link, hover, inlay_hints,
        references, rename, schema, signature_help, symbols,
    },
    pipeline::{Pass2Ctx, is_skipped_dir, run_pass1, run_pass2},
    state::{ScopeFilter, WorkspaceState},
    util::positions::{apply_changes, position_to_utf8, range_from_utf8, range_to_utf8},
};

// ── Shared helpers ────────────────────────────────────────────────────────────

/// Lock a std mutex, recovering the guard if a panicking holder poisoned it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run a synchronous feature call so that a panic inside it is logged and turned into
/// `None` (a null/empty reply) instead of leaving the request unanswered.
fn guarded<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            tracing::error!(handler = what, panic = %msg, "request handler panicked");
            None
        }
    }
}

/// Apply `changes` to the stored text of `uri` atomically (one shard write-lock), so
/// edits applied in handler-arrival order can never interleave.
fn apply_document_changes(
    state: &WorkspaceState,
    uri: &Uri,
    changes: &[TextDocumentContentChangeEvent],
    encoding: &PositionEncodingKind,
) {
    match state.file_sources.entry(uri.clone()) {
        Entry::Occupied(mut e) => {
            let next = apply_changes(e.get(), changes, encoding);
            *e.get_mut() = next;
        }
        Entry::Vacant(v) => {
            v.insert(apply_changes("", changes, encoding));
        }
    }
}

/// Converts positions between the client's negotiated encoding and the UTF-8 byte
/// columns every feature works in, using the text of the file a position belongs to.
/// Identity (no lookups) when UTF-8 was negotiated.
struct Conv<'a> {
    state: &'a WorkspaceState,
    enc: &'a PositionEncodingKind,
}

impl Conv<'_> {
    fn identity(&self) -> bool {
        *self.enc == PositionEncodingKind::UTF8
    }

    fn in_pos(&self, uri: &Uri, pos: Position) -> Position {
        if self.identity() {
            return pos;
        }
        match self.state.file_sources.get(uri) {
            Some(src) => position_to_utf8(&src, pos, self.enc),
            None => pos,
        }
    }

    fn in_range(&self, uri: &Uri, r: Range) -> Range {
        if self.identity() {
            return r;
        }
        match self.state.file_sources.get(uri) {
            Some(src) => range_to_utf8(&src, r, self.enc),
            None => r,
        }
    }

    fn out_range(&self, uri: &Uri, r: Range) -> Range {
        if self.identity() {
            return r;
        }
        match self.state.file_sources.get(uri) {
            Some(src) => range_from_utf8(&src, r, self.enc),
            None => r,
        }
    }

    fn out_pos(&self, uri: &Uri, pos: Position) -> Position {
        self.out_range(
            uri,
            Range {
                start: pos,
                end: pos,
            },
        )
        .start
    }

    fn out_location(&self, loc: &mut Location) {
        loc.range = self.out_range(&loc.uri, loc.range);
    }

    fn out_diagnostics(&self, uri: &Uri, diags: &mut [Diagnostic]) {
        if self.identity() {
            return;
        }
        if let Some(src) = self.state.file_sources.get(uri) {
            crate::util::positions::diagnostics_from_utf8(&src, diags, self.enc);
        }
    }

    fn out_edit(&self, edit: &mut WorkspaceEdit) {
        if self.identity() {
            return;
        }
        for (uri, edits) in edit.changes.iter_mut().flatten() {
            for e in edits {
                e.range = self.out_range(uri, e.range);
            }
        }
    }
}

impl Conv<'_> {
    /// Lens range plus the positions inside its command arguments.
    fn out_lens(&self, uri: &Uri, lens: &mut CodeLens) {
        lens.range = self.out_range(uri, lens.range);
        if let Some(args) = lens.command.as_mut().and_then(|c| c.arguments.as_mut()) {
            self.out_command_args(args);
        }
    }

    /// Convert the byte-column `Position` / `Location`s a `showReferences`-style command
    /// carries (`[uri, position, locations]`) into the client's encoding.
    fn out_command_args(&self, args: &mut [serde_json::Value]) {
        if self.identity() {
            return;
        }
        let owner = args
            .first()
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Uri>().ok());
        for arg in args.iter_mut() {
            if let Ok(mut loc) = serde_json::from_value::<Location>(arg.clone()) {
                self.out_location(&mut loc);
                if let Ok(v) = serde_json::to_value(loc) {
                    *arg = v;
                }
            } else if let Ok(mut locs) = serde_json::from_value::<Vec<Location>>(arg.clone()) {
                for l in &mut locs {
                    self.out_location(l);
                }
                if let Ok(v) = serde_json::to_value(locs) {
                    *arg = v;
                }
            } else if let (Some(uri), Ok(pos)) = (
                owner.as_ref(),
                serde_json::from_value::<Position>(arg.clone()),
            ) {
                if let Ok(v) = serde_json::to_value(self.out_pos(uri, pos)) {
                    *arg = v;
                }
            }
        }
    }
}

// ── Workspace pull diagnostics (REQ-ARCH-17) ──────────────────────────────────

/// Reports per `$/progress` partial-result batch.
const WORKSPACE_DIAGNOSTIC_BATCH: usize = 100;

/// `$/progress` carrying a partial result (the typed `ProgressParams` only models
/// work-done progress).
enum PartialProgress {}

#[derive(Serialize, Deserialize)]
struct PartialProgressParams {
    token: NumberOrString,
    value: WorkspaceDiagnosticReportPartialResult,
}

impl Notification for PartialProgress {
    type Params = PartialProgressParams;
    const METHOD: &'static str = "$/progress";
}

/// Stable content hash of a resolved diagnostic list; shared by `textDocument/diagnostic` and
/// `workspace/diagnostic` so ids are interchangeable. Independent of the pass-2 generation.
fn diagnostics_result_id(diags: &[Diagnostic]) -> String {
    let mut h = DefaultHasher::new();
    // Serializing a `Diagnostic` cannot fail.
    serde_json::to_string(diags)
        .unwrap_or_default()
        .hash(&mut h);
    format!("{:016x}", h.finish())
}

fn diagnostics_result_id_of(state: &WorkspaceState, uri: &Uri) -> String {
    match state.diagnostics.get(uri) {
        Some(d) => diagnostics_result_id(&d),
        None => diagnostics_result_id(&[]),
    }
}

/// Every indexed URI inside a workspace folder, plus every open buffer, in URI order.
fn workspace_diagnostic_files(state: &WorkspaceState, roots: &[Uri]) -> Vec<Uri> {
    let mut all = indexed_uris(state);
    all.extend(state.file_facts.iter().map(|e| e.key().clone()));
    let mut files: Vec<Uri> = all
        .into_iter()
        .filter(|u| state.open_uris.contains_key(u) || in_scan_scope(roots, u))
        .collect();
    files.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    files
}

/// One report per indexed file: `unchanged` when the client's `previous` id is current,
/// otherwise full; then one empty full report for each previously known URI that is gone.
fn workspace_diagnostic_reports(
    state: &WorkspaceState,
    roots: &[Uri],
    enc: &PositionEncodingKind,
    previous: &HashMap<Uri, String>,
) -> Vec<WorkspaceDocumentDiagnosticReport> {
    let conv = Conv { state, enc };
    let files = workspace_diagnostic_files(state, roots);
    let cleared_id = diagnostics_result_id(&[]);
    let mut out = Vec::with_capacity(files.len());
    for uri in &files {
        let (result_id, mut items) = match state.diagnostics.get(uri) {
            Some(d) => {
                let id = diagnostics_result_id(&d);
                if previous.get(uri) == Some(&id) {
                    out.push(unchanged_report(uri, id));
                    continue;
                }
                (id, d.clone())
            }
            None => {
                if previous.get(uri) == Some(&cleared_id) {
                    out.push(unchanged_report(uri, cleared_id.clone()));
                    continue;
                }
                (cleared_id.clone(), Vec::new())
            }
        };
        conv.out_diagnostics(uri, &mut items);
        out.push(full_report(uri, result_id, items));
    }
    // Deleted files: clear once. A client already holding the empty id has nothing to clear.
    let current: HashSet<&Uri> = files.iter().collect();
    let mut gone: Vec<(&Uri, &String)> = previous
        .iter()
        .filter(|(u, v)| !current.contains(u) && **v != cleared_id)
        .collect();
    gone.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    for (uri, _) in gone {
        out.push(full_report(uri, cleared_id.clone(), Vec::new()));
    }
    out
}

fn full_report(
    uri: &Uri,
    result_id: String,
    items: Vec<Diagnostic>,
) -> WorkspaceDocumentDiagnosticReport {
    WorkspaceDocumentDiagnosticReport::Full(WorkspaceFullDocumentDiagnosticReport {
        uri: uri.clone(),
        version: None,
        full_document_diagnostic_report: FullDocumentDiagnosticReport {
            result_id: Some(result_id),
            items,
        },
    })
}

fn unchanged_report(uri: &Uri, result_id: String) -> WorkspaceDocumentDiagnosticReport {
    WorkspaceDocumentDiagnosticReport::Unchanged(WorkspaceUnchangedDocumentDiagnosticReport {
        uri: uri.clone(),
        version: None,
        unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport { result_id },
    })
}

// ── Schema command arguments (REQ-SCHEMA-03/10) ──────────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum SchemaRequest {
    Full {
        format: String,
    },
    Scoped {
        model: String,
        hops: usize,
        format: String,
    },
}

fn schema_format(v: &str) -> std::result::Result<String, String> {
    match v {
        "mermaid" | "graphviz" | "ascii" => Ok(v.to_string()),
        other => Err(format!(
            "unknown schema format `{other}` (expected mermaid, graphviz or ascii)"
        )),
    }
}

/// First `showSchema` argument: absent → full mermaid; a format string; or
/// `{ model?, hops?, format? }` (no `model` → full schema in `format`).
fn parse_schema_args(args: &[serde_json::Value]) -> std::result::Result<SchemaRequest, String> {
    use serde_json::Value;
    let full = |format: String| SchemaRequest::Full { format };
    match args.first() {
        None | Some(Value::Null) => Ok(full("mermaid".to_string())),
        Some(Value::String(s)) => Ok(full(schema_format(s)?)),
        Some(Value::Object(o)) => {
            let format = match o.get("format") {
                None | Some(Value::Null) => "mermaid".to_string(),
                Some(Value::String(s)) => schema_format(s)?,
                Some(_) => return Err("`format` must be a string".to_string()),
            };
            let hops = match o.get("hops") {
                None | Some(Value::Null) => 1,
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| "`hops` must be a non-negative integer".to_string())?,
            };
            match o.get("model") {
                None | Some(Value::Null) => Ok(full(format)),
                Some(Value::String(m)) => Ok(SchemaRequest::Scoped {
                    model: m.clone(),
                    hops,
                    format,
                }),
                Some(_) => Err("`model` must be a string".to_string()),
            }
        }
        Some(_) => Err("argument must be a format string or an options object".to_string()),
    }
}

/// True when `uri` is a `.py` file the startup scan would visit: inside one of `roots`
/// and not below a hidden/cache directory.
fn in_scan_scope(roots: &[Uri], uri: &Uri) -> bool {
    let Some(path) = uri.to_file_path() else {
        return false;
    };
    roots.iter().filter_map(|r| r.to_file_path()).any(|root| {
        path.strip_prefix(root.as_ref()).is_ok_and(|rel| {
            rel.parent().is_none_or(|p| {
                p.components()
                    .all(|c| !is_skipped_dir(&c.as_os_str().to_string_lossy()))
            })
        })
    })
}

/// Path of `path` relative to the first workspace root containing it.
fn rel_to_roots(roots: &[Uri], path: &Path) -> Option<PathBuf> {
    roots
        .iter()
        .filter_map(|r| r.to_file_path())
        .find_map(|root| path.strip_prefix(root.as_ref()).ok().map(Path::to_path_buf))
}

/// The scan scope (`model_paths` / `alembic_path`) of the current config.
async fn scope_filter(state: &WorkspaceState) -> ScopeFilter {
    ScopeFilter::new(&*state.config.read().await)
}

/// The startup scan only indexes files inside the configured scope that look like
/// SQLAlchemy or Alembic code.
fn admits_file(filter: &ScopeFilter, roots: &[Uri], path: &Path, source: &str) -> bool {
    rel_to_roots(roots, path).is_some_and(|rel| filter.admits(&rel, source))
}

/// Remove `uri`'s serializing lock when no task holds or waits on it (REQ-ARCH-09 locks must
/// not outlive the file). Atomic with `Backend::uri_lock`, which clones under the shard lock.
fn evict_uri_lock(locks: &DashMap<Uri, Arc<tokio::sync::Mutex<()>>>, uri: &Uri) {
    locks.remove_if(uri, |_, l| Arc::strong_count(l) == 1);
}

/// Every URI that currently has any indexed data.
fn indexed_uris(state: &WorkspaceState) -> HashSet<Uri> {
    let mut out: HashSet<Uri> = HashSet::new();
    out.extend(state.file_sources.iter().map(|e| e.key().clone()));
    out.extend(state.file_models.iter().map(|e| e.key().clone()));
    out.extend(state.migration_files.iter().map(|e| e.key().clone()));
    out.extend(state.diagnostics.iter().map(|e| e.key().clone()));
    out
}

// ── Pass environment ──────────────────────────────────────────────────────────

/// Everything a spawned Pass 1 / Pass 2 task needs, cheap to clone.
#[derive(Clone)]
struct Env {
    state: Arc<WorkspaceState>,
    client: Client,
    /// Monotonic counter bumped on every Pass 1 change; used to detect superseded Pass 2 tasks.
    generation: Arc<AtomicU64>,
    /// Handle for the current pending debounce task (aborted and replaced on each new change).
    debounce_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    inlay_refresh: bool,
    diag_refresh: bool,
    code_lens_refresh: bool,
    encoding: PositionEncodingKind,
    /// Workspace roots, for per-path config overrides in Pass 2.
    roots: Arc<Mutex<Vec<Uri>>>,
    /// Per-URI Pass 1 locks (shared with `Backend`), so purges can evict them.
    uri_locks: Arc<DashMap<Uri, Arc<tokio::sync::Mutex<()>>>>,
    /// True when the client advertised `window.workDoneProgress`.
    progress_supported: bool,
}

impl Env {
    /// Pass 1 for `uri`; the parse tree is kept only while the file is open in the editor.
    async fn pass1(&self, uri: Uri, source: String) {
        run_pass1(uri.clone(), source, &self.state, &self.client).await;
        self.state.release_tree_if_closed(&uri);
    }

    /// `workspace/codeLens/refresh` after a relink, so lens counts re-resolve (REQ-ARCH-13).
    async fn refresh_code_lenses(&self) {
        if self.code_lens_refresh {
            let _ = self.client.code_lens_refresh().await;
        }
    }

    /// Bump the generation counter and schedule a debounced Pass 2 (~300 ms). Any
    /// previously pending Pass 2 task is aborted. Must run *after* Pass 1 has stored the
    /// edit's facts, or Pass 2 can relink on stale state with no later relink to correct it.
    ///
    /// The generation is bumped while holding the handle mutex, so the order of bumps
    /// matches the order in which handles replace each other: the task holding the
    /// highest generation is always the one left running.
    fn schedule_relink(&self) {
        let mut guard = lock(&self.debounce_handle);
        let target = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let env = self.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            // Discard this Pass 2 if a newer change has superseded it.
            if env.generation.load(Ordering::SeqCst) != target {
                return;
            }
            let roots = lock(&env.roots).clone();
            run_pass2(
                &env.state,
                &Pass2Ctx {
                    client: &env.client,
                    roots: &roots,
                    inlay_refresh: env.inlay_refresh,
                    diag_refresh: env.diag_refresh,
                    encoding: &env.encoding,
                    generation: &env.generation,
                    expected: target,
                },
            )
            .await;
            env.refresh_code_lenses().await;
        });
        let old = guard.replace(handle);
        drop(guard);
        if let Some(h) = old {
            h.abort();
        }
    }
}

// ── Backend struct ────────────────────────────────────────────────────────────

pub struct Backend {
    client: Client,
    state: Arc<WorkspaceState>,
    /// Monotonic counter bumped on every Pass 1 change; used to detect superseded Pass 2 tasks.
    generation: Arc<AtomicU64>,
    /// True when UTF-8 position encoding was negotiated; false means UTF-16 (the LSP default).
    uses_utf8: Arc<AtomicBool>,
    /// Handle for the current pending debounce task (aborted and replaced on each new change).
    debounce_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// True when the client advertised `workspace.inlayHint.refreshSupport`.
    supports_inlay_hint_refresh: Arc<AtomicBool>,
    /// True when the client advertised `workspace.diagnostics.refreshSupport`.
    supports_diagnostic_refresh: Arc<AtomicBool>,
    /// True when the client advertised `workspace.codeLens.refreshSupport`.
    supports_code_lens_refresh: Arc<AtomicBool>,
    /// True when the client advertised `workspace.didChangeWatchedFiles.dynamicRegistration`.
    supports_dynamic_registration: Arc<AtomicBool>,
    /// True when the client advertised `window.workDoneProgress`.
    supports_progress: Arc<AtomicBool>,
    /// Feed of the native file watcher (REQ-ARCH-14 fallback), when one is running.
    native_watch: Arc<Mutex<Option<mpsc::UnboundedSender<WatchMsg>>>>,
    /// Per-URI locks serializing Pass 1 runs for each URI.
    uri_locks: Arc<DashMap<Uri, Arc<tokio::sync::Mutex<()>>>>,
    /// Workspace folders: from `initialize`, kept current by `didChangeWorkspaceFolders`.
    roots: Arc<Mutex<Vec<Uri>>>,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            state: Arc::new(WorkspaceState::new()),
            generation: Arc::new(AtomicU64::new(0)),
            uses_utf8: Arc::new(AtomicBool::new(false)),
            debounce_handle: Arc::new(Mutex::new(None)),
            supports_inlay_hint_refresh: Arc::new(AtomicBool::new(false)),
            supports_diagnostic_refresh: Arc::new(AtomicBool::new(false)),
            supports_code_lens_refresh: Arc::new(AtomicBool::new(false)),
            supports_dynamic_registration: Arc::new(AtomicBool::new(false)),
            supports_progress: Arc::new(AtomicBool::new(false)),
            native_watch: Arc::new(Mutex::new(None)),
            uri_locks: Arc::new(DashMap::new()),
            roots: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn encoding(&self) -> PositionEncodingKind {
        if self.uses_utf8.load(Ordering::Relaxed) {
            PositionEncodingKind::UTF8
        } else {
            PositionEncodingKind::UTF16
        }
    }

    fn env(&self) -> Env {
        Env {
            state: Arc::clone(&self.state),
            client: self.client.clone(),
            generation: Arc::clone(&self.generation),
            debounce_handle: Arc::clone(&self.debounce_handle),
            inlay_refresh: self.supports_inlay_hint_refresh.load(Ordering::Relaxed),
            diag_refresh: self.supports_diagnostic_refresh.load(Ordering::Relaxed),
            code_lens_refresh: self.supports_code_lens_refresh.load(Ordering::Relaxed),
            encoding: self.encoding(),
            roots: Arc::clone(&self.roots),
            uri_locks: Arc::clone(&self.uri_locks),
            progress_supported: self.supports_progress.load(Ordering::Relaxed),
        }
    }

    fn roots(&self) -> Vec<Uri> {
        lock(&self.roots).clone()
    }

    /// Return (or lazily create) the per-URI mutex that serializes Pass 1 runs.
    fn uri_lock(&self, uri: &Uri) -> Arc<tokio::sync::Mutex<()>> {
        let entry = self
            .uri_locks
            .entry(uri.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
        Arc::clone(&*entry)
    }

    /// Spawn Pass 1 for `uri` over its *latest* stored text, then schedule the relink.
    ///
    /// The text edit itself was already applied to `file_sources` synchronously in the
    /// notification handler (handlers start in arrival order, so edits land in order).
    /// This task only re-reads the newest text under the per-URI lock; a stale task
    /// recomputing the latest text is harmless, and the last task to run always sees
    /// every edit applied before it started.
    fn spawn_pass1(&self, uri: Uri) {
        let env = self.env();
        let lock = self.uri_lock(&uri);
        tokio::spawn(async move {
            let _guard = lock.lock().await;
            let Some(text) = env.state.file_sources.get(&uri).map(|s| s.clone()) else {
                return;
            };
            env.pass1(uri, text).await;
            env.schedule_relink();
        });
    }
}

/// Drop every indexed file under `root` (except open buffers and files still covered
/// by `keep_roots`) and publish empty diagnostics for each.
async fn purge_under(env: &Env, root: &Uri, keep_roots: &[Uri]) {
    let base = root.path().as_str().trim_end_matches('/').to_string();
    let prefix = format!("{base}/");
    let victims: Vec<Uri> = indexed_uris(&env.state)
        .into_iter()
        .filter(|u| {
            let p = u.path().as_str();
            (p == base || p.starts_with(&prefix))
                && !env.state.open_uris.contains_key(u)
                && !in_scan_scope(keep_roots, u)
        })
        .collect();
    for uri in victims {
        env.state.remove_file(&uri);
        evict_uri_lock(&env.uri_locks, &uri);
        env.client.publish_diagnostics(uri, vec![], None).await;
    }
}

// ── LanguageServer implementation ─────────────────────────────────────────────

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        tracing::info!(
            "initialize: client={}",
            params
                .client_info
                .as_ref()
                .map(|c| c.name.as_str())
                .unwrap_or("unknown")
        );
        // Negotiate position encoding: prefer UTF-8 when the client advertises it.
        let use_utf8 = params
            .capabilities
            .general
            .as_ref()
            .and_then(|g| g.position_encodings.as_ref())
            .map(|encs| encs.contains(&PositionEncodingKind::UTF8))
            .unwrap_or(false);
        self.uses_utf8.store(use_utf8, Ordering::Relaxed);

        // Record inlayHint refresh support for post-relink notifications.
        let refresh = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.inlay_hint.as_ref())
            .and_then(|h| h.refresh_support)
            .unwrap_or(false);
        self.supports_inlay_hint_refresh
            .store(refresh, Ordering::Relaxed);

        // Record pull-diagnostic refresh support: pull clients only re-pull when asked.
        let diag_refresh = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.diagnostics.as_ref())
            .and_then(|d| d.refresh_support)
            .unwrap_or(false);
        self.supports_diagnostic_refresh
            .store(diag_refresh, Ordering::Relaxed);

        self.supports_code_lens_refresh.store(
            params
                .capabilities
                .workspace
                .as_ref()
                .and_then(|w| w.code_lens.as_ref())
                .and_then(|c| c.refresh_support)
                .unwrap_or(false),
            Ordering::Relaxed,
        );

        // Record whether the client supports dynamic file-watcher registration.
        let dyn_reg = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.did_change_watched_files.as_ref())
            .and_then(|w| w.dynamic_registration)
            .unwrap_or(false);
        self.supports_dynamic_registration
            .store(dyn_reg, Ordering::Relaxed);

        self.supports_progress.store(
            params
                .capabilities
                .window
                .as_ref()
                .and_then(|w| w.work_done_progress)
                .unwrap_or(false),
            Ordering::Relaxed,
        );

        // Every workspace folder is indexed; the scan starts in `initialized`.
        #[allow(deprecated)]
        let roots: Vec<Uri> = match params.workspace_folders.as_deref() {
            Some(folders) if !folders.is_empty() => folders.iter().map(|f| f.uri.clone()).collect(),
            _ => params.root_uri.clone().into_iter().collect(),
        };
        *lock(&self.roots) = roots;

        let pos_enc = if use_utf8 {
            PositionEncodingKind::UTF8
        } else {
            PositionEncodingKind::UTF16
        };

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: env!("CARGO_PKG_NAME").to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                position_encoding: Some(pos_enc),
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::INCREMENTAL),
                        will_save: None,
                        will_save_wait_until: None,
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                    },
                )),
                workspace: Some(WorkspaceServerCapabilities {
                    workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(OneOf::Left(true)),
                    }),
                    file_operations: None,
                }),
                diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
                    DiagnosticOptions {
                        identifier: Some("sqlalchemy-lsp".to_string()),
                        inter_file_dependencies: true,
                        workspace_diagnostics: true,
                        work_done_progress_options: Default::default(),
                    },
                )),
                inlay_hint_provider: Some(OneOf::Left(true)),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![
                            CodeActionKind::QUICKFIX,
                            CodeActionKind::REFACTOR,
                            CodeActionKind::new("source.fixAll.sqlalchemy"),
                        ]),
                        resolve_provider: Some(true),
                        work_done_progress_options: Default::default(),
                    },
                )),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![
                        ".".to_string(),
                        "\"".to_string(),
                        "'".to_string(),
                        "(".to_string(),
                        ",".to_string(),
                    ]),
                    resolve_provider: Some(false),
                    ..Default::default()
                }),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                    retrigger_characters: Some(vec![")".to_string()]),
                    work_done_progress_options: Default::default(),
                }),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Right(WorkspaceSymbolOptions {
                    work_done_progress_options: Default::default(),
                    resolve_provider: None,
                })),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                hover_provider: Some(tower_lsp_server::ls_types::HoverProviderCapability::Simple(
                    true,
                )),
                code_lens_provider: Some(CodeLensOptions {
                    resolve_provider: Some(true),
                }),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: Some(false),
                    work_done_progress_options: Default::default(),
                }),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec![
                        "sqlalchemy.showSchema".to_string(),
                        "sqlalchemy.showMigrationGraph".to_string(),
                    ],
                    work_done_progress_options: Default::default(),
                }),
                ..ServerCapabilities::default()
            },
            offset_encoding: if use_utf8 {
                Some("utf-8".to_string())
            } else {
                None
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "sqlalchemy-lsp initialized")
            .await;

        // Register a file watcher only when the client supports dynamic registration.
        if self.supports_dynamic_registration.load(Ordering::Relaxed) {
            let reg_opts = serde_json::to_value(DidChangeWatchedFilesRegistrationOptions {
                watchers: vec![
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/*.py".to_string()),
                        kind: None,
                    },
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/pyproject.toml".to_string()),
                        kind: None,
                    },
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/sqlalchemy-lsp.toml".to_string()),
                        kind: None,
                    },
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/alembic.ini".to_string()),
                        kind: None,
                    },
                ],
            })
            .ok();
            if let Err(e) = self
                .client
                .register_capability(vec![Registration {
                    id: "watch-python-files".to_string(),
                    method: "workspace/didChangeWatchedFiles".to_string(),
                    register_options: reg_opts,
                }])
                .await
            {
                tracing::warn!("could not register file watcher: {e}");
            }
        }

        // REQ-ARCH-14 fallback: no dynamic registration → watch the roots natively.
        let roots = self.roots();
        if !self.supports_dynamic_registration.load(Ordering::Relaxed) {
            if let Some(tx) = spawn_native_watcher(self.env(), &roots) {
                *lock(&self.native_watch) = Some(tx);
            }
        }

        // Kick off the background workspace scan after returning from `initialized`.
        if !roots.is_empty() {
            tracing::info!(roots = roots.len(), "workspace scan starting");
            let env = self.env();
            tokio::spawn(async move {
                scan_workspace(env, roots, true).await;
            });
        }
    }

    async fn shutdown(&self) -> Result<()> {
        tracing::info!("shutdown");
        if let Some(h) = lock(&self.debounce_handle).take() {
            h.abort();
        }
        // Dropping the sender ends the native watcher task (and the watcher with it).
        lock(&self.native_watch).take();
        Ok(())
    }

    // ── Workspace folders ─────────────────────────────────────────────────────

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        let event = params.event;
        let (old_first, new_first, remaining) = {
            let mut roots = lock(&self.roots);
            let old_first = roots.first().cloned();
            roots.retain(|r| !event.removed.iter().any(|f| f.uri == *r));
            for f in &event.added {
                if !roots.contains(&f.uri) {
                    roots.push(f.uri.clone());
                }
            }
            (old_first, roots.first().cloned(), roots.clone())
        };
        tracing::info!(
            added = event.added.len(),
            removed = event.removed.len(),
            "workspace folders changed"
        );
        {
            let watch = lock(&self.native_watch);
            if let Some(tx) = watch.as_ref() {
                for f in &event.removed {
                    if let Some(p) = f.uri.to_file_path() {
                        let _ = tx.send(WatchMsg::RemoveRoot(p.to_path_buf()));
                    }
                }
                for f in &event.added {
                    if let Some(p) = f.uri.to_file_path() {
                        let _ = tx.send(WatchMsg::AddRoot(p.to_path_buf()));
                    }
                }
            }
        }
        for f in &event.removed {
            purge_under(&self.env(), &f.uri, &remaining).await;
        }
        // Config comes from the first folder; follow it when it changes.
        if old_first != new_first {
            if let Some(root) = &new_first {
                reload_config(&self.state, root).await;
            }
        }
        let added: Vec<Uri> = event.added.iter().map(|f| f.uri.clone()).collect();
        let env = self.env();
        if added.is_empty() {
            env.schedule_relink();
        } else {
            // The scan ends with its own Pass 2.
            tokio::spawn(async move {
                scan_workspace(env, added, false).await;
            });
        }
    }

    // ── Document lifecycle ────────────────────────────────────────────────────
    //
    // REQ-ARCH-09: the text edit is applied to `file_sources` synchronously, before any
    // `.await` or spawn, so burst notifications (whose handlers start in arrival order)
    // mutate the stored text in order. Only Pass 1 runs in a spawned task.

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let source = params.text_document.text;
        tracing::debug!(uri = uri.as_str(), bytes = source.len(), "did_open");
        self.state.open_uris.insert(uri.clone(), ());
        self.state.file_sources.insert(uri.clone(), source);
        self.spawn_pass1(uri);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        tracing::debug!(
            uri = uri.as_str(),
            changes = params.content_changes.len(),
            "did_change"
        );
        apply_document_changes(&self.state, &uri, &params.content_changes, &self.encoding());
        self.spawn_pass1(uri);
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri;
        tracing::debug!(uri = uri.as_str(), "did_save");
        // The stored text already includes every edit; Pass 1 only needs to run when the
        // saved text differs from it (or when nothing is stored for the file yet).
        let changed = match params.text {
            Some(text) => {
                let same = self
                    .state
                    .file_sources
                    .get(&uri)
                    .is_some_and(|cur| *cur == text);
                if !same {
                    self.state.file_sources.insert(uri.clone(), text);
                }
                !same
            }
            None => {
                if self.state.file_sources.contains_key(&uri) {
                    false
                } else if let Some(Ok(text)) = uri
                    .to_file_path()
                    .map(|p| std::fs::read_to_string(p.as_ref()))
                {
                    self.state.file_sources.insert(uri.clone(), text);
                    true
                } else {
                    false
                }
            }
        };
        if changed {
            self.spawn_pass1(uri);
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        tracing::debug!(uri = uri.as_str(), "did_close");
        // Hand the URI back to the watcher and drop the unsaved overlay: re-sync the index
        // from disk, or forget the file if it is gone or outside every root.
        self.state.open_uris.remove(&uri);
        // Only open files keep a parse tree.
        self.state.parse_trees.remove(&uri);
        let env = self.env();
        let roots = self.roots();
        let uri_lock = self.uri_lock(&uri);
        tokio::spawn(async move {
            let guard = uri_lock.lock().await;
            // Re-opened meanwhile: the editor buffer owns the file again.
            if env.state.open_uris.contains_key(&uri) {
                return;
            }
            let disk = match uri.to_file_path() {
                Some(p) if in_scan_scope(&roots, &uri) => tokio::fs::read_to_string(p.as_ref())
                    .await
                    .ok()
                    .map(|text| (p.to_path_buf(), text)),
                _ => None,
            };
            let filter = scope_filter(&env.state).await;
            let mut removed = false;
            match disk {
                Some((path, text)) if admits_file(&filter, &roots, &path, &text) => {
                    env.state.file_sources.insert(uri.clone(), text.clone());
                    env.pass1(uri.clone(), text).await;
                }
                _ => {
                    env.state.remove_file(&uri);
                    env.client
                        .publish_diagnostics(uri.clone(), vec![], None)
                        .await;
                    removed = true;
                }
            }
            drop(guard);
            drop(uri_lock);
            if removed {
                evict_uri_lock(&env.uri_locks, &uri);
            }
            env.schedule_relink();
        });
    }

    // ── File watching ─────────────────────────────────────────────────────────

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        tracing::debug!(events = params.changes.len(), "did_change_watched_files");
        handle_file_events(&self.env(), params.changes).await;
    }

    // ── Pull diagnostics (LSP 3.17) ───────────────────────────────────────────

    async fn diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> Result<DocumentDiagnosticReportResult> {
        let uri = params.text_document.uri;
        let result_id = diagnostics_result_id_of(&self.state, &uri);
        if params.previous_result_id.as_deref() == Some(result_id.as_str()) {
            return Ok(DocumentDiagnosticReportResult::Report(
                DocumentDiagnosticReport::Unchanged(RelatedUnchangedDocumentDiagnosticReport {
                    related_documents: None,
                    unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport {
                        result_id,
                    },
                }),
            ));
        }
        let mut items = self
            .state
            .diagnostics
            .get(&uri)
            .map(|d| d.clone())
            .unwrap_or_default();
        let enc = self.encoding();
        Conv {
            state: &self.state,
            enc: &enc,
        }
        .out_diagnostics(&uri, &mut items);
        Ok(DocumentDiagnosticReportResult::Report(
            DocumentDiagnosticReport::Full(RelatedFullDocumentDiagnosticReport {
                related_documents: None,
                full_document_diagnostic_report: FullDocumentDiagnosticReport {
                    result_id: Some(result_id),
                    items,
                },
            }),
        ))
    }

    /// REQ-ARCH-17: one report per indexed file, `unchanged` for known `resultId`s.
    async fn workspace_diagnostic(
        &self,
        params: WorkspaceDiagnosticParams,
    ) -> Result<WorkspaceDiagnosticReportResult> {
        let previous: HashMap<Uri, String> = params
            .previous_result_ids
            .into_iter()
            .map(|p| (p.uri, p.value))
            .collect();
        let roots = self.roots();
        let enc = self.encoding();
        let reports = guarded("workspace_diagnostic", || {
            workspace_diagnostic_reports(&self.state, &roots, &enc, &previous)
        })
        .unwrap_or_default();
        match params.partial_result_params.partial_result_token {
            Some(token) => {
                for batch in reports.chunks(WORKSPACE_DIAGNOSTIC_BATCH) {
                    self.client
                        .send_notification::<PartialProgress>(PartialProgressParams {
                            token: token.clone(),
                            value: WorkspaceDiagnosticReportPartialResult {
                                items: batch.to_vec(),
                            },
                        })
                        .await;
                }
                Ok(WorkspaceDiagnosticReportResult::Report(
                    WorkspaceDiagnosticReport { items: Vec::new() },
                ))
            }
            None => Ok(WorkspaceDiagnosticReportResult::Report(
                WorkspaceDiagnosticReport { items: reports },
            )),
        }
    }

    // ── Completions ───────────────────────────────────────────────────────────

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position.position);
        let source = self
            .state
            .file_sources
            .get(&uri)
            .map(|s| s.clone())
            .unwrap_or_default();
        let items = guarded("completion", || {
            completion::provide_completions(&uri, &source, pos, &self.state)
        })
        .flatten();
        tracing::debug!(
            uri = uri.as_str(),
            line = pos.line,
            col = pos.character,
            n = items.as_ref().map(|v| v.len()).unwrap_or(0),
            "completion"
        );
        Ok(items.map(CompletionResponse::Array))
    }

    // ── Signature help ────────────────────────────────────────────────────────

    async fn signature_help(
        &self,
        params: SignatureHelpParams,
    ) -> Result<Option<tower_lsp_server::ls_types::SignatureHelp>> {
        let uri = params.text_document_position_params.text_document.uri;
        let enc = self.encoding();
        let pos = Conv {
            state: &self.state,
            enc: &enc,
        }
        .in_pos(&uri, params.text_document_position_params.position);
        let source = self
            .state
            .file_sources
            .get(&uri)
            .map(|s| s.clone())
            .unwrap_or_default();
        Ok(guarded("signature_help", || {
            signature_help::provide_signature_help(&uri, &source, pos, &self.state)
        })
        .flatten())
    }

    // ── Hover ─────────────────────────────────────────────────────────────────

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position_params.position);
        let mut result =
            guarded("hover", || hover::provide_hover(&uri, pos, &self.state)).flatten();
        if let Some(h) = result.as_mut() {
            h.range = h.range.map(|r| conv.out_range(&uri, r));
        }
        tracing::debug!(
            uri = uri.as_str(),
            line = pos.line,
            col = pos.character,
            found = result.is_some(),
            "hover"
        );
        Ok(result)
    }

    // ── Go-to-definition ──────────────────────────────────────────────────────

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position_params.position);
        let source = self
            .state
            .file_sources
            .get(&uri)
            .map(|s| s.clone())
            .unwrap_or_default();
        let mut loc = guarded("goto_definition", || {
            definition::resolve_definition(&uri, &source, pos, &self.state)
        })
        .flatten();
        if let Some(l) = loc.as_mut() {
            conv.out_location(l);
        }
        tracing::debug!(
            uri = uri.as_str(),
            line = pos.line,
            col = pos.character,
            target = loc
                .as_ref()
                .map(|l| l.uri.to_string())
                .as_deref()
                .unwrap_or("none"),
            "goto_definition"
        );
        Ok(loc.map(GotoDefinitionResponse::Scalar))
    }

    // ── Find references ───────────────────────────────────────────────────────

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = params.text_document_position.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position.position);
        let include_decl = params.context.include_declaration;
        let mut locs = guarded("references", || {
            references::provide_references(&uri, pos, include_decl, &self.state)
        })
        .unwrap_or_default();
        for l in &mut locs {
            conv.out_location(l);
        }
        tracing::debug!(
            uri = uri.as_str(),
            line = pos.line,
            col = pos.character,
            n = locs.len(),
            "references"
        );
        Ok(Some(locs))
    }

    // ── Code actions ──────────────────────────────────────────────────────────

    async fn code_action(
        &self,
        mut params: CodeActionParams,
    ) -> Result<Option<Vec<CodeActionOrCommand>>> {
        let uri = params.text_document.uri.clone();
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        params.range = conv.in_range(&uri, params.range);
        for d in &mut params.context.diagnostics {
            d.range = conv.in_range(&uri, d.range);
        }
        let mut actions = guarded("code_action", || {
            code_action::provide_code_actions(&params, &self.state)
        })
        .unwrap_or_default();
        for a in &mut actions {
            if let CodeActionOrCommand::CodeAction(ca) = a {
                // Echoed diagnostics go back in the client's encoding.
                if let Some(ds) = ca.diagnostics.as_mut() {
                    conv.out_diagnostics(&uri, ds);
                }
                if let Some(e) = ca.edit.as_mut() {
                    conv.out_edit(e);
                }
            }
        }
        Ok(Some(actions))
    }

    async fn code_action_resolve(&self, action: CodeAction) -> Result<CodeAction> {
        let fallback = action.clone();
        let Some(mut resolved) = guarded("code_action_resolve", || {
            code_action::resolve_code_action(action, &self.state)
        }) else {
            return Ok(fallback);
        };
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        if let Some(e) = resolved.edit.as_mut() {
            conv.out_edit(e);
        }
        // Diagnostics the client sent come back untouched; the fixAll action has none on
        // list, so resolve fills them from the engine (UTF-8) and they need converting.
        if fallback.diagnostics.is_none() {
            let uri = fallback
                .data
                .clone()
                .and_then(|d| serde_json::from_value::<code_action::ActionData>(d).ok())
                .and_then(|d| d.uri.parse::<Uri>().ok());
            if let (Some(uri), Some(ds)) = (uri, resolved.diagnostics.as_mut()) {
                conv.out_diagnostics(&uri, ds);
            }
        }
        Ok(resolved)
    }

    // ── Inlay hints ───────────────────────────────────────────────────────────

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let uri = params.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let range = conv.in_range(&uri, params.range);
        let mut hints = guarded("inlay_hint", || {
            inlay_hints::provide_inlay_hints(&uri, &range, &self.state)
        })
        .unwrap_or_default();
        for h in &mut hints {
            h.position = conv.out_pos(&uri, h.position);
        }
        Ok(Some(hints))
    }

    // ── Code lens ─────────────────────────────────────────────────────────────

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let uri = params.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let mut lenses =
            guarded("code_lens", || code_lens::code_lenses(&uri, &self.state)).unwrap_or_default();
        for l in &mut lenses {
            conv.out_lens(&uri, l);
        }
        Ok(Some(lenses))
    }

    async fn code_lens_resolve(&self, lens: CodeLens) -> Result<CodeLens> {
        // The incoming range is already in the client's encoding and is kept as is; only the
        // command arguments the resolver fills in are byte-column positions.
        let original = lens.clone();
        let Some(mut resolved) = guarded("code_lens_resolve", || {
            code_lens::resolve_code_lens(lens, &self.state)
        }) else {
            return Ok(original);
        };
        resolved.range = original.range;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        if let Some(args) = resolved.command.as_mut().and_then(|c| c.arguments.as_mut()) {
            conv.out_command_args(args);
        }
        Ok(resolved)
    }

    // ── Document links ────────────────────────────────────────────────────────

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        let uri = params.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let mut links = guarded("document_link", || {
            document_link::document_links(&uri, &self.state)
        })
        .unwrap_or_default();
        for l in &mut links {
            l.range = conv.out_range(&uri, l.range);
        }
        Ok(Some(links))
    }

    // ── Execute command ───────────────────────────────────────────────────────

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> tower_lsp_server::jsonrpc::Result<Option<tower_lsp_server::ls_types::LSPAny>> {
        let rendered = match params.command.as_str() {
            "sqlalchemy.showSchema" => {
                let request =
                    parse_schema_args(&params.arguments).map_err(RpcError::invalid_params)?;
                guarded("execute_command", || match request {
                    SchemaRequest::Full { format } => {
                        Ok(schema::render_schema(&self.state, &format))
                    }
                    SchemaRequest::Scoped {
                        model,
                        hops,
                        format,
                    } => schema::render_schema_scoped(&self.state, &format, &model, hops),
                })
                .transpose()
                .map_err(RpcError::invalid_params)?
            }
            "sqlalchemy.showMigrationGraph" => guarded("execute_command", || {
                schema::render_migration_graph(&self.state)
            }),
            _ => return Ok(None),
        };
        Ok(rendered.map(serde_json::Value::String))
    }

    // ── Workspace symbols ─────────────────────────────────────────────────────

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<WorkspaceSymbolResponse>> {
        let Some(mut resp) = guarded("symbol", || {
            symbols::provide_symbols(&params.query, &self.state)
        }) else {
            return Ok(None);
        };
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        if let WorkspaceSymbolResponse::Flat(syms) = &mut resp {
            for s in syms {
                conv.out_location(&mut s.location);
            }
        }
        Ok(Some(resp))
    }

    // ── Rename ────────────────────────────────────────────────────────────────

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = params.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.position);
        let mut resp = guarded("prepare_rename", || {
            rename::prepare_rename(&uri, pos, &self.state)
        })
        .flatten();
        match resp.as_mut() {
            Some(PrepareRenameResponse::Range(r)) => *r = conv.out_range(&uri, *r),
            Some(PrepareRenameResponse::RangeWithPlaceholder { range, .. }) => {
                *range = conv.out_range(&uri, *range)
            }
            _ => {}
        }
        Ok(resp)
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = params.text_document_position.text_document.uri;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position.position);
        let mut edit = guarded("rename", || {
            rename::compute_rename(&uri, pos, &params.new_name, &self.state)
        })
        .flatten();
        if let Some(e) = edit.as_mut() {
            conv.out_edit(e);
        }
        Ok(edit)
    }
}

// ── File events (client watcher or native fallback) ──────────────────────────

/// Apply file-change events to the index (REQ-ARCH-14). Shared by the client-driven
/// `workspace/didChangeWatchedFiles` and the native watcher fallback; open files are skipped
/// (the editor buffer owns them).
async fn handle_file_events(env: &Env, changes: Vec<FileEvent>) {
    let mut config_changed = false;
    let mut file_events = vec![];
    for event in changes {
        if is_workspace_config_file(&event.uri) {
            config_changed = true;
        } else {
            file_events.push(event);
        }
    }

    let roots = lock(&env.roots).clone();

    // Config files only reload config; they are never parsed as Python.
    if config_changed {
        if let Some(root) = roots.first() {
            reload_config(&env.state, root).await;
        }
    }

    let filter = scope_filter(&env.state).await;
    for event in file_events {
        let uri = event.uri;
        // Open-buffer overlay: ignore watcher events for files open in the editor.
        if env.state.open_uris.contains_key(&uri) {
            continue;
        }
        if event.typ == FileChangeType::DELETED {
            // The URI may name a directory: purge it and everything indexed beneath it.
            purge_under(env, &uri, &[]).await;
        } else if (event.typ == FileChangeType::CREATED || event.typ == FileChangeType::CHANGED)
            && uri.path().as_str().ends_with(".py")
        {
            // Same admission rules as the startup scan.
            if !in_scan_scope(&roots, &uri) {
                continue;
            }
            let Some(path) = uri.to_file_path() else {
                continue;
            };
            let Ok(source) = std::fs::read_to_string(path.as_ref()) else {
                continue;
            };
            if admits_file(&filter, &roots, path.as_ref(), &source) {
                env.state.file_sources.insert(uri.clone(), source.clone());
                env.pass1(uri, source).await;
            } else if indexed_uris(&env.state).contains(&uri) {
                // No longer in scope / not SQLAlchemy or Alembic code: forget it.
                env.state.remove_file(&uri);
                evict_uri_lock(&env.uri_locks, &uri);
                env.client.publish_diagnostics(uri, vec![], None).await;
            }
        }
    }

    if config_changed {
        // A new `model_paths` / `alembic_path` changes what is indexed: re-index (the scan
        // ends with its own Pass 2).
        prune_unadmitted(env, &roots).await;
        let env = env.clone();
        tokio::spawn(async move {
            scan_workspace(env, roots, false).await;
        });
    } else {
        env.schedule_relink();
    }
}

/// Forget indexed (non-open) files that the current scope no longer admits.
async fn prune_unadmitted(env: &Env, roots: &[Uri]) {
    let filter = scope_filter(&env.state).await;
    let victims: Vec<Uri> = indexed_uris(&env.state)
        .into_iter()
        .filter(|u| !env.state.open_uris.contains_key(u))
        .filter(|u| {
            let (Some(path), Some(src)) = (u.to_file_path(), env.state.file_sources.get(u)) else {
                return false;
            };
            !admits_file(&filter, roots, path.as_ref(), &src)
        })
        .collect();
    for uri in victims {
        env.state.remove_file(&uri);
        evict_uri_lock(&env.uri_locks, &uri);
        env.client.publish_diagnostics(uri, vec![], None).await;
    }
}

// ── Native file watcher (REQ-ARCH-14 fallback) ───────────────────────────────

/// Burst window: events are collected until the stream is quiet for this long.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(200);

enum WatchMsg {
    Event(notify::Event),
    AddRoot(PathBuf),
    RemoveRoot(PathBuf),
}

/// True for paths the watcher cares about: Python sources, the three config files, and
/// extension-less paths (possibly directories, whose creation/removal affects many files).
fn is_watched_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.ends_with(".py")
        || name == "pyproject.toml"
        || name == "sqlalchemy-lsp.toml"
        || name == "alembic.ini"
        || path.extension().is_none()
}

/// Watch `root` without descending into hidden/cache dirs (a `.venv` would exhaust inotify
/// watches): the root itself non-recursively, every other top-level directory recursively.
fn watch_root<W: notify::Watcher>(watcher: &mut W, watched: &mut HashSet<PathBuf>, root: &Path) {
    use notify::RecursiveMode;
    if watched.insert(root.to_path_buf()) {
        if let Err(e) = watcher.watch(root, RecursiveMode::NonRecursive) {
            tracing::warn!(root = %root.display(), "cannot watch workspace root: {e}");
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let skipped = path
            .file_name()
            .is_some_and(|n| is_skipped_dir(&n.to_string_lossy()));
        if path.is_dir() && !skipped && watched.insert(path.clone()) {
            if let Err(e) = watcher.watch(&path, RecursiveMode::Recursive) {
                tracing::warn!(dir = %path.display(), "cannot watch directory: {e}");
            }
        }
    }
}

/// Start the native watcher over `roots`. Returns the channel through which roots are added
/// and removed later; dropping it stops the watcher.
fn spawn_native_watcher(env: Env, roots: &[Uri]) -> Option<mpsc::UnboundedSender<WatchMsg>> {
    let (tx, mut rx) = mpsc::unbounded_channel::<WatchMsg>();
    let cb_tx = tx.clone();
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
            Ok(ev) => {
                let _ = cb_tx.send(WatchMsg::Event(ev));
            }
            Err(e) => tracing::warn!("file watcher error: {e}"),
        }) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("native file watcher unavailable: {e}");
                return None;
            }
        };
    let mut watched = HashSet::new();
    for root in roots.iter().filter_map(|r| r.to_file_path()) {
        watch_root(&mut watcher, &mut watched, root.as_ref());
    }
    tracing::info!(roots = roots.len(), "native file watcher started");

    tokio::spawn(async move {
        // path → created? (a created directory is expanded into its `.py` files)
        let mut pending: HashMap<PathBuf, bool> = HashMap::new();
        let mut open = true;
        while open {
            let Some(first) = rx.recv().await else { break };
            let mut next = Some(first);
            while let Some(msg) = next.take() {
                absorb_watch_msg(msg, &mut watcher, &mut watched, &mut pending);
                match tokio::time::timeout(WATCH_DEBOUNCE, rx.recv()).await {
                    Ok(Some(m)) => next = Some(m),
                    Ok(None) => open = false,
                    Err(_) => {}
                }
            }
            let changes = watch_events_from(std::mem::take(&mut pending)).await;
            // New top-level directories get a watch of their own.
            let roots = lock(&env.roots).clone();
            for root in roots.iter().filter_map(|r| r.to_file_path()) {
                watch_root(&mut watcher, &mut watched, root.as_ref());
            }
            if !changes.is_empty() {
                handle_file_events(&env, changes).await;
            }
        }
    });
    Some(tx)
}

fn absorb_watch_msg<W: notify::Watcher>(
    msg: WatchMsg,
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    pending: &mut HashMap<PathBuf, bool>,
) {
    match msg {
        WatchMsg::AddRoot(root) => watch_root(watcher, watched, &root),
        WatchMsg::RemoveRoot(root) => {
            watched.retain(|w| {
                if w.starts_with(&root) {
                    let _ = watcher.unwatch(w);
                    false
                } else {
                    true
                }
            });
        }
        WatchMsg::Event(ev) => {
            use notify::EventKind;
            let created = match ev.kind {
                EventKind::Create(_) => true,
                EventKind::Modify(_) | EventKind::Remove(_) => false,
                _ => return,
            };
            for path in ev.paths {
                if is_watched_path(&path) {
                    *pending.entry(path).or_insert(false) |= created;
                }
            }
        }
    }
}

/// Turn the debounced path set into LSP file events. Existence at flush time decides
/// CHANGED vs DELETED, which also covers renames; a created directory yields one event per
/// `.py` file inside it (their own create events may predate the directory's watch).
async fn watch_events_from(pending: HashMap<PathBuf, bool>) -> Vec<FileEvent> {
    let paths: Vec<(PathBuf, bool)> = pending.into_iter().collect();
    tokio::task::spawn_blocking(move || {
        let mut out: HashMap<PathBuf, FileChangeType> = HashMap::new();
        for (path, created) in paths {
            if !path.exists() {
                out.insert(path, FileChangeType::DELETED);
            } else if path.is_dir() {
                if created {
                    for f in crate::pipeline::collect_py_files(&path) {
                        out.insert(f, FileChangeType::CHANGED);
                    }
                }
            } else {
                out.insert(path, FileChangeType::CHANGED);
            }
        }
        out.into_iter()
            .filter_map(|(p, typ)| Uri::from_file_path(&p).map(|uri| FileEvent { uri, typ }))
            .collect()
    })
    .await
    .unwrap_or_default()
}

// ── Logging (REQ-CONV-05, lsp mode) ──────────────────────────────────────────

/// Log sink that goes to stderr until a `log_file` is configured. Never stdout.
#[derive(Clone, Default)]
struct SwitchWriter(Arc<Mutex<Option<std::fs::File>>>);

impl std::io::Write for SwitchWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match lock(&self.0).as_mut() {
            Some(file) => file.write(buf),
            None => std::io::stderr().write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match lock(&self.0).as_mut() {
            Some(file) => file.flush(),
            None => std::io::stderr().flush(),
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SwitchWriter {
    type Writer = SwitchWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

struct LogControl {
    filter: tracing_subscriber::reload::Handle<
        tracing_subscriber::EnvFilter,
        tracing_subscriber::Registry,
    >,
    file: Arc<Mutex<Option<std::fs::File>>>,
    /// `RUST_LOG` was set: it wins over the config's `log_level`.
    env_override: bool,
}

static LOG_CONTROL: std::sync::OnceLock<LogControl> = std::sync::OnceLock::new();

/// Install the `lsp`-mode subscriber: stderr, level from `RUST_LOG` (default `info`), with
/// the filter and sink swappable once the workspace config is known ([`apply_log_config`]).
pub fn init_lsp_tracing() {
    use tracing_subscriber::{EnvFilter, prelude::*, reload};
    let env_override = std::env::var_os("RUST_LOG").is_some();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let (filter_layer, handle) = reload::Layer::new(filter);
    let writer = SwitchWriter::default();
    let file = Arc::clone(&writer.0);
    let fmt = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(false);
    if tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt)
        .try_init()
        .is_ok()
    {
        let _ = LOG_CONTROL.set(LogControl {
            filter: handle,
            file,
            env_override,
        });
    }
}

/// Resolve a configured `log_file` (relative paths against the workspace root) and open it
/// for appending.
fn open_log_file(log_file: &str, root: &Path) -> Option<std::fs::File> {
    let path = Path::new(log_file);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Apply the config's `log_level` / `log_file` to the running `lsp` subscriber. `RUST_LOG`
/// still wins over `log_level`; an unset key restores the default (`info` / stderr).
pub fn apply_log_config(cfg: &crate::config::Config, root: &Path) {
    let Some(ctl) = LOG_CONTROL.get() else {
        return;
    };
    if !ctl.env_override {
        let level = cfg.log_level.as_deref().unwrap_or("info");
        match tracing_subscriber::EnvFilter::try_new(level) {
            Ok(f) => {
                let _ = ctl.filter.reload(f);
            }
            Err(e) => tracing::warn!("invalid log_level {level:?}: {e}"),
        }
    }
    *lock(&ctl.file) = cfg.log_file.as_deref().and_then(|f| open_log_file(f, root));
}

// ── Background workspace scan ─────────────────────────────────────────────────

/// Load the workspace config rooted at `root` into the shared state, and apply its logging
/// keys to the `lsp` subscriber.
async fn reload_config(state: &WorkspaceState, root: &Uri) {
    let Some(root_path) = root.to_file_path() else {
        return;
    };
    let root_owned: PathBuf = root_path.as_ref().to_path_buf();
    if let Ok(cfg) = tokio::task::spawn_blocking(move || {
        let cfg = crate::config::load_config(&root_owned);
        apply_log_config(&cfg, &root_owned);
        cfg
    })
    .await
    {
        *state.config.write().await = cfg;
        tracing::info!("workspace config loaded");
    }
}

/// `window/workDoneProgress` reporting of the workspace scan (REQ-ARCH-12).
struct ScanProgress {
    client: Client,
    token: NumberOrString,
    last_pct: u32,
}

impl ScanProgress {
    async fn begin(client: &Client) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let token = NumberOrString::String(format!(
            "sqlalchemy-lsp/scan/{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        client
            .send_request::<tower_lsp_server::ls_types::request::WorkDoneProgressCreate>(
                WorkDoneProgressCreateParams {
                    token: token.clone(),
                },
            )
            .await
            .ok()?;
        let p = Self {
            client: client.clone(),
            token,
            last_pct: 0,
        };
        p.send(WorkDoneProgress::Begin(WorkDoneProgressBegin {
            title: "Indexing SQLAlchemy models".to_string(),
            cancellable: Some(false),
            message: None,
            percentage: Some(0),
        }))
        .await;
        Some(p)
    }

    async fn send(&self, value: WorkDoneProgress) {
        self.client
            .send_notification::<tower_lsp_server::ls_types::notification::Progress>(
                ProgressParams {
                    token: self.token.clone(),
                    value: ProgressParamsValue::WorkDone(value),
                },
            )
            .await;
    }

    /// Report `done` of `total` files; only when the whole percentage moved.
    async fn report(&mut self, done: usize, total: usize) {
        let pct = (done * 100 / total.max(1)).min(100) as u32;
        if pct == self.last_pct {
            return;
        }
        self.last_pct = pct;
        self.send(WorkDoneProgress::Report(WorkDoneProgressReport {
            cancellable: Some(false),
            message: Some(format!("{done}/{total} files")),
            percentage: Some(pct),
        }))
        .await;
    }

    async fn end(self, message: String) {
        self.send(WorkDoneProgress::End(WorkDoneProgressEnd {
            message: Some(message),
        }))
        .await;
    }
}

/// Index every folder in `roots`, then run a single Pass 2. Config comes from the first
/// folder (`load_cfg`) before scanning so Pass 2 sees the right filter from the start.
async fn scan_workspace(env: Env, roots: Vec<Uri>, load_cfg: bool) {
    if load_cfg {
        if let Some(first) = roots.first() {
            reload_config(&env.state, first).await;
        }
    }
    let filter = scope_filter(&env.state).await;
    let all_roots = lock(&env.roots).clone();

    let mut py_files: Vec<PathBuf> = Vec::new();
    for root_uri in &roots {
        let Some(root_path) = root_uri.to_file_path() else {
            continue;
        };
        let root_owned: PathBuf = root_path.as_ref().to_path_buf();
        let Ok(files) =
            tokio::task::spawn_blocking(move || crate::pipeline::collect_py_files(&root_owned))
                .await
        else {
            continue;
        };
        tracing::info!(
            root = root_uri.as_str(),
            total_py = files.len(),
            "workspace scan: processing files"
        );
        py_files.extend(files);
    }

    let mut progress = if env.progress_supported {
        ScanProgress::begin(&env.client).await
    } else {
        None
    };
    let total = py_files.len();
    let mut indexed = 0usize;
    // Read and filter files, then run Pass 1 on each matching one.
    for (i, path) in py_files.iter().enumerate() {
        if let Some(p) = progress.as_mut() {
            p.report(i, total).await;
        }
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if !admits_file(&filter, &all_roots, path, &source) {
            continue;
        }
        let Some(uri) = Uri::from_file_path(path) else {
            continue;
        };
        // Skip files already open in the editor (editor buffer takes precedence).
        if env.state.open_uris.contains_key(&uri) {
            continue;
        }
        env.state.file_sources.insert(uri.clone(), source.clone());
        env.pass1(uri, source).await;
        indexed += 1;
    }

    // Bump generation first so any editor Pass-2 tasks already queued (but scheduled
    // before this scan's Pass-2 ran) are superseded.  Tasks queued *after* this bump
    // have a higher target and will run as normal.
    let expected = env.generation.fetch_add(1, Ordering::SeqCst) + 1;
    // Single Pass 2 after the full scan.
    let roots = lock(&env.roots).clone();
    run_pass2(
        &env.state,
        &Pass2Ctx {
            client: &env.client,
            roots: &roots,
            inlay_refresh: env.inlay_refresh,
            diag_refresh: env.diag_refresh,
            encoding: &env.encoding,
            generation: &env.generation,
            expected,
        },
    )
    .await;
    env.refresh_code_lenses().await;
    if let Some(p) = progress {
        p.end(format!("Indexed {indexed} files")).await;
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Returns `true` when `uri` points to a file that carries workspace config
/// (`pyproject.toml`, `sqlalchemy-lsp.toml` or `alembic.ini`). Changes to these files
/// reload config and trigger a Pass 2 relink; they never run a Python-source Pass 1.
fn is_workspace_config_file(uri: &Uri) -> bool {
    uri.path()
        .as_str()
        .rsplit('/')
        .next()
        .map(|name| {
            name == "pyproject.toml" || name == "sqlalchemy-lsp.toml" || name == "alembic.ini"
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Uri {
        s.parse().expect("valid test uri")
    }

    fn insert_at(i: u32, ch: &str) -> TextDocumentContentChangeEvent {
        let p = Position {
            line: 0,
            character: i,
        };
        TextDocumentContentChangeEvent {
            range: Some(Range { start: p, end: p }),
            range_length: None,
            text: ch.to_string(),
        }
    }

    #[test]
    fn burst_edits_apply_in_arrival_order() {
        let state = WorkspaceState::new();
        let u = uri("file:///t.py");
        state.file_sources.insert(u.clone(), "t".to_string());
        let alphabet = "abcdefghijklmnopqrstuvwxyz0123456789";
        for (i, c) in alphabet.chars().enumerate() {
            apply_document_changes(
                &state,
                &u,
                &[insert_at(i as u32 + 1, &c.to_string())],
                &PositionEncodingKind::UTF16,
            );
        }
        assert_eq!(
            *state.file_sources.get(&u).expect("stored"),
            format!("t{alphabet}")
        );
    }

    fn diag(msg: &str) -> Diagnostic {
        Diagnostic {
            message: msg.to_string(),
            ..Default::default()
        }
    }

    fn ws_state() -> (WorkspaceState, Vec<Uri>, Uri) {
        let state = WorkspaceState::new();
        let a = uri("file:///ws/a.py");
        state.diagnostics.insert(a.clone(), vec![diag("one")]);
        (state, vec![uri("file:///ws")], a)
    }

    fn id_of(r: &WorkspaceDocumentDiagnosticReport) -> String {
        match r {
            WorkspaceDocumentDiagnosticReport::Full(f) => f
                .full_document_diagnostic_report
                .result_id
                .clone()
                .expect("full reports carry an id"),
            WorkspaceDocumentDiagnosticReport::Unchanged(u) => {
                u.unchanged_document_diagnostic_report.result_id.clone()
            }
        }
    }

    #[test]
    fn workspace_pull_full_then_unchanged_then_full_after_change() {
        let (state, roots, a) = ws_state();
        let enc = PositionEncodingKind::UTF8;
        let first = workspace_diagnostic_reports(&state, &roots, &enc, &HashMap::new());
        assert_eq!(first.len(), 1);
        let WorkspaceDocumentDiagnosticReport::Full(full) = &first[0] else {
            panic!("first pull must be a full report");
        };
        assert_eq!(full.uri, a);
        assert_eq!(full.version, None);
        assert_eq!(full.full_document_diagnostic_report.items.len(), 1);

        let prev: HashMap<Uri, String> = [(a.clone(), id_of(&first[0]))].into();
        let second = workspace_diagnostic_reports(&state, &roots, &enc, &prev);
        assert_eq!(second.len(), 1);
        assert!(matches!(
            &second[0],
            WorkspaceDocumentDiagnosticReport::Unchanged(u) if u.uri == a
        ));
        assert_eq!(id_of(&second[0]), id_of(&first[0]));

        state.diagnostics.insert(a.clone(), vec![diag("two")]);
        let third = workspace_diagnostic_reports(&state, &roots, &enc, &prev);
        let WorkspaceDocumentDiagnosticReport::Full(f) = &third[0] else {
            panic!("changed findings must produce a full report");
        };
        assert_eq!(f.full_document_diagnostic_report.items[0].message, "two");
        assert_ne!(id_of(&third[0]), id_of(&first[0]));
    }

    #[test]
    fn workspace_pull_clears_deleted_files_once() {
        let (state, roots, _) = ws_state();
        let enc = PositionEncodingKind::UTF8;
        let gone = uri("file:///ws/gone.py");
        let prev: HashMap<Uri, String> =
            [(gone.clone(), diagnostics_result_id(&[diag("stale")]))].into();
        let reports = workspace_diagnostic_reports(&state, &roots, &enc, &prev);
        assert_eq!(reports.len(), 2);
        let WorkspaceDocumentDiagnosticReport::Full(f) = &reports[1] else {
            panic!("deleted file gets a full report");
        };
        assert_eq!(f.uri, gone);
        assert!(f.full_document_diagnostic_report.items.is_empty());

        // Once the client holds the cleared id it is not told again.
        let prev: HashMap<Uri, String> = [(gone, id_of(&reports[1]))].into();
        let again = workspace_diagnostic_reports(&state, &roots, &enc, &prev);
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn workspace_pull_skips_files_outside_roots_unless_open() {
        let (state, roots, _) = ws_state();
        let enc = PositionEncodingKind::UTF8;
        let outside = uri("file:///elsewhere/b.py");
        state.diagnostics.insert(outside.clone(), vec![diag("x")]);
        let n = workspace_diagnostic_reports(&state, &roots, &enc, &HashMap::new()).len();
        assert_eq!(n, 1);
        state.open_uris.insert(outside, ());
        let n = workspace_diagnostic_reports(&state, &roots, &enc, &HashMap::new()).len();
        assert_eq!(n, 2);
    }

    #[test]
    fn show_schema_args_string_and_object_forms() {
        use serde_json::json;
        let full = |f: &str| SchemaRequest::Full {
            format: f.to_string(),
        };
        assert_eq!(parse_schema_args(&[]), Ok(full("mermaid")));
        assert_eq!(parse_schema_args(&[json!("ascii")]), Ok(full("ascii")));
        assert_eq!(
            parse_schema_args(&[json!({"model": "User", "hops": 2, "format": "graphviz"})]),
            Ok(SchemaRequest::Scoped {
                model: "User".to_string(),
                hops: 2,
                format: "graphviz".to_string()
            })
        );
        assert_eq!(
            parse_schema_args(&[json!({"model": "User"})]),
            Ok(SchemaRequest::Scoped {
                model: "User".to_string(),
                hops: 1,
                format: "mermaid".to_string()
            })
        );
        assert_eq!(
            parse_schema_args(&[json!({"model": "User", "hops": 0})]),
            Ok(SchemaRequest::Scoped {
                model: "User".to_string(),
                hops: 0,
                format: "mermaid".to_string()
            })
        );
        // No model → the full schema.
        assert_eq!(
            parse_schema_args(&[json!({"format": "ascii"})]),
            Ok(full("ascii"))
        );
    }

    #[test]
    fn show_schema_args_reject_invalid_values() {
        use serde_json::json;
        assert!(parse_schema_args(&[json!("svg")]).is_err());
        assert!(parse_schema_args(&[json!({"model": "U", "format": "svg"})]).is_err());
        assert!(parse_schema_args(&[json!({"model": "U", "hops": -1})]).is_err());
        assert!(parse_schema_args(&[json!({"model": "U", "hops": 1.5})]).is_err());
        assert!(parse_schema_args(&[json!({"model": "U", "hops": "2"})]).is_err());
        assert!(parse_schema_args(&[json!({"model": 7})]).is_err());
        assert!(parse_schema_args(&[json!(3)]).is_err());
    }

    #[test]
    fn utf16_boundary_conversion_uses_each_files_own_text() {
        let state = WorkspaceState::new();
        let a = uri("file:///a.py");
        let b = uri("file:///b.py");
        state
            .file_sources
            .insert(a.clone(), "    ñame_id = 1\n".to_string());
        state
            .file_sources
            .insert(b.clone(), "    name_id_long = 1\n".to_string());
        let enc = PositionEncodingKind::UTF16;
        let conv = Conv {
            state: &state,
            enc: &enc,
        };
        // Byte columns 6..12 in a.py: `ñ` is 2 bytes but 1 UTF-16 unit.
        let r = Range {
            start: Position {
                line: 0,
                character: 6,
            },
            end: Position {
                line: 0,
                character: 12,
            },
        };
        let out = conv.out_range(&a, r);
        assert_eq!((out.start.character, out.end.character), (5, 11));
        // The same columns on an ASCII file are unchanged.
        assert_eq!(conv.out_range(&b, r), r);
        // And back.
        assert_eq!(conv.in_range(&a, out), r);
    }
    #[test]
    fn skipped_dir_rule_is_shared_with_the_scan() {
        let roots = [uri("file:///w")];
        for d in [".venv", ".git", "__pycache__", "node_modules"] {
            assert!(is_skipped_dir(d));
            assert!(!in_scan_scope(&roots, &uri(&format!("file:///w/{d}/m.py"))));
        }
        assert!(!is_skipped_dir("models"));
        assert!(in_scan_scope(&roots, &uri("file:///w/models/m.py")));
    }

    #[test]
    fn uri_lock_is_evicted_only_when_unheld() {
        let locks: DashMap<Uri, Arc<tokio::sync::Mutex<()>>> = DashMap::new();
        let u = uri("file:///t.py");
        let held = Arc::clone(&*locks.entry(u.clone()).or_default());
        evict_uri_lock(&locks, &u);
        assert!(locks.contains_key(&u), "a held lock must survive");
        drop(held);
        evict_uri_lock(&locks, &u);
        assert!(!locks.contains_key(&u));
    }

    #[test]
    fn watched_paths_cover_sources_config_and_directories() {
        assert!(is_watched_path(Path::new("/w/a/m.py")));
        assert!(is_watched_path(Path::new("/w/pyproject.toml")));
        assert!(is_watched_path(Path::new("/w/sqlalchemy-lsp.toml")));
        assert!(is_watched_path(Path::new("/w/alembic.ini")));
        assert!(is_watched_path(Path::new("/w/models")));
        assert!(!is_watched_path(Path::new("/w/a/m.pyc")));
        assert!(!is_watched_path(Path::new("/w/notes.txt")));
    }

    #[test]
    fn log_file_resolves_against_root_and_writer_switches_sink() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tmp");
        let mut w = SwitchWriter::default();
        *lock(&w.0) = open_log_file("logs.txt", dir.path());
        w.write_all(b"hello\n").expect("write");
        w.flush().expect("flush");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("logs.txt")).expect("read"),
            "hello\n"
        );
        let abs = dir.path().join("abs.txt");
        assert!(open_log_file(abs.to_str().expect("utf8"), Path::new("/nonexistent")).is_some());
        assert!(open_log_file("x.txt", Path::new("/nonexistent/dir")).is_none());
    }

    #[test]
    fn watch_bursts_coalesce_and_existence_decides_the_event() {
        let dir = tempfile::tempdir().expect("tmp");
        let live = dir.path().join("a.py");
        std::fs::write(&live, "x = 1\n").expect("write");
        let gone = dir.path().join("gone.py");
        let sub = dir.path().join("pkg");
        std::fs::create_dir(&sub).expect("mkdir");
        std::fs::write(sub.join("m.py"), "y = 1\n").expect("write");
        let mut pending = HashMap::new();
        let mut watched = HashSet::new();
        let mut no_watch = notify::recommended_watcher(|_| {}).expect("watcher");
        let mk = |kind, p: &PathBuf| WatchMsg::Event(notify::Event::new(kind).add_path(p.clone()));
        for _ in 0..3 {
            absorb_watch_msg(
                mk(
                    notify::EventKind::Modify(notify::event::ModifyKind::Any),
                    &live,
                ),
                &mut no_watch,
                &mut watched,
                &mut pending,
            );
        }
        absorb_watch_msg(
            mk(
                notify::EventKind::Remove(notify::event::RemoveKind::File),
                &gone,
            ),
            &mut no_watch,
            &mut watched,
            &mut pending,
        );
        absorb_watch_msg(
            mk(
                notify::EventKind::Create(notify::event::CreateKind::Folder),
                &sub,
            ),
            &mut no_watch,
            &mut watched,
            &mut pending,
        );
        absorb_watch_msg(
            mk(
                notify::EventKind::Modify(notify::event::ModifyKind::Any),
                &dir.path().join("x.txt"),
            ),
            &mut no_watch,
            &mut watched,
            &mut pending,
        );
        assert_eq!(pending.len(), 3, "burst deduped, non-source ignored");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let events = rt.block_on(watch_events_from(pending));
        let find = |p: &Path| {
            events
                .iter()
                .find(|e| e.uri.to_file_path().is_some_and(|f| f.as_ref() == p))
                .map(|e| e.typ)
        };
        assert_eq!(find(&live), Some(FileChangeType::CHANGED));
        assert_eq!(find(&gone), Some(FileChangeType::DELETED));
        assert_eq!(find(&sub.join("m.py")), Some(FileChangeType::CHANGED));
        assert_eq!(events.len(), 3);
    }
}
