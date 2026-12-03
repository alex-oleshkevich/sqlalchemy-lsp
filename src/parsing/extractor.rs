use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use dashmap::DashMap;
use tree_sitter::{Node, Tree};

use super::python::{dotted_halves, node_text, strip_string_quotes, ts_range, unwrap_expr_stmt};
use crate::model::types::{
    AssociationProxy, Attributes, Column, ColumnArgs, DecoratedMethod, ForeignKeyRef, MappedType,
    Mention, Mixin, Model, Range, Relationship, StringFkRef, StringKwarg, TableArg, c3_order,
};

// ── Symbol table ─────────────────────────────────────────────────────────────

/// Where a local name was imported from.
#[derive(Clone, Debug)]
pub struct Binding {
    pub module: String,
    pub name: String,
    /// `module.name`, kept so `SymbolTable::resolve` borrows instead of formatting.
    pub canonical: String,
}

impl Binding {
    fn new(module: &str, name: String) -> Self {
        Binding {
            canonical: format!("{module}.{name}"),
            module: module.to_string(),
            name,
        }
    }
}

/// What an `X = Annotated[T, mapped_column(...)]` type alias contributes to a column typed
/// with it: the `mapped_column` arguments, its `ForeignKey`, and the base type `T`.
#[derive(Clone, Debug, PartialEq)]
pub struct AliasDef {
    pub args: ColumnArgs,
    pub foreign_key: Option<ForeignKeyRef>,
    pub mapped_type: MappedType,
}

/// Per-file import/alias table built before the class walk.
/// REQ-EXTRACT-07: resolves every alias to its canonical (module, name).
///
/// Names are classified by binding, never by spelling (REQ-EXTRACT-07g): a name is
/// SQLAlchemy's only when it resolves to a `sqlalchemy…` symbol. A name that resolves to
/// anything else (`from mypkg import Thing as String`) is not. A name with no binding at all
/// (`is_unbound`: not imported and not defined in this file — it may come from a star or
/// dynamic import) falls back to its literal spelling; a local `class String` shadows that.
#[derive(Default, Debug)]
pub struct SymbolTable {
    /// local_name → canonical binding (from `import X as Y` or `from M import X as Y`)
    pub bindings: HashMap<String, Binding>,
    /// local_name → module path (from `import M as X` or `import M.sub as X`)
    pub module_aliases: HashMap<String, String>,
    /// modules from `from M import *`
    pub star_imports: Vec<String>,
    /// Type alias name → what `X = Annotated[T, mapped_column(...)]` contributes
    pub aliases: HashMap<String, AliasDef>,
    /// `type_annotation_map` entries of this file's declarative bases (or a module-level
    /// `registry(type_annotation_map=...)`): annotation type text → SQL type.
    pub type_annotation_map: HashMap<String, MappedType>,
    /// Module-level `NAME = "literal"` constants, so `__tablename__ = NAME` resolves.
    pub string_constants: HashMap<String, String>,
    /// Names this file defines at module level (classes, functions, assignments).
    pub local_defs: HashSet<String>,
}

impl SymbolTable {
    /// Resolve a local name or dotted path to `"module.name"`, or `None` if unknown.
    pub fn resolve<'a>(&'a self, name: &str) -> Option<Cow<'a, str>> {
        if let Some(b) = self.bindings.get(name) {
            return Some(Cow::Borrowed(b.canonical.as_str()));
        }
        if let Some(dot) = name.find('.') {
            let prefix = &name[..dot];
            let rest = &name[dot + 1..];
            if let Some(module_path) = self.module_aliases.get(prefix) {
                return Some(Cow::Owned(format!("{}.{}", module_path, rest)));
            }
            // `from sqlalchemy import orm` binds a submodule: `orm.mapped_column`
            if let Some(b) = self.bindings.get(prefix) {
                return Some(Cow::Owned(format!("{}.{}", b.canonical, rest)));
            }
        }
        for m in &self.star_imports {
            if is_known_sa_export(m, name) {
                return Some(Cow::Owned(format!("{}.{}", m, name)));
            }
        }
        None
    }

    /// True when `name` is neither imported nor defined in this file, so it may still come
    /// from a star or dynamic import and may be read by its spelling.
    pub fn is_unbound(&self, name: &str) -> bool {
        let head = name.split('.').next().unwrap_or(name);
        !self.local_defs.contains(head) && self.resolve(name).is_none()
    }

    /// `name` resolves to a `sqlalchemy…` symbol whose last segment is `last`.
    pub fn is_sa(&self, name: &str, last: &str) -> bool {
        self.resolve(name)
            .is_some_and(|c| c.starts_with("sqlalchemy") && c.rsplit('.').next() == Some(last))
    }

    /// `is_sa`, or an unbound name spelled `last` (optionally qualified).
    pub fn is_sa_or_unbound(&self, name: &str, last: &str) -> bool {
        self.is_sa(name, last) || (self.is_unbound(name) && name.rsplit('.').next() == Some(last))
    }

    #[cfg(test)]
    pub fn is_relationship(&self, local: &str) -> bool {
        self.is_sa(local, "relationship") || self.is_sa(local, "relation")
    }

    pub fn is_column(&self, local: &str) -> bool {
        self.is_sa(local, "Column")
    }

    pub fn is_sa_abstract_base(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some(
                "sqlalchemy.orm.DeclarativeBase"
                    | "sqlalchemy.orm.decl_api.DeclarativeBase"
                    | "sqlalchemy.orm.DeclarativeBaseNoMeta"
                    | "sqlalchemy.orm.decl_api.DeclarativeBaseNoMeta"
                    | "sqlalchemy.orm.MappedAsDataclass"
                    | "sqlalchemy.orm.decl_api.MappedAsDataclass"
            )
        )
    }

    /// `MappedAsDataclass`, which is a mixin rather than a base.
    pub fn is_dataclass_mixin(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some("sqlalchemy.orm.MappedAsDataclass" | "sqlalchemy.orm.decl_api.MappedAsDataclass")
        )
    }

    #[cfg(test)]
    pub fn is_mapped(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some("sqlalchemy.orm.Mapped" | "sqlalchemy.Mapped")
        )
    }

    pub fn module_path(&self, alias: &str) -> Option<&str> {
        self.module_aliases.get(alias).map(String::as_str)
    }
}

fn is_known_sa_export(module: &str, name: &str) -> bool {
    match module {
        "sqlalchemy" | "sqlalchemy.sql" => matches!(
            name,
            "String"
                | "Integer"
                | "Float"
                | "Boolean"
                | "DateTime"
                | "Text"
                | "BigInteger"
                | "SmallInteger"
                | "Numeric"
                | "Date"
                | "Time"
                | "LargeBinary"
                | "JSON"
                | "ARRAY"
                | "UUID"
                | "ForeignKey"
                | "Column"
                | "Table"
                | "MetaData"
        ),
        "sqlalchemy.orm" => matches!(
            name,
            "relationship"
                | "relation"
                | "mapped_column"
                | "Mapped"
                | "WriteOnlyMapped"
                | "DynamicMapped"
                | "DeclarativeBase"
                | "DeclarativeBaseNoMeta"
                | "MappedAsDataclass"
                | "declared_attr"
                | "registry"
                | "Session"
        ),
        "typing" | "typing_extensions" => {
            matches!(name, "Optional" | "List" | "Union" | "Annotated" | "Any")
        }
        _ => false,
    }
}

// ── Symbol table construction ─────────────────────────────────────────────────

pub fn build_symbol_table(root: Node, source: &[u8]) -> SymbolTable {
    let mut st = SymbolTable::default();
    walk_for_imports(root, source, &mut st);
    st
}

/// Collects imports and module-level definitions from the module and every nested block that
/// is not a function or class body (`if TYPE_CHECKING:`, `try`/`except`/`else`/`finally`, ...).
fn walk_for_imports(node: Node, source: &[u8], st: &mut SymbolTable) {
    match node.kind() {
        "import_statement" => handle_import(node, source, st),
        "import_from_statement" => handle_from_import(node, source, st),
        "class_definition" | "function_definition" => {
            if let Some(n) = node.child_by_field_name("name") {
                st.local_defs.insert(node_text(n, source).to_string());
            }
        }
        "decorated_definition" => {
            if let Some(def) = node.child_by_field_name("definition") {
                walk_for_imports(def, source, st);
            }
        }
        "expression_statement" => {
            let target = node
                .named_child(0)
                .filter(|a| a.kind() == "assignment")
                .and_then(|a| a.child_by_field_name("left"))
                .filter(|l| l.kind() == "identifier");
            if let Some(t) = target {
                st.local_defs.insert(node_text(t, source).to_string());
            }
        }
        "module"
        | "block"
        | "if_statement"
        | "elif_clause"
        | "else_clause"
        | "try_statement"
        | "except_clause"
        | "except_group_clause"
        | "finally_clause"
        | "with_statement"
        | "for_statement"
        | "while_statement" => {
            let mut c = node.walk();
            for child in node.named_children(&mut c) {
                walk_for_imports(child, source, st);
            }
        }
        _ => {}
    }
}

/// In tree-sitter-python 0.25, import_statement exposes names via `name` field (multiple).
fn handle_import(node: Node, source: &[u8], st: &mut SymbolTable) {
    let mut c = node.walk();
    for child in node.children_by_field_name("name", &mut c) {
        match child.kind() {
            "dotted_name" => {
                let name = node_text(child, source);
                st.module_aliases.insert(name.to_string(), name.to_string());
                if let Some(dot) = name.find('.') {
                    st.module_aliases
                        .entry(name[..dot].to_string())
                        .or_insert_with(|| name[..dot].to_string());
                }
            }
            "aliased_import" => {
                if let (Some(n), Some(a)) = (
                    child.child_by_field_name("name"),
                    child.child_by_field_name("alias"),
                ) {
                    st.module_aliases.insert(
                        node_text(a, source).to_string(),
                        node_text(n, source).to_string(),
                    );
                }
            }
            _ => {}
        }
    }
}

/// In tree-sitter-python 0.25, import_from_statement exposes:
///   - module_name field (single)
///   - name field (multiple): dotted_name or aliased_import
///   - wildcard_import as a non-field named child
fn handle_from_import(node: Node, source: &[u8], st: &mut SymbolTable) {
    let module = match node.child_by_field_name("module_name") {
        Some(mn) => node_text(mn, source).to_string(),
        None => return,
    };

    // Check for wildcard: it appears as a non-field named child
    {
        let mut wc = node.walk();
        for child in node.named_children(&mut wc) {
            if child.kind() == "wildcard_import" {
                st.star_imports.push(module.clone());
                return;
            }
        }
    }

    let mut c = node.walk();
    for child in node.children_by_field_name("name", &mut c) {
        match child.kind() {
            "aliased_import" => {
                if let (Some(n), Some(a)) = (
                    child.child_by_field_name("name"),
                    child.child_by_field_name("alias"),
                ) {
                    let orig = node_text(n, source).to_string();
                    let local = node_text(a, source).to_string();
                    st.bindings.insert(local, Binding::new(&module, orig));
                }
            }
            "dotted_name" => {
                let name = node_text(child, source).to_string();
                st.bindings
                    .insert(name.clone(), Binding::new(&module, name));
            }
            _ => {}
        }
    }
}

// ── Base class registry ───────────────────────────────────────────────────────

#[derive(Default)]
pub struct BaseRegistry {
    base_names: HashSet<String>,
}

impl BaseRegistry {
    pub fn register(&mut self, name: &str) {
        if !self.base_names.contains(name) {
            self.base_names.insert(name.to_string());
        }
    }

    pub fn is_base(&self, class_name: &str) -> bool {
        self.base_names.contains(class_name)
    }
}

/// Scan module-level assignments for `X = Annotated[T, mapped_column(...)]` and populate
/// `sym.aliases` so columns declared as `id: Mapped[X]` (no RHS) resolve their column
/// metadata (primary_key, nullable, foreign key, ...) from the alias definition.
fn collect_annotated_aliases(root: Node, source: &[u8], st: &mut SymbolTable) {
    let mut c = root.walk();
    for node in root.named_children(&mut c) {
        let stmt = unwrap_expr_stmt(node);
        let (left, right) = match stmt.kind() {
            // `X = Annotated[...]` (a typed `X: T = ...` is not an alias)
            "assignment" if stmt.child_by_field_name("type").is_none() => (
                stmt.child_by_field_name("left"),
                stmt.child_by_field_name("right"),
            ),
            // PEP 695: `type X = Annotated[...]`; both sides are wrapped in a `type` node
            "type_alias_statement" => (
                stmt.child_by_field_name("left")
                    .and_then(|n| n.named_child(0)),
                stmt.child_by_field_name("right")
                    .and_then(|n| n.named_child(0)),
            ),
            _ => continue,
        };
        let (Some(left), Some(right)) = (left, right) else {
            continue;
        };
        if left.kind() != "identifier" {
            continue;
        }
        let name = node_text(left, source).to_string();
        // Use import-aware resolution: handles Annotated, typing.Annotated, any alias
        if !rhs_is_annotated_subscript(right, source, st) {
            continue;
        }
        // `Annotated[OtherAlias, ...]` builds on the inner alias
        let base_text = right
            .child_by_field_name("subscript")
            .map(|n| node_text(n, source).trim());
        let inner_alias = base_text
            .and_then(|t| st.aliases.get(annotation_type_key(t, st)))
            .cloned();
        let mut mapped_type = base_text.map_or(MappedType::Unknown(String::new()), |t| {
            parse_inner_type(t, st)
        });
        if let (MappedType::Unknown(_), Some(inner)) = (&mapped_type, &inner_alias) {
            mapped_type = inner.mapped_type.clone();
        }
        let def = match find_mapped_column_call_in_subtree(right, source, st) {
            Some(mc_args) => {
                let call = parse_column_call(&mc_args, source, st);
                let (args, foreign_key) = match &inner_alias {
                    Some(inner) => (
                        call.args.over(&inner.args),
                        call.foreign_key.or_else(|| inner.foreign_key.clone()),
                    ),
                    None => (call.args, call.foreign_key),
                };
                Some(AliasDef {
                    args,
                    foreign_key,
                    mapped_type,
                })
            }
            None => inner_alias,
        };
        if let Some(def) = def {
            st.aliases.insert(name, def);
        }
    }
}

/// Returns true if `node` is a subscript whose base name resolves to `typing.Annotated`
/// via the import table (handles `Annotated[...]`, `typing.Annotated[...]`, custom aliases).
fn rhs_is_annotated_subscript(node: Node, source: &[u8], sym: &SymbolTable) -> bool {
    if node.kind() != "subscript" {
        return false;
    }
    let Some(value) = node.child_by_field_name("value") else {
        return false;
    };
    let name = node_text(value, source);
    is_annotated_name(name, sym)
}

/// Returns true if `name` is a bare or qualified reference to `typing.Annotated` (or its
/// `typing_extensions` twin).
fn is_annotated_name(name: &str, sym: &SymbolTable) -> bool {
    matches!(
        sym.resolve(name).as_deref(),
        Some("typing.Annotated" | "typing_extensions.Annotated")
    )
}

/// Depth-first search for a `mapped_column(...)` call anywhere in `node`'s subtree.
/// Returns the `arguments` node of the first match, or `None`.
fn find_mapped_column_call_in_subtree<'tree>(
    node: Node<'tree>,
    source: &[u8],
    sym: &SymbolTable,
) -> Option<Node<'tree>> {
    if node.kind() == "call" {
        let func_name = node
            .child_by_field_name("function")
            .map(|n| node_text(n, source))
            .unwrap_or("");
        if call_kind(func_name, sym, false) == Some(CallKind::MappedColumn) {
            return node.child_by_field_name("arguments");
        }
    }
    let mut c = node.walk();
    for child in node.named_children(&mut c) {
        if let Some(result) = find_mapped_column_call_in_subtree(child, source, sym) {
            return Some(result);
        }
    }
    None
}

// ── Main extraction entry point ───────────────────────────────────────────────

/// Extract only the annotated type aliases from `source` (e.g. `UUIDPk = Annotated[...]`).
/// Used to populate the global alias index before extracting models.
pub fn extract_annotated_aliases(source: &str, tree: &Tree) -> HashMap<String, AliasDef> {
    let bytes = source.as_bytes();
    let root = tree.root_node();
    let mut sym = build_symbol_table(root, bytes);
    collect_annotated_aliases(root, bytes, &mut sym);
    sym.aliases
}

/// Extract the file's mapped models and the table-less classes (mixins, abstract bases) whose
/// attributes models in other files inherit.
pub fn extract_classes(
    source: &str,
    tree: &Tree,
    global_aliases: &DashMap<String, AliasDef>,
) -> (Vec<Model>, Vec<Mixin>) {
    let bytes = source.as_bytes();
    let root = tree.root_node();

    let mut sym = build_symbol_table(root, bytes);

    // Imported names resolve through the global alias index, under the name they were
    // defined with: `from common import IntPk as Pk` finds `IntPk`. This runs before the
    // file's own aliases so a local `Annotated[Imported, ...]` can build on one, and a local
    // definition then overrides an imported one.
    for (local, binding) in &sym.bindings {
        if let Some(def) = global_aliases.get(binding.name.as_str()) {
            sym.aliases.insert(local.clone(), def.clone());
        }
    }
    collect_annotated_aliases(root, bytes, &mut sym);

    let mut classes = Vec::new();
    collect_class_nodes(root, &mut classes);
    // Whether each class directly extends an SA abstract base, computed once per class
    let declarative: Vec<bool> = classes
        .iter()
        .map(|node| class_is_declarative_base(node, bytes, &sym))
        .collect();

    // First pass: collect declarative bases defined in this file, plus the
    // `type_annotation_map` their bodies (or a module-level `registry(...)`) declare
    let mut bases = BaseRegistry::default();
    let mut type_map = HashMap::new();
    collect_type_annotation_map(&root, bytes, &sym, &mut type_map);
    for (node, &is_base) in classes.iter().zip(&declarative) {
        let name = node
            .child_by_field_name("name")
            .map(|n| node_text(n, bytes))
            .unwrap_or("");
        if is_base {
            bases.register(name);
            if let Some(body) = node.child_by_field_name("body") {
                collect_type_annotation_map(&body, bytes, &sym, &mut type_map);
            }
        }
    }
    sym.type_annotation_map = type_map;
    collect_module_constants(root, bytes, &mut sym);

    let mut local = LocalClasses::new();
    for node in &classes {
        if let Some(n) = node.child_by_field_name("name") {
            local.insert(node_text(n, bytes).to_string(), *node);
        }
    }

    // Second pass: extract ORM models and the table-less classes they may inherit from
    let mut models = Vec::new();
    let mut mixins = Vec::new();
    let mut model_names: HashSet<String> = HashSet::new();
    let mut cache = InheritCache::new();
    for (node, &is_base) in classes.iter().zip(&declarative) {
        if let Some(model) = try_extract_model(
            node,
            bytes,
            &sym,
            &bases,
            &local,
            &model_names,
            is_base,
            &mut cache,
        ) {
            // A class defined twice (`if`/`else` branches) keeps its first definition.
            if model_names.insert(model.name.clone()) {
                models.push(model);
            }
        } else if let Some(mixin) = try_extract_mixin(node, bytes, &sym, &local, &mut cache) {
            mixins.push(mixin);
        }
    }
    (models, mixins)
}

// ── Class classification ──────────────────────────────────────────────────────

