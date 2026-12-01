use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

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
type Pass1Result = Option<(
    tree_sitter::Tree,
    (Vec<Model>, Vec<Mixin>),
    Option<MigrationFile>,
    AliasMap,
    FileFacts,
)>;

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
        if !has_sqlalchemy_indicators(&source) {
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
        if !has_sqlalchemy_indicators(&source) && !has_alembic_indicators(&source) {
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
pub async fn run_pass1(uri: Uri, source: String, state: &Arc<WorkspaceState>, client: &Client) {
    let src = source;
    let state_for_task = Arc::clone(state);

    let stem = uri_file_stem(&uri);
    let result = task::spawn_blocking(move || -> Pass1Result {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .ok()?;
        let tree = parser.parse(src.as_str(), None)?;

        let local_aliases: AliasMap = if has_sqlalchemy_indicators(&src) {
            extract_annotated_aliases(&src, &tree)
        } else {
            AliasMap::new()
        };

        // `extract_classes` reads the global alias index in place and collects this file's own
        // aliases itself, so nothing is copied here.
        let classes = if has_sqlalchemy_indicators(&src) {
            extract_classes(&src, &tree, &state_for_task.annotated_alias_index)
        } else {
            (vec![], vec![])
        };

        let migration = if has_alembic_indicators(&src) {
            extract_migration(&src, &tree, stem.as_deref())
        } else {
            None
        };
        let facts = extract_file_facts(&src, &tree);

        Some((tree, classes, migration, local_aliases, facts))
    })
    .await;

    match result {
        Ok(Some((tree, (models, mixins), migration, local_aliases, facts))) => {
            tracing::debug!(
                uri = uri.as_str(),
                models = models.len(),
                migration = migration.is_some(),
                "pass1 complete"
            );
            // Replace this file's aliases in the global index (pruning ones it dropped).
            state.update_aliases(&uri, local_aliases);
            state.parse_trees.insert(uri.clone(), tree);
            state.update_file(&uri, models);
            state.update_mixins(&uri, mixins);
            state.update_facts(&uri, facts);
            if let Some(mf) = migration {
                state.update_migration(&uri, mf);
            }
            // The stored diagnostics carry ranges of the previous text: forget them rather than
            // republish them. Pass 2 recomputes and publishes this file (always, as its entry is gone).
            state.diagnostics.remove(&uri);
        }
        Ok(None) | Err(_) => {
            tracing::debug!(uri = uri.as_str(), "pass1 parse error");
            // Parse failed — push empty diagnostics so stale squiggles disappear.
            state.diagnostics.insert(uri.clone(), vec![]);
            client.publish_diagnostics(uri, vec![], None).await;
        }
    }
}

/// Publish `diags` (stored with UTF-8 byte columns) to the client in the negotiated
/// position encoding, using the text of the file they belong to.
async fn publish(
    state: &WorkspaceState,
    client: &Client,
    uri: Uri,
    mut diags: Vec<Diagnostic>,
    encoding: &PositionEncodingKind,
) {
    if let Some(source) = state.file_sources.get(&uri) {
        crate::util::positions::diagnostics_from_utf8(&source, &mut diags, encoding);
    }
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
    } = *ctx;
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
        if state.diagnostics.get(&uri).is_some_and(|old| *old == diags) {
            continue;
        }
        state.diagnostics.insert(uri.clone(), diags.clone());
        publish(state, client, uri, diags, encoding).await;
    }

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
