//! Read-only workspace queries shared by several features (E02 REQ-FOLD-03, E16 REQ-CONV-09).
//!
//! Features never import each other; helpers two features need live here, below `features/`.

use std::{
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};

use tower_lsp_server::ls_types::{self, Position, Uri};
use tree_sitter::{Node, Tree};

use crate::{
    alembic::{DownRevision, MigrationFile, OpCall, TableRef},
    model::types::{
        AssociationProxy, Column, CoreTable, CoreTableColumn, ForeignKeyRef, Mixin, Model, Range,
        Relationship,
    },
    parsing::{
        extractor::build_symbol_table,
        python::{content_range, node_text, ts_range},
    },
    state::{WorkspaceState, short_name},
};

// ── Closed vocabularies ───────────────────────────────────────────────────────

/// `relationship(lazy=...)` loading strategies with their descriptions.
pub const LAZY_VALUES: &[(&str, &str)] = &[
    ("select", "Load on first access (default)"),
    ("immediate", "Load immediately, with the parent row"),
    ("joined", "Eager load via JOIN"),
    ("subquery", "Eager load via subquery"),
    ("selectin", "Eager load via SELECT IN"),
    ("raise", "Raise on access"),
    ("raise_on_sql", "Raise only when SQL is emitted"),
    ("write_only", "Write-only collection (SA 2.0)"),
    ("dynamic", "Dynamic query (SA 1.x legacy)"),
    ("noload", "Never load"),
];

/// `relationship(cascade=...)` tokens (and common combinations) with their descriptions.
pub const CASCADE_TOKENS: &[(&str, &str)] = &[
    ("save-update", "Cascade save/update"),
    ("merge", "Cascade merge"),
    ("expunge", "Cascade expunge"),
    ("delete", "Cascade delete"),
    ("delete-orphan", "Cascade delete orphans"),
    ("refresh-expire", "Cascade refresh/expire"),
    ("all", "All standard cascades"),
    ("none", "No cascades"),
    (
        "all, delete-orphan",
        "All + orphan deletion (common combination)",
    ),
    ("save-update, merge", "Default subset"),
];

// ── Shared geometry and module-path helpers ───────────────────────────────────

/// `r` as an LSP range; columns stay bytes (`server.rs` converts encodings).
pub fn lsp_range(r: Range) -> ls_types::Range {
    ls_types::Range {
        start: Position {
            line: r.start_line,
            character: r.start_col,
        },
        end: Position {
            line: r.end_line,
            character: r.end_col,
        },
    }
}

/// End-inclusive containment: a caret directly after an identifier still counts as on it.
pub fn pos_in(r: Range, pos: Position) -> bool {
    (r.start_line, r.start_col) <= (pos.line, pos.character)
        && (pos.line, pos.character) <= (r.end_line, r.end_col)
}

/// `outer` covers all of `inner`.
pub fn contains(outer: Range, inner: Range) -> bool {
    start(outer) <= start(inner) && end(inner) <= end(outer)
}

/// Path components as module segments: `.py` dropped, a package's `__init__` dropped.
fn module_segments<'p>(components: impl Iterator<Item = &'p std::ffi::OsStr>) -> Vec<String> {
    let mut segs: Vec<String> = components
        .map(|c| c.to_string_lossy().into_owned())
        .collect();
    if let Some(last) = segs.last_mut() {
        if let Some(stem) = last.strip_suffix(".py") {
            *last = stem.to_string();
        }
    }
    if segs.last().is_some_and(|s| s == "__init__") {
        segs.pop();
    }
    segs
}

/// Module path segments of a file from its URI path: directories + stem, `.py` dropped,
/// `__init__` stem dropped. Absolute (from filesystem root); empty for a non-file URI.
pub fn file_module_segments(file: &Uri) -> Vec<String> {
    let Some(path) = file.to_file_path() else {
        return Vec::new();
    };
    module_segments(path.components().filter_map(|c| match c {
        std::path::Component::Normal(s) => Some(s),
        _ => None,
    }))
}

/// Importable module path of `file` relative to the outermost root containing it. A `src` segment
/// is dropped (src layout) unless that `src` directory is itself a package (its `__init__.py` is
/// indexed in `state`), in which case it is part of the import path. `None` when outside every root.
pub fn root_module_segments(
    file: &Uri,
    roots: &[Uri],
    state: &WorkspaceState,
) -> Option<Vec<String>> {
    let path = file.to_file_path()?;
    let (root, rel) = roots
        .iter()
        .filter_map(|r| r.to_file_path())
        .filter_map(|root| {
            let rel = path.strip_prefix(root.as_ref()).ok()?.to_path_buf();
            Some((root.into_owned(), rel))
        })
        .max_by_key(|(_, rel)| rel.components().count())?;
    let mut segs = module_segments(rel.components().map(|c| c.as_os_str()));
    // Directory components only: the last component is the file itself.
    let dirs = rel.components().count().saturating_sub(1);
    let drop_through = (0..segs.len().min(dirs)).rev().find(|&i| {
        // `segs[i]` is the i-th component of `rel`: module_segments only rewrites the last one.
        segs[i] == "src" && {
            let src_dir = root.join(rel.components().take(i + 1).collect::<std::path::PathBuf>());
            let is_package = Uri::from_file_path(src_dir.join("__init__.py"))
                .is_some_and(|init| state.file_sources.contains_key(&init));
            !is_package
        }
    });
    if let Some(i) = drop_through {
        segs.drain(..=i);
    }
    Some(segs)
}

/// `file` is a package's `__init__.py`.
fn is_init(file: &Uri) -> bool {
    file.to_file_path()
        .is_some_and(|p| p.file_name().is_some_and(|f| f == "__init__.py"))
}

/// The module `from <module> import ...` written in `importer` is the file `target`. `module`
/// keeps its leading dots (the relative level, resolved against the importer's package).
/// Absolute modules match a path suffix (source roots are unknown).
pub fn module_is(importer: &Uri, module: &str, target: &Uri) -> bool {
    let name = module.trim_start_matches('.');
    let level = module.len() - name.len();
    let segs: Vec<&str> = name.split('.').filter(|s| !s.is_empty()).collect();
    let target = file_module_segments(target);
    if level == 0 {
        return !segs.is_empty()
            && target.len() >= segs.len()
            && target[target.len() - segs.len()..]
                .iter()
                .zip(&segs)
                .all(|(a, b)| a == b);
    }
    // One dot is the importer's own package, each further dot its parent.
    let mut want = file_module_segments(importer);
    if !is_init(importer) {
        want.pop();
    }
    if level - 1 > want.len() {
        return false;
    }
    want.truncate(want.len() - (level - 1));
    want.extend(segs.iter().map(|s| (*s).to_string()));
    want == target
}

/// `from <module> import <name>` written in `importer` gets the class `name` declared in
/// `model_uri`: the module is that file, or a package whose `__init__.py` re-exports it.
pub fn import_reaches(
    state: &WorkspaceState,
    importer: &Uri,
    module: &str,
    name: &str,
    model_uri: &Uri,
) -> bool {
    if module_is(importer, module, model_uri) {
        return true;
    }
    let inits: Vec<Uri> = state
        .file_sources
        .iter()
        .map(|e| e.key().clone())
        .filter(|k| is_init(k) && module_is(importer, module, k))
        .collect();
    inits.iter().any(|init| {
        let Some(tree) = state.tree_for(init) else {
            return false;
        };
        let Some(src) = state.file_sources.get(init) else {
            return false;
        };
        let root = tree.root_node();
        let mut c = root.walk();
        // The last top-level `from ... import` of `name` is what the package exports.
        let binding = root
            .named_children(&mut c)
            .filter(|s| s.kind() == "import_from_statement")
            .filter_map(|s| build_symbol_table(s, src.as_bytes()).bindings.remove(name))
            .last();
        binding.is_some_and(|b| b.name == name && module_is(init, &b.module, model_uri))
    })
}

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

/// Map every revision id that more than one migration file declares to those files' URIs (sorted).
///
/// Alembic keeps only the last file it loads for a duplicated id, so the other file silently drops
/// out of the history. Revisions declared exactly once are absent from the map.
pub fn compute_duplicate_revisions(state: &WorkspaceState) -> HashMap<String, Vec<Uri>> {
    let mut definers: HashMap<String, Vec<Uri>> = HashMap::new();
    for entry in state.migration_files.iter() {
        if let Some(rev) = &entry.value().revision {
            definers
                .entry(rev.clone())
                .or_default()
                .push(entry.key().clone());
        }
    }
    definers.retain(|_, uris| uris.len() > 1);
    for uris in definers.values_mut() {
        uris.sort_by(|a, b| a.as_str().cmp(b.as_str())); // deterministic message
    }
    definers
}

// ── Reference sites (string intelligence) ─────────────────────────────────────

