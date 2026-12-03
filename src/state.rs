use std::collections::HashMap;

use dashmap::DashMap;
use tokio::sync::RwLock;
use tower_lsp_server::ls_types::{Diagnostic, Uri};
use tree_sitter::Tree;

use crate::alembic::MigrationFile;
use crate::config::Config;
use crate::model::types::{
    Attributes, Column, FileFacts, ForeignKeyRef, Mixin, Model, ModelLocation, Range, c3_order,
};
use crate::parsing::extractor::AliasDef;
use crate::query::TreeScan;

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
    /// Table name → every (file, class name) mapping it, so a schema-qualified lookup can tell
    /// same-named tables apart (`table_index` keeps one owner per name).
    tables_index: DashMap<String, Vec<(Uri, String)>>,
    pub file_sources: DashMap<Uri, String>,
    /// Parse trees of files open in the editor only (REQ-ARCH-05 memory bound). A closed file's
    /// tree is dropped after pass 1; use [`WorkspaceState::tree_for`] to get one for any file.
    pub parse_trees: DashMap<Uri, Tree>,
    /// The tree of the closed file [`WorkspaceState::tree_for`] parsed last, with its source.
    closed_tree: std::sync::Mutex<Option<(Uri, String, Tree)>>,
    /// The tree scan of the file [`WorkspaceState::tree_scan`] served last, with the source it
    /// was made from.
    scan_cache: std::sync::Mutex<Option<(Uri, String, std::sync::Arc<TreeScan>)>>,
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
    /// Same-file attributes a cross-file base displaced from a model by MRO order (see
    /// `reconcile_mro`), per file, so every link run restores them before settling again.
    demoted: DashMap<Uri, Vec<(String, Attributes)>>,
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
            tables_index: DashMap::new(),
            file_sources: DashMap::new(),
            parse_trees: DashMap::new(),
            closed_tree: std::sync::Mutex::new(None),
            scan_cache: std::sync::Mutex::new(None),
            migration_files: DashMap::new(),
            revision_index: DashMap::new(),
            diagnostics: DashMap::new(),
            open_uris: DashMap::new(),
            annotated_alias_index: DashMap::new(),
            file_aliases: DashMap::new(),
            promoted: DashMap::new(),
            demoted: DashMap::new(),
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
        // Swap the record and drop the demotions under one `file_models` entry guard (lock order
        // file_models -> demoted): a link run that demoted attributes of the replaced models
        // recorded them under this file; they no longer apply to the new models, and a relink
        // can neither slip between the swap and the clear nor see one without the other.
        {
            let mut slot = self.file_models.entry(uri.clone()).or_default();
            *slot = models;
            self.demoted.remove(uri);
        }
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
        if let Some(table) = &model.table_name {
            self.table_index.insert(table.clone(), model.name.clone());
            let key = (uri.clone(), model.name.clone());
            let mut owners = self.tables_index.entry(table.clone()).or_default();
            if !owners.contains(&key) {
                owners.push(key);
            }
        }
    }

    /// Remove the index entries `old` (the models of `uri`) own; returns the removed model names
    /// and tables. Entries another file registered for the same name are left alone.
    fn drop_index_entries(&self, uri: &Uri, old: &[Model]) -> (Vec<String>, Vec<String>) {
        let mut names = Vec::new();
        let mut tables = Vec::new();
        for model in old {
            if let Some(table) = &model.table_name {
                if let Some(mut owners) = self.tables_index.get_mut(table) {
                    owners.retain(|(u, n)| !(u == uri && *n == model.name));
                }
                self.tables_index.remove_if(table, |_, o| o.is_empty());
            }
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

    /// (Uri, class name) of every model mapping ORM table `table`, whatever its schema.
    fn table_owners(&self, table: &str) -> Vec<(Uri, String)> {
        self.tables_index
            .get(table)
            .map(|e| e.value().clone())
            .unwrap_or_default()
    }

    /// Whether `uri` holds a model `name`, with `f` applied to it. Holds one `file_models`
    /// guard for the duration of `f` only.
    fn with_named<R>(&self, uri: &Uri, name: &str, f: impl FnOnce(&Model) -> R) -> Option<R> {
        self.with_named_at(uri, name, None, f)
    }

    /// [`Self::with_named`] trying position `hint` in the file's model list before searching.
    fn with_named_at<R>(
        &self,
        uri: &Uri,
        name: &str,
        hint: Option<usize>,
        f: impl FnOnce(&Model) -> R,
    ) -> Option<R> {
        let models = self.file_models.get(uri)?;
        let hit = hint
            .and_then(|i| models.get(i))
            .filter(|m| m.name == name)
            .or_else(|| models.iter().find(|m| m.name == name));
        hit.map(f)
    }

    /// (Uri, class name) of the model mapping `table` in `schema` (None = unqualified), exact
    /// match only. When several classes map the same (schema, table), the one `table_index`
    /// names wins.
    fn qualified_table_owner(&self, schema: Option<&str>, table: &str) -> Option<(Uri, String)> {
        let mut exact: Vec<(Uri, String)> = self
            .table_owners(table)
            .into_iter()
            .filter(|(uri, name)| {
                self.file_models.get(uri).is_some_and(|models| {
                    models
                        .iter()
                        .find(|m| m.name == *name)
                        .is_some_and(|m| m.schema.as_deref() == schema)
                })
            })
            .collect();
        // The owner `model_for_table` returns: `table_index`'s class name in the file
        // `model_index` holds for it. Same-named classes in several files match on both.
        let indexed = self
            .table_index
            .get(table)
            .map(|n| n.clone())
            .and_then(|n| {
                let uri = self.model_index.get(&n)?.uri.clone();
                Some((uri, n))
            });
        let at = indexed
            .and_then(|(u, n)| exact.iter().position(|(eu, en)| *eu == u && *en == n))
            .unwrap_or_else(|| {
                // No indexed owner among them: the first by (file, class), not by index
                // insertion order.
                exact
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| (a.0.as_str(), &a.1).cmp(&(b.0.as_str(), &b.1)))
                    .map_or(0, |(i, _)| i)
            });
        (at < exact.len()).then(|| exact.swap_remove(at))
    }

    /// Model mapping `table` in `schema` (None = unqualified), exact match only. When several
    /// classes map the same (schema, table), the one `table_index` names wins.
    pub fn model_for_qualified_table(
        &self,
        schema: Option<&str>,
        table: &str,
    ) -> Option<(Uri, Model)> {
        let (uri, name) = self.qualified_table_owner(schema, table)?;
        let models = self.file_models.get(&uri)?;
        let model = models.iter().find(|m| m.name == name)?.clone();
        Some((uri, model))
    }

    /// FK target resolution, the single source of truth. `table` may be schema-qualified
    /// (`s.t`).
    ///
    /// String form (`attribute == false`): the model whose (schema, table) equals the FK's
    /// exactly (an unqualified FK matches a model with no schema); with no exact match, the
    /// single model mapping that bare table name; several candidates and no exact match → None.
    /// The column is matched by SQLAlchemy key (`Column::table_key`, else the DB name); when the
    /// table's model lacks it, the table-less single-table-inheritance subclass declaring it
    /// first (by file, then line) supplies the column while the table owner stays the model. A
    /// class name is not a table here.
    ///
    /// Attribute form: `table` is a class name (last dotted segment; a trailing `.c` is dropped),
    /// falling back to a table name; the column is matched by attribute name first, then DB name.
    pub fn resolve_fk(&self, table: &str, column: &str, attribute: bool) -> Option<FkTarget> {
        self.resolve_fk_site(table, column, attribute, owned_target)
    }

    /// [`Self::resolve_fk`] without copying the model: `f` sees the table owner and the column
    /// (with its declaring file and class) while one `file_models` guard is held, so it must not
    /// touch the workspace maps. The closure's column is (declaration file, declaring class
    /// name, column); the declaring class's own file is only on [`FkColumn::class_uri`].
    pub fn resolve_fk_with<R>(
        &self,
        table: &str,
        column: &str,
        attribute: bool,
        f: impl FnOnce(&Uri, &Model, Option<(&Uri, &str, &Column)>) -> R,
    ) -> Option<R> {
        self.resolve_fk_site(table, column, attribute, |u, m, c| {
            f(u, m, c.map(drop_class_uri))
        })
    }

    /// Resolution core: like [`Self::resolve_fk_with`] with the full [`ColSite`].
    fn resolve_fk_site<R>(
        &self,
        table: &str,
        column: &str,
        attribute: bool,
        f: impl FnOnce(&Uri, &Model, Option<ColSite<'_>>) -> R,
    ) -> Option<R> {
        if attribute {
            let class = short_name(table.strip_suffix(".c").unwrap_or(table));
            let (uri, name) = self
                .model_index
                .get(class)
                .map(|e| (e.uri.clone(), class.to_string()))
                .filter(|(uri, name)| self.with_named(uri, name, |_| ()).is_some())
                .or_else(|| {
                    let name = self.table_index.get(class)?.clone();
                    let uri = self.model_index.get(&name)?.uri.clone();
                    Some((uri, name))
                })?;
            return self.with_named(&uri, &name, |model| {
                let col = model
                    .column(column)
                    .or_else(|| model.column_by_db_name(column));
                f(
                    &uri,
                    model,
                    col.map(|c| col_site(&uri, &uri, &model.name, c)),
                )
            });
        }
        let (uri, name) = self.fk_table_owner(table)?;
        self.resolve_in_owner(
            &uri,
            &name,
            None,
            column,
            false,
            || self.sti_subclasses(&name),
            f,
        )
    }

    /// DB-level column lookup for migration and DDL strings: `table` (schema-qualified allowed,
    /// resolved like a string-form FK) and the column's DB name (`Column::db_name`), single-table
    /// inheritance subclasses included. `column` is None when the table has no such column.
    pub fn resolve_db_column(&self, table: &str, db_name: &str) -> Option<FkTarget> {
        let (uri, name) = self.fk_table_owner(table)?;
        self.resolve_in_owner(
            &uri,
            &name,
            None,
            db_name,
            true,
            || self.sti_subclasses(&name),
            owned_target,
        )
    }

    /// (file, class name) of the model a string-form FK to `table` (maybe `schema.table`)
    /// lands on: the one whose (schema, table) matches exactly, else the only one mapping the
    /// bare table name.
    pub fn fk_table_owner(&self, table: &str) -> Option<(Uri, String)> {
        let (schema, bare) = match table.rsplit_once('.') {
            Some((s, t)) => (Some(s), t),
            None => (None, table),
        };
        if let Some(found) = self.qualified_table_owner(schema, bare) {
            return Some(found);
        }
        let mut all = self.table_owners(bare);
        (all.len() == 1).then(|| all.remove(0))
    }

    /// The string-form column step of [`Self::resolve_fk_with`] for the table owner `name` in
    /// `uri` found by [`Self::fk_table_owner`], at position `hint` of its file when known. When
    /// the owner lacks the column, the first-declared of `subs` (its [`Self::sti_subclasses`])
    /// declaring it supplies it.
    pub fn resolve_fk_in<R, S: AsRef<[(Uri, String)]>>(
        &self,
        uri: &Uri,
        name: &str,
        hint: Option<usize>,
        column: &str,
        subs: impl FnOnce() -> S,
        f: impl FnOnce(&Uri, &Model, Option<(&Uri, &str, &Column)>) -> R,
    ) -> Option<R> {
        self.resolve_in_owner(uri, name, hint, column, false, subs, |u, m, c| {
            f(u, m, c.map(drop_class_uri))
        })
    }

    /// Shared column step: `by_db` matches the DB name, else the SQLAlchemy key.
    #[allow(clippy::too_many_arguments)]
    fn resolve_in_owner<R, S: AsRef<[(Uri, String)]>>(
        &self,
        uri: &Uri,
        name: &str,
        hint: Option<usize>,
        column: &str,
        by_db: bool,
        subs: impl FnOnce() -> S,
        f: impl FnOnce(&Uri, &Model, Option<ColSite<'_>>) -> R,
    ) -> Option<R> {
        // The table's own model, when it holds the column (or the lookup fails outright).
        let mut f = Some(f);
        let own = self.with_named_at(uri, name, hint, |model| {
            let col = find_column(model, column, by_db)?;
            f.take()
                .map(|f| f(uri, model, Some(col_site(uri, uri, &model.name, col))))
        })?;
        if own.is_some() {
            return own;
        }
        // Subclass columns are cloned out so no second `file_models` guard is held at once.
        let sub = self.sti_column(subs().as_ref(), column, by_db);
        let f = f.take()?;
        self.with_named_at(uri, name, hint, |model| {
            let col = sub
                .as_ref()
                .map(|(sub_uri, sub_name, c)| col_site(sub_uri, sub_uri, sub_name, c));
            f(uri, model, col)
        })
    }

    /// The first-declared column among the single-table-inheritance subclasses `subs`: ordered
    /// by the file and line the column is declared at, the declaring class before classes that
    /// merely inherit it.
    fn sti_column(
        &self,
        subs: &[(Uri, String)],
        column: &str,
        by_db: bool,
    ) -> Option<(Uri, String, Column)> {
        type Key = (String, u32, u32, bool, String);
        let mut best: Option<(Key, (Uri, String, Column))> = None;
        for (sub_uri, sub) in subs {
            let Some((col, declares)) = self
                .with_named(sub_uri, sub, |m| {
                    find_column(m, column, by_db).map(|c| {
                        (
                            c.clone(),
                            c.origin.is_none() && within(m.full_range, c.full_range),
                        )
                    })
                })
                .flatten()
            else {
                continue;
            };
            let file = col.origin.as_ref().unwrap_or(sub_uri).as_str().to_string();
            let key: Key = (
                file,
                col.name_range.start_line,
                col.name_range.start_col,
                !declares,
                sub.clone(),
            );
            if best.as_ref().is_none_or(|(k, _)| key < *k) {
                best = Some((key, (sub_uri.clone(), sub.clone(), col)));
            }
        }
        best.map(|(_, hit)| hit)
    }

    /// Table-less subclasses (transitively) of model `model`, as (file, class name) sorted.
    pub fn sti_subclasses(&self, model: &str) -> Vec<(Uri, String)> {
        let mut names = vec![model.to_string()];
        let mut subs: Vec<(Uri, String)> = Vec::new();
        loop {
            let before = names.len();
            for entry in self.file_models.iter() {
                for m in entry.value() {
                    if m.table_name.is_none()
                        && !names.contains(&m.name)
                        && m.bases
                            .iter()
                            .any(|b| names.iter().any(|n| n == short_name(b)))
                    {
                        names.push(m.name.clone());
                        subs.push((entry.key().clone(), m.name.clone()));
                    }
                }
            }
            if names.len() == before {
                break;
            }
        }
        subs.sort_by(|a, b| (a.0.as_str(), &a.1).cmp(&(b.0.as_str(), &b.1)));
        subs
    }

    /// Resolve a ForeignKeyRef to its target model and column (see [`Self::resolve_fk`]).
    pub fn resolve_fk_target(&self, fk: &ForeignKeyRef) -> Option<FkTarget> {
        self.resolve_fk(&fk.table, &fk.column, fk.attribute)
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
        self.restore_demoted();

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
            let mut demoted: Vec<(String, Attributes)> = Vec::new();
            let Some(mut models) = self.file_models.get_mut(uri) else {
                continue;
            };
            for model in models.iter_mut() {
                let mut inherited = Attributes::default();
                inherit(&link.mixins, &model.bases, uri, model, &mut inherited);
                let removed = reconcile_mro(model, &mut inherited);
                if !removed.columns.is_empty() || !removed.relationships.is_empty() {
                    demoted.push((model.name.clone(), removed));
                }
                model.inherited = inherited;
                if let Some(root) = link.chain(&model.bases, uri, &mut Vec::new()).root {
                    model.declarative_root = Some(root);
                }
            }
            // Recorded while the `file_models` guard is held (lock order file_models → demoted),
            // so a concurrent `update_file` replacing these models cannot slip in between.
            if !demoted.is_empty() {
                self.demoted.insert(uri.clone(), demoted);
            }
            drop(models);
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

    /// Put back the same-file attributes the previous link run displaced (`reconcile_mro`), so
    /// each run starts from what the extractor produced.
    fn restore_demoted(&self) {
        let uris: Vec<Uri> = self.demoted.iter().map(|e| e.key().clone()).collect();
        for uri in uris {
            // `file_models` first, like `link_inheritance`, so the pair stays consistent.
            let Some(mut models) = self.file_models.get_mut(&uri) else {
                self.demoted.remove(&uri);
                continue;
            };
            let Some((_, list)) = self.demoted.remove(&uri) else {
                continue;
            };
            for (name, attrs) in list {
                let Some(model) = models.iter_mut().find(|m| m.name == name) else {
                    continue;
                };
                for (n, c) in attrs.columns {
                    model.columns.entry(n).or_insert(c);
                }
                for (n, r) in attrs.relationships {
                    model.relationships.entry(n).or_insert(r);
                }
            }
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
        // One closed file's tree is kept (the one last asked for), so repeated requests on it
        // do not reparse; it is reused only while the stored source is unchanged.
        let mut cache = self
            .closed_tree
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hit = cache
            .as_ref()
            .filter(|(u, src, _)| u == uri && src == source.value());
        if let Some((_, _, tree)) = hit {
            return Some(tree.clone());
        }
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .ok()?;
        let tree = parser.parse(source.as_str(), None)?;
        *cache = Some((uri.clone(), source.value().clone(), tree.clone()));
        Some(tree)
    }

    /// The [`TreeScan`] of `uri`, from `build` unless the last one served was made from the
    /// stored source as it is now. `None` when no source is stored.
    pub fn tree_scan(
        &self,
        uri: &Uri,
        build: impl FnOnce() -> TreeScan,
    ) -> Option<std::sync::Arc<TreeScan>> {
        let source = self.file_sources.get(uri)?;
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hit = cache
            .as_ref()
            .filter(|(u, src, _)| u == uri && src == source.value());
        if let Some((_, _, scan)) = hit {
            return Some(scan.clone());
        }
        let scan = std::sync::Arc::new(build());
        *cache = Some((uri.clone(), source.value().clone(), scan.clone()));
        Some(scan)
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
        let removed = self.file_models.remove_if(uri, |_, _| {
            // Under the shard's write lock, like `update_file` (file_models -> demoted).
            self.demoted.remove(uri);
            true
        });
        if let Some((_, old_models)) = removed {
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
pub fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// A base resolves to a candidate in the same file, else to the only one in the workspace;
/// an ambiguous name is not followed.
pub fn pick<'a, T>(candidates: &[&'a (Uri, T)], from: &Uri) -> Option<&'a (Uri, T)> {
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

/// A mixin entry of the workspace list, compared by identity.
#[derive(Clone)]
struct MixinId<'a>(&'a (Uri, Mixin));

impl PartialEq for MixinId<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

/// The mixins `bases` (named in file `from`) resolve to: a mixin of that name in the same file,
/// else the only one in the workspace; an ambiguous name is not followed.
fn mixin_parents<'a>(by_name: &MixinsByName<'a>, bases: &[String], from: &Uri) -> Vec<MixinId<'a>> {
    bases
        .iter()
        .filter_map(|b| by_name.get(short_name(b)).and_then(|c| pick(c, from)))
        .map(MixinId)
        .collect()
}

fn depth_first_mixins<'a>(
    by_name: &MixinsByName<'a>,
    start: &[MixinId<'a>],
    out: &mut Vec<MixinId<'a>>,
) {
    for m in start {
        if out.contains(m) {
            continue;
        }
        out.push(m.clone());
        depth_first_mixins(by_name, &mixin_parents(by_name, &m.0.1.bases, &m.0.0), out);
    }
}

/// `inner` lies within `outer`.
fn within(outer: Range, inner: Range) -> bool {
    (inner.start_line, inner.start_col) >= (outer.start_line, outer.start_col)
        && (inner.end_line, inner.end_col) <= (outer.end_line, outer.end_col)
}

/// Merge into `into` the attributes the mixins among `bases` (named in the model's file) and
/// their ancestors declare, walking them in Python's C3 MRO order (depth-first only when the
/// hierarchy has no consistent linearization), so an attribute a later-but-more-derived base
/// redefines wins. A mixin's `attributes` already carry its same-file ancestors'; only the ones
/// declared inside the mixin's own class body are taken, the ancestors being walked themselves.
/// The model's own attributes win. Attributes declared in a file other than `model_uri` carry
/// that file as their `origin`.
fn inherit<'a>(
    by_name: &MixinsByName<'a>,
    bases: &[String],
    model_uri: &Uri,
    model: &Model,
    into: &mut Attributes,
) {
    let start = mixin_parents(by_name, bases, model_uri);
    let order = c3_order(&start, &mut |m: &MixinId<'a>| {
        mixin_parents(by_name, &m.0.1.bases, &m.0.0)
    })
    .unwrap_or_else(|| {
        let mut out = Vec::new();
        depth_first_mixins(by_name, &start, &mut out);
        out
    });
    for MixinId((uri, mixin)) in order {
        let origin = (uri != model_uri).then(|| uri.clone());
        for (name, col) in &mixin.attributes.columns {
            if !declares_column(model, name) && within(mixin.full_range, col.full_range) {
                into.columns.entry(name.clone()).or_insert_with(|| {
                    let mut col = col.clone();
                    col.origin = origin.clone();
                    col
                });
            }
        }
        for (name, rel) in &mixin.attributes.relationships {
            if !declares_relationship(model, name) && within(mixin.full_range, rel.full_range) {
                into.relationships.entry(name.clone()).or_insert_with(|| {
                    let mut rel = rel.clone();
                    rel.origin = origin.clone();
                    rel
                });
            }
        }
    }
}

