use std::collections::HashMap;

use dashmap::DashMap;
use tokio::sync::RwLock;
use tower_lsp_server::ls_types::{Diagnostic, Uri};
use tree_sitter::Tree;

use crate::alembic::MigrationFile;
use crate::config::Config;
use crate::model::types::{Attributes, ColumnArgs, FileFacts, Mixin, Model, ModelLocation};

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
    pub parse_trees: DashMap<Uri, Tree>,
    pub migration_files: DashMap<Uri, MigrationFile>,
    pub revision_index: DashMap<String, Uri>,
    /// Published diagnostics, keyed by URI. Cleared on file delete; empty vec on no findings.
    pub diagnostics: DashMap<Uri, Vec<Diagnostic>>,
    /// URIs of files currently open in the editor (unsaved overlay takes precedence over disk).
    pub open_uris: DashMap<Uri, ()>,
    /// Global annotated type-alias index: alias name → ColumnArgs.
    /// Populated from every file's `X = Annotated[T, mapped_column(...)]` definitions.
    /// Lets model files resolve imported type aliases (e.g. `from common import UUIDPk`).
    pub annotated_alias_index: DashMap<String, ColumnArgs>,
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
            config: RwLock::new(Config::default()),
        }
    }

    /// Replace a file's model facts atomically: purge old reverse-index entries,
    /// insert new ones, then swap the per-file record.
    pub fn update_file(&self, uri: &Uri, models: FileModels) {
        if let Some(old) = self.file_models.get(uri) {
            for model in old.iter() {
                self.model_index.remove(&model.name);
                if let Some(ref table) = model.table_name {
                    self.table_index.remove(table);
                }
            }
        }
        for model in &models {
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
        self.file_models.insert(uri.clone(), models);
    }

    /// Replace a file's migration facts atomically, keeping revision_index in sync.
    pub fn update_migration(&self, uri: &Uri, mf: MigrationFile) {
        if let Some(old) = self.migration_files.get(uri) {
            if let Some(ref rev) = old.revision {
                self.revision_index.remove(rev);
            }
        }
        if let Some(ref rev) = mf.revision {
            self.revision_index.insert(rev.clone(), uri.clone());
        }
        self.migration_files.insert(uri.clone(), mf);
    }

    /// Replace a file's mixins (classes models in other files may inherit from).
    pub fn update_mixins(&self, uri: &Uri, mixins: Vec<Mixin>) {
        if mixins.is_empty() {
            self.file_mixins.remove(uri);
        } else {
            self.file_mixins.insert(uri.clone(), mixins);
        }
    }

    /// Fill every model's `inherited` attributes from base classes declared in other files.
    ///
    /// Runs in pass 2, once every file is indexed, because a base and its subclasses are
    /// extracted in any order.
    pub fn link_inheritance(&self) {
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
        let uris: Vec<Uri> = self.file_models.iter().map(|e| e.key().clone()).collect();
        for uri in uris {
            let Some(mut models) = self.file_models.get_mut(&uri) else {
                continue;
            };
            for model in models.iter_mut() {
                let mut inherited = Attributes::default();
                inherit(
                    &by_name,
                    &model.bases,
                    &uri,
                    model,
                    &mut inherited,
                    &mut Vec::new(),
                );
                model.inherited = inherited;
            }
        }
    }

    /// Remove a file's facts from every map and clear its diagnostics entry.
    /// Caller is responsible for publishing an empty diagnostics list to the client.
    pub fn remove_file(&self, uri: &Uri) {
        self.file_mixins.remove(uri);
        self.file_facts.remove(uri);
        if let Some((_, old_models)) = self.file_models.remove(uri) {
            for model in &old_models {
                self.model_index.remove(&model.name);
                if let Some(ref table) = model.table_name {
                    self.table_index.remove(table);
                }
            }
        }
        self.file_sources.remove(uri);
        self.parse_trees.remove(uri);
        if let Some((_, mf)) = self.migration_files.remove(uri) {
            if let Some(ref rev) = mf.revision {
                self.revision_index.remove(rev);
            }
        }
        self.diagnostics.remove(uri);
    }
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self::new()
    }
}

type MixinsByName<'a> = HashMap<&'a str, Vec<&'a (Uri, Mixin)>>;

/// Merge into `into` the attributes of each base named in file `from`, then of its ancestors. A
/// base resolves to a mixin of that name in the same file, else to the only one in the workspace;
/// an ambiguous name is not followed. The model's own (and same-file inherited) attributes win,
/// then earlier bases, as in Python's MRO.
fn inherit<'a>(
    by_name: &MixinsByName<'a>,
    bases: &[String],
    from: &Uri,
    model: &Model,
    into: &mut Attributes,
    seen: &mut Vec<&'a (Uri, Mixin)>,
) {
    for base in bases {
        let Some(candidates) = by_name.get(base.rsplit('.').next().unwrap_or(base)) else {
            continue;
        };
        let found = match candidates.iter().find(|(u, _)| u == from) {
            Some(local) => *local,
            None => match candidates.as_slice() {
                [only] => *only,
                _ => continue,
            },
        };
        if seen.iter().any(|s| std::ptr::eq(*s, found)) {
            continue;
        }
        seen.push(found);
        let (uri, mixin) = found;
        for (name, col) in &mixin.attributes.columns {
            if !model.columns.contains_key(name) {
                into.columns
                    .entry(name.clone())
                    .or_insert_with(|| col.clone());
            }
        }
        for (name, rel) in &mixin.attributes.relationships {
            if !model.relationships.contains_key(name) {
                into.relationships
                    .entry(name.clone())
                    .or_insert_with(|| rel.clone());
            }
        }
        inherit(by_name, &mixin.bases, uri, model, into, seen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alembic::DownRevision;
    use crate::model::types::{MappedType, Range};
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
            "List[Post]"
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
}
