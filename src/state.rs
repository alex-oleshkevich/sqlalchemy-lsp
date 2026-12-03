use std::collections::HashMap;

use dashmap::DashMap;
use tokio::sync::RwLock;
use tower_lsp_server::ls_types::{Diagnostic, Uri};
use tree_sitter::Tree;

use crate::alembic::MigrationFile;
use crate::config::Config;
use crate::model::types::{
    Attributes, Column, FileFacts, ForeignKeyRef, Mixin, Model, ModelLocation,
};
use crate::parsing::extractor::AliasDef;

pub type FileModels = Vec<Model>;

/// The workspace index: keyed for one-step lookup by every feature.
pub struct WorkspaceState {
    pub file_models: DashMap<Uri, FileModels>,
    /// Per-file table-less classes (mixins, abstract bases) that models elsewhere may inherit.
    pub file_mixins: DashMap<Uri, Vec<Mixin>>,
    /// Per-file facts gathered in pass 1 for the feature layer (see `FileFacts`).
    pub file_facts: DashMap<Uri, FileFacts>,
    pub model_index: DashMap<String, ModelLocation>,
    pub table_index: DashMap<String, String>,
    pub file_sources: DashMap<Uri, String>,
    /// Parse trees of files open in the editor only (REQ-ARCH-05 memory bound). A closed file's
    /// tree is dropped after pass 1; use [`WorkspaceState::tree_for`] to get one for any file.
    pub parse_trees: DashMap<Uri, Tree>,
    pub migration_files: DashMap<Uri, MigrationFile>,
    pub revision_index: DashMap<String, Uri>,
    /// Published diagnostics, keyed by URI. Cleared on file delete; empty vec on no findings.
    pub diagnostics: DashMap<Uri, Vec<Diagnostic>>,
    /// URIs of files currently open in the editor (unsaved overlay takes precedence over disk).
    pub open_uris: DashMap<Uri, ()>,
    /// Global annotated type-alias index: alias name → its `mapped_column` args, foreign key and base type.
    /// Populated from every file's `X = Annotated[T, mapped_column(...)]` definitions.
    /// Lets model files resolve imported type aliases (e.g. `from common import UUIDPk`).
    pub annotated_alias_index: DashMap<String, AliasDef>,
    /// Aliases each file defines, so `annotated_alias_index` can be pruned when a file stops
    /// defining one (see `update_aliases`).
    pub file_aliases: DashMap<Uri, HashMap<String, AliasDef>>,
    /// Names of the models `link_inheritance` promoted from table-less classes, per file. Undone
    /// at the start of every link run and by `update_file`.
    promoted: DashMap<Uri, Vec<String>>,
    /// Active workspace config, loaded from pyproject.toml / sqlalchemy-lsp.toml at startup
    /// and reloaded whenever those files change.
    pub config: RwLock<Config>,
}

impl WorkspaceState {
    pub fn new() -> Self {
        Self {
            file_models: DashMap::new(),
            file_mixins: DashMap::new(),
            file_facts: DashMap::new(),
            model_index: DashMap::new(),
            table_index: DashMap::new(),
            file_sources: DashMap::new(),
            parse_trees: DashMap::new(),
            migration_files: DashMap::new(),
            revision_index: DashMap::new(),
            diagnostics: DashMap::new(),
            open_uris: DashMap::new(),
            annotated_alias_index: DashMap::new(),
            file_aliases: DashMap::new(),
            promoted: DashMap::new(),
            config: RwLock::new(Config::default()),
        }
    }

    /// Replace a file's model facts atomically: purge the reverse-index entries this file owns,
    /// insert the new ones, then swap the per-file record. A name or table another file still
    /// defines is restored when this file stops defining it.
    pub fn update_file(&self, uri: &Uri, models: FileModels) {
        self.promoted.remove(uri);
        let (gone_names, gone_tables) = match self.file_models.get(uri) {
            Some(old) => self.drop_index_entries(uri, &old),
            None => (Vec::new(), Vec::new()),
        };
        for model in &models {
            self.index_model(uri, model);
        }
        self.file_models.insert(uri.clone(), models);
        self.restore_index_entries(&gone_names, &gone_tables);
    }

    /// Record `model` in the reverse indexes, replacing any entry of the same name or table.
    fn index_model(&self, uri: &Uri, model: &Model) {
        self.model_index.insert(
            model.name.clone(),
            ModelLocation {
                uri: uri.clone(),
                model_name: model.name.clone(),
                range: model.name_range,
            },
        );
        if let Some(ref table) = model.table_name {
            self.table_index.insert(table.clone(), model.name.clone());
        }
    }

    /// Remove the index entries `old` (the models of `uri`) own; returns the removed model names
    /// and tables. Entries another file registered for the same name are left alone.
    fn drop_index_entries(&self, uri: &Uri, old: &[Model]) -> (Vec<String>, Vec<String>) {
        let mut names = Vec::new();
        let mut tables = Vec::new();
        for model in old {
            let owned = self
                .model_index
                .get(&model.name)
                .is_some_and(|loc| loc.uri == *uri);
            if !owned {
                continue;
            }
            if let Some(ref table) = model.table_name {
                if self
                    .table_index
                    .remove_if(table, |_, owner| *owner == model.name)
                    .is_some()
                {
                    tables.push(table.clone());
                }
            }
            self.model_index.remove(&model.name);
            names.push(model.name.clone());
        }
        (names, tables)
    }

    /// Re-register, from the files that still define them, names and tables whose entry was
    /// dropped but no longer has an owner.
    fn restore_index_entries(&self, names: &[String], tables: &[String]) {
        let names: Vec<&String> = names
            .iter()
            .filter(|n| !self.model_index.contains_key(*n))
            .collect();
        let tables: Vec<&String> = tables
            .iter()
            .filter(|t| !self.table_index.contains_key(*t))
            .collect();
        if names.is_empty() && tables.is_empty() {
            return;
        }
        for entry in self.file_models.iter() {
            for model in entry.value() {
                if names.contains(&&model.name) && !self.model_index.contains_key(&model.name) {
                    self.model_index.insert(
                        model.name.clone(),
                        ModelLocation {
                            uri: entry.key().clone(),
                            model_name: model.name.clone(),
                            range: model.name_range,
                        },
                    );
                }
                if let Some(table) = &model.table_name {
                    if tables.contains(&table) && !self.table_index.contains_key(table) {
                        self.table_index.insert(table.clone(), model.name.clone());
                    }
                }
            }
        }
    }

