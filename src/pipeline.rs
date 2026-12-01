use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use dashmap::DashMap;
use tokio::task;
use tower_lsp_server::{
    Client,
    ls_types::{Diagnostic, PositionEncodingKind, Uri},
};

use crate::{
    alembic::{MigrationFile, extractor::extract_migration},
    config::{Config, apply_noqa_with_config, filter_diagnostics},
    features::{alembic_diag, f01, f02, model_migration},
    model::types::{FileFacts, Mixin, Model},
    parsing::{
        extractor::{AliasDef, extract_annotated_aliases, extract_classes},
        facts::extract_file_facts,
        python::{has_alembic_indicators, has_sqlalchemy_indicators},
    },
    state::WorkspaceState,
};

type AliasMap = HashMap<String, AliasDef>;
type Pass1Done = (
    tree_sitter::Tree,
    (Vec<Model>, Vec<Mixin>),
    Option<MigrationFile>,
    AliasMap,
    FileFacts,
);
type Pass1Result = Option<Pass1Done>;

/// File name without extension of a `file:` URI (`abc123_add_users` for `.../abc123_add_users.py`).
fn uri_file_stem(uri: &Uri) -> Option<String> {
    let path = uri.to_file_path()?;
    path.file_stem().map(|s| s.to_string_lossy().into_owned())
}

// ── CLI headless scan ─────────────────────────────────────────────────────────

/// Synchronously scan all Python files under `root`, extract models and
/// migration metadata, and compute diagnostics — without any LSP client.
/// Returns a fully indexed `WorkspaceState` ready for CLI reporting.
pub fn build_workspace_index(root: &Path) -> Arc<WorkspaceState> {
    build_workspace_index_with(root, &Config::default())
}

/// Like [`build_workspace_index`], with the project `config`: its `target_dialect` gates
/// dialect-sensitive lints (`SQLA-H206`) and its code selection skips default-off rule
/// families nobody enabled (`SQLA-I705`/`I706`).
pub fn build_workspace_index_with(root: &Path, config: &Config) -> Arc<WorkspaceState> {
    let state = Arc::new(WorkspaceState::new());
    let py_files = collect_py_files(root);
    // The same scope the server applies (`model_paths`, `alembic_path`, Alembic
    // landmarks), with paths taken relative to the workspace root.
    let scope = crate::state::ScopeFilter::new(config);
    let admitted =
        |path: &Path, source: &str| scope.admits(path.strip_prefix(root).unwrap_or(path), source);

    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .expect("load python grammar");

    // Pass A: collect annotated type aliases from all SA files into the global index.
    // This must run before Pass B so imported aliases (e.g. `from common import UUIDPk`)
    // are available regardless of filesystem ordering.
    for path in &py_files {
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if !has_sqlalchemy_indicators(&source) || !admitted(path, &source) {
            continue;
        }
        let Some(tree) = parser.parse(&source, None) else {
            continue;
        };
        let Some(uri) = Uri::from_file_path(path) else {
            continue;
        };
        state.update_aliases(&uri, extract_annotated_aliases(&source, &tree));
    }

    // Pass B: extract models (with global aliases resolved) and migration metadata.
    for path in &py_files {
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if !admitted(path, &source) {
            continue;
        }
        let Some(uri) = Uri::from_file_path(path) else {
            continue;
        };
        let Some(tree) = parser.parse(&source, None) else {
            continue;
        };

        let (models, mixins) = if has_sqlalchemy_indicators(&source) {
            extract_classes(&source, &tree, &state.annotated_alias_index)
        } else {
            (vec![], vec![])
        };
        let migration = if has_alembic_indicators(&source) {
            extract_migration(
                &source,
                &tree,
                path.file_stem().map(|s| s.to_string_lossy()).as_deref(),
            )
        } else {
            None
        };
        let facts = extract_file_facts(&source, &tree);

        // The tree is dropped here (ild.11): the few consumers reparse on demand via
        // `WorkspaceState::tree_for`, so a full-workspace scan never holds every tree.
        state.file_sources.insert(uri.clone(), source);
        state.update_file(&uri, models);
        state.update_mixins(&uri, mixins);
        state.update_facts(&uri, facts);
        if let Some(mf) = migration {
            state.update_migration(&uri, mf);
        }
    }

    // Cross-file inheritance, then diagnostics (no client.publish_diagnostics needed for CLI).
    // Filtering and `# noqa` are applied by the caller, per file.
    if let Some(all) = compute_raw_diagnostics(&state, config, &|| false) {
        for (uri, diags) in all {
            state.diagnostics.insert(uri, diags);
        }
    }

    state
}

