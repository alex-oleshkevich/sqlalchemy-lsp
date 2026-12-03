//! Type hierarchy over the classes the index knows: ORM models, mixins / abstract bases and
//! declarative bases. Bases outside the index (`DeclarativeBase`, `AsyncAttrs`, `object`) are
//! not part of the hierarchy. Ranges are byte columns; the server converts them.
use tower_lsp_server::ls_types::{Position, SymbolKind, TypeHierarchyItem, Uri};

use crate::{
    parsing::{extractor::build_symbol_table, python::ts_range},
    query::{import_reaches, lsp_range, pos_in},
    state::{WorkspaceState, pick, short_name},
};

type ModelRange = crate::model::types::Range;

/// A class known to the index, cloned out of the state maps.
struct Class {
    name: String,
    uri: Uri,
    bases: Vec<String>,
    detail: String,
    range: ModelRange,
    selection: ModelRange,
    /// Only the name range is indexed (a declarative base without attributes): the enclosing
    /// statement is looked up in the parse tree when the item is built.
    name_only: bool,
}

/// Index of the class `name` of file `uri` in `out`.
fn known(out: &[Class], uri: &Uri, name: &str) -> Option<usize> {
    out.iter().position(|c| &c.uri == uri && c.name == name)
}

/// Every known class, deduplicated per (file, name): a model (incl. one promoted from a
/// table-less class) wins over the mixin it was built from; a declarative base that also
/// declares attributes is its mixin entry, labelled as a base.
fn classes(state: &WorkspaceState) -> Vec<Class> {
    let mut out: Vec<Class> = Vec::new();
    for entry in state.file_models.iter() {
        for m in entry.value() {
            out.push(Class {
                name: m.name.clone(),
                uri: entry.key().clone(),
                bases: m.bases.clone(),
                detail: match &m.table_name {
                    Some(t) => format!("table {t}"),
                    None => "model".to_string(),
                },
                range: m.full_range,
                selection: m.name_range,
                name_only: false,
            });
        }
    }
    for entry in state.file_mixins.iter() {
        for m in entry.value() {
            if known(&out, entry.key(), &m.name).is_some() {
                continue;
            }
            out.push(Class {
                name: m.name.clone(),
                uri: entry.key().clone(),
                bases: m.bases.clone(),
                detail: if m.is_abstract {
                    "abstract base"
                } else {
                    "mixin"
                }
                .to_string(),
                range: m.full_range,
                selection: m.name_range,
                name_only: false,
            });
        }
    }
    for entry in state.file_facts.iter() {
        for b in &entry.value().declarative_bases {
            match known(&out, entry.key(), &b.name) {
                Some(i) => out[i].detail = "declarative base".to_string(),
                None => out.push(Class {
                    name: b.name.clone(),
                    uri: entry.key().clone(),
                    bases: Vec::new(),
                    detail: "declarative base".to_string(),
                    range: b.range,
                    selection: b.range,
                    name_only: true,
                }),
            }
        }
    }
    out
}

/// The class name a base expression refers to: its last dotted segment, without subscripts.
/// Keyword arguments (`metaclass=...`) name no class. (The extractor's `base_head` is private
/// and only strips subscripts, so the last-segment step stays here.)
fn base_name(base: &str) -> Option<&str> {
    if base.contains('=') {
        return None;
    }
    let head = base.split('[').next().unwrap_or(base).trim();
    Some(short_name(head)).filter(|n| !n.is_empty())
}

/// The class `name` (a base name used in file `from`) was imported as: the candidate the file's
/// `from <module> import name` reaches, directly or through a package `__init__` re-export.
/// Relative imports resolve against the importing file's package.
fn imported<'a>(
    candidates: &[&(Uri, &'a Class)],
    name: &str,
    from: &Uri,
    state: &WorkspaceState,
) -> Option<&'a Class> {
    let tree = state.tree_for(from)?;
    let source = state.file_sources.get(from)?;
    let table = build_symbol_table(tree.root_node(), source.as_bytes());
    let binding = table.bindings.get(name).filter(|b| b.name == name)?;
    if binding.module.is_empty() {
        return None;
    }
    let mut hits = candidates
        .iter()
        .filter(|(uri, _)| import_reaches(state, from, &binding.module, name, uri));
    let first = hits.next()?;
    hits.next().is_none().then_some(first.1)
}