    /// Replace a file's migration facts atomically, keeping revision_index in sync.
    pub fn update_migration(&self, uri: &Uri, mf: MigrationFile) {
        let old_rev = self
            .migration_files
            .get(uri)
            .and_then(|old| old.revision.clone());
        if let Some(rev) = old_rev {
            if mf.revision.as_ref() != Some(&rev) {
                self.release_revision(&rev, uri);
            }
        }
        if let Some(ref rev) = mf.revision {
            // First definer owns the revision; a second file defining it does not steal it.
            self.revision_index
                .entry(rev.clone())
                .or_insert_with(|| uri.clone());
        }
        self.migration_files.insert(uri.clone(), mf);
    }

    /// Forget a file's migration facts (the file stopped being a migration, or was deleted).
    /// Its revision leaves the index only when this file owns it; another file that defines the
    /// same revision then takes it over.
    pub fn remove_migration(&self, uri: &Uri) {
        if let Some((_, mf)) = self.migration_files.remove(uri) {
            if let Some(ref rev) = mf.revision {
                self.release_revision(rev, uri);
            }
        }
    }

    /// Drop `uri`'s ownership of `rev` and restore it from another file defining it.
    fn release_revision(&self, rev: &str, uri: &Uri) {
        let owned = self.revision_index.get(rev).is_some_and(|o| *o == *uri);
        if !owned {
            return;
        }
        self.revision_index.remove(rev);
        let other = self
            .migration_files
            .iter()
            .filter(|e| e.key() != uri && e.value().revision.as_deref() == Some(rev))
            .map(|e| e.key().clone())
            .min_by(|a, b| a.as_str().cmp(b.as_str()));
        if let Some(other) = other {
            self.revision_index.insert(rev.to_string(), other);
        }
    }

    /// Replace a file's mixins (classes models in other files may inherit from).
    pub fn update_mixins(&self, uri: &Uri, mixins: Vec<Mixin>) {
        if mixins.is_empty() {
            self.file_mixins.remove(uri);
        } else {
            self.file_mixins.insert(uri.clone(), mixins);
        }
    }

    /// Replace a file's non-model facts (declarative bases, Core tables, ...).
    pub fn update_facts(&self, uri: &Uri, facts: FileFacts) {
        self.file_facts.insert(uri.clone(), facts);
    }

    /// Replace the annotated type aliases a file defines, pruning those it no longer defines
    /// from the global alias index (an alias another file still defines is kept).
    pub fn update_aliases(&self, uri: &Uri, aliases: HashMap<String, AliasDef>) {
        let old = if aliases.is_empty() {
            self.file_aliases.remove(uri).map(|(_, v)| v)
        } else {
            self.file_aliases.insert(uri.clone(), aliases.clone())
        };
        for (name, def) in &aliases {
            self.annotated_alias_index.insert(name.clone(), def.clone());
        }
        for name in old.iter().flat_map(|o| o.keys()) {
            if aliases.contains_key(name) {
                continue;
            }
            let other = self
                .file_aliases
                .iter()
                .find_map(|e| e.value().get(name).cloned());
            match other {
                Some(def) => {
                    self.annotated_alias_index.insert(name.clone(), def);
                }
                None => {
                    self.annotated_alias_index.remove(name);
                }
            }
        }
    }

    /// Model by class name (model_index → file_models). Clones the model.
    pub fn find_model(&self, name: &str) -> Option<(Uri, Model)> {
        let uri = self.model_index.get(name)?.uri.clone();
        let models = self.file_models.get(&uri)?;
        let model = models.iter().find(|m| m.name == name)?.clone();
        Some((uri, model))
    }

    /// Model owning ORM table `table` (table_index → file_models).
    pub fn model_for_table(&self, table: &str) -> Option<(Uri, Model)> {
        let name = self.table_index.get(table)?.clone();
        self.find_model(&name)
    }

    /// Resolve a ForeignKeyRef to its target model and column. A schema prefix is stripped
    /// (`s.t.c`); `fk.table` may also be a class name (`ForeignKey(Model.col)`), in which case a
    /// column is matched by attribute name when no DB name matches. Returns None when the target
    /// table is unknown.
    pub fn resolve_fk_target(&self, fk: &ForeignKeyRef) -> Option<(Uri, Model, Option<Column>)> {
        let table = short_name(&fk.table);
        let (uri, model, by_class) = match self.model_for_table(table) {
            Some((u, m)) => (u, m, false),
            None => {
                let (u, m) = self.find_model(table)?;
                (u, m, true)
            }
        };
        let column = model
            .column_by_db_name(&fk.column)
            .or_else(|| by_class.then(|| model.column(&fk.column)).flatten())
            .cloned();
        Some((uri, model, column))
    }

