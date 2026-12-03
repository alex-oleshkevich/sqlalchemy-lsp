//! Read-only workspace queries shared by several features (E02 REQ-FOLD-03, E16 REQ-CONV-09).
//!
//! Features never import each other; helpers two features need live here, below `features/`.

use std::collections::{HashMap, HashSet};

use tower_lsp_server::ls_types::{Position, Uri};

use crate::{
    alembic::{DownRevision, MigrationFile, OpCall},
    model::types::{Model, Range},
    state::WorkspaceState,
};

// ── Borrowing lookups (shared with hover / references) ────────────────────────

/// Run `f` on the model named `name` without cloning it. The `model_index` guard is released
/// before `file_models` is locked; `f` may read other maps (read locks are shared) but must not
/// write to `file_models`.
pub fn with_model<R>(
    state: &WorkspaceState,
    name: &str,
    f: impl FnOnce(&Uri, &Model) -> R,
) -> Option<R> {
    let uri = state.model_index.get(name)?.uri.clone();
    let models = state.file_models.get(&uri)?;
    let model = models.iter().find(|m| m.name == name)?;
    Some(f(&uri, model))
}

/// [`with_model`] for the model owning ORM table `table`.
pub fn with_table_model<R>(
    state: &WorkspaceState,
    table: &str,
    f: impl FnOnce(&Uri, &Model) -> R,
) -> Option<R> {
    let name = state.table_index.get(table)?.clone();
    with_model(state, &name, f)
}

/// A dotted string literal at `r` narrowed to the content after its last dot: `User` of
/// `"models.user.User"`. Anything else (no dot, not a plain single-line string) comes back
/// unchanged.
pub fn last_segment(source: &str, r: Range) -> Range {
    let Some(c) = crate::parsing::python::content_range(source, r) else {
        return r;
    };
    let dot = source
        .lines()
        .nth(c.start_line as usize)
        .and_then(|l| l.get(c.start_col as usize..c.end_col as usize))
        .and_then(|t| t.rfind('.'));
    match dot {
        Some(d) => Range {
            start_col: c.start_col + d as u32 + 1,
            ..c
        },
        None => r,
    }
}

// ── Migration sites (F17) ─────────────────────────────────────────────────────

/// A revision id string under the caret in a migration.
pub struct RevisionSite {
    pub id: String,
    pub range: crate::model::types::Range,
    /// The migration's own `revision` literal (the definition) rather than a pointer to one.
    pub own: bool,
}

/// `r` narrowed to the string content (no quotes) using `uri`'s source. Extractors differ on
/// whether a literal's range includes its quotes; a range that is not a plain string literal, or
/// whose source is not indexed, is returned unchanged.
pub fn content_of(
    state: &WorkspaceState,
    uri: &Uri,
    r: crate::model::types::Range,
) -> crate::model::types::Range {
    state
        .file_sources
        .get(uri)
        .and_then(|s| crate::parsing::python::content_range(&s, r))
        .unwrap_or(r)
}

/// The revision string at `pos`: the migration's own `revision`, a `down_revision` member or a
/// `depends_on` member. `contains` decides containment (callers differ on the end boundary).
/// Ranges cover the string content.
pub fn revision_site(
    state: &WorkspaceState,
    uri: &Uri,
    mf: &MigrationFile,
    pos: Position,
    contains: fn(Position, crate::model::types::Range) -> bool,
) -> Option<RevisionSite> {
    if let (Some(id), Some(range)) = (&mf.revision, mf.revision_range) {
        let range = content_of(state, uri, range);
        if contains(pos, range) {
            return Some(RevisionSite {
                id: id.clone(),
                range,
                own: true,
            });
        }
    }
    mf.down_revision_refs
        .iter()
        .chain(&mf.depends_on_refs)
        .map(|r| (r, content_of(state, uri, r.range)))
        .find(|(_, range)| contains(pos, *range))
        .map(|(r, range)| RevisionSite {
            id: r.id.clone(),
            range,
            own: false,
        })
}

/// Range of the `revision = "…"` literal's content in migration `uri`.
pub fn revision_literal(state: &WorkspaceState, uri: &Uri) -> Option<crate::model::types::Range> {
    let range = state.migration_files.get(uri)?.revision_range?;
    Some(content_of(state, uri, range))
}

/// Every column-name string of an op call: the `Column("x")`/column argument, the
/// `create_table` / batch `add_column` columns, and `alter_column`'s `new_column_name`.
pub fn op_column_mentions(
    op: &OpCall,
) -> impl Iterator<Item = (&str, crate::model::types::Range)> + '_ {
    op.column_name
        .iter()
        .map(|c| (c.name.as_str(), c.range))
        .chain(op.columns.iter().map(|c| (c.name.as_str(), c.range)))
        .chain(
            op.new_column_name
                .iter()
                .map(|c| (c.name.as_str(), c.range)),
        )
}

// ── Head-set computation ──────────────────────────────────────────────────────

/// Map every head revision to all heads of its own migration history (itself included, sorted).
///
/// A head is a revision that no other file lists as a `down_revision` parent. A head's history is
/// the directory of the base revision it descends from, so separate Alembic environments — one
/// `version_locations` directory each — keep one head apiece.
pub fn compute_head_set(state: &WorkspaceState) -> HashMap<String, Vec<String>> {
    let mut all_parents: HashSet<String> = HashSet::new();
    let mut first_parent: HashMap<String, String> = HashMap::new();
    for mf in state.migration_files.iter() {
        let parents: &[String] = match &mf.down_revision {
            DownRevision::None => &[],
            DownRevision::Single(p) => std::slice::from_ref(p),
            DownRevision::Multiple(ps) => ps,
        };
        all_parents.extend(parents.iter().cloned());
        if let (Some(rev), Some(p)) = (&mf.revision, parents.first()) {
            first_parent.insert(rev.clone(), p.clone());
        }
    }
    let uris: HashMap<String, Uri> = state
        .revision_index
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();

    let mut by_base_dir: HashMap<&str, Vec<String>> = HashMap::new();
    for head in uris.keys().filter(|r| !all_parents.contains(*r)) {
        // Follow first parents down to the base; the step cap stops a cyclic chain.
        let mut base = head;
        for _ in 0..uris.len() {
            match first_parent.get(base).filter(|p| uris.contains_key(*p)) {
                Some(p) => base = p,
                None => break,
            }
        }
        let dir = uris[base]
            .path()
            .as_str()
            .rsplit_once('/')
            .map_or("", |(d, _)| d);
        by_base_dir.entry(dir).or_default().push(head.clone());
    }

    let mut heads = HashMap::new();
    for mut lineage in by_base_dir.into_values() {
        lineage.sort(); // deterministic message
        for rev in &lineage {
            heads.insert(rev.clone(), lineage.clone());
        }
    }
    heads
}