/// The known class `name` refers to from file `from`: the one defined there, else the one its
/// import names, else the only one in the workspace. An ambiguous name with no import resolves
/// to nothing, as in the inheritance link step.
fn resolve<'a>(
    classes: &'a [Class],
    name: &str,
    from: &Uri,
    state: &WorkspaceState,
) -> Option<&'a Class> {
    let entries: Vec<(Uri, &'a Class)> = classes
        .iter()
        .filter(|c| c.name == name)
        .map(|c| (c.uri.clone(), c))
        .collect();
    let refs: Vec<&(Uri, &'a Class)> = entries.iter().collect();
    if refs.len() > 1 && !refs.iter().any(|(u, _)| u == from) {
        if let Some(c) = imported(&refs, name, from, state) {
            return Some(c);
        }
    }
    pick(&refs, from).map(|(_, c)| *c)
}

fn same(a: &Class, b: &Class) -> bool {
    a.uri == b.uri && a.name == b.name
}

/// The range of the statement a declarative base's name belongs to (`class Base(...)` or
/// `Base = declarative_base()`).
fn statement_range(uri: &Uri, name: ModelRange, state: &WorkspaceState) -> Option<ModelRange> {
    let tree = state.tree_for(uri)?;
    let point = |line: u32, col: u32| tree_sitter::Point {
        row: line as usize,
        column: col as usize,
    };
    let node = tree.root_node().descendant_for_point_range(
        point(name.start_line, name.start_col),
        point(name.end_line, name.end_col),
    )?;
    let parent = node.parent()?;
    matches!(parent.kind(), "class_definition" | "assignment").then(|| ts_range(parent))
}

fn to_item(c: &Class, state: &WorkspaceState) -> TypeHierarchyItem {
    let range = if c.name_only {
        statement_range(&c.uri, c.selection, state).unwrap_or(c.selection)
    } else {
        c.range
    };
    TypeHierarchyItem {
        name: c.name.clone(),
        kind: SymbolKind::CLASS,
        tags: None,
        detail: Some(c.detail.clone()),
        uri: c.uri.clone(),
        range: lsp_range(range),
        selection_range: lsp_range(c.selection),
        data: Some(serde_json::json!({ "name": c.name, "uri": c.uri.as_str() })),
    }
}

/// Items sorted by name, then file; `None` when empty.
fn items(mut found: Vec<&Class>, state: &WorkspaceState) -> Option<Vec<TypeHierarchyItem>> {
    found.sort_by(|a, b| (&a.name, a.uri.as_str()).cmp(&(&b.name, b.uri.as_str())));
    found.dedup_by(|a, b| same(a, b));
    non_empty(found.into_iter().map(|c| to_item(c, state)).collect())
}

fn non_empty(v: Vec<TypeHierarchyItem>) -> Option<Vec<TypeHierarchyItem>> {
    (!v.is_empty()).then_some(v)
}

/// The class an incoming item names, by its `data` (ranges arrive in the client's encoding).
fn identify<'a>(item: &TypeHierarchyItem, classes: &'a [Class]) -> Option<&'a Class> {
    let data = item.data.as_ref()?;
    let name = data.get("name")?.as_str()?;
    let uri = data
        .get("uri")
        .and_then(|u| u.as_str())
        .and_then(|u| u.parse::<Uri>().ok())
        .unwrap_or_else(|| item.uri.clone());
    classes.iter().find(|c| c.name == name && c.uri == uri)
}