    /// Link cross-file class hierarchies, in pass 2 once every file is indexed (a base and its
    /// subclasses are extracted in any order):
    ///
    /// 1. table-less classes whose base chain reaches a declarative base or a model become
    ///    models (single-table-inheritance subclasses, or models missing `__tablename__`);
    /// 2. every model's `inherited` attributes and `declarative_root` are rebuilt from its
    ///    bases, with `origin` naming the file an attribute was copied from.
    ///
    /// Idempotent: promotions of a previous run are undone first.
    pub fn link_inheritance(&self) {
        self.unpromote();

        let mixins: Vec<(Uri, Mixin)> = self
            .file_mixins
            .iter()
            .flat_map(|e| {
                let uri = e.key().clone();
                e.value()
                    .iter()
                    .map(|m| (uri.clone(), m.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut by_name: MixinsByName = HashMap::new();
        for entry in &mixins {
            by_name.entry(&entry.1.name).or_default().push(entry);
        }
        let mut link = Link {
            mixins: by_name,
            models: HashMap::new(),
            roots: self
                .file_facts
                .iter()
                .flat_map(|e| {
                    e.value()
                        .declarative_bases
                        .iter()
                        .map(|b| b.name.clone())
                        .collect::<Vec<_>>()
                })
                .collect(),
        };
        for entry in self.file_models.iter() {
            for m in entry.value() {
                link.models
                    .entry(m.name.clone())
                    .or_default()
                    .push((entry.key().clone(), m.bases.clone()));
            }
        }

        // 1. Promote table-less subclasses of models / declarative bases to models.
        let mut promoted: Vec<(Uri, Model)> = Vec::new();
        for (uri, mixin) in &mixins {
            if mixin.is_abstract || link.roots.contains(&mixin.name) {
                continue;
            }
            let chain = link.chain(&mixin.bases, uri, &mut Vec::new());
            if !chain.model && chain.root.is_none() {
                continue;
            }
            if self
                .file_models
                .get(uri)
                .is_some_and(|ms| ms.iter().any(|m| m.name == mixin.name))
            {
                continue;
            }
            promoted.push((
                uri.clone(),
                Model {
                    name: mixin.name.clone(),
                    table_name: None,
                    bases: mixin.bases.clone(),
                    columns: mixin.attributes.columns.clone(),
                    relationships: mixin.attributes.relationships.clone(),
                    inherited: Attributes::default(),
                    table_args: Vec::new(),
                    duplicate_columns: Vec::new(),
                    docstring: None,
                    name_range: mixin.name_range,
                    full_range: mixin.full_range,
                    schema: None,
                    declarative_root: chain.root,
                    has_repr: false,
                    methods: Vec::new(),
                    association_proxies: Vec::new(),
                },
            ));
        }
        for (uri, model) in promoted {
            link.models
                .entry(model.name.clone())
                .or_default()
                .push((uri.clone(), model.bases.clone()));
            self.promoted
                .entry(uri.clone())
                .or_default()
                .push(model.name.clone());
            if !self.model_index.contains_key(&model.name) {
                self.index_model(&uri, &model);
            }
            self.file_models.entry(uri).or_default().push(model);
        }

        // 2. Inherited attributes (mixins) and declarative roots.
        let uris: Vec<Uri> = self.file_models.iter().map(|e| e.key().clone()).collect();
        for uri in &uris {
            let Some(mut models) = self.file_models.get_mut(uri) else {
                continue;
            };
            for model in models.iter_mut() {
                let mut inherited = Attributes::default();
                inherit(
                    &link.mixins,
                    &model.bases,
                    uri,
                    uri,
                    model,
                    &mut inherited,
                    &mut Vec::new(),
                );
                model.inherited = inherited;
                if let Some(root) = link.chain(&model.bases, uri, &mut Vec::new()).root {
                    model.declarative_root = Some(root);
                }
            }
        }

        // 3. Single-table-inheritance subclasses also inherit their parent models' attributes.
        // Clone the candidates out first: collecting walks `file_models` again, and holding a
        // guard across that deadlocks under a concurrent writer.
        let candidates: Vec<(Uri, Model)> = uris
            .iter()
            .flat_map(|uri| {
                self.file_models
                    .get(uri)
                    .map(|ms| {
                        ms.iter()
                            .filter(|m| m.table_name.is_none())
                            .map(|m| (uri.clone(), m.clone()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect();
        let mut sti: Vec<(Uri, String, Attributes)> = Vec::new();
        for (uri, model) in &candidates {
            let mut attrs = Attributes::default();
            self.collect_parent_attributes(
                &link,
                &model.bases,
                uri,
                uri,
                model,
                &mut attrs,
                &mut vec![(uri.clone(), model.name.clone())],
            );
            if !attrs.columns.is_empty() || !attrs.relationships.is_empty() {
                sti.push((uri.clone(), model.name.clone(), attrs));
            }
        }
        for (uri, name, attrs) in sti {
            let Some(mut models) = self.file_models.get_mut(&uri) else {
                continue;
            };
            let Some(model) = models.iter_mut().find(|m| m.name == name) else {
                continue;
            };
            for (n, c) in attrs.columns {
                model.inherited.columns.entry(n).or_insert(c);
            }
            for (n, r) in attrs.relationships {
                model.inherited.relationships.entry(n).or_insert(r);
            }
        }
    }

    /// Merge into `into` the declared and inherited attributes of every model among `bases`
    /// (and of their model ancestors). `model` is the subclass: its own attributes win.
    #[allow(clippy::too_many_arguments)]
    fn collect_parent_attributes(
        &self,
        link: &Link,
        bases: &[String],
        from: &Uri,
        model_uri: &Uri,
        model: &Model,
        into: &mut Attributes,
        seen: &mut Vec<(Uri, String)>,
    ) {
        for base in bases {
            let short = short_name(base);
            let Some((parent_uri, parent_bases)) = link.pick_model(short, from) else {
                continue;
            };
            let key = (parent_uri.clone(), short.to_string());
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let parent = self
                .file_models
                .get(parent_uri)
                .and_then(|ms| ms.iter().find(|m| m.name == short).cloned());
            if let Some(parent) = parent {
                let origin = (parent_uri != model_uri).then(|| parent_uri.clone());
                for (n, c) in parent.columns.iter().chain(parent.inherited.columns.iter()) {
                    if model.column(n).is_none() {
                        into.columns.entry(n.clone()).or_insert_with(|| {
                            let mut c = c.clone();
                            if c.origin.is_none() {
                                c.origin = origin.clone();
                            }
                            c
                        });
                    }
                }
                for (n, r) in parent
                    .relationships
                    .iter()
                    .chain(parent.inherited.relationships.iter())
                {
                    if model.relationship(n).is_none() {
                        into.relationships.entry(n.clone()).or_insert_with(|| {
                            let mut r = r.clone();
                            if r.origin.is_none() {
                                r.origin = origin.clone();
                            }
                            r
                        });
                    }
                }
            }
            let parent_bases = parent_bases.clone();
            self.collect_parent_attributes(
                link,
                &parent_bases,
                parent_uri,
                model_uri,
                model,
                into,
                seen,
            );
        }
    }

    /// Remove the models a previous `link_inheritance` promoted from table-less classes.
    fn unpromote(&self) {
        let entries: Vec<(Uri, Vec<String>)> = self
            .promoted
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();
        self.promoted.clear();
        for (uri, names) in entries {
            let gone = {
                let Some(mut models) = self.file_models.get_mut(&uri) else {
                    continue;
                };
                let all = std::mem::take(&mut *models);
                let (gone, keep): (Vec<Model>, Vec<Model>) =
                    all.into_iter().partition(|m| names.contains(&m.name));
                *models = keep;
                gone
            };
            let (n, t) = self.drop_index_entries(&uri, &gone);
            self.restore_index_entries(&n, &t);
        }
    }

    /// The parse tree of `uri`: the retained one (open files) or, for a closed file, a fresh
    /// parse of its stored source. `None` when neither a tree nor a source is stored.
    pub fn tree_for(&self, uri: &Uri) -> Option<Tree> {
        if let Some(t) = self.parse_trees.get(uri) {
            return Some(t.clone());
        }
        let source = self.file_sources.get(uri)?;
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .ok()?;
        parser.parse(source.as_str(), None)
    }

    /// Drop the retained tree of `uri` unless the file is open in the editor.
    pub fn release_tree_if_closed(&self, uri: &Uri) {
        if !self.open_uris.contains_key(uri) {
            self.parse_trees.remove(uri);
        }
    }

    /// Remove a file's facts from every map and clear its diagnostics entry.
    /// Caller is responsible for publishing an empty diagnostics list to the client.
    pub fn remove_file(&self, uri: &Uri) {
        self.file_mixins.remove(uri);
        self.file_facts.remove(uri);
        self.promoted.remove(uri);
        self.update_aliases(uri, HashMap::new());
        if let Some((_, old_models)) = self.file_models.remove(uri) {
            let (names, tables) = self.drop_index_entries(uri, &old_models);
            self.restore_index_entries(&names, &tables);
        }
        self.file_sources.remove(uri);
        self.parse_trees.remove(uri);
        self.remove_migration(uri);
        self.diagnostics.remove(uri);
    }
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self::new()
    }
}

type MixinsByName<'a> = HashMap<&'a str, Vec<&'a (Uri, Mixin)>>;

/// Last dotted segment: `pkg.mod.Base` → `Base`, `schema.table` → `table`.
fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// A base resolves to a candidate in the same file, else to the only one in the workspace;
/// an ambiguous name is not followed.
fn pick<'a, T>(candidates: &[&'a (Uri, T)], from: &Uri) -> Option<&'a (Uri, T)> {
    match candidates.iter().find(|(u, _)| u == from) {
        Some(local) => Some(*local),
        None => match candidates {
            [only] => Some(*only),
            _ => None,
        },
    }
}

/// Workspace-wide class lookup for the link step.
struct Link<'a> {
    mixins: MixinsByName<'a>,
    /// Model name → (file, base names), one entry per definition.
    models: HashMap<String, Vec<(Uri, Vec<String>)>>,
    /// Names of declarative bases (`class Base(DeclarativeBase)`, `Base = declarative_base()`).
    roots: std::collections::HashSet<String>,
}

/// What a base chain reaches.
#[derive(Default)]
struct Chain {
    /// Passes through a mapped model.
    model: bool,
    /// Name of the first declarative base reached.
    root: Option<String>,
}

impl Link<'_> {
    fn pick_model(&self, name: &str, from: &Uri) -> Option<(&Uri, &Vec<String>)> {
        let all = self.models.get(name)?;
        let found = all
            .iter()
            .find(|(u, _)| u == from)
            .or(match all.as_slice() {
                [only] => Some(only),
                _ => None,
            })?;
        Some((&found.0, &found.1))
    }

    /// Follow `bases` (named in file `from`) through models and mixins across files.
    fn chain(&self, bases: &[String], from: &Uri, seen: &mut Vec<(Uri, String)>) -> Chain {
        let mut out = Chain::default();
        for base in bases {
            let short = short_name(base);
            if self.roots.contains(short) {
                out.root.get_or_insert_with(|| short.to_string());
                continue;
            }
            let (uri, next): (&Uri, &[String]) = if let Some((u, b)) = self.pick_model(short, from)
            {
                out.model = true;
                (u, b.as_slice())
            } else if let Some((u, m)) = self.mixins.get(short).and_then(|c| pick(c, from)) {
                (u, m.bases.as_slice())
            } else {
                continue;
            };
            let key = (uri.clone(), short.to_string());
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let sub = self.chain(next, uri, seen);
            out.model |= sub.model;
            if out.root.is_none() {
                out.root = sub.root;
            }
        }
        out
    }
}

/// Merge into `into` the attributes of each base named in file `from`, then of its ancestors. A
/// base resolves to a mixin of that name in the same file, else to the only one in the workspace;
/// an ambiguous name is not followed. The model's own (and same-file inherited) attributes win,
/// then earlier bases, as in Python's MRO. Attributes declared in a file other than `model_uri`
/// carry that file as their `origin`.
fn inherit<'a>(
    by_name: &MixinsByName<'a>,
    bases: &[String],
    from: &Uri,
    model_uri: &Uri,
    model: &Model,
    into: &mut Attributes,
    seen: &mut Vec<&'a (Uri, Mixin)>,
) {
    for base in bases {
        let Some(candidates) = by_name.get(short_name(base)) else {
            continue;
        };
        let Some(found) = pick(candidates, from) else {
            continue;
        };
        if seen.iter().any(|s| std::ptr::eq(*s, found)) {
            continue;
        }
        seen.push(found);
        let (uri, mixin) = found;
        let origin = (uri != model_uri).then(|| uri.clone());
        for (name, col) in &mixin.attributes.columns {
            if !model.columns.contains_key(name) {
                into.columns.entry(name.clone()).or_insert_with(|| {
                    let mut col = col.clone();
                    col.origin = origin.clone();
                    col
                });
            }
        }
        for (name, rel) in &mixin.attributes.relationships {
            if !model.relationships.contains_key(name) {
                into.relationships.entry(name.clone()).or_insert_with(|| {
                    let mut rel = rel.clone();
                    rel.origin = origin.clone();
                    rel
                });
            }
        }
        inherit(by_name, &mixin.bases, uri, model_uri, model, into, seen);
    }
}

// ── Scan scope (REQ-CFG-02/03) ───────────────────────────────────────────────

/// Decides which `.py` files the workspace scan and the watchers index, from the
/// `model_paths` and `alembic_path` config keys.
pub struct ScopeFilter {
    model_paths: Vec<ModelPath>,
    alembic_path: Option<std::path::PathBuf>,
}

struct ModelPath {
    dir: std::path::PathBuf,
    glob: Option<globset::GlobMatcher>,
}

fn normalize_rel(p: &str) -> &str {
    p.trim_start_matches("./").trim_end_matches('/')
}

impl ScopeFilter {
    pub fn new(cfg: &Config) -> Self {
        let model_paths = cfg
            .model_paths
            .iter()
            .map(|p| normalize_rel(p))
            .filter(|p| !p.is_empty())
            .map(|p| ModelPath {
                dir: std::path::PathBuf::from(p),
                glob: globset::Glob::new(p).ok().map(|g| g.compile_matcher()),
            })
            .collect();
        let alembic_path = cfg
            .alembic_path
            .as_deref()
            .map(normalize_rel)
            .filter(|p| !p.is_empty())
            .map(std::path::PathBuf::from);
        Self {
            model_paths,
            alembic_path,
        }
    }

    /// Is `rel` inside a directory that holds Alembic revision files when no `alembic_path` is
    /// set: any `versions` directory (covers `migrations/versions`, `alembic/versions` and a
    /// `script_location` ending in `versions`) or a `versions_*` sibling of a multi-location setup?
    fn in_alembic_landmark(&self, rel: &std::path::Path) -> bool {
        let Some(dir) = rel.parent() else {
            return false;
        };
        dir.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|n| n == "versions" || n.starts_with("versions_"))
        })
    }