/// What a reference site names, resolved against the live index.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SiteTarget {
    /// ORM class name.
    Model(String),
    /// A table with no ORM model (Core `Table(...)`).
    Table(String),
    /// Attribute name on the model the site resolves to.
    Column {
        model: String,
        attr: String,
    },
    Relationship {
        model: String,
        attr: String,
    },
    CoreColumn {
        table: String,
        column: String,
    },
    Revision(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiteKind {
    Model,
    Table,
    Column,
    Relationship,
    Revision,
    Keyword,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefSite {
    /// Byte columns: exactly the name (`users` half, `id` half, `User`).
    pub range: Range,
    pub kind: SiteKind,
    /// `None` = unresolved (Keyword sites are always `None`).
    pub target: Option<SiteTarget>,
    /// The whole dotted reference holding the site (`users.id`, `Post.created_at`), when larger
    /// than `range`.
    pub chain: Option<Range>,
    /// Content range (no quotes) of the enclosing string literal; `None` for identifier sites.
    pub literal: Option<Range>,
    /// Class/column/relationship name, `__tablename__` value, `mapped_column("db")` name, Core
    /// `Table("t")`/`Column("c")` name, the migration's own `revision`.
    pub declaration: bool,
}

/// Every reference site in `uri` (model, mixin, Core-table and migration facts plus on-demand tree
/// scans), sorted by range start, non-overlapping. Empty when the file is not indexed.
pub fn file_sites(uri: &Uri, state: &WorkspaceState) -> Vec<RefSite> {
    // Clone this file's facts and release every guard first: resolving a site re-locks the same
    // maps (`with_model`), which deadlocks against a waiting writer if a guard is still held.
    let Some(source) = state.file_sources.get(uri).map(|s| s.value().clone()) else {
        return Vec::new();
    };
    let models = state
        .file_models
        .get(uri)
        .map(|m| m.value().clone())
        .unwrap_or_default();
    let mixins = state
        .file_mixins
        .get(uri)
        .map(|m| m.value().clone())
        .unwrap_or_default();
    let core = state
        .file_facts
        .get(uri)
        .map(|f| f.core_tables.clone())
        .unwrap_or_default();
    // Held, not cloned: resolving never re-locks `migration_files`.
    let migration = state.migration_files.get(uri);
    // Tree scans only find sites in model, mixin and Core-table files.
    let tree = if models.is_empty() && mixins.is_empty() && core.is_empty() {
        None
    } else {
        state.tree_for(uri)
    };

    let r = Resolver::new(state, uri);
    let mut c = Collector::new(&source);
    for m in &models {
        c.model_sites(&r, m);
    }
    for m in &mixins {
        c.mixin_sites(&r, m);
    }
    c.core_table_sites(&r, &core);
    if let Some(mf) = &migration {
        c.migration_sites(&r, mf.value());
    }
    if let Some(tree) = &tree {
        c.tree_sites(&r, tree, &models, &mixins, &core);
    }
    c.finish()
}

/// A column or relationship found on a model, before its declaring class is known.
struct Found {
    kind: SiteKind,
    name: String,
    /// File the attribute was copied from, when it is not the model's own.
    origin: Option<Uri>,
    /// Where the attribute is declared; the innermost class holding it is the declarer.
    at: Range,
}

/// Column `attr` (attribute name only), else relationship `attr`, declared or inherited by `m`.
fn found_on(m: &Model, attr: &str) -> Option<Found> {
    if let Some(c) = m.column(attr) {
        return Some(Found {
            kind: SiteKind::Column,
            name: c.name.clone(),
            origin: c.origin.clone(),
            at: c.name_range,
        });
    }
    m.relationship(attr).map(|rel| Found {
        kind: SiteKind::Relationship,
        name: rel.name.clone(),
        origin: rel.origin.clone(),
        at: rel.name_range,
    })
}

/// A foreign key's target as [`WorkspaceState::resolve_fk`] found it.
struct FkHit {
    /// Model owning the table: the model mapping it, or the class named in attribute form.
    table_model: String,
    /// The column: file and name of its declaring class (an STI subclass may differ from
    /// `table_model`), and the column itself.
    column: Option<(Uri, String, Found)>,
}

/// File → (range, name) of every model and mixin, sorted by start.
type ClassRanges = HashMap<Uri, Rc<Vec<(Range, String)>>>;
/// (table, column, attribute form) → the FK resolution, memoised per call.
type FkCache = HashMap<(String, String, bool), Option<Rc<FkHit>>>;
/// Table name → the model a string-form FK or DB-name lookup to it lands on, memoised per call.
type FkOwners = HashMap<String, Option<Rc<FkOwner>>>;

/// The model a string-form lookup of a table lands on.
struct FkOwner {
    uri: Uri,
    name: String,
    /// Position in the file's model list.
    at: Option<usize>,
    /// Class ranges of the owner's file.
    classes: Rc<Vec<(Range, String)>>,
    /// Table-less subclasses, found on the first column the model lacks.
    subs: OnceCell<Vec<(Uri, String)>>,
    /// Whether no column of the model has a `table_key`.
    plain: OnceCell<bool>,
}

impl FkOwner {
    fn plain(&self, model: &Model) -> bool {
        *self
            .plain
            .get_or_init(|| model.all_columns().all(|c| c.table_key.is_none()))
    }
}

/// How a column probe of a table's model ended.
enum Probe {
    /// The column, declared in the owner's own file.
    Hit(SiteTarget),
    /// The column, declared elsewhere: file and class it is found on, attribute name, range.
    Far(Uri, String, String, Range),
    /// The model has no such column (no table keys, no subclasses: the key lookup is exact).
    Miss,
    /// Not decidable from the key lookup alone (miss, or a column with a distinct table key).
    Slow,
}

/// Resolves names against the workspace index. Holds no guard between calls; the Core-table
/// catalogue, per-file model positions and class ranges and foreign-key resolutions are built
/// once per call and reused by every site.
struct Resolver<'a> {
    state: &'a WorkspaceState,
    /// The file whose sites are collected.
    file: &'a Uri,
    /// Core table name → its column names, over every indexed file.
    core: OnceCell<HashMap<String, HashSet<String>>>,
    /// File → model name → position in that file's `file_models` entry.
    positions: RefCell<HashMap<Uri, Rc<HashMap<String, usize>>>>,
    /// File → (range, name) of every model and mixin, sorted by start.
    classes: RefCell<ClassRanges>,
    fks: RefCell<FkCache>,
    fk_owners: RefCell<FkOwners>,
    /// The last table asked for: a migration op names one table for all its columns.
    last_owner: RefCell<Option<(String, Option<Rc<FkOwner>>)>>,
}

impl<'a> Resolver<'a> {
    fn new(state: &'a WorkspaceState, file: &'a Uri) -> Self {
        Self {
            state,
            file,
            core: OnceCell::new(),
            positions: RefCell::new(HashMap::new()),
            classes: RefCell::new(HashMap::new()),
            fks: RefCell::new(HashMap::new()),
            fk_owners: RefCell::new(HashMap::new()),
            last_owner: RefCell::new(None),
        }
    }

    fn core(&self) -> &HashMap<String, HashSet<String>> {
        self.core.get_or_init(|| {
            let mut map: HashMap<String, HashSet<String>> = HashMap::new();
            for facts in self.state.file_facts.iter() {
                for t in &facts.core_tables {
                    map.entry(t.name.clone())
                        .or_default()
                        .extend(t.columns.iter().map(|c| c.name.clone()));
                }
            }
            map
        })
    }

    fn positions(&self, uri: &Uri) -> Option<Rc<HashMap<String, usize>>> {
        if let Some(p) = self.positions.borrow().get(uri) {
            return Some(p.clone());
        }
        let mut map: HashMap<String, usize> = HashMap::new();
        for (i, m) in self.state.file_models.get(uri)?.iter().enumerate() {
            map.entry(m.name.clone()).or_insert(i);
        }
        let map = Rc::new(map);
        self.positions.borrow_mut().insert(uri.clone(), map.clone());
        Some(map)
    }

    /// [`with_model`] with the position inside the file looked up in a per-call hash map.
    fn with_model<R>(&self, name: &str, f: impl FnOnce(&Uri, &Model) -> R) -> Option<R> {
        let uri = self.state.model_index.get(name)?.uri.clone();
        let idx = *self.positions(&uri)?.get(name)?;
        let models = self.state.file_models.get(&uri)?;
        let model = models.get(idx).filter(|m| m.name == name)?;
        Some(f(&uri, model))
    }

    fn classes(&self, uri: &Uri) -> Rc<Vec<(Range, String)>> {
        if let Some(c) = self.classes.borrow().get(uri) {
            return c.clone();
        }
        let mut all: Vec<(Range, String)> = Vec::new();
        if let Some(ms) = self.state.file_models.get(uri) {
            all.extend(ms.iter().map(|m| (m.full_range, m.name.clone())));
        }
        if let Some(ms) = self.state.file_mixins.get(uri) {
            all.extend(ms.iter().map(|m| (m.full_range, m.name.clone())));
        }
        all.sort_by_key(|(r, _)| start(*r));
        let all = Rc::new(all);
        self.classes.borrow_mut().insert(uri.clone(), all.clone());
        all
    }

    /// The class that declares an attribute written at `at`: the innermost class of its file
    /// (`origin` when copied from another file, else the model's own) holding that range; the
    /// model itself when none does.
    fn declarer(&self, model_uri: &Uri, model: &str, origin: Option<&Uri>, at: Range) -> String {
        declarer_in(&self.classes(origin.unwrap_or(model_uri)), model, at)
    }

    fn found_target(&self, uri: &Uri, model: &str, f: Found) -> (SiteKind, SiteTarget) {
        let owner = self.declarer(uri, model, f.origin.as_ref(), f.at);
        let target = match f.kind {
            SiteKind::Relationship => SiteTarget::Relationship {
                model: owner,
                attr: f.name,
            },
            _ => SiteTarget::Column {
                model: owner,
                attr: f.name,
            },
        };
        (f.kind, target)
    }

    fn model(&self, name: &str) -> Option<SiteTarget> {
        self.state
            .model_index
            .contains_key(name)
            .then(|| SiteTarget::Model(name.to_string()))
    }

    /// The ORM model mapping `table`, else the Core table of that name.
    fn table(&self, table: &str) -> Option<SiteTarget> {
        let t = short_name(table);
        let model = self.state.table_index.get(t).map(|m| m.value().clone());
        match model {
            Some(m) => Some(SiteTarget::Model(m)),
            None => self
                .core()
                .contains_key(t)
                .then(|| SiteTarget::Table(t.to_string())),
        }
    }

    /// Column (attribute name) or relationship `attr` of model `model`, declared on it or
    /// reached through its mapped ancestors; the target names the declaring class.
    fn member(&self, model: &str, attr: &str) -> (SiteKind, Option<SiteTarget>) {
        unpack(self.member_walk(model, attr, &mut Vec::new()))
    }

    fn member_walk(
        &self,
        model: &str,
        attr: &str,
        seen: &mut Vec<String>,
    ) -> Option<(SiteKind, SiteTarget)> {
        if seen.iter().any(|s| s == model) {
            return None;
        }
        seen.push(model.to_string());
        let (uri, found, bases) = self.with_model(model, |u, m| {
            (u.clone(), found_on(m, attr), m.bases.clone())
        })?;
        match found {
            Some(f) => Some(self.found_target(&uri, model, f)),
            None => bases
                .iter()
                .find_map(|b| self.member_walk(short_name(b), attr, seen)),
        }
    }

    /// [`Resolver::member`] for a model of the file being collected, held by reference.
    fn member_of(&self, m: &Model, attr: &str) -> (SiteKind, Option<SiteTarget>) {
        let mut seen = vec![m.name.clone()];
        let hit = match found_on(m, attr) {
            Some(f) => Some(self.found_target(self.file, &m.name, f)),
            None => m
                .bases
                .iter()
                .find_map(|b| self.member_walk(short_name(b), attr, &mut seen)),
        };
        unpack(hit)
    }

    /// [`WorkspaceState::resolve_fk`], the single source of truth for FK targets, memoised.
    fn resolve_fk(&self, table: &str, column: &str, attribute: bool) -> Option<Rc<FkHit>> {
        let key = (table.to_string(), column.to_string(), attribute);
        if let Some(hit) = self.fks.borrow().get(&key) {
            return hit.clone();
        }
        let hit = self
            .state
            .resolve_fk_with(table, column, attribute, |_, model, col| {
                let column = col.map(|(uri, owner, c)| {
                    let found = Found {
                        kind: SiteKind::Column,
                        name: c.name.clone(),
                        origin: c.origin.clone(),
                        at: c.name_range,
                    };
                    (uri.clone(), owner.to_string(), found)
                });
                Rc::new(FkHit {
                    table_model: model.name.clone(),
                    column,
                })
            });
        self.fks.borrow_mut().insert(key, hit.clone());
        hit
    }

    /// The column of an FK hit, named by its declaring class.
    fn hit_column(&self, hit: &FkHit) -> Option<SiteTarget> {
        let (uri, owner, f) = hit.column.as_ref()?;
        let model = self.declarer(uri, owner, f.origin.as_ref(), f.at);
        Some(SiteTarget::Column {
            model,
            attr: f.name.clone(),
        })
    }

    /// [`WorkspaceState::fk_table_owner`], memoised: every column of a table shares it.
    fn fk_owner(&self, table: &str) -> Option<Rc<FkOwner>> {
        if let Some((t, owner)) = &*self.last_owner.borrow() {
            if t == table {
                return owner.clone();
            }
        }
        let cached = self.fk_owners.borrow().get(table).cloned();
        let owner = cached.unwrap_or_else(|| {
            let owner = self.state.fk_table_owner(table).map(|(uri, name)| {
                let at = self.positions(&uri).and_then(|p| p.get(&name).copied());
                let classes = self.classes(&uri);
                Rc::new(FkOwner {
                    uri,
                    name,
                    at,
                    classes,
                    subs: OnceCell::new(),
                    plain: OnceCell::new(),
                })
            });
            self.fk_owners
                .borrow_mut()
                .insert(table.to_string(), owner.clone());
            owner
        });
        *self.last_owner.borrow_mut() = Some((table.to_string(), owner.clone()));
        owner
    }

    /// Column with DB name `column` of the table `table` (its model, else its Core table). A
    /// migration or DDL string names the database column, never its attribute key.
    fn table_column(&self, table: &str, column: &str) -> Option<SiteTarget> {
        let Some(owner) = self.fk_owner(table) else {
            return self.core_column(table, column);
        };
        // Look the column up by key without copying the model; only a plain column whose DB
        // name is `column` is answered here, anything else takes the exact DB-name lookup.
        let subs = || {
            owner
                .subs
                .get_or_init(|| self.state.sti_subclasses(&owner.name))
        };
        let probe = self.state.resolve_fk_in(
            &owner.uri,
            &owner.name,
            owner.at,
            column,
            subs,
            |_, model, col| match col {
                Some((cu, class, c))
                    if c.table_key.is_none() && c.db_name() == column && owner.plain(model) =>
                {
                    if *cu == owner.uri {
                        Probe::Hit(SiteTarget::Column {
                            model: declarer_in(&owner.classes, class, c.name_range),
                            attr: c.name.clone(),
                        })
                    } else {
                        Probe::Far(cu.clone(), class.to_string(), c.name.clone(), c.name_range)
                    }
                }
                None if owner.subs.get().is_some_and(|s| s.is_empty()) && owner.plain(model) => {
                    Probe::Miss
                }
                _ => Probe::Slow,
            },
        );
        match probe {
            Some(Probe::Hit(target)) => return Some(target),
            Some(Probe::Miss) => return None,
            Some(Probe::Far(uri, class, attr, at)) => {
                let model = self.declarer(&uri, &class, None, at);
                return Some(SiteTarget::Column { model, attr });
            }
            _ => {}
        }
        if let Some(target) = self.state.resolve_db_column(table, column) {
            let c = target.column?;
            let model = self.declarer(
                &c.uri,
                &c.owner,
                c.column.origin.as_ref(),
                c.column.name_range,
            );
            return Some(SiteTarget::Column {
                model,
                attr: c.column.name,
            });
        }
        self.core_column(table, column)
    }

    /// Column `column` of the Core table `table`.
    fn core_column(&self, table: &str, column: &str) -> Option<SiteTarget> {
        let t = short_name(table);
        self.core()
            .get(t)
            .is_some_and(|cols| cols.contains(column))
            .then(|| SiteTarget::CoreColumn {
                table: t.to_string(),
                column: column.to_string(),
            })
    }

    /// Targets of a foreign key's table and column halves, resolved by
    /// [`WorkspaceState::resolve_fk`], falling back to a Core table.
    fn fk(&self, fk: &ForeignKeyRef) -> (Option<SiteTarget>, Option<SiteTarget>) {
        if let Some(hit) = self.resolve_fk(&fk.table, &fk.column, fk.attribute) {
            return (
                Some(SiteTarget::Model(hit.table_model.clone())),
                self.hit_column(&hit),
            );
        }
        let t = short_name(&fk.table);
        match self.core().get(t) {
            Some(cols) => (
                Some(SiteTarget::Table(t.to_string())),
                cols.contains(&fk.column).then(|| SiteTarget::CoreColumn {
                    table: t.to_string(),
                    column: fk.column.clone(),
                }),
            ),
            None => (None, None),
        }
    }

    fn revision(&self, id: &str) -> Option<SiteTarget> {
        self.state
            .revision_index
            .contains_key(id)
            .then(|| SiteTarget::Revision(id.to_string()))
    }
}

/// A member hit as (kind, target); a miss is an unresolved column site.
fn unpack(hit: Option<(SiteKind, SiteTarget)>) -> (SiteKind, Option<SiteTarget>) {
    hit.map_or((SiteKind::Column, None), |(k, t)| (k, Some(t)))
}

/// [`Resolver::declarer`] over the class ranges of the file the attribute was declared in.
fn declarer_in(classes: &[(Range, String)], model: &str, at: Range) -> String {
    let i = classes.partition_point(|(r, _)| start(*r) <= start(at));
    classes[..i]
        .iter()
        .rev()
        .find(|(r, _)| contains(*r, at))
        .map_or_else(|| model.to_string(), |(_, n)| n.clone())
}

fn start(r: Range) -> (u32, u32) {
    (r.start_line, r.start_col)
}

fn end(r: Range) -> (u32, u32) {
    (r.end_line, r.end_col)
}

/// From the start of `a` to the end of `b`.
fn span(a: Range, b: Range) -> Range {
    Range {
        start_line: a.start_line,
        start_col: a.start_col,
        end_line: b.end_line,
        end_col: b.end_col,
    }
}

/// Columns a single-line range covers; a multi-line range is wider than any single-line one.
fn width(r: Range) -> u32 {
    if r.start_line == r.end_line {
        r.end_col.saturating_sub(r.start_col)
    } else {
        u32::MAX
    }
}

/// `pkg.mod.User`-style text: dot-separated Python identifiers.
fn is_dotted_ident(s: &str) -> bool {
    !s.is_empty()
        && s.split('.').all(|seg| {
            let mut cs = seg.chars();
            cs.next().is_some_and(|c| c == '_' || c.is_alphabetic())
                && cs.all(|c| c == '_' || c.is_alphanumeric())
        })
}

/// `r` (holding `text`) narrowed to the segment after the last dot.
fn last_dotted(r: Range, text: &str) -> Range {
    match text.rfind('.') {
        Some(d) => Range {
            start_col: r.start_col + d as u32 + 1,
            ..r
        },
        None => r,
    }
}

/// Depth-first pre-order walk of `root`'s subtree; `f` gets each node with its ancestors,
/// outermost first (`Node::parent` re-descends from the root, so it is not used per node).
fn walk<'t>(root: Node<'t>, mut f: impl FnMut(Node<'t>, &[Node<'t>])) {
    let mut cursor = root.walk();
    let mut ancestors: Vec<Node<'t>> = Vec::new();
    loop {
        let node = cursor.node();
        f(node, &ancestors);
        if cursor.goto_first_child() {
            ancestors.push(node);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
            ancestors.pop();
        }
    }
}

