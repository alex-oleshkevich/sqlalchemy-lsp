#![allow(dead_code)]

use std::collections::HashMap;

use dashmap::DashMap;
use tree_sitter::{Node, Tree};

use super::python::{node_text, ts_range};
use crate::model::types::{
    Attributes, Column, ColumnArgs, ForeignKeyRef, MappedType, Mixin, Model, Range, Relationship,
    StringFkRef, TableArg,
};

// ── Symbol table ─────────────────────────────────────────────────────────────

/// Where a local name was imported from.
#[derive(Clone, Debug)]
pub struct Binding {
    pub module: String,
    pub name: String,
}

/// Per-file import/alias table built before the class walk.
/// REQ-EXTRACT-07: resolves every alias to its canonical (module, name).
#[derive(Default, Debug)]
pub struct SymbolTable {
    /// local_name → canonical binding (from `import X as Y` or `from M import X as Y`)
    pub bindings: HashMap<String, Binding>,
    /// local_name → module path (from `import M as X` or `import M.sub as X`)
    pub module_aliases: HashMap<String, String>,
    /// modules from `from M import *`
    pub star_imports: Vec<String>,
    /// Type alias name → column args extracted from `X = Annotated[T, mapped_column(...)]`
    pub annotated_column_args: HashMap<String, ColumnArgs>,
}

impl SymbolTable {
    /// Resolve a local name or dotted path to `"module.name"`, or `None` if unknown.
    pub fn resolve(&self, name: &str) -> Option<String> {
        if let Some(b) = self.bindings.get(name) {
            return Some(format!("{}.{}", b.module, b.name));
        }
        if let Some(dot) = name.find('.') {
            let prefix = &name[..dot];
            let rest = &name[dot + 1..];
            if let Some(module_path) = self.module_aliases.get(prefix) {
                return Some(format!("{}.{}", module_path, rest));
            }
            // `from sqlalchemy import orm` binds a submodule: `orm.mapped_column`
            if let Some(b) = self.bindings.get(prefix) {
                return Some(format!("{}.{}.{}", b.module, b.name, rest));
            }
        }
        for m in &self.star_imports {
            if is_known_sa_export(m, name) {
                return Some(format!("{}.{}", m, name));
            }
        }
        None
    }

    pub fn is_relationship(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some(
                "sqlalchemy.orm.relationship"
                    | "sqlalchemy.orm.relation"
                    | "sqlalchemy.relationship"
            )
        )
    }

    pub fn is_mapped_column(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some("sqlalchemy.orm.mapped_column" | "sqlalchemy.mapped_column")
        )
    }

    pub fn is_column(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some("sqlalchemy.Column" | "sqlalchemy.schema.Column")
        )
    }

    pub fn is_foreign_key(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some(
                "sqlalchemy.ForeignKey"
                    | "sqlalchemy.orm.ForeignKey"
                    | "sqlalchemy.sql.schema.ForeignKey"
            )
        )
    }

    pub fn is_sa_abstract_base(&self, local: &str) -> bool {
        matches!(
            self.resolve(local).as_deref(),
            Some(
                "sqlalchemy.orm.DeclarativeBase"
                    | "sqlalchemy.orm.DeclarativeBaseNoMeta"
                    | "sqlalchemy.orm.MappedAsDataclass"
                    | "sqlalchemy.ext.declarative.DeclarativeBase"
            )
        )
    }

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
                | "mapped_column"
                | "Mapped"
                | "DeclarativeBase"
                | "DeclarativeBaseNoMeta"
                | "MappedAsDataclass"
                | "registry"
                | "Session"
        ),
        "typing" => matches!(name, "Optional" | "List" | "Union" | "Annotated" | "Any"),
        _ => false,
    }
}

// ── Symbol table construction ─────────────────────────────────────────────────

pub fn build_symbol_table(root: Node, source: &[u8]) -> SymbolTable {
    let mut st = SymbolTable::default();
    walk_for_imports(root, source, &mut st);
    st
}