/// A class is a declarative base only if it directly extends an SA abstract
/// base (`DeclarativeBase` etc.). User-defined intermediate bases like `class
/// Base(DeclarativeBase)` are bases; `class User(Base)` is a model, not a base.
fn class_is_declarative_base(class_node: &Node, source: &[u8], sym: &SymbolTable) -> bool {
    let Some(args) = class_node.child_by_field_name("superclasses") else {
        return false;
    };
    let sole_base = args.named_child_count() == 1;
    let mut c = args.walk();
    for base in args.named_children(&mut c) {
        let text = node_text(base, source);
        // `MappedAsDataclass` is a mixin: `class M(MappedAsDataclass, Base)` is a model.
        let dataclass_mixin = sym.is_dataclass_mixin(text);
        if sym.is_sa_abstract_base(text) && (sole_base || !dataclass_mixin) {
            return true;
        }
    }
    false
}

fn class_is_model(
    class_node: &Node,
    source: &[u8],
    bases: &BaseRegistry,
    models: &HashSet<String>,
) -> bool {
    if class_body_has_tablename(class_node, source) {
        return true;
    }
    let Some(args) = class_node.child_by_field_name("superclasses") else {
        return false;
    };
    let mut c = args.walk();
    for base_node in args.named_children(&mut c) {
        // A base that is itself a model in this file makes a single-table-inheritance subclass.
        let text = node_text(base_node, source);
        if bases.is_base(text) || models.contains(text) {
            return true;
        }
    }
    false
}

fn class_body_has_tablename(class_node: &Node, source: &[u8]) -> bool {
    let Some(body) = class_node.child_by_field_name("body") else {
        return false;
    };
    let mut c = body.walk();
    for outer in body.named_children(&mut c) {
        // `@declared_attr def __tablename__(cls)`
        if outer.kind() == "decorated_definition" {
            let name = outer
                .child_by_field_name("definition")
                .and_then(|d| d.child_by_field_name("name"))
                .map(|n| node_text(n, source));
            if matches!(name, Some("__tablename__" | "__table__")) {
                return true;
            }
            continue;
        }
        let stmt = unwrap_expr_stmt(outer);
        if stmt.kind() == "assignment" {
            if let Some(left) = stmt.child_by_field_name("left") {
                if matches!(node_text(left, source), "__tablename__" | "__table__") {
                    return true;
                }
            }
        }
    }
    false
}

/// Every class definition reachable without entering a function or class body: module level,
/// `if`/`try`/`with`/loop blocks (`if TYPE_CHECKING:`), and decorated classes (`@final class X`).
fn collect_class_nodes<'t>(node: Node<'t>, out: &mut Vec<Node<'t>>) {
    let mut c = node.walk();
    for child in node.named_children(&mut c) {
        match child.kind() {
            "class_definition" => out.push(child),
            "decorated_definition" => {
                if let Some(def) = child
                    .child_by_field_name("definition")
                    .filter(|d| d.kind() == "class_definition")
                {
                    out.push(def);
                }
            }
            "if_statement"
            | "elif_clause"
            | "else_clause"
            | "try_statement"
            | "except_clause"
            | "except_group_clause"
            | "finally_clause"
            | "with_statement"
            | "for_statement"
            | "while_statement"
            | "block" => collect_class_nodes(child, out),
            _ => {}
        }
    }
}

/// Reads `type_annotation_map = {...}` assignments and `registry(type_annotation_map={...})`
/// calls among the direct statements of `container`.
fn collect_type_annotation_map(
    container: &Node,
    source: &[u8],
    sym: &SymbolTable,
    out: &mut HashMap<String, MappedType>,
) {
    let mut c = container.walk();
    for outer in container.named_children(&mut c) {
        let stmt = unwrap_expr_stmt(outer);
        if stmt.kind() != "assignment" {
            continue;
        }
        let Some(rhs) = stmt.child_by_field_name("right") else {
            continue;
        };
        let named_map = stmt
            .child_by_field_name("left")
            .is_some_and(|l| node_text(l, source) == "type_annotation_map");
        if named_map && rhs.kind() == "dictionary" {
            read_type_annotation_dict(&rhs, source, sym, out);
        } else if rhs.kind() == "call" {
            let Some(args) = rhs.child_by_field_name("arguments") else {
                continue;
            };
            let mut ac = args.walk();
            for arg in args.named_children(&mut ac) {
                if arg.kind() != "keyword_argument" {
                    continue;
                }
                let is_map = arg
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, source) == "type_annotation_map");
                if let Some(val) = arg
                    .child_by_field_name("value")
                    .filter(|v| is_map && v.kind() == "dictionary")
                {
                    read_type_annotation_dict(&val, source, sym, out);
                }
            }
        }
    }
}

fn read_type_annotation_dict(
    dict: &Node,
    source: &[u8],
    sym: &SymbolTable,
    out: &mut HashMap<String, MappedType>,
) {
    let mut c = dict.walk();
    for pair in dict.named_children(&mut c).filter(|n| n.kind() == "pair") {
        let (Some(key), Some(val)) = (
            pair.child_by_field_name("key"),
            pair.child_by_field_name("value"),
        ) else {
            continue;
        };
        if let Some(sql) = resolve_sql_type(&val, source, sym) {
            out.insert(node_text(key, source).trim().to_string(), sql);
        }
    }
}

/// Module-level `NAME = "literal"` assignments.
fn collect_module_constants(root: Node, source: &[u8], sym: &mut SymbolTable) {
    let mut c = root.walk();
    for outer in root.named_children(&mut c) {
        let stmt = unwrap_expr_stmt(outer);
        if stmt.kind() != "assignment" {
            continue;
        }
        let (Some(left), Some(right)) = (
            stmt.child_by_field_name("left"),
            stmt.child_by_field_name("right"),
        ) else {
            continue;
        };
        if left.kind() != "identifier" {
            continue;
        }
        if let Some(value) = plain_string(&right, source) {
            sym.string_constants
                .insert(node_text(left, source).to_string(), value);
        }
    }
}

// ── Model extraction ──────────────────────────────────────────────────────────

/// Class names defined at module level, for resolving same-file bases.
type LocalClasses<'tree> = HashMap<String, Node<'tree>>;

#[allow(clippy::too_many_arguments)]
fn try_extract_model(
    class_node: &Node,
    source: &[u8],
    sym: &SymbolTable,
    bases: &BaseRegistry,
    local: &LocalClasses,
    models: &HashSet<String>,
    is_declarative_base: bool,
    cache: &mut InheritCache,
) -> Option<Model> {
    let name_node = class_node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();

    if is_declarative_base {
        return None;
    }
    if !class_is_model(class_node, source, bases, models) {
        return None;
    }

    let mut members = match class_node.child_by_field_name("body") {
        Some(body) => extract_members(&body, source, sym),
        None => Members::default(),
    };
    if members.is_abstract {
        return None;
    }
    let bases_list = extract_base_names(class_node, source);
    inherit_members(
        &bases_list,
        local,
        source,
        sym,
        &mut members,
        &mut vec![name.clone()],
        cache,
    );

    Some(Model {
        name,
        table_name: members.table_name,
        bases: link_base_names(&bases_list, local, sym),
        inherited: Default::default(),
        columns: members.columns,
        relationships: members.relationships,
        table_args: members.table_args,
        duplicate_columns: members.duplicate_columns,
        docstring: members.docstring,
        name_range: ts_range(name_node),
        full_range: ts_range(*class_node),
        schema: members.schema,
        declarative_root: None,
        has_repr: members.has_repr,
        methods: members.methods,
        association_proxies: members.association_proxies,
    })
}

/// Base classes that mark a class as plainly not SQLAlchemy: pydantic models, enums, typed
/// dicts, protocols, exceptions.
const FOREIGN_BASE_NAMES: &[&str] = &[
    "BaseModel",
    "TypedDict",
    "NamedTuple",
    "Protocol",
    "Enum",
    "IntEnum",
    "StrEnum",
    "Flag",
    "IntFlag",
    "Exception",
    "BaseException",
];
const FOREIGN_BASE_MODULES: &[&str] = &["pydantic", "enum", "typing", "typing_extensions"];
/// Bases that say nothing about SQLAlchemy either way.
const NEUTRAL_BASE_NAMES: &[&str] = &["object", "ABC", "Generic"];

fn base_head(base: &str) -> &str {
    base.split('[').next().unwrap_or(base).trim()
}

fn base_is_foreign(base: &str, sym: &SymbolTable) -> bool {
    let head = base_head(base);
    let last = head.rsplit('.').next().unwrap_or(head);
    if FOREIGN_BASE_NAMES.contains(&last)
        || last.ends_with("Error")
        || last.ends_with("Exception")
        || last.ends_with("Warning")
    {
        return true;
    }
    let canonical = sym.resolve(head);
    let top = canonical
        .as_deref()
        .unwrap_or(head)
        .split('.')
        .next()
        .unwrap_or("");
    FOREIGN_BASE_MODULES.contains(&top)
}

/// True when the class (or a same-file ancestor) extends a clearly non-SQLAlchemy class.
fn extends_foreign_class(
    class_node: &Node,
    source: &[u8],
    sym: &SymbolTable,
    local: &LocalClasses,
    seen: &mut Vec<String>,
) -> bool {
    for base in extract_base_names(class_node, source) {
        if base_is_foreign(&base, sym) {
            return true;
        }
        if seen.contains(&base) {
            continue;
        }
        if let Some(node) = local.get(&base) {
            seen.push(base.clone());
            if extends_foreign_class(node, source, sym, local, seen) {
                return true;
            }
        }
    }
    false
}

/// True when some base is neither defined in this file nor foreign/neutral: it may be a model
/// in another file.
fn has_external_base(bases: &[String], local: &LocalClasses, sym: &SymbolTable) -> bool {
    bases.iter().any(|b| {
        !b.contains('=')
            && !local.contains_key(b)
            && !base_is_foreign(b, sym)
            && !sym
                .resolve(base_head(b))
                .is_some_and(|c| c.starts_with("sqlalchemy"))
            && !NEUTRAL_BASE_NAMES.contains(&base_head(b).rsplit('.').next().unwrap_or(""))
    })
}

/// A top-level class that owns no table but declares columns or relationships (or is marked
/// `__abstract__`), with its same-file ancestors' attributes merged in. An attribute-free class
/// that extends a class from another file (`class Manager(Employee): pass`) is kept too: its base
/// may be a model there, which pass 2 promotes it under (single-table inheritance).
fn try_extract_mixin(
    class_node: &Node,
    source: &[u8],
    sym: &SymbolTable,
    local: &LocalClasses,
    cache: &mut InheritCache,
) -> Option<Mixin> {
    let name_node = class_node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    if extends_foreign_class(class_node, source, sym, local, &mut vec![name.clone()]) {
        return None;
    }
    let mut members = extract_members(&class_node.child_by_field_name("body")?, source, sym);
    let bases = extract_base_names(class_node, source);
    inherit_members(
        &bases,
        local,
        source,
        sym,
        &mut members,
        &mut vec![name.clone()],
        cache,
    );
    let attribute_free = members.columns.is_empty() && members.relationships.is_empty();
    if attribute_free && !members.is_abstract && !has_external_base(&bases, local, sym) {
        return None;
    }
    Some(Mixin {
        name,
        bases: link_base_names(&bases, local, sym),
        attributes: Attributes {
            columns: members.columns,
            relationships: members.relationships,
        },
        is_abstract: members.is_abstract,
        has_repr: members.has_repr,
        name_range: ts_range(name_node),
        full_range: ts_range(*class_node),
    })
}

/// Everything a single class body declares.
#[derive(Default)]
struct Members {
    table_name: Option<String>,
    table_args: Vec<TableArg>,
    schema: Option<String>,
    columns: HashMap<String, Column>,
    relationships: HashMap<String, Relationship>,
    duplicate_columns: Vec<(String, Range)>,
    docstring: Option<String>,
    is_abstract: bool,
    has_repr: bool,
    methods: Vec<DecoratedMethod>,
    association_proxies: Vec<AssociationProxy>,
}

fn extract_members(body: &Node, source: &[u8], sym: &SymbolTable) -> Members {
    let mut m = Members::default();
    let mut mapper_args: Option<Node> = None;
    let mut first_stmt = true;

    let mut c = body.walk();
    for outer in body.named_children(&mut c) {
        match outer.kind() {
            "decorated_definition" => {
                first_stmt = false;
                extract_decorated(&outer, source, sym, &mut m);
                continue;
            }
            "function_definition" => {
                first_stmt = false;
                let is_repr = outer
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, source) == "__repr__");
                m.has_repr |= is_repr;
                continue;
            }
            _ => {}
        }
        // In tree-sitter-python 0.25, all expressions (including assignments)
        // are wrapped in expression_statement. Unwrap to get the real node.
        let stmt = unwrap_expr_stmt(outer);

        if first_stmt && stmt.kind() == "string" {
            let text = strip_string_quotes(node_text(stmt, source)).to_string();
            if !text.is_empty() {
                m.docstring = Some(text);
            }
            first_stmt = false;
            continue;
        }
        first_stmt = false;

        if stmt.kind() != "assignment" {
            continue;
        }
        let Some(left) = stmt.child_by_field_name("left") else {
            continue;
        };
        let lhs = node_text(left, source);
        let rhs = stmt.child_by_field_name("right");
        let annotation = stmt.child_by_field_name("type");
        match lhs {
            "__tablename__" => {
                m.table_name = rhs.and_then(|r| resolve_tablename(&r, source, sym));
            }
            "__table_args__" => {
                if let Some(r) = rhs {
                    let (args, schema) = parse_table_args(&r, source, sym);
                    m.table_args = args;
                    m.schema = schema;
                }
            }
            "__abstract__" => m.is_abstract = rhs.is_some_and(|r| node_text(r, source) == "True"),
            "__table__" => {
                if let Some(table) = rhs.filter(|r| r.kind() == "call") {
                    extract_imperative_table(&table, source, sym, &mut m);
                }
            }
            "__mapper_args__" => mapper_args = rhs,
            _ => {
                if lhs.starts_with("__") || left.kind() != "identifier" {
                    continue;
                }
                // `x: ClassVar[int] = 0` is plain class state, never a column
                if annotation.is_some_and(|a| is_classvar(node_text(a, source))) {
                    continue;
                }
                if let Some(proxy) = try_extract_association_proxy(&stmt, lhs, left, source, sym) {
                    m.association_proxies.push(proxy);
                    continue;
                }
                insert_member(
                    lhs,
                    ts_range(left),
                    ts_range(stmt),
                    annotation,
                    rhs,
                    source,
                    sym,
                    &mut m,
                );
                if let Some(doc) = trailing_comment_doc(&outer, source) {
                    if let Some(col) = m.columns.get_mut(lhs) {
                        if col.doc.is_none() && col.name_range == ts_range(left) {
                            col.doc = Some(doc);
                        }
                    }
                }
            }
        }
    }
    // `__mapper_args__` may precede the columns it names, so it applies after the walk. Columns
    // inherited from a base in another file are linked in pass 2 and are not marked here.
    if let Some(dict) = mapper_args {
        mark_mapper_primary_keys(&dict, source, &mut m);
    }
    m
}

/// `x = association_proxy("rel", "attr")`, also `sa.ext.associationproxy.association_proxy`.
fn try_extract_association_proxy(
    stmt: &Node,
    name: &str,
    name_node: Node,
    source: &[u8],
    sym: &SymbolTable,
) -> Option<AssociationProxy> {
    let rhs = stmt
        .child_by_field_name("right")
        .filter(|r| r.kind() == "call")?;
    let func = node_text(rhs.child_by_field_name("function")?, source);
    let is_proxy = match sym.resolve(func) {
        Some(canonical) => canonical == "sqlalchemy.ext.associationproxy.association_proxy",
        None => sym.is_unbound(func) && func.rsplit('.').next() == Some("association_proxy"),
    };
    if !is_proxy {
        return None;
    }
    let args = rhs.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let mut positional = args
        .named_children(&mut c)
        .filter(|a| a.kind() != "keyword_argument")
        .map(|a| plain_string(&a, source));
    let relationship = positional.next()??;
    let attribute = positional.next()??;
    Some(AssociationProxy {
        name: name.to_string(),
        relationship,
        attribute,
        name_range: ts_range(name_node),
        full_range: ts_range(*stmt),
    })
}

/// A decorated method in the class body: recorded in `methods`; a `@declared_attr` one that
/// returns `mapped_column(...)`/`relationship(...)`/`Column(...)` declares that attribute.
fn extract_decorated(outer: &Node, source: &[u8], sym: &SymbolTable, m: &mut Members) {
    let Some(def) = outer
        .child_by_field_name("definition")
        .filter(|d| d.kind() == "function_definition")
    else {
        return;
    };
    let Some(name_node) = def.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source);
    let mut cursor = outer.walk();
    let decorators: Vec<String> = outer
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "decorator")
        .map(|n| {
            // The decorator's expression child: the node itself can span a trailing
            // `# comment` (`@validates("tags")  # note`).
            let mut c = n.walk();
            let expr = n
                .named_children(&mut c)
                .find(|ch| ch.kind() != "comment")
                .unwrap_or(n);
            node_text(expr, source)
                .trim_start_matches('@')
                .trim()
                .to_string()
        })
        .collect();
    m.has_repr |= name == "__repr__";
    m.methods.push(DecoratedMethod {
        name: name.to_string(),
        decorators: decorators.clone(),
        name_range: ts_range(name_node),
        full_range: ts_range(*outer),
    });
    if !decorators.iter().any(|d| is_declared_attr(d, sym)) {
        return;
    }
    let Some(body) = def.child_by_field_name("body") else {
        return;
    };
    let mut bc = body.walk();
    let Some(value) = body
        .named_children(&mut bc)
        .filter(|s| s.kind() == "return_statement")
        .last()
        .and_then(|r| r.named_child(0))
    else {
        return;
    };
    if name == "__tablename__" {
        m.table_name = resolve_tablename(&value, source, sym);
        return;
    }
    if name.starts_with("__") {
        return;
    }
    insert_member(
        name,
        ts_range(name_node),
        ts_range(*outer),
        def.child_by_field_name("return_type"),
        Some(value),
        source,
        sym,
        m,
    );
}

fn is_declared_attr(decorator: &str, sym: &SymbolTable) -> bool {
    let head = decorator.split('(').next().unwrap_or(decorator).trim();
    match sym.resolve(head) {
        Some(c) => c.starts_with("sqlalchemy") && c.split('.').any(|s| s == "declared_attr"),
        None => sym.is_unbound(head) && head.split('.').any(|s| s == "declared_attr"),
    }
}

/// `ClassVar[int]`, `typing.ClassVar[...]`, bare `ClassVar`.
fn is_classvar(annotation: &str) -> bool {
    let head = annotation
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'')
        .split('[')
        .next()
        .unwrap_or("")
        .trim();
    head.rsplit('.').next() == Some("ClassVar")
}

fn insert_column(m: &mut Members, col: Column) {
    if let Some(old) = m.columns.insert(col.name.clone(), col) {
        m.duplicate_columns.push((old.name, old.name_range));
    }
}