/// Positional arguments of a call node.
fn positional(call: Node<'_>) -> Vec<Node<'_>> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut c = args.walk();
    args.named_children(&mut c)
        .filter(|a| !matches!(a.kind(), "keyword_argument" | "comment"))
        .collect()
}

/// The value of keyword argument `name` of a call node.
fn kwarg<'t>(call: Node<'t>, name: &str, src: &[u8]) -> Option<Node<'t>> {
    let args = call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let found = args
        .named_children(&mut c)
        .filter(|a| a.kind() == "keyword_argument")
        .find(|a| {
            a.child_by_field_name("name")
                .is_some_and(|n| node_text(n, src) == name)
        });
    found.and_then(|a| a.child_by_field_name("value"))
}

/// Call names whose arguments the tree scan reads.
const SCANNED_CALLS: &[&str] = &[
    "mapped_column",
    "Column",
    "relationship",
    "relation",
    "association_proxy",
    "validates",
];

/// What one walk of a file's parse tree finds, kept by [`WorkspaceState::tree_scan`] while the
/// source is unchanged: it depends on the source alone.
pub struct TreeScan {
    /// Forward-reference strings in annotations.
    strings: Vec<Range>,
    /// `__tablename__ = "..."` values.
    tablenames: Vec<Range>,
    /// Scanned calls: canonical callee name and pre-order index of the call node in the tree.
    calls: Vec<(&'static str, usize)>,
}

impl TreeScan {
    fn of(tree: &Tree, src: &[u8]) -> Self {
        // Import aliases (`mapped_column as mc`, `sqlalchemy.orm.relationship`) resolve to the
        // canonical callee name before matching.
        let sym = build_symbol_table(tree.root_node(), src);
        let mut scan = Self {
            strings: Vec::new(),
            tablenames: Vec::new(),
            calls: Vec::new(),
        };
        // Kind ids compare as integers; matching `kind()` text on every node is the hot cost.
        let lang = tree.language();
        let string_id = lang.id_for_node_kind("string", true);
        let call_id = lang.id_for_node_kind("call", true);
        let assignment_id = lang.id_for_node_kind("assignment", true);
        let field = |name: &str| lang.field_id_for_name(name).map(|id| id.get());
        let (function_f, left_f, right_f) = (field("function"), field("left"), field("right"));
        let mut index = 0usize;
        walk(tree.root_node(), |n, ancestors| {
            let at = index;
            index += 1;
            let id = n.kind_id();
            if id == string_id {
                if is_forward_ref(n, ancestors, src) {
                    scan.strings.push(ts_range(n));
                }
            } else if id == call_id {
                let callee = function_f
                    .and_then(|id| n.child_by_field_id(id))
                    .map_or("", |f| node_text(f, src));
                let resolved = sym.resolve(callee);
                let name = short_name(resolved.as_deref().unwrap_or(callee));
                if let Some(scanned) = SCANNED_CALLS.iter().find(|c| **c == name) {
                    // The column and relationship scans read string arguments only, and most
                    // calls have none: skip those without a quote anywhere in their text.
                    let reads_strings_only = matches!(
                        *scanned,
                        "mapped_column" | "Column" | "relationship" | "relation"
                    );
                    if !reads_strings_only || call_has_quote(n, src) {
                        scan.calls.push((*scanned, at));
                    }
                }
            } else if id == assignment_id {
                let is_tablename = left_f
                    .and_then(|id| n.child_by_field_id(id))
                    .is_some_and(|l| node_text(l, src) == "__tablename__");
                if let Some(rhs) = right_f
                    .and_then(|id| n.child_by_field_id(id))
                    .filter(|v| is_tablename && v.kind_id() == string_id)
                {
                    scan.tablenames.push(ts_range(rhs));
                }
            }
        });
        scan
    }
}

/// Accumulates the sites of one file.
struct Collector<'s> {
    src: &'s str,
    /// Byte offset of every line start.
    starts: Vec<usize>,
    out: Vec<RefSite>,
}

