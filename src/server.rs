use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use dashmap::{DashMap, mapref::entry::Entry};
use serde::{Deserialize, Serialize};
use tokio::{sync::mpsc, task::JoinHandle};
use tower_lsp_server::{
    Client, LanguageServer,
    jsonrpc::{Error as RpcError, Request as RpcRequest, Response as RpcResponse, Result},
    ls_types::{
        CodeAction, CodeActionKind, CodeActionOptions, CodeActionOrCommand, CodeActionParams,
        CodeActionProviderCapability, CodeLens, CodeLensOptions, CodeLensParams, CompletionOptions,
        CompletionParams, CompletionResponse, CompletionTextEdit, Diagnostic, DiagnosticOptions,
        DiagnosticServerCapabilities, DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
        DidChangeWatchedFilesRegistrationOptions, DidChangeWorkspaceFoldersParams,
        DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
        DocumentDiagnosticParams, DocumentDiagnosticReport, DocumentDiagnosticReportResult,
        DocumentHighlight, DocumentHighlightParams, DocumentLink, DocumentLinkOptions,
        DocumentLinkParams, ExecuteCommandOptions, ExecuteCommandParams, FileChangeType, FileEvent,
        FileSystemWatcher, FullDocumentDiagnosticReport, GlobPattern, GotoDefinitionParams,
        GotoDefinitionResponse, Hover, HoverParams, InitializeParams, InitializeResult,
        InitializedParams, InlayHint, InlayHintParams, Location, MessageType, NumberOrString,
        OneOf, Position, PositionEncodingKind, PrepareRenameResponse, ProgressParams,
        ProgressParamsValue, Range, ReferenceParams, Registration,
        RelatedFullDocumentDiagnosticReport, RelatedUnchangedDocumentDiagnosticReport,
        RenameOptions, RenameParams, SaveOptions, SelectionRange, SelectionRangeParams,
        SelectionRangeProviderCapability, SemanticTokens, SemanticTokensFullOptions,
        SemanticTokensOptions, SemanticTokensParams, SemanticTokensResult,
        SemanticTokensServerCapabilities, ServerCapabilities, ServerInfo, SignatureHelpOptions,
        SignatureHelpParams, TextDocumentContentChangeEvent, TextDocumentPositionParams,
        TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions,
        TextDocumentSyncSaveOptions, TypeHierarchyItem, TypeHierarchyPrepareParams,
        TypeHierarchySubtypesParams, TypeHierarchySupertypesParams,
        UnchangedDocumentDiagnosticReport, Uri, WatchKind, WorkDoneProgress, WorkDoneProgressBegin,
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
        code_action, code_lens, completion, definition, document_highlight, document_link, hover,
        inlay_hints, references, rename, schema, selection_range, semantic_tokens, signature_help,
        symbols, type_hierarchy,
    },
    pipeline::{Pass2Ctx, alias_dependents, is_skipped_dir, run_alias_pass, run_pass1, run_pass2},
    query::lsp_range,
    state::{ScopeFilter, WorkspaceState},
    util::positions::{LineIndex, apply_changes, position_to_utf8, range_from_utf8, range_to_utf8},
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

/// [`guarded`] on a blocking thread, for CPU-bound handlers (reparsing candidate files) that
/// must not stall the async runtime (REQ-ARCH-09, REQ-STACK-05). `None` on a panic or a
/// cancelled task.
async fn blocking<T: Send + 'static>(
    what: &'static str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    tokio::task::spawn_blocking(move || guarded(what, f))
        .await
        .ok()
        .flatten()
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
        crate::pipeline::diagnostics_to_client(self.state, uri, diags, self.enc);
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

    /// Hand `visit` a converter for many outgoing ranges of `uri`, sharing one source lookup
    /// and line index. `visit` is not called when no conversion is needed (UTF-8 negotiated
    /// or the file is unknown).
    fn out_ranges_with(&self, uri: &Uri, visit: impl FnOnce(&dyn Fn(&mut Range))) {
        if self.identity() {
            return;
        }
        let Some(src) = self.state.file_sources.get(uri) else {
            return;
        };
        let idx = LineIndex::new(&src);
        visit(&|r: &mut Range| *r = idx.range_to_client(*r, self.enc));
    }

    /// Every range of each selection-range chain (parents included).
    fn out_selection_ranges(&self, uri: &Uri, sels: &mut [SelectionRange]) {
        self.out_ranges_with(uri, |out| {
            for sel in sels {
                let mut cur = Some(sel);
                while let Some(s) = cur {
                    out(&mut s.range);
                    cur = s.parent.as_deref_mut();
                }
            }
        });
    }

    /// An item's `range` and `selection_range`, converted against its own file.
    fn out_type_hierarchy_item(&self, item: &mut TypeHierarchyItem) {
        item.range = self.out_range(&item.uri, item.range);
        item.selection_range = self.out_range(&item.uri, item.selection_range);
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

// ── Opt-in features (`initializationOptions`) ─────────────────────────────────

/// Features a client must opt into through `initializationOptions`, because VS Code asks a
/// single provider for them and a companion server would replace the Python LSP's answer.
/// Missing, non-boolean or malformed options leave a feature off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InitOptions {
    /// `semanticTokens`: advertise and answer `textDocument/semanticTokens/full`.
    semantic_tokens: bool,
    /// `typeHierarchy`: advertise and answer the type hierarchy requests.
    type_hierarchy: bool,
}

impl InitOptions {
    fn from_value(options: Option<&serde_json::Value>) -> Self {
        let flag = |key: &str| {
            options
                .and_then(|o| o.get(key))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            semantic_tokens: flag("semanticTokens"),
            type_hierarchy: flag("typeHierarchy"),
        }
    }
}

/// Wrap the LSP service so the `initialize` response advertises `typeHierarchyProvider` when the
/// client opted in: ls-types' `ServerCapabilities` has no field for it. Every other request and
/// response passes through untouched.
pub fn with_capability_patch<S>(inner: S) -> CapabilityPatch<S> {
    CapabilityPatch { inner }
}

/// See [`with_capability_patch`].
pub struct CapabilityPatch<S> {
    inner: S,
}

impl<S> tower_service::Service<RpcRequest> for CapabilityPatch<S>
where
    S: tower_service::Service<RpcRequest, Response = Option<RpcResponse>>,
    S::Future: Unpin,
{
    type Response = Option<RpcResponse>;
    type Error = S::Error;
    type Future = PatchedResponse<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RpcRequest) -> Self::Future {
        let options = if req.method() == "initialize" {
            InitOptions::from_value(req.params().and_then(|p| p.get("initializationOptions")))
        } else {
            InitOptions::default()
        };
        PatchedResponse {
            inner: self.inner.call(req),
            options,
        }
    }
}