/// `__table__ = Table("items", metadata, Column("id", Integer, primary_key=True), ...)`
fn extract_imperative_table(call: &Node, source: &[u8], sym: &SymbolTable, m: &mut Members) {
    let Some(args) = call.child_by_field_name("arguments") else {
        return;
    };
    let mut c = args.walk();
    for (i, arg) in args.named_children(&mut c).enumerate() {
        if i == 0 && arg.kind() == "string" {
            m.table_name = plain_string(&arg, source);
        }
        if arg.kind() != "call" {
            continue;
        }
        let func = arg
            .child_by_field_name("function")
            .map(|n| node_text(n, source));
        if !func.is_some_and(|f| sym.is_column(f)) {
            continue;
        }
        let Some(col_args) = arg.child_by_field_name("arguments") else {
            continue;
        };
        let Some(name_node) = col_args.named_child(0).filter(|n| n.kind() == "string") else {
            continue;
        };
        let Some(name) = plain_string(&name_node, source) else {
            continue;
        };
        let parsed = parse_column_call(&col_args, source, sym);
        let mut args = parsed.args;
        resolve_nullable(&mut args, None);
        insert_column(
            m,
            Column {
                name,
                key: None,
                table_key: parsed.table_key,
                mapped_type: MappedType::Unknown("Column".to_string()),
                args,
                foreign_key: parsed.foreign_key,
                doc: parsed.doc,
                name_range: ts_range(name_node),
                full_range: ts_range(arg),
                sql_type: parsed.sql_type,
                comment: parsed.comment,
                annotated: false,
                origin: None,
            },
        );
    }
}

/// `__mapper_args__ = {"primary_key": ["code"]}` marks the named columns as primary keys.
fn mark_mapper_primary_keys(dict: &Node, source: &[u8], m: &mut Members) {
    if dict.kind() != "dictionary" {
        return;
    }
    let mut c = dict.walk();
    for pair in dict.named_children(&mut c).filter(|n| n.kind() == "pair") {
        let key = pair
            .child_by_field_name("key")
            .and_then(|n| plain_string(&n, source));
        if key.as_deref() != Some("primary_key") {
            continue;
        }
        let Some(list) = pair.child_by_field_name("value") else {
            continue;
        };
        let mut lc = list.walk();
        for item in list.named_children(&mut lc) {
            let Some(col) = plain_string(&item, source) else {
                continue;
            };
            let found = if m.columns.contains_key(&col) {
                m.columns.get_mut(&col)
            } else {
                m.columns.values_mut().find(|c| c.db_name() == col)
            };
            if let Some(col) = found {
                col.args.primary_key = true;
                if !col.args.explicit_nullable_true {
                    col.args.nullable = false;
                }
            }
        }
    }
}

/// What a same-file base class contributes to its subclasses, extracted once per
/// `extract_classes` call however many classes inherit from it.
struct BaseMembers {
    owns_table: bool,
    columns: HashMap<String, Column>,
    relationships: HashMap<String, Relationship>,
    bases: Vec<String>,
}

/// Base class name → its memoized members (`None` for a class without a body).
type InheritCache = HashMap<String, Option<std::rc::Rc<BaseMembers>>>;

/// Merges columns and relationships declared on same-file bases that do not own a table
/// (mixins, `__abstract__` classes, a shared `Base`), walking up their ancestors. A base with its
/// own `__tablename__` is joined-table inheritance: the child declares its own key.
/// Bases imported from other files are linked in pass 2 (`WorkspaceState::link_inheritance`).
/// Each base's body is walked once (`cache`), not once per subclass.
fn inherit_members(
    base_names: &[String],
    local: &LocalClasses,
    source: &[u8],
    sym: &SymbolTable,
    into: &mut Members,
    seen: &mut Vec<String>,
    cache: &mut InheritCache,
) {
    for base in same_file_order(base_names, local, source, sym, cache) {
        if seen.contains(&base) {
            continue;
        }
        seen.push(base.clone());
        let Some(inherited) = base_members(&base, local, source, sym, cache) else {
            continue;
        };
        if inherited.owns_table {
            continue;
        }
        for (k, v) in &inherited.columns {
            if !into.columns.contains_key(k) {
                into.columns.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in &inherited.relationships {
            if !into.relationships.contains_key(k) {
                into.relationships.insert(k.clone(), v.clone());
            }
        }
    }
}

/// The memoized members of same-file class `base` (`None` when it is not a local class or has no body).
fn base_members(
    base: &str,
    local: &LocalClasses,
    source: &[u8],
    sym: &SymbolTable,
    cache: &mut InheritCache,
) -> Option<std::rc::Rc<BaseMembers>> {
    let base_node = local.get(base)?;
    cache
        .entry(base.to_string())
        .or_insert_with(|| {
            let body = base_node.child_by_field_name("body")?;
            let m = extract_members(&body, source, sym);
            Some(std::rc::Rc::new(BaseMembers {
                owns_table: m.table_name.is_some(),
                columns: m.columns,
                relationships: m.relationships,
                bases: extract_base_names(base_node, source),
            }))
        })
        .clone()
}

/// Same-file ancestors of a class with direct bases `base_names`, in Python's C3 MRO order
/// (depth-first when the hierarchy has no consistent linearization). A table-owning base
/// (joined-table inheritance) hides its own ancestors.
fn same_file_order(
    base_names: &[String],
    local: &LocalClasses,
    source: &[u8],
    sym: &SymbolTable,
    cache: &mut InheritCache,
) -> Vec<String> {
    fn parents(
        name: &str,
        local: &LocalClasses,
        source: &[u8],
        sym: &SymbolTable,
        cache: &mut InheritCache,
    ) -> Vec<String> {
        match base_members(name, local, source, sym, cache) {
            Some(m) if !m.owns_table => m
                .bases
                .iter()
                .filter(|b| local.contains_key(*b))
                .cloned()
                .collect(),
            _ => Vec::new(),
        }
    }
    fn depth_first(
        names: &[String],
        local: &LocalClasses,
        source: &[u8],
        sym: &SymbolTable,
        cache: &mut InheritCache,
        out: &mut Vec<String>,
    ) {
        for n in names {
            if !local.contains_key(n) || out.contains(n) {
                continue;
            }
            out.push(n.clone());
            let next = parents(n, local, source, sym, cache);
            depth_first(&next, local, source, sym, cache, out);
        }
    }
    let start: Vec<String> = base_names
        .iter()
        .filter(|b| local.contains_key(*b))
        .cloned()
        .collect();
    let ordered = c3_order(&start, &mut |k: &String| {
        parents(k, local, source, sym, cache)
    });
    ordered.unwrap_or_else(|| {
        let mut out = Vec::new();
        depth_first(&start, local, source, sym, cache, &mut out);
        out
    })
}

/// The base names pass 2 links by (REQ-EXTRACT-07d/09): a base imported under an alias
/// (`from .mixins import IdMixin as IdM`) is replaced by its imported original name, so the
/// workspace lookup by class name finds it. Same-file classes, dotted paths, subscripts and
/// keyword arguments keep their spelling.
fn link_base_names(bases: &[String], local: &LocalClasses, sym: &SymbolTable) -> Vec<String> {
    bases
        .iter()
        .map(|b| {
            if local.contains_key(b) || sym.local_defs.contains(b) {
                return b.clone();
            }
            match sym.bindings.get(b) {
                Some(binding) => binding.name.clone(),
                None => b.clone(),
            }
        })
        .collect()
}

fn extract_base_names(class_node: &Node, source: &[u8]) -> Vec<String> {
    let Some(args) = class_node.child_by_field_name("superclasses") else {
        return vec![];
    };
    let mut c = args.walk();
    args.named_children(&mut c)
        .map(|n| node_text(n, source).to_string())
        .collect()
}

/// The value of a plain (non-interpolated) string literal node; `None` for f-strings,
/// implicit concatenations and every other node kind.
fn plain_string(node: &Node, source: &[u8]) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let mut c = node.walk();
    if node
        .named_children(&mut c)
        .any(|n| n.kind() == "interpolation")
    {
        return None;
    }
    Some(strip_string_quotes(node_text(*node, source)).to_string())
}

// ── __tablename__ and __table_args__ ─────────────────────────────────────────

/// A string literal, or a module-level `NAME = "literal"` constant of this file; anything else
/// (an expression, an imported constant) is an unknown table name.
fn resolve_tablename(rhs: &Node, source: &[u8], sym: &SymbolTable) -> Option<String> {
    match rhs.kind() {
        "string" => plain_string(rhs, source),
        "identifier" => sym.string_constants.get(node_text(*rhs, source)).cloned(),
        _ => None,
    }
}

/// The constraints of a `__table_args__` value and its `{"schema": "x"}` dict, if any.
fn parse_table_args(
    node: &Node,
    source: &[u8],
    sym: &SymbolTable,
) -> (Vec<TableArg>, Option<String>) {
    let mut args = Vec::new();
    let mut schema = None;
    collect_table_arg(node, source, sym, &mut args, &mut schema);
    (args, schema)
}

fn collect_table_arg(
    node: &Node,
    source: &[u8],
    sym: &SymbolTable,
    args: &mut Vec<TableArg>,
    schema: &mut Option<String>,
) {
    match node.kind() {
        "tuple" | "list" => {
            let mut c = node.walk();
            for item in node.named_children(&mut c) {
                collect_table_arg(&item, source, sym, args, schema);
            }
        }
        "parenthesized_expression" => {
            if let Some(inner) = node.named_child(0) {
                collect_table_arg(&inner, source, sym, args, schema);
            }
        }
        "call" => {
            if let Some(arg) = parse_constraint_call(node, source, sym) {
                args.push(arg);
            }
        }
        "dictionary" => {
            let mut c = node.walk();
            for pair in node.named_children(&mut c).filter(|n| n.kind() == "pair") {
                let key = pair
                    .child_by_field_name("key")
                    .and_then(|k| plain_string(&k, source));
                if key.as_deref() == Some("schema") {
                    if let Some(value) = pair
                        .child_by_field_name("value")
                        .and_then(|v| plain_string(&v, source))
                    {
                        *schema = Some(value);
                    }
                }
            }
        }
        _ => {}
    }
}

const CONSTRAINT_KINDS: &[&str] = &[
    "UniqueConstraint",
    "Index",
    "PrimaryKeyConstraint",
    "CheckConstraint",
    "ForeignKeyConstraint",
];

/// The bare constraint class a callee names: resolved through the symbol table (`sa.Index`,
/// `from sqlalchemy import Index as Ix`); an unresolved name falls back to its last segment.
fn constraint_kind(callee: &str, sym: &SymbolTable) -> Option<&'static str> {
    let name = match sym.resolve(callee) {
        Some(canonical) => {
            if !canonical.starts_with("sqlalchemy") {
                return None;
            }
            canonical.rsplit('.').next().unwrap_or("").to_string()
        }
        None if sym.is_unbound(callee) => callee.rsplit('.').next().unwrap_or(callee).to_string(),
        None => return None,
    };
    CONSTRAINT_KINDS.iter().copied().find(|k| *k == name)
}

/// Plain strings (with ranges) of a list/tuple literal.
fn string_list(node: &Node, source: &[u8]) -> Vec<(String, Range)> {
    if !matches!(node.kind(), "list" | "tuple") {
        return Vec::new();
    }
    let mut c = node.walk();
    let items: Vec<(String, Range)> = node
        .named_children(&mut c)
        .filter_map(|n| plain_string(&n, source).map(|s| (s, ts_range(n))))
        .collect();
    items
}

fn parse_constraint_call(call: &Node, source: &[u8], sym: &SymbolTable) -> Option<TableArg> {
    let func = call.child_by_field_name("function")?;
    let kind = constraint_kind(node_text(func, source), sym)?;
    let args_node = call.child_by_field_name("arguments")?;
    let mut t = TableArg {
        kind: kind.to_string(),
        columns: Vec::new(),
        column_ranges: Vec::new(),
        full_range: ts_range(*call),
        name: None,
        name_range: None,
        referred_columns: Vec::new(),
    };
    let mut positional = 0usize;
    let mut c = args_node.walk();
    for arg in args_node.named_children(&mut c) {
        if arg.kind() == "keyword_argument" {
            let key = arg
                .child_by_field_name("name")
                .map(|n| node_text(n, source))
                .unwrap_or("");
            let Some(val) = arg.child_by_field_name("value") else {
                continue;
            };
            match key {
                "name" => {
                    if let Some(n) = plain_string(&val, source) {
                        t.name = Some(n);
                        t.name_range = Some(ts_range(val));
                    }
                }
                "columns" if kind == "ForeignKeyConstraint" => {
                    for (col, range) in string_list(&val, source) {
                        t.columns.push(col);
                        t.column_ranges.push(range);
                    }
                }
                "refcolumns" if kind == "ForeignKeyConstraint" => {
                    t.referred_columns.extend(fk_refs(&val, source));
                }
                _ => {}
            }
            continue;
        }
        match kind {
            // `Index("name", "col", ...)`: the first positional string is the index name
            "Index" => {
                if let Some(s) = plain_string(&arg, source) {
                    if positional == 0 {
                        t.name = Some(s);
                        t.name_range = Some(ts_range(arg));
                    } else {
                        t.columns.push(s);
                        t.column_ranges.push(ts_range(arg));
                    }
                }
            }
            // `CheckConstraint("expr", name=...)`: the expression is not a column list
            "CheckConstraint" => {}
            "ForeignKeyConstraint" => match positional {
                0 => {
                    for (col, range) in string_list(&arg, source) {
                        t.columns.push(col);
                        t.column_ranges.push(range);
                    }
                }
                1 => {
                    t.referred_columns.extend(fk_refs(&arg, source));
                }
                _ => {}
            },
            _ => {
                if let Some(s) = plain_string(&arg, source) {
                    t.columns.push(s);
                    t.column_ranges.push(ts_range(arg));
                }
            }
        }
        positional += 1;
    }
    Some(t)
}

/// `"table.col"` strings / `Model.col` attributes of a `refcolumns` list or tuple literal.
fn fk_refs(node: &Node, source: &[u8]) -> Vec<ForeignKeyRef> {
    if !matches!(node.kind(), "list" | "tuple") {
        return Vec::new();
    }
    let mut c = node.walk();
    node.named_children(&mut c)
        .filter_map(|n| fk_ref(n, source))
        .collect()
}

// ── Relationship extraction ───────────────────────────────────────────────────

fn build_relationship(
    name: &str,
    name_range: Range,
    full_range: Range,
    annotation: Option<&str>,
    call: &Node,
    source: &[u8],
    sym: &SymbolTable,
) -> Option<Relationship> {
    let args_node = call.child_by_field_name("arguments")?;
    let rel = parse_relationship_args(&args_node, source, sym);
    let ann = annotation.map(|text| parse_relationship_annotation(text, sym));
    // Without an annotation (`x = relationship(...)`, `@declared_attr`) only an explicit
    // `uselist=True` says it is a collection.
    let is_list = match &ann {
        Some(a) => a.is_list,
        None => rel.uselist == Some(true),
    };
    let annotation_target = ann.and_then(|a| a.target);
    let target_model = rel
        .target
        .or_else(|| annotation_target.clone())
        .unwrap_or_default();

    Some(Relationship {
        name: name.to_string(),
        target_model,
        explicit_target: rel.explicit_target,
        annotation_target,
        back_populates: rel.back_populates,
        lazy: rel.lazy,
        uselist: rel.uselist,
        secondary: rel.secondary,
        cascade: rel.cascade,
        is_list,
        backref: rel.backref,
        remote_side: rel.remote_side,
        has_foreign_keys: rel.has_foreign_keys,
        string_fk_refs: rel.string_fk_refs,
        viewonly: rel.viewonly,
        name_range,
        full_range,
        target_range: rel.target_range,
        back_populates_range: rel.back_populates_range,
        cascade_range: rel.cascade_range,
        primaryjoin: rel.primaryjoin,
        secondaryjoin: rel.secondaryjoin,
        order_by: rel.order_by,
        string_kwargs: rel.string_kwargs,
        origin: None,
    })
}

/// What a relationship's annotation says: whether it is a collection, and the bare class
/// name of the related model (never annotation text such as `set["Post"]`).
struct RelAnnotation {
    is_list: bool,
    target: Option<String>,
}

/// Collection annotations whose element is the related model.
const COLLECTION_NAMES: &[&str] = &[
    "List",
    "list",
    "Set",
    "set",
    "FrozenSet",
    "frozenset",
    "Sequence",
    "MutableSequence",
    "Collection",
    "MutableSet",
    "AbstractSet",
    "Deque",
    "deque",
];
/// Keyed collection annotations (`collection_class=attribute_keyed_dict(...)`): the value is the model.
const KEYED_NAMES: &[&str] = &["dict", "Dict", "Mapping", "MutableMapping"];
/// Annotation names that are never a model.
const NON_MODEL_NAMES: &[&str] = &[
    "int", "str", "float", "bool", "bytes", "datetime", "Any", "None", "object", "Self",
];

fn parse_relationship_annotation(annotation: &str, sym: &SymbolTable) -> RelAnnotation {
    match mapped_family(annotation, sym) {
        // `WriteOnlyMapped[X]` / `DynamicMapped[X]` are collections of their element
        Some((true, inner)) => RelAnnotation {
            is_list: true,
            target: relationship_inner(inner, sym, 0).target,
        },
        Some((false, inner)) => relationship_inner(inner, sym, 0),
        None => relationship_inner(annotation, sym, 0),
    }
}

/// `"User"`, `User | None`, `Optional["User"]`, `Union["User", None]`, `list["Post"]`,
/// `Set[Post]`, `Sequence[Post]`, `dict[str, "Item"]`, `Annotated[...]`, whole-annotation quotes.
fn relationship_inner(s: &str, sym: &SymbolTable, depth: u8) -> RelAnnotation {
    let none = RelAnnotation {
        is_list: false,
        target: None,
    };
    if depth > 8 {
        return none;
    }
    let s = s.trim();
    let unquoted = strip_string_quotes(s);
    let single_quoted = unquoted.len() + 2 == s.len() && !unquoted.contains(['"', '\'']);
    if single_quoted {
        // A whole quoted annotation: `Mapped["User | None"]`, `Mapped["list[User]"]`.
        if unquoted.contains(['[', '|']) {
            return relationship_inner(unquoted, sym, depth + 1);
        }
        return RelAnnotation {
            is_list: false,
            target: class_name(unquoted, sym, true),
        };
    }
    if let Some(inner) = strip_generic_wrapper(s, &["Optional"], sym) {
        return relationship_inner(inner, sym, depth + 1);
    }
    if let Some(rest) = split_optional(s, sym) {
        return relationship_inner(&rest, sym, depth + 1);
    }
    if let Some(inner) = strip_generic_wrapper(s, COLLECTION_NAMES, sym) {
        return RelAnnotation {
            is_list: true,
            target: relationship_inner(inner, sym, depth + 1).target,
        };
    }
    if let Some(inner) = strip_generic_wrapper(s, KEYED_NAMES, sym) {
        let target = find_top_level_comma(inner)
            .and_then(|i| relationship_inner(&inner[i + 1..], sym, depth + 1).target);
        return RelAnnotation {
            is_list: true,
            target,
        };
    }
    if let Some(inner) = strip_annotated(s, sym) {
        return relationship_inner(inner, sym, depth + 1);
    }
    RelAnnotation {
        is_list: false,
        target: class_name(s, sym, true),
    }
}

/// The bare class name a type expression or forward-reference string names: the last
/// segment of a dotted path (`pkg.users.User` → `User`) and, with `via_bindings`, the
/// imported name behind a local alias (`User as SomeUser` → `User`). `None` for anything that
/// is not a plain name, and for builtin or `typing` names.
fn class_name(s: &str, sym: &SymbolTable, via_bindings: bool) -> Option<String> {
    let s = strip_string_quotes(s.trim());
    let plain = !s.is_empty()
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.');
    if !plain {
        return None;
    }
    let bound = sym
        .bindings
        .get(s)
        .filter(|_| via_bindings && !s.contains('.'));
    let last = match bound {
        Some(b) => {
            if TYPING_MODULES.contains(&b.module.as_str()) {
                return None;
            }
            b.name.as_str()
        }
        None => s.rsplit('.').next().unwrap_or(s),
    };
    (!NON_MODEL_NAMES.contains(&last)).then(|| last.to_string())
}