impl<'s> Collector<'s> {
    fn new(src: &'s str) -> Self {
        let starts = std::iter::once(0)
            .chain(src.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            src,
            starts,
            out: Vec::new(),
        }
    }

    fn line(&self, n: u32) -> Option<&'s str> {
        let n = n as usize;
        let start = *self.starts.get(n)?;
        let end = self.starts.get(n + 1).map_or(self.src.len(), |e| e - 1);
        let line = self.src.get(start..end)?;
        Some(line.strip_suffix('\r').unwrap_or(line))
    }

    /// Source text of a single-line range.
    fn text(&self, r: Range) -> Option<&'s str> {
        if r.start_line != r.end_line {
            return None;
        }
        self.line(r.start_line)?
            .get(r.start_col as usize..r.end_col as usize)
    }

    /// Content range of the plain string literal `r` covers (node or content range), as
    /// [`content_range`] decides it.
    fn lit(&self, r: Range) -> Option<Range> {
        if r.start_line != r.end_line {
            return None;
        }
        let line = self.line(r.start_line)?;
        let on_line = Range {
            start_line: 0,
            end_line: 0,
            ..r
        };
        content_range(line, on_line).map(|c| Range {
            start_line: r.start_line,
            end_line: r.start_line,
            ..c
        })
    }

    fn push(
        &mut self,
        range: Range,
        kind: SiteKind,
        target: Option<SiteTarget>,
        literal: Option<Range>,
        chain: Option<Range>,
        declaration: bool,
    ) {
        if start(range) >= end(range) {
            return;
        }
        self.out.push(RefSite {
            range,
            kind,
            target,
            chain: chain.filter(|c| *c != range),
            literal,
            declaration,
        });
    }

    /// Sorted by start (narrowest first), resolved before unresolved on equal ranges; a site
    /// overlapping the previous kept one replaces it only when narrower.
    fn finish(mut self) -> Vec<RefSite> {
        self.out
            .sort_by_key(|s| (start(s.range), end(s.range), s.target.is_none()));
        let mut kept: Vec<RefSite> = Vec::with_capacity(self.out.len());
        for s in self.out {
            match kept.last_mut() {
                Some(last) if start(s.range) < end(last.range) => {
                    if width(s.range) < width(last.range) {
                        *last = s;
                    }
                }
                _ => kept.push(s),
            }
        }
        kept
    }

    // ── Fact-backed sites ────────────────────────────────────────────────────

    /// A class name declaration (model or mixin).
    fn class_sites(&mut self, name: &str, name_range: Range) {
        self.push(
            name_range,
            SiteKind::Model,
            Some(SiteTarget::Model(name.to_string())),
            None,
            None,
            true,
        );
    }

    fn model_sites(&mut self, r: &Resolver, m: &Model) {
        self.class_sites(&m.name, m.name_range);
        self.attribute_sites(
            r,
            &m.name,
            m.full_range,
            m.columns.values(),
            m.relationships.values(),
        );
        for ta in &m.table_args {
            for (name, &cr) in ta.columns.iter().zip(&ta.column_ranges) {
                let Some(lit) = self.lit(cr) else {
                    continue;
                };
                // Constraint strings name table columns (`table.c`), by DB name only.
                let target = m.column_by_db_name(name).map(|c| {
                    let owner = r.declarer(r.file, &m.name, c.origin.as_ref(), c.name_range);
                    SiteTarget::Column {
                        model: owner,
                        attr: c.name.clone(),
                    }
                });
                self.push(lit, SiteKind::Column, target, Some(lit), None, false);
            }
            for fk in &ta.referred_columns {
                self.fk_sites(r, fk);
            }
        }
    }

    fn mixin_sites(&mut self, r: &Resolver, m: &Mixin) {
        self.class_sites(&m.name, m.name_range);
        self.attribute_sites(
            r,
            &m.name,
            m.full_range,
            m.attributes.columns.values(),
            m.attributes.relationships.values(),
        );
    }

    /// Columns and relationships declared inside `own` (the class body): attributes copied
    /// from same-file bases are the base's sites.
    fn attribute_sites<'m>(
        &mut self,
        r: &Resolver,
        owner: &str,
        own: Range,
        columns: impl Iterator<Item = &'m Column>,
        relationships: impl Iterator<Item = &'m Relationship>,
    ) {
        for col in columns.filter(|c| contains(own, c.name_range)) {
            // An imperative `__table__` column is named by a string.
            let literal = self.lit(col.name_range);
            let target = SiteTarget::Column {
                model: owner.to_string(),
                attr: col.name.clone(),
            };
            let range = literal.unwrap_or(col.name_range);
            self.push(range, SiteKind::Column, Some(target), literal, None, true);
            if let Some(fk) = &col.foreign_key {
                self.fk_sites(r, fk);
            }
        }
        for rel in relationships.filter(|rel| contains(own, rel.name_range)) {
            let target = SiteTarget::Relationship {
                model: owner.to_string(),
                attr: rel.name.clone(),
            };
            self.push(
                rel.name_range,
                SiteKind::Relationship,
                Some(target),
                None,
                None,
                true,
            );
            self.relationship_sites(r, rel);
        }
    }

    /// Both halves of a verbatim FK reference; a string FK names a table, an attribute FK
    /// (`ForeignKey(User.id)`) a class.
    fn fk_sites(&mut self, r: &Resolver, fk: &ForeignKeyRef) {
        let Some((table_half, column_half)) = fk.halves else {
            return;
        };
        let literal = self.lit(fk.range);
        let (table, column) = r.fk(fk);
        let chain = Some(span(table_half, column_half));
        // `s.users.id`: the table half names `users`; the schema is not a site.
        let table_half = self
            .text(table_half)
            .map_or(table_half, |t| last_dotted(table_half, t));
        let table_kind = if literal.is_some() {
            SiteKind::Table
        } else {
            SiteKind::Model
        };
        self.push(table_half, table_kind, table, literal, chain, false);
        self.push(column_half, SiteKind::Column, column, literal, chain, false);
    }

    fn relationship_sites(&mut self, r: &Resolver, rel: &Relationship) {
        // Only a string target is a site; `relationship(User)` is the Python LSP's.
        if let Some(lit) = rel.target_range.and_then(|tr| self.lit(tr)) {
            if let Some(text) = self.text(lit).filter(|t| is_dotted_ident(t)) {
                let target = r
                    .model(&rel.target_model)
                    .or_else(|| r.model(short_name(text)));
                let range = last_dotted(lit, text);
                self.push(range, SiteKind::Model, target, Some(lit), Some(lit), false);
            }
        }
        if let (Some(bp), Some(br)) = (&rel.back_populates, rel.back_populates_range) {
            if let Some(lit) = self.lit(br) {
                let target = match r.member(&rel.target_model, bp) {
                    (SiteKind::Relationship, target) => target,
                    _ => None,
                };
                self.push(lit, SiteKind::Relationship, target, Some(lit), None, false);
            }
        }
        if let Some(lit) = rel.cascade_range.and_then(|cr| self.lit(cr)) {
            self.cascade_sites(lit);
        }
        for sk in &rel.string_kwargs {
            let lit = sk.content_range;
            if sk.kwarg == "secondary" {
                if is_dotted_ident(&sk.text) {
                    let target = r.table(&sk.text);
                    let range = last_dotted(lit, &sk.text);
                    self.push(range, SiteKind::Table, target, Some(lit), Some(lit), false);
                }
                continue;
            }
            // Only chains headed by a model are references (`and_`, `func`, `remote` are not).
            for mn in &sk.mentions {
                let Some(model) = r.model(&mn.model) else {
                    continue;
                };
                let chain = mn.attr_range.map(|a| span(mn.model_range, a));
                self.push(
                    mn.model_range,
                    SiteKind::Model,
                    Some(model),
                    Some(lit),
                    chain,
                    false,
                );
                if let (Some(attr), Some(ar)) = (&mn.attr, mn.attr_range) {
                    let (kind, target) = r.member(&mn.model, attr);
                    self.push(ar, kind, target, Some(lit), chain, false);
                }
            }
        }
        for fr in &rel.string_fk_refs {
            let Some(lit) = rel
                .string_kwargs
                .iter()
                .find(|sk| sk.kwarg == "foreign_keys" && contains(sk.content_range, fr.model_range))
                .map(|sk| sk.content_range)
            else {
                continue;
            };
            let chain = Some(span(fr.model_range, fr.column_range));
            let model = r.model(&fr.model);
            self.push(
                fr.model_range,
                SiteKind::Model,
                model,
                Some(lit),
                chain,
                false,
            );
            let (kind, target) = r.member(&fr.model, &fr.column);
            self.push(fr.column_range, kind, target, Some(lit), chain, false);
        }
    }

    /// One Keyword site per comma-separated cascade token that is a known one.
    fn cascade_sites(&mut self, lit: Range) {
        let Some(text) = self.text(lit) else {
            return;
        };
        let mut offset = 0usize;
        for part in text.split(',') {
            let token = part.trim();
            if CASCADE_TOKENS.iter().any(|(t, _)| *t == token) {
                let lead = part.len() - part.trim_start().len();
                let start_col = lit.start_col + (offset + lead) as u32;
                let range = Range {
                    start_col,
                    end_col: start_col + token.len() as u32,
                    ..lit
                };
                self.push(range, SiteKind::Keyword, None, Some(lit), None, false);
            }
            offset += part.len() + 1;
        }
    }

    fn core_table_sites(&mut self, r: &Resolver, tables: &[CoreTable]) {
        for t in tables {
            if let Some(lit) = self.lit(t.name_range) {
                let target = r
                    .table(&t.name)
                    .unwrap_or_else(|| SiteTarget::Table(t.name.clone()));
                self.push(lit, SiteKind::Table, Some(target), Some(lit), None, true);
            }
            for fk in t.columns.iter().filter_map(|c| c.foreign_key.as_ref()) {
                self.fk_sites(r, fk);
            }
        }
    }

    fn migration_sites(&mut self, r: &Resolver, mf: &MigrationFile) {
        if let (Some(id), Some(lit)) = (&mf.revision, mf.revision_range.and_then(|rr| self.lit(rr)))
        {
            let target = Some(SiteTarget::Revision(id.clone()));
            self.push(lit, SiteKind::Revision, target, Some(lit), None, true);
        }
        for rf in mf.down_revision_refs.iter().chain(&mf.depends_on_refs) {
            if let Some(lit) = self.lit(rf.range) {
                let target = r.revision(&rf.id);
                self.push(lit, SiteKind::Revision, target, Some(lit), None, false);
            }
        }
        for op in &mf.op_calls {
            self.op_sites(r, op);
        }
    }

    fn op_sites(&mut self, r: &Resolver, op: &OpCall) {
        for t in op.table_name.iter().chain(&op.referent_table) {
            self.op_table_site(r, t);
        }
        let table = op.table_name.as_ref().map(|t| t.name.as_str());
        let own = op_column_mentions(op)
            .chain(op.column_refs.iter().map(|c| (c.name.as_str(), c.range)))
            .map(|c| (table, c));
        let referent = op.referent_table.as_ref().map(|t| t.name.as_str());
        let remote = op
            .remote_columns
            .iter()
            .map(|c| (referent, (c.name.as_str(), c.range)));
        for (table, (name, range)) in own.chain(remote) {
            let Some(lit) = self.lit(range) else {
                continue;
            };
            let target = table.and_then(|t| r.table_column(t, name));
            self.push(lit, SiteKind::Column, target, Some(lit), None, false);
        }
        for fk in &op.foreign_keys {
            self.fk_sites(r, fk);
        }
    }

    fn op_table_site(&mut self, r: &Resolver, t: &TableRef) {
        if let Some(lit) = self.lit(t.range) {
            let target = r.table(&t.name);
            self.push(lit, SiteKind::Table, target, Some(lit), None, false);
        }
    }

    // ── Tree scans ───────────────────────────────────────────────────────────

    /// Sites the facts carry no range for: `__tablename__` values, column name strings,
    /// `lazy=` values, annotation strings, `association_proxy` / `@validates` arguments and Core
    /// `Column("c")` names. One walk collects the candidate nodes.
    fn tree_sites(
        &mut self,
        r: &Resolver,
        tree: &Tree,
        models: &[Model],
        mixins: &[Mixin],
        core: &[CoreTable],
    ) {
        let src: &'s [u8] = self.src.as_bytes();
        let scan = r.state.tree_scan(r.file, || TreeScan::of(tree, src));
        let Some(scan) = scan else {
            return;
        };
        let strings: Vec<Range> = scan.strings.iter().filter_map(|s| self.lit(*s)).collect();
        for lit in strings {
            let Some(text) = self.text(lit).filter(|t| is_dotted_ident(t)) else {
                continue;
            };
            if let Some(target) = r.model(short_name(text)) {
                let range = last_dotted(lit, text);
                self.push(
                    range,
                    SiteKind::Model,
                    Some(target),
                    Some(lit),
                    Some(lit),
                    false,
                );
            }
        }

        let tablenames: Vec<Range> = scan
            .tablenames
            .iter()
            .filter_map(|t| self.lit(*t))
            .collect();
        let mut by_start: Vec<&Model> = models.iter().collect();
        by_start.sort_by_key(|m| start(m.full_range));
        for lit in tablenames {
            // The innermost class holding the assignment owns it.
            let i = by_start.partition_point(|m| start(m.full_range) <= start(lit));
            let owner = by_start[..i]
                .iter()
                .rev()
                .find(|m| contains(m.full_range, lit));
            if let Some(m) = owner {
                let target = Some(SiteTarget::Model(m.name.clone()));
                self.push(lit, SiteKind::Table, target, Some(lit), None, true);
            }
        }

        let index = CallIndex::new(models, mixins, core);
        let mut cursor = tree.walk();
        for &(name, at) in &scan.calls {
            cursor.goto_descendant(at);
            let call = cursor.node();
            if call.kind() != "call" {
                continue;
            }
            match name {
                "mapped_column" | "Column" => self.column_call_sites(call, &index),
                "relationship" | "relation" => self.lazy_site(call),
                "association_proxy" => self.proxy_sites(r, call, &index),
                _ => self.validates_sites(r, call, &index),
            }
        }
    }

    /// `mapped_column("db")` / `Column("db")` / `name="db"` of a model or mixin column, and the
    /// name of a Core table's `Column("c")`.
    fn column_call_sites(&mut self, call: Node, index: &CallIndex) {
        let cr = ts_range(call);
        let first = positional(call)
            .into_iter()
            .next()
            .filter(|a| a.kind() == "string");
        if let Some((owner, col)) = enclosing(&index.columns, cr).copied() {
            let named = kwarg(call, "name", self.src.as_bytes()).filter(|v| v.kind() == "string");
            let lits: Vec<Range> = first
                .iter()
                .chain(&named)
                .filter_map(|n| self.lit(ts_range(*n)))
                .collect();
            for lit in lits {
                let target = SiteTarget::Column {
                    model: owner.to_string(),
                    attr: col.name.clone(),
                };
                self.push(lit, SiteKind::Column, Some(target), Some(lit), None, true);
            }
            return;
        }
        let hit = index.core.get(&range_key(cr)).copied();
        let Some((table, column)) = hit else {
            return;
        };
        let name = positional(call).into_iter().find(|a| a.kind() == "string");
        if let Some(lit) = name.and_then(|n| self.lit(ts_range(n))) {
            let target = SiteTarget::CoreColumn {
                table: table.name.clone(),
                column: column.name.clone(),
            };
            self.push(lit, SiteKind::Column, Some(target), Some(lit), None, true);
        }
    }

    /// `lazy="..."` of a relationship call, when it is a known loading strategy.
    fn lazy_site(&mut self, call: Node) {
        let value = kwarg(call, "lazy", self.src.as_bytes()).filter(|v| v.kind() == "string");
        let Some(lit) = value.and_then(|v| self.lit(ts_range(v))) else {
            return;
        };
        if self
            .text(lit)
            .is_some_and(|t| LAZY_VALUES.iter().any(|(v, _)| *v == t))
        {
            self.push(lit, SiteKind::Keyword, None, Some(lit), None, false);
        }
    }

    /// `association_proxy("rel", "attr")`: `rel` on the owning model, `attr` on rel's target.
    fn proxy_sites(&mut self, r: &Resolver, call: Node, index: &CallIndex) {
        let Some((m, proxy)) = enclosing(&index.proxies, ts_range(call)).copied() else {
            return;
        };
        let args = positional(call);
        let lit_at = |i: usize| {
            args.get(i)
                .filter(|a| a.kind() == "string")
                .and_then(|a| self.lit(ts_range(*a)))
        };
        let (rel_lit, attr_lit) = (lit_at(0), lit_at(1));
        let rel = m.relationship(&proxy.relationship);
        if let Some(lit) = rel_lit {
            let target = match r.member_of(m, &proxy.relationship) {
                (SiteKind::Relationship, target) => target,
                _ => None,
            };
            self.push(lit, SiteKind::Relationship, target, Some(lit), None, false);
        }
        if let Some(lit) = attr_lit {
            let (kind, target) = match rel {
                Some(rel) => r.member(&rel.target_model, &proxy.attribute),
                None => (SiteKind::Column, None),
            };
            self.push(lit, kind, target, Some(lit), None, false);
        }
    }

    /// `@validates("a", "b")` names: columns or relationships of the decorated method's model.
    fn validates_sites(&mut self, r: &Resolver, call: Node, index: &CallIndex) {
        let Some(m) = enclosing(&index.validators, ts_range(call)).copied() else {
            return;
        };
        for arg in positional(call)
            .into_iter()
            .filter(|a| a.kind() == "string")
        {
            let Some(lit) = self.lit(ts_range(arg)) else {
                continue;
            };
            let Some(text) = self.text(lit) else {
                continue;
            };
            let (kind, target) = r.member_of(m, text);
            self.push(lit, kind, target, Some(lit), None, false);
        }
    }
}