/// Directory names the workspace scan and the file watchers never descend into:
/// hidden directories, `__pycache__` and `node_modules`.
pub fn is_skipped_dir(name: &str) -> bool {
    name.starts_with('.') || name == "__pycache__" || name == "node_modules"
}

/// Recursively collect `.py` files under `root`, skipping hidden and cache dirs.
pub fn collect_py_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skip = path
                .file_name()
                .is_some_and(|n| is_skipped_dir(&n.to_string_lossy()));
            if !skip {
                out.extend(collect_py_files(&path));
            }
        } else if path.extension().is_some_and(|e| e == "py") {
            out.push(path);
        }
    }
    out
}

// ── Pass 1: per-file parse and extraction ─────────────────────────────────────

/// Parse `source` for `uri`, extract SA models and Alembic migration metadata,
/// update the workspace index atomically, and push diagnostics.
///
/// The source must already be stored in `state.file_sources` by the caller
/// before invoking this function (so concurrent reads see the latest text).
/// CPU-bound work runs in a blocking thread via `spawn_blocking`.
///
/// `force` skips the cheap SQLAlchemy/Alembic text indicators (REQ-ARCH-06): open and edited
/// buffers are always extracted, since a model may import its base and columns through
/// re-exports no indicator mentions.
///
/// Returns the other indexed files that reference an annotated alias this file added, changed
/// or dropped; the caller re-runs Pass 1 on them (REQ-EXTRACT-08a).
pub async fn run_pass1(
    uri: Uri,
    source: String,
    state: &Arc<WorkspaceState>,
    client: &Client,
    force: bool,
) -> Vec<Uri> {
    let state_for_task = Arc::clone(state);
    let stem = uri_file_stem(&uri);
    let result = task::spawn_blocking(move || {
        compute_pass1(&source, stem.as_deref(), &state_for_task, force)
    })
    .await;

    match result {
        Ok(Some(done)) => {
            tracing::debug!(
                uri = uri.as_str(),
                models = done.1.0.len(),
                migration = done.2.is_some(),
                "pass1 complete"
            );
            apply_pass1(state, &uri, done)
        }
        Ok(None) | Err(_) => {
            tracing::debug!(uri = uri.as_str(), "pass1 parse error");
            // Parse failed — push empty diagnostics so stale squiggles disappear.
            state.diagnostics.insert(uri.clone(), vec![]);
            client.publish_diagnostics(uri, vec![], None).await;
            Vec::new()
        }
    }
}

/// The CPU-bound half of Pass 1: parse and extract, touching no shared state.
fn compute_pass1(
    src: &str,
    stem: Option<&str>,
    state: &WorkspaceState,
    force: bool,
) -> Pass1Result {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(src, None)?;

    let sa = force || has_sqlalchemy_indicators(src);
    let local_aliases: AliasMap = if sa {
        extract_annotated_aliases(src, &tree)
    } else {
        AliasMap::new()
    };

    // `extract_classes` reads the global alias index in place and collects this file's own
    // aliases itself, so nothing is copied here.
    let classes = if sa {
        extract_classes(src, &tree, &state.annotated_alias_index)
    } else {
        (vec![], vec![])
    };

    let migration = if force || has_alembic_indicators(src) {
        extract_migration(src, &tree, stem)
    } else {
        None
    };
    let facts = extract_file_facts(src, &tree);

    Some((tree, classes, migration, local_aliases, facts))
}

/// The state-mutating half of Pass 1. A file whose extraction yields no migration loses the
/// migration facts it had (REQ-DATA-11); Pass 2 recomputes its diagnostics, while the last
/// settled ones stay available to pull clients until then (REQ-ARCH-17).
fn apply_pass1(
    state: &WorkspaceState,
    uri: &Uri,
    (tree, (models, mixins), migration, local_aliases, facts): Pass1Done,
) -> Vec<Uri> {
    let changed = changed_alias_names(state, uri, &local_aliases);
    // Replace this file's aliases in the global index (pruning ones it dropped).
    state.update_aliases(uri, local_aliases);
    state.parse_trees.insert(uri.clone(), tree);
    state.update_file(uri, models);
    state.update_mixins(uri, mixins);
    state.update_facts(uri, facts);
    match migration {
        Some(mf) => state.update_migration(uri, mf),
        None => state.remove_migration(uri),
    }
    alias_dependents(state, uri, &changed)
}