struct RelArgs {
    target: Option<String>,
    explicit_target: Option<String>,
    target_range: Option<Range>,
    back_populates: Option<String>,
    back_populates_range: Option<Range>,
    lazy: Option<String>,
    uselist: Option<bool>,
    secondary: Option<String>,
    cascade: Option<String>,
    cascade_range: Option<Range>,
    backref: Option<String>,
    remote_side: bool,
    has_foreign_keys: bool,
    string_fk_refs: Vec<StringFkRef>,
    viewonly: Option<bool>,
    primaryjoin: Option<String>,
    secondaryjoin: Option<String>,
    order_by: Option<String>,
    string_kwargs: Vec<StringKwarg>,
}

/// Relationship kwargs whose string values SQLAlchemy evaluates as Python expressions or table names.
const STRING_KWARGS: &[&str] = &[
    "secondary",
    "foreign_keys",
    "order_by",
    "remote_side",
    "primaryjoin",
    "secondaryjoin",
];

fn parse_relationship_args(args: &Node, source: &[u8], sym: &SymbolTable) -> RelArgs {
    let mut target: Option<String> = None;
    let mut target_range: Option<Range> = None;
    let mut back_populates: Option<String> = None;
    let mut back_populates_range: Option<Range> = None;
    let mut lazy: Option<String> = None;
    let mut uselist: Option<bool> = None;
    let mut secondary: Option<String> = None;
    let mut cascade: Option<String> = None;
    let mut cascade_range: Option<Range> = None;
    let mut backref: Option<String> = None;
    let mut remote_side = false;
    let mut has_foreign_keys = false;
    let mut string_fk_refs: Vec<StringFkRef> = vec![];
    let mut viewonly: Option<bool> = None;
    let mut primaryjoin: Option<String> = None;
    let mut secondaryjoin: Option<String> = None;
    let mut order_by: Option<String> = None;
    let mut string_kwargs: Vec<StringKwarg> = vec![];
    let mut positional = 0usize;

    let mut c = args.walk();
    for arg in args.named_children(&mut c) {
        match arg.kind() {
            "keyword_argument" => {
                let key = arg
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source))
                    .unwrap_or("");
                let val_node = arg.child_by_field_name("value");
                let val = val_node.map(|n| node_text(n, source)).unwrap_or("");
                if STRING_KWARGS.contains(&key) {
                    if let Some(sk) = val_node.and_then(|n| string_kwarg(key, &n, source)) {
                        string_kwargs.push(sk);
                    }
                }
                match key {
                    "back_populates" => {
                        back_populates = Some(strip_string_quotes(val).to_string());
                        back_populates_range = val_node.map(|n| ts_range(n));
                    }
                    "lazy" => lazy = Some(strip_string_quotes(val).to_string()),
                    "uselist" => uselist = Some(val == "True"),
                    "secondary" => secondary = Some(strip_string_quotes(val).to_string()),
                    "cascade" => {
                        cascade = Some(strip_string_quotes(val).to_string());
                        cascade_range = val_node.map(|n| ts_range(n));
                    }
                    "backref" => backref = Some(strip_string_quotes(val).to_string()),
                    "remote_side" => remote_side = true,
                    "primaryjoin" => primaryjoin = Some(val.to_string()),
                    "secondaryjoin" => secondaryjoin = Some(val.to_string()),
                    "order_by" => order_by = Some(val.to_string()),
                    "foreign_keys" => {
                        has_foreign_keys = true;
                        if let Some(vn) = val_node {
                            string_fk_refs = parse_string_fk_refs(vn, source);
                        }
                    }
                    "viewonly" => viewonly = Some(val == "True"),
                    _ => {}
                }
            }
            "string" if positional == 0 => {
                let t = strip_string_quotes(node_text(arg, source));
                target_range = Some(ts_range(arg));
                // A string names a class in the registry, not a Python binding
                target = Some(class_name(t, sym, false).unwrap_or_else(|| t.to_string()));
                positional += 1;
            }
            "identifier" | "attribute" | "lambda" if positional == 0 => {
                // `relationship(SomeUser)`, `relationship(models.User)`, `relationship(lambda: User)`
                let named = if arg.kind() == "lambda" {
                    arg.child_by_field_name("body")
                } else {
                    Some(arg)
                };
                let resolved = named.and_then(|n| match n.kind() {
                    "string" => {
                        let t = strip_string_quotes(node_text(n, source));
                        Some(class_name(t, sym, false).unwrap_or_else(|| t.to_string()))
                    }
                    "identifier" | "attribute" => {
                        let t = node_text(n, source);
                        Some(class_name(t, sym, true).unwrap_or_else(|| t.to_string()))
                    }
                    _ => None,
                });
                if resolved.is_some() {
                    target_range = Some(ts_range(arg));
                }
                target = resolved;
                positional += 1;
            }
            _ => {
                if arg.kind() != "keyword_argument" {
                    positional += 1;
                }
            }
        }
    }

    // `primaryjoin="... remote(...) ..."` also marks the remote side
    remote_side = remote_side
        || primaryjoin
            .as_deref()
            .is_some_and(|p| p.contains("remote("));

    let explicit_target = target.clone();
    RelArgs {
        target,
        explicit_target,
        target_range,
        back_populates,
        back_populates_range,
        lazy,
        uselist,
        secondary,
        cascade,
        cascade_range,
        backref,
        remote_side,
        has_foreign_keys,
        string_fk_refs,
        viewonly,
        primaryjoin,
        secondaryjoin,
        order_by,
        string_kwargs,
    }
}

/// A kwarg value that is one plain string literal: its content (no quotes), the content's
/// range, and — for the expression kwargs, not `secondary` (a table name) — its mentions.
/// f-strings, concatenations and non-strings give `None`.
fn string_kwarg(kwarg: &str, node: &Node, source: &[u8]) -> Option<StringKwarg> {
    plain_string(node, source)?;
    let mut c = node.walk();
    let start = node.children(&mut c).find(|n| n.kind() == "string_start")?;
    let mut c2 = node.walk();
    let end = node.children(&mut c2).find(|n| n.kind() == "string_end")?;
    let (from, to) = (start.end_byte(), end.start_byte());
    if to < from {
        return None;
    }
    let text = std::str::from_utf8(&source[from..to]).ok()?;
    let (sp, ep) = (start.end_position(), end.start_position());
    let mentions = if kwarg == "secondary" {
        Vec::new()
    } else {
        tokenize_mentions(text, (sp.row as u32, sp.column as u32))
    };
    Some(StringKwarg {
        kwarg: kwarg.to_string(),
        text: text.to_string(),
        content_range: Range {
            start_line: sp.row as u32,
            start_col: sp.column as u32,
            end_line: ep.row as u32,
            end_col: ep.column as u32,
        },
        mentions,
    })
}

/// Identifier chains of a string-evaluated expression, `origin` being the (line, byte column)
/// of `text`'s first byte. Never evaluates and never fails: quoted substrings and numbers are
/// skipped, operators, brackets and commas separate chains, and only a chain's first two
/// segments are kept (`Post.created_at.desc()` → `Post.created_at`). A chain that follows a
/// `.` (`func().attr`) has no head and is skipped. Which heads are models is decided later.
fn tokenize_mentions(text: &str, origin: (u32, u32)) -> Vec<Mention> {
    let b = text.as_bytes();
    let newlines: Vec<usize> = b
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == b'\n')
        .map(|(i, _)| i)
        .collect();
    let pos = |i: usize| -> (u32, u32) {
        let line = newlines.partition_point(|&n| n < i);
        if line == 0 {
            (origin.0, origin.1 + i as u32)
        } else {
            (origin.0 + line as u32, (i - newlines[line - 1] - 1) as u32)
        }
    };
    let range = |s: usize, e: usize| -> Range {
        let (start_line, start_col) = pos(s);
        let (end_line, end_col) = pos(e);
        Range {
            start_line,
            start_col,
            end_line,
            end_col,
        }
    };
    // Unicode identifiers (`Post.prénom`): letters and `_` start, letters/digits/`_` continue.
    let char_at = |i: usize| text.get(i..).and_then(|t| t.chars().next());
    let is_start = |c: char| c == '_' || c.is_alphabetic();
    let is_cont = |c: char| c == '_' || c.is_alphanumeric();
    let ident_end = |mut i: usize| {
        while let Some(c) = char_at(i) {
            if !is_cont(c) {
                break;
            }
            i += c.len_utf8();
        }
        i
    };

    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let Some(c) = char_at(i) else {
            i += 1;
            continue;
        };
        if c == '"' || c == '\'' {
            // Skip the string, honouring backslash escapes.
            i += 1;
            while i < b.len() && b[i] != c as u8 {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
            continue;
        }
        if c.is_ascii_digit() {
            while let Some(d) = char_at(i) {
                if !(is_cont(d) || d == '.') {
                    break;
                }
                i += d.len_utf8();
            }
            continue;
        }
        if !is_start(c) {
            i += c.len_utf8();
            continue;
        }
        let head = i;
        let after_dot = head > 0 && b[head - 1] == b'.';
        i = ident_end(i);
        let head_end = i;
        let mut attr: Option<(usize, usize)> = None;
        while i + 1 < b.len() && b[i] == b'.' && char_at(i + 1).is_some_and(is_start) {
            let s = i + 1;
            i = ident_end(s);
            if attr.is_none() {
                attr = Some((s, i));
            }
        }
        if after_dot {
            continue;
        }
        out.push(Mention {
            model: text[head..head_end].to_string(),
            model_range: range(head, head_end),
            attr: attr.map(|(s, e)| text[s..e].to_string()),
            attr_range: attr.map(|(s, e)| range(s, e)),
        });
    }
    out
}

/// Parse `Model.column` refs from a string-form `foreign_keys` value like `"[CreditCheck.id]"`.
fn parse_string_fk_refs(val_node: Node, source: &[u8]) -> Vec<StringFkRef> {
    if val_node.kind() != "string" {
        return vec![];
    }
    let raw = node_text(val_node, source);
    let quote_len: usize = if raw.starts_with("\"\"\"") || raw.starts_with("'''") {
        3
    } else {
        1
    };
    if raw.len() < quote_len * 2 {
        return vec![];
    }
    let content = &raw[quote_len..raw.len() - quote_len];
    let base_line = val_node.start_position().row as u32;
    let base_col = val_node.start_position().column as u32 + quote_len as u32;

    let mut refs = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphanumeric() && bytes[i] != b'_' {
            i += 1;
            continue;
        }
        let model_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let dot_pos = i;
        if dot_pos >= bytes.len() || bytes[dot_pos] != b'.' {
            continue;
        }
        i = dot_pos + 1;
        let col_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if col_start == i {
            continue;
        }
        refs.push(StringFkRef {
            model: content[model_start..dot_pos].to_string(),
            column: content[col_start..i].to_string(),
            model_range: Range {
                start_line: base_line,
                start_col: base_col + model_start as u32,
                end_line: base_line,
                end_col: base_col + dot_pos as u32,
            },
            column_range: Range {
                start_line: base_line,
                start_col: base_col + col_start as u32,
                end_line: base_line,
                end_col: base_col + i as u32,
            },
        });
    }
    refs
}

// ── Column extraction ─────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallKind {
    MappedColumn,
    Column,
    ColumnProperty,
    Relationship,
}

/// Classifies a callee by what it is bound to: any `sqlalchemy…` path counts by its last
/// segment, since SQLAlchemy re-exports these from several modules (`sqlalchemy.orm`,
/// `sqlalchemy.schema`, `sqlalchemy.testing.schema`, ...). An unresolved bare
/// `mapped_column` / `relationship` is accepted as written; an unresolved bare `Column` only
/// when `lenient` (the attribute is already known to be a column by its `Mapped[...]`
/// annotation).
fn call_kind(func: &str, sym: &SymbolTable, lenient: bool) -> Option<CallKind> {
    match sym.resolve(func).as_deref() {
        Some(path) if path.starts_with("sqlalchemy") => {
            match path.rsplit('.').next().unwrap_or(path) {
                "mapped_column" => Some(CallKind::MappedColumn),
                "Column" => Some(CallKind::Column),
                "column_property" => Some(CallKind::ColumnProperty),
                "relationship" | "relation" => Some(CallKind::Relationship),
                _ => None,
            }
        }
        Some(_) => None,
        None if sym.local_defs.contains(func) => None,
        None => match func {
            "mapped_column" => Some(CallKind::MappedColumn),
            "relationship" => Some(CallKind::Relationship),
            "Column" if lenient => Some(CallKind::Column),
            _ => None,
        },
    }
}

/// Classifies one class-body attribute (or `@declared_attr` return) as a relationship or a
/// column and records it. Only a `Mapped[...]`-family annotation, or a value that is a
/// `mapped_column`/`Column`/`column_property`/`relationship` call, declares anything; plain
/// annotations (`x: int`) do not.
#[allow(clippy::too_many_arguments)]
fn insert_member(
    name: &str,
    name_range: Range,
    full_range: Range,
    annotation: Option<Node>,
    value: Option<Node>,
    source: &[u8],
    sym: &SymbolTable,
    m: &mut Members,
) {
    if let Some(call) = value.filter(|v| v.kind() == "call") {
        let func = call
            .child_by_field_name("function")
            .map(|f| node_text(f, source))
            .unwrap_or("");
        if call_kind(func, sym, true) == Some(CallKind::Relationship) {
            let ann = annotation.map(|a| node_text(a, source));
            if let Some(rel) =
                build_relationship(name, name_range, full_range, ann, &call, source, sym)
            {
                m.relationships.insert(rel.name.clone(), rel);
            }
            return;
        }
    }
    if let Some(col) = build_column(name, name_range, full_range, annotation, value, source, sym) {
        insert_column(m, col);
    }
}

/// The text of a `# comment` that trails the statement on its own line, the column's doc when
/// no `doc=` is given (REQ-HOV-02). Tool pragmas (`noqa`, `type:`) are not documentation.
fn trailing_comment_doc(stmt: &Node, source: &[u8]) -> Option<String> {
    let next = stmt.next_sibling().filter(|n| n.kind() == "comment")?;
    if next.start_position().row != stmt.end_position().row {
        return None;
    }
    let text = node_text(next, source).trim_start_matches('#').trim();
    let lower = text.to_ascii_lowercase();
    if text.is_empty() || lower.starts_with("noqa") || lower.starts_with("type:") {
        return None;
    }
    Some(text.to_string())
}

/// An alias-supplied `ForeignKeyRef` carries the range of the alias definition (maybe in
/// another file); findings on the column that uses it point at the column's name instead.
fn at_range(mut fk: ForeignKeyRef, range: Range) -> ForeignKeyRef {
    fk.range = range;
    fk.halves = None;
    fk
}

fn build_column(
    name: &str,
    name_range: Range,
    full_range: Range,
    annotation: Option<Node>,
    value: Option<Node>,
    source: &[u8],
    sym: &SymbolTable,
) -> Option<Column> {
    if name.starts_with("__") {
        return None;
    }
    let ann_text = annotation.map(|a| node_text(a, source));
    let mapped_inner = ann_text.and_then(|t| mapped_family(t, sym)).map(|(_, i)| i);
    let annotated = mapped_inner.is_some();

    let call = value.filter(|v| v.kind() == "call");
    let kind = call
        .and_then(|c| c.child_by_field_name("function"))
        .and_then(|f| call_kind(node_text(f, source), sym, annotated));
    let column_call = matches!(
        kind,
        Some(CallKind::MappedColumn | CallKind::Column | CallKind::ColumnProperty)
    );
    if !annotated && !column_call {
        return None;
    }
    // The `Annotated[...]` alias the annotation names, through `Optional[...]` / `| None`
    let alias_key = ann_text.map(|t| annotation_type_key(mapped_inner.unwrap_or(t), sym));
    let alias = alias_key.and_then(|k| sym.aliases.get(k));
    let mut mapped_type = match ann_text {
        Some(t) => parse_mapped_type(t, sym),
        None => MappedType::Unknown("Column".to_string()),
    };
    if let Some(a) = alias.filter(|a| !matches!(a.mapped_type, MappedType::Unknown(_))) {
        mapped_type = with_alias_type(mapped_type, &a.mapped_type);
    }

    let mut parsed = match (call, kind) {
        (Some(c), Some(CallKind::MappedColumn | CallKind::Column)) => {
            let mut p = c
                .child_by_field_name("arguments")
                .map(|a| parse_column_call(&a, source, sym))
                .unwrap_or_default();
            // SQLAlchemy merges `Mapped[Alias] = mapped_column(...)` with the alias's own
            // `mapped_column(...)`; the RHS wins where it sets a value.
            if let Some(a) = alias {
                p.args = p.args.over(&a.args);
                if p.foreign_key.is_none() {
                    p.foreign_key = a.foreign_key.clone().map(|f| at_range(f, name_range));
                }
            }
            p
        }
        (Some(_), _) => ColumnCall::default(),
        _ => {
            // No RHS or non-call RHS: look for mapped_column metadata in the annotation itself
            // (`id: Mapped[Annotated[T, mapped_column(...)]]` inline) or fall back to the
            // type-alias table (`id: Mapped[UUIDPk]`, `UUIDPk = Annotated[T, mapped_column(...)]`).
            match annotation.and_then(|a| find_mapped_column_call_in_subtree(a, source, sym)) {
                Some(mc_args) => parse_column_call(&mc_args, source, sym),
                None => {
                    let mut args = alias.map(|a| a.args.clone()).unwrap_or_default();
                    args.unresolved_alias = alias.is_none()
                        && is_imported_alias_candidate(alias_key.unwrap_or(""), sym);
                    ColumnCall {
                        args,
                        foreign_key: alias
                            .and_then(|a| a.foreign_key.clone())
                            .map(|f| at_range(f, name_range)),
                        ..ColumnCall::default()
                    }
                }
            }
        }
    };

    let optional = annotated.then_some(matches!(mapped_type, MappedType::Optional(_)));
    resolve_nullable(&mut parsed.args, optional);

    // `type_annotation_map`: an annotated column with no explicit SQL type gets the one its
    // Python type maps to.
    if parsed.sql_type.is_none() && annotated {
        if let Some(inner) = mapped_inner {
            parsed.sql_type = sym
                .type_annotation_map
                .get(annotation_type_key(inner, sym))
                .cloned();
        }
    }

    Some(Column {
        name: name.to_string(),
        key: parsed.key.filter(|k| k != name),
        table_key: parsed.table_key,
        mapped_type,
        args: parsed.args,
        foreign_key: parsed.foreign_key,
        doc: parsed.doc,
        name_range,
        full_range,
        sql_type: parsed.sql_type,
        comment: parsed.comment,
        annotated,
        origin: None,
    })
}

/// Nullability: an explicit `nullable=` always wins; otherwise a primary key is not nullable;
/// otherwise an annotated column is nullable exactly when its annotation is Optional (any
/// type), and an unannotated column keeps SQLAlchemy's default (nullable). `explicit_nullable_*`
/// keep meaning "written in source". A bare alias we cannot see keeps the default.
fn resolve_nullable(args: &mut ColumnArgs, annotation_optional: Option<bool>) {
    args.nullable = if args.explicit_nullable_true {
        true
    } else if args.explicit_nullable_false || args.primary_key {
        false
    } else if args.unresolved_alias {
        args.nullable
    } else {
        annotation_optional.unwrap_or(true)
    };
}

