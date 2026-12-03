//! File-level facts (E30 §5.12): declarative bases, legacy `query` API uses,
//! `import sqlalchemy as <alias>` aliases, Core `Table(...)` declarations and
//! attribute write sites. Stored per file by `WorkspaceState::update_facts`.

use std::collections::HashSet;

use tree_sitter::{Node, Tree};

use super::python::{dotted_halves, node_text, ts_range};
use crate::model::types::{
    CoreTable, CoreTableColumn, DeclarativeBaseFact, FileFacts, ForeignKeyRef,
};

/// Methods whose receiver attribute is a collection being mutated.
const WRITE_METHODS: [&str; 6] = ["append", "extend", "add", "remove", "discard", "insert"];

/// Extract the file-level facts of one parsed Python file.
pub fn extract_file_facts(source: &str, tree: &Tree) -> FileFacts {
    let src = source.as_bytes();
    let root = tree.root_node();

    let mut facts = FileFacts {
        declarative_bases: declarative_bases(root, src),
        ..FileFacts::default()
    };
    visit_all(root, src, &mut facts);
    facts
}

// ── Declarative bases (module level only) ────────────────────────────────────

fn declarative_bases(root: Node, src: &[u8]) -> Vec<DeclarativeBaseFact> {
    let mut classes = Vec::new();
    let mut assignments = Vec::new();
    collect_module_level(root, &mut classes, &mut assignments);

    // Module-level names bound to `MetaData(naming_convention=...)`.
    let nc_names: HashSet<&str> = assignments
        .iter()
        .filter_map(|assign| {
            let left = assign.child_by_field_name("left")?;
            let right = assign.child_by_field_name("right")?;
            (left.kind() == "identifier" && is_nc_metadata_call(right, src))
                .then(|| node_text(left, src))
        })
        .collect();

    let mut bases = Vec::new();

    for class in &classes {
        let Some(name) = class.child_by_field_name("name") else {
            continue;
        };
        let Some(supers) = class.child_by_field_name("superclasses") else {
            continue;
        };
        let mut c = supers.walk();
        let is_base = supers.named_children(&mut c).any(|sup| {
            matches!(
                callee_name(sup, src),
                "DeclarativeBase" | "DeclarativeBaseNoMeta"
            )
        });
        if is_base {
            bases.push(DeclarativeBaseFact {
                name: node_text(name, src).to_string(),
                legacy_call: false,
                naming_convention: class_declares_naming_convention(*class, src, &nc_names),
                has_repr: class_defines_repr(*class, src),
                range: ts_range(name),
            });
        }
    }

    for assign in &assignments {
        let (Some(left), Some(right)) = (
            assign.child_by_field_name("left"),
            assign.child_by_field_name("right"),
        ) else {
            continue;
        };
        if left.kind() != "identifier" || right.kind() != "call" {
            continue;
        }
        let Some(func) = right.child_by_field_name("function") else {
            continue;
        };
        // `X = declarative_base(...)` (legacy) or `X = registry(...).generate_base()`.
        let (legacy_call, config) = match callee_name(func, src) {
            "declarative_base" => (true, right),
            "generate_base" => match func.child_by_field_name("object") {
                Some(reg)
                    if reg.kind() == "call"
                        && reg
                            .child_by_field_name("function")
                            .is_some_and(|f| callee_name(f, src) == "registry") =>
                {
                    (false, reg)
                }
                _ => continue,
            },
            _ => continue,
        };
        bases.push(DeclarativeBaseFact {
            name: node_text(left, src).to_string(),
            legacy_call,
            naming_convention: passes_nc_metadata(config, src, &nc_names),
            has_repr: false,
            range: ts_range(left),
        });
    }

    bases
}

/// Collects module-level class definitions and assignments, descending through
/// `if`/`try`/`with` blocks but not into function or class bodies.
fn collect_module_level<'t>(
    node: Node<'t>,
    classes: &mut Vec<Node<'t>>,
    assignments: &mut Vec<Node<'t>>,
) {
    match node.kind() {
        "function_definition" => return,
        "class_definition" => {
            classes.push(node);
            return;
        }
        "assignment" => assignments.push(node),
        _ => {}
    }
    let mut c = node.walk();
    for child in node.children(&mut c) {
        collect_module_level(child, classes, assignments);
    }
}