/// Same alias contribution, ignoring where in the file the foreign key is written.
fn alias_same(a: &AliasDef, b: &AliasDef) -> bool {
    a.args == b.args
        && a.mapped_type == b.mapped_type
        && match (&a.foreign_key, &b.foreign_key) {
            (None, None) => true,
            (Some(x), Some(y)) => x.table == y.table && x.column == y.column,
            _ => false,
        }
}

/// Names of the annotated aliases whose definition in `uri` differs between the indexed set
/// and `new` (added, dropped or changed; a pure move within the file is not a change).
pub fn changed_alias_names(state: &WorkspaceState, uri: &Uri, new: &AliasMap) -> Vec<String> {
    let old = state.file_aliases.get(uri);
    let mut out: Vec<String> = new
        .iter()
        .filter(|(name, def)| {
            !old.as_ref()
                .and_then(|o| o.get(*name))
                .is_some_and(|prev| alias_same(prev, def))
        })
        .map(|(name, _)| name.clone())
        .collect();
    if let Some(old) = old.as_ref() {
        out.extend(old.keys().filter(|n| !new.contains_key(*n)).cloned());
    }
    out
}

/// `text` contains `name` as a whole identifier (not as part of a longer one).
fn mentions_ident(text: &str, name: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, m)| {
        !text[..i].chars().next_back().is_some_and(is_ident)
            && !text[i + m.len()..].chars().next().is_some_and(is_ident)
    })
}

/// Files other than `uri` whose stored text mentions one of the alias `names` as an
/// identifier (a cheap text check): their extraction may depend on it. `file_sources` holds
/// exactly the indexed and open files, and no other map is touched while its shards are locked.
pub fn alias_dependents(state: &WorkspaceState, uri: &Uri, names: &[String]) -> Vec<Uri> {
    if names.is_empty() {
        return Vec::new();
    }
    state
        .file_sources
        .iter()
        .filter(|e| e.key() != uri && names.iter().any(|n| mentions_ident(e.value(), n)))
        .map(|e| e.key().clone())
        .collect()
}

/// Alias-only pass of the startup scan (REQ-EXTRACT-08a): record the annotated aliases `uri`
/// defines before any file's classes are extracted, so import order cannot hide them.
pub async fn run_alias_pass(uri: &Uri, source: String, state: &Arc<WorkspaceState>) {
    // Only `Annotated[...]` assignments define aliases: skip the parse for every other file.
    if !has_sqlalchemy_indicators(&source) || !source.contains("Annotated") {
        return;
    }
    let aliases = task::spawn_blocking(move || {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .ok()?;
        let tree = parser.parse(source.as_str(), None)?;
        Some(extract_annotated_aliases(&source, &tree))
    })
    .await;
    if let Ok(Some(aliases)) = aliases {
        state.update_aliases(uri, aliases);
    }
}

/// Convert `diags` of `uri` (stored with UTF-8 byte columns) to the client `encoding` in
/// place. The diagnostic's own range uses `uri`'s text; each `relatedInformation` location
/// uses the text of the file it points into (REQ-ARCH-10). Identity for UTF-8.
pub fn diagnostics_to_client(
    state: &WorkspaceState,
    uri: &Uri,
    diags: &mut [Diagnostic],
    encoding: &PositionEncodingKind,
) {
    use crate::util::positions::{diagnostics_from_utf8, range_from_utf8};
    if *encoding == PositionEncodingKind::UTF8 {
        return;
    }
    if !diags.iter().any(|d| d.related_information.is_some()) {
        if let Some(source) = state.file_sources.get(uri) {
            diagnostics_from_utf8(&source, diags, encoding, &|_, r| r);
        }
        return;
    }
    // Copied so no shard guard is held while the related files' text is looked up.
    let Some(source) = state.file_sources.get(uri).map(|s| s.clone()) else {
        return;
    };
    diagnostics_from_utf8(&source, diags, encoding, &|u, r| {
        if u == uri {
            return range_from_utf8(&source, r, encoding);
        }
        match state.file_sources.get(u) {
            Some(s) => range_from_utf8(&s, r, encoding),
            None => r,
        }
    });
}

/// Publish `diags` (stored with UTF-8 byte columns) to the client in the negotiated
/// position encoding.
async fn publish(
    state: &WorkspaceState,
    client: &Client,
    uri: Uri,
    mut diags: Vec<Diagnostic>,
    encoding: &PositionEncodingKind,
) {
    diagnostics_to_client(state, &uri, &mut diags, encoding);
    client.publish_diagnostics(uri, diags, None).await;
}