/// The Python type `type_annotation_map` is keyed by: the annotation without `Optional[...]`,
/// `| None`, `Annotated[...]` or quotes.
fn annotation_type_key<'a>(annotation: &'a str, sym: &SymbolTable) -> &'a str {
    let mut s = annotation.trim();
    loop {
        if let Some(inner) = strip_generic_wrapper(s, &["Optional"], sym) {
            s = inner.trim();
            continue;
        }
        if let Some(inner) = strip_annotated(s, sym) {
            s = inner.trim();
            continue;
        }
        let parts = split_top_level(s, '|');
        if parts.len() == 2 && parts.iter().any(|p| p.trim() == "None") {
            if let Some(&other) = parts.iter().find(|p| p.trim() != "None") {
                s = other.trim();
                continue;
            }
        }
        if let Some(inner) = strip_generic_wrapper(s, &["Union"], sym) {
            let parts = split_top_level(inner, ',');
            if parts.len() == 2 && parts.iter().any(|p| p.trim() == "None") {
                if let Some(&other) = parts.iter().find(|p| p.trim() != "None") {
                    s = other.trim();
                    continue;
                }
            }
        }
        break;
    }
    strip_string_quotes(s)
}

/// Replaces the unresolved alias name in an annotation's type (`Unknown("IntPk")`, possibly
/// under `Optional`) with the alias's own base type.
fn with_alias_type(annotated: MappedType, alias: &MappedType) -> MappedType {
    match annotated {
        MappedType::Unknown(_) => alias.clone(),
        MappedType::Optional(inner) => match with_alias_type(*inner, alias) {
            optional @ MappedType::Optional(_) => optional,
            other => MappedType::Optional(Box::new(other)),
        },
        other => other,
    }
}

/// Stdlib modules whose imported names are plain column types, never `Annotated` aliases.
const STDLIB_TYPE_MODULES: &[&str] = &[
    "typing",
    "typing_extensions",
    "datetime",
    "decimal",
    "uuid",
    "enum",
    "pathlib",
    "ipaddress",
];

/// True if the leading identifier of `annotation` was imported from a module that might define
/// an `Annotated[..., mapped_column(...)]` alias we cannot see.
fn is_imported_alias_candidate(annotation: &str, sym: &SymbolTable) -> bool {
    let ident: String = annotation
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    sym.bindings.get(&ident).is_some_and(|b| {
        !STDLIB_TYPE_MODULES.contains(&b.module.as_str()) && !b.module.starts_with("sqlalchemy")
    })
}

/// What one `mapped_column(...)` / `Column(...)` call states.
#[derive(Default)]
struct ColumnCall {
    args: ColumnArgs,
    foreign_key: Option<ForeignKeyRef>,
    /// The database column name: first positional string, or `name=`.
    key: Option<String>,
    /// SQLAlchemy `Column.key` (the `key=` keyword).
    table_key: Option<String>,
    doc: Option<String>,
    comment: Option<String>,
    sql_type: Option<MappedType>,
}

fn parse_column_call(args: &Node, source: &[u8], sym: &SymbolTable) -> ColumnCall {
    let mut cc = ColumnCall::default();
    let mut keyword_name: Option<String> = None;
    let mut positional = 0usize;

    let mut c = args.walk();
    for arg in args.named_children(&mut c) {
        match arg.kind() {
            "keyword_argument" => {
                let key = arg
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source))
                    .unwrap_or("");
                let val_node = arg.child_by_field_name("value");
                let val = val_node.map(|n| node_text(n, source)).unwrap_or("");
                match key {
                    "primary_key" => cc.args.primary_key = val == "True",
                    "nullable" => {
                        cc.args.nullable = val == "True";
                        match val {
                            "False" => cc.args.explicit_nullable_false = true,
                            "True" => cc.args.explicit_nullable_true = true,
                            _ => {}
                        }
                    }
                    "unique" => cc.args.unique = val == "True",
                    "index" => cc.args.index = val == "True",
                    "default" => cc.args.default = Some(val.to_string()),
                    "server_default" => cc.args.server_default = Some(val.to_string()),
                    "name" => keyword_name = val_node.and_then(|n| plain_string(&n, source)),
                    "key" => cc.table_key = val_node.and_then(|n| plain_string(&n, source)),
                    "doc" => cc.doc = val_node.and_then(|n| plain_string(&n, source)),
                    "comment" => cc.comment = val_node.and_then(|n| plain_string(&n, source)),
                    "type_" if cc.sql_type.is_none() => {
                        cc.sql_type = val_node.and_then(|n| resolve_sql_type(&n, source, sym));
                    }
                    _ => {}
                }
            }
            "call" => {
                let func_name = arg
                    .child_by_field_name("function")
                    .map(|n| node_text(n, source))
                    .unwrap_or("");
                if sym.is_sa_or_unbound(func_name, "ForeignKey") {
                    if let Some(fkr) = parse_foreign_key(&arg, source) {
                        cc.foreign_key = Some(fkr);
                    }
                } else if cc.sql_type.is_none() {
                    cc.sql_type = resolve_sql_type(&arg, source, sym);
                }
                positional += 1;
            }
            "string" => {
                if positional == 0 {
                    cc.key = plain_string(&arg, source);
                }
                positional += 1;
            }
            "identifier" | "attribute" => {
                if cc.sql_type.is_none() {
                    cc.sql_type = resolve_sql_type(&arg, source, sym);
                }
                positional += 1;
            }
            _ => positional += 1,
        }
    }
    if keyword_name.is_some() {
        cc.key = keyword_name;
    }
    cc
}

/// Names under `sqlalchemy` that are capitalised but not column types.
const NON_TYPE_NAMES: &[&str] = &[
    "ForeignKey",
    "ForeignKeyConstraint",
    "Identity",
    "Sequence",
    "Computed",
    "FetchedValue",
    "DefaultClause",
    "Index",
    "UniqueConstraint",
    "CheckConstraint",
    "PrimaryKeyConstraint",
    "Column",
    "Table",
    "MetaData",
    "Mapped",
    "TypeDecorator",
];

fn call_arg_texts(call: &Node, source: &[u8]) -> Vec<String> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut c = args.walk();
    let texts: Vec<String> = args
        .named_children(&mut c)
        .map(|n| node_text(n, source).trim().to_string())
        .collect();
    texts
}

/// A SQLAlchemy column type written as `DateTime(timezone=True)`, `sa.String(255)` or bare
/// `Text`, resolved by binding to its canonical class name. `args` are the argument source
/// texts. A callable not bound to SQLAlchemy is `None`.
fn resolve_sql_type(node: &Node, source: &[u8], sym: &SymbolTable) -> Option<MappedType> {
    let callee = if node.kind() == "call" {
        node.child_by_field_name("function")?
    } else {
        *node
    };
    if !matches!(callee.kind(), "identifier" | "attribute") {
        return None;
    }
    let canonical = sym.resolve(node_text(callee, source))?;
    if !canonical.starts_with("sqlalchemy") {
        return None;
    }
    let name = canonical.rsplit('.').next()?;
    if !name.starts_with(|c: char| c.is_ascii_uppercase()) || NON_TYPE_NAMES.contains(&name) {
        return None;
    }
    let args = if node.kind() == "call" {
        call_arg_texts(node, source)
    } else {
        Vec::new()
    };
    Some(MappedType::SqlType {
        name: name.to_string(),
        args,
    })
}

/// `ForeignKey("table.col")` or the attribute form `ForeignKey(User.id)`. An interpolated
/// string names no column statically.
fn parse_foreign_key(fk_call: &Node, source: &[u8]) -> Option<ForeignKeyRef> {
    let args = fk_call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let first = args.named_children(&mut c).next()?;
    fk_ref(first, source)
}

/// A `"table.col"` string or `Model.col` attribute node as a reference.
pub(crate) fn fk_ref(node: Node, source: &[u8]) -> Option<ForeignKeyRef> {
    let raw_text = match node.kind() {
        "string" => plain_string(&node, source)?,
        "attribute" => node_text(node, source).to_string(),
        _ => return None,
    };
    let dot = raw_text.rfind('.')?;
    Some(ForeignKeyRef {
        table: raw_text[..dot].to_string(),
        column: raw_text[dot + 1..].to_string(),
        halves: dotted_halves(node, source, &raw_text),
        range: ts_range(node),
        attribute: node.kind() == "attribute",
        raw_text,
    })
}

// ── Type annotation parsing ───────────────────────────────────────────────────

pub fn parse_mapped_type(annotation: &str, sym: &SymbolTable) -> MappedType {
    match mapped_family(annotation, sym) {
        // `WriteOnlyMapped[...]` / `DynamicMapped[...]` are collections of their element
        Some((true, inner)) => MappedType::List(strip_string_quotes(inner.trim()).to_string()),
        Some((false, inner)) => parse_inner_type(inner.trim(), sym),
        None => parse_inner_type(annotation.trim(), sym),
    }
}

/// `Mapped[X]` / `WriteOnlyMapped[X]` / `DynamicMapped[X]` (also qualified or aliased) →
/// (is_collection, `X`), decided by what the head is bound to. An unbound head (star import,
/// no import in this file) is read by its spelling. A missing closing bracket (mid-keystroke)
/// is tolerated.
fn mapped_family<'a>(annotation: &'a str, sym: &SymbolTable) -> Option<(bool, &'a str)> {
    let s = annotation.trim();
    let open = s.find('[')?;
    let head = s[..open].trim();
    let collection = match sym.resolve(head) {
        Some(canonical) => match &*canonical {
            "sqlalchemy.orm.Mapped" | "sqlalchemy.Mapped" | "sqlalchemy.orm.base.Mapped" => false,
            "sqlalchemy.orm.WriteOnlyMapped"
            | "sqlalchemy.orm.DynamicMapped"
            | "sqlalchemy.orm.writeonly.WriteOnlyMapped"
            | "sqlalchemy.orm.dynamic.DynamicMapped" => true,
            _ => return None,
        },
        None => {
            if !sym.is_unbound(head) {
                return None;
            }
            match head.rsplit('.').next().unwrap_or(head) {
                "Mapped" => false,
                "WriteOnlyMapped" | "DynamicMapped" => true,
                _ => return None,
            }
        }
    };
    let rest = &s[open + 1..];
    Some((collection, rest.strip_suffix(']').unwrap_or(rest)))
}

pub fn parse_inner_type(type_str: &str, sym: &SymbolTable) -> MappedType {
    let s = type_str.trim();

    if let Some(inner) = strip_generic_wrapper(s, &["Optional"], sym) {
        return MappedType::Optional(Box::new(parse_inner_type(inner, sym)));
    }
    if let Some(inner) = split_optional(s, sym) {
        return MappedType::Optional(Box::new(parse_inner_type(&inner, sym)));
    }
    if let Some(inner) = strip_generic_wrapper(s, &["List", "list"], sym) {
        let model = strip_string_quotes(inner.trim());
        return MappedType::List(model.to_string());
    }
    if let Some(inner) = strip_annotated(s, sym) {
        return parse_inner_type(inner, sym);
    }
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        let inner = strip_string_quotes(s);
        // A whole quoted annotation: `Mapped["User | None"]`, `Mapped["list[User]"]`.
        if inner.contains(['[', '|']) {
            return parse_inner_type(inner, sym);
        }
        return MappedType::ForwardRef(inner.to_string());
    }
    match s {
        "int" => MappedType::Int,
        "str" => MappedType::Str,
        "float" => MappedType::Float,
        "bool" => MappedType::Bool,
        "datetime" | "datetime.datetime" => MappedType::DateTime,
        _ => {
            if let Some((type_name, args_text)) = split_call(s) {
                match sa_callable_name(type_name, sym) {
                    Some(name) => MappedType::SqlType {
                        name,
                        args: split_top_level(args_text, ',')
                            .into_iter()
                            .map(str::trim)
                            .filter(|a| !a.is_empty())
                            .map(str::to_string)
                            .collect(),
                    },
                    None => MappedType::Unknown(s.to_string()),
                }
            } else if let Some(name) = sa_type_name(s, sym) {
                MappedType::SqlType { name, args: vec![] }
            } else {
                MappedType::Unknown(s.to_string())
            }
        }
    }
}

/// A SQLAlchemy column type class (`String`, `sa.Integer`) by binding. A name bound to
/// anything else (`from mypkg import Thing as String`, `uuid.UUID`) is not one; an unbound
/// bare name is read by its spelling.
fn sa_type_name(name: &str, sym: &SymbolTable) -> Option<String> {
    match sym.resolve(name) {
        Some(canonical) => {
            let base = canonical.rsplit('.').next()?;
            (canonical.starts_with("sqlalchemy") && SA_TYPE_NAMES.contains(&base))
                .then(|| base.to_string())
        }
        None => (sym.is_unbound(name) && SA_TYPE_NAMES.contains(&name)).then(|| name.to_string()),
    }
}

/// The type name of a `Name(args)` annotation: the class name when bound to SQLAlchemy, the
/// written name when unbound, `None` when bound elsewhere.
fn sa_callable_name(name: &str, sym: &SymbolTable) -> Option<String> {
    match sym.resolve(name) {
        Some(canonical) => canonical
            .starts_with("sqlalchemy")
            .then(|| canonical.rsplit('.').next().unwrap_or(name).to_string()),
        None => sym.is_unbound(name).then(|| name.to_string()),
    }
}

const SA_TYPE_NAMES: &[&str] = &[
    "String",
    "Integer",
    "Float",
    "Boolean",
    "DateTime",
    "Text",
    "BigInteger",
    "SmallInteger",
    "Numeric",
    "Date",
    "Time",
    "LargeBinary",
    "JSON",
    "ARRAY",
    "UUID",
    "Interval",
];

/// `Name[inner]` → `inner` when `Name` (or a qualified `typing.Name`) is one of `names`.
/// Modules whose generic names (`Optional`, `List`, `Sequence`, `list`, ...) annotations use.
const TYPING_MODULES: &[&str] = &[
    "typing",
    "typing_extensions",
    "collections",
    "collections.abc",
    "builtins",
];

/// True when `head` names one of `names`: bound to a typing/collections module, or — when it
/// has no binding in this file — spelled so (`list`, `typing.List` without an import).
fn generic_name_matches(head: &str, names: &[&str], sym: &SymbolTable) -> bool {
    match sym.resolve(head) {
        Some(canonical) => canonical.rsplit_once('.').is_some_and(|(module, last)| {
            TYPING_MODULES.contains(&module) && names.contains(&last)
        }),
        None => sym.is_unbound(head) && names.contains(&head.rsplit('.').next().unwrap_or(head)),
    }
}

/// `Name[inner]` → `inner` when `Name` (bare, aliased or qualified) is one of `names`.
fn strip_generic_wrapper<'a>(s: &'a str, names: &[&str], sym: &SymbolTable) -> Option<&'a str> {
    let open = s.find('[')?;
    if !generic_name_matches(s[..open].trim(), names, sym) {
        return None;
    }
    // `List[A] | List[B]` is a union, not one list: the brackets must close at the end
    let inner = s[open + 1..].strip_suffix(']')?;
    brackets_balanced(inner).then_some(inner)
}

fn brackets_balanced(s: &str) -> bool {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in s.chars() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            _ => {}
        }
    }
    depth == 0 && quote.is_none()
}

/// Splits at `sep` characters outside brackets and string literals.
fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0;
    for (i, ch) in s.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                parts.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// `Name(args)` → (`Name`, `args`) when `Name` is a plain dotted identifier and the closing
/// parenthesis ends the text; anything else (`Literal[":("]`) is not a call.
fn split_call(s: &str) -> Option<(&str, &str)> {
    let paren = s.find('(')?;
    let args = s[paren + 1..].strip_suffix(')')?;
    let name = s[..paren].trim();
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.');
    plain.then_some((name, args))
}

/// The non-`None` part of a top-level `X | None`, `None | X`, `X|None` or `Union[X, None]`.
fn split_optional<'a>(s: &'a str, sym: &SymbolTable) -> Option<Cow<'a, str>> {
    let parts = match strip_generic_wrapper(s, &["Union"], sym) {
        Some(inner) => split_top_level(inner, ','),
        None => split_top_level(s, '|'),
    };
    if parts.len() < 2 || !parts.iter().any(|p| p.trim() == "None") {
        return None;
    }
    let rest: Vec<&str> = parts
        .into_iter()
        .map(str::trim)
        .filter(|p| *p != "None")
        .collect();
    match rest.as_slice() {
        [] => None,
        [one] => Some(Cow::Borrowed(*one)),
        _ => Some(Cow::Owned(rest.join(" | "))),
    }
}

fn strip_annotated<'a>(s: &'a str, sym: &SymbolTable) -> Option<&'a str> {
    let open = s.find('[')?;
    let base = s[..open].trim();
    if !is_annotated_name(base, sym) || !s.ends_with(']') {
        return None;
    }
    let inner = &s[open + 1..s.len() - 1];
    Some(
        find_top_level_comma(inner)
            .map(|i| inner[..i].trim())
            .unwrap_or(inner.trim()),
    )
}

fn find_top_level_comma(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        parser.parse(source, None).expect("parse")
    }

    fn sym() -> SymbolTable {
        SymbolTable::default()
    }

    fn extract(source: &str, tree: &Tree) -> Vec<Model> {
        extract_classes(source, tree, &DashMap::new()).0
    }

    // ── Symbol table ──────────────────────────────────────────────────────────

    #[test]
    fn symbol_table_bare_import() {
        let src = "import sqlalchemy\n";
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        assert_eq!(st.module_path("sqlalchemy"), Some("sqlalchemy"));
    }

    #[test]
    fn symbol_table_aliased_module() {
        let src = "import sqlalchemy as sa\n";
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        assert_eq!(st.module_path("sa"), Some("sqlalchemy"));
    }

    #[test]
    fn symbol_table_from_import() {
        let src = "from sqlalchemy.orm import relationship, Mapped\n";
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        assert!(st.is_relationship("relationship"));
        assert!(st.is_mapped("Mapped"));
    }

    #[test]
    fn symbol_table_aliased_from_import() {
        let src = "from sqlalchemy.orm import relationship as rel\n";
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        assert!(st.is_relationship("rel"));
        assert!(
            !st.is_relationship("relationship"),
            "unimported name must not match"
        );
    }

    #[test]
    fn symbol_table_module_attr_resolve() {
        let src = "import sqlalchemy as sa\n";
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        assert_eq!(
            st.resolve("sa.String").as_deref(),
            Some("sqlalchemy.String")
        );
    }

    #[test]
    fn symbol_table_type_checking_block() {
        let src = "from __future__ import annotations\nif TYPE_CHECKING:\n    from .users import User as SomeUser\n";
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        assert_eq!(st.resolve("SomeUser").as_deref(), Some(".users.User"));
    }

    // ── Type annotation parsing ───────────────────────────────────────────────

    #[test]
    fn parse_mapped_int() {
        assert!(matches!(
            parse_mapped_type("Mapped[int]", &sym()),
            MappedType::Int
        ));
    }

    #[test]
    fn parse_mapped_optional_str() {
        assert!(matches!(
            parse_mapped_type("Mapped[Optional[str]]", &sym()),
            MappedType::Optional(inner) if matches!(*inner, MappedType::Str)
        ));
    }

    #[test]
    fn parse_mapped_union_none() {
        assert!(matches!(
            parse_mapped_type("Mapped[str | None]", &sym()),
            MappedType::Optional(inner) if matches!(*inner, MappedType::Str)
        ));
    }

    #[test]
    fn parse_mapped_list() {
        let mt = parse_mapped_type("Mapped[List[Post]]", &sym());
        assert!(matches!(mt, MappedType::List(ref n) if n == "Post"));
    }

    #[test]
    fn parse_mapped_forward_ref() {
        let mt = parse_mapped_type("Mapped[\"User\"]", &sym());
        assert!(matches!(mt, MappedType::ForwardRef(ref n) if n == "User"));
    }

    #[test]
    fn parse_mapped_sql_type() {
        let mt = parse_mapped_type("Mapped[String(120)]", &sym());
        assert!(matches!(mt, MappedType::SqlType { ref name, .. } if name == "String"));
    }

    #[test]
    fn annotated_unwrap() {
        let src = "from typing import Annotated\n";
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        let mt = parse_mapped_type(
            "Mapped[Annotated[int, mapped_column(primary_key=True)]]",
            &st,
        );
        assert!(matches!(mt, MappedType::Int));
    }

    // ── Model extraction ──────────────────────────────────────────────────────

    const SIMPLE_MODEL: &str = r#"
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
from sqlalchemy import Integer, String