/// True when the class body defines `def __repr__` (decorated or not).
fn class_defines_repr(class: Node, src: &[u8]) -> bool {
    let Some(body) = class.child_by_field_name("body") else {
        return false;
    };
    let mut c = body.walk();
    body.named_children(&mut c).any(|stmt| {
        let def = if stmt.kind() == "decorated_definition" {
            stmt.child_by_field_name("definition")
        } else {
            Some(stmt)
        };
        def.filter(|d| d.kind() == "function_definition")
            .is_some_and(|d| field_text(d, "name", src) == "__repr__")
    })
}

fn class_declares_naming_convention(class: Node, src: &[u8], nc: &HashSet<&str>) -> bool {
    let Some(body) = class.child_by_field_name("body") else {
        return false;
    };
    let mut c = body.walk();
    for stmt in body.named_children(&mut c) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(assign) = stmt.named_child(0) else {
            continue;
        };
        if assign.kind() != "assignment" || field_text(assign, "left", src) != "metadata" {
            continue;
        }
        let Some(value) = assign.child_by_field_name("right") else {
            continue;
        };
        if is_nc_value(value, src, nc) {
            return true;
        }
    }
    false
}

/// True when the call's `metadata=` argument is an NC `MetaData(...)` or a module-level NC name.
fn passes_nc_metadata(call: Node, src: &[u8], nc: &HashSet<&str>) -> bool {
    kwarg_value(call, "metadata", src).is_some_and(|value| is_nc_value(value, src, nc))
}

fn is_nc_value(value: Node, src: &[u8], nc: &HashSet<&str>) -> bool {
    is_nc_metadata_call(value, src)
        || (value.kind() == "identifier" && nc.contains(node_text(value, src)))
}

fn is_nc_metadata_call(node: Node, src: &[u8]) -> bool {
    node.kind() == "call"
        && node
            .child_by_field_name("function")
            .is_some_and(|f| callee_name(f, src) == "MetaData")
        && kwarg_value(node, "naming_convention", src).is_some()
}

// ── Walk: query uses, aliases, core tables, attribute writes ─────────────────

fn visit_all(node: Node<'_>, src: &[u8], facts: &mut FileFacts) {
    visit(node, src, facts);
    let mut c = node.walk();
    for child in node.children(&mut c) {
        visit_all(child, src, facts);
    }
}

fn visit(node: Node<'_>, src: &[u8], facts: &mut FileFacts) {
    match node.kind() {
        "import_statement" => sqlalchemy_aliases(node, src, facts),
        "call" => call_facts(node, src, facts),
        "attribute" => query_attribute(node, src, facts),
        "assignment" | "augmented_assignment" => {
            if let Some(left) = node
                .child_by_field_name("left")
                .filter(|l| l.kind() == "attribute")
            {
                push_attribute_write(left, src, facts);
            }
        }
        _ => {}
    }
}

/// `import sqlalchemy as <alias>` with an alias other than `sa`.
fn sqlalchemy_aliases(import: Node, src: &[u8], facts: &mut FileFacts) {
    let mut c = import.walk();
    for child in import.named_children(&mut c) {
        if child.kind() != "aliased_import" || field_text(child, "name", src) != "sqlalchemy" {
            continue;
        }
        let Some(alias) = child.child_by_field_name("alias") else {
            continue;
        };
        let name = node_text(alias, src);
        if name != "sa" {
            facts
                .sqlalchemy_aliases
                .push((name.to_string(), ts_range(alias)));
        }
    }
}

fn call_facts(call: Node<'_>, src: &[u8], facts: &mut FileFacts) {
    let Some(func) = call.child_by_field_name("function") else {
        return;
    };
    if callee_name(func, src) == "Table" {
        facts.core_tables.extend(core_table(call, src));
    }
    if func.kind() != "attribute" {
        return;
    }
    let Some(receiver) = func.child_by_field_name("object") else {
        return;
    };
    let method = field_text(func, "attribute", src);
    if method == "query" && is_session_like(receiver, src) {
        if let Some(attr) = func.child_by_field_name("attribute") {
            facts.query_api_uses.push(ts_range(attr));
        }
    } else if WRITE_METHODS.contains(&method) && receiver.kind() == "attribute" {
        push_attribute_write(receiver, src, facts);
    }
}