/// The model's class body itself declares column `name` (a same-file base's copy merged in by
/// the extractor does not count).
fn declares_column(model: &Model, name: &str) -> bool {
    model
        .columns
        .get(name)
        .is_some_and(|c| within(model.full_range, c.full_range))
}

/// [`declares_column`] for a relationship.
fn declares_relationship(model: &Model, name: &str) -> bool {
    model
        .relationships
        .get(name)
        .is_some_and(|r| within(model.full_range, r.full_range))
}

/// Settle the same-file attributes the extractor merged into `model` against the whole MRO that
/// [`inherit`] walked into `inherited`. Where a base in another file comes first in the MRO
/// (`class A(X, L, Base)`, X elsewhere, L in this file), the other file's attribute wins: the
/// extractor's same-file copy leaves the model, returned so the caller can restore it on the next
/// link, and the base's one stays in `inherited`. Same-file winners stay on the model, where the
/// extractor put them.
fn reconcile_mro(model: &mut Model, inherited: &mut Attributes) -> Attributes {
    let mut removed = Attributes::default();
    inherited.columns.retain(|name, col| {
        if col.origin.is_none() {
            return false;
        }
        if let Some(own) = model.columns.remove(name) {
            removed.columns.insert(name.clone(), own);
        }
        true
    });
    inherited.relationships.retain(|name, rel| {
        if rel.origin.is_none() {
            return false;
        }
        if let Some(own) = model.relationships.remove(name) {
            removed.relationships.insert(name.clone(), own);
        }
        true
    });
    removed
}