class Base(DeclarativeBase):
    pass

class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    name: Mapped[str] = mapped_column(String(120))
"#;

    #[test]
    fn extract_simple_model() {
        let tree = parse(SIMPLE_MODEL);
        let models = extract(SIMPLE_MODEL, &tree);
        assert_eq!(models.len(), 1);
        let m = &models[0];
        assert_eq!(m.name, "User");
        assert_eq!(m.table_name.as_deref(), Some("users"));
        assert!(m.columns.contains_key("id"));
        assert!(m.columns.contains_key("name"));
    }

    #[test]
    fn extract_base_not_a_model() {
        let tree = parse(SIMPLE_MODEL);
        let models = extract(SIMPLE_MODEL, &tree);
        assert!(!models.iter().any(|m| m.name == "Base"));
    }

    #[test]
    fn column_primary_key_flag() {
        let tree = parse(SIMPLE_MODEL);
        let models = extract(SIMPLE_MODEL, &tree);
        let col = &models[0].columns["id"];
        assert!(col.args.primary_key);
    }

    #[test]
    fn column_nullability_inferred() {
        let src = r#"
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
from sqlalchemy import Integer, String
class Base(DeclarativeBase): pass
class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    title: Mapped[str] = mapped_column(String)
    body: Mapped[Optional[str]] = mapped_column(String)
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        let m = &models[0];
        assert!(!m.columns["id"].args.nullable, "int is non-nullable");
        assert!(!m.columns["title"].args.nullable, "str is non-nullable");
        assert!(m.columns["body"].args.nullable, "Optional[str] is nullable");
    }

    #[test]
    fn relationship_extracted() {
        let src = r#"
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship
from typing import List
class Base(DeclarativeBase): pass
class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
    posts: Mapped[List["Post"]] = relationship("Post", back_populates="author")
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        let rel = models[0]
            .relationships
            .get("posts")
            .expect("posts relationship");
        assert_eq!(rel.target_model, "Post");
        assert_eq!(rel.back_populates.as_deref(), Some("author"));
        assert!(rel.is_list);
    }

    #[test]
    fn foreign_key_extracted() {
        let src = r#"
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
from sqlalchemy import Integer, ForeignKey
class Base(DeclarativeBase): pass
class Post(Base):
    __tablename__ = "posts"
    author_id: Mapped[int] = mapped_column(Integer, ForeignKey("users.id"))
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        let col = &models[0].columns["author_id"];
        let fk = col.foreign_key.as_ref().expect("foreign key");
        assert_eq!(fk.table, "users");
        assert_eq!(fk.column, "id");
    }

    #[test]
    fn relationship_target_unquoted_same_file() {
        // Bare class name (no quotes, not in a List) in same file.
        // Reproduces: `check: Mapped[CreditCheck | None] = relationship(...)` where
        // CreditCheck is defined in the same file and thus not in sym.bindings.
        let src = r#"
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship
class Base(DeclarativeBase): pass

class ApplicantCheck(Base):
    __tablename__ = "applicant_checks"
    id: Mapped[int] = mapped_column(primary_key=True)
    check: Mapped[CreditCheck | None] = relationship(back_populates="applicant")

class CreditCheck(Base):
    __tablename__ = "credit_checks"
    id: Mapped[int] = mapped_column(primary_key=True)
    applicant: Mapped[ApplicantCheck | None] = relationship(back_populates="check")
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        let applicant_check = models.iter().find(|m| m.name == "ApplicantCheck").unwrap();
        let credit_check = models.iter().find(|m| m.name == "CreditCheck").unwrap();

        let check_rel = applicant_check.relationships.get("check").unwrap();
        assert_eq!(check_rel.target_model, "CreditCheck");

        let applicant_rel = credit_check.relationships.get("applicant").unwrap();
        assert_eq!(applicant_rel.target_model, "ApplicantCheck");
    }

    #[test]
    fn duplicate_column_tracked() {
        let src = r#"
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
from sqlalchemy import String
class Base(DeclarativeBase): pass
class Post(Base):
    __tablename__ = "posts"
    title: Mapped[str] = mapped_column(String)
    title: Mapped[str] = mapped_column(String(200))
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        assert_eq!(models[0].duplicate_columns.len(), 1);
        assert_eq!(models[0].duplicate_columns[0].0, "title");
    }

    #[test]
    fn no_models_on_plain_python() {
        let src = "x = 1\ndef foo(): pass\n";
        let tree = parse(src);
        let models = extract(src, &tree);
        assert!(models.is_empty());
    }

    // ── Annotated type alias resolution ──────────────────────────────────────

    #[test]
    fn pk_from_annotated_type_alias() {
        let src = r#"
from typing import Annotated
from uuid import UUID
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

UUIDPk = Annotated[UUID, mapped_column(primary_key=True)]

class Base(DeclarativeBase): pass

class Address(Base):
    __tablename__ = "addresses"
    id: Mapped[UUIDPk]
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        assert_eq!(models.len(), 1);
        let col = &models[0].columns["id"];
        assert!(
            col.args.primary_key,
            "id should be detected as primary key via type alias"
        );
    }

    #[test]
    fn nullable_from_annotated_type_alias() {
        let src = r#"
from typing import Annotated
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
from sqlalchemy import String

NullableStr = Annotated[str, mapped_column(String, nullable=True)]

class Base(DeclarativeBase): pass

class Item(Base):
    __tablename__ = "items"
    id: Mapped[int] = mapped_column(primary_key=True)
    note: Mapped[NullableStr]
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        let col = &models[0].columns["note"];
        assert!(
            col.args.nullable,
            "nullable=True from alias should be respected"
        );
    }

    #[test]
    fn pk_from_inline_annotated_no_rhs() {
        let src = r#"
from typing import Annotated
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
from sqlalchemy import Integer

class Base(DeclarativeBase): pass

class Post(Base):
    __tablename__ = "posts"
    id: Mapped[Annotated[int, mapped_column(primary_key=True)]]
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        let col = &models[0].columns["id"];
        assert!(
            col.args.primary_key,
            "primary_key from inline Annotated annotation"
        );
    }

    #[test]
    fn pk_from_typing_annotated_qualified() {
        // typing.Annotated[...] (qualified, not imported directly)
        let src = r#"
import typing
import uuid
import sqlalchemy as sa
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

UUIDPk = typing.Annotated[uuid.UUID, mapped_column(sa.UUID(), primary_key=True, default=uuid.uuid4)]

class Base(DeclarativeBase): pass

class ProjectDocument(Base):
    __tablename__ = "project_documents"
    id: Mapped[UUIDPk]
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        assert_eq!(models.len(), 1);
        let col = &models[0].columns["id"];
        assert!(
            col.args.primary_key,
            "id should be primary key via typing.Annotated alias"
        );
    }

    #[test]
    fn pk_from_annotated_custom_alias() {
        // from typing import Annotated as Ann2
        let src = r#"
from typing import Annotated as Ann2
from uuid import UUID
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

UUIDPk = Ann2[UUID, mapped_column(primary_key=True)]

class Base(DeclarativeBase): pass

class Order(Base):
    __tablename__ = "orders"
    id: Mapped[UUIDPk]
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        assert_eq!(models.len(), 1);
        let col = &models[0].columns["id"];
        assert!(
            col.args.primary_key,
            "id should be primary key via custom Annotated alias Ann2"
        );
    }

    #[test]
    fn pk_from_imported_annotated_alias() {
        // UUIDPk defined in another file (common/columns.py) and imported here.
        // Simulates: from app.common.db.columns import UUIDPk
        let global: DashMap<String, AliasDef> = DashMap::new();
        global.insert(
            "UUIDPk".to_string(),
            AliasDef {
                args: ColumnArgs {
                    primary_key: true,
                    ..ColumnArgs::default()
                },
                foreign_key: None,
                mapped_type: MappedType::Unknown("uuid.UUID".to_string()),
            },
        );

        let src = r#"
import uuid
from sqlalchemy.orm import DeclarativeBase, Mapped
from app.common.db.columns import UUIDPk

class Base(DeclarativeBase): pass

class Project(Base):
    __tablename__ = "projects"
    id: Mapped[UUIDPk]
"#;
        let tree = parse(src);
        let (models, _) = extract_classes(src, &tree, &global);
        assert_eq!(models.len(), 1);
        let col = &models[0].columns["id"];
        assert!(
            col.args.primary_key,
            "id should be primary key via imported UUIDPk alias"
        );
    }

    #[test]
    fn string_fk_refs_parsed_positions() {
        // `foreign_keys="[CreditCheck.applicant_id]"` on line 9, col 40 of source
        // The string starts at col 40 (`"`), so content base_col = 41.
        // Inside content `[CreditCheck.applicant_id]`:
        //   CreditCheck starts at byte 1, ends at byte 12 → cols 42..53
        //   applicant_id starts at byte 13, ends at byte 25 → cols 54..66
        let src = r#"
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship
class Base(DeclarativeBase): pass

class Applicant(Base):
    __tablename__ = "applicants"
    id: Mapped[int] = mapped_column(primary_key=True)

class CreditCheck(Base):
    __tablename__ = "credit_checks"
    applicant_id: Mapped[int] = mapped_column()
    applicant: Mapped[Applicant | None] = relationship(back_populates="check", foreign_keys="[CreditCheck.applicant_id]")
"#;
        let tree = parse(src);
        let models = extract(src, &tree);
        let cc = models.iter().find(|m| m.name == "CreditCheck").unwrap();
        let rel = cc.relationships.get("applicant").unwrap();
        assert_eq!(rel.string_fk_refs.len(), 1, "should parse one FK ref");
        let fkr = &rel.string_fk_refs[0];
        assert_eq!(fkr.model, "CreditCheck");
        assert_eq!(fkr.column, "applicant_id");
        // model_range and column_range are on the same line as the relationship
        assert_eq!(fkr.model_range.start_line, fkr.model_range.end_line);
        assert_eq!(fkr.column_range.start_line, fkr.column_range.end_line);
        // model comes before column
        assert!(fkr.model_range.end_col < fkr.column_range.start_col);
    }

    // ── Review fixes ──────────────────────────────────────────────────────────

    const HDR: &str = r#"
import sqlalchemy as sa
import datetime
from typing import Optional, ClassVar, Literal
from mypkg import MyType
from sqlalchemy import Integer, String, Column, Index, ForeignKey, DateTime, Text
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship, declared_attr
from sqlalchemy.ext.associationproxy import association_proxy

class Base(DeclarativeBase):
    pass