    fn in_model_paths(&self, rel: &std::path::Path) -> bool {
        self.model_paths.iter().any(|mp| {
            rel.starts_with(&mp.dir)
                || mp
                    .glob
                    .as_ref()
                    .is_some_and(|g| rel.ancestors().any(|a| g.is_match(a)))
        })
    }

    /// Should the file at workspace-relative `rel` with text `source` be indexed?
    ///
    /// * Neither SQLAlchemy nor Alembic code: never.
    /// * Under `alembic_path`: yes. With `alembic_path` set, Alembic-only files elsewhere
    ///   are not migrations and are skipped.
    /// * `alembic_path` unset: Alembic code is a migration only inside a discovered
    ///   revision directory (`in_alembic_landmark`); Alembic-only files elsewhere are skipped.
    /// * Non-empty `model_paths`: a SQLAlchemy file must match one of them (an Alembic file
    ///   found by auto-discovery is still a migration).
    pub fn admits(&self, rel: &std::path::Path, source: &str) -> bool {
        use crate::parsing::python::{has_alembic_indicators, has_sqlalchemy_indicators};
        let sqla = has_sqlalchemy_indicators(source);
        let alembic = has_alembic_indicators(source);
        if !sqla && !alembic {
            return false;
        }
        if let Some(ap) = &self.alembic_path {
            if rel.starts_with(ap) {
                return true;
            }
            if !sqla {
                return false;
            }
        } else if alembic && self.in_alembic_landmark(rel) {
            return true;
        } else if !sqla {
            return false;
        }
        self.model_paths.is_empty() || self.in_model_paths(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alembic::DownRevision;
    use crate::model::types::{ColumnArgs, MappedType, Range};
    use std::collections::HashMap;

    fn make_uri(s: &str) -> Uri {
        s.parse().expect("valid URI")
    }

    fn make_model(name: &str, table: &str) -> Model {
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: Range::default(),
            full_range: Range::default(),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn make_migration(revision: &str, down: Option<&str>) -> MigrationFile {
        MigrationFile {
            revision: Some(revision.to_string()),
            down_revision: match down {
                Some(r) => DownRevision::Single(r.to_string()),
                None => DownRevision::None,
            },
            message: None,
            revision_range: None,
            down_revision_range: None,
            branch_labels: Vec::new(),
            depends_on: Vec::new(),
            op_calls: vec![],
            down_revision_refs: vec![],
            depends_on_refs: vec![],
        }
    }

    #[test]
    fn link_inheritance_tracks_a_base_in_another_file_across_edits() {
        let state = WorkspaceState::new();
        let index = |path: &str, src: &str| {
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_python::LANGUAGE.into())
                .expect("load python grammar");
            let tree = parser.parse(src, None).expect("parse");
            let (models, mixins) =
                crate::parsing::extractor::extract_classes(src, &tree, &DashMap::new());
            let uri = make_uri(path);
            state.file_sources.insert(uri.clone(), src.to_string());
            state.parse_trees.insert(uri.clone(), tree);
            state.update_file(&uri, models);
            state.update_mixins(&uri, mixins);
        };
        let base = |body: &str| {
            format!(
                "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\
                 class Base(DeclarativeBase):\n    pass\n\
                 class Model(Base):\n    __abstract__ = True\n{body}"
            )
        };
        let id_is_pk = || {
            let models = state
                .file_models
                .get(&make_uri("file:///p/models.py"))
                .expect("indexed");
            models[0].column("id").map(|c| c.args.primary_key)
        };

        // The subclass is indexed before its base, as an unordered workspace scan may do.
        index(
            "file:///p/models.py",
            "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Model\n\
             class User(Model):\n    __tablename__ = 'users'\n    name: Mapped[str] = mapped_column()\n",
        );
        index(
            "file:///p/base.py",
            &base("    id: Mapped[int] = mapped_column(primary_key=True)\n"),
        );
        state.link_inheritance();
        assert_eq!(id_is_pk(), Some(true));

        // Removing the column from the base drops it from the subclass on the next link.
        index("file:///p/base.py", &base(""));
        state.link_inheritance();
        assert_eq!(id_is_pk(), None);
    }

    #[test]
    fn update_file_populates_reverse_indexes() {
        let state = WorkspaceState::new();
        let uri = make_uri("file:///tmp/models.py");
        state.update_file(&uri, vec![make_model("User", "users")]);

        assert!(state.model_index.contains_key("User"));
        assert_eq!(
            state
                .table_index
                .get("users")
                .as_deref()
                .map(String::as_str),
            Some("User")
        );
        assert_eq!(state.file_models.get(&uri).map(|m| m.len()), Some(1));
    }

    #[test]
    fn update_file_purges_old_reverse_index_entries() {
        let state = WorkspaceState::new();
        let uri = make_uri("file:///tmp/models.py");

        state.update_file(&uri, vec![make_model("User", "users")]);
        state.update_file(&uri, vec![make_model("Post", "posts")]);

        assert!(
            !state.model_index.contains_key("User"),
            "old model must be purged"
        );
        assert!(
            !state.table_index.contains_key("users"),
            "old table must be purged"
        );
        assert!(state.model_index.contains_key("Post"));
        assert!(state.table_index.contains_key("posts"));
    }

    #[test]
    fn remove_file_clears_all_entries() {
        let state = WorkspaceState::new();
        let uri = make_uri("file:///tmp/models.py");
        state.update_file(&uri, vec![make_model("User", "users")]);
        state.remove_file(&uri);

        assert!(!state.file_models.contains_key(&uri));
        assert!(!state.model_index.contains_key("User"));
        assert!(!state.table_index.contains_key("users"));
    }

    #[test]
    fn revision_owner_survives_removal_of_a_duplicate_definer() {
        let state = WorkspaceState::new();
        let a = make_uri("file:///tmp/a.py");
        let b = make_uri("file:///tmp/b.py");
        state.update_migration(&a, make_migration("dup", None));
        state.update_migration(&b, make_migration("dup", None));
        assert_eq!(state.revision_index.get("dup").as_deref(), Some(&a));

        // The non-owner leaving does not drop the mapping.
        state.remove_migration(&b);
        assert_eq!(state.revision_index.get("dup").as_deref(), Some(&a));

        // The owner leaving hands the revision to the remaining definer.
        state.update_migration(&b, make_migration("dup", None));
        state.remove_migration(&a);
        assert_eq!(state.revision_index.get("dup").as_deref(), Some(&b));
        assert!(!state.migration_files.contains_key(&a));

        state.remove_migration(&b);
        assert!(!state.revision_index.contains_key("dup"));
    }

    #[test]
    fn editing_a_duplicate_definer_keeps_the_other_mapping() {
        let state = WorkspaceState::new();
        let a = make_uri("file:///tmp/a.py");
        let b = make_uri("file:///tmp/b.py");
        state.update_migration(&a, make_migration("dup", None));
        state.update_migration(&b, make_migration("dup", None));
        // `a` (the owner) renames its revision: `b` takes `dup` over.
        state.update_migration(&a, make_migration("other", None));
        assert_eq!(state.revision_index.get("dup").as_deref(), Some(&b));
        assert_eq!(state.revision_index.get("other").as_deref(), Some(&a));
    }

    #[test]
    fn update_migration_tracks_revision_index() {
        let state = WorkspaceState::new();
        let uri = make_uri("file:///tmp/v1.py");
        state.update_migration(&uri, make_migration("abc123", None));

        assert_eq!(state.revision_index.get("abc123").as_deref(), Some(&uri));
    }

    #[test]
    fn update_migration_purges_old_revision() {
        let state = WorkspaceState::new();
        let uri = make_uri("file:///tmp/v1.py");
        state.update_migration(&uri, make_migration("abc123", None));
        state.update_migration(&uri, make_migration("def456", Some("abc123")));

        assert!(
            !state.revision_index.contains_key("abc123"),
            "old revision must be purged"
        );
        assert!(state.revision_index.contains_key("def456"));
    }

    #[test]
    fn remove_file_clears_migration_revision() {
        let state = WorkspaceState::new();
        let uri = make_uri("file:///tmp/v1.py");
        state.update_migration(&uri, make_migration("abc123", None));
        state.remove_file(&uri);

        assert!(!state.migration_files.contains_key(&uri));
        assert!(!state.revision_index.contains_key("abc123"));
    }

    #[test]
    fn mapped_type_display() {
        assert_eq!(MappedType::Int.to_string(), "int");
        assert_eq!(MappedType::Str.to_string(), "str");
        assert_eq!(
            MappedType::Optional(Box::new(MappedType::Str)).to_string(),
            "Optional[str]"
        );
        assert_eq!(
            MappedType::List("Post".to_string()).to_string(),
            "list[Post]"
        );
        assert_eq!(
            MappedType::ForwardRef("User".to_string()).to_string(),
            "\"User\""
        );
        assert_eq!(
            MappedType::SqlType {
                name: "String".to_string(),
                args: vec!["120".to_string()]
            }
            .to_string(),
            "String(120)"
        );
        assert_eq!(MappedType::Unknown("Any".to_string()).to_string(), "Any");
    }
    fn index_src(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        let tree = parser.parse(src, None).expect("parse");
        let (models, mixins) =
            crate::parsing::extractor::extract_classes(src, &tree, &DashMap::new());
        let uri = make_uri(path);
        state.file_sources.insert(uri.clone(), src.to_string());
        state.update_file(&uri, models);
        state.update_mixins(&uri, mixins);
        state.update_facts(&uri, crate::parsing::facts::extract_file_facts(src, &tree));
        uri
    }

    const BASE_PY: &str =
        "from sqlalchemy.orm import DeclarativeBase\nclass Base(DeclarativeBase):\n    pass\n";
    const EMP_PY: &str = "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Base\n\
        class Employee(Base):\n    __tablename__ = 'employees'\n    id: Mapped[int] = mapped_column('emp_id', primary_key=True)\n";

    #[test]
    fn duplicate_name_in_two_files_survives_either_changing() {
        let state = WorkspaceState::new();
        let a = make_uri("file:///p/a.py");
        let b = make_uri("file:///p/b.py");
        state.update_file(&a, vec![make_model("User", "users")]);
        state.update_file(&b, vec![make_model("User", "users")]);
        assert_eq!(
            state.model_index.get("User").map(|l| l.uri.clone()),
            Some(b.clone())
        );

        // The owner drops the class: the other definition is restored.
        state.update_file(&b, vec![]);
        assert_eq!(
            state.model_index.get("User").map(|l| l.uri.clone()),
            Some(a.clone())
        );
        assert_eq!(
            state.table_index.get("users").map(|t| t.value().clone()),
            Some("User".to_string())
        );

        // A non-owner changing leaves the entry alone.
        state.update_file(&b, vec![make_model("Post", "posts")]);
        state.update_file(&b, vec![]);
        assert_eq!(
            state.model_index.get("User").map(|l| l.uri.clone()),
            Some(a.clone())
        );

        state.remove_file(&a);
        assert!(!state.model_index.contains_key("User"));
        assert!(!state.table_index.contains_key("users"));
    }

    #[test]
    fn alias_index_is_pruned_when_a_file_stops_defining_an_alias() {
        let state = WorkspaceState::new();
        let a = make_uri("file:///p/a.py");
        let b = make_uri("file:///p/b.py");
        let args = AliasDef {
            foreign_key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs {
                primary_key: true,
                nullable: false,
                explicit_nullable_false: false,
                explicit_nullable_true: false,
                unique: false,
                index: false,
                default: None,
                server_default: None,
                unresolved_alias: false,
            },
        };
        let one = |n: &str| HashMap::from([(n.to_string(), args.clone())]);
        state.update_aliases(&a, one("Pk"));
        state.update_aliases(&b, one("Pk"));
        state.update_aliases(&a, HashMap::new());
        assert!(
            state.annotated_alias_index.contains_key("Pk"),
            "b still defines it"
        );
        state.remove_file(&b);
        assert!(!state.annotated_alias_index.contains_key("Pk"));
    }

    #[test]
    fn cross_file_subclasses_are_promoted_idempotently_with_origin() {
        let state = WorkspaceState::new();
        let mgr = index_src(
            &state,
            "file:///p/mgr.py",
            "from sqlalchemy.orm import Mapped, mapped_column, relationship\nfrom emp import Employee\n\
             class Manager(Employee):\n    reports: Mapped[list['Report']] = relationship()\n",
        );
        let nt = index_src(
            &state,
            "file:///p/nt.py",
            "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Base\n\
             class NoTable(Base):\n    id: Mapped[int] = mapped_column(primary_key=True)\n\
             class Abs(Base):\n    __abstract__ = True\n    x: Mapped[int] = mapped_column()\n",
        );
        let emp = index_src(&state, "file:///p/emp.py", EMP_PY);
        index_src(&state, "file:///p/base.py", BASE_PY);

        for _ in 0..2 {
            state.link_inheritance();
            let ms = state.file_models.get(&mgr).expect("mgr");
            assert_eq!(ms.len(), 1, "promoted exactly once");
            let m = &ms[0];
            assert_eq!(m.name, "Manager");
            assert_eq!(m.table_name, None);
            assert_eq!(m.declarative_root.as_deref(), Some("Base"));
            let id = m
                .inherited
                .columns
                .get("id")
                .expect("parent column inherited");
            assert_eq!(id.origin.as_ref(), Some(&emp));

            let ns = state.file_models.get(&nt).expect("nt");
            let names: Vec<&str> = ns.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, ["NoTable"], "abstract class is not promoted");
            assert_eq!(ns[0].table_name, None);
            assert_eq!(ns[0].declarative_root.as_deref(), Some("Base"));
            assert!(state.model_index.contains_key("Manager"));
        }

        // The parent stops being a model: the promotion is undone on the next link.
        index_src(&state, "file:///p/emp.py", "x = 1\n");
        state.link_inheritance();
        assert!(
            !state
                .file_models
                .get(&mgr)
                .expect("mgr")
                .iter()
                .any(|m| m.name == "Manager")
        );
        assert!(!state.model_index.contains_key("Manager"));
    }

    #[test]
    fn cross_file_mixin_attributes_carry_their_origin() {
        let state = WorkspaceState::new();
        let mx = index_src(
            &state,
            "file:///p/mx.py",
            "from sqlalchemy.orm import Mapped, mapped_column\nclass Stamp:\n    created: Mapped[int] = mapped_column()\n",
        );
        let m = index_src(
            &state,
            "file:///p/m.py",
            "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Base\nfrom mx import Stamp\n\
             class User(Stamp, Base):\n    __tablename__ = 'users'\n    id: Mapped[int] = mapped_column(primary_key=True)\n",
        );
        index_src(&state, "file:///p/base.py", BASE_PY);
        state.link_inheritance();
        let ms = state.file_models.get(&m).expect("m");
        let created = ms[0].inherited.columns.get("created").expect("inherited");
        assert_eq!(created.origin.as_ref(), Some(&mx));
        assert_eq!(ms[0].declarative_root.as_deref(), Some("Base"));
    }

    /// REQ-EXTRACT-07d/09, E30 §11.2 rows 6/7: bases and mixins imported under an alias link
    /// exactly like the plain spelling (columns inherited, root resolved, STI promotion).
    #[test]
    fn aliased_bases_and_mixins_link_like_plain_ones() {
        for (mixin_imp, base_imp, emp_imp, mixin, base, emp) in [
            (
                "from mx import IdMixin",
                "from base import Base",
                "from emp import Employee",
                "IdMixin",
                "Base",
                "Employee",
            ),
            (
                "from mx import IdMixin as IdM",
                "from base import Base as SuperBase",
                "from emp import Employee as Emp",
                "IdM",
                "SuperBase",
                "Emp",
            ),
        ] {
            let state = WorkspaceState::new();
            index_src(
                &state,
                "file:///p/mx.py",
                "from sqlalchemy.orm import Mapped, mapped_column\nclass IdMixin:\n    id: Mapped[int] = mapped_column(primary_key=True)\n",
            );
            index_src(&state, "file:///p/base.py", BASE_PY);
            index_src(&state, "file:///p/emp.py", EMP_PY);
            let m = index_src(
                &state,
                "file:///p/m.py",
                &format!(
                    "from sqlalchemy.orm import Mapped, mapped_column\n{mixin_imp}\n{base_imp}\n\
                     class User({mixin}, {base}):\n    __tablename__ = 'users'\n"
                ),
            );
            let sti = index_src(
                &state,
                "file:///p/sti.py",
                &format!("{emp_imp}\nclass Manager({emp}):\n    pass\n"),
            );
            state.link_inheritance();
            let ms = state.file_models.get(&m).expect("m");
            assert!(
                ms[0].inherited.columns.contains_key("id"),
                "mixin column inherited for `{mixin}`"
            );
            assert_eq!(ms[0].declarative_root.as_deref(), Some("Base"), "{base}");
            let sti_models = state.file_models.get(&sti).expect("sti");
            assert_eq!(
                sti_models
                    .iter()
                    .map(|m| m.name.as_str())
                    .collect::<Vec<_>>(),
                ["Manager"],
                "`{emp}` subclass promoted"
            );
            assert_eq!(sti_models[0].declarative_root.as_deref(), Some("Base"));
        }
    }

    #[test]
    fn resolve_fk_target_handles_table_schema_class_and_db_names() {
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/emp.py", EMP_PY);
        let fk = |table: &str, column: &str| ForeignKeyRef {
            table: table.to_string(),
            column: column.to_string(),
            raw_text: format!("{table}.{column}"),
            range: Range::default(),
            halves: None,
        };
        // table.col, matched by DB name
        let (_, model, col) = state
            .resolve_fk_target(&fk("employees", "emp_id"))
            .expect("t.c");
        assert_eq!(model.name, "Employee");
        assert_eq!(col.expect("column").name, "id");
        // schema.table.col
        let (_, model, col) = state
            .resolve_fk_target(&fk("public.employees", "emp_id"))
            .expect("s.t.c");
        assert_eq!(model.name, "Employee");
        assert!(col.is_some());
        // Model.attribute
        let (_, model, col) = state
            .resolve_fk_target(&fk("Employee", "id"))
            .expect("Model.col");
        assert_eq!(model.name, "Employee");
        assert_eq!(col.expect("column").name, "id");
        // known table, unknown column
        let (_, _, col) = state
            .resolve_fk_target(&fk("employees", "nope"))
            .expect("table known");
        assert!(col.is_none());
        assert!(state.resolve_fk_target(&fk("ghosts", "id")).is_none());
    }

    #[test]
    fn tree_for_reparses_a_closed_file_and_prefers_the_retained_tree() {
        let state = WorkspaceState::new();
        let u = make_uri("file:///closed.py");
        assert!(state.tree_for(&u).is_none());
        state
            .file_sources
            .insert(u.clone(), "class A:\n    x = 1\n".to_string());
        // No retained tree: reparsed from the stored source.
        let t = state.tree_for(&u).expect("reparsed");
        assert_eq!(t.root_node().kind(), "module");
        assert!(!state.parse_trees.contains_key(&u));
        // Closed files release their tree; open ones keep it.
        state.parse_trees.insert(u.clone(), t);
        state.release_tree_if_closed(&u);
        assert!(!state.parse_trees.contains_key(&u));
        state.open_uris.insert(u.clone(), ());
        state
            .parse_trees
            .insert(u.clone(), state.tree_for(&u).expect("tree"));
        state.release_tree_if_closed(&u);
        assert!(state.parse_trees.contains_key(&u));
    }

    fn scope(model_paths: &[&str], alembic_path: Option<&str>) -> ScopeFilter {
        ScopeFilter::new(&Config {
            model_paths: model_paths.iter().map(|s| s.to_string()).collect(),
            alembic_path: alembic_path.map(str::to_string),
            ..Config::default()
        })
    }

    const MODEL_SRC: &str =
        "from sqlalchemy.orm import DeclarativeBase\nclass Base(DeclarativeBase): pass\n";
    const MIG_SRC: &str = "from alembic import op\nrevision = 'a'\n";

    #[test]
    fn scope_filter_defaults_admit_models_anywhere_and_migrations_in_landmarks() {
        let f = scope(&[], None);
        assert!(f.admits(std::path::Path::new("any/m.py"), MODEL_SRC));
        assert!(f.admits(std::path::Path::new("migrations/versions/v.py"), MIG_SRC));
        assert!(f.admits(std::path::Path::new("alembic/versions/v.py"), MIG_SRC));
        assert!(!f.admits(std::path::Path::new("any/x.py"), "x = 1\n"));
    }

    #[test]
    fn scope_filter_does_not_admit_alembic_code_outside_revision_dirs() {
        let f = scope(&[], None);
        // env.py and helpers import alembic but are not revision files.
        assert!(!f.admits(std::path::Path::new("any/v.py"), MIG_SRC));
        assert!(!f.admits(std::path::Path::new("migrations/env.py"), MIG_SRC));
    }

    #[test]
    fn scope_filter_landmark_admits_only_alembic_code_and_respects_model_paths() {
        let f = scope(&["app/models"], None);
        // SQLAlchemy-only file in a versions dir is not exempt from model_paths.
        assert!(!f.admits(std::path::Path::new("migrations/versions/m.py"), MODEL_SRC));
        assert!(f.admits(std::path::Path::new("migrations/versions/1.py"), MIG_SRC));
    }

    #[test]
    fn scope_filter_model_paths_restrict_models_by_dir_and_glob() {
        let f = scope(&["app/models", "svc/*/db"], None);
        assert!(f.admits(std::path::Path::new("app/models/user.py"), MODEL_SRC));
        assert!(f.admits(std::path::Path::new("svc/a/db/user.py"), MODEL_SRC));
        assert!(!f.admits(std::path::Path::new("other/user.py"), MODEL_SRC));
        // Migrations are still auto-discovered.
        assert!(f.admits(std::path::Path::new("migrations/versions/1.py"), MIG_SRC));
    }

    #[test]
    fn scope_filter_alembic_path_restricts_and_extends_migrations() {
        let f = scope(&["app/models"], Some("db/migrations"));
        assert!(f.admits(std::path::Path::new("db/migrations/versions/1.py"), MIG_SRC));
        assert!(!f.admits(std::path::Path::new("migrations/versions/1.py"), MIG_SRC));
        // Under alembic_path wins over a restrictive model_paths.
        assert!(f.admits(std::path::Path::new("db/migrations/env.py"), MODEL_SRC));
        assert!(f.admits(std::path::Path::new("app/models/u.py"), MODEL_SRC));
        assert!(!f.admits(std::path::Path::new("elsewhere/u.py"), MODEL_SRC));
    }
}