/// `<Name>.query` on a capitalized identifier, unless it is the callee of a
/// session-receiver `.query(` call already counted by `call_facts`.
fn query_attribute(access: Node<'_>, src: &[u8], facts: &mut FileFacts) {
    let (Some(object), Some(attr)) = (
        access.child_by_field_name("object"),
        access.child_by_field_name("attribute"),
    ) else {
        return;
    };
    if node_text(attr, src) != "query"
        || object.kind() != "identifier"
        || !node_text(object, src).starts_with(|c: char| c.is_ascii_uppercase())
    {
        return;
    }
    let counted_as_call = access.parent().is_some_and(|parent| {
        parent.kind() == "call"
            && parent
                .child_by_field_name("function")
                .is_some_and(|f| f.id() == access.id())
            && is_session_like(object, src)
    });
    if !counted_as_call {
        facts.query_api_uses.push(ts_range(attr));
    }
}

fn push_attribute_write(access: Node, src: &[u8], facts: &mut FileFacts) {
    if let Some(attr) = access.child_by_field_name("attribute") {
        facts
            .attribute_writes
            .push((node_text(attr, src).to_string(), ts_range(attr)));
    }
}

// ── Core `Table(...)` ─────────────────────────────────────────────────────────

fn core_table(call: Node, src: &[u8]) -> Option<CoreTable> {
    let args = call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let positional: Vec<Node> = args
        .named_children(&mut c)
        .filter(|arg| arg.kind() != "comment" && arg.kind() != "keyword_argument")
        .collect();

    let name_node = positional
        .iter()
        .copied()
        .find(|arg| arg.kind() == "string")?;
    let name = string_value(name_node, src)?;
    let schema = kwarg_value(call, "schema", src).and_then(|v| string_value(v, src));
    let columns = positional
        .iter()
        .copied()
        .filter(|arg| {
            arg.kind() == "call"
                && arg
                    .child_by_field_name("function")
                    .is_some_and(|f| callee_name(f, src) == "Column")
        })
        .filter_map(|col| core_column(col, src))
        .collect();

    Some(CoreTable {
        name,
        schema,
        columns,
        name_range: ts_range(name_node),
        full_range: ts_range(call),
    })
}

fn core_column(col: Node, src: &[u8]) -> Option<CoreTableColumn> {
    let args = col.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let mut name = None;
    let mut foreign_key = None;
    for arg in args.named_children(&mut c) {
        match arg.kind() {
            "string" if name.is_none() => name = string_value(arg, src),
            "call"
                if foreign_key.is_none()
                    && arg
                        .child_by_field_name("function")
                        .is_some_and(|f| callee_name(f, src) == "ForeignKey") =>
            {
                foreign_key = foreign_key_ref(arg, src);
            }
            _ => {}
        }
    }
    Some(CoreTableColumn {
        name: name?,
        foreign_key,
        range: ts_range(col),
    })
}

/// `ForeignKey("table.col")` or `ForeignKey("schema.table.col")`; the table is
/// the segment before the column, so the middle one of a three-part name.
fn foreign_key_ref(call: Node, src: &[u8]) -> Option<ForeignKeyRef> {
    let args = call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let target = args
        .named_children(&mut c)
        .find(|arg| arg.kind() == "string")?;
    let raw = string_value(target, src)?;
    let (prefix, column) = raw.rsplit_once('.')?;
    let table = prefix.rsplit('.').next()?;
    if table.is_empty() || column.is_empty() {
        return None;
    }
    Some(ForeignKeyRef {
        table: table.to_string(),
        column: column.to_string(),
        raw_text: raw.to_string(),
        range: ts_range(target),
        halves: dotted_halves(target, src, &raw),
    })
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Text of a string literal without its surrounding quotes; `None` for other nodes.
fn string_value(node: Node, src: &[u8]) -> Option<String> {
    (node.kind() == "string").then(|| {
        node_text(node, src)
            .trim_matches(|c: char| c == '"' || c == '\'')
            .to_string()
    })
}

/// Last segment of a callee: `declarative_base` for both `declarative_base` and
/// `orm.declarative_base`. Empty for anything that is not a name or attribute.
fn callee_name<'a>(func: Node, src: &'a [u8]) -> &'a str {
    match func.kind() {
        "identifier" => node_text(func, src),
        "attribute" => field_text(func, "attribute", src),
        _ => "",
    }
}

/// Receiver whose last name segment mentions a session (`session`, `db.session`, `Session`).
fn is_session_like(receiver: Node, src: &[u8]) -> bool {
    let name = match receiver.kind() {
        "identifier" => node_text(receiver, src),
        "attribute" => field_text(receiver, "attribute", src),
        _ => return false,
    };
    name.to_ascii_lowercase().contains("session")
}