"#;

    fn extract_all(body: &str) -> (Vec<Model>, Vec<Mixin>) {
        let src = format!("{HDR}{body}");
        let tree = parse(&src);
        extract_classes(&src, &tree, &DashMap::new())
    }

    fn models_of(body: &str) -> Vec<Model> {
        extract_all(body).0
    }

    fn one_model(body: &str) -> Model {
        models_of(body).into_iter().next().expect("a model")
    }

    fn assert_sql(t: &Option<MappedType>, expected_name: &str, expected_args: &[&str]) {
        match t {
            Some(MappedType::SqlType { name, args }) => {
                assert_eq!(name, expected_name);
                let got: Vec<&str> = args.iter().map(String::as_str).collect();
                assert_eq!(got, expected_args);
            }
            other => panic!("expected SqlType {expected_name}, got {other:?}"),
        }
    }

    #[test]
    fn literal_annotation_containing_paren_does_not_panic() {
        let mt = parse_mapped_type("Mapped[Literal[\":)\", \":(\"]]", &sym());
        assert!(matches!(mt, MappedType::Unknown(_)));
        // malformed annotations never panic
        for bad in [
            "Mapped[",
            "Mapped[Foo(",
            "Mapped[)(]",
            "Mapped[(]",
            "Mapped[]",
        ] {
            let _ = parse_mapped_type(bad, &sym());
        }
        let m = one_model(
            "\nclass T(Base):\n    __tablename__ = \"t\"\n    mood: Mapped[Literal[\":)\", \":(\"]] = mapped_column(String)\n",
        );
        assert!(m.columns.contains_key("mood"));
    }

    #[test]
    fn call_annotation_still_parses_args() {
        let mt = parse_mapped_type("Mapped[Numeric(10, 2)]", &sym());
        match mt {
            MappedType::SqlType { name, args } => {
                assert_eq!(name, "Numeric");
                assert_eq!(args, vec!["10".to_string(), "2".to_string()]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn union_none_only_at_top_level() {
        assert!(matches!(
            parse_mapped_type("Mapped[list[str | None]]", &sym()),
            MappedType::List(_)
        ));
        assert!(matches!(
            parse_mapped_type("Mapped[str|None]", &sym()),
            MappedType::Optional(inner) if matches!(*inner, MappedType::Str)
        ));
        assert!(matches!(
            parse_mapped_type("Mapped[None | int]", &sym()),
            MappedType::Optional(inner) if matches!(*inner, MappedType::Int)
        ));
        assert!(matches!(
            parse_mapped_type("Mapped[dict[str, int | None] | None]", &sym()),
            MappedType::Optional(_)
        ));
        assert!(matches!(
            parse_mapped_type("Mapped[Union[int, None]]", &sym()),
            MappedType::Optional(inner) if matches!(*inner, MappedType::Int)
        ));
        let m = one_model(
            "\nclass T(Base):\n    __tablename__ = \"t\"\n    tags: Mapped[list[str | None]] = mapped_column(sa.JSON)\n",
        );
        assert!(!m.columns["tags"].args.nullable);
    }

    #[test]
    fn nullability_rules() {
        let m = one_model(
            r#"
class T(Base):
    __tablename__ = "t"
    a: Mapped[int] = mapped_column(nullable=True)
    b: Mapped[Optional[int]] = mapped_column(nullable=False)
    c: Mapped[Optional[Color]] = mapped_column()
    d: Mapped[Color] = mapped_column()
    e: Mapped[Optional[int]] = mapped_column(primary_key=True)
    f = Column(Integer, primary_key=True)
    g = Column(Integer)
"#,
        );
        let nullable = |n: &str| m.columns[n].args.nullable;
        assert!(
            nullable("a"),
            "explicit nullable=True beats a scalar annotation"
        );
        assert!(m.columns["a"].args.explicit_nullable_true);
        assert!(!nullable("b"), "explicit nullable=False beats Optional");
        assert!(m.columns["b"].args.explicit_nullable_false);
        assert!(nullable("c"), "Optional of any type is nullable");
        assert!(!nullable("d"), "non-Optional of any type is not nullable");
        assert!(!nullable("e"), "primary keys are not nullable");
        assert!(!m.columns["e"].args.explicit_nullable_false);
        assert!(!nullable("f"));
        assert!(nullable("g"));
    }

    #[test]
    fn column_call_with_mapped_annotation_keeps_args() {
        let m = one_model(
            r#"
class T(Base):
    __tablename__ = "t"
    x: Mapped[int] = Column(Integer, ForeignKey("u.id"), primary_key=True)
"#,
        );
        let x = &m.columns["x"];
        assert!(x.args.primary_key);
        assert_eq!(x.foreign_key.as_ref().map(|f| f.table.as_str()), Some("u"));
        assert_sql(&x.sql_type, "Integer", &[]);
    }

    #[test]
    fn constraints_resolved_through_bindings() {
        let m = one_model(
            r#"
class T(Base):
    __tablename__ = "t"
    __table_args__ = (
        sa.Index("ix_t_a_b", "a", "b"),
        sa.UniqueConstraint("a", "b", name="uq_t_a_b"),
        sa.PrimaryKeyConstraint("id"),
        sa.CheckConstraint("a > 0", name="ck_a"),
        sa.ForeignKeyConstraint(["a", "b"], ["u.a", "u.b"], name="fk_ab"),
        {"schema": "billing"},
    )
    id: Mapped[int] = mapped_column(primary_key=True)
"#,
        );
        let kinds: Vec<&str> = m.table_args.iter().map(|t| t.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "Index",
                "UniqueConstraint",
                "PrimaryKeyConstraint",
                "CheckConstraint",
                "ForeignKeyConstraint"
            ]
        );
        let ix = &m.table_args[0];
        assert_eq!(ix.name.as_deref(), Some("ix_t_a_b"));
        assert!(ix.name_range.is_some());
        assert_eq!(ix.columns, ["a", "b"]);
        assert_eq!(ix.column_ranges.len(), 2);
        let uq = &m.table_args[1];
        assert_eq!(uq.columns, ["a", "b"]);
        assert_eq!(uq.name.as_deref(), Some("uq_t_a_b"));
        assert!(uq.name_range.is_some());
        assert_eq!(m.table_args[2].columns, ["id"]);
        let ck = &m.table_args[3];
        assert!(ck.columns.is_empty());
        assert_eq!(ck.name.as_deref(), Some("ck_a"));
        let fk = &m.table_args[4];
        assert_eq!(fk.columns, ["a", "b"]);
        let raw: Vec<&str> = fk
            .referred_columns
            .iter()
            .map(|r| r.raw_text.as_str())
            .collect();
        assert_eq!(raw, ["u.a", "u.b"]);
        assert_eq!(m.schema.as_deref(), Some("billing"));
    }

    #[test]
    fn schema_only_table_args_dict() {
        let m = one_model(
            "\nclass T(Base):\n    __tablename__ = \"t\"\n    __table_args__ = {\"schema\": \"x\"}\n",
        );
        assert_eq!(m.schema.as_deref(), Some("x"));
        assert!(m.table_args.is_empty());
    }

    #[test]
    fn foreign_unbound_constraint_is_ignored() {
        let m = one_model(
            r#"
from mypkg import UniqueConstraint
class T(Base):
    __tablename__ = "t"
    __table_args__ = (UniqueConstraint("a"),)
"#,
        );
        assert!(m.table_args.is_empty());
    }

    #[test]
    fn column_key_doc_comment_and_server_default() {
        let m = one_model(
            r#"
class T(Base):
    __tablename__ = "t"
    id: Mapped[int] = mapped_column("pk", Integer, primary_key=True, doc="the id", comment="c1", server_default="0")
    label = Column("lbl", sa.String(255))
    renamed: Mapped[str] = mapped_column(name="r_name")
    same: Mapped[int] = mapped_column("same", Integer)
"#,
        );
        let id = &m.columns["id"];
        assert_eq!(id.key.as_deref(), Some("pk"));
        assert_eq!(id.db_name(), "pk");
        assert_eq!(id.doc.as_deref(), Some("the id"));
        assert_eq!(id.comment.as_deref(), Some("c1"));
        assert_eq!(id.args.server_default.as_deref(), Some("\"0\""));
        assert_eq!(m.columns["label"].key.as_deref(), Some("lbl"));
        assert_eq!(m.columns["renamed"].key.as_deref(), Some("r_name"));
        assert_eq!(m.columns["same"].key, None);
        assert_eq!(
            m.column_by_db_name("pk").map(|c| c.name.as_str()),
            Some("id")
        );
        assert_eq!(
            m.column_by_db_name("lbl").map(|c| c.name.as_str()),
            Some("label")
        );
        assert!(m.column_by_db_name("id").is_none());
    }

    #[test]
    fn positional_sql_type_resolved_by_binding() {
        let m = one_model(
            r#"
from sqlalchemy.dialects import postgresql
class T(Base):
    __tablename__ = "t"
    a: Mapped[datetime.datetime] = mapped_column(DateTime(timezone=True))
    b = Column("b", sa.String(255))
    c: Mapped[str] = mapped_column(Text)
    d: Mapped[int] = mapped_column(MyType())
    e: Mapped[int] = mapped_column(Integer, ForeignKey("u.id"))
    f: Mapped[dict] = mapped_column(postgresql.JSONB)
    g: Mapped[int] = mapped_column()
    h = Column(type_=Text)
"#,
        );
        assert_sql(&m.columns["a"].sql_type, "DateTime", &["timezone=True"]);
        assert_sql(&m.columns["b"].sql_type, "String", &["255"]);
        assert_sql(&m.columns["c"].sql_type, "Text", &[]);
        assert!(m.columns["d"].sql_type.is_none());
        assert_sql(&m.columns["e"].sql_type, "Integer", &[]);
        assert_sql(&m.columns["f"].sql_type, "JSONB", &[]);
        assert!(m.columns["g"].sql_type.is_none());
        assert_sql(&m.columns["h"].sql_type, "Text", &[]);
    }

    #[test]
    fn type_annotation_map_supplies_missing_sql_types() {
        let m = models_of(
            r#"
class Base2(DeclarativeBase):
    type_annotation_map = {datetime.datetime: DateTime(timezone=True), str: String(50)}
class A(Base2):
    __tablename__ = "a"
    id: Mapped[int] = mapped_column(primary_key=True)
    at: Mapped[datetime.datetime]
    name: Mapped[Optional[str]] = mapped_column()
    other: Mapped[str] = mapped_column(Text)
"#,
        )
        .into_iter()
        .find(|m| m.name == "A")
        .expect("A");
        assert!(m.columns["id"].sql_type.is_none());
        assert_sql(&m.columns["at"].sql_type, "DateTime", &["timezone=True"]);
        assert_sql(&m.columns["name"].sql_type, "String", &["50"]);
        assert_sql(&m.columns["other"].sql_type, "Text", &[]);
    }

    #[test]
    fn classvar_and_plain_annotations_are_not_columns() {
        let m = one_model(
            r#"
class E(Base):
    __tablename__ = "e"
    id: Mapped[int] = mapped_column(primary_key=True)
    counter: ClassVar[int] = 0
    counter = Column(Integer)
    plain: int = 3
    other: str
"#,
        );
        assert!(m.duplicate_columns.is_empty());
        let mut names: Vec<&str> = m.columns.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["counter", "id"]);
        assert!(!m.columns["counter"].annotated);
        assert!(m.columns["id"].annotated);
    }

    #[test]
    fn non_sqlalchemy_classes_are_not_mixins() {
        let (_, mixins) = extract_all(
            r#"
from pydantic import BaseModel
class IdMixin(BaseModel):
    id: int
class PlainMixin:
    id: int
class MyError(Exception):
    pass
class RealMixin:
    id: Mapped[int] = mapped_column(primary_key=True)
"#,
        );
        let names: Vec<&str> = mixins.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["RealMixin"]);
    }

    #[test]
    fn attribute_free_subclass_of_external_base_is_a_mixin() {
        let (models, mixins) = extract_all(
            r#"
from .people import Employee
class Manager(Employee):
    __mapper_args__ = {"polymorphic_identity": "manager"}
class Helper(Employee):
    pass
class Local:
    pass
"#,
        );
        assert!(models.is_empty());
        let names: Vec<&str> = mixins.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Manager", "Helper"]);
        assert!(mixins[0].attributes.columns.is_empty());
    }

    #[test]
    fn classes_in_control_blocks_and_decorated_are_models() {
        let models = models_of(
            r#"
from typing import TYPE_CHECKING, final
if TYPE_CHECKING:
    pass
else:
    class A(Base):
        __tablename__ = "a"
        id: Mapped[int] = mapped_column(primary_key=True)
try:
    class B(Base):
        __tablename__ = "b"
        id: Mapped[int] = mapped_column(primary_key=True)
except ImportError:
    pass
@final
class C(Base):
    __tablename__ = "c"
    id: Mapped[int] = mapped_column(primary_key=True)
def factory():
    class D(Base):
        __tablename__ = "d"
"#,
        );
        let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["A", "B", "C"]);
    }

    #[test]
    fn mapper_args_primary_key_before_columns() {
        let m = one_model(
            r#"
class P(Base):
    __tablename__ = "p"
    __mapper_args__ = {"primary_key": ["code"]}
    code: Mapped[Optional[str]] = mapped_column(String)
"#,
        );
        assert!(m.columns["code"].args.primary_key);
        assert!(!m.columns["code"].args.nullable);
    }

    #[test]
    fn tablename_constant_and_unknown() {
        let models = models_of(
            r#"
TABLE = "tbl"
class Q(Base):
    __tablename__ = TABLE
class R(Base):
    __tablename__ = OTHER
class S(Base):
    __tablename__ = "lit"
"#,
        );
        let table = |n: &str| {
            models
                .iter()
                .find(|m| m.name == n)
                .and_then(|m| m.table_name.clone())
        };
        assert_eq!(table("Q").as_deref(), Some("tbl"));
        assert_eq!(table("R"), None);
        assert_eq!(table("S").as_deref(), Some("lit"));
        assert!(models.iter().any(|m| m.name == "R"), "R is still a model");
    }

    #[test]
    fn interpolated_foreign_key_is_not_a_reference() {
        let m = one_model(
            r#"
class T(Base):
    __tablename__ = "t"
    a: Mapped[int] = mapped_column(ForeignKey(f"{'u'}.id"))
    b: Mapped[int] = mapped_column(ForeignKey("u.id"))
    c: Mapped[int] = mapped_column(ForeignKey(User.id))
"#,
        );
        assert!(m.columns["a"].foreign_key.is_none());
        assert_eq!(
            m.columns["b"]
                .foreign_key
                .as_ref()
                .map(|f| f.table.as_str()),
            Some("u")
        );
        let c = m.columns["c"].foreign_key.as_ref().expect("attribute fk");
        assert_eq!((c.table.as_str(), c.column.as_str()), ("User", "id"));
    }

    #[test]
    fn relationship_join_arguments_captured() {
        let m = one_model(
            r#"
class Node(Base):
    __tablename__ = "nodes"
    kids: Mapped[list["Node"]] = relationship("Node", primaryjoin="Node.id == remote(Node.parent_id)", secondaryjoin="x", order_by="Node.id")
    plain: Mapped["Node"] = relationship("Node")
    peers = relationship("Node", uselist=True)
"#,
        );
        let kids = &m.relationships["kids"];
        assert_eq!(
            kids.primaryjoin.as_deref(),
            Some("\"Node.id == remote(Node.parent_id)\"")
        );
        assert_eq!(kids.secondaryjoin.as_deref(), Some("\"x\""));
        assert_eq!(kids.order_by.as_deref(), Some("\"Node.id\""));
        assert!(
            kids.remote_side,
            "remote() in primaryjoin marks the remote side"
        );
        assert!(!m.relationships["plain"].remote_side);
        assert!(m.relationships["plain"].primaryjoin.is_none());
        let peers = &m.relationships["peers"];
        assert!(peers.is_list && peers.annotation_target.is_none());
    }

    #[test]
    fn write_only_mapped_relationship_is_a_collection() {
        let m = one_model(
            r#"
from sqlalchemy.orm import WriteOnlyMapped
class T(Base):
    __tablename__ = "t"
    items: WriteOnlyMapped["Item"] = relationship()
"#,
        );
        let items = &m.relationships["items"];
        assert!(items.is_list);
        assert_eq!(items.target_model, "Item");
    }

    #[test]
    fn declared_attr_members() {
        let (models, mixins) = extract_all(
            r#"
class Mix:
    @declared_attr
    def owner_id(cls) -> Mapped[int]:
        return mapped_column(ForeignKey("o.id"))
    @declared_attr
    def owner(cls):
        return relationship("Owner")
class Dyn(Base):
    @declared_attr.directive
    def __tablename__(cls):
        return cls.__name__.lower()
    @declared_attr
    def created(cls):
        return Column(DateTime)
class Lit(Base):
    @declared_attr
    def __tablename__(cls):
        return "lit"
"#,
        );
        let mix = mixins.iter().find(|m| m.name == "Mix").expect("Mix");
        assert!(mix.attributes.columns["owner_id"].annotated);
        assert_eq!(
            mix.attributes.columns["owner_id"]
                .foreign_key
                .as_ref()
                .map(|f| f.table.as_str()),
            Some("o")
        );
        assert_eq!(mix.attributes.relationships["owner"].target_model, "Owner");
        let dyn_model = models.iter().find(|m| m.name == "Dyn").expect("Dyn");
        assert_eq!(dyn_model.table_name, None);
        assert!(dyn_model.columns.contains_key("created"));
        assert_eq!(dyn_model.methods.len(), 2);
        let lit = models.iter().find(|m| m.name == "Lit").expect("Lit");
        assert_eq!(lit.table_name.as_deref(), Some("lit"));
    }

    #[test]
    fn repr_methods_and_association_proxies() {
        let m = one_model(
            r#"
class U(Base):
    __tablename__ = "u"
    id: Mapped[int] = mapped_column(primary_key=True)
    plain = Column(Integer)
    roles = association_proxy("user_roles", "role")
    viaattr = sa.ext.associationproxy.association_proxy("a", "b")
    def __repr__(self):
        return "u"
    @hybrid_property
    def full(self):
        return 1
    @full.expression
    def full(cls):
        return 2
    @validates("id", include_removes=True)  # keep removals
    def v(self, k, v):
        return v
"#,
        );
        assert!(m.has_repr);
        assert!(m.columns["id"].annotated);
        assert!(!m.columns["plain"].annotated);
        let names: Vec<&str> = m.methods.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["full", "full", "v"]);
        assert_eq!(m.methods[0].decorators, ["hybrid_property"]);
        assert_eq!(m.methods[1].decorators, ["full.expression"]);
        assert_eq!(
            m.methods[2].decorators,
            ["validates(\"id\", include_removes=True)"]
        );
        let proxies: Vec<(&str, &str, &str)> = m
            .association_proxies
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.relationship.as_str(),
                    p.attribute.as_str(),
                )
            })
            .collect();
        assert_eq!(
            proxies,
            [("roles", "user_roles", "role"), ("viaattr", "a", "b")]
        );
        assert!(!m.columns.contains_key("roles"));
    }

    #[test]
    fn same_file_single_table_inheritance_subclass_is_a_model() {
        let models = models_of(
            r#"
class Employee(Base):
    __tablename__ = "employees"
    id: Mapped[int] = mapped_column(primary_key=True)
    type: Mapped[str]
class Manager(Employee):
    manager_name: Mapped[Optional[str]]
"#,
        );
        let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Employee", "Manager"]);
        let manager = &models[1];
        assert_eq!(manager.table_name, None);
        assert!(manager.columns.contains_key("manager_name"));
    }

    #[test]
    fn column_property_is_an_attribute_and_bare_annotation_is_not() {
        // `column_property(...)` annotated Mapped is still an attribute; a bare annotation is not
        let m = one_model(
            r#"
class T(Base):
    __tablename__ = "t"
    n: Mapped[int] = column_property(Integer)
    junk: dict
"#,
        );
        assert!(m.columns.contains_key("n"));
        assert!(!m.columns.contains_key("junk"));
    }

    // ── Binding-based extraction, relationship annotations, aliases ───────────

    fn rel_of<'m>(m: &'m Model, name: &str) -> &'m Relationship {
        m.relationships
            .get(name)
            .unwrap_or_else(|| panic!("relationship {name}"))
    }

    #[test]
    fn relationship_annotation_shapes() {
        // ReviewParsing/rel_annotations + ReviewDiagnostics/t4
        let models = models_of(
            r#"
import typing
from typing import Union, List, Sequence, Collection
from sqlalchemy.orm import WriteOnlyMapped, DynamicMapped
class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    user: Mapped["User"] = relationship(back_populates="posts")
    a_user: Mapped[Union["User", None]] = relationship()
    b_user: Mapped[User|None] = relationship()
    c_user: Mapped[None | User] = relationship()
    d_user: Mapped[Optional["User"]] = relationship()
    e_user: Mapped["User" | None] = relationship()
    kids: Mapped[set["Post"]] = relationship()
    kids2: Mapped[typing.List["Post"]] = relationship()
    kids3: WriteOnlyMapped["Post"] = relationship()
    kids4: DynamicMapped["Post"] = relationship()
    seq: Mapped[Sequence["Post"]] = relationship()
    coll: Mapped[Collection["Post"]] = relationship()
    fz: Mapped[frozenset["Post"]] = relationship()
    opt_list: Mapped[Optional[List["Post"]]] = relationship()
"#,
        );
        let post = &models[0];
        for name in ["user", "a_user", "b_user", "c_user", "d_user", "e_user"] {
            let r = rel_of(post, name);
            assert_eq!(r.target_model, "User", "{name}");
            assert_eq!(r.annotation_target.as_deref(), Some("User"), "{name}");
            assert!(!r.is_list, "{name} is a scalar");
        }
        for name in [
            "kids", "kids2", "kids3", "kids4", "seq", "coll", "fz", "opt_list",
        ] {
            let r = rel_of(post, name);
            assert_eq!(r.target_model, "Post", "{name}: never annotation text");
            assert!(r.is_list, "{name} is a collection");
        }
    }

    #[test]
    fn unparseable_annotation_is_never_a_target() {
        let m = one_model(
            r#"
class T(Base):
    __tablename__ = "t"
    id: Mapped[int] = mapped_column(primary_key=True)
    a: Mapped[Weird["Post"]] = relationship()
    b: Mapped[int] = relationship("Post")
"#,
        );
        assert_eq!(rel_of(&m, "a").target_model, "");
        assert!(!rel_of(&m, "a").is_list);
        assert_eq!(rel_of(&m, "b").target_model, "Post");
        assert_eq!(rel_of(&m, "b").annotation_target, None);
    }

    #[test]
    fn unannotated_relationship_is_a_counterpart() {
        // ReviewDiagnostics/t4: the legacy side must be present for W403
        let models = models_of(
            r#"
class User(Base):
    __tablename__ = "users"
    id = Column(Integer, primary_key=True)
    posts = relationship("Post", back_populates="author")
"#,
        );
        let rel = rel_of(&models[0], "posts");
        assert_eq!(rel.target_model, "Post");
        assert_eq!(rel.back_populates.as_deref(), Some("author"));
    }

    #[test]
    fn relationship_targets_resolve_imports_dots_and_lambdas() {
        // ReviewParsing/crossfile
        let models = models_of(
            r#"
from pkg.users import User as SomeUser
import typing
class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    author: Mapped[SomeUser] = relationship(SomeUser)
    editor: Mapped["pkg.users.User"] = relationship("pkg.users.User")
    reviewer: Mapped[SomeUser] = relationship()
    lam: Mapped["User"] = relationship(lambda: SomeUser)
    lam2 = relationship(lambda: "User")
    dotted = relationship(pkg.users.User)
    quoted: Mapped["SomeUser"] = relationship()
    many: Mapped[list[SomeUser]] = relationship()
"#,
        );
        let post = &models[0];
        for name in [
            "author", "editor", "reviewer", "lam", "lam2", "dotted", "quoted", "many",
        ] {
            assert_eq!(rel_of(post, name).target_model, "User", "{name}");
        }
        assert_eq!(
            rel_of(post, "author").explicit_target.as_deref(),
            Some("User")
        );
        assert_eq!(
            rel_of(post, "reviewer").annotation_target.as_deref(),
            Some("User")
        );
        assert!(rel_of(post, "many").is_list);
        // a string target names a registry class, not a Python binding
        let m = one_model(
            r#"
from pkg.users import User as SomeUser
class P(Base):
    __tablename__ = "p"
    id: Mapped[int] = mapped_column(primary_key=True)
    u = relationship("SomeUser")
"#,
        );
        assert_eq!(rel_of(&m, "u").target_model, "SomeUser");
    }

    const ALIAS_HDR: &str = r#"
from typing import Annotated, Optional
from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship
class Base(DeclarativeBase):
    pass