/// Result of FK resolution. `model` is the TABLE OWNER (the model mapping the table, or the
/// class named in attribute form); the column may be declared on a different class (a
/// single-table-inheritance subclass, possibly in another file).
#[derive(Clone, Debug)]
pub struct FkTarget {
    /// File of `model`.
    pub uri: Uri,
    pub model: Model,
    /// None when the column is not found.
    pub column: Option<FkColumn>,
}

/// The column of an [`FkTarget`] and where it is declared.
#[derive(Clone, Debug)]
pub struct FkColumn {
    /// File the column is declared in (the declaring class's, or the base's for an inherited one).
    pub uri: Uri,
    /// File of the declaring class `owner` (differs from `uri` for an inherited column, and
    /// from the table owner's file for a subclass in another file).
    pub class_uri: Uri,
    /// Declaring class name: the model's own unless a single-table-inheritance subclass supplies it.
    pub owner: String,
    pub column: Column,
}

/// Internal column site: (declaration file, declaring class's file, class name, column).
type ColSite<'a> = (&'a Uri, &'a Uri, &'a str, &'a Column);

fn drop_class_uri((uri, _, owner, c): ColSite<'_>) -> (&Uri, &str, &Column) {
    (uri, owner, c)
}

/// The column site: declaration file (the origin file of one inherited across files), the file
/// and name of the class it is found on, itself.
fn col_site<'a>(uri: &'a Uri, class_uri: &'a Uri, owner: &'a str, c: &'a Column) -> ColSite<'a> {
    (c.origin.as_ref().unwrap_or(uri), class_uri, owner, c)
}