fn walk_for_imports(node: Node, source: &[u8], st: &mut SymbolTable) {
    match node.kind() {
        "import_statement" => handle_import(node, source, st),
        "import_from_statement" => handle_from_import(node, source, st),
        // Recurse into containers (covers TYPE_CHECKING blocks)
        "if_statement" | "block" | "module" => {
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
                    st.bindings.insert(
                        local,
                        Binding {
                            module: module.clone(),
                            name: orig,
                        },
                    );
                }
            }
            "dotted_name" => {
                let name = node_text(child, source).to_string();
                st.bindings.insert(
                    name.clone(),
                    Binding {
                        module: module.clone(),
                        name,
                    },
                );
            }
            _ => {}
        }
    }
}

// ── Base class registry ───────────────────────────────────────────────────────

#[derive(Default)]
pub struct BaseRegistry {
    pub base_names: Vec<String>,
}

impl BaseRegistry {
    pub fn register(&mut self, name: &str) {
        if !self.base_names.contains(&name.to_string()) {
            self.base_names.push(name.to_string());
        }
    }

    pub fn is_base(&self, class_name: &str) -> bool {
        self.base_names.iter().any(|b| b == class_name)
    }
}

/// Scan module-level assignments for `X = Annotated[T, mapped_column(...)]` and populate
/// `sym.annotated_column_args` so columns declared as `id: Mapped[X]` (no RHS) resolve
/// their column metadata (primary_key, nullable, etc.) from the alias definition.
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
        let args = if let Some(mc_args) = find_mapped_column_call_in_subtree(right, source, st) {
            Some(parse_mapped_column_args(&mc_args, source, st).0)
        } else {
            // `Annotated[OtherAlias, ...]` inherits the inner alias's column args
            right.child_by_field_name("subscript").and_then(|inner| {
                st.annotated_column_args
                    .get(node_text(inner, source))
                    .cloned()
            })
        };
        if let Some(col_args) = args {
            st.annotated_column_args.insert(name, col_args);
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

/// Returns true if `name` is a bare or qualified reference to `typing.Annotated`.
fn is_annotated_name(name: &str, sym: &SymbolTable) -> bool {
    matches!(sym.resolve(name).as_deref(), Some("typing.Annotated"))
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
        if func_name == "mapped_column" || sym.is_mapped_column(func_name) {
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
pub fn extract_annotated_aliases(source: &str, tree: &Tree) -> HashMap<String, ColumnArgs> {
    let bytes = source.as_bytes();
    let root = tree.root_node();
    let mut sym = build_symbol_table(root, bytes);
    collect_annotated_aliases(root, bytes, &mut sym);
    sym.annotated_column_args
}

/// Extract the file's mapped models and the table-less classes (mixins, abstract bases) whose
/// attributes models in other files inherit.
pub fn extract_classes(
    source: &str,
    tree: &Tree,
    global_aliases: &DashMap<String, ColumnArgs>,
) -> (Vec<Model>, Vec<Mixin>) {
    let bytes = source.as_bytes();
    let root = tree.root_node();

    let mut sym = build_symbol_table(root, bytes);
    collect_annotated_aliases(root, bytes, &mut sym);

    // For imported names not resolved locally, fall back to the global alias index.
    // This handles `from common import UUIDPk` where UUIDPk is defined in another file.
    for name in sym.bindings.keys().cloned().collect::<Vec<_>>() {
        if let Some(args) = global_aliases.get(&name) {
            sym.annotated_column_args
                .entry(name)
                .or_insert_with(|| args.clone());
        }
    }

    // First pass: collect declarative bases defined in this file
    let mut bases = BaseRegistry::default();
    let mut c = root.walk();
    for node in root.named_children(&mut c) {
        if node.kind() == "class_definition" {
            let name = node
                .child_by_field_name("name")
                .map(|n| node_text(n, bytes))
                .unwrap_or("");
            if class_is_declarative_base(&node, bytes, &sym) {
                bases.register(name);
            }
        }
    }

    let mut local = LocalClasses::new();
    let mut c = root.walk();
    for node in root.named_children(&mut c) {
        if let Some(n) = node
            .child_by_field_name("name")
            .filter(|_| node.kind() == "class_definition")
        {
            local.insert(node_text(n, bytes).to_string(), node);
        }
    }

    // Second pass: extract ORM models and the table-less classes they may inherit from
    let mut models = Vec::new();
    let mut mixins = Vec::new();
    let mut c = root.walk();
    for node in root.named_children(&mut c) {
        if node.kind() == "class_definition" {
            if let Some(model) = try_extract_model(&node, bytes, &sym, &bases, &local) {
                models.push(model);
            } else if let Some(mixin) = try_extract_mixin(&node, bytes, &sym, &local) {
                mixins.push(mixin);
            }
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
        let dataclass_mixin =
            sym.resolve(text).as_deref() == Some("sqlalchemy.orm.MappedAsDataclass");
        if sym.is_sa_abstract_base(text) && (sole_base || !dataclass_mixin) {
            return true;
        }
    }
    false
}

fn class_is_model(class_node: &Node, source: &[u8], bases: &BaseRegistry) -> bool {
    if class_body_has_tablename(class_node, source) {
        return true;
    }
    let Some(args) = class_node.child_by_field_name("superclasses") else {
        return false;
    };
    let mut c = args.walk();
    for base_node in args.named_children(&mut c) {
        if bases.is_base(node_text(base_node, source)) {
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

// ── Model extraction ──────────────────────────────────────────────────────────

/// Class names defined at module level, for resolving same-file bases.
type LocalClasses<'tree> = HashMap<String, Node<'tree>>;

fn try_extract_model(
    class_node: &Node,
    source: &[u8],
    sym: &SymbolTable,
    bases: &BaseRegistry,
    local: &LocalClasses,
) -> Option<Model> {
    let name_node = class_node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();

    if class_is_declarative_base(class_node, source, sym) {
        return None;
    }
    if !class_is_model(class_node, source, bases) {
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
    );

    Some(Model {
        name,
        table_name: members.table_name,
        bases: bases_list,
        inherited: Default::default(),
        columns: members.columns,
        relationships: members.relationships,
        table_args: members.table_args,
        duplicate_columns: members.duplicate_columns,
        docstring: members.docstring,
        name_range: ts_range(name_node),
        full_range: ts_range(*class_node),
        schema: None,
        declarative_root: None,
        has_repr: false,
        methods: Vec::new(),
        association_proxies: Vec::new(),
    })
}

/// A top-level class that owns no table but declares columns or relationships (or is marked
/// `__abstract__`), with its same-file ancestors' attributes merged in.
fn try_extract_mixin(
    class_node: &Node,
    source: &[u8],
    sym: &SymbolTable,
    local: &LocalClasses,
) -> Option<Mixin> {
    let name = node_text(class_node.child_by_field_name("name")?, source).to_string();
    let mut members = extract_members(&class_node.child_by_field_name("body")?, source, sym);
    let bases = extract_base_names(class_node, source);
    inherit_members(
        &bases,
        local,
        source,
        sym,
        &mut members,
        &mut vec![name.clone()],
    );
    if members.columns.is_empty() && members.relationships.is_empty() && !members.is_abstract {
        return None;
    }
    Some(Mixin {
        name,
        bases,
        attributes: Attributes {
            columns: members.columns,
            relationships: members.relationships,
        },
    })
}

/// Everything a single class body declares.
#[derive(Default)]
struct Members {
    table_name: Option<String>,
    table_args: Vec<TableArg>,
    columns: HashMap<String, Column>,
    relationships: HashMap<String, Relationship>,
    duplicate_columns: Vec<(String, Range)>,
    docstring: Option<String>,
    is_abstract: bool,
}

fn extract_members(body: &Node, source: &[u8], sym: &SymbolTable) -> Members {
    let mut m = Members::default();
    let mut first_stmt = true;

    let mut c = body.walk();
    for outer in body.named_children(&mut c) {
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
        if stmt.child_by_field_name("type").is_some() {
            // Annotated assignment: column or relationship
            if let Some(rel) = try_extract_relationship(&stmt, source, sym) {
                m.relationships.insert(rel.name.clone(), rel);
            } else if let Some(col) = try_extract_column(&stmt, source, sym) {
                insert_column(&mut m, col);
            }
        } else {
            // Plain assignment: dunder attributes / `x = Column(...)`
            let lhs = stmt
                .child_by_field_name("left")
                .map(|n| node_text(n, source))
                .unwrap_or("");
            let rhs = stmt.child_by_field_name("right");
            if let Some(tn) = try_extract_tablename(&stmt, source) {
                m.table_name = Some(tn);
            } else if let Some(args) = try_extract_table_args(&stmt, source) {
                m.table_args = args;
            } else if lhs == "__abstract__" {
                m.is_abstract = rhs.is_some_and(|r| node_text(r, source) == "True");
            } else if lhs == "__table__" {
                if let Some(table) = rhs.filter(|r| r.kind() == "call") {
                    extract_imperative_table(&table, source, sym, &mut m);
                }
            } else if lhs == "__mapper_args__" {
                if let Some(dict) = rhs {
                    mark_mapper_primary_keys(&dict, source, &mut m);
                }
            } else if let Some(col) = try_extract_classic_column(&stmt, source, sym) {
                insert_column(&mut m, col);
            }
        }
    }
    m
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
            m.table_name = Some(strip_string_quotes(node_text(arg, source)).to_string());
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
        let (args, foreign_key) = parse_mapped_column_args(&col_args, source, sym);
        insert_column(
            m,
            Column {
                name: strip_string_quotes(node_text(name_node, source)).to_string(),
                key: None,
                mapped_type: MappedType::Unknown("Column".to_string()),
                args,
                foreign_key,
                doc: None,
                name_range: ts_range(name_node),
                full_range: ts_range(arg),
                sql_type: None,
                comment: None,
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
            .map(|n| node_text(n, source));
        if key.map(strip_string_quotes) != Some("primary_key") {
            continue;
        }
        let Some(list) = pair.child_by_field_name("value") else {
            continue;
        };
        let mut lc = list.walk();
        for item in list.named_children(&mut lc) {
            let col = strip_string_quotes(node_text(item, source));
            if let Some(col) = m.columns.get_mut(col) {
                col.args.primary_key = true;
            }
        }
    }
}

/// Merges columns and relationships declared on same-file bases that do not own a table
/// (mixins, `__abstract__` classes, a shared `Base`), walking up their ancestors. A base with its
/// own `__tablename__` is joined-table inheritance: the child declares its own key.
/// Bases imported from other files are linked in pass 2 (`WorkspaceState::link_inheritance`).
fn inherit_members(
    base_names: &[String],
    local: &LocalClasses,
    source: &[u8],
    sym: &SymbolTable,
    into: &mut Members,
    seen: &mut Vec<String>,
) {
    for base in base_names {
        if seen.contains(base) {
            continue;
        }
        let Some(base_node) = local.get(base) else {
            continue;
        };
        seen.push(base.clone());
        let Some(body) = base_node.child_by_field_name("body") else {
            continue;
        };
        let inherited = extract_members(&body, source, sym);
        if inherited.table_name.is_some() {
            continue;
        }
        for (k, v) in inherited.columns {
            into.columns.entry(k).or_insert(v);
        }
        for (k, v) in inherited.relationships {
            into.relationships.entry(k).or_insert(v);
        }
        inherit_members(
            &extract_base_names(base_node, source),
            local,
            source,
            sym,
            into,
            seen,
        );
    }
}

/// Unwrap an `expression_statement` node to its inner expression.
/// In tree-sitter-python 0.25, assignments and other expressions are always
/// wrapped in an `expression_statement` container node.
fn unwrap_expr_stmt(node: Node) -> Node {
    if node.kind() == "expression_statement" {
        node.named_child(0).unwrap_or(node)
    } else {
        node
    }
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

fn extract_docstring(stmt: &Node, source: &[u8]) -> Option<String> {
    let expr = stmt.named_child(0)?;
    if expr.kind() == "string" {
        return Some(strip_string_quotes(node_text(expr, source)).to_string());
    }
    None
}

fn strip_string_quotes(s: &str) -> &str {
    for delim in &["\"\"\"", "'''"] {
        if s.starts_with(delim) && s.ends_with(delim) {
            return s[delim.len()..s.len() - delim.len()].trim();
        }
    }
    s.trim_matches('"').trim_matches('\'')
}

// ── __tablename__ and __table_args__ ─────────────────────────────────────────

fn try_extract_tablename(assign: &Node, source: &[u8]) -> Option<String> {
    let lhs = assign.child_by_field_name("left")?;
    if node_text(lhs, source) != "__tablename__" {
        return None;
    }
    let rhs = assign.child_by_field_name("right")?;
    Some(strip_string_quotes(node_text(rhs, source)).to_string())
}

fn try_extract_table_args(assign: &Node, source: &[u8]) -> Option<Vec<TableArg>> {
    let lhs = assign.child_by_field_name("left")?;
    if node_text(lhs, source) != "__table_args__" {
        return None;
    }
    let rhs = assign.child_by_field_name("right")?;
    Some(parse_table_args(&rhs, source))
}

fn parse_table_args(node: &Node, source: &[u8]) -> Vec<TableArg> {
    let mut args = Vec::new();
    match node.kind() {
        "tuple" => {
            let mut c = node.walk();
            for item in node.named_children(&mut c) {
                if item.kind() == "call" {
                    if let Some(arg) = parse_constraint_call(&item, source) {
                        args.push(arg);
                    }
                }
            }
        }
        "call" => {
            if let Some(arg) = parse_constraint_call(node, source) {
                args.push(arg);
            }
        }
        _ => {}
    }
    args
}

fn parse_constraint_call(call: &Node, source: &[u8]) -> Option<TableArg> {
    let func = call.child_by_field_name("function")?;
    let kind = node_text(func, source);
    if !matches!(
        kind,
        "UniqueConstraint" | "Index" | "PrimaryKeyConstraint" | "CheckConstraint"
    ) {
        return None;
    }
    let full_range = ts_range(*call);
    let args_node = call.child_by_field_name("arguments")?;
    let mut column_names = Vec::new();
    let mut column_ranges = Vec::new();
    let mut name: Option<String> = None;
    let mut c = args_node.walk();
    for arg in args_node.named_children(&mut c) {
        if arg.kind() == "string" {
            let col = strip_string_quotes(node_text(arg, source)).to_string();
            column_ranges.push(ts_range(arg));
            column_names.push(col);
        } else if arg.kind() == "keyword_argument" {
            let key = arg
                .child_by_field_name("name")
                .map(|n| node_text(n, source))
                .unwrap_or("");
            if key == "name" {
                let val = arg
                    .child_by_field_name("value")
                    .map(|n| node_text(n, source))
                    .unwrap_or("");
                name = Some(strip_string_quotes(val).to_string());
            }
        }
    }
    Some(TableArg {
        kind: kind.to_string(),
        columns: column_names,
        column_ranges,
        full_range,
        name,
        name_range: None,
        referred_columns: Vec::new(),
    })
}

// ── Relationship extraction ───────────────────────────────────────────────────

fn try_extract_relationship(
    assign: &Node,
    source: &[u8],
    sym: &SymbolTable,
) -> Option<Relationship> {
    let name_node = assign.child_by_field_name("left")?;
    let name = node_text(name_node, source).to_string();
    let name_range = ts_range(name_node);

    let rhs = assign.child_by_field_name("right")?;
    if rhs.kind() != "call" {
        return None;
    }
    let func = rhs.child_by_field_name("function")?;
    let func_name = node_text(func, source);

    if !sym.is_relationship(func_name) && func_name != "relationship" {
        return None;
    }

    let annotation = assign.child_by_field_name("type")?;
    let ann_text = node_text(annotation, source);
    let mapped_type = match parse_mapped_type(ann_text, sym) {
        MappedType::Unknown(t) => keyed_collection_value(&t)
            .map(|v| MappedType::List(v.to_string()))
            .unwrap_or(MappedType::Unknown(t)),
        other => other,
    };
    let is_list = matches!(&mapped_type, MappedType::List(_));

    let args_node = rhs.child_by_field_name("arguments")?;
    let RelArgs {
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
    } = parse_relationship_args(&args_node, source);

    let annotation_target = extract_model_from_mapped_type(&mapped_type);
    let target_model = target
        .or_else(|| annotation_target.clone())
        .unwrap_or_default();

    Some(Relationship {
        name,
        target_model,
        explicit_target,
        annotation_target,
        back_populates,
        lazy,
        uselist,
        secondary,
        cascade,
        is_list,
        backref,
        remote_side,
        has_foreign_keys,
        string_fk_refs,
        viewonly,
        name_range,
        full_range: ts_range(*assign),
        target_range,
        back_populates_range,
        cascade_range,
        primaryjoin: None,
        secondaryjoin: None,
        order_by: None,
        origin: None,
    })
}

fn extract_model_from_mapped_type(mt: &MappedType) -> Option<String> {
    match mt {
        MappedType::List(name) | MappedType::ForwardRef(name) | MappedType::Unknown(name) => {
            Some(name.clone())
        }
        MappedType::Optional(inner) => extract_model_from_mapped_type(inner),
        _ => None,
    }
}

/// The model in a keyed collection annotation — `dict[str, "Item"]`, `typing.Mapping[...]` —
/// used with `collection_class=attribute_keyed_dict(...)`.
fn keyed_collection_value(annotation: &str) -> Option<&str> {
    let inner = strip_generic_wrapper(annotation, &["dict", "Dict", "Mapping", "MutableMapping"])?;
    let value = &inner[find_top_level_comma(inner)? + 1..];
    Some(strip_quotes(value.trim()))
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
}

fn parse_relationship_args(args: &Node, source: &[u8]) -> RelArgs {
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
                let t = strip_string_quotes(node_text(arg, source)).to_string();
                target_range = Some(ts_range(arg));
                target = Some(t);
                positional += 1;
            }
            "identifier" if positional == 0 => {
                target = Some(node_text(arg, source).to_string());
                target_range = Some(ts_range(arg));
                positional += 1;
            }
            _ => {
                if arg.kind() != "keyword_argument" {
                    positional += 1;
                }
            }
        }
    }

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
    }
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

/// SQLAlchemy 1.x style: `x = Column(...)` with no `Mapped[]` annotation.
fn try_extract_classic_column(assign: &Node, source: &[u8], sym: &SymbolTable) -> Option<Column> {
    let name_node = assign.child_by_field_name("left")?;
    let name = node_text(name_node, source);
    if name_node.kind() != "identifier" || name.starts_with("__") {
        return None;
    }
    let rhs = assign
        .child_by_field_name("right")
        .filter(|r| r.kind() == "call")?;
    let func_name = node_text(rhs.child_by_field_name("function")?, source);
    if !sym.is_column(func_name) {
        return None;
    }
    let (args, foreign_key) = rhs
        .child_by_field_name("arguments")
        .map(|a| parse_mapped_column_args(&a, source, sym))
        .unwrap_or_default();
    Some(Column {
        name: name.to_string(),
        key: None,
        mapped_type: MappedType::Unknown("Column".to_string()),
        args,
        foreign_key,
        doc: None,
        name_range: ts_range(name_node),
        full_range: ts_range(*assign),
        sql_type: None,
        comment: None,
        annotated: false,
        origin: None,
    })
}

fn try_extract_column(assign: &Node, source: &[u8], sym: &SymbolTable) -> Option<Column> {
    let name_node = assign.child_by_field_name("left")?;
    let name = node_text(name_node, source);
    if name.starts_with("__") {
        return None;
    }
    let name_range = ts_range(name_node);
    let full_range = ts_range(*assign);

    let annotation = assign.child_by_field_name("type")?;
    let ann_text = node_text(annotation, source);
    let mapped_type = parse_mapped_type(ann_text, sym);

    let (mut args, fk) = match assign.child_by_field_name("right") {
        Some(rhs) if rhs.kind() == "call" => {
            let func_name = rhs
                .child_by_field_name("function")
                .map(|n| node_text(n, source))
                .unwrap_or("");
            if sym.is_mapped_column(func_name) || func_name == "mapped_column" {
                let (rhs_args, fk) = rhs
                    .child_by_field_name("arguments")
                    .map(|a| parse_mapped_column_args(&a, source, sym))
                    .unwrap_or_default();
                // SQLAlchemy merges `Mapped[Alias] = mapped_column(...)` with the alias's own
                // `mapped_column(...)`; the RHS wins where it sets a value.
                match sym
                    .annotated_column_args
                    .get(strip_mapped_wrapper(ann_text).trim())
                {
                    Some(alias_args) => (rhs_args.over(alias_args), fk),
                    None => (rhs_args, fk),
                }
            } else {
                (ColumnArgs::default(), None)
            }
        }
        _ => {
            // No RHS or non-call RHS: look for mapped_column metadata in the annotation itself
            // (handles `id: Mapped[Annotated[T, mapped_column(...)]]` inline)
            // or fall back to the type-alias table (handles `id: Mapped[UUIDPk]` where
            // `UUIDPk = Annotated[T, mapped_column(...)]` is a module-level alias).
            if let Some(mc_args) = find_mapped_column_call_in_subtree(annotation, source, sym) {
                parse_mapped_column_args(&mc_args, source, sym)
            } else {
                let inner = strip_mapped_wrapper(ann_text).trim();
                let mut alias_args = sym
                    .annotated_column_args
                    .get(inner)
                    .cloned()
                    .unwrap_or_default();
                alias_args.unresolved_alias = !sym.annotated_column_args.contains_key(inner)
                    && is_imported_alias_candidate(inner, sym);
                (alias_args, None)
            }
        }
    };

    args.nullable = infer_nullable(&mapped_type, args.nullable);

    Some(Column {
        name: name.to_string(),
        key: None,
        mapped_type,
        args,
        foreign_key: fk,
        doc: None,
        name_range,
        full_range,
        sql_type: None,
        comment: None,
        annotated: false,
        origin: None,
    })
}

/// Stdlib modules whose imported names are plain column types, never `Annotated` aliases.
const STDLIB_TYPE_MODULES: &[&str] = &[
    "typing",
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

fn parse_mapped_column_args(
    args: &Node,
    source: &[u8],
    sym: &SymbolTable,
) -> (ColumnArgs, Option<ForeignKeyRef>) {
    let mut ca = ColumnArgs::default();
    let mut fk: Option<ForeignKeyRef> = None;

    let mut c = args.walk();
    for arg in args.named_children(&mut c) {
        match arg.kind() {
            "keyword_argument" => {
                let key = arg
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source))
                    .unwrap_or("");
                let val = arg
                    .child_by_field_name("value")
                    .map(|n| node_text(n, source))
                    .unwrap_or("");
                match key {
                    "primary_key" => ca.primary_key = val == "True",
                    "nullable" => {
                        ca.nullable = val == "True";
                        match val {
                            "False" => ca.explicit_nullable_false = true,
                            "True" => ca.explicit_nullable_true = true,
                            _ => {}
                        }
                    }
                    "unique" => ca.unique = val == "True",
                    "index" => ca.index = val == "True",
                    "default" => ca.default = Some(val.to_string()),
                    "server_default" => ca.server_default = Some(val.to_string()),
                    _ => {}
                }
            }
            "call" => {
                let func_name = arg
                    .child_by_field_name("function")
                    .map(|n| node_text(n, source))
                    .unwrap_or("");
                if sym.is_foreign_key(func_name) || func_name == "ForeignKey" {
                    if let Some(fkr) = parse_foreign_key(&arg, source) {
                        fk = Some(fkr);
                    }
                }
            }
            _ => {}
        }
    }
    (ca, fk)
}

fn parse_foreign_key(fk_call: &Node, source: &[u8]) -> Option<ForeignKeyRef> {
    let args = fk_call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let first = args.named_children(&mut c).next()?;
    let raw = node_text(first, source);
    let raw_text = strip_string_quotes(raw);
    let dot = raw_text.rfind('.')?;
    let table = raw_text[..dot].to_string();
    let column = raw_text[dot + 1..].to_string();
    let range = ts_range(first);
    Some(ForeignKeyRef {
        table,
        column,
        raw_text: raw_text.to_string(),
        range,
    })
}

fn infer_nullable(mt: &MappedType, explicit: bool) -> bool {
    match mt {
        MappedType::Optional(_) => true,
        MappedType::Int
        | MappedType::Str
        | MappedType::Float
        | MappedType::Bool
        | MappedType::DateTime
        | MappedType::SqlType { .. } => false,
        _ => explicit,
    }
}

// ── Type annotation parsing ───────────────────────────────────────────────────

/// Parse a `Mapped[...]` annotation text into a `MappedType`.
pub fn parse_mapped_type(annotation: &str, sym: &SymbolTable) -> MappedType {
    let inner = strip_mapped_wrapper(annotation);
    parse_inner_type(inner.trim(), sym)
}

fn strip_mapped_wrapper(annotation: &str) -> &str {
    if let Some(open) = annotation.find('[') {
        let name = annotation[..open].trim();
        if name == "Mapped" || name.ends_with(".Mapped") {
            let close = annotation.rfind(']').unwrap_or(annotation.len());
            return &annotation[open + 1..close];
        }
    }
    annotation
}

pub fn parse_inner_type(type_str: &str, sym: &SymbolTable) -> MappedType {
    let s = type_str.trim();

    if let Some(inner) = strip_generic_wrapper(s, &["Optional", "Opt"]) {
        return MappedType::Optional(Box::new(parse_inner_type(inner, sym)));
    }
    if let Some(inner) = strip_union_none(s) {
        return MappedType::Optional(Box::new(parse_inner_type(inner, sym)));
    }
    if let Some(inner) = strip_generic_wrapper(s, &["List", "list"]) {
        let model = strip_quotes(inner.trim());
        return MappedType::List(model.to_string());
    }
    if let Some(inner) = strip_annotated(s, sym) {
        return parse_inner_type(inner, sym);
    }
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        let inner = strip_quotes(s);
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
            if let Some(paren) = s.find('(') {
                let type_name = &s[..paren];
                let args_text = &s[paren + 1..s.rfind(')').unwrap_or(s.len())];
                let type_args: Vec<String> = if args_text.trim().is_empty() {
                    vec![]
                } else {
                    args_text.split(',').map(|a| a.trim().to_string()).collect()
                };
                MappedType::SqlType {
                    name: type_name.to_string(),
                    args: type_args,
                }
            } else if SA_TYPE_NAMES.contains(&s) {
                MappedType::SqlType {
                    name: s.to_string(),
                    args: vec![],
                }
            } else if let Some(canonical) = sym.resolve(s) {
                let base = canonical.rsplit('.').next().unwrap_or(s);
                if SA_TYPE_NAMES.contains(&base) {
                    MappedType::SqlType {
                        name: base.to_string(),
                        args: vec![],
                    }
                } else {
                    MappedType::Unknown(s.to_string())
                }
            } else {
                MappedType::Unknown(s.to_string())
            }
        }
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
fn strip_generic_wrapper<'a>(s: &'a str, names: &[&str]) -> Option<&'a str> {
    let open = s.find('[')?;
    let head = s[..open].trim();
    let head = head.rsplit('.').next().unwrap_or(head);
    (names.contains(&head) && s.ends_with(']')).then(|| &s[open + 1..s.len() - 1])
}

fn strip_union_none(s: &str) -> Option<&str> {
    for suffix in &[" | None]", " | None"] {
        if let Some(idx) = s.rfind(suffix) {
            let remainder = &s[idx + suffix.len()..];
            if remainder.is_empty() || remainder == "]" {
                return Some(s[..idx].trim());
            }
        }
    }
    if let Some(rest) = s.strip_prefix("None | ") {
        return Some(rest.trim());
    }
    None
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

fn strip_quotes(s: &str) -> &str {
    s.trim_matches('"').trim_matches('\'')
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
        let global: DashMap<String, ColumnArgs> = DashMap::new();
        global.insert(
            "UUIDPk".to_string(),
            ColumnArgs {
                primary_key: true,
                ..ColumnArgs::default()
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
}