"#;

    fn extract_with(src: &str, aliases: &DashMap<String, AliasDef>) -> Vec<Model> {
        let tree = parse(src);
        extract_classes(src, &tree, aliases).0
    }

    #[test]
    fn alias_foreign_key_and_wrapped_lookups() {
        // ReviewParsing/alias_fk, alias_fk2
        let src = format!(
            r#"{ALIAS_HDR}
LocalFk = Annotated[int, mapped_column(ForeignKey("users.id"))]
LocalPk = Annotated[int, mapped_column(primary_key=True)]
class User(Base):
    __tablename__ = "users"
    id: Mapped[LocalPk]
class Post(Base):
    __tablename__ = "posts"
    id: Mapped[LocalPk | None]
    owner_ref: Mapped[LocalFk]
    opt_ref: Mapped[Optional[LocalFk]]
    inline: Mapped[Annotated[int, mapped_column(ForeignKey("users.id"))]]
    merged: Mapped[LocalFk] = mapped_column(nullable=True)
    pk2: Mapped[Optional[LocalPk]]
"#
        );
        let models = extract_with(&src, &DashMap::new());
        let post = &models[1];
        for name in ["owner_ref", "opt_ref", "inline", "merged"] {
            let fk = post.columns[name]
                .foreign_key
                .as_ref()
                .unwrap_or_else(|| panic!("{name} fk"));
            assert_eq!(
                (fk.table.as_str(), fk.column.as_str()),
                ("users", "id"),
                "{name}"
            );
        }
        assert!(post.columns["id"].args.primary_key, "LocalPk | None");
        assert!(post.columns["pk2"].args.primary_key, "Optional[LocalPk]");
        assert!(matches!(
            post.columns["owner_ref"].mapped_type,
            MappedType::Int
        ));
        assert!(
            matches!(&post.columns["pk2"].mapped_type, MappedType::Optional(i) if matches!(**i, MappedType::Int))
        );
        assert!(!models[0].columns["id"].args.unresolved_alias);
    }

    #[test]
    fn imported_alias_resolves_under_its_original_name_with_fk() {
        // alias defined in another file, imported `as`
        let types_src = r#"
from typing import Annotated
from sqlalchemy import ForeignKey
from sqlalchemy.orm import mapped_column
IntPk = Annotated[int, mapped_column(primary_key=True)]
AuthorFk = Annotated[int, mapped_column(ForeignKey("users.id"))]
"#;
        let global: DashMap<String, AliasDef> = DashMap::new();
        for (k, v) in extract_annotated_aliases(types_src, &parse(types_src)) {
            global.insert(k, v);
        }
        assert!(
            global
                .get("AuthorFk")
                .is_some_and(|d| d.foreign_key.is_some())
        );
        let src = format!(
            r#"{ALIAS_HDR}
from pkg.types import IntPk as Pk, AuthorFk
class Comment(Base):
    __tablename__ = "comments"
    id: Mapped[Pk]
    id2: Mapped[Optional[Pk]]
    writer_id: Mapped[AuthorFk]
    cls: Mapped[Annotated[Pk, "doc"]]
"#
        );
        let models = extract_with(&src, &global);
        let c = &models[0];
        assert!(c.columns["id"].args.primary_key);
        assert!(c.columns["id2"].args.primary_key);
        assert!(!c.columns["id"].args.unresolved_alias);
        assert_eq!(
            c.columns["writer_id"]
                .foreign_key
                .as_ref()
                .map(|f| f.table.as_str()),
            Some("users")
        );
        assert!(
            c.columns["cls"].args.primary_key,
            "Annotated[Alias, ..] inherits"
        );
    }

    #[test]
    fn local_alias_overrides_global_and_builds_on_imported() {
        let types_src = "from typing import Annotated\nfrom sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import mapped_column\nUserFk = Annotated[int, mapped_column(ForeignKey(\"users.id\"))]\n";
        let global: DashMap<String, AliasDef> = DashMap::new();
        for (k, v) in extract_annotated_aliases(types_src, &parse(types_src)) {
            global.insert(k, v);
        }
        let src = format!(
            r#"{ALIAS_HDR}
from pkg.types import UserFk
NullableFk = Annotated[UserFk, mapped_column(nullable=True)]
class C(Base):
    __tablename__ = "c"
    u: Mapped[NullableFk]
"#
        );
        let c = &extract_with(&src, &global)[0];
        assert!(
            c.columns["u"].foreign_key.is_some(),
            "FK inherited from the imported alias"
        );
        assert!(c.columns["u"].args.explicit_nullable_true);
    }

    #[test]
    fn nullable_layers_do_not_mix_explicit_flags() {
        // 9vk.4: `nullable=True` over an alias's `nullable=False`
        let src = format!(
            r#"{ALIAS_HDR}
NotNull = Annotated[int, mapped_column(nullable=False)]
class C(Base):
    __tablename__ = "c"
    a: Mapped[NotNull] = mapped_column(nullable=True)
    b: Mapped[NotNull]
    c: Mapped[NotNull] = mapped_column()
"#
        );
        let c = &extract_with(&src, &DashMap::new())[0];
        let a = &c.columns["a"].args;
        assert!(a.explicit_nullable_true && !a.explicit_nullable_false && a.nullable);
        for n in ["b", "c"] {
            let a = &c.columns[n].args;
            assert!(
                a.explicit_nullable_false && !a.explicit_nullable_true && !a.nullable,
                "{n}"
            );
        }
    }

    #[test]
    fn typing_extensions_annotated_is_recognized() {
        // ReviewParsing/typing_ext, typing_ext2
        let src = r#"
from typing_extensions import Annotated
import typing_extensions as te
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
class Base(DeclarativeBase):
    pass
IntPk = Annotated[int, mapped_column(primary_key=True)]
Pk2 = te.Annotated[int, mapped_column(primary_key=True)]
class A(Base):
    __tablename__ = "a"
    id: Mapped[IntPk]
class B(Base):
    __tablename__ = "b"
    id: Mapped[Annotated[int, mapped_column(primary_key=True)]]
class C(Base):
    __tablename__ = "c"
    id: Mapped[Pk2]
"#;
        let models = extract_with(src, &DashMap::new());
        for m in &models {
            assert!(m.columns["id"].args.primary_key, "{}", m.name);
            assert!(
                matches!(m.columns["id"].mapped_type, MappedType::Int),
                "{}",
                m.name
            );
        }
    }

    #[test]
    fn names_are_classified_by_binding_not_spelling() {
        let src = r#"
import uuid
from uuid import UUID
from mypkg import Thing as String, mapped_column as mc2, ForeignKey as FK
from typing import Optional as O
from sqlalchemy import Integer, ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
class Base(DeclarativeBase):
    pass
class T(Base):
    __tablename__ = "t"
    id: Mapped[int] = mapped_column(primary_key=True)
    a: Mapped[String]
    b: Mapped[uuid.UUID]
    c: Mapped[UUID]
    d: Mapped[O[int]]
    e: Mapped[int] = mapped_column(FK("x.id"))
    f: Mapped[int] = mapped_column(ForeignKey("x.id"))
"#;
        let t = &extract_with(src, &DashMap::new())[0];
        for n in ["a", "b", "c"] {
            assert!(
                matches!(t.columns[n].mapped_type, MappedType::Unknown(_)),
                "{n}: {:?}",
                t.columns[n].mapped_type
            );
        }
        assert!(
            matches!(&t.columns["d"].mapped_type, MappedType::Optional(i) if matches!(**i, MappedType::Int))
        );
        assert!(t.columns["d"].args.nullable);
        assert!(t.columns["e"].foreign_key.is_none(), "FK bound to mypkg");
        assert!(t.columns["f"].foreign_key.is_some());

        // unbound names (no import, e.g. a star import) keep their spelling; a local class shadows
        let src = r#"
from sqlalchemy.orm import *
from other import *
class Base(DeclarativeBase):
    pass
class String: pass
class T(Base):
    __tablename__ = "t"
    id: Mapped[int] = mapped_column(primary_key=True)
    a: Mapped[Text]
    b: Mapped[String]
    c = relationship("X")
"#;
        let t = &extract_with(src, &DashMap::new())[0];
        assert!(
            matches!(&t.columns["a"].mapped_type, MappedType::SqlType { name, .. } if name == "Text")
        );
        assert!(matches!(t.columns["b"].mapped_type, MappedType::Unknown(_)));
        assert!(t.relationships.contains_key("c"));
    }

    #[test]
    fn mapped_column_spelling_is_ignored_when_bound_elsewhere() {
        let src = r#"
from mylib import mapped_column, relationship
from sqlalchemy.orm import DeclarativeBase, Mapped
class Base(DeclarativeBase):
    pass
class T(Base):
    __tablename__ = "t"
    a: int = mapped_column()
    b = relationship("X")
"#;
        let t = &extract_with(src, &DashMap::new())[0];
        assert!(t.columns.is_empty() && t.relationships.is_empty());
    }

    #[test]
    fn sqlalchemy_reexports_from_any_submodule_are_recognised() {
        // octo imports `mapped_column` from `sqlalchemy.testing.schema`; the alias PK must
        // still apply through the RHS call.
        let src = r#"
import typing
import sqlalchemy as sa
from sqlalchemy.orm import DeclarativeBase, Mapped
from sqlalchemy.testing.schema import mapped_column
BigIntPk = typing.Annotated[int, mapped_column(sa.BigInteger, primary_key=True)]
class Base(DeclarativeBase):
    pass
class T(Base):
    __tablename__ = "t"
    id: Mapped[BigIntPk] = mapped_column()
"#;
        let t = &extract_with(src, &DashMap::new())[0];
        assert!(t.columns["id"].args.primary_key);
    }

    #[test]
    fn imports_in_else_try_except_finally_blocks_are_bound() {
        let src = r#"
try:
    from sqlalchemy.orm import mapped_column as a
except ImportError:
    from sqlalchemy.orm import relationship as b
else:
    from sqlalchemy.orm import Mapped as c
finally:
    import sqlalchemy as d
if True:
    pass
else:
    from sqlalchemy import Integer as e
with open("x"):
    from sqlalchemy import String as f
"#;
        let tree = parse(src);
        let st = build_symbol_table(tree.root_node(), src.as_bytes());
        for (local, canonical) in [
            ("a", "sqlalchemy.orm.mapped_column"),
            ("b", "sqlalchemy.orm.relationship"),
            ("c", "sqlalchemy.orm.Mapped"),
            ("d.String", "sqlalchemy.String"),
            ("e", "sqlalchemy.Integer"),
            ("f", "sqlalchemy.String"),
        ] {
            assert_eq!(st.resolve(local).as_deref(), Some(canonical), "{local}");
        }
    }

    #[test]
    fn declarative_base_paths_are_real_sqlalchemy_modules() {
        for (src, expected) in [
            ("from sqlalchemy.orm import DeclarativeBase as B\n", true),
            (
                "from sqlalchemy.orm.decl_api import DeclarativeBase as B\n",
                true,
            ),
            (
                "from sqlalchemy.orm import DeclarativeBaseNoMeta as B\n",
                true,
            ),
            (
                "from sqlalchemy.orm.decl_api import DeclarativeBaseNoMeta as B\n",
                true,
            ),
            (
                "from sqlalchemy.ext.declarative import DeclarativeBase as B\n",
                false,
            ),
        ] {
            let tree = parse(src);
            let st = build_symbol_table(tree.root_node(), src.as_bytes());
            assert_eq!(st.is_sa_abstract_base("B"), expected, "{src}");
        }
    }

    #[test]
    fn mapped_type_list_displays_lowercase() {
        assert_eq!(MappedType::List("Post".into()).to_string(), "list[Post]");
    }

    #[test]
    fn many_subclasses_all_inherit_the_mixin_once_extracted() {
        let mut body = String::from(
            "class Mixin:\n    created: Mapped[int]\n    owner_id: Mapped[int] = mapped_column(ForeignKey(\"o.id\"))\n    rel = relationship(\"O\")\n    def __repr__(self): return ''\n",
        );
        for i in 0..50 {
            body.push_str(&format!(
                "class M{i}(Base, Mixin):\n    __tablename__ = \"m{i}\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n"
            ));
        }
        let (models, mixins) = extract_all(&body);
        assert_eq!(models.len(), 50);
        for m in &models {
            assert!(
                m.columns.contains_key("created") && m.columns.contains_key("owner_id"),
                "{}",
                m.name
            );
            assert!(m.relationships.contains_key("rel"), "{}", m.name);
        }
        assert!(mixins.iter().any(|x| x.name == "Mixin" && x.has_repr));
    }

    #[test]
    fn string_kwargs_record_text_ranges_and_mentions() {
        let body = r#"
class A(Base):
    __tablename__ = "a"
    id: Mapped[int] = mapped_column(primary_key=True)
    b = relationship("B", primaryjoin="and_(A.id == B.a_id, B.kind == 'x.y')", order_by="B.created_at.desc()", secondary="a_b", foreign_keys=f"[{X}]", remote_side="B.id" "+", secondaryjoin=some_expr)
    c = relationship("C", foreign_keys="[C.a_id]")
"#;
        let src = format!("{HDR}{body}");
        let tree = parse(&src);
        let models = extract_classes(&src, &tree, &DashMap::new()).0;
        let b = rel_of(&models[0], "b");
        let kinds: Vec<&str> = b.string_kwargs.iter().map(|k| k.kwarg.as_str()).collect();
        assert_eq!(
            kinds,
            ["primaryjoin", "order_by", "secondary"],
            "f-strings, concatenations, non-strings skipped"
        );
        let pj = &b.string_kwargs[0];
        assert_eq!(pj.text, "and_(A.id == B.a_id, B.kind == 'x.y')");
        let heads: Vec<(&str, Option<&str>)> = pj
            .mentions
            .iter()
            .map(|m| (m.model.as_str(), m.attr.as_deref()))
            .collect();
        assert_eq!(
            heads,
            [
                ("and_", None),
                ("A", Some("id")),
                ("B", Some("a_id")),
                ("B", Some("kind"))
            ],
            "quoted text is skipped"
        );
        // ranges point at the text in the source line
        let line_no = src
            .lines()
            .position(|l| l.contains("primaryjoin="))
            .expect("line");
        let line = src.lines().nth(line_no).expect("line");
        let a_id = pj.mentions[1].attr_range.expect("attr range");
        assert_eq!(a_id.start_line as usize, line_no);
        assert_eq!(&line[a_id.start_col as usize..a_id.end_col as usize], "id");
        let a = pj.mentions[1].model_range;
        assert_eq!(&line[a.start_col as usize..a.end_col as usize], "A");
        let cr = pj.content_range;
        assert_eq!(&line[cr.start_col as usize..cr.end_col as usize], pj.text);
        let ob = &b.string_kwargs[1];
        assert_eq!(ob.mentions.len(), 1);
        assert_eq!(
            (
                ob.mentions[0].model.as_str(),
                ob.mentions[0].attr.as_deref()
            ),
            ("B", Some("created_at"))
        );
        let sec = &b.string_kwargs[2];
        assert_eq!(sec.text, "a_b");
        assert!(sec.mentions.is_empty(), "secondary is a table name");
        assert_eq!(rel_of(&models[0], "c").string_kwargs[0].mentions.len(), 1);
    }

    #[test]
    fn string_kwarg_mentions_track_lines_in_triple_quoted_strings() {
        let body = "\nclass A(Base):\n    __tablename__ = \"a\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    b = relationship(\"B\", primaryjoin=\"\"\"\n        A.id == B.a_id\"\"\")\n";
        let src = format!("{HDR}{body}");
        let tree = parse(&src);
        let models = extract_classes(&src, &tree, &DashMap::new()).0;
        let sk = &rel_of(&models[0], "b").string_kwargs[0];
        let m = &sk.mentions[1];
        let r = m.model_range;
        let line = src.lines().nth(r.start_line as usize).expect("line");
        assert_eq!(&line[r.start_col as usize..r.end_col as usize], "B");
    }

    // ── Alias matrix (E30 §11.2/11.3): plain vs aliased spellings give equal facts ──

    fn alias_matrix(
        imports: &str,
        mapped_column: &str,
        relationship: &str,
        fk: &str,
    ) -> Vec<Model> {
        let src = format!(
            "{imports}\nclass Base(DeclarativeBase):\n    pass\n\
             class User(Base):\n    __tablename__ = 'users'\n\
             \x20   id: Mapped[int] = {mapped_column}(primary_key=True)\n\
             \x20   posts: Mapped[list['Post']] = {relationship}(back_populates='author')\n\
             class Post(Base):\n    __tablename__ = 'posts'\n\
             \x20   id: Mapped[int] = {mapped_column}(primary_key=True)\n\
             \x20   author_id: Mapped[int] = {mapped_column}({fk}('users.id'))\n\
             \x20   author: Mapped['User'] = {relationship}(back_populates='posts')\n"
        );
        let tree = parse(&src);
        let mut models = extract(&src, &tree);
        models.sort_by(|a, b| a.name.cmp(&b.name));
        models
    }

    #[test]
    fn alias_matrix_spellings_yield_the_same_models() {
        let plain = alias_matrix(
            "from sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship",
            "mapped_column",
            "relationship",
            "ForeignKey",
        );
        let variants = [
            // row 2: `import sqlalchemy.orm as orm`
            alias_matrix(
                "import sqlalchemy.orm as orm\nfrom sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import DeclarativeBase, Mapped",
                "orm.mapped_column",
                "orm.relationship",
                "ForeignKey",
            ),
            // row 4: `sa.orm.relationship`
            alias_matrix(
                "import sqlalchemy as sa\nfrom sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import DeclarativeBase, Mapped",
                "sa.orm.mapped_column",
                "sa.orm.relationship",
                "sa.ForeignKey",
            ),
            // aliased from-imports, both directions of the bidirectional pair
            alias_matrix(
                "from sqlalchemy import ForeignKey as FK\nfrom sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column as mc, relationship as rel",
                "mc",
                "rel",
                "FK",
            ),
        ];
        for (i, models) in variants.iter().enumerate() {
            assert_eq!(models.len(), 2, "variant {i}");
            for (p, m) in plain.iter().zip(models) {
                assert_eq!(p.name, m.name, "variant {i}");
                assert_eq!(p.table_name, m.table_name, "variant {i}");
                assert!(
                    m.columns.get("id").is_some_and(|c| c.args.primary_key),
                    "variant {i}: {} id is a primary key",
                    m.name
                );
                let (pr, mr): (Vec<_>, Vec<_>) = (
                    p.relationships.values().collect(),
                    m.relationships.values().collect(),
                );
                assert_eq!(pr.len(), 1);
                assert_eq!(mr.len(), 1, "variant {i}: {} relationship", m.name);
                assert_eq!(pr[0].target_model, mr[0].target_model, "variant {i}");
                assert_eq!(pr[0].back_populates, mr[0].back_populates, "variant {i}");
                assert!(mr[0].back_populates.is_some());
            }
        }
        // The aliased FK on Post still resolves to the users table.
        let post = variants[2].iter().find(|m| m.name == "Post").expect("Post");
        assert!(
            post.columns
                .get("author_id")
                .is_some_and(|c| c.foreign_key.as_ref().is_some_and(|f| f.table == "users"))
        );
    }

    #[test]
    fn bases_imported_under_an_alias_are_stored_by_original_name() {
        let src = "from sqlalchemy.orm import Mapped, mapped_column\n\
            from .mixins import IdMixin as IdM\nfrom .models import Base as SuperBase\n\
            class Local:\n    x: Mapped[int] = mapped_column()\n\
            class User(IdM, Local, SuperBase):\n    __tablename__ = 'users'\n\
            class Child(IdM):\n    y: Mapped[int] = mapped_column()\n";
        let tree = parse(src);
        let (models, mixins) = extract_classes(src, &tree, &DashMap::new());
        let user = models.iter().find(|m| m.name == "User").expect("User");
        assert_eq!(user.bases, ["IdMixin", "Local", "Base"]);
        let child = mixins.iter().find(|m| m.name == "Child").expect("Child");
        assert_eq!(child.bases, ["IdMixin"]);
    }

    #[test]
    fn string_expression_tokenizer_reads_unicode_identifiers_and_escaped_strings() {
        let ms = tokenize_mentions("Post.prénom == 'a\\'b' and Ünï.x_1", (0, 0));
        let heads: Vec<(&str, Option<&str>)> = ms
            .iter()
            .map(|m| (m.model.as_str(), m.attr.as_deref()))
            .collect();
        assert_eq!(
            heads,
            [
                ("Post", Some("prénom")),
                ("and", None),
                ("Ünï", Some("x_1"))
            ]
        );
        // Byte columns: `prénom` spans 7 bytes, starting after `Post.`.
        let r = ms[0].attr_range.expect("attr range");
        assert_eq!((r.start_col, r.end_col), (5, 12));
    }

    #[test]
    fn trailing_comment_becomes_column_doc_unless_doc_is_given() {
        let body = "\nclass A(Base):\n    __tablename__ = \"a\"\n\
            \x20   id: Mapped[int] = mapped_column(primary_key=True)  # the primary key\n\
            \x20   name: Mapped[str] = mapped_column(doc=\"explicit\")  # ignored\n\
            \x20   tag: Mapped[str] = mapped_column()  # noqa: E501\n\
            \x20   # standalone\n\
            \x20   other: Mapped[str] = mapped_column()\n";
        let src = format!("{HDR}{body}");
        let tree = parse(&src);
        let models = extract(&src, &tree);
        let a = &models[0];
        assert_eq!(a.columns["id"].doc.as_deref(), Some("the primary key"));
        assert_eq!(a.columns["name"].doc.as_deref(), Some("explicit"));
        assert_eq!(a.columns["tag"].doc, None);
        assert_eq!(a.columns["other"].doc, None);
    }

    #[test]
    fn cross_file_alias_foreign_key_range_points_at_the_column() {
        let alias_src = "from typing import Annotated\nfrom sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import mapped_column\n\n\n\nGhostFk = Annotated[int, mapped_column(ForeignKey(\"ghosts.id\"))]\n";
        let globals: DashMap<String, AliasDef> = DashMap::new();
        for (k, v) in extract_annotated_aliases(alias_src, &parse(alias_src)) {
            globals.insert(k, v);
        }
        let src = "from sqlalchemy.orm import DeclarativeBase, Mapped\nfrom aliases import GhostFk\nclass Base(DeclarativeBase):\n    pass\nclass Post(Base):\n    __tablename__ = \"posts\"\n    ghost_ref: Mapped[GhostFk]\n";
        let models = extract_with(src, &globals);
        let col = &models[0].columns["ghost_ref"];
        let fk = col.foreign_key.as_ref().expect("fk from alias");
        assert_eq!(fk.table, "ghosts");
        assert_eq!(fk.range.start_line, 6, "alias file's line 6 must not leak");
        assert_eq!(fk.range, col.name_range);
    }
}