/// Whether the source of `call` holds a quote, so it can have a string argument.
fn call_has_quote(call: Node, src: &[u8]) -> bool {
    src.get(call.start_byte()..call.end_byte())
        .is_some_and(|text| text.iter().any(|b| matches!(b, b'"' | b'\'')))
}

/// Whether the string `n` sits in a class-body annotation as a forward reference
/// (`x: Mapped["User"]`): not a `Literal[...]` value, not `Annotated[...]` metadata, not part of
/// a function signature, and not a module-level or function-local annotation.
fn is_forward_ref(n: Node, ancestors: &[Node], src: &[u8]) -> bool {
    let mut in_type = false;
    let mut cur = n;
    for &p in ancestors.iter().rev() {
        match p.kind() {
            "type" => in_type = true,
            "subscript" => {
                let value = p.child_by_field_name("value");
                if value.is_some_and(|v| v.id() != cur.id() && is_literal_head(v, src)) {
                    return false;
                }
                // Only the first argument of `Annotated[...]` is a type.
                if value.is_some_and(|v| v.id() != cur.id() && is_annotated_head(v, src))
                    && p.children_by_field_name("subscript", &mut p.walk())
                        .next()
                        .is_some_and(|first| first.id() != cur.id())
                {
                    return false;
                }
            }
            "generic_type" => {
                if p.named_child(0)
                    .is_some_and(|v| v.id() != cur.id() && is_literal_head(v, src))
                {
                    return false;
                }
            }
            "type_parameter" => {
                let annotated = p
                    .parent()
                    .and_then(|g| g.named_child(0))
                    .is_some_and(|v| is_annotated_head(v, src));
                if annotated && p.named_child(0).is_some_and(|first| first.id() != cur.id()) {
                    return false;
                }
            }
            "typed_parameter" | "typed_default_parameter" | "function_definition"
                if cur.kind() == "type" =>
            {
                return false;
            }
            "assignment"
            | "expression_statement"
            | "block"
            | "module"
            | "class_definition"
            | "function_definition"
            | "decorated_definition"
            | "return_statement" => break,
            _ => {}
        }
        cur = p;
    }
    // The annotation is a class attribute when the nearest enclosing scope is a class body, however
    // many `if` / `try` / `with` blocks sit between them.
    let Some(stmt) = ancestors
        .iter()
        .rev()
        .find(|p| p.kind() == "expression_statement")
    else {
        return false;
    };
    let scope = std::iter::successors(stmt.parent(), |p| p.parent()).find(|p| {
        matches!(
            p.kind(),
            "class_definition" | "function_definition" | "module"
        )
    });
    in_type && scope.is_some_and(|s| s.kind() == "class_definition")
}