/// Response future of [`CapabilityPatch`]. `options` stays at its default (nothing to patch)
/// for every request but `initialize`.
pub struct PatchedResponse<F> {
    inner: F,
    options: InitOptions,
}

impl<F, E> Future for PatchedResponse<F>
where
    F: Future<Output = std::result::Result<Option<RpcResponse>, E>> + Unpin,
{
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let options = self.options;
        Pin::new(&mut self.inner)
            .poll(cx)
            .map(|res| res.map(|resp| resp.map(|r| patch_response(options, r))))
    }
}

/// [`patch_capabilities`] on a successful response; errors and untouched options pass through.
fn patch_response(options: InitOptions, resp: RpcResponse) -> RpcResponse {
    if !options.type_hierarchy {
        return resp;
    }
    let (id, body) = resp.into_parts();
    RpcResponse::from_parts(
        id,
        body.map(|mut result| {
            patch_capabilities(&mut result);
            result
        }),
    )
}

/// Add `typeHierarchyProvider` (which ls-types cannot express) to an `InitializeResult` JSON
/// value; a value without a `capabilities` object is left unchanged.
fn patch_capabilities(result: &mut serde_json::Value) {
    if let Some(caps) = result
        .get_mut("capabilities")
        .and_then(serde_json::Value::as_object_mut)
    {
        caps.insert(
            "typeHierarchyProvider".to_string(),
            serde_json::Value::Bool(true),
        );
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

/// True when `uri` lies below a hidden/cache directory (or is one) relative to a workspace
/// root: the scan never indexes anything there.
fn under_skipped_dir(roots: &[Uri], uri: &Uri) -> bool {
    let Some(path) = uri.to_file_path() else {
        return false;
    };
    roots.iter().filter_map(|r| r.to_file_path()).any(|root| {
        path.strip_prefix(root.as_ref()).is_ok_and(|rel| {
            rel.components()
                .any(|c| is_skipped_dir(&c.as_os_str().to_string_lossy()))
        })
    })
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

/// Store disk `text` for `uri` unless the file is open in the editor (the buffer wins,
/// REQ-ARCH-09/14). The open check and the write are one step: the `open_uris` shard stays
/// locked while the text is stored, so a concurrent `did_open` lands strictly before or after.
fn insert_disk_source(state: &WorkspaceState, uri: &Uri, text: String) -> bool {
    if_closed(state, uri, || {
        state.file_sources.insert(uri.clone(), text);
    })
    .is_some()
}

/// Run `f` only while `uri` is not open in the editor, atomically with `did_open`.
fn if_closed<R>(state: &WorkspaceState, uri: &Uri, f: impl FnOnce() -> R) -> Option<R> {
    match state.open_uris.entry(uri.clone()) {
        Entry::Occupied(_) => None,
        Entry::Vacant(_guard) => Some(f()),
    }
}

/// The Pass 1 runs asked for one file and the newest edit the stored facts cover.
struct FileTickets {
    requested: AtomicU64,
    covered: tokio::sync::watch::Sender<u64>,
}

/// Lets a request wait until the facts it reads cover every edit the client sent before it.
///
/// Edits land in `file_sources` synchronously, but Pass 1 extracts them in a spawned task and
/// Pass 2 relinks after a debounce. A request answered in between would read facts from the
/// old text and convert their byte columns against the new text: shifted ranges, `null`
/// answers and stale findings.
struct Freshness {
    files: DashMap<Uri, Arc<FileTickets>>,
    /// Highest Pass 2 generation that finished without being superseded.
    linked: tokio::sync::watch::Sender<u64>,
}

/// How long a request waits for a pass before answering from what is there.
const FRESHNESS_WAIT: Duration = Duration::from_secs(3);

impl Freshness {
    fn new() -> Self {
        Self {
            files: DashMap::new(),
            linked: tokio::sync::watch::Sender::new(0),
        }
    }

    /// Ask for one more Pass 1 of `uri`; call after its new text is stored.
    fn ticket(&self, uri: &Uri) -> Arc<FileTickets> {
        let t = Arc::clone(&*self.files.entry(uri.clone()).or_insert_with(|| {
            Arc::new(FileTickets {
                requested: AtomicU64::new(0),
                covered: tokio::sync::watch::Sender::new(0),
            })
        }));
        t.requested.fetch_add(1, Ordering::SeqCst);
        t
    }

    /// Wait until Pass 1 covers every edit of `uri` stored before this call.
    async fn facts(&self, uri: &Uri) {
        let Some(t) = self.files.get(uri).map(|t| Arc::clone(&*t)) else {
            return;
        };
        let target = t.requested.load(Ordering::SeqCst);
        let mut rx = t.covered.subscribe();
        let _ = tokio::time::timeout(FRESHNESS_WAIT, rx.wait_for(|c| *c >= target)).await;
    }

    /// Wait until a relink at least as new as `generation` has finished.
    async fn linked(&self, generation: u64) {
        let mut rx = self.linked.subscribe();
        let _ = tokio::time::timeout(FRESHNESS_WAIT, rx.wait_for(|g| *g >= generation)).await;
    }

    /// Drop the tickets of a closed file once no run is pending and nobody waits on them.
    fn forget_settled(&self, uri: &Uri) {
        self.files.remove_if(uri, |_, t| {
            Arc::strong_count(t) == 1 && *t.covered.borrow() >= t.requested.load(Ordering::SeqCst)
        });
    }
}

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
    /// Semantic tokens are enabled and the client supports `workspace/semanticTokens/refresh`.
    semantic_tokens_refresh: bool,
    encoding: PositionEncodingKind,
    /// Workspace roots, for per-path config overrides in Pass 2.
    roots: Arc<Mutex<Vec<Uri>>>,
    /// Per-URI Pass 1 locks (shared with `Backend`), so purges can evict them.
    uri_locks: Arc<DashMap<Uri, Arc<tokio::sync::Mutex<()>>>>,
    /// True when the client advertised `window.workDoneProgress`.
    progress_supported: bool,
    /// Serializes Pass 2 link runs (REQ-ARCH-04).
    pass2_lock: Arc<tokio::sync::Mutex<()>>,
    /// Files re-extracted by Pass 1 whose findings Pass 2 must republish.
    stale: Arc<DashMap<Uri, ()>>,
    /// Files whose Pass 1 must re-run because an alias they use changed; drained once per
    /// debounce window.
    pending_rerun: Arc<Mutex<HashSet<Uri>>>,
    rerun_scheduled: Arc<AtomicBool>,
    fresh: Arc<Freshness>,
}

impl Env {
    /// Return (or lazily create) the per-URI mutex that serializes Pass 1 runs.
    fn uri_lock(&self, uri: &Uri) -> Arc<tokio::sync::Mutex<()>> {
        let entry = self
            .uri_locks
            .entry(uri.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
        Arc::clone(&*entry)
    }

    /// Pass 1 for `uri`; the parse tree is kept only while the file is open in the editor.
    /// Returns the files that depend on an alias this run changed (see `run_pass1`).
    async fn pass1(&self, uri: Uri, source: String, force: bool) -> Vec<Uri> {
        let deps = run_pass1(uri.clone(), source, &self.state, &self.client, force).await;
        self.stale.insert(uri.clone(), ());
        self.state.release_tree_if_closed(&uri);
        deps
    }

    /// Pass 1 over the newest stored text of `uri`; the caller holds the URI's lock. Open
    /// buffers are always extracted (REQ-ARCH-06).
    async fn pass1_stored(&self, uri: &Uri) -> Vec<Uri> {
        let Some(text) = self.state.file_sources.get(uri).map(|s| s.clone()) else {
            return Vec::new();
        };
        let force = self.state.open_uris.contains_key(uri);
        self.pass1(uri.clone(), text, force).await
    }

    /// Re-run Pass 1 (and the relink) on files whose extraction depended on a changed alias.
    fn rerun(&self, uris: Vec<Uri>) {
        if uris.is_empty() {
            return;
        }
        lock(&self.pending_rerun).extend(uris);
        // One drain per debounce window, however many edits queued dependents meanwhile.
        if self.rerun_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let env = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            env.rerun_scheduled.store(false, Ordering::SeqCst);
            let batch: Vec<Uri> = lock(&env.pending_rerun).drain().collect();
            for uri in batch {
                env.spawn_pass1(uri);
            }
        });
    }

    /// Spawn Pass 1 for `uri` over its *latest* stored text, then schedule the relink.
    ///
    /// The text edit itself was already applied to `file_sources` synchronously in the
    /// notification handler (handlers start in arrival order, so edits land in order).
    /// This task only re-reads the newest text under the per-URI lock; a stale task
    /// recomputing the latest text is harmless, and the last task to run always sees
    /// every edit applied before it started.
    fn spawn_pass1(&self, uri: Uri) {
        let env = self.clone();
        let lock = self.uri_lock(&uri);
        let tickets = self.fresh.ticket(&uri);
        tokio::spawn(async move {
            let guard = lock.lock().await;
            // Every ticket issued so far had its text stored first; this run reads that text.
            let covered = tickets.requested.load(Ordering::SeqCst);
            let deps = env.pass1_stored(&uri).await;
            drop(guard);
            drop(lock);
            env.rerun(deps);
            // Relink first, so a woken diagnostics pull waits for this edit's generation.
            env.schedule_relink();
            tickets.covered.send_if_modified(|c| {
                let newer = covered > *c;
                if newer {
                    *c = covered;
                }
                newer
            });
            drop(tickets);
            if !env.state.open_uris.contains_key(&uri) {
                evict_uri_lock(&env.uri_locks, &uri);
                env.fresh.forget_settled(&uri);
            }
            env.refresh_semantic_tokens().await;
        });
    }

    /// Forget `uri` unless the editor has it open; the caller holds the URI's lock. Returns the
    /// files that depended on the aliases it defined (to re-run), or `None` when it is open.
    fn forget_if_closed(&self, uri: &Uri) -> Option<Vec<Uri>> {
        // Only the removal runs inside the open-state critical section; the scan over every
        // stored text for dependents happens after it.
        let names = if_closed(&self.state, uri, || {
            let names: Vec<String> = self
                .state
                .file_aliases
                .get(uri)
                .map(|a| a.keys().cloned().collect())
                .unwrap_or_default();
            self.state.remove_file(uri);
            self.stale.remove(uri);
            names
        })?;
        Some(alias_dependents(&self.state, uri, &names))
    }

    /// `workspace/codeLens/refresh` after a relink, so lens counts re-resolve (REQ-ARCH-13).
    async fn refresh_code_lenses(&self) {
        if self.code_lens_refresh {
            let _ = self.client.code_lens_refresh().await;
        }
    }

    /// `workspace/semanticTokens/refresh` (only when enabled and supported), so highlighting
    /// re-resolves after Pass 1 updates and relinks.
    async fn refresh_semantic_tokens(&self) {
        if self.semantic_tokens_refresh {
            let _ = self.client.semantic_tokens_refresh().await;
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
            env.pass2(target).await;
            env.refresh_code_lenses().await;
            env.refresh_semantic_tokens().await;
        });
        let old = guard.replace(handle);
        drop(guard);
        if let Some(h) = old {
            h.abort();
        }
    }

    /// One serialized Pass 2 run for the generation `expected`; marks it linked unless a newer
    /// change superseded it.
    async fn pass2(&self, expected: u64) {
        let roots = lock(&self.roots).clone();
        run_pass2(
            &self.state,
            &Pass2Ctx {
                client: &self.client,
                roots: &roots,
                inlay_refresh: self.inlay_refresh,
                diag_refresh: self.diag_refresh,
                encoding: &self.encoding,
                generation: &self.generation,
                expected,
                lock: &self.pass2_lock,
                stale: &self.stale,
            },
        )
        .await;
        if self.generation.load(Ordering::SeqCst) == expected {
            self.fresh.linked.send_if_modified(|g| {
                let newer = expected > *g;
                if newer {
                    *g = expected;
                }
                newer
            });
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
    /// True when the client advertised `workspace.semanticTokens.refreshSupport`.
    supports_semantic_tokens_refresh: Arc<AtomicBool>,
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
    /// Serializes Pass 2 link runs (REQ-ARCH-04).
    pass2_lock: Arc<tokio::sync::Mutex<()>>,
    /// Files re-extracted by Pass 1 whose findings Pass 2 must republish.
    stale: Arc<DashMap<Uri, ()>>,
    /// Files whose Pass 1 must re-run because an alias they use changed; drained once per
    /// debounce window.
    pending_rerun: Arc<Mutex<HashSet<Uri>>>,
    rerun_scheduled: Arc<AtomicBool>,
    /// True when the client advertised `window.showDocument.support`.
    supports_show_document: Arc<AtomicBool>,
    /// Opt-in features from `initializationOptions`.
    init_options: Mutex<InitOptions>,
    /// What document requests wait on so they answer for the text the client has.
    fresh: Arc<Freshness>,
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
            supports_semantic_tokens_refresh: Arc::new(AtomicBool::new(false)),
            supports_dynamic_registration: Arc::new(AtomicBool::new(false)),
            supports_progress: Arc::new(AtomicBool::new(false)),
            native_watch: Arc::new(Mutex::new(None)),
            uri_locks: Arc::new(DashMap::new()),
            roots: Arc::new(Mutex::new(Vec::new())),
            pass2_lock: Arc::new(tokio::sync::Mutex::new(())),
            stale: Arc::new(DashMap::new()),
            pending_rerun: Arc::new(Mutex::new(HashSet::new())),
            rerun_scheduled: Arc::new(AtomicBool::new(false)),
            supports_show_document: Arc::new(AtomicBool::new(false)),
            init_options: Mutex::new(InitOptions::default()),
            fresh: Arc::new(Freshness::new()),
        }
    }

    fn encoding(&self) -> PositionEncodingKind {
        if self.uses_utf8.load(Ordering::Relaxed) {
            PositionEncodingKind::UTF8
        } else {
            PositionEncodingKind::UTF16
        }
    }

    fn init_options(&self) -> InitOptions {
        *lock(&self.init_options)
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
            semantic_tokens_refresh: self.init_options().semantic_tokens
                && self
                    .supports_semantic_tokens_refresh
                    .load(Ordering::Relaxed),
            encoding: self.encoding(),
            roots: Arc::clone(&self.roots),
            uri_locks: Arc::clone(&self.uri_locks),
            progress_supported: self.supports_progress.load(Ordering::Relaxed),
            pass2_lock: Arc::clone(&self.pass2_lock),
            stale: Arc::clone(&self.stale),
            pending_rerun: Arc::clone(&self.pending_rerun),
            rerun_scheduled: Arc::clone(&self.rerun_scheduled),
            fresh: Arc::clone(&self.fresh),
        }
    }

    fn roots(&self) -> Vec<Uri> {
        lock(&self.roots).clone()
    }

    fn spawn_pass1(&self, uri: Uri) {
        self.env().spawn_pass1(uri);
    }
}