// ── Pass 2: debounced cross-file relink and publish ───────────────────────────

/// Everything a pass-2 run needs besides the workspace state.
pub struct Pass2Ctx<'a> {
    pub client: &'a Client,
    /// Workspace folders, to resolve per-path config overrides.
    pub roots: &'a [Uri],
    pub inlay_refresh: bool,
    pub diag_refresh: bool,
    pub encoding: &'a PositionEncodingKind,
    /// The server's generation counter and the value this run was scheduled for.
    pub generation: &'a Arc<AtomicU64>,
    pub expected: u64,
    /// Serializes link runs: held by the blocking job itself, so aborting the awaiting task
    /// cannot let a second run start while the first still mutates the link state.
    pub lock: &'a Arc<tokio::sync::Mutex<()>>,
    /// Files Pass 1 re-extracted since their diagnostics were last published; Pass 2
    /// republishes these even when the findings are unchanged (their ranges moved).
    pub stale: &'a DashMap<Uri, ()>,
}

/// Link every indexed file's class hierarchy, recompute diagnostics (model + Alembic, merged
/// per URI), publish those that changed since the last run, and fire `inlayHint/refresh` /
/// `workspace/diagnostic/refresh` when the client supports them.
///
/// The CPU-bound link and diagnostic computation runs on a blocking thread and abandons itself
/// when `generation` no longer equals `expected` (a newer edit superseded this run); a
/// superseded run publishes nothing. `roots` are the workspace folders, used to resolve each
/// file's path for per-path config overrides.
pub async fn run_pass2(state: &Arc<WorkspaceState>, ctx: &Pass2Ctx<'_>) {
    let Pass2Ctx {
        client,
        roots,
        inlay_refresh: supports_inlay_hint_refresh,
        diag_refresh: supports_diagnostic_refresh,
        encoding,
        generation,
        expected,
        lock,
        stale,
    } = *ctx;
    let guard = Arc::clone(lock).lock_owned().await;
    // Superseded while queued behind another run.
    if generation.load(Ordering::SeqCst) != expected {
        return;
    }
    // Snapshot the config once so the whole pass is consistent.
    let config = state.config.read().await.clone();
    let root_paths: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| r.to_file_path().map(|p| p.into_owned()))
        .collect();
    let computed = {
        let state = Arc::clone(state);
        let generation = Arc::clone(generation);
        task::spawn_blocking(move || {
            // Released only when the job ends, not when the awaiting task is aborted.
            let _guard = guard;
            compute_pass2(&state, &config, &root_paths, &|| {
                generation.load(Ordering::SeqCst) != expected
            })
        })
        .await
    };
    let Ok(Some(all)) = computed else {
        tracing::debug!("pass2 superseded or failed; nothing published");
        return;
    };
    tracing::info!(
        files = all.len(),
        models = state.model_index.len(),
        "pass2 relink"
    );

    for (uri, diags) in all {
        if generation.load(Ordering::SeqCst) != expected {
            return;
        }
        let was_stale = stale.remove(&uri).is_some();
        if !was_stale && state.diagnostics.get(&uri).is_some_and(|old| *old == diags) {
            continue;
        }
        state.diagnostics.insert(uri.clone(), diags.clone());
        publish(state, client, uri, diags, encoding).await;
    }
    stale.retain(|u, _| state.file_models.contains_key(u) || state.migration_files.contains_key(u));

    if supports_inlay_hint_refresh {
        let _ = client.inlay_hint_refresh().await;
    }
    // Pull-diagnostic clients only re-request when told to.
    if supports_diagnostic_refresh {
        let _ = client.workspace_diagnostic_refresh().await;
    }
}

/// Link the workspace and return the final diagnostics of every indexed file (model files and
/// migrations), after the per-path config filter and `# noqa` handling. `None` when `cancelled`
/// turned true midway.
fn compute_pass2(
    state: &WorkspaceState,
    config: &Config,
    roots: &[PathBuf],
    cancelled: &dyn Fn() -> bool,
) -> Option<HashMap<Uri, Vec<Diagnostic>>> {
    let mut all = compute_raw_diagnostics(state, config, cancelled)?;
    for (uri, diags) in all.iter_mut() {
        if cancelled() {
            return None;
        }
        let diag_config = config.diagnostics_for(&relative_path(uri, roots));
        let filtered = filter_diagnostics(std::mem::take(diags), &diag_config);
        *diags = match state.file_sources.get(uri) {
            Some(source) => apply_noqa_with_config(filtered, &source, &diag_config),
            None => filtered,
        };
    }
    Some(all)
}