/// `Literal` / `typing.Literal` (any qualifier).
fn is_literal_head(head: Node, src: &[u8]) -> bool {
    short_name(node_text(head, src)) == "Literal"
}

/// `Annotated` / `typing.Annotated` (any qualifier).
fn is_annotated_head(head: Node, src: &[u8]) -> bool {
    short_name(node_text(head, src)) == "Annotated"
}

/// Per-file lookup tables for the call scan, built once so each call costs a binary search or a
/// hash lookup instead of a pass over every column, proxy and method of the file.
struct CallIndex<'a> {
    /// Model and mixin columns by `full_range`, sorted by start.
    columns: Vec<(Range, (&'a str, &'a Column))>,
    /// Core columns by `range`.
    core: HashMap<(u32, u32, u32, u32), (&'a CoreTable, &'a CoreTableColumn)>,
    /// Association proxies by `full_range`, sorted by start.
    proxies: Vec<(Range, (&'a Model, &'a AssociationProxy))>,
    /// Models by the `full_range` of each `@validates` method, sorted by start.
    validators: Vec<(Range, &'a Model)>,
}

impl<'a> CallIndex<'a> {
    fn new(models: &'a [Model], mixins: &'a [Mixin], core: &'a [CoreTable]) -> Self {
        let mut columns: Vec<(Range, (&str, &Column))> = models
            .iter()
            .flat_map(|m| {
                m.columns
                    .values()
                    .filter(|c| contains(m.full_range, c.name_range))
                    .map(|c| (c.full_range, (m.name.as_str(), c)))
            })
            .chain(mixins.iter().flat_map(|m| {
                m.attributes
                    .columns
                    .values()
                    .filter(|c| contains(m.full_range, c.name_range))
                    .map(|c| (c.full_range, (m.name.as_str(), c)))
            }))
            .collect();
        columns.sort_by_key(|(r, _)| start(*r));

        let mut core_map = HashMap::new();
        for t in core {
            for c in &t.columns {
                core_map.entry(range_key(c.range)).or_insert((t, c));
            }
        }

        let mut proxies: Vec<(Range, (&Model, &AssociationProxy))> = models
            .iter()
            .flat_map(|m| {
                m.association_proxies
                    .iter()
                    .map(move |p| (p.full_range, (m, p)))
            })
            .collect();
        proxies.sort_by_key(|(r, _)| start(*r));

        let mut validators: Vec<(Range, &Model)> = models
            .iter()
            .flat_map(|m| {
                m.methods
                    .iter()
                    .filter(|md| md.decorators.iter().any(|d| d.contains("validates(")))
                    .map(move |md| (md.full_range, m))
            })
            .collect();
        validators.sort_by_key(|(r, _)| start(*r));

        Self {
            columns,
            core: core_map,
            proxies,
            validators,
        }
    }
}

fn range_key(r: Range) -> (u32, u32, u32, u32) {
    (r.start_line, r.start_col, r.end_line, r.end_col)
}