fn kwarg_value<'t>(call: Node<'t>, name: &str, src: &[u8]) -> Option<Node<'t>> {
    let args = call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let found = args
        .named_children(&mut c)
        .find(|arg| arg.kind() == "keyword_argument" && field_text(*arg, "name", src) == name);
    found.and_then(|arg| arg.child_by_field_name("value"))
}

fn field_text<'a>(node: Node, field: &str, src: &'a [u8]) -> &'a str {
    node.child_by_field_name(field)
        .map(|n| node_text(n, src))
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::Range;

    fn parse(source: &str) -> Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        parser.parse(source, None).expect("parse")
    }

    fn facts(source: &str) -> FileFacts {
        extract_file_facts(source, &parse(source))
    }

    /// Start position `(line, col)` of the first occurrence of `needle` in `source`.
    fn pos(source: &str, needle: &str) -> (u32, u32) {
        let byte = source.find(needle).expect("needle in source");
        let before = &source[..byte];
        let line = before.matches('\n').count() as u32;
        let col = (byte - before.rfind('\n').map_or(0, |i| i + 1)) as u32;
        (line, col)
    }

    fn assert_starts_at(range: &Range, source: &str, needle: &str) {
        assert_eq!((range.start_line, range.start_col), pos(source, needle));
    }

    // ── Declarative bases ─────────────────────────────────────────────────────

    #[test]
    fn declarative_class_bases_are_detected_in_every_spelling() {
        let src = "\
from sqlalchemy.orm import DeclarativeBase
import sqlalchemy as sa
from sqlalchemy.ext.asyncio import AsyncAttrs

class Base(DeclarativeBase):
    pass

class Other(sa.orm.DeclarativeBaseNoMeta):
    pass

class Async(AsyncAttrs, DeclarativeBase):
    pass

class Plain(object):
    pass
";
        let f = facts(src);
        let names: Vec<_> = f
            .declarative_bases
            .iter()
            .map(|b| b.name.as_str())
            .collect();
        assert_eq!(names, ["Base", "Other", "Async"]);
        assert!(f.declarative_bases.iter().all(|b| !b.legacy_call));
        assert!(!f.declarative_bases[0].naming_convention);
        assert_starts_at(&f.declarative_bases[0].range, src, "Base(DeclarativeBase)");
    }

    #[test]
    fn legacy_declarative_base_call_and_registry_form() {
        let src = "\
from sqlalchemy import orm
Base = declarative_base()
Legacy = orm.declarative_base()
Reg = registry().generate_base()
";
        let f = facts(src);
        let by_name = |n: &str| f.declarative_bases.iter().find(|b| b.name == n).cloned();
        assert!(by_name("Base").expect("Base").legacy_call);
        assert!(by_name("Legacy").expect("Legacy").legacy_call);
        assert!(!by_name("Reg").expect("Reg").legacy_call);
        assert_starts_at(&by_name("Base").expect("Base").range, src, "Base =");
    }

    #[test]
    fn naming_convention_in_class_body_or_declarative_base_call() {
        let src = "\
from sqlalchemy import MetaData
NC = {'ix': 'ix_%(column_0_label)s'}
meta = MetaData(naming_convention=NC)

class Base(DeclarativeBase):
    metadata = MetaData(naming_convention=NC)

class ViaVar(DeclarativeBase):
    metadata = meta

class Plain(DeclarativeBase):
    metadata = MetaData()

Legacy = declarative_base(metadata=meta)
Other = declarative_base(metadata=MetaData())
";
        let f = facts(src);
        let nc = |n: &str| {
            f.declarative_bases
                .iter()
                .find(|b| b.name == n)
                .expect("base present")
                .naming_convention
        };
        assert!(nc("Base"));
        assert!(nc("ViaVar"));
        assert!(!nc("Plain"));
        assert!(nc("Legacy"));
        assert!(!nc("Other"));
    }

    #[test]
    fn declarative_bases_inside_module_level_blocks_only() {
        let src = "\
try:
    from sqlalchemy.orm import DeclarativeBase
    class Base(DeclarativeBase):
        pass
except ImportError:
    Base = None

def make():
    class Hidden(DeclarativeBase):
        pass
";
        let f = facts(src);
        let names: Vec<_> = f
            .declarative_bases
            .iter()
            .map(|b| b.name.as_str())
            .collect();
        assert_eq!(names, ["Base"]);
    }

    // ── Query API uses ────────────────────────────────────────────────────────

    #[test]
    fn query_calls_on_session_receivers_and_model_query_attributes() {
        let src = "\
users = session.query(User).all()
rows = db.session.query(User).all()
row = self.session.query(User).first()
total = Session.query(User).count()
items = User.query.filter(User.id == 1).all()
";
        let f = facts(src);
        assert_eq!(f.query_api_uses.len(), 5);
        // Ranges point at the `query` identifier.
        assert_starts_at(&f.query_api_uses[0], src, "query(User).all()");
        assert_starts_at(&f.query_api_uses[4], src, "query.filter");
        // `Session.query(...)` is counted once, as a session call.
        assert_eq!(
            f.query_api_uses
                .iter()
                .filter(|r| r.start_line == 3)
                .count(),
            1
        );
    }

    #[test]
    fn query_on_non_session_lowercase_receiver_is_not_reported() {
        let src = "\
rows = foo.query(User).all()
value = foo.query
rows = repo.query.all()
";
        let f = facts(src);
        assert!(f.query_api_uses.is_empty());
    }

    // ── sqlalchemy aliases ────────────────────────────────────────────────────

    #[test]
    fn sqlalchemy_import_aliases_other_than_sa_are_reported() {
        let src = "\
import sqlalchemy
import sqlalchemy as sa
import sqlalchemy as sqla
from sqlalchemy import Column
";
        let f = facts(src);
        assert_eq!(f.sqlalchemy_aliases.len(), 1);
        let (alias, range) = &f.sqlalchemy_aliases[0];
        assert_eq!(alias, "sqla");
        assert_starts_at(range, src, "sqla\nfrom");
    }

    // ── Core tables ───────────────────────────────────────────────────────────

    #[test]
    fn core_table_with_columns_foreign_keys_and_schema() {
        let src = "\
users = Table(
    \"users\",
    metadata,
    Column(\"id\", Integer, primary_key=True),
    Column(\"org_id\", Integer, ForeignKey(\"app.orgs.id\")),
    Column(\"owner_id\", Integer, sa.ForeignKey(\"people.pk\")),
    schema=\"app\",
)
";
        let f = facts(src);
        assert_eq!(f.core_tables.len(), 1);
        let t = &f.core_tables[0];
        assert_eq!(t.name, "users");
        assert_eq!(t.schema.as_deref(), Some("app"));
        let names: Vec<_> = t.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "org_id", "owner_id"]);
        assert!(t.columns[0].foreign_key.is_none());

        let fk = t.columns[1].foreign_key.as_ref().expect("fk");
        assert_eq!(fk.table, "orgs");
        assert_eq!(fk.column, "id");
        assert_eq!(fk.raw_text, "app.orgs.id");
        assert_starts_at(&fk.range, src, "\"app.orgs.id\"");

        let fk2 = t.columns[2].foreign_key.as_ref().expect("fk2");
        assert_eq!(fk2.table, "people");
        assert_eq!(fk2.column, "pk");
    }

    #[test]
    fn sa_table_form_unassigned_has_no_schema_by_default() {
        let src = "sa.Table(\"audit\", metadata, sa.Column(\"id\", sa.Integer))\n";
        let f = facts(src);
        assert_eq!(f.core_tables.len(), 1);
        let t = &f.core_tables[0];
        assert_eq!(t.name, "audit");
        assert_eq!(t.schema, None);
        assert_eq!(t.columns[0].name, "id");
        assert_starts_at(&t.name_range, src, "\"audit\"");
    }

    #[test]
    fn table_without_string_name_is_not_reported() {
        let f = facts("t = Table(metadata)\n");
        assert!(f.core_tables.is_empty());
    }

    // ── Attribute writes ──────────────────────────────────────────────────────

    #[test]
    fn collection_mutations_and_attribute_assignments_are_writes() {
        let src = "\
self.items.append(x)
obj.tags.add(t)
obj.name = \"x\"
obj.count += 1
";
        let f = facts(src);
        let attrs: Vec<_> = f.attribute_writes.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(attrs, ["items", "tags", "name", "count"]);
        assert_starts_at(&f.attribute_writes[0].1, src, "items.append");
        assert_starts_at(&f.attribute_writes[2].1, src, "name = ");
    }

    #[test]
    fn bare_receiver_mutations_are_not_attribute_writes() {
        let src = "\
session.add(obj)
items.append(1)
x = 1
";
        let f = facts(src);
        assert!(f.attribute_writes.is_empty());
    }
}