/// Link cross-file inheritance, then run F01/F02 on every model file and the Alembic rules on
/// every migration, merged into one unfiltered diagnostics list per URI. `None` when
/// `cancelled` turned true midway.
fn compute_raw_diagnostics(
    state: &WorkspaceState,
    config: &Config,
    cancelled: &dyn Fn() -> bool,
) -> Option<HashMap<Uri, Vec<Diagnostic>>> {
    let target_dialect = config.target_dialect.as_deref();
    state.link_inheritance();
    let f01_index = f01::Pass2Index::build(state);
    // F20: the migration ledger is built once from the settled index and shared by every model
    // file; `check` and the LSP both get its findings from here. Its rules are off by default
    // and reparse files, so the ledger is skipped unless some path enables one of them.
    let migration_ledger = (config.may_enable("SQLA-I705") || config.may_enable("SQLA-I706"))
        .then(|| model_migration::Ledger::build(state));
    let mut all: HashMap<Uri, Vec<Diagnostic>> = HashMap::new();
    let model_uris: Vec<Uri> = state.file_models.iter().map(|e| e.key().clone()).collect();
    for uri in model_uris {
        if cancelled() {
            return None;
        }
        // Clone out of the DashMap and drop the guard before f01/f02::check_file,
        // which re-lock file_models via get()/iter() on the same shard — holding
        // this Ref across them deadlocks under a concurrent writer (write-preferring
        // RwLock). Mirrors the safe clone pattern in hover.rs.
        let diags = match state.file_models.get(&uri).map(|m| m.clone()) {
            Some(models) => {
                let mut d = f01::check_file(&models, &f01_index);
                d.extend(f02::check_file(&uri, &models, state, target_dialect));
                if let Some(ledger) = &migration_ledger {
                    d.extend(model_migration::check_file_with(&uri, state, ledger));
                }
                d
            }
            None => vec![],
        };
        all.insert(uri, diags);
    }

    let heads = alembic_diag::compute_head_set(state);
    let migration_uris: Vec<Uri> = state
        .migration_files
        .iter()
        .map(|e| e.key().clone())
        .collect();
    for uri in migration_uris {
        if cancelled() {
            return None;
        }
        let alembic = state
            .migration_files
            .get(&uri)
            .map(|mf| alembic_diag::check_migration(&mf, state, &heads))
            .unwrap_or_default();
        all.entry(uri).or_default().extend(alembic);
    }
    Some(all)
}

