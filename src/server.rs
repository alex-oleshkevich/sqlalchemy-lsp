use std::{
    collections::HashSet,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use dashmap::{DashMap, mapref::entry::Entry};
use tokio::task::JoinHandle;
use tower_lsp_server::{
    Client, LanguageServer,
    jsonrpc::Result,
    ls_types::{
        CodeAction, CodeActionKind, CodeActionOptions, CodeActionOrCommand, CodeActionParams,
        CodeActionProviderCapability, CompletionOptions, CompletionParams, CompletionResponse,
        Diagnostic, DiagnosticOptions, DiagnosticServerCapabilities, DidChangeTextDocumentParams,
        DidChangeWatchedFilesParams, DidChangeWatchedFilesRegistrationOptions,
        DidChangeWorkspaceFoldersParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
        DidSaveTextDocumentParams, DocumentDiagnosticParams, DocumentDiagnosticReport,
        DocumentDiagnosticReportResult, ExecuteCommandOptions, ExecuteCommandParams,
        FileChangeType, FileSystemWatcher, FullDocumentDiagnosticReport, GlobPattern,
        GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverParams, InitializeParams,
        InitializeResult, InitializedParams, InlayHint, InlayHintParams, Location, MessageType,
        OneOf, Position, PositionEncodingKind, PrepareRenameResponse, Range, ReferenceParams,
        Registration, RelatedFullDocumentDiagnosticReport, RenameOptions, RenameParams,
        SaveOptions, ServerCapabilities, ServerInfo, SignatureHelpOptions, SignatureHelpParams,
        TextDocumentContentChangeEvent, TextDocumentPositionParams, TextDocumentSyncCapability,
        TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions, Uri,
        WorkspaceEdit, WorkspaceFoldersServerCapabilities, WorkspaceServerCapabilities,
        WorkspaceSymbolOptions, WorkspaceSymbolParams, WorkspaceSymbolResponse,
    },
};

use crate::{
    features::{
        code_action, completion, definition, hover, inlay_hints, references, rename, schema,
        signature_help, symbols,
    },
    parsing::python::{has_alembic_indicators, has_sqlalchemy_indicators},
    pipeline::{Pass2Ctx, run_pass1, run_pass2},
    state::WorkspaceState,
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

/// Directory names the workspace scan never descends into (mirrors
/// `pipeline::collect_py_files`).
fn is_skipped_dir(name: &str) -> bool {
    name.starts_with('.') || name == "__pycache__" || name == "node_modules"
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

/// The startup scan only indexes files that look like SQLAlchemy or Alembic code.
fn looks_indexable(source: &str) -> bool {
    has_sqlalchemy_indicators(source) || has_alembic_indicators(source)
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
    encoding: PositionEncodingKind,
    /// Workspace roots, for per-path config overrides in Pass 2.
    roots: Arc<Mutex<Vec<Uri>>>,
}

impl Env {
    async fn pass1(&self, uri: Uri, source: String) {
        run_pass1(uri, source, &self.state, &self.client).await;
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
    /// True when the client advertised `workspace.didChangeWatchedFiles.dynamicRegistration`.
    supports_dynamic_registration: Arc<AtomicBool>,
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
            supports_dynamic_registration: Arc::new(AtomicBool::new(false)),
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
            encoding: self.encoding(),
            roots: Arc::clone(&self.roots),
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

    /// Drop every indexed file under `root` (except open buffers and files still covered
    /// by `keep_roots`) and publish empty diagnostics for each.
    async fn purge_under(&self, root: &Uri, keep_roots: &[Uri]) {
        let base = root.path().as_str().trim_end_matches('/').to_string();
        let prefix = format!("{base}/");
        let victims: Vec<Uri> = indexed_uris(&self.state)
            .into_iter()
            .filter(|u| {
                let p = u.path().as_str();
                (p == base || p.starts_with(&prefix))
                    && !self.state.open_uris.contains_key(u)
                    && !in_scan_scope(keep_roots, u)
            })
            .collect();
        for uri in victims {
            self.state.remove_file(&uri);
            self.client.publish_diagnostics(uri, vec![], None).await;
        }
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
                        workspace_diagnostics: false,
                        work_done_progress_options: Default::default(),
                    },
                )),
                inlay_hint_provider: Some(OneOf::Left(true)),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![
                            CodeActionKind::QUICKFIX,
                            CodeActionKind::REFACTOR,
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
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec!["sqlalchemy.showSchema".to_string()],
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

        // Kick off the background workspace scan after returning from `initialized`.
        let roots = self.roots();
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
        for f in &event.removed {
            self.purge_under(&f.uri, &remaining).await;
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
        let env = self.env();
        let roots = self.roots();
        let uri_lock = self.uri_lock(&uri);
        tokio::spawn(async move {
            let _guard = uri_lock.lock().await;
            // Re-opened meanwhile: the editor buffer owns the file again.
            if env.state.open_uris.contains_key(&uri) {
                return;
            }
            let disk = match uri.to_file_path() {
                Some(p) if in_scan_scope(&roots, &uri) => {
                    tokio::fs::read_to_string(p.as_ref()).await.ok()
                }
                _ => None,
            };
            match disk {
                Some(text) if looks_indexable(&text) => {
                    env.state.file_sources.insert(uri.clone(), text.clone());
                    env.pass1(uri, text).await;
                }
                _ => {
                    env.state.remove_file(&uri);
                    env.client.publish_diagnostics(uri, vec![], None).await;
                }
            }
            env.schedule_relink();
        });
    }

    // ── File watching ─────────────────────────────────────────────────────────

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        tracing::debug!(events = params.changes.len(), "did_change_watched_files");

        let mut config_changed = false;
        let mut file_events = vec![];
        for event in params.changes {
            if is_workspace_config_file(&event.uri) {
                config_changed = true;
            } else {
                file_events.push(event);
            }
        }

        // Config files only reload config (then the relink below re-filters); they are
        // never parsed as Python.
        if config_changed {
            let first = self.roots().first().cloned();
            if let Some(root) = first {
                reload_config(&self.state, &root).await;
            }
        }

        let roots = self.roots();
        let env = self.env();
        for event in file_events {
            let uri = event.uri;
            // Open-buffer overlay: ignore watcher events for files open in the editor.
            if self.state.open_uris.contains_key(&uri) {
                continue;
            }
            if event.typ == FileChangeType::DELETED {
                // The URI may name a directory: purge it and everything indexed beneath it.
                self.purge_under(&uri, &[]).await;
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
                if looks_indexable(&source) {
                    self.state.file_sources.insert(uri.clone(), source.clone());
                    env.pass1(uri, source).await;
                } else if indexed_uris(&self.state).contains(&uri) {
                    // No longer SQLAlchemy/Alembic code: forget it.
                    self.state.remove_file(&uri);
                    self.client.publish_diagnostics(uri, vec![], None).await;
                }
            }
        }
        env.schedule_relink();
    }

    // ── Pull diagnostics (LSP 3.17) ───────────────────────────────────────────

    async fn diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> Result<DocumentDiagnosticReportResult> {
        let uri = params.text_document.uri;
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
                    result_id: None,
                    items,
                },
            }),
        ))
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
        if let Some(e) = resolved.edit.as_mut() {
            Conv {
                state: &self.state,
                enc: &enc,
            }
            .out_edit(e);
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

    // ── Execute command ───────────────────────────────────────────────────────

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> tower_lsp_server::jsonrpc::Result<Option<tower_lsp_server::ls_types::LSPAny>> {
        if params.command != "sqlalchemy.showSchema" {
            return Ok(None);
        }
        let format = params
            .arguments
            .first()
            .and_then(|v| v.as_str())
            .unwrap_or("mermaid");
        Ok(guarded("execute_command", || {
            schema::render_schema(&self.state, format)
        })
        .map(serde_json::Value::String))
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

// ── Background workspace scan ─────────────────────────────────────────────────

/// Load the workspace config rooted at `root` into the shared state.
async fn reload_config(state: &WorkspaceState, root: &Uri) {
    let Some(root_path) = root.to_file_path() else {
        return;
    };
    let root_owned: PathBuf = root_path.as_ref().to_path_buf();
    if let Ok(cfg) =
        tokio::task::spawn_blocking(move || crate::config::load_config(&root_owned)).await
    {
        *state.config.write().await = cfg;
        tracing::info!("workspace config loaded");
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

    for root_uri in &roots {
        let Some(root_path) = root_uri.to_file_path() else {
            continue;
        };
        let root_owned: PathBuf = root_path.as_ref().to_path_buf();
        let Ok(py_files) =
            tokio::task::spawn_blocking(move || crate::pipeline::collect_py_files(&root_owned))
                .await
        else {
            continue;
        };

        tracing::info!(
            root = root_uri.as_str(),
            total_py = py_files.len(),
            "workspace scan: processing files"
        );
        // Read and filter files, then run Pass 1 on each matching one.
        for path in &py_files {
            let Ok(source) = std::fs::read_to_string(path) else {
                continue;
            };
            if !looks_indexable(&source) {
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
        }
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
}