/// The entry of `sorted` (ordered by range start, ranges not nested) whose range contains `inner`:
/// the last one starting at or before it.
fn enclosing<T>(sorted: &[(Range, T)], inner: Range) -> Option<&T> {
    let i = sorted.partition_point(|(r, _)| start(*r) <= start(inner));
    let (r, t) = sorted.get(i.checked_sub(1)?)?;
    contains(*r, inner).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOG: &str = r#"from sqlalchemy import ForeignKey, String
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
    posts: Mapped[list["Post"]] = relationship(back_populates="author")


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    title: Mapped[str] = mapped_column("post_title", String(50))
    created_at: Mapped[int] = mapped_column()
    author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
    ghost_id: Mapped[int] = mapped_column(ForeignKey("ghosts.id"))
    author: Mapped["User"] = relationship(
        "pkg.mod.User",
        back_populates="posts",
        cascade="all, delete-orphan",
        lazy="selectin",
        order_by="Post.created_at.desc()",
    )
"#;

    const CORE: &str = r#"from sqlalchemy import Column, ForeignKey, Integer, MetaData, Table

metadata = MetaData()

post_tags = Table(
    "post_tags",
    metadata,
    Column("post_id", Integer, ForeignKey("posts.id")),
    Column("tag", Integer),
)
"#;

    const MIG_R0: &str = "from alembic import op\n\nrevision = \"r0\"\ndown_revision = None\n";

    const MIG_R1: &str = r#"from alembic import op

revision = "r1"
down_revision = "r0"


def upgrade():
    op.create_foreign_key(None, "posts", "users", ["author_id"], ["id"])
"#;

    fn parse(src: &str) -> Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    fn index_py(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse(src);
        let (models, mixins) =
            crate::parsing::extractor::extract_classes(src, &tree, &dashmap::DashMap::new());
        let u: Uri = path.parse().unwrap();
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_file(&u, models);
        state.update_mixins(&u, mixins);
        state.update_facts(&u, crate::parsing::facts::extract_file_facts(src, &tree));
        u
    }

    fn index_mig(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse(src);
        let mf = crate::alembic::extractor::extract_migration(src, &tree, None).unwrap();
        let u: Uri = path.parse().unwrap();
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_migration(&u, mf);
        u
    }

    /// Range of `word` inside the first occurrence of `ctx` in `src`.
    fn at(src: &str, ctx: &str, word: &str) -> Range {
        let idx = src.find(ctx).expect("ctx in source") + ctx.find(word).expect("word in ctx");
        let line = src[..idx].matches('\n').count() as u32;
        let col = (idx - src[..idx].rfind('\n').map_or(0, |n| n + 1)) as u32;
        Range {
            start_line: line,
            start_col: col,
            end_line: line,
            end_col: col + word.len() as u32,
        }
    }

    fn site(sites: &[RefSite], r: Range) -> &RefSite {
        sites
            .iter()
            .find(|s| s.range == r)
            .unwrap_or_else(|| panic!("no site at {r:?} in {sites:#?}"))
    }

    fn column(model: &str, attr: &str) -> Option<SiteTarget> {
        Some(SiteTarget::Column {
            model: model.into(),
            attr: attr.into(),
        })
    }

    fn model(name: &str) -> Option<SiteTarget> {
        Some(SiteTarget::Model(name.into()))
    }

    fn assert_sorted_disjoint(sites: &[RefSite]) {
        for w in sites.windows(2) {
            assert!(
                end(w[0].range) <= start(w[1].range),
                "overlap or disorder: {:?} then {:?}",
                w[0],
                w[1]
            );
        }
    }

    fn blog() -> (WorkspaceState, Uri, Vec<RefSite>) {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/models.py", BLOG);
        let sites = file_sites(&u, &state);
        (state, u, sites)
    }

    #[test]
    fn req_data_16_01_fk_string_halves_resolve_to_table_model_and_column() {
        let (_, _, sites) = blog();
        let lit = at(BLOG, "\"users.id\"", "users.id");
        let table = site(&sites, at(BLOG, "\"users.id\"", "users"));
        assert_eq!(table.kind, SiteKind::Table);
        assert_eq!(table.target, model("User"));
        assert_eq!(table.chain, Some(lit));
        assert_eq!(table.literal, Some(lit));
        assert!(!table.declaration);
        let col = site(&sites, at(BLOG, "\"users.id\"", "id"));
        assert_eq!(col.kind, SiteKind::Column);
        assert_eq!(col.target, column("User", "id"));
        assert_eq!(col.chain, Some(lit));
        assert_eq!(col.literal, Some(lit));
    }

    #[test]
    fn req_data_16_02_unresolved_fk_keeps_both_sites_without_target() {
        let (_, _, sites) = blog();
        let table = site(&sites, at(BLOG, "\"ghosts.id\"", "ghosts"));
        assert_eq!((table.kind, table.target.clone()), (SiteKind::Table, None));
        let col = site(&sites, at(BLOG, "\"ghosts.id\"", "id"));
        assert_eq!((col.kind, col.target.clone()), (SiteKind::Column, None));
    }

    #[test]
    fn req_data_16_03_relationship_strings_yield_model_member_and_keyword_sites() {
        let (_, _, sites) = blog();
        // Dotted target: only the class segment is a site.
        let target = site(&sites, at(BLOG, "\"pkg.mod.User\"", "User"));
        assert_eq!(
            (target.kind, target.target.clone()),
            (SiteKind::Model, model("User"))
        );
        assert_eq!(
            target.literal,
            Some(at(BLOG, "\"pkg.mod.User\"", "pkg.mod.User"))
        );
        let pkg = at(BLOG, "\"pkg.mod.User\"", "pkg");
        assert!(sites.iter().all(|s| start(s.range) != start(pkg)));

        let bp = site(&sites, at(BLOG, "back_populates=\"posts\"", "posts"));
        assert_eq!(bp.kind, SiteKind::Relationship);
        assert_eq!(
            bp.target,
            Some(SiteTarget::Relationship {
                model: "User".into(),
                attr: "posts".into()
            })
        );

        for token in ["all", "delete-orphan"] {
            let s = site(&sites, at(BLOG, "\"all, delete-orphan\"", token));
            assert_eq!(
                (s.kind, s.target.clone()),
                (SiteKind::Keyword, None),
                "{token}"
            );
        }
        let lazy = site(&sites, at(BLOG, "\"selectin\"", "selectin"));
        assert_eq!((lazy.kind, lazy.target.clone()), (SiteKind::Keyword, None));

        let chain = at(BLOG, "\"Post.created_at", "Post.created_at");
        let head = site(&sites, at(BLOG, "\"Post.created_at", "Post"));
        assert_eq!(
            (head.kind, head.target.clone()),
            (SiteKind::Model, model("Post"))
        );
        assert_eq!(head.chain, Some(chain));
        let attr = site(&sites, at(BLOG, "\"Post.created_at", "created_at"));
        assert_eq!(attr.kind, SiteKind::Column);
        assert_eq!(attr.target, column("Post", "created_at"));
        assert_eq!(attr.chain, Some(chain));
        let desc = at(BLOG, "created_at.desc", "desc");
        assert!(sites.iter().all(|s| start(s.range) != start(desc)));
    }

    #[test]
    fn req_data_16_04_declarations_and_annotation_strings_are_sites() {
        let (_, _, sites) = blog();
        let tn = site(&sites, at(BLOG, "__tablename__ = \"users\"", "users"));
        assert_eq!(
            (tn.kind, tn.target.clone()),
            (SiteKind::Table, model("User"))
        );
        assert!(tn.declaration);
        assert_eq!(tn.literal, Some(tn.range));

        let class = site(&sites, at(BLOG, "class User(", "User"));
        assert_eq!(
            (class.kind, class.target.clone()),
            (SiteKind::Model, model("User"))
        );
        assert!(class.declaration);
        assert_eq!(class.literal, None);

        let ann = site(&sites, at(BLOG, "Mapped[\"User\"]", "User"));
        assert_eq!(
            (ann.kind, ann.target.clone()),
            (SiteKind::Model, model("User"))
        );
        assert!(ann.literal.is_some() && !ann.declaration);
        let list = site(&sites, at(BLOG, "list[\"Post\"]", "Post"));
        assert_eq!(list.target, model("Post"));

        let attr = site(&sites, at(BLOG, "    title:", "title"));
        assert_eq!(
            (attr.kind, attr.target.clone()),
            (SiteKind::Column, column("Post", "title"))
        );
        assert!(attr.declaration && attr.literal.is_none());
        let db = site(&sites, at(BLOG, "\"post_title\"", "post_title"));
        assert_eq!(
            (db.kind, db.target.clone()),
            (SiteKind::Column, column("Post", "title"))
        );
        assert!(db.declaration);

        let rel = site(&sites, at(BLOG, "    author:", "author"));
        assert_eq!(rel.kind, SiteKind::Relationship);
        assert!(rel.declaration);
    }

    #[test]
    fn req_data_16_05_core_table_names_and_fks_are_sites() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/models.py", BLOG);
        let u = index_py(&state, "file:///app/tables.py", CORE);
        let sites = file_sites(&u, &state);
        assert_sorted_disjoint(&sites);
        let name = site(&sites, at(CORE, "\"post_tags\"", "post_tags"));
        assert_eq!(name.kind, SiteKind::Table);
        assert_eq!(name.target, Some(SiteTarget::Table("post_tags".into())));
        assert!(name.declaration);
        let col = site(&sites, at(CORE, "\"tag\"", "tag"));
        assert_eq!(
            col.target,
            Some(SiteTarget::CoreColumn {
                table: "post_tags".into(),
                column: "tag".into()
            })
        );
        assert!(col.declaration);
        let fk = site(&sites, at(CORE, "\"posts.id\"", "posts"));
        assert_eq!(
            (fk.kind, fk.target.clone()),
            (SiteKind::Table, model("Post"))
        );
        let fk_col = site(&sites, at(CORE, "\"posts.id\"", "id"));
        assert_eq!(fk_col.target, column("Post", "id"));
    }

    #[test]
    fn req_data_16_06_migration_revisions_tables_and_columns_are_sites() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/models.py", BLOG);
        index_mig(&state, "file:///app/versions/r0.py", MIG_R0);
        let u = index_mig(&state, "file:///app/versions/r1.py", MIG_R1);
        let sites = file_sites(&u, &state);
        assert_sorted_disjoint(&sites);

        let own = site(&sites, at(MIG_R1, "\"r1\"", "r1"));
        assert_eq!(own.kind, SiteKind::Revision);
        assert_eq!(own.target, Some(SiteTarget::Revision("r1".into())));
        assert!(own.declaration);
        let parent = site(&sites, at(MIG_R1, "\"r0\"", "r0"));
        assert_eq!(parent.target, Some(SiteTarget::Revision("r0".into())));
        assert!(!parent.declaration);

        let posts = site(&sites, at(MIG_R1, "\"posts\"", "posts"));
        assert_eq!(
            (posts.kind, posts.target.clone()),
            (SiteKind::Table, model("Post"))
        );
        let users = site(&sites, at(MIG_R1, "\"users\"", "users"));
        assert_eq!(
            (users.kind, users.target.clone()),
            (SiteKind::Table, model("User"))
        );
        let local = site(&sites, at(MIG_R1, "\"author_id\"", "author_id"));
        assert_eq!(local.kind, SiteKind::Column);
        assert_eq!(local.target, column("Post", "author_id"));
        let remote = site(&sites, at(MIG_R1, "[\"id\"]", "id"));
        assert_eq!(
            (remote.kind, remote.target.clone()),
            (SiteKind::Column, column("User", "id"))
        );
    }

    #[test]
    fn req_data_16_07_unknown_parent_revision_is_unresolved() {
        let state = WorkspaceState::new();
        let u = index_mig(&state, "file:///app/versions/r1.py", MIG_R1);
        let sites = file_sites(&u, &state);
        let parent = site(&sites, at(MIG_R1, "\"r0\"", "r0"));
        assert_eq!(
            (parent.kind, parent.target.clone()),
            (SiteKind::Revision, None)
        );
    }

    #[test]
    fn req_data_16_08_sites_are_sorted_and_disjoint() {
        let (_, _, sites) = blog();
        assert!(sites.len() > 20, "{sites:#?}");
        assert_sorted_disjoint(&sites);
    }

    #[test]
    fn req_data_16_09_unindexed_file_has_no_sites() {
        let state = WorkspaceState::new();
        let u: Uri = "file:///nowhere.py".parse().unwrap();
        assert!(file_sites(&u, &state).is_empty());
    }

    /// Index `src` as `models.py` in a fresh workspace, link inheritance, collect its sites.
    fn sites_of(src: &str) -> Vec<RefSite> {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/models.py", src);
        state.link_inheritance();
        file_sites(&u, &state)
    }

    fn no_site_at(sites: &[RefSite], r: Range) {
        assert!(
            sites.iter().all(|s| start(s.range) != start(r)),
            "unexpected site at {r:?} in {sites:#?}"
        );
    }

    const NAMESPACES: &str = r#"from sqlalchemy import String, UniqueConstraint
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship, validates


class Base(DeclarativeBase):
    pass


class Post(Base):
    __tablename__ = "posts"
    __table_args__ = (UniqueConstraint("title"), UniqueConstraint("headline"))
    id: Mapped[int] = mapped_column(primary_key=True)
    title: Mapped[str] = mapped_column("post_title", String(50))
    legacy: Mapped[str] = mapped_column("title", String(50))
    headline: Mapped[str] = mapped_column("db_headline", String(50))
    parent: Mapped["Post"] = relationship(order_by="Post.post_title")
    sibling: Mapped["Post"] = relationship(order_by="Post.title")

    @validates("post_title")
    def check_db_name(self, key, value):
        return value

    @validates("title")
    def check_attr(self, key, value):
        return value
"#;

    #[test]
    fn req_data_16_10_constraint_strings_resolve_by_db_name_attribute_strings_by_attribute() {
        let sites = sites_of(NAMESPACES);
        // `UniqueConstraint("title")` names the DB column `title`, which `legacy` maps.
        let title = site(
            &sites,
            at(NAMESPACES, "UniqueConstraint(\"title\")", "title"),
        );
        assert_eq!(title.target, column("Post", "legacy"));
        // `headline` is an attribute; its DB name is `db_headline`, so the constraint is unresolved.
        let headline = site(
            &sites,
            at(NAMESPACES, "UniqueConstraint(\"headline\")", "headline"),
        );
        assert_eq!(
            (headline.kind, headline.target.clone()),
            (SiteKind::Column, None)
        );

        // `Post.post_title` is a DB name, not an attribute: SQLAlchemy raises AttributeError.
        let db_name = site(&sites, at(NAMESPACES, "\"Post.post_title\"", "post_title"));
        assert_eq!(db_name.target, None);
        let attr = site(&sites, at(NAMESPACES, "\"Post.title\"", "title"));
        assert_eq!(attr.target, column("Post", "title"));
        // `@validates` matches attribute names only.
        let v_db = site(
            &sites,
            at(NAMESPACES, "@validates(\"post_title\")", "post_title"),
        );
        assert_eq!(v_db.target, None);
        let v_attr = site(&sites, at(NAMESPACES, "@validates(\"title\")", "title"));
        assert_eq!(v_attr.target, column("Post", "title"));
    }

    const INHERIT: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
    kind: Mapped[str] = mapped_column()
    posts: Mapped[list["Post"]] = relationship(order_by="Admin.id")


class Admin(User):
    level: Mapped[int] = mapped_column()


class Employee(Base):
    __tablename__ = "employees"
    id: Mapped[int] = mapped_column(primary_key=True)
    name: Mapped[str] = mapped_column()


class Engineer(Employee):
    __tablename__ = "engineers"
    id: Mapped[int] = mapped_column(ForeignKey("employees.id"), primary_key=True)
    skill: Mapped[str] = mapped_column()


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    min_level: Mapped[int] = mapped_column(ForeignKey("users.level"))
    team: Mapped["Employee"] = relationship(order_by="Engineer.name")
    owner_id: Mapped[int] = mapped_column(ForeignKey("User.id"))
    admin_id: Mapped[int] = mapped_column(ForeignKey(User.id))