/// `uri`'s path relative to the workspace root containing it (the path itself outside every
/// root), with the separators of the host platform.
fn relative_path(uri: &Uri, roots: &[PathBuf]) -> String {
    let Some(path) = uri.to_file_path() else {
        return uri.path().as_str().to_string();
    };
    roots
        .iter()
        .find_map(|r| path.strip_prefix(r).ok())
        .unwrap_or(path.as_ref())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        let tree = parser.parse(src, None).expect("parse");
        let uri: Uri = path.parse().expect("uri");
        let (models, mixins) = extract_classes(src, &tree, &dashmap::DashMap::new());
        state.file_sources.insert(uri.clone(), src.to_string());
        state.update_file(&uri, models);
        state.update_mixins(&uri, mixins);
        state.update_facts(&uri, extract_file_facts(src, &tree));
        if let Some(mf) = extract_migration(src, &tree, uri_file_stem(&uri).as_deref()) {
            state.update_migration(&uri, mf);
        }
        uri
    }

    fn codes(diags: &[Diagnostic]) -> Vec<String> {
        diags
            .iter()
            .filter_map(|d| match &d.code {
                Some(tower_lsp_server::ls_types::NumberOrString::String(s)) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn migration_uri_gets_its_alembic_diagnostics_merged_in_one_entry() {
        let state = WorkspaceState::new();
        // A migration whose down_revision points nowhere (W701), indexed as a file with no models.
        let uri = index(
            &state,
            "file:///p/versions/abc_add.py",
            "from alembic import op
revision = 'abc'
down_revision = 'missing'
             def upgrade():
    pass
",
        );
        assert!(
            state.file_models.contains_key(&uri),
            "empty models entry exists"
        );
        let all = compute_pass2(&state, &Config::default(), &[], &|| false).expect("computed");
        assert!(
            codes(&all[&uri]).contains(&"SQLA-W701".to_string()),
            "{:?}",
            codes(&all[&uri])
        );
    }

    #[test]
    fn cancelled_compute_yields_nothing() {
        let state = WorkspaceState::new();
        index(
            &state,
            "file:///p/a.py",
            "x = 1
",
        );
        assert!(compute_pass2(&state, &Config::default(), &[], &|| true).is_none());
    }

    #[test]
    fn promoted_cross_file_model_without_tablename_gets_w101() {
        let state = WorkspaceState::new();
        index(
            &state,
            "file:///p/base.py",
            "from sqlalchemy.orm import DeclarativeBase
class Base(DeclarativeBase):
    pass
",
        );
        let uri = index(
            &state,
            "file:///p/m.py",
            "from sqlalchemy.orm import Mapped, mapped_column
from base import Base
             class NoTable(Base):
    id: Mapped[int] = mapped_column(primary_key=True)
",
        );
        let all = compute_pass2(&state, &Config::default(), &[], &|| false).expect("computed");
        assert!(codes(&all[&uri]).contains(&"SQLA-W101".to_string()));
        // A second run neither duplicates the model nor the finding.
        let again = compute_pass2(&state, &Config::default(), &[], &|| false).expect("computed");
        assert_eq!(
            codes(&again[&uri])
                .iter()
                .filter(|c| *c == "SQLA-W101")
                .count(),
            1
        );
    }

    #[test]
    fn relative_path_strips_the_containing_root() {
        let uri: Uri = "file:///w/app/models.py".parse().expect("uri");
        let roots = [PathBuf::from("/other"), PathBuf::from("/w")];
        assert_eq!(relative_path(&uri, &roots), "app/models.py");
        assert_eq!(relative_path(&uri, &[]), "/w/app/models.py");
    }
}

#[cfg(test)]
mod pass1_tests {
    use super::*;

    fn uri(p: &str) -> Uri {
        p.parse().expect("uri")
    }

    fn run(state: &WorkspaceState, u: &Uri, src: &str, force: bool) -> Vec<Uri> {
        state.file_sources.insert(u.clone(), src.to_string());
        let done = compute_pass1(src, uri_file_stem(u).as_deref(), state, force)
            .expect("python source parses");
        apply_pass1(state, u, done)
    }

    #[test]
    fn force_extracts_files_without_indicators() {
        // No `alembic` or `sqlalchemy` text: only a forced (open/edited) buffer is extracted.
        let src = "revision = 'abc'\ndown_revision = None\n";
        let state = WorkspaceState::new();
        let u = uri("file:///p/abc_x.py");
        run(&state, &u, src, false);
        assert!(!state.migration_files.contains_key(&u));
        run(&state, &u, src, true);
        assert!(state.migration_files.contains_key(&u));
        assert!(state.revision_index.contains_key("abc"));
    }

    #[test]
    fn migration_facts_are_dropped_when_extraction_returns_none() {
        let state = WorkspaceState::new();
        let u = uri("file:///p/abc_x.py");
        run(&state, &u, "revision = 'abc'\n", true);
        assert!(state.revision_index.contains_key("abc"));
        run(&state, &u, "x = 1\n", true);
        assert!(!state.migration_files.contains_key(&u));
        assert!(!state.revision_index.contains_key("abc"));
    }

    #[test]
    fn alias_change_reports_files_that_mention_the_alias() {
        let state = WorkspaceState::new();
        let user = uri("file:///p/models.py");
        let defs = uri("file:///p/common.py");
        let other = uri("file:///p/unrelated.py");
        run(
            &state,
            &user,
            "from common import IntPk\nfrom sqlalchemy.orm import Mapped\nclass U:\n    id: Mapped[IntPk]\n",
            false,
        );
        run(
            &state,
            &other,
            "from sqlalchemy.orm import Mapped\nx = 1\n",
            false,
        );
        let alias_src = "from typing import Annotated\nfrom sqlalchemy.orm import mapped_column\nIntPk = Annotated[int, mapped_column(primary_key=True)]\n";
        let deps = run(&state, &defs, alias_src, false);
        assert_eq!(deps, vec![user.clone()]);
        // Unchanged alias set: nothing to re-run.
        assert!(run(&state, &defs, alias_src, false).is_empty());
        // Dropping the alias is a change too.
        let deps = run(&state, &defs, "from sqlalchemy.orm import Mapped\n", false);
        assert_eq!(deps, vec![user]);
    }
}