/// The base-class identifier under `pos` in a class header of `uri`: (class name, base name).
/// For a dotted base (`models.Model`) only the last segment counts.
fn header_base_at(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<(String, String)> {
    let tree = state.tree_for(uri)?;
    let source = state.file_sources.get(uri)?;
    let src = source.as_bytes();
    let root = tree.root_node();
    let mut cols = vec![pos.character];
    if pos.character > 0 {
        cols.push(pos.character - 1);
    }
    for col in cols {
        let pt = tree_sitter::Point {
            row: pos.line as usize,
            column: col as usize,
        };
        let Some(leaf) = root.descendant_for_point_range(pt, pt) else {
            continue;
        };
        if leaf.kind() != "identifier" {
            continue;
        }
        let mut arg = leaf;
        if let Some(attr) = arg.parent().filter(|p| p.kind() == "attribute") {
            if attr.child_by_field_name("attribute") != Some(leaf) {
                continue;
            }
            arg = attr;
        }
        if let Some(sub) = arg.parent().filter(|p| p.kind() == "subscript") {
            if sub.child_by_field_name("value") != Some(arg) {
                continue;
            }
            arg = sub;
        }
        let Some(list) = arg.parent().filter(|p| p.kind() == "argument_list") else {
            continue;
        };
        let Some(class) = list.parent().filter(|p| p.kind() == "class_definition") else {
            continue;
        };
        if class.child_by_field_name("superclasses") != Some(list) {
            continue;
        }
        let owner = class.child_by_field_name("name")?;
        let text = |n| crate::parsing::python::node_text(n, src).to_string();
        return Some((text(owner), text(leaf)));
    }
    None
}

/// The class whose name is under `pos`; else the model a `file_sites` site under `pos` names
/// (`relationship("User")`, the table half of a foreign key, `Mapped["User"]`, ...); else the
/// known class a base identifier in the header of a known class names (`class Admin(Model)`,
/// caret on `Model`).
pub fn prepare(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<Vec<TypeHierarchyItem>> {
    let classes = classes(state);
    if let Some(c) = classes
        .iter()
        .find(|c| &c.uri == uri && pos_in(c.selection, pos))
    {
        return Some(vec![to_item(c, state)]);
    }
    let site = crate::query::file_sites(uri, state)
        .into_iter()
        .find(|s| pos_in(s.range, pos));
    if let Some(site) = site {
        if let Some(crate::query::SiteTarget::Model(name)) = &site.target {
            let target = resolve(&classes, name, uri, state)?;
            return Some(vec![to_item(target, state)]);
        }
    }
    let (owner, base) = header_base_at(uri, pos, state)?;
    if !classes.iter().any(|c| &c.uri == uri && c.name == owner) {
        return None;
    }
    let target = resolve(&classes, &base, uri, state)?;
    Some(vec![to_item(target, state)])
}

/// The known classes among the item's bases, in written order.
pub fn supertypes(
    item: &TypeHierarchyItem,
    state: &WorkspaceState,
) -> Option<Vec<TypeHierarchyItem>> {
    let classes = classes(state);
    let class = identify(item, &classes)?;
    let mut found: Vec<&Class> = Vec::new();
    for c in class
        .bases
        .iter()
        .filter_map(|b| base_name(b))
        .filter_map(|n| resolve(&classes, n, &class.uri, state))
        .filter(|c| !same(c, class))
    {
        if !found.iter().any(|f| same(f, c)) {
            found.push(c);
        }
    }
    non_empty(found.into_iter().map(|c| to_item(c, state)).collect())
}

/// Every known class that lists the item's class among its bases.
pub fn subtypes(
    item: &TypeHierarchyItem,
    state: &WorkspaceState,
) -> Option<Vec<TypeHierarchyItem>> {
    let classes = classes(state);
    let class = identify(item, &classes)?;
    let found: Vec<&Class> = classes
        .iter()
        .filter(|c| !same(c, class))
        .filter(|c| {
            c.bases.iter().filter_map(|b| base_name(b)).any(|n| {
                n == class.name
                    && resolve(&classes, n, &c.uri, state).is_some_and(|r| same(r, class))
            })
        })
        .collect();
    items(found, state)
}

#[cfg(test)]
mod tests {
    use tower_lsp_server::ls_types::Range;

    use super::*;

    fn parse_py(src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    fn index_py(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse_py(src);
        let (models, mixins) =
            crate::parsing::extractor::extract_classes(src, &tree, &dashmap::DashMap::new());
        let u: Uri = path.parse().unwrap();
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_file(&u, models);
        state.update_mixins(&u, mixins);
        state.update_facts(&u, crate::parsing::facts::extract_file_facts(src, &tree));
        u
    }

    /// Byte position of the first occurrence of `needle`, shifted by `off` columns.
    fn at(src: &str, needle: &str, off: u32) -> Position {
        let idx = src.find(needle).expect("needle in source");
        let line = src[..idx].matches('\n').count() as u32;
        let col = idx - src[..idx].rfind('\n').map_or(0, |n| n + 1);
        Position {
            line,
            character: col as u32 + off,
        }
    }

    const BASE: &str = r#"from datetime import datetime

from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class WithTimestamps:
    created_at: Mapped[datetime] = mapped_column()


class Model(WithTimestamps, Base):
    __abstract__ = True
    id: Mapped[int] = mapped_column(primary_key=True)
"#;

    const MODELS: &str = r#"from sqlalchemy.orm import Mapped, mapped_column

from app.base import Model


class Admin(Model):
    __tablename__ = "admins"
    name: Mapped[str] = mapped_column()
"#;

    fn workspace() -> (WorkspaceState, Uri, Uri) {
        let state = WorkspaceState::new();
        let base = index_py(&state, "file:///app/base.py", BASE);
        let models = index_py(&state, "file:///app/models.py", MODELS);
        state.link_inheritance();
        (state, base, models)
    }

    fn names(items: &[TypeHierarchyItem]) -> Vec<&str> {
        items.iter().map(|i| i.name.as_str()).collect()
    }

    fn one(items: Option<Vec<TypeHierarchyItem>>) -> TypeHierarchyItem {
        let mut items = items.expect("items");
        assert_eq!(items.len(), 1, "{items:?}");
        items.remove(0)
    }

    #[test]
    fn req_thi_03_01_prepare_on_model_name_returns_table_item() {
        let (state, _, models) = workspace();
        let admin = one(prepare(&models, at(MODELS, "Admin(", 2), &state));
        assert_eq!(admin.name, "Admin");
        assert_eq!(admin.kind, SymbolKind::CLASS);
        assert_eq!(admin.detail.as_deref(), Some("table admins"));
        assert_eq!(admin.uri, models);
        assert_eq!(admin.selection_range.start, at(MODELS, "Admin(", 0));
        assert_eq!(admin.range.start, at(MODELS, "class Admin", 0));
        // End-inclusive: the caret right after the name still prepares it.
        let after = one(prepare(&models, at(MODELS, "Admin(", 5), &state));
        assert_eq!(after.name, "Admin");
    }

    #[test]
    fn req_thi_02_03_prepare_on_header_base_names_the_base_class() {
        let (state, base, models) = workspace();
        let model = one(prepare(&models, at(MODELS, "(Model)", 3), &state));
        assert_eq!(model.name, "Model");
        assert_eq!(model.uri, base);
        assert_eq!(model.detail.as_deref(), Some("abstract base"));
        assert_eq!(model.selection_range.start, at(BASE, "Model(", 0));
    }

    #[test]
    fn req_thi_02_04_prepare_off_a_class_is_none() {
        let (state, base, models) = workspace();
        assert!(prepare(&models, at(MODELS, "__tablename__", 2), &state).is_none());
        assert!(prepare(&models, at(MODELS, "mapped_column()", 3), &state).is_none());
        // The import of `Model` is not a class header.
        assert!(prepare(&models, at(MODELS, "import Model", 9), &state).is_none());
        // `DeclarativeBase` is not an indexed class.
        assert!(prepare(&base, at(BASE, "(DeclarativeBase)", 4), &state).is_none());
    }

    #[test]
    fn req_thi_04_02_supertypes_follow_known_bases_in_written_order() {
        let (state, base, models) = workspace();
        let admin = one(prepare(&models, at(MODELS, "Admin(", 1), &state));
        let supers = supertypes(&admin, &state).unwrap();
        assert_eq!(names(&supers), ["Model"]);
        assert_eq!(supers[0].uri, base);

        let supers = supertypes(&supers[0], &state).unwrap();
        assert_eq!(names(&supers), ["WithTimestamps", "Base"]);
        assert_eq!(supers[1].detail.as_deref(), Some("declarative base"));
        assert_eq!(supers[0].detail.as_deref(), Some("mixin"));
        // The declarative base spans its class statement, not just its name.
        assert_eq!(supers[1].range.start, at(BASE, "class Base", 0));
        assert_eq!(supers[1].selection_range.start, at(BASE, "Base(", 0));
        // `DeclarativeBase` is outside the index: Base has no supertypes.
        assert!(supertypes(&supers[1], &state).is_none());
    }

    #[test]
    fn req_thi_05_02_subtypes_list_classes_naming_the_base() {
        let (state, base, _) = workspace();
        let model = one(prepare(&base, at(BASE, "Model(", 1), &state));
        assert_eq!(names(&subtypes(&model, &state).unwrap()), ["Admin"]);
        let base_item = one(prepare(&base, at(BASE, "Base(", 1), &state));
        assert_eq!(names(&subtypes(&base_item, &state).unwrap()), ["Model"]);
        let mixin = one(prepare(&base, at(BASE, "WithTimestamps:", 1), &state));
        assert_eq!(names(&subtypes(&mixin, &state).unwrap()), ["Model"]);
    }

    #[test]
    fn req_thi_03_02_items_are_identified_by_data_not_range() {
        let (state, _, models) = workspace();
        let mut admin = one(prepare(&models, at(MODELS, "Admin(", 1), &state));
        // A client in another encoding sends different ranges back.
        admin.range = Range::default();
        admin.selection_range = Range::default();
        assert_eq!(names(&supertypes(&admin, &state).unwrap()), ["Model"]);
        admin.data = Some(serde_json::json!({ "name": "Nope" }));
        assert!(supertypes(&admin, &state).is_none());
    }

    #[test]
    fn req_thi_03_03_same_named_classes_in_two_files_stay_apart() {
        let state = WorkspaceState::new();
        let base = "from sqlalchemy.orm import DeclarativeBase\n\n\nclass Base(DeclarativeBase):\n    pass\n";
        let a_src = "from base import Base\n\n\nclass User(Base):\n    __tablename__ = \"a_users\"\n\n\nclass Admin(User):\n    pass\n";
        let b_src =
            "from base import Base\n\n\nclass User(Base):\n    __tablename__ = \"b_users\"\n";
        index_py(&state, "file:///base.py", base);
        let a = index_py(&state, "file:///a.py", a_src);
        let b = index_py(&state, "file:///b.py", b_src);
        state.link_inheritance();
        let a_user = one(prepare(&a, at(a_src, "User(", 1), &state));
        let b_user = one(prepare(&b, at(b_src, "User(", 1), &state));
        assert_eq!(a_user.detail.as_deref(), Some("table a_users"));
        assert_eq!(b_user.detail.as_deref(), Some("table b_users"));
        assert_eq!(names(&subtypes(&a_user, &state).unwrap()), ["Admin"]);
        assert!(subtypes(&b_user, &state).is_none());
        // The header base resolves to the same-file `User`.
        let header = one(prepare(&a, at(a_src, "(User)", 1), &state));
        assert_eq!(header.uri, a);
    }

    const SITES: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class ZMixin:
    z: Mapped[int] = mapped_column()


class AMixin:
    a: Mapped[int] = mapped_column()


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
    author: Mapped["User"] = relationship("User")


class N(ZMixin, Base, AMixin, Unknown):
    pass
"#;

    fn sites_workspace() -> (WorkspaceState, Uri) {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/sites.py", SITES);
        state.link_inheritance();
        (state, u)
    }

    #[test]
    fn req_thi_02_01_prepare_on_relationship_string_returns_model() {
        let (state, u) = sites_workspace();
        let user = one(prepare(&u, at(SITES, "relationship(\"User", 15), &state));
        assert_eq!(user.name, "User");
        assert_eq!(user.detail.as_deref(), Some("table users"));
        assert_eq!(user.selection_range.start, at(SITES, "User(Base)", 0));
    }

    #[test]
    fn req_thi_02_02_prepare_on_foreign_key_table_half_returns_model() {
        let (state, u) = sites_workspace();
        let user = one(prepare(&u, at(SITES, "\"users.id\"", 3), &state));
        assert_eq!(user.name, "User");
    }

    #[test]
    fn req_thi_04_01_supertypes_keep_written_order_of_known_classes() {
        let (state, u) = sites_workspace();
        let n = one(prepare(&u, at(SITES, "N(ZMixin", 0), &state));
        assert_eq!(
            names(&supertypes(&n, &state).unwrap()),
            ["ZMixin", "Base", "AMixin"]
        );
    }

    #[test]
    fn req_thi_05_01_leaf_subtypes_are_none() {
        let (state, u) = sites_workspace();
        let n = one(prepare(&u, at(SITES, "N(ZMixin", 0), &state));
        assert!(subtypes(&n, &state).is_none());
    }

    const MIXIN_MODEL: &str = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass Model:\n    id: Mapped[int] = mapped_column(primary_key=True)\n";

    fn two_models(admin_src: &str) -> (WorkspaceState, Uri, Uri) {
        let state = WorkspaceState::new();
        let a = index_py(&state, "file:///app/a.py", MIXIN_MODEL);
        index_py(&state, "file:///app/b.py", MIXIN_MODEL);
        let admin = index_py(&state, "file:///app/admin.py", admin_src);
        state.link_inheritance();
        (state, a, admin)
    }

    #[test]
    fn req_thi_03_04_ambiguous_base_resolves_through_the_files_import() {
        let src = "from app.a import Model\n\n\nclass Admin(Model):\n    pass\n";
        let (state, a, admin) = two_models(src);
        let item = one(prepare(&admin, at(src, "Admin(", 1), &state));
        let supers = supertypes(&item, &state).unwrap();
        assert_eq!(names(&supers), ["Model"]);
        assert_eq!(supers[0].uri, a);
        let header = one(prepare(&admin, at(src, "(Model)", 3), &state));
        assert_eq!(header.uri, a);
    }

    #[test]
    fn req_thi_03_05_ambiguous_base_without_import_resolves_to_nothing() {
        let src = "class Admin(Model):\n    pass\n";
        let (state, _, admin) = two_models(src);
        let item = one(prepare(&admin, at(src, "Admin(", 1), &state));
        assert!(supertypes(&item, &state).is_none());
        assert!(prepare(&admin, at(src, "(Model)", 3), &state).is_none());
    }

    const AUDIT: &str = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass Audit:\n    id: Mapped[int] = mapped_column(primary_key=True)\n";

    #[test]
    fn req_thi_03_07_relative_import_follows_package_reexport() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/accounts/models.py", AUDIT);
        let base = index_py(&state, "file:///app/billing/models/base.py", AUDIT);
        index_py(
            &state,
            "file:///app/billing/models/__init__.py",
            "from .base import Audit\n",
        );
        let src = "from .models import Audit\n\n\nclass Post(Audit):\n    pass\n";
        let post = index_py(&state, "file:///app/billing/post.py", src);
        state.link_inheritance();
        let item = one(prepare(&post, at(src, "Post(", 1), &state));
        let supers = supertypes(&item, &state).unwrap();
        assert_eq!(names(&supers), ["Audit"]);
        assert_eq!(supers[0].uri, base);
        let header = one(prepare(&post, at(src, "(Audit)", 3), &state));
        assert_eq!(header.uri, base);
    }

    #[test]
    fn req_thi_03_08_parent_relative_import_resolves() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/accounts/models.py", AUDIT);
        let mixins = index_py(&state, "file:///app/mixins.py", AUDIT);
        let src = "from ..mixins import Audit\n\n\nclass Post(Audit):\n    pass\n";
        let post = index_py(&state, "file:///app/billing/post.py", src);
        state.link_inheritance();
        let item = one(prepare(&post, at(src, "Post(", 1), &state));
        let supers = supertypes(&item, &state).unwrap();
        assert_eq!(names(&supers), ["Audit"]);
        assert_eq!(supers[0].uri, mixins);
    }

    #[test]
    fn req_thi_03_06_legacy_declarative_base_item_spans_the_assignment() {
        let state = WorkspaceState::new();
        let src = "from sqlalchemy.orm import declarative_base\n\nBase = declarative_base()\n";
        let u = index_py(&state, "file:///app/legacy.py", src);
        state.link_inheritance();
        let item = one(prepare(&u, at(src, "Base =", 1), &state));
        assert_eq!(item.detail.as_deref(), Some("declarative base"));
        let start = at(src, "Base =", 0);
        assert_eq!(item.range.start, start);
        assert_eq!(
            item.range.end,
            Position {
                line: start.line,
                character: "Base = declarative_base()".len() as u32
            }
        );
        assert_eq!(
            item.selection_range.end,
            Position {
                line: start.line,
                character: 4
            }
        );
    }

    #[test]
    fn req_thi_05_03_base_cycle_terminates() {
        let state = WorkspaceState::new();
        let src = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass A(B):\n    x: Mapped[int] = mapped_column()\n\n\nclass B(A):\n    y: Mapped[int] = mapped_column()\n";
        let u = index_py(&state, "file:///app/cycle.py", src);
        state.link_inheritance();
        let a = one(prepare(&u, at(src, "A(B)", 0), &state));
        let b = one(prepare(&u, at(src, "B(A)", 0), &state));
        assert_eq!(names(&supertypes(&a, &state).unwrap()), ["B"]);
        assert_eq!(names(&subtypes(&a, &state).unwrap()), ["B"]);
        assert_eq!(names(&supertypes(&b, &state).unwrap()), ["A"]);
        assert_eq!(names(&subtypes(&b, &state).unwrap()), ["A"]);
    }

    #[test]
    fn req_thi_06_01_removed_class_item_answers_none() {
        let (state, base, models) = workspace();
        let admin = one(prepare(&models, at(MODELS, "Admin(", 1), &state));
        assert!(supertypes(&admin, &state).is_some());
        state.remove_file(&models);
        assert!(supertypes(&admin, &state).is_none());
        assert!(subtypes(&admin, &state).is_none());
        let model = one(prepare(&base, at(BASE, "Model(", 1), &state));
        assert!(subtypes(&model, &state).is_none());
    }
}