fn owned_target(uri: &Uri, model: &Model, col: Option<ColSite<'_>>) -> FkTarget {
    FkTarget {
        uri: uri.clone(),
        model: model.clone(),
        column: col.map(|(uri, class_uri, owner, column)| FkColumn {
            uri: uri.clone(),
            class_uri: class_uri.clone(),
            owner: owner.to_string(),
            column: column.clone(),
        }),
    }
}

/// Column of `model` by DB name (`by_db`) or SQLAlchemy key.
fn find_column<'m>(model: &'m Model, column: &str, by_db: bool) -> Option<&'m Column> {
    if by_db {
        model.column_by_db_name(column)
    } else {
        model.column_by_key(column)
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
        let fk = |table: &str, column: &str, attribute: bool| ForeignKeyRef {
            table: table.to_string(),
            column: column.to_string(),
            raw_text: format!("{table}.{column}"),
            range: Range::default(),
            halves: None,
            attribute,
        };
        // table.col, matched by DB name
        let (_, model, col) = tri(state
            .resolve_fk_target(&fk("employees", "emp_id", false))
            .expect("t.c"));
        assert_eq!(model.name, "Employee");
        assert_eq!(col.expect("column").name, "id");
        // schema.table.col
        let (_, model, col) = tri(state
            .resolve_fk_target(&fk("public.employees", "emp_id", false))
            .expect("s.t.c"));
        assert_eq!(model.name, "Employee");
        assert!(col.is_some());
        // Model.attribute
        let (_, model, col) = tri(state
            .resolve_fk_target(&fk("Employee", "id", true))
            .expect("Model.col"));
        assert_eq!(model.name, "Employee");
        assert_eq!(col.expect("column").name, "id");
        // known table, unknown column
        let (_, _, col) = tri(state
            .resolve_fk_target(&fk("employees", "nope", false))
            .expect("table known"));
        assert!(col.is_none());
        assert!(
            state
                .resolve_fk_target(&fk("ghosts", "id", false))
                .is_none()
        );
    }

    fn make_col(name: &str, key: Option<&str>) -> Column {
        Column {
            name: name.to_string(),
            key: None,
            table_key: key.map(str::to_string),
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: Range::default(),
            full_range: Range::default(),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    #[test]
    fn req_fk_05_real_source_column_key_and_core_fk_schema() {
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/base.py", BASE_PY);
        index_src(
            &state,
            "file:///p/legacy.py",
            "from sqlalchemy import Column, String, Table\nfrom base import Base\n\
             class Legacy(Base):\n    __table__ = Table(\"legacy\", Base.metadata, Column(\"code\", String, key=\"kode\"))\n",
        );
        state.link_inheritance();
        let (_, model, col) = tri(state.resolve_fk("legacy", "kode", false).expect("legacy"));
        assert_eq!(model.name, "Legacy");
        assert_eq!(col.expect("keyed column").name, "code");
        let (_, _, col) = tri(state.resolve_fk("legacy", "code", false).expect("legacy"));
        assert!(col.is_none());
    }

    #[test]
    fn req_fk_06_core_table_fk_keeps_its_schema() {
        let src = "from sqlalchemy import Column, ForeignKey, Integer, Table\n\
            t = Table(\"posts\", metadata, Column(\"u\", Integer, ForeignKey(\"s2.users.id\")))\n";
        let state = WorkspaceState::new();
        let uri = index_src(&state, "file:///p/core.py", src);
        let facts = state.file_facts.get(&uri).expect("facts");
        let fk = facts.core_tables[0].columns[0]
            .foreign_key
            .clone()
            .expect("fk");
        drop(facts);
        assert_eq!(fk.table, "s2.users");
        let mut m1 = make_model("U1", "users");
        m1.schema = Some("s1".into());
        m1.columns.insert("id".into(), make_col("id", None));
        let mut m2 = make_model("U2", "users");
        m2.schema = Some("s2".into());
        m2.columns.insert("id".into(), make_col("id", None));
        state.update_file(&make_uri("file:///p/a.py"), vec![m1]);
        state.update_file(&make_uri("file:///p/b.py"), vec![m2]);
        let (_, model, _) = tri(state.resolve_fk_target(&fk).expect("resolves"));
        assert_eq!(model.name, "U2");
    }

    #[test]
    fn req_fk_01_schema_qualified_fk_picks_the_model_in_that_schema() {
        let state = WorkspaceState::new();
        let mut m1 = make_model("U1", "users");
        m1.schema = Some("s1".into());
        m1.columns.insert("id".into(), make_col("id", None));
        let mut m2 = make_model("U2", "users");
        m2.schema = Some("s2".into());
        m2.columns.insert("id".into(), make_col("id", None));
        state.update_file(&make_uri("file:///p/a.py"), vec![m1]);
        state.update_file(&make_uri("file:///p/b.py"), vec![m2]);

        let (_, model, col) = tri(state.resolve_fk("s2.users", "id", false).expect("s2"));
        assert_eq!(model.name, "U2");
        assert!(col.is_some());
        let (_, model, _) = tri(state.resolve_fk("s1.users", "id", false).expect("s1"));
        assert_eq!(model.name, "U1");
        // No unschema'd `users` model, two candidates: not guessed.
        assert!(state.resolve_fk("users", "id", false).is_none());
        assert!(state.model_for_qualified_table(None, "users").is_none());
        assert_eq!(
            state
                .model_for_qualified_table(Some("s1"), "users")
                .map(|(_, m)| m.name),
            Some("U1".to_string())
        );

        // The per-schema index follows edits: dropping s2's file leaves s1 only.
        state.remove_file(&make_uri("file:///p/b.py"));
        assert!(
            state
                .model_for_qualified_table(Some("s2"), "users")
                .is_none()
        );
        let (_, model, _) = tri(state
            .resolve_fk("users", "id", false)
            .expect("sole candidate"));
        assert_eq!(model.name, "U1");
    }

    #[test]
    fn req_fk_02_string_fk_matches_the_column_key() {
        let state = WorkspaceState::new();
        let mut legacy = make_model("Legacy", "legacy");
        legacy
            .columns
            .insert("code".into(), make_col("code", Some("kode")));
        state.update_file(&make_uri("file:///p/legacy.py"), vec![legacy]);

        let (_, _, col) = tri(state.resolve_fk("legacy", "kode", false).expect("table"));
        assert_eq!(col.expect("keyed column").name, "code");
        let (_, _, col) = tri(state.resolve_fk("legacy", "code", false).expect("table"));
        assert!(col.is_none());
    }

    #[test]
    fn req_fk_03_single_table_inheritance_subclass_column_resolves() {
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/base.py", BASE_PY);
        index_src(
            &state,
            "file:///p/models.py",
            "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Base\n\
             class User(Base):\n    __tablename__ = 'users'\n    id: Mapped[int] = mapped_column(primary_key=True)\n\
             class Admin(User):\n    level: Mapped[int] = mapped_column()\n",
        );
        state.link_inheritance();

        let target = state.resolve_fk("users", "level", false).expect("users");
        assert_eq!(target.model.name, "User");
        let col = target.column.expect("level");
        assert_eq!(col.owner, "Admin");
        assert_eq!(col.column.name, "level");
        let (_, model, col) = tri(state.resolve_fk("users", "id", false).expect("users"));
        assert_eq!(model.name, "User");
        assert!(col.is_some());
    }

    #[test]
    fn req_fk_04_class_name_only_resolves_in_attribute_form() {
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/emp.py", EMP_PY);
        assert!(state.resolve_fk("Employee", "id", false).is_none());
        let (_, model, col) = tri(state.resolve_fk("Employee", "id", true).expect("attribute"));
        assert_eq!(model.name, "Employee");
        assert_eq!(col.expect("column").name, "id");
        // `Table.c.id` spelling and a model reached by class name or table name.
        let (_, model, _) = tri(state
            .resolve_fk("employees.c", "emp_id", true)
            .expect("table.c.col"));
        assert_eq!(model.name, "Employee");
    }

    const USER_PY: &str = "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Base\n\
        class User(Base):\n    __tablename__ = 'users'\n    id: Mapped[int] = mapped_column(primary_key=True)\n";

    #[test]
    fn req_fk_07_sti_table_half_stays_on_the_owner_while_the_column_names_its_subclass() {
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/base.py", BASE_PY);
        let models = index_src(&state, "file:///p/models.py", USER_PY);
        let admin = index_src(
            &state,
            "file:///p/admin.py",
            "from sqlalchemy.orm import Mapped, mapped_column\nfrom models import User\n\
             class Admin(User):\n    level: Mapped[int] = mapped_column()\n",
        );
        state.link_inheritance();

        let target = state.resolve_fk("users", "level", false).expect("users");
        assert_eq!(target.model.name, "User");
        assert_eq!(target.uri, models);
        let col = target.column.expect("level");
        assert_eq!(col.owner, "Admin");
        assert_eq!(col.uri, admin);
        assert_eq!(col.column.name, "level");
        assert_eq!(col.column.name_range.start_line, 3);

        let seen = state
            .resolve_fk_with("users", "level", false, |uri, model, col| {
                let (decl, owner, c) = col.expect("level");
                (
                    uri.clone(),
                    model.name.clone(),
                    decl.clone(),
                    owner.to_string(),
                    c.name.clone(),
                )
            })
            .expect("users");
        let want = (models, "User".into(), admin, "Admin".into(), "level".into());
        assert_eq!(seen, want);
    }

    #[test]
    fn req_fk_08_first_declared_sti_column_wins() {
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/base.py", BASE_PY);
        index_src(
            &state,
            "file:///p/models.py",
            &format!(
                "{USER_PY}\
                 class Zed(User):\n    status: Mapped[str] = mapped_column()\n\
                 class Alpha(User):\n    status: Mapped[str] = mapped_column(use_existing_column=True)\n"
            ),
        );
        state.link_inheritance();
        let target = state.resolve_fk("users", "status", false).expect("users");
        assert_eq!(target.column.expect("status").owner, "Zed");
    }

    #[test]
    fn req_fk_09_resolve_db_column_matches_the_db_name_not_the_key() {
        let state = WorkspaceState::new();
        let mut legacy = make_model("Legacy", "legacy");
        legacy
            .columns
            .insert("code".into(), make_col("code", Some("kode")));
        state.update_file(&make_uri("file:///p/legacy.py"), vec![legacy]);

        let hit = state.resolve_db_column("legacy", "code").expect("table");
        assert_eq!(hit.model.name, "Legacy");
        assert_eq!(hit.column.expect("db name").column.name, "code");
        let miss = state.resolve_db_column("legacy", "kode").expect("table");
        assert!(miss.column.is_none());
        assert!(state.resolve_db_column("ghosts", "code").is_none());
    }

    #[test]
    fn req_fk_10_inherited_column_keeps_origin_file_and_class_file() {
        let state = WorkspaceState::new();
        let base = index_src(
            &state,
            "file:///p/base.py",
            "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\
             class Model(DeclarativeBase):\n    id: Mapped[int] = mapped_column(primary_key=True)\n",
        );
        let users = index_src(
            &state,
            "file:///p/users.py",
            "from base import Model\n\
             class User(Model):\n    __tablename__ = 'users'\n",
        );
        state.link_inheritance();

        let target = state.resolve_fk("users", "id", false).expect("users");
        assert_eq!(target.model.name, "User");
        assert_eq!(target.uri, users);
        let col = target.column.expect("inherited id");
        assert_eq!(col.owner, "User");
        assert_eq!(col.uri, base);
        assert_eq!(col.class_uri, users);
    }

    #[test]
    fn req_fk_11_sti_subclass_column_reports_the_subclass_file() {
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/base.py", BASE_PY);
        index_src(&state, "file:///p/models.py", USER_PY);
        let admin = index_src(
            &state,
            "file:///p/admin.py",
            "from sqlalchemy.orm import Mapped, mapped_column\nfrom models import User\n\
             class Admin(User):\n    level: Mapped[int] = mapped_column()\n",
        );
        state.link_inheritance();
        let col = state
            .resolve_fk("users", "level", false)
            .and_then(|t| t.column)
            .expect("level");
        assert_eq!(col.owner, "Admin");
        assert_eq!(col.class_uri, admin);
        assert_eq!(col.uri, admin);
    }

    #[test]
    fn req_fk_12_table_owner_prefers_the_table_index_class() {
        let state = WorkspaceState::new();
        state.update_file(
            &make_uri("file:///p/a.py"),
            vec![make_model("Alpha", "users")],
        );
        state.update_file(
            &make_uri("file:///p/b.py"),
            vec![make_model("Beta", "users")],
        );
        // `table_index` names the last-indexed mapper; the sorted-first one is Alpha.
        let (_, name) = state.fk_table_owner("users").expect("owner");
        assert_eq!(name, "Beta");
        assert_eq!(
            state.model_for_table("users").map(|(_, m)| m.name),
            Some("Beta".to_string())
        );
    }

    /// `(uri, model, column)` of a target, the shape most assertions read.
    fn tri(t: FkTarget) -> (Uri, Model, Option<Column>) {
        (t.uri, t.model, t.column.map(|c| c.column))
    }

    #[test]
    fn req_inh_01_diamond_inheritance_follows_c3_mro() {
        let line_of = |src: &str, marker: &str| {
            src.lines()
                .position(|l| l.contains(marker))
                .expect("marker") as u32
        };
        // Same file: the extractor merges the bases.
        let one = "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\
            class Base(DeclarativeBase):\n    pass\n\
            class Common:\n    x: Mapped[int] = mapped_column()  # common\n\
            class M1(Common):\n    pass\n\
            class M2(Common):\n    x: Mapped[int] = mapped_column()  # m2\n\
            class A(M1, M2, Base):\n    __tablename__ = 'a'\n";
        let state = WorkspaceState::new();
        let uri = index_src(&state, "file:///p/one.py", one);
        state.link_inheritance();
        let models = state.file_models.get(&uri).expect("indexed");
        let a = models.iter().find(|m| m.name == "A").expect("A");
        let x = a.column("x").expect("x");
        assert_eq!(x.full_range.start_line, line_of(one, "# m2"));
        drop(models);

        // Across files: the link step merges the mixins.
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/base.py", BASE_PY);
        index_src(
            &state,
            "file:///p/common.py",
            "from sqlalchemy.orm import Mapped, mapped_column\n\
             class Common:\n    x: Mapped[int] = mapped_column()  # common\n",
        );
        let mixins = "from sqlalchemy.orm import Mapped, mapped_column\nfrom common import Common\n\
            class M1(Common):\n    pass\n\
            class M2(Common):\n    x: Mapped[int] = mapped_column()  # m2\n";
        let mixins_uri = index_src(&state, "file:///p/mixins.py", mixins);
        let models_uri = index_src(
            &state,
            "file:///p/models.py",
            "from base import Base\nfrom mixins import M1, M2\n\
             class A(M1, M2, Base):\n    __tablename__ = 'a'\n",
        );
        state.link_inheritance();
        let models = state.file_models.get(&models_uri).expect("indexed");
        let a = models.iter().find(|m| m.name == "A").expect("A");
        let x = a.column("x").expect("x");
        assert_eq!(x.origin.as_ref(), Some(&mixins_uri));
        assert_eq!(x.full_range.start_line, line_of(mixins, "# m2"));
    }

    #[test]
    fn req_inh_02_mro_spans_same_file_and_cross_file_bases() {
        let line_of = |src: &str, marker: &str| {
            src.lines()
                .position(|l| l.contains(marker))
                .expect("marker") as u32
        };
        let xsrc = "from sqlalchemy.orm import Mapped, mapped_column\n\
            class X:\n    x: Mapped[int] = mapped_column(nullable=True)  # xfile\n";
        for (bases, from_x) in [("X, L, Base", true), ("L, X, Base", false)] {
            let state = WorkspaceState::new();
            index_src(&state, "file:///p/base.py", BASE_PY);
            let x_uri = index_src(&state, "file:///p/x.py", xsrc);
            let models = format!(
                "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Base\nfrom x import X\n\
                 class L:\n    x: Mapped[int] = mapped_column(nullable=False)  # local\n\
                 class A({bases}):\n    __tablename__ = 'a'\n"
            );
            let models_uri = index_src(&state, "file:///p/models.py", &models);
            // Relinking is idempotent.
            state.link_inheritance();
            state.link_inheritance();
            let files = state.file_models.get(&models_uri).expect("indexed");
            let a = files.iter().find(|m| m.name == "A").expect("A");
            let x = a.column("x").expect("x");
            if from_x {
                assert_eq!(x.origin.as_ref(), Some(&x_uri), "{bases}");
                assert_eq!(x.full_range.start_line, line_of(xsrc, "# xfile"));
                assert!(x.args.nullable);
            } else {
                assert_eq!(x.origin, None, "{bases}");
                assert_eq!(x.full_range.start_line, line_of(&models, "# local"));
            }
        }
    }

    #[test]
    fn req_inh_03_mro_link_is_reproducible_across_file_removal_and_readd() {
        let xsrc = "from sqlalchemy.orm import Mapped, mapped_column\n\
            class X:\n    x: Mapped[int] = mapped_column(nullable=True)  # xfile\n";
        let asrc = "from sqlalchemy.orm import Mapped, mapped_column\nfrom base import Base\nfrom base_x import X\n\
            class L:\n    x: Mapped[int] = mapped_column(nullable=False)  # local\n\
            class A(X, L, Base):\n    __tablename__ = 'a'\n";
        let state = WorkspaceState::new();
        index_src(&state, "file:///p/base.py", BASE_PY);
        let x_uri = index_src(&state, "file:///p/base_x.py", xsrc);
        let a_uri = index_src(&state, "file:///p/a.py", asrc);
        let x_of = |state: &WorkspaceState| {
            let files = state.file_models.get(&a_uri).expect("a.py");
            let a = files.iter().find(|m| m.name == "A").expect("A");
            a.column("x").expect("x").clone()
        };
        state.link_inheritance();
        let x = x_of(&state);
        assert_eq!(x.origin.as_ref(), Some(&x_uri));
        assert!(x.args.nullable);

        state.remove_file(&x_uri);
        state.link_inheritance();
        let x = x_of(&state);
        assert_eq!(x.origin, None);
        assert!(!x.args.nullable);

        index_src(&state, "file:///p/base_x.py", xsrc);
        state.link_inheritance();
        let x = x_of(&state);
        assert_eq!(x.origin.as_ref(), Some(&x_uri));
        assert!(x.args.nullable);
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

    #[test]
    fn req_own_01_same_named_classes_pick_the_model_for_table_owner_in_both_orders() {
        for order in [["a", "b"], ["b", "a"]] {
            let state = WorkspaceState::new();
            for f in order {
                state.update_file(
                    &make_uri(&format!("file:///p/{f}.py")),
                    vec![make_model("User", "users")],
                );
            }
            let (muri, mmodel) = state.model_for_table("users").expect("indexed");
            assert_eq!(
                state.fk_table_owner("users"),
                Some((muri.clone(), mmodel.name.clone())),
                "fk owner, order {order:?}"
            );
            assert_eq!(
                state.qualified_table_owner(None, "users"),
                Some((muri, mmodel.name)),
                "qualified owner, order {order:?}"
            );
        }
    }

    #[test]
    fn req_own_02_update_file_clears_demotions_with_the_swap() {
        let state = WorkspaceState::new();
        let uri = make_uri("file:///p/a.py");
        state.update_file(&uri, vec![make_model("A", "a")]);
        state
            .demoted
            .insert(uri.clone(), vec![("A".into(), Default::default())]);
        state.update_file(&uri, vec![make_model("A", "a")]);
        assert!(!state.demoted.contains_key(&uri));
        state
            .demoted
            .insert(uri.clone(), vec![("A".into(), Default::default())]);
        state.remove_file(&uri);
        assert!(!state.demoted.contains_key(&uri));
    }

    #[test]
    fn req_own_03_shared_db_name_lookup_returns_the_earlier_declared_column() {
        for _ in 0..50 {
            let mut m = make_model("T", "t");
            for (attr, line) in [("late", 9), ("early", 2), ("mid", 5)] {
                // Same DB name ("code") on three attributes; no SQLAlchemy `key=`.
                let mut c = make_col(attr, None);
                c.key = Some("code".into());
                c.name_range.start_line = line;
                m.columns.insert(attr.into(), c);
            }
            assert_eq!(
                m.column_by_db_name("code").map(|c| c.name.as_str()),
                Some("early")
            );
            assert_eq!(
                m.column_by_key("code").map(|c| c.name.as_str()),
                Some("early")
            );
        }
    }
}