/// Drop every indexed file under `root` (except open buffers and files still covered
/// by `keep_roots`) and publish empty diagnostics for each.
async fn purge_under(
    env: &Env,
    root: &Uri,
    keep_roots: &[Uri],
    indexed: &mut HashSet<Uri>,
) -> bool {
    let base = root.path().as_str().trim_end_matches('/').to_string();
    let prefix = format!("{base}/");
    let victims: Vec<Uri> = indexed
        .iter()
        .filter(|u| {
            let p = u.path().as_str();
            (p == base || p.starts_with(&prefix))
                && !env.state.open_uris.contains_key(*u)
                && !in_scan_scope(keep_roots, u)
        })
        .cloned()
        .collect();
    let purged = !victims.is_empty();
    for uri in victims {
        indexed.remove(&uri);
        forget_locked(env, uri).await;
    }
    purged
}

/// Under `uri`'s lock, forget it unless it is open (re-checked atomically), publish empty
/// diagnostics, evict the lock and re-run the files that depended on its aliases.
async fn forget_locked(env: &Env, uri: Uri) {
    let lock = env.uri_lock(&uri);
    let guard = lock.lock().await;
    let deps = env.forget_if_closed(&uri);
    drop(guard);
    drop(lock);
    if let Some(deps) = deps {
        evict_uri_lock(&env.uri_locks, &uri);
        env.client.publish_diagnostics(uri, vec![], None).await;
        env.rerun(deps);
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

        self.supports_semantic_tokens_refresh.store(
            params
                .capabilities
                .workspace
                .as_ref()
                .and_then(|w| w.semantic_tokens.as_ref())
                .and_then(|s| s.refresh_support)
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
        self.supports_show_document.store(
            params
                .capabilities
                .window
                .as_ref()
                .and_then(|w| w.show_document.as_ref())
                .is_some_and(|s| s.support),
            Ordering::Relaxed,
        );
        let init_options = InitOptions::from_value(params.initialization_options.as_ref());
        *lock(&self.init_options) = init_options;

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
                document_highlight_provider: Some(OneOf::Left(true)),
                selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
                // `typeHierarchyProvider` has no ls-types field; `CapabilityPatch` adds it.
                semantic_tokens_provider: init_options.semantic_tokens.then(|| {
                    SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                        work_done_progress_options: Default::default(),
                        legend: semantic_tokens::legend(),
                        range: Some(false),
                        full: Some(SemanticTokensFullOptions::Bool(true)),
                    })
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
                    // Directory deletes: a deleted directory never matches the file globs, and
                    // purging everything indexed beneath it needs the event (REQ-ARCH-14).
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/*".to_string()),
                        kind: Some(WatchKind::Delete),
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
            let mut indexed = indexed_uris(&self.state);
            purge_under(&self.env(), &f.uri, &remaining, &mut indexed).await;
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
        let uri_lock = env.uri_lock(&uri);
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
            // Each write below re-checks the open state atomically, so a `didOpen` that
            // slipped in during the awaits above keeps its buffer.
            let deps = match disk {
                Some((path, text)) if admits_file(&filter, &roots, &path, &text) => {
                    if !insert_disk_source(&env.state, &uri, text) {
                        return;
                    }
                    env.pass1_stored(&uri).await
                }
                _ => {
                    let Some(deps) = env.forget_if_closed(&uri) else {
                        return;
                    };
                    env.client
                        .publish_diagnostics(uri.clone(), vec![], None)
                        .await;
                    deps
                }
            };
            drop(guard);
            drop(uri_lock);
            // Evict whether the file stays indexed or not: the lock is recreated on demand.
            evict_uri_lock(&env.uri_locks, &uri);
            env.rerun(deps);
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
        self.fresh.facts(&uri).await;
        // Findings come from the relink, which runs after the edit's Pass 1.
        if self.stale.contains_key(&uri) {
            self.fresh
                .linked(self.generation.load(Ordering::SeqCst))
                .await;
        }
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
        self.fresh.facts(&uri).await;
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
        let roots = self.roots();
        let mut items = guarded("completion", || {
            completion::provide_completions(&uri, &source, pos, &self.state, &roots)
        })
        .flatten();
        if let Some(items) = items.as_mut() {
            conv.out_ranges_with(&uri, |out| {
                for item in items.iter_mut() {
                    if let Some(CompletionTextEdit::Edit(e)) = item.text_edit.as_mut() {
                        out(&mut e.range);
                    }
                }
            });
        }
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
        self.fresh.facts(&uri).await;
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
        self.fresh.facts(&uri).await;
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
        self.fresh.facts(&uri).await;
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
        self.fresh.facts(&uri).await;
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
        self.fresh.facts(&uri).await;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        params.range = conv.in_range(&uri, params.range);
        for d in &mut params.context.diagnostics {
            d.range = conv.in_range(&uri, d.range);
        }
        let action_state = Arc::clone(&self.state);
        let mut actions = blocking("code_action", move || {
            code_action::provide_code_actions(&params, &action_state)
        })
        .await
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
        // Actions listed with their edit (no `data`) are already in the client's encoding.
        if action.data.is_none() {
            return Ok(action);
        }
        if let Some(uri) = action
            .data
            .clone()
            .and_then(|d| serde_json::from_value::<code_action::ActionData>(d).ok())
            .and_then(|d| d.uri.parse::<Uri>().ok())
        {
            self.fresh.facts(&uri).await;
        }
        let fallback = action.clone();
        let resolve_state = Arc::clone(&self.state);
        let Some(mut resolved) = blocking("code_action_resolve", move || {
            code_action::resolve_code_action(action, &resolve_state)
        })
        .await
        else {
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
        self.fresh.facts(&uri).await;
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
        self.fresh.facts(&uri).await;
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
        self.fresh.facts(&uri).await;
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

    // ── Document highlight ────────────────────────────────────────────────────

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let uri = params.text_document_position_params.text_document.uri;
        self.fresh.facts(&uri).await;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position_params.position);
        let mut highlights = guarded("document_highlight", || {
            document_highlight::document_highlights(&uri, pos, &self.state)
        })
        .flatten();
        for h in highlights.iter_mut().flatten() {
            h.range = conv.out_range(&uri, h.range);
        }
        Ok(highlights)
    }

    // ── Selection range ───────────────────────────────────────────────────────

    async fn selection_range(
        &self,
        params: SelectionRangeParams,
    ) -> Result<Option<Vec<SelectionRange>>> {
        let uri = params.text_document.uri;
        self.fresh.facts(&uri).await;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let positions: Vec<Position> = params
            .positions
            .into_iter()
            .map(|p| conv.in_pos(&uri, p))
            .collect();
        let mut ranges = guarded("selection_range", || {
            selection_range::selection_ranges(&uri, &positions, &self.state)
        })
        .flatten();
        if let Some(rs) = ranges.as_mut() {
            conv.out_selection_ranges(&uri, rs);
        }
        Ok(ranges)
    }

    // ── Semantic tokens (opt-in) ──────────────────────────────────────────────

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        if !self.init_options().semantic_tokens {
            return Ok(None);
        }
        let uri = params.text_document.uri;
        self.fresh.facts(&uri).await;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let data = guarded("semantic_tokens", || {
            let tokens = semantic_tokens::semantic_tokens(&uri, &self.state)?;
            let mut tokens: Vec<(Range, u32, u32)> = tokens
                .into_iter()
                .map(|t| (lsp_range(t.range), t.token_type, t.modifiers))
                .collect();
            conv.out_ranges_with(&uri, |out| {
                for t in &mut tokens {
                    out(&mut t.0);
                }
            });
            Some(semantic_tokens::encode(&tokens))
        })
        .flatten();
        Ok(data.map(|data| {
            SemanticTokensResult::Tokens(SemanticTokens {
                result_id: None,
                data,
            })
        }))
    }

    // ── Type hierarchy (opt-in) ───────────────────────────────────────────────

    async fn prepare_type_hierarchy(
        &self,
        params: TypeHierarchyPrepareParams,
    ) -> Result<Option<Vec<TypeHierarchyItem>>> {
        if !self.init_options().type_hierarchy {
            return Ok(None);
        }
        let uri = params.text_document_position_params.text_document.uri;
        self.fresh.facts(&uri).await;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position_params.position);
        let mut items = guarded("prepare_type_hierarchy", || {
            type_hierarchy::prepare(&uri, pos, &self.state)
        })
        .flatten();
        for item in items.iter_mut().flatten() {
            conv.out_type_hierarchy_item(item);
        }
        Ok(items)
    }

    async fn supertypes(
        &self,
        params: TypeHierarchySupertypesParams,
    ) -> Result<Option<Vec<TypeHierarchyItem>>> {
        if !self.init_options().type_hierarchy {
            return Ok(None);
        }
        let mut items = guarded("supertypes", || {
            type_hierarchy::supertypes(&params.item, &self.state)
        })
        .flatten();
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        for item in items.iter_mut().flatten() {
            conv.out_type_hierarchy_item(item);
        }
        Ok(items)
    }

    async fn subtypes(
        &self,
        params: TypeHierarchySubtypesParams,
    ) -> Result<Option<Vec<TypeHierarchyItem>>> {
        if !self.init_options().type_hierarchy {
            return Ok(None);
        }
        let mut items = guarded("subtypes", || {
            type_hierarchy::subtypes(&params.item, &self.state)
        })
        .flatten();
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        for item in items.iter_mut().flatten() {
            conv.out_type_hierarchy_item(item);
        }
        Ok(items)
    }

    // ── Execute command ───────────────────────────────────────────────────────

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> tower_lsp_server::jsonrpc::Result<Option<tower_lsp_server::ls_types::LSPAny>> {
        let show = wants_show(&params.arguments);
        let (rendered, file_name) = match params.command.as_str() {
            "sqlalchemy.showSchema" => {
                let request =
                    parse_schema_args(&params.arguments).map_err(RpcError::invalid_params)?;
                let name = match &request {
                    SchemaRequest::Full { format } | SchemaRequest::Scoped { format, .. } => {
                        match format.as_str() {
                            "graphviz" => "sqlalchemy-schema.dot",
                            "ascii" => "sqlalchemy-schema.txt",
                            _ => "sqlalchemy-schema.mmd",
                        }
                    }
                };
                let rendered = guarded("execute_command", || match request {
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
                .map_err(RpcError::invalid_params)?;
                (rendered, name)
            }
            "sqlalchemy.showMigrationGraph" => (
                guarded("execute_command", || {
                    schema::render_migration_graph(&self.state)
                }),
                "sqlalchemy-migrations.mmd",
            ),
            _ => return Ok(None),
        };
        // `"show": true` (code actions set it) opens the output in the editor; the string is
        // still returned for clients that render it themselves.
        if let (true, true, Some(text)) = (
            show,
            self.supports_show_document.load(Ordering::Relaxed),
            rendered.as_deref(),
        ) {
            self.show_rendered(file_name, text).await;
        }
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
        self.fresh.facts(&uri).await;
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
        self.fresh.facts(&uri).await;
        let enc = self.encoding();
        let conv = Conv {
            state: &self.state,
            enc: &enc,
        };
        let pos = conv.in_pos(&uri, params.text_document_position.position);
        let edit_state = Arc::clone(&self.state);
        let edit_uri = uri.clone();
        let new_name = params.new_name;
        let mut edit = blocking("rename", move || {
            rename::compute_rename(&edit_uri, pos, &new_name, &edit_state)
        })
        .await
        .flatten();
        if let Some(e) = edit.as_mut() {
            conv.out_edit(e);
        }
        Ok(edit)
    }
}

impl Backend {
    /// Write `text` to `name` under the system temp dir and ask the client to open it.
    async fn show_rendered(&self, name: &str, text: &str) {
        let path = std::env::temp_dir().join(name);
        if let Err(e) = tokio::fs::write(&path, text).await {
            tracing::warn!(path = %path.display(), "cannot write rendered output: {e}");
            return;
        }
        let Some(uri) = Uri::from_file_path(&path) else {
            return;
        };
        let params = tower_lsp_server::ls_types::ShowDocumentParams {
            uri,
            external: None,
            take_focus: Some(true),
            selection: None,
        };
        if let Err(e) = self.client.show_document(params).await {
            tracing::warn!("window/showDocument failed: {e}");
        }
    }
}

/// True when the first command argument is an object with `"show": true`.
fn wants_show(args: &[serde_json::Value]) -> bool {
    args.first()
        .and_then(|a| a.get("show"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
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
    // `indexed_uris` clones several maps: built at most once per batch, kept current as
    // files are forgotten.
    let mut indexed: Option<HashSet<Uri>> = None;
    let mut changed = false;
    for event in file_events {
        let uri = event.uri;
        // Open-buffer overlay: ignore watcher events for files open in the editor.
        if env.state.open_uris.contains_key(&uri) {
            continue;
        }
        if event.typ == FileChangeType::DELETED {
            // The `**/*` delete watcher reports everything: nothing below a hidden/cache
            // directory is ever indexed.
            if under_skipped_dir(&roots, &uri) {
                continue;
            }
            // The URI may name a directory: purge it and everything indexed beneath it
            // (each file under its own lock, re-checking the open state).
            let idx = indexed.get_or_insert_with(|| indexed_uris(&env.state));
            changed |= purge_under(env, &uri, &[], idx).await;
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
                let lock = env.uri_lock(&uri);
                let guard = lock.lock().await;
                // A buffer opened since the check above wins over the disk text.
                let deps = if insert_disk_source(&env.state, &uri, source) {
                    changed = true;
                    env.pass1_stored(&uri).await
                } else {
                    Vec::new()
                };
                drop(guard);
                drop(lock);
                evict_uri_lock(&env.uri_locks, &uri);
                env.rerun(deps);
                if let Some(idx) = indexed.as_mut() {
                    idx.insert(uri);
                }
            } else {
                let idx = indexed.get_or_insert_with(|| indexed_uris(&env.state));
                if idx.remove(&uri) {
                    // No longer in scope / not SQLAlchemy or Alembic code: forget it.
                    forget_locked(env, uri).await;
                    changed = true;
                }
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
    } else if changed {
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
        forget_locked(env, uri).await;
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
    let all_roots = lock(&env.roots).clone();
    let filter = scope_filter(&env.state).await;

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
    // Phase A: store every admitted file's text and collect all annotated aliases before any
    // class is extracted, so a model never misses an alias defined in a file scanned later
    // (REQ-EXTRACT-08a; the `check` CLI does the same).
    let mut staged: Vec<Uri> = Vec::new();
    for path in &py_files {
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if !admits_file(&filter, &all_roots, path, &source) {
            continue;
        }
        let Some(uri) = Uri::from_file_path(path) else {
            continue;
        };
        let lock = env.uri_lock(&uri);
        let guard = lock.lock().await;
        // An open buffer takes precedence; the check is atomic with the write.
        let stored = insert_disk_source(&env.state, &uri, source.clone());
        if stored {
            run_alias_pass(&uri, source, &env.state).await;
        }
        drop(guard);
        drop(lock);
        evict_uri_lock(&env.uri_locks, &uri);
        if stored {
            staged.push(uri);
        }
    }

    // Phase B: Pass 1 on each staged file (aliases are already complete).
    let total = staged.len();
    let mut indexed = 0usize;
    for (i, uri) in staged.iter().enumerate() {
        if let Some(p) = progress.as_mut() {
            p.report(i, total).await;
        }
        let lock = env.uri_lock(uri);
        let guard = lock.lock().await;
        // Opened meanwhile: the buffer's own Pass 1 owns the file now.
        let deps = if env.state.open_uris.contains_key(uri) {
            None
        } else {
            Some(env.pass1_stored(uri).await)
        };
        drop(guard);
        drop(lock);
        evict_uri_lock(&env.uri_locks, uri);
        if let Some(deps) = deps {
            env.rerun(deps);
            indexed += 1;
        }
    }

    // Bump generation first so any editor Pass-2 tasks already queued (but scheduled
    // before this scan's Pass-2 ran) are superseded.  Tasks queued *after* this bump
    // have a higher target and will run as normal.
    let expected = env.generation.fetch_add(1, Ordering::SeqCst) + 1;
    // Single Pass 2 after the full scan (serialized with every other Pass 2).
    env.pass2(expected).await;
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

    #[test]
    fn disk_text_never_overwrites_an_open_buffer() {
        let state = WorkspaceState::new();
        let u = uri("file:///w/a.py");
        assert!(insert_disk_source(&state, &u, "disk".to_string()));
        assert_eq!(*state.file_sources.get(&u).expect("stored"), "disk");
        state.open_uris.insert(u.clone(), ());
        state.file_sources.insert(u.clone(), "buffer".to_string());
        assert!(!insert_disk_source(&state, &u, "disk2".to_string()));
        assert_eq!(*state.file_sources.get(&u).expect("stored"), "buffer");
    }

    #[test]
    fn closed_only_actions_skip_open_files() {
        let state = WorkspaceState::new();
        let u = uri("file:///w/a.py");
        assert_eq!(if_closed(&state, &u, || 7), Some(7));
        state.open_uris.insert(u.clone(), ());
        assert_eq!(if_closed(&state, &u, || 7), None);
    }

    #[test]
    fn related_information_is_converted_with_its_own_file() {
        use tower_lsp_server::ls_types::{DiagnosticRelatedInformation, Location};
        let state = WorkspaceState::new();
        let a = uri("file:///a.py");
        let b = uri("file:///b.py");
        state.file_sources.insert(a.clone(), "ñ = 1\n".to_string());
        state
            .file_sources
            .insert(b.clone(), "x = 1\nññ = 2\n".to_string());
        let at = |l, c| Position {
            line: l,
            character: c,
        };
        let mut diags = vec![Diagnostic {
            range: Range {
                start: at(0, 3),
                end: at(0, 4),
            },
            related_information: Some(vec![DiagnosticRelatedInformation {
                location: Location {
                    uri: b,
                    range: Range {
                        start: at(1, 4),
                        end: at(1, 5),
                    },
                },
                message: String::new(),
            }]),
            ..Default::default()
        }];
        let enc = PositionEncodingKind::UTF16;
        Conv {
            state: &state,
            enc: &enc,
        }
        .out_diagnostics(&a, &mut diags);
        assert_eq!(diags[0].range.start.character, 2);
        let rel = diags[0].related_information.as_ref().expect("related")[0]
            .location
            .range;
        assert_eq!((rel.start.character, rel.end.character), (2, 3));
    }

    #[test]
    fn show_flag_is_read_from_the_first_object_argument() {
        use serde_json::json;
        assert!(wants_show(&[json!({"show": true})]));
        assert!(!wants_show(&[json!({"show": false})]));
        assert!(!wants_show(&[json!("ascii")]));
        assert!(!wants_show(&[]));
    }

    #[test]
    fn deletes_below_hidden_dirs_are_recognized_relative_to_the_root() {
        let roots = [uri("file:///home/u/.cache/proj")];
        assert!(under_skipped_dir(
            &roots,
            &uri("file:///home/u/.cache/proj/.venv/x.py")
        ));
        assert!(under_skipped_dir(
            &roots,
            &uri("file:///home/u/.cache/proj/node_modules")
        ));
        // A hidden directory above the workspace root does not count.
        assert!(!under_skipped_dir(
            &roots,
            &uri("file:///home/u/.cache/proj/app/m.py")
        ));
    }

    #[test]
    fn req_sem_01_init_options_read_boolean_flags_and_default_everything_else_to_off() {
        use serde_json::json;
        let on = json!({"semanticTokens": true, "typeHierarchy": true, "other": 1});
        assert_eq!(
            InitOptions::from_value(Some(&on)),
            InitOptions {
                semantic_tokens: true,
                type_hierarchy: true,
            }
        );
        let only_tokens = json!({"semanticTokens": true});
        assert_eq!(
            InitOptions::from_value(Some(&only_tokens)),
            InitOptions {
                semantic_tokens: true,
                type_hierarchy: false,
            }
        );
        for off in [
            json!({"semanticTokens": "true", "typeHierarchy": 1}),
            json!([true, true]),
            json!("semanticTokens"),
            json!(null),
        ] {
            assert_eq!(InitOptions::from_value(Some(&off)), InitOptions::default());
        }
        assert_eq!(InitOptions::from_value(None), InitOptions::default());
    }

    #[test]
    fn req_thi_01_capability_patch_adds_type_hierarchy() {
        use serde_json::json;
        let mut result = json!({"capabilities": {"hoverProvider": true}, "serverInfo": {}});
        patch_capabilities(&mut result);
        assert_eq!(
            result,
            json!({
                "capabilities": {"hoverProvider": true, "typeHierarchyProvider": true},
                "serverInfo": {}
            })
        );

        for malformed in [json!({}), json!({"capabilities": [1]}), json!(null)] {
            let mut v = malformed.clone();
            patch_capabilities(&mut v);
            assert_eq!(v, malformed);
        }
    }

    /// Answers every request with the same `InitializeResult`-shaped body.
    struct CannedInitialize;

    impl tower_service::Service<RpcRequest> for CannedInitialize {
        type Response = Option<RpcResponse>;
        type Error = ();
        type Future = std::future::Ready<std::result::Result<Option<RpcResponse>, ()>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<std::result::Result<(), ()>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: RpcRequest) -> Self::Future {
            std::future::ready(Ok(Some(RpcResponse::from_ok(
                tower_lsp_server::jsonrpc::Id::Number(1),
                serde_json::json!({"capabilities": {}}),
            ))))
        }
    }

    #[tokio::test]
    async fn req_thi_01_capability_patch_touches_only_the_opted_in_initialize_response() {
        use serde_json::json;
        use tower_service::Service;
        let mut svc = with_capability_patch(CannedInitialize);
        let request = |method: &'static str, options: serde_json::Value| {
            RpcRequest::build(method)
                .id(1_i64)
                .params(json!({"capabilities": {}, "initializationOptions": options}))
                .finish()
        };
        let caps = |resp: Option<RpcResponse>| {
            resp.and_then(|r| r.result().cloned())
                .and_then(|v| v.get("capabilities").cloned())
        };

        let opted_in = svc
            .call(request("initialize", json!({"typeHierarchy": true})))
            .await;
        assert_eq!(
            caps(opted_in.ok().flatten()),
            Some(json!({"typeHierarchyProvider": true}))
        );

        let not_opted_in = svc
            .call(request("initialize", json!({"typeHierarchy": "yes"})))
            .await;
        assert_eq!(caps(not_opted_in.ok().flatten()), Some(json!({})));

        // The same body answering another method is never patched.
        let other = svc
            .call(request("workspace/symbol", json!({"typeHierarchy": true})))
            .await;
        assert_eq!(caps(other.ok().flatten()), Some(json!({})));
    }

    #[test]
    fn req_sel_05_selection_range_chains_and_batched_ranges_convert_to_utf16() {
        let state = WorkspaceState::new();
        let a = uri("file:///a.py");
        state
            .file_sources
            .insert(a.clone(), "x = \"ñame.id\"\n".to_string());
        let enc = PositionEncodingKind::UTF16;
        let conv = Conv {
            state: &state,
            enc: &enc,
        };
        let span = |s: u32, e: u32| Range {
            start: Position {
                line: 0,
                character: s,
            },
            end: Position {
                line: 0,
                character: e,
            },
        };
        // Byte columns: `ñame` 5..10, `ñame.id` 5..13, the string 4..14 (`ñ` is 2 bytes).
        let mut sels = vec![SelectionRange {
            range: span(5, 10),
            parent: Some(Box::new(SelectionRange {
                range: span(5, 13),
                parent: Some(Box::new(SelectionRange {
                    range: span(4, 14),
                    parent: None,
                })),
            })),
        }];
        conv.out_selection_ranges(&a, &mut sels);
        let mut chain = Vec::new();
        let mut cur = sels.first();
        while let Some(s) = cur {
            chain.push((s.range.start.character, s.range.end.character));
            cur = s.parent.as_deref();
        }
        assert_eq!(chain, vec![(5, 9), (5, 12), (4, 13)]);

        let mut tokens = [span(10, 13), span(5, 9)];
        conv.out_ranges_with(&a, |out| tokens.iter_mut().for_each(out));
        assert_eq!(tokens, [span(9, 12), span(5, 8)]);
    }
}