"#;

    #[test]
    fn req_data_16_11_inherited_attribute_strings_resolve_to_the_declaring_class() {
        let sites = sites_of(INHERIT);
        let admin_id = site(&sites, at(INHERIT, "\"Admin.id\"", "id"));
        assert_eq!(admin_id.target, column("User", "id"));
        // Joined-table inheritance: `name` is declared by the parent `Employee`.
        let name = site(&sites, at(INHERIT, "\"Engineer.name\"", "name"));
        assert_eq!(name.target, column("Employee", "name"));
    }

    #[test]
    fn req_data_16_12_string_fk_naming_a_class_is_unresolved_attribute_fk_resolves() {
        let sites = sites_of(INHERIT);
        let table = site(&sites, at(INHERIT, "\"User.id\"", "User"));
        assert_eq!((table.kind, table.target.clone()), (SiteKind::Table, None));
        let col = site(&sites, at(INHERIT, "\"User.id\"", "id"));
        assert_eq!((col.kind, col.target.clone()), (SiteKind::Column, None));

        let class = site(&sites, at(INHERIT, "ForeignKey(User.id)", "User"));
        assert_eq!(
            (class.kind, class.target.clone()),
            (SiteKind::Model, model("User"))
        );
        let attr = site(&sites, at(INHERIT, "ForeignKey(User.id)", "id"));
        assert_eq!(attr.target, column("User", "id"));
    }

    #[test]
    fn req_data_16_13_single_table_inheritance_fk_resolves_to_the_subclass_column() {
        let sites = sites_of(INHERIT);
        let table = site(&sites, at(INHERIT, "\"users.level\"", "users"));
        assert_eq!(table.target, model("User"));
        let col = site(&sites, at(INHERIT, "\"users.level\"", "level"));
        assert_eq!(col.target, column("Admin", "level"));
    }

    #[test]
    fn req_data_16_14_lazy_immediate_and_cascade_none_are_keyword_sites() {
        let src = r#"from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
    posts: Mapped[list["User"]] = relationship(lazy="immediate", cascade="none")
"#;
        let sites = sites_of(src);
        for (ctx, word) in [("\"immediate\"", "immediate"), ("\"none\"", "none")] {
            let s = site(&sites, at(src, ctx, word));
            assert_eq!(
                (s.kind, s.target.clone()),
                (SiteKind::Keyword, None),
                "{word}"
            );
        }
        assert!(LAZY_VALUES.iter().any(|(v, _)| *v == "immediate"));
        assert!(CASCADE_TOKENS.iter().any(|(v, _)| *v == "none"));
    }

    const ALIASED: &str = r#"import sqlalchemy.orm
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column as mc, relationship as rel


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mc("user_pk", primary_key=True)
    posts: Mapped[list["User"]] = rel(lazy="joined")
    friends: Mapped[list["User"]] = sqlalchemy.orm.relationship(lazy="selectin")
"#;

    #[test]
    fn req_data_16_15_aliased_mapped_column_and_relationship_calls_are_scanned() {
        let sites = sites_of(ALIASED);
        let db = site(&sites, at(ALIASED, "mc(\"user_pk\"", "user_pk"));
        assert_eq!(
            (db.kind, db.target.clone()),
            (SiteKind::Column, column("User", "id"))
        );
        assert!(db.declaration);
        for (ctx, word) in [("\"joined\"", "joined"), ("\"selectin\"", "selectin")] {
            let s = site(&sites, at(ALIASED, ctx, word));
            assert_eq!(s.kind, SiteKind::Keyword, "{word}");
        }
    }

    const ANNOT: &str = r#"from typing import Literal, Optional
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
    kind: Mapped[Literal["User", "Admin"]] = mapped_column()
    boss: Mapped[Optional["User"]] = relationship()

    def me(self) -> "User":
        return self

    def helper(self, other: "User", third: "User" = None) -> list["User"]:
        return [self]
"#;

    #[test]
    fn req_data_16_16_literal_and_function_signature_strings_are_not_forward_references() {
        let sites = sites_of(ANNOT);
        let boss = site(&sites, at(ANNOT, "Optional[\"User\"]", "User"));
        assert_eq!(boss.target, model("User"));
        no_site_at(&sites, at(ANNOT, "Literal[\"User\"", "User"));
        no_site_at(&sites, at(ANNOT, "-> \"User\"", "User"));
        no_site_at(&sites, at(ANNOT, "other: \"User\"", "User"));
        no_site_at(&sites, at(ANNOT, "third: \"User\"", "User"));
        no_site_at(&sites, at(ANNOT, "-> list[\"User\"]", "User"));
    }

    const LEGACY: &str = r#"from sqlalchemy import Column, String
from sqlalchemy.orm import DeclarativeBase


class Base(DeclarativeBase):
    pass


class Legacy(Base):
    __tablename__ = "legacy"
    code = Column("code", String, key="kode")
"#;

    const MIG_LEGACY: &str = r#"from alembic import op

revision = "r1"
down_revision = None


def upgrade():
    op.create_index("ix_legacy_code", "legacy", ["code"])
    op.create_index("ix_legacy_kode", "legacy", ["kode"])
"#;

    #[test]
    fn req_data_16_17_migration_column_strings_resolve_by_db_name_not_key() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/models.py", LEGACY);
        let u = index_mig(&state, "file:///app/versions/r1.py", MIG_LEGACY);
        let sites = file_sites(&u, &state);
        let by_db = site(&sites, at(MIG_LEGACY, "[\"code\"]", "code"));
        assert!(
            matches!(&by_db.target, Some(SiteTarget::Column { model, .. }) if model == "Legacy"),
            "{by_db:?}"
        );
        let by_key = site(&sites, at(MIG_LEGACY, "[\"kode\"]", "kode"));
        assert_eq!(by_key.target, None);
    }

    const DUP_DB_NAME: &str = r#"from sqlalchemy import Column, String
from sqlalchemy.orm import DeclarativeBase


class Base(DeclarativeBase):
    pass


class Dup(Base):
    __tablename__ = "dup"
    first = Column("name", String, key="k1")
    second = Column("name", String)
"#;

    const MIG_DUP_DB_NAME: &str = r#"from alembic import op

revision = "r1"
down_revision = None


def upgrade():
    op.create_index("ix_dup_name", "dup", ["name"])
"#;

    #[test]
    fn req_data_16_19_migration_column_strings_use_db_name_when_model_has_table_keys() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/models.py", DUP_DB_NAME);
        let u = index_mig(&state, "file:///app/versions/r1.py", MIG_DUP_DB_NAME);
        let sites = file_sites(&u, &state);
        // The key lookup would find `second` (key "name"); the DB-name lookup finds `first`.
        let s = site(&sites, at(MIG_DUP_DB_NAME, "[\"name\"]", "name"));
        assert!(
            matches!(&s.target, Some(SiteTarget::Column { attr, .. }) if attr == "first"),
            "{s:?}"
        );
    }

    const ANNOT_SCOPES: &str = r#"from typing import Annotated, Optional
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
    tag: Mapped[Annotated[str, "User"]] = mapped_column()
    boss: Mapped[Optional["User"]] = relationship()

    def me(self):
        u: "User" = self
        return u


v: "User" = None
"#;

    #[test]
    fn req_data_16_18_annotated_metadata_local_and_module_annotations_are_not_forward_references() {
        let sites = sites_of(ANNOT_SCOPES);
        let boss = site(&sites, at(ANNOT_SCOPES, "Optional[\"User\"]", "User"));
        assert_eq!(boss.target, model("User"));
        no_site_at(&sites, at(ANNOT_SCOPES, "Annotated[str, \"User\"", "User"));
        no_site_at(&sites, at(ANNOT_SCOPES, "u: \"User\"", "User"));
        no_site_at(&sites, at(ANNOT_SCOPES, "v: \"User\"", "User"));
    }

    #[test]
    fn req_cmp_24_root_module_segments_drop_through_last_src_without_init() {
        let state = WorkspaceState::new();
        let init: Uri = "file:///w/backend/src/mylib/src/__init__.py"
            .parse()
            .unwrap();
        state.file_sources.insert(init, String::new());
        let file: Uri = "file:///w/backend/src/mylib/src/utils.py".parse().unwrap();
        let root: Uri = "file:///w".parse().unwrap();
        assert_eq!(
            root_module_segments(&file, &[root], &state),
            Some(vec![
                "mylib".to_string(),
                "src".to_string(),
                "utils".to_string()
            ])
        );
    }

    #[test]
    fn req_cmp_24_root_module_segments_drop_the_src_layout_prefix() {
        let state = WorkspaceState::new();
        let file: Uri = "file:///work/backend/src/app/models.py".parse().unwrap();
        let root: Uri = "file:///work".parse().unwrap();
        assert_eq!(
            root_module_segments(&file, &[root], &state),
            Some(vec!["app".to_string(), "models".to_string()])
        );
    }

    #[test]
    fn req_cmp_24_root_module_segments_keep_a_src_directory_that_is_a_package() {
        let state = WorkspaceState::new();
        let init: Uri = "file:///w/mylib/src/__init__.py".parse().unwrap();
        state.file_sources.insert(init, String::new());
        let file: Uri = "file:///w/mylib/src/utils.py".parse().unwrap();
        let root: Uri = "file:///w".parse().unwrap();
        assert_eq!(
            root_module_segments(&file, &[root], &state),
            Some(vec![
                "mylib".to_string(),
                "src".to_string(),
                "utils".to_string()
            ])
        );
    }

    #[test]
    fn req_cmp_24_root_module_segments_drop_a_src_directory_without_init() {
        let state = WorkspaceState::new();
        let file: Uri = "file:///w/mylib/src/utils.py".parse().unwrap();
        let root: Uri = "file:///w".parse().unwrap();
        assert_eq!(
            root_module_segments(&file, &[root], &state),
            Some(vec!["utils".to_string()])
        );
    }

    const TC_BLOCKS: &str = r#"from typing import TYPE_CHECKING
from sqlalchemy.orm import DeclarativeBase, Mapped


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"


class P(Base):
    __tablename__ = "p"
    if TYPE_CHECKING:
        tc: Mapped['User']
    else:
        ec: Mapped['User']
    try:
        tr: Mapped['User']
    except ImportError:
        pass

    def method(self):
        if TYPE_CHECKING:
            local: Mapped['User']
"#;

    #[test]
    fn req_data_16_20_forward_refs_in_class_body_if_and_try_blocks_are_sites() {
        let sites = sites_of(TC_BLOCKS);
        for ctx in [
            "tc: Mapped['User']",
            "ec: Mapped['User']",
            "tr: Mapped['User']",
        ] {
            assert_eq!(
                site(&sites, at(TC_BLOCKS, ctx, "User")).target,
                model("User"),
                "{ctx}"
            );
        }
        no_site_at(&sites, at(TC_BLOCKS, "local: Mapped['User']", "User"));
    }
}
