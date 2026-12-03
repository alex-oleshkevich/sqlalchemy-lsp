//! String ⇄ expression refactors (REQ-CA-25..27): `ForeignKey("users.id")` ⇄ `ForeignKey(User.id)`,
//! `relationship("User")` ⇄ `relationship(User)`, the expression kwargs and `secondary`.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use tower_lsp_server::ls_types::{CodeAction, CodeActionKind, CodeActionOrCommand, Range, Uri};
use tree_sitter::{Node, Point, Tree};

use super::{kwarg, last_segment, node_at, parse_python, replace_node, single_file, text};
use crate::{
    model::types::{
        Column, CoreTable, FileFacts, ForeignKeyRef, Model, Range as MRange, Relationship,
    },
    parsing::{extractor::build_symbol_table, python::ts_range},
    query,
    state::WorkspaceState,
};

/// Relationship kwargs SQLAlchemy takes either as an expression or as a string it evaluates
/// when the mappers are configured.
const EXPR_KWARGS: &[&str] = &[
    "order_by",
    "foreign_keys",
    "remote_side",
    "primaryjoin",
    "secondaryjoin",
];

/// Callables an expression may call and still be written as a string: SQLAlchemy's string
/// evaluator provides them.
const STRING_SAFE_CALLS: &[&str] = &["and_", "or_", "not_", "foreign", "remote", "desc", "asc"];

/// Python keywords the string-kwarg tokenizer reports as chain heads.
const PY_KEYWORDS: &[&str] = &[
    "None", "True", "False", "and", "or", "not", "in", "is", "if", "else", "lambda", "for",
];

/// A (row, byte column) position, ordered.
type Pt = (usize, usize);

fn pt(p: Point) -> Pt {
    (p.row, p.column)
}

/// `req` touches `r`, both ends inclusive (a caret at either edge of a literal counts).
fn touches(req: &Range, r: MRange) -> bool {
    (req.start.line, req.start.character) <= (r.end_line, r.end_col)
        && (req.end.line, req.end.character) >= (r.start_line, r.start_col)
}

/// `s` is `a.b.c`: identifier segments joined by dots.
fn is_dotted_name(s: &str) -> bool {
    s.split('.')
        .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_alphanumeric() || c == '_'))
}

/// Where a module-level name comes from.
enum Origin {
    /// A class defined in this file: its node and its (possibly decorated) statement.
    Class { def: MRange, stmt: MRange },
    /// `from <module> import name [as ...]`; `module` keeps its leading dots (the relative
    /// level) and `name` is the imported name, not the local one.
    Import { module: String, name: String },
    /// Any other binding (function, assignment, `import a.b`, ...).
    Other,
}

/// Names bound at module level when the file runs: top-level classes, functions, assignments
/// and imports, each with the position its statement ends at (the name is usable after it).
/// Statements nested in a block (`if TYPE_CHECKING:`, `try:`) do not count.
struct Bindings {
    /// Every binding of a name, in source order.
    names: HashMap<String, Vec<(Pt, Origin)>>,
    /// Top-level variables assigned one of this file's Core `Table(...)` calls:
    /// (variable, table key as `secondary=` names it).
    tables: Vec<(String, String)>,
}

impl Bindings {
    fn new(tree: &Tree, source: &str, core_tables: &[CoreTable]) -> Self {
        let mut b = Bindings {
            names: HashMap::new(),
            tables: Vec::new(),
        };
        let root = tree.root_node();
        let mut c = root.walk();
        for stmt in root.named_children(&mut c) {
            let end = pt(stmt.end_position());
            match stmt.kind() {
                "class_definition" | "function_definition" => b.bind_field(stmt, stmt, source, end),
                "decorated_definition" => {
                    if let Some(def) = stmt.child_by_field_name("definition") {
                        b.bind_field(def, stmt, source, end);
                    }
                }
                // The extractor's import parsing, run on this one statement: `import a.b`
                // binds `a` (its `a.b` entry is not a name).
                "import_statement" => {
                    let st = build_symbol_table(stmt, source.as_bytes());
                    for name in st.module_aliases.keys().filter(|k| !k.contains('.')) {
                        b.bind(name, end, Origin::Other);
                    }
                }
                "import_from_statement" => {
                    let st = build_symbol_table(stmt, source.as_bytes());
                    for (local, binding) in &st.bindings {
                        let origin = Origin::Import {
                            module: binding.module.clone(),
                            name: binding.name.clone(),
                        };
                        b.bind(local, end, origin);
                    }
                }
                "expression_statement" => {
                    let mut ec = stmt.walk();
                    for expr in stmt.named_children(&mut ec) {
                        b.bind_assignment(expr, source, end, core_tables);
                    }
                }
                _ => {}
            }
        }
        b
    }

    fn bind(&mut self, name: &str, end: Pt, origin: Origin) {
        self.names
            .entry(name.to_string())
            .or_default()
            .push((end, origin));
    }

    fn bind_field(&mut self, def: Node, stmt: Node, source: &str, end: Pt) {
        if let Some(n) = def.child_by_field_name("name") {
            let origin = if def.kind() == "class_definition" {
                Origin::Class {
                    def: ts_range(def),
                    stmt: ts_range(stmt),
                }
            } else {
                Origin::Other
            };
            self.bind(text(n, source), end, origin);
        }
    }

    fn bind_assignment(&mut self, node: Node, source: &str, end: Pt, core_tables: &[CoreTable]) {
        if node.kind() != "assignment" {
            return;
        }
        // `x: T` without a value binds nothing.
        let Some(right) = node.child_by_field_name("right") else {
            return;
        };
        if let Some(left) = node.child_by_field_name("left") {
            self.bind_target(left, source, end);
            if left.kind() == "identifier" && right.kind() == "call" {
                let r = ts_range(right);
                if let Some(t) = core_tables.iter().find(|t| t.full_range == r) {
                    let key = match &t.schema {
                        Some(s) => format!("{s}.{}", t.name),
                        None => t.name.clone(),
                    };
                    self.tables.push((text(left, source).to_string(), key));
                }
            }
        }
        // `a = b = x`
        self.bind_assignment(right, source, end, core_tables);
    }

    fn bind_target(&mut self, target: Node, source: &str, end: Pt) {
        match target.kind() {
            "identifier" => self.bind(text(target, source), end, Origin::Other),
            "pattern_list" | "tuple_pattern" | "list_pattern" => {
                let mut c = target.walk();
                for t in target.named_children(&mut c) {
                    self.bind_target(t, source, end);
                }
            }
            _ => {}
        }
    }

    /// `name` is bound by the time code at `at` runs.
    fn bound_before(&self, name: &str, at: Pt) -> bool {
        self.latest(name, at).is_some()
    }

    /// What `name` is bound to at `at`: its last binding that completed by then.
    fn latest(&self, name: &str, at: Pt) -> Option<&Origin> {
        self.names
            .get(name)?
            .iter()
            .rev()
            .find(|(end, _)| *end <= at)
            .map(|(_, o)| o)
    }
}

/// `file` is a package's `__init__.py`.
fn is_init(file: &Uri) -> bool {
    file.to_file_path()
        .is_some_and(|p| p.file_name().is_some_and(|f| f == "__init__.py"))
}

/// `module` (dotted) ends the module path `file` (segments).
fn ends_with_module(file: &[String], module: &str) -> bool {
    let segs: Vec<&str> = module.split('.').collect();
    file.len() >= segs.len()
        && file[file.len() - segs.len()..]
            .iter()
            .zip(&segs)
            .all(|(a, b)| a == b)
}

/// The module `from <module> import ...` written in `importer` is the file `target`. `module`
/// keeps its leading dots. Absolute modules match a path suffix (source roots are unknown).
fn module_is(importer: &Uri, module: &str, target: &Uri) -> bool {
    let name = module.trim_start_matches('.');
    let level = module.len() - name.len();
    let segs: Vec<&str> = name.split('.').filter(|s| !s.is_empty()).collect();
    let target = query::file_module_segments(target);
    if level == 0 {
        return !segs.is_empty()
            && target.len() >= segs.len()
            && target[target.len() - segs.len()..]
                .iter()
                .zip(&segs)
                .all(|(a, b)| a == b);
    }
    // One dot is the importer's own package, each further dot its parent.
    let mut want = query::file_module_segments(importer);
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

/// Refactors toggling a reference between its string and expression forms, for every site
/// `req` touches in the models, mixins and Core tables of `uri`, in document order.
pub(super) fn toggle_actions(
    uri: &Uri,
    req: &Range,
    models: &[Model],
    facts: Option<&FileFacts>,
    state: &WorkspaceState,
) -> Vec<CodeActionOrCommand> {
    let core_tables = facts.map_or(&[][..], |f| f.core_tables.as_slice());
    // Only `file_models`, `model_index` and `table_index` are read while this guard is held.
    let mixins_guard = state.file_mixins.get(uri);
    let mixins = mixins_guard.as_deref().map_or(&[][..], Vec::as_slice);
    if !models.iter().any(|m| touches(req, m.full_range))
        && !mixins.iter().any(|m| touches(req, m.full_range))
        && !core_tables.iter().any(|t| touches(req, t.full_range))
    {
        return Vec::new();
    }
    // `tree_for` reads `file_sources` itself: take that guard only afterwards.
    let Some(tree) = state.tree_for(uri) else {
        return Vec::new();
    };
    let Some(source) = state.file_sources.get(uri) else {
        return Vec::new();
    };
    let mut t = Toggles {
        uri,
        req,
        source: source.as_str(),
        tree: &tree,
        state,
        bindings: Bindings::new(&tree, source.as_str(), core_tables),
        quote: OnceCell::new(),
        out: Vec::new(),
    };
    for m in models.iter().filter(|m| touches(req, m.full_range)) {
        t.attributes(Some(m), m.columns.values(), m.relationships.values());
        for fk in m.table_args.iter().flat_map(|ta| &ta.referred_columns) {
            t.fk_fact(fk, true);
        }
    }
    for m in mixins.iter().filter(|m| touches(req, m.full_range)) {
        t.attributes(
            None,
            m.attributes.columns.values(),
            m.attributes.relationships.values(),
        );
    }
    for ct in core_tables.iter().filter(|ct| touches(req, ct.full_range)) {
        t.core_table(ct.full_range);
    }
    let mut out = t.out;
    // A site shared by a model and its same-file mixin is offered once.
    out.sort_by_key(|(at, _)| *at);
    out.dedup_by_key(|(at, _)| *at);
    out.into_iter()
        .map(|(_, a)| CodeActionOrCommand::CodeAction(a))
        .collect()
}

/// One code-action request's toggle search over a file.
struct Toggles<'a> {
    uri: &'a Uri,
    req: &'a Range,
    source: &'a str,
    tree: &'a Tree,
    state: &'a WorkspaceState,
    bindings: Bindings,
    /// The file's prevailing quote character, computed on first use.
    quote: OnceCell<char>,
    /// Actions keyed by the (start, end) of the text they replace.
    out: Vec<((Pt, Pt), CodeAction)>,
}

impl Toggles<'_> {
    /// `model`, declared in `model_uri`, is what its own name is bound to at `at`: its class in
    /// this file, or an import that reaches the file declaring it. The caller passes the model
    /// the site resolves to, so a same-named class elsewhere never counts.
    fn bound_model(&self, model_uri: &Uri, model: &Model, at: Pt) -> bool {
        match self.bindings.latest(&model.name, at) {
            Some(Origin::Class { def, stmt }) => {
                model_uri == self.uri && (model.full_range == *def || model.full_range == *stmt)
            }
            Some(Origin::Import {
                module,
                name: imported,
            }) => *imported == model.name && self.import_reaches(module, &model.name, model_uri),
            _ => false,
        }
    }

    /// `from <module> import <name>` in this file gets the class `name` declared in
    /// `model_uri`: the module is that file, or a package whose `__init__.py` imports it.
    fn import_reaches(&self, module: &str, name: &str, model_uri: &Uri) -> bool {
        if module_is(self.uri, module, model_uri) {
            return true;
        }
        let inits: Vec<Uri> = self
            .state
            .file_sources
            .iter()
            .map(|e| e.key().clone())
            .filter(|k| is_init(k) && module_is(self.uri, module, k))
            .collect();
        inits.iter().any(|init| {
            let Some(tree) = self.state.tree_for(init) else {
                return false;
            };
            let Some(src) = self.state.file_sources.get(init) else {
                return false;
            };
            let b = Bindings::new(&tree, src.as_str(), &[]);
            match b.latest(name, (usize::MAX, usize::MAX)) {
                Some(Origin::Import {
                    module,
                    name: imported,
                }) => imported == name && module_is(init, module, model_uri),
                _ => false,
            }
        })
    }

    /// Every indexed model called `name`, in any file.
    fn models_named(&self, name: &str) -> Vec<(Uri, Model)> {
        let mut found = Vec::new();
        for entry in self.state.file_models.iter() {
            found.extend(
                entry
                    .value()
                    .iter()
                    .filter(|m| m.name == name)
                    .map(|m| (entry.key().clone(), m.clone())),
            );
        }
        found
    }

    /// How many indexed models are called `name`.
    fn model_count(&self, name: &str) -> usize {
        self.state
            .file_models
            .iter()
            .map(|e| e.value().iter().filter(|m| m.name == name).count())
            .sum()
    }

    /// The one model a string class path (`User`, `app.models.User`) names, as SQLAlchemy's
    /// registry would resolve it: a path with a module must match the end of the model's file
    /// path (a model outside the index never resolves to another), and exactly one model may
    /// remain.
    fn model_for_path(&self, path: &str) -> Option<(Uri, Model)> {
        let (module, class) = path.rsplit_once('.').unwrap_or(("", path));
        let mut found = self.models_named(class);
        if !module.is_empty() {
            found.retain(|(file, _)| ends_with_module(&query::file_module_segments(file), module));
        }
        (found.len() == 1).then(|| found.remove(0))
    }

    /// The model an expression head (`User`, `models.User`) written at `at` names. A plain name
    /// must be bound to that model's class (or be a class of this file defined further down,
    /// which nothing else binds yet); a dotted head must start with a `from pkg import mod`
    /// whose module is the model's file. Exactly one model may remain.
    fn model_for_head(&self, head: &str, at: Pt) -> Option<(Uri, Model)> {
        let mut found = self.models_named(last_segment(head));
        if let Some((module, _)) = head.rsplit_once('.') {
            let (first, rest) = module.split_once('.').unwrap_or((module, ""));
            let Some(Origin::Import { module: from, name }) = self.bindings.latest(first, at)
            else {
                return None;
            };
            let mut full = if from.ends_with('.') {
                format!("{from}{name}")
            } else {
                format!("{from}.{name}")
            };
            if !rest.is_empty() {
                full = format!("{full}.{rest}");
            }
            found.retain(|(file, _)| module_is(self.uri, &full, file));
        } else {
            found.retain(|(file, m)| {
                self.bound_model(file, m, at)
                    || (file == self.uri && self.bindings.latest(&m.name, at).is_none())
            });
        }
        (found.len() == 1).then(|| found.remove(0))
    }

    /// `col`, a column of a model of `owner`, is declared in an imperative `__table__`: its
    /// name is the written string literal, not an attribute.
    fn is_imperative(&self, owner: &Uri, col: &Column) -> bool {
        let file = col.origin.as_ref().unwrap_or(owner);
        let quoted = |src: &str| {
            src.lines()
                .nth(col.name_range.start_line as usize)
                .and_then(|l| l.as_bytes().get(col.name_range.start_col as usize))
                .is_some_and(|b| matches!(b, b'"' | b'\''))
        };
        if file == self.uri {
            quoted(self.source)
        } else {
            self.state
                .file_sources
                .get(file)
                .is_some_and(|s| quoted(s.as_str()))
        }
    }

    /// The class-body attribute of `model` (declared in `owner`) assigned `__table__.c.<key>`
    /// (`the_code = __table__.c.code`), which maps that column under its own name.
    fn renamed_in_body(&self, owner: &Uri, model: &Model, key: &str) -> Option<String> {
        let find = |src: &str| {
            let want = format!("__table__.c.{key}");
            src.lines()
                .skip(model.full_range.start_line as usize)
                .take((model.full_range.end_line - model.full_range.start_line) as usize + 1)
                .find_map(|l| {
                    let (lhs, rhs) = l.split_once('=')?;
                    let lhs = lhs.trim();
                    (rhs.trim() == want && is_dotted_name(lhs) && !lhs.contains('.'))
                        .then(|| lhs.to_string())
                })
        };
        if owner == self.uri {
            find(self.source)
        } else {
            self.state
                .file_sources
                .get(owner)
                .and_then(|s| find(s.as_str()))
        }
    }

    /// The attribute `col` is mapped to: for an imperative `__table__` column the class-body
    /// attribute assigned its `table.c` entry, else that key (`Column("code", key="kode")` is
    /// `Model.kode`); otherwise the declared attribute name.
    fn attribute_of(&self, owner: &Uri, model: &Model, col: &Column) -> String {
        if self.is_imperative(owner, col) {
            let key = col.table_key.as_deref().unwrap_or(&col.name);
            self.renamed_in_body(owner, model, key)
                .unwrap_or_else(|| key.to_string())
        } else {
            col.name.clone()
        }
    }

    /// The column `Model.<attr>` names: by attribute, then by database name.
    fn column_for_attribute(&self, owner: &Uri, model: &Model, attr: &str) -> Option<Column> {
        model
            .all_columns()
            .find(|c| self.attribute_of(owner, model, c) == attr)
            .or_else(|| {
                model
                    .column_by_db_name(attr)
                    .filter(|c| !self.is_imperative(owner, c))
            })
            .cloned()
    }

    /// `name` is usable as the free name of an expression written at `at`: a model class name
    /// must be bound to that model's own class, any other name to anything.
    fn name_ready(&self, name: &str, at: Pt) -> bool {
        if self.state.model_index.contains_key(name) {
            self.models_named(name)
                .iter()
                .any(|(file, m)| self.bound_model(file, m, at))
        } else {
            self.bindings.bound_before(name, at)
        }
    }

    fn push(&mut self, node: Node, title: String, new_text: &str) {
        let at = (pt(node.start_position()), pt(node.end_position()));
        self.out.push((
            at,
            CodeAction {
                title,
                kind: Some(CodeActionKind::REFACTOR),
                diagnostics: None,
                edit: Some(single_file(self.uri, vec![replace_node(node, new_text)])),
                command: None,
                is_preferred: None,
                disabled: None,
                data: None,
            },
        ));
    }

    /// `body` as a string literal in the file's prevailing quote style.
    fn string_lit(&self, body: &str) -> String {
        let q = *self
            .quote
            .get_or_init(|| prevailing_quote(self.tree, self.source));
        let mut s = String::with_capacity(body.len() + 2);
        s.push(q);
        for ch in body.chars() {
            if ch == q || ch == '\\' {
                s.push('\\');
            }
            s.push(ch);
        }
        s.push(q);
        s
    }

    fn attributes<'m>(
        &mut self,
        owner: Option<&Model>,
        columns: impl Iterator<Item = &'m Column>,
        rels: impl Iterator<Item = &'m Relationship>,
    ) {
        for col in columns.filter(|c| c.origin.is_none()) {
            if let Some(fk) = &col.foreign_key {
                self.fk_fact(fk, false);
            }
        }
        for rel in rels.filter(|r| r.origin.is_none() && touches(self.req, r.full_range)) {
            self.relationship(rel, owner);
        }
    }

    /// An extracted FK written verbatim at `fk.range` (`halves` set; alias-supplied FKs are not).
    fn fk_fact(&mut self, fk: &ForeignKeyRef, refcol: bool) {
        if fk.halves.is_none() || !touches(self.req, fk.range) {
            return;
        }
        let tree = self.tree;
        if let Some(node) = node_at(tree, fk.range).filter(|n| ts_range(*n) == fk.range) {
            self.fk_site(node, refcol);
        }
    }

    /// `ForeignKey(...)` targets and `ForeignKeyConstraint` refcolumns items of a Core table.
    fn core_table(&mut self, r: MRange) {
        let (tree, source) = (self.tree, self.source);
        let Some(call) = node_at(tree, r).filter(|n| ts_range(*n) == r) else {
            return;
        };
        let mut sites: Vec<(Node, bool)> = Vec::new();
        visit(call, &mut |n| {
            let Some(args) = n
                .child_by_field_name("arguments")
                .filter(|_| n.kind() == "call")
            else {
                return true;
            };
            match callee_name(n, source) {
                "ForeignKey" => {
                    if let Some(first) = positional(args).first() {
                        sites.push((*first, false));
                    }
                }
                "ForeignKeyConstraint" => {
                    let refcols = kwarg(args, "refcolumns", source)
                        .and_then(|k| k.child_by_field_name("value"))
                        .or_else(|| positional(args).get(1).copied())
                        .filter(|l| matches!(l.kind(), "list" | "tuple"));
                    if let Some(list) = refcols {
                        let mut c = list.walk();
                        sites.extend(
                            list.named_children(&mut c)
                                .filter(|i| i.kind() != "comment")
                                .map(|i| (i, true)),
                        );
                    }
                }
                _ => {}
            }
            true
        });
        for (node, refcol) in sites {
            self.fk_site(node, refcol);
        }
    }

    /// A FK target (`"users.id"` ⇄ `User.id`); `refcol` for a `ForeignKeyConstraint` item.
    fn fk_site(&mut self, node: Node, refcol: bool) {
        if !touches(self.req, ts_range(node)) {
            return;
        }
        let source = self.source;
        let at = pt(node.start_position());
        let title = |lit: &str| {
            if refcol {
                format!("Convert to `{lit}`")
            } else {
                format!("Convert to `ForeignKey({lit})`")
            }
        };
        match node.kind() {
            "string" => {
                let Some((table, column)) =
                    literal_content(node, source).and_then(|s| s.rsplit_once('.'))
                else {
                    return;
                };
                // Only a model of exactly the written schema: `"s2.users.id"` never becomes the
                // class of another schema's `users`.
                let (schema, bare) = match table.rsplit_once('.') {
                    Some((s, t)) => (Some(s), t),
                    None => (None, table),
                };
                if self.state.model_for_qualified_table(schema, bare).is_none() {
                    return;
                }
                let Some((model_uri, model, Some(col))) =
                    self.state.resolve_fk(table, column, false)
                else {
                    return;
                };
                if !self.bound_model(&model_uri, &model, at) {
                    return;
                }
                let attr = self.attribute_of(&model_uri, &model, &col);
                let expr = format!("{}.{attr}", model.name);
                self.push(node, title(&expr), &expr);
            }
            "attribute" => {
                let dotted = text(node, source);
                if !is_dotted_name(dotted) {
                    return;
                }
                let Some((head, attr)) = dotted.rsplit_once('.') else {
                    return;
                };
                let Some((model_uri, model)) = self.model_for_head(head, at) else {
                    return;
                };
                let Some(col) = self.column_for_attribute(&model_uri, &model, attr) else {
                    return;
                };
                let Some(table) = model.table_name.as_deref() else {
                    return;
                };
                // SQLAlchemy matches the column of a FK string by its `table.c` key.
                let key = col.table_key.as_deref().unwrap_or_else(|| col.db_name());
                let target = match &model.schema {
                    Some(s) => format!("{s}.{table}.{key}"),
                    None => format!("{table}.{key}"),
                };
                let lit = self.string_lit(&target);
                self.push(node, title(&lit), &lit);
            }
            _ => {}
        }
    }

    fn relationship(&mut self, rel: &Relationship, owner: Option<&Model>) {
        let (tree, source) = (self.tree, self.source);
        if let Some(r) = rel.target_range.filter(|r| touches(self.req, *r)) {
            if let Some(node) = node_at(tree, r).filter(|n| ts_range(*n) == r) {
                self.rel_target(node, rel);
            }
        }
        let Some(args) = node_at(tree, rel.full_range)
            .and_then(|n| find_call(n, "relationship", source))
            .and_then(|call| call.child_by_field_name("arguments"))
        else {
            return;
        };
        let mut c = args.walk();
        for arg in args.named_children(&mut c) {
            if arg.kind() != "keyword_argument" {
                continue;
            }
            let (Some(key), Some(value)) = (
                arg.child_by_field_name("name"),
                arg.child_by_field_name("value"),
            ) else {
                continue;
            };
            if !touches(self.req, ts_range(value)) {
                continue;
            }
            let kw = text(key, source);
            if kw == "secondary" {
                self.secondary(value);
            } else if EXPR_KWARGS.contains(&kw) {
                if value.kind() == "string" {
                    self.string_to_expr(kw, value, rel);
                } else {
                    self.expr_to_string(kw, value, owner);
                }
            }
        }
    }

    /// `relationship("User")` ⇄ `relationship(User)`.
    fn rel_target(&mut self, node: Node, rel: &Relationship) {
        let source = self.source;
        let at = pt(node.start_position());
        match node.kind() {
            "string" => {
                let Some(content) = literal_content(node, source).filter(|s| is_dotted_name(s))
                else {
                    return;
                };
                let Some((model_uri, model)) = self.model_for_path(content) else {
                    return;
                };
                if self.bound_model(&model_uri, &model, at) {
                    let title = format!("Convert to `relationship({})`", model.name);
                    self.push(node, title, &model.name);
                }
            }
            "identifier" | "attribute" => {
                let head = text(node, source);
                if !is_dotted_name(head) {
                    return;
                }
                let Some((model_uri, model)) = self.model_for_head(head, at) else {
                    return;
                };
                if model.name != rel.target_model {
                    return;
                }
                let lit = if self.model_count(&model.name) == 1 {
                    self.string_lit(&model.name)
                } else {
                    // Several models share the name: the string must be module-qualified, which
                    // is only known for a plain name imported by absolute path from the file
                    // declaring the model it is bound to.
                    let Some(path) = self.qualified_path(node, &model_uri, &model.name, at) else {
                        return;
                    };
                    self.string_lit(&path)
                };
                self.push(node, format!("Convert to `relationship({lit})`"), &lit);
            }
            _ => {}
        }
    }

    /// `module.name` for the plain identifier `node`, bound at `at` by `from module import
    /// name` (absolute `module`) to the model `name` of `model_uri`, when SQLAlchemy resolves
    /// that path to exactly that model.
    fn qualified_path(&self, node: Node, model_uri: &Uri, name: &str, at: Pt) -> Option<String> {
        if node.kind() != "identifier" {
            return None;
        }
        let Some(Origin::Import {
            module,
            name: imported,
        }) = self.bindings.latest(name, at)
        else {
            return None;
        };
        if imported != name || module.starts_with('.') || !module_is(self.uri, module, model_uri) {
            return None;
        }
        let path = format!("{module}.{name}");
        self.model_for_path(&path)
            .is_some_and(|(file, _)| file == *model_uri)
            .then_some(path)
    }

    /// `secondary="post_tags"` ⇄ `secondary=post_tags` for a top-level `Table` variable.
    fn secondary(&mut self, value: Node) {
        let source = self.source;
        match value.kind() {
            "string" => {
                let Some(content) = literal_content(value, source) else {
                    return;
                };
                let at = pt(value.start_position());
                let Some(var) = self
                    .bindings
                    .tables
                    .iter()
                    .find(|(var, key)| key == content && self.bindings.bound_before(var, at))
                    .map(|(var, _)| var.clone())
                else {
                    return;
                };
                self.push(
                    value,
                    "Convert `secondary` to the table variable".into(),
                    &var,
                );
            }
            "identifier" => {
                let name = text(value, source);
                let Some(lit) = self
                    .bindings
                    .tables
                    .iter()
                    .find(|(var, _)| var == name)
                    .map(|(_, key)| self.string_lit(key))
                else {
                    return;
                };
                self.push(value, "Convert `secondary` to a string".into(), &lit);
            }
            _ => {}
        }
    }

    /// `order_by="Post.created_at.desc()"` → `order_by=Post.created_at.desc()` when every name
    /// the expression needs is bound before the relationship runs, a model name to that
    /// model's own class, and no earlier statement of the class body rebinds it.
    fn string_to_expr(&mut self, kw: &str, value: Node, rel: &Relationship) {
        let Some(content) = literal_content(value, self.source) else {
            return;
        };
        let Some(names) = expression_names(content) else {
            return;
        };
        let at = pt(value.start_position());
        let vr = ts_range(value);
        let heads = rel
            .string_kwargs
            .iter()
            .filter(|s| s.kwarg == kw && query::contains(vr, s.content_range))
            .flat_map(|s| s.mentions.iter().map(|m| m.model.as_str()))
            .filter(|h| !PY_KEYWORDS.contains(h));
        let shadowed = class_scope_before(value, self.source);
        if names
            .iter()
            .map(String::as_str)
            .chain(heads)
            .all(|n| !shadowed.contains(n) && self.name_ready(n, at))
        {
            self.push(value, format!("Convert `{kw}` to an expression"), content);
        }
    }

    /// `order_by=Post.created_at` → `order_by="Post.created_at"` for an expression SQLAlchemy
    /// can evaluate from a string: every name resolves in its registry (a model class, or the
    /// owning model's attribute, written qualified).
    fn expr_to_string(&mut self, kw: &str, value: Node, owner: Option<&Model>) {
        let mut bare = Vec::new();
        if !self.string_safe_expr(value, owner, &mut bare) {
            return;
        }
        // A bare attribute is written `Owner.attr`; with two models called `Owner` that is
        // ambiguous in the registry and the owner's module path is not known here.
        if !bare.is_empty() && owner.is_some_and(|o| self.model_count(&o.name) > 1) {
            return;
        }
        let expr = text(value, self.source);
        let mut qualified = String::with_capacity(expr.len());
        let mut done = 0;
        for at in bare {
            let at = at - value.start_byte();
            qualified.push_str(&expr[done..at]);
            if let Some(o) = owner {
                qualified.push_str(&o.name);
                qualified.push('.');
            }
            done = at;
        }
        qualified.push_str(&expr[done..]);
        let lit = self.string_lit(&one_line(&qualified));
        self.push(value, format!("Convert `{kw}` to a string"), &lit);
    }

    /// `node` is an expression SQLAlchemy can evaluate from a string: dotted names headed by a
    /// model class, lists/tuples of them, comparison and boolean operators, and direct calls to
    /// [`STRING_SAFE_CALLS`]. A bare name that is an attribute of `owner` is accepted too; its
    /// byte offset is pushed on `bare` so the caller can qualify it. Import aliases and
    /// module-qualified heads are not names the string evaluator knows.
    fn string_safe_expr(&self, node: Node, owner: Option<&Model>, bare: &mut Vec<usize>) -> bool {
        let source = self.source;
        let all_children = |n: Node, bare: &mut Vec<usize>| {
            let mut c = n.walk();
            n.named_children(&mut c)
                .all(|ch| self.string_safe_expr(ch, owner, bare))
        };
        match node.kind() {
            "identifier" => {
                let name = text(node, source);
                let found = self.models_named(name);
                if !found.is_empty() {
                    // Two models share the name: the string would be ambiguous, and the module
                    // path of a model is not known here to qualify it.
                    let [(file, m)] = found.as_slice() else {
                        return false;
                    };
                    // The owner's own name is not bound in its body yet (the expression would
                    // not run there); any other model must be bound to that model's class.
                    let own = owner.is_some_and(|o| o.name == m.name) && file == self.uri;
                    return own || self.bound_model(file, m, pt(node.start_position()));
                }
                let owned = owner
                    .is_some_and(|o| o.column(name).is_some() || o.relationship(name).is_some());
                if owned {
                    bare.push(node.start_byte());
                }
                owned
            }
            "attribute" => node
                .child_by_field_name("object")
                .is_some_and(|o| self.string_safe_expr(o, owner, bare)),
            "list"
            | "tuple"
            | "parenthesized_expression"
            | "comparison_operator"
            | "boolean_operator"
            | "not_operator" => all_children(node, bare),
            "call" => {
                let Some(f) = node.child_by_field_name("function") else {
                    return false;
                };
                STRING_SAFE_CALLS.contains(&callee_name(node, source))
                    && match f.kind() {
                        "identifier" => true,
                        "attribute" => self.string_safe_expr(f, owner, bare),
                        _ => false,
                    }
                    && node
                        .child_by_field_name("arguments")
                        .is_some_and(|a| a.kind() == "argument_list" && all_children(a, bare))
            }
            _ => false,
        }
    }
}

/// Names the statements of the class body enclosing `value` bind before it: attributes, methods
/// and nested classes. In an expression they shadow module-level names (`desc: ... =
/// mapped_column()` hides `desc()`), while a string is evaluated outside the class body.
fn class_scope_before(value: Node, source: &str) -> HashSet<String> {
    fn assigned(node: Node, source: &str, out: &mut HashSet<String>) {
        if node.kind() != "assignment" {
            return;
        }
        // `x: T` without a value binds nothing.
        let Some(right) = node.child_by_field_name("right") else {
            return;
        };
        if let Some(left) = node.child_by_field_name("left") {
            targets(left, source, out);
        }
        // `a = b = x`
        assigned(right, source, out);
    }
    fn targets(target: Node, source: &str, out: &mut HashSet<String>) {
        match target.kind() {
            "identifier" => {
                out.insert(text(target, source).to_string());
            }
            "pattern_list" | "tuple_pattern" | "list_pattern" => {
                let mut c = target.walk();
                for t in target.named_children(&mut c) {
                    targets(t, source, out);
                }
            }
            _ => {}
        }
    }

    let mut names = HashSet::new();
    let mut up = value.parent();
    let class = loop {
        match up {
            Some(n) if n.kind() == "class_definition" => break n,
            Some(n) => up = n.parent(),
            None => return names,
        }
    };
    let Some(body) = class.child_by_field_name("body") else {
        return names;
    };
    let mut c = body.walk();
    for stmt in body
        .named_children(&mut c)
        .filter(|s| s.end_byte() <= value.start_byte())
    {
        let stmt = match stmt.kind() {
            "decorated_definition" => stmt.child_by_field_name("definition").unwrap_or(stmt),
            _ => stmt,
        };
        match stmt.kind() {
            "function_definition" | "class_definition" => {
                if let Some(n) = stmt.child_by_field_name("name") {
                    names.insert(text(n, source).to_string());
                }
            }
            "expression_statement" => {
                let mut ec = stmt.walk();
                for expr in stmt.named_children(&mut ec) {
                    assigned(expr, source, &mut names);
                }
            }
            _ => {}
        }
    }
    names
}

/// Visit `root` and its descendants in document order until `f` returns false; false when
/// stopped early.
fn visit<'t>(root: Node<'t>, f: &mut impl FnMut(Node<'t>) -> bool) -> bool {
    let mut cursor = root.walk();
    loop {
        if !f(cursor.node()) {
            return false;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return true;
            }
        }
    }
}

/// The last dotted segment of a call's callee (`desc` for `Post.created_at.desc()`).
fn callee_name<'s>(call: Node, source: &'s str) -> &'s str {
    call.child_by_field_name("function")
        .map_or("", |f| last_segment(text(f, source)))
}

/// The first call to `name` (by callee last segment) in `node`.
fn find_call<'t>(node: Node<'t>, name: &str, source: &str) -> Option<Node<'t>> {
    let mut found = None;
    visit(node, &mut |n| {
        if n.kind() == "call" && callee_name(n, source) == name {
            found = Some(n);
            return false;
        }
        true
    });
    found
}

fn positional(args: Node) -> Vec<Node> {
    let mut c = args.walk();
    args.named_children(&mut c)
        .filter(|n| !matches!(n.kind(), "keyword_argument" | "comment"))
        .collect()
}

/// The content between the quotes of a plain string literal: no f/b prefix, no backslash
/// (escapes would change the text when it is turned into code).
fn literal_content<'s>(node: Node, source: &'s str) -> Option<&'s str> {
    if node.kind() != "string" {
        return None;
    }
    let (mut start, mut end) = (None, None);
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        match ch.kind() {
            "string_start" if !text(ch, source).contains(['f', 'F', 'b', 'B']) => {
                start = Some(ch.end_byte());
            }
            "string_end" => end = Some(ch.start_byte()),
            _ => {}
        }
    }
    source.get(start?..end?).filter(|s| !s.contains('\\'))
}

/// The quote character most single-quoted-style literals of the file use (`"` on a tie);
/// triple-quoted strings (docstrings) do not count.
fn prevailing_quote(tree: &Tree, source: &str) -> char {
    let (mut single, mut double) = (0usize, 0usize);
    visit(tree.root_node(), &mut |n| {
        if n.kind() == "string_start" {
            let t = text(n, source);
            if !(t.ends_with("\"\"\"") || t.ends_with("'''")) {
                if t.ends_with('\'') {
                    single += 1;
                } else {
                    double += 1;
                }
            }
        }
        true
    });
    if single > double { '\'' } else { '"' }
}

/// The bare names (chain heads, callees, operands) a string-evaluated expression needs bound,
/// or `None` when `expr` is not one expression usable as an argument value as is, or holds a
/// comment.
fn expression_names(expr: &str) -> Option<Vec<String>> {
    let wrapped = format!("({expr}\n)");
    let tree = parse_python(&wrapped)?;
    let root = tree.root_node();
    if root.has_error() || root.named_child_count() != 1 {
        return None;
    }
    let stmt = root.named_child(0)?;
    if stmt.kind() != "expression_statement" || stmt.named_child_count() != 1 {
        return None;
    }
    // A tuple (`A.x, B.y`) would split into several arguments once unquoted.
    let paren = stmt
        .named_child(0)
        .filter(|e| e.kind() == "parenthesized_expression")?;
    let mut names = Vec::new();
    let plain = visit(paren, &mut |n| match n.kind() {
        "comment" => false,
        "identifier" => {
            let is_field = |p: Node, field: &str| {
                p.child_by_field_name(field)
                    .is_some_and(|f| f.id() == n.id())
            };
            let named_by_parent = n.parent().is_some_and(|p| {
                (p.kind() == "attribute" && is_field(p, "attribute"))
                    || (p.kind() == "keyword_argument" && is_field(p, "name"))
            });
            if !named_by_parent {
                names.push(text(n, &wrapped).to_string());
            }
            true
        }
        _ => true,
    });
    plain.then_some(names)
}

/// `expr` on one line: a line break with its indentation becomes one space, or nothing right
/// inside brackets.
fn one_line(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    for line in expr.lines() {
        let line = line.trim().trim_end_matches('\\').trim_end();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with(['(', '[']) && !line.starts_with([')', ']']) {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::offset_pos;
    use super::super::tests::{apply, index_into, index_src, mk_params, provide_code_actions};
    use super::*;

    const TOGGLE_HDR: &str = "from typing import TYPE_CHECKING\n\nfrom sqlalchemy import Column, ForeignKey, ForeignKeyConstraint, Integer, Table, and_, func\nfrom sqlalchemy.orm import Mapped, mapped_column, relationship\n\n\n";
    const USER: &str = "class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    uid: Mapped[int] = mapped_column(\"user_id\")\n\n\n";

    /// The edit-carrying refactors offered with the caret in the middle of the first `needle`:
    /// (title, file text after the edit); asserts the result is valid Python.
    fn toggles_at(state: &WorkspaceState, u: &Uri, needle: &str) -> Vec<(String, String)> {
        let src = state.file_sources.get(u).unwrap().clone();
        let at = offset_pos(&src, src.find(needle).expect("needle") + needle.len() / 2);
        let params = mk_params(u.clone(), vec![], Range { start: at, end: at });
        provide_code_actions(&params, state)
            .into_iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a)
                    if a.kind == Some(CodeActionKind::REFACTOR) && a.edit.is_some() =>
                {
                    assert!(a.data.is_none(), "no resolve round trip");
                    let edits = a.edit.unwrap().changes.unwrap().remove(u).unwrap();
                    let out = apply(&src, &edits);
                    assert!(
                        !parse_python(&out).unwrap().root_node().has_error(),
                        "invalid python:\n{out}"
                    );
                    Some((a.title, out))
                }
                _ => None,
            })
            .collect()
    }

    fn one(title: &str, out: String) -> Vec<(String, String)> {
        vec![(title.to_string(), out)]
    }

    const POST_FK: &str = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))\n";

    #[test]
    fn req_ca_27_01_fk_string_converts_to_attribute_only_when_the_model_is_bound() {
        let src = format!("{TOGGLE_HDR}{USER}{POST_FK}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "\"users.id\""),
            one(
                "Convert to `ForeignKey(User.id)`",
                src.replace("ForeignKey(\"users.id\")", "ForeignKey(User.id)")
            )
        );

        // `User` is defined below `Post`: the name does not exist yet when Post's body runs.
        let late = format!("{TOGGLE_HDR}{POST_FK}\n\n{USER}");
        let (state, u) = index_src(&late);
        assert!(toggles_at(&state, &u, "\"users.id\"").is_empty());

        // Imported from another module: only a top-level import binds it at runtime.
        let state = WorkspaceState::new();
        index_into(&state, "file:///users.py", &format!("{TOGGLE_HDR}{USER}"));
        let guarded =
            format!("{TOGGLE_HDR}if TYPE_CHECKING:\n    from users import User\n\n\n{POST_FK}");
        let u = index_into(&state, "file:///posts.py", &guarded);
        assert!(toggles_at(&state, &u, "\"users.id\"").is_empty());
        let imported = format!("{TOGGLE_HDR}from users import User\n\n\n{POST_FK}");
        let u = index_into(&state, "file:///posts.py", &imported);
        assert_eq!(
            toggles_at(&state, &u, "\"users.id\""),
            one(
                "Convert to `ForeignKey(User.id)`",
                imported.replace("ForeignKey(\"users.id\")", "ForeignKey(User.id)")
            )
        );
    }

    #[test]
    fn req_ca_26_01_fk_string_toggles_in_refcolumns_mixins_and_core_tables() {
        let rest = "class Audit(Base):\n    __tablename__ = \"audits\"\n    __table_args__ = (ForeignKeyConstraint([\"uid\"], [\"users.id\"]),)\n    id: Mapped[int] = mapped_column(primary_key=True)\n    uid: Mapped[int] = mapped_column()\n\n\nclass OwnedMixin:\n    owner_id: Mapped[int] = mapped_column(ForeignKey(\"users.user_id\"))\n\n\nlinks = Table(\"links\", Base.metadata, Column(\"target\", ForeignKey('users.id')))\n";
        let src = format!("{TOGGLE_HDR}{USER}{rest}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "[\"users.id\"]"),
            one(
                "Convert to `User.id`",
                src.replace("[\"users.id\"]", "[User.id]")
            )
        );
        // The DB name `user_id` maps back to the attribute `uid`.
        assert_eq!(
            toggles_at(&state, &u, "\"users.user_id\""),
            one(
                "Convert to `ForeignKey(User.uid)`",
                src.replace("ForeignKey(\"users.user_id\")", "ForeignKey(User.uid)")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "'users.id'"),
            one(
                "Convert to `ForeignKey(User.id)`",
                src.replace("ForeignKey('users.id')", "ForeignKey(User.id)")
            )
        );
    }

    #[test]
    fn req_ca_26_02_fk_attribute_converts_to_table_column_string() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(User.id))\n    other_id: Mapped[int] = mapped_column(ForeignKey(User.uid))\n";
        let src = format!("{TOGGLE_HDR}{USER}{post}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "User.id)"),
            one(
                "Convert to `ForeignKey(\"users.id\")`",
                src.replace("ForeignKey(User.id)", "ForeignKey(\"users.id\")")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "User.uid)"),
            one(
                "Convert to `ForeignKey(\"users.user_id\")`",
                src.replace("ForeignKey(User.uid)", "ForeignKey(\"users.user_id\")")
            )
        );

        // A file written with single quotes keeps them.
        let single = src.replace('"', "'");
        let (state, u) = index_src(&single);
        assert_eq!(
            toggles_at(&state, &u, "User.id)"),
            one(
                "Convert to `ForeignKey('users.id')`",
                single.replace("ForeignKey(User.id)", "ForeignKey('users.id')")
            )
        );
    }

    #[test]
    fn req_ca_27_02_relationship_target_toggles_per_binding_rule() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author: Mapped[\"User\"] = relationship(\"User\")\n    editor: Mapped[\"User\"] = relationship(User)\n    owner: Mapped[\"User\"] = relationship(\"app.models.User\")\n";
        let src = format!("{TOGGLE_HDR}{USER}{post}");
        let state = WorkspaceState::new();
        let u = index_into(&state, "file:///app/models.py", &src);
        assert_eq!(
            toggles_at(&state, &u, "(\"User\")"),
            one(
                "Convert to `relationship(User)`",
                src.replace("relationship(\"User\")", "relationship(User)")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "(\"app.models.User\")"),
            one(
                "Convert to `relationship(User)`",
                src.replace("relationship(\"app.models.User\")", "relationship(User)")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "(User)"),
            one(
                "Convert to `relationship(\"User\")`",
                src.replace("relationship(User)", "relationship(\"User\")")
            )
        );

        // `User` is not bound yet where Post's body runs: only the identifier→string direction.
        let late = format!("{TOGGLE_HDR}{post}\n\n{USER}");
        let (state, u) = index_src(&late);
        assert!(toggles_at(&state, &u, "(\"User\")").is_empty());
        assert_eq!(toggles_at(&state, &u, "(User)").len(), 1);
    }

    #[test]
    fn req_ca_26_03_relationship_string_kwargs_toggle_with_expressions() {
        let early = "class Early(Base):\n    __tablename__ = \"early\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    posts: Mapped[list[\"Post\"]] = relationship(order_by=\"Post.name\")\n\n\n";
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    name: Mapped[str] = mapped_column()\n    ok: Mapped[bool] = mapped_column()\n    created_at: Mapped[int] = mapped_column()\n    author_id: Mapped[int] = mapped_column()\n\n\n";
        let user = "class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a: Mapped[list[Post]] = relationship(order_by=\"Post.created_at.desc()\")\n    b: Mapped[list[Post]] = relationship(order_by=Post.created_at)\n    c: Mapped[list[Post]] = relationship(primaryjoin=and_(User.id == Post.author_id, Post.ok))\n    d: Mapped[list[Post]] = relationship(order_by=func.lower(Post.name))\n";
        let src = format!("{TOGGLE_HDR}{early}{post}{user}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "\"Post.created_at.desc()\""),
            one(
                "Convert `order_by` to an expression",
                src.replace(
                    "order_by=\"Post.created_at.desc()\"",
                    "order_by=Post.created_at.desc()"
                )
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "=Post.created_at)"),
            one(
                "Convert `order_by` to a string",
                src.replace("order_by=Post.created_at)", "order_by=\"Post.created_at\")")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "and_("),
            one(
                "Convert `primaryjoin` to a string",
                src.replace(
                    "primaryjoin=and_(User.id == Post.author_id, Post.ok)",
                    "primaryjoin=\"and_(User.id == Post.author_id, Post.ok)\""
                )
            )
        );
        // `func` is not a model class and not a STRING_SAFE_CALLS function: not offered
        // (SQLAlchemy would evaluate it, but only through a fallback this check doesn't rely on).
        assert!(toggles_at(&state, &u, "func.lower").is_empty());
        // `Post` is defined below `Early`: the expression would raise NameError.
        assert!(toggles_at(&state, &u, "\"Post.name\"").is_empty());
    }

    #[test]
    fn req_ca_27_03_expression_to_string_needs_names_the_string_evaluator_knows() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(User.id))\n    author: Mapped[\"User\"] = relationship(\"User\", foreign_keys=[author_id])\n";
        let node = "class Node(Base):\n    __tablename__ = \"nodes\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    parent_id: Mapped[int] = mapped_column(ForeignKey(\"nodes.id\"))\n    parent: Mapped[\"Node\"] = relationship(\"Node\", remote_side=[id])\n";
        let src = format!("{TOGGLE_HDR}{USER}{post}\n\n{node}");
        let (state, u) = index_src(&src);
        // A bare attribute of the owning model is written qualified.
        assert_eq!(
            toggles_at(&state, &u, "[author_id]"),
            one(
                "Convert `foreign_keys` to a string",
                src.replace(
                    "foreign_keys=[author_id]",
                    "foreign_keys=\"[Post.author_id]\""
                )
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "[id]"),
            one(
                "Convert `remote_side` to a string",
                src.replace("remote_side=[id]", "remote_side=\"[Node.id]\"")
            )
        );

        // An import alias, a module-qualified head, a name the model lacks: not offered.
        let bad = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a: Mapped[list[\"User\"]] = relationship(\"User\", order_by=U.name)\n    b: Mapped[list[\"User\"]] = relationship(\"User\", order_by=models.User.name)\n    c: Mapped[list[\"User\"]] = relationship(\"User\", primaryjoin=sa.and_(User.id == 1))\n    d: Mapped[list[\"User\"]] = relationship(\"User\", foreign_keys=[missing])\n";
        let src = format!("{TOGGLE_HDR}from users import User as U\n\n\n{bad}");
        let (state, u) = index_src(&src);
        for needle in ["U.name", "models.User.name", "sa.and_", "[missing]"] {
            assert!(toggles_at(&state, &u, needle).is_empty(), "{needle}");
        }
    }

    #[test]
    fn req_ca_27_04_string_to_expression_needs_the_models_own_class() {
        let state = WorkspaceState::new();
        index_into(
            &state,
            "file:///app/models.py",
            &format!("{TOGGLE_HDR}{USER}"),
        );
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))\n    author: Mapped[\"User\"] = relationship(\"User\")\n";
        let offered = |import: &str| {
            let src = format!("{TOGGLE_HDR}{import}\n\n\n{post}");
            let u = index_into(&state, "file:///app/post.py", &src);
            (
                toggles_at(&state, &u, "\"users.id\"").len(),
                toggles_at(&state, &u, "(\"User\")").len(),
            )
        };
        // `User` there is some other class (a schema), not the model.
        assert_eq!(offered("from app.schemas import User"), (0, 0));
        assert_eq!(offered("from .schemas import User"), (0, 0));
        assert_eq!(offered("import app.models"), (0, 0));
        assert_eq!(offered("from app.models import User"), (1, 1));
        assert_eq!(offered("from .models import User"), (1, 1));
        // A package re-exports the model only when its `__init__` imports it.
        assert_eq!(offered("from app import User"), (0, 0));
        index_into(
            &state,
            "file:///app/__init__.py",
            "from .models import User\n",
        );
        assert_eq!(offered("from app import User"), (1, 1));
    }

    #[test]
    fn req_ca_26_04_secondary_toggles_between_string_and_table_variable() {
        let rest = "post_tags = Table(\"post_tags\", Base.metadata, Column(\"user_id\", ForeignKey(\"users.id\")))\n\n\nclass Tag(Base):\n    __tablename__ = \"tags\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    users: Mapped[list[\"User\"]] = relationship(secondary=\"post_tags\")\n    owners: Mapped[list[\"User\"]] = relationship(secondary=post_tags)\n";
        let src = format!("{TOGGLE_HDR}{USER}{rest}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "\"post_tags\")"),
            one(
                "Convert `secondary` to the table variable",
                src.replace("secondary=\"post_tags\"", "secondary=post_tags")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "=post_tags)"),
            one(
                "Convert `secondary` to a string",
                src.replace("secondary=post_tags)", "secondary=\"post_tags\")")
            )
        );
        // A Core table's own FK toggles too.
        assert_eq!(
            toggles_at(&state, &u, "\"users.id\""),
            one(
                "Convert to `ForeignKey(User.id)`",
                src.replace("ForeignKey(\"users.id\")", "ForeignKey(User.id)")
            )
        );
    }

    #[test]
    fn req_ca_25_01_no_toggles_in_a_migration_file() {
        let src = format!("{TOGGLE_HDR}{USER}{POST_FK}");
        let (state, u) = index_src(&src);
        assert_eq!(toggles_at(&state, &u, "\"users.id\"").len(), 1);
        let msrc = "from alembic import op\nrevision = \"0001\"\ndown_revision = None\n";
        let mf =
            crate::alembic::extractor::extract_migration(msrc, &parse_python(msrc).unwrap(), None)
                .unwrap();
        state.update_migration(&u, mf);
        assert!(toggles_at(&state, &u, "\"users.id\"").is_empty());
    }

    /// `class <name>(Base)` mapping `table`, with an `id` and a `name` column.
    fn user_class(name: &str, table: &str, extra: &str) -> String {
        format!(
            "class {name}(Base):\n    __tablename__ = \"{table}\"\n{extra}    id: Mapped[int] = mapped_column(primary_key=True)\n    name: Mapped[str] = mapped_column()\n\n\n"
        )
    }

    #[test]
    fn req_ca_27_05_fk_string_never_targets_another_schema() {
        let schema = |s: &str| format!("    __table_args__ = {{\"schema\": \"{s}\"}}\n");
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a_id: Mapped[int] = mapped_column(ForeignKey(\"s2.users.id\"))\n    b_id: Mapped[int] = mapped_column(ForeignKey(\"s1.users.id\"))\n    c_id: Mapped[int] = mapped_column(ForeignKey(\"s3.users.id\"))\n";
        let state = WorkspaceState::new();
        let u1 = format!("{TOGGLE_HDR}{}", user_class("U1", "users", &schema("s1")));
        index_into(&state, "file:///u1.py", &u1);
        let u2 = format!("{TOGGLE_HDR}{}", user_class("U2", "users", &schema("s2")));
        index_into(&state, "file:///u2.py", &u2);
        let src = format!("{TOGGLE_HDR}from u1 import U1\n\n\n{post}");
        let u = index_into(&state, "file:///posts.py", &src);
        // `s2.users` is U2, which this file does not bind; `s3.users` is no model at all.
        assert!(toggles_at(&state, &u, "\"s2.users.id\"").is_empty());
        assert!(toggles_at(&state, &u, "\"s3.users.id\"").is_empty());
        assert_eq!(
            toggles_at(&state, &u, "\"s1.users.id\""),
            one(
                "Convert to `ForeignKey(U1.id)`",
                src.replace("ForeignKey(\"s1.users.id\")", "ForeignKey(U1.id)")
            )
        );

        // With a single `users` model the bare-table tolerance must not cross schemas.
        let state = WorkspaceState::new();
        index_into(&state, "file:///u1.py", &u1);
        let u = index_into(&state, "file:///posts.py", &src);
        assert!(toggles_at(&state, &u, "\"s2.users.id\"").is_empty());
        assert!(toggles_at(&state, &u, "\"s3.users.id\"").is_empty());
        assert_eq!(toggles_at(&state, &u, "\"s1.users.id\"").len(), 1);
    }

    #[test]
    fn req_ca_27_06_binding_is_checked_against_the_resolved_model() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(\"billing_users.id\"))\n    owner: Mapped[\"User\"] = relationship(\"app.billing.User\")\n    peer: Mapped[\"User\"] = relationship(\"app.accounts.User\")\n";
        let billing = format!("{TOGGLE_HDR}{}", user_class("User", "billing_users", ""));
        let accounts = format!("{TOGGLE_HDR}{}", user_class("User", "users", ""));
        let src = format!("{TOGGLE_HDR}from app.accounts import User\n\n\n{post}");
        // Which `User` the index keeps by name depends on the order files are indexed in.
        for billing_first in [true, false] {
            let state = WorkspaceState::new();
            let files = [
                ("file:///app/billing.py", &billing),
                ("file:///app/accounts.py", &accounts),
            ];
            if billing_first {
                files
                    .iter()
                    .for_each(|(p, s)| drop(index_into(&state, p, s)));
            } else {
                files
                    .iter()
                    .rev()
                    .for_each(|(p, s)| drop(index_into(&state, p, s)));
            }
            let u = index_into(&state, "file:///app/post.py", &src);
            // `User` here is accounts' class, not billing's.
            assert!(toggles_at(&state, &u, "\"billing_users.id\"").is_empty());
            assert!(toggles_at(&state, &u, "(\"app.billing.User\")").is_empty());
            assert_eq!(
                toggles_at(&state, &u, "(\"app.accounts.User\")"),
                one(
                    "Convert to `relationship(User)`",
                    src.replace("relationship(\"app.accounts.User\")", "relationship(User)")
                )
            );
        }
    }

    #[test]
    fn req_ca_27_07_expression_to_string_pins_a_class_name_several_models_share() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(User.id))\n    author: Mapped[\"User\"] = relationship(User)\n    tags: Mapped[list[\"User\"]] = relationship(\"User\", order_by=User.name)\n";
        let a = format!("{TOGGLE_HDR}{}", user_class("User", "users_a", ""));
        let b = format!("{TOGGLE_HDR}{}", user_class("User", "users_b", ""));
        let src = format!("{TOGGLE_HDR}from app.a import User\n\n\n{post}");
        for a_first in [true, false] {
            let state = WorkspaceState::new();
            let files = [("file:///app/a.py", &a), ("file:///app/b.py", &b)];
            if a_first {
                files
                    .iter()
                    .for_each(|(p, s)| drop(index_into(&state, p, s)));
            } else {
                files
                    .iter()
                    .rev()
                    .for_each(|(p, s)| drop(index_into(&state, p, s)));
            }
            let u = index_into(&state, "file:///app/post.py", &src);
            // The FK names the table of the pinned model, not of the one indexed last.
            assert_eq!(
                toggles_at(&state, &u, "User.id)"),
                one(
                    "Convert to `ForeignKey(\"users_a.id\")`",
                    src.replace("ForeignKey(User.id)", "ForeignKey(\"users_a.id\")")
                )
            );
            // A bare `"User"` would be ambiguous in the registry: the module-qualified path.
            assert_eq!(
                toggles_at(&state, &u, "(User)"),
                one(
                    "Convert to `relationship(\"app.a.User\")`",
                    src.replace("relationship(User)", "relationship(\"app.a.User\")")
                )
            );
            // An expression has no module-qualified string form: its module path is not known.
            assert!(toggles_at(&state, &u, "=User.name").is_empty());
        }
    }

    #[test]
    fn req_ca_27_08_string_kwarg_names_must_be_the_models_own_class() {
        let state = WorkspaceState::new();
        let models = format!("{TOGGLE_HDR}{}", user_class("Post", "posts", ""));
        index_into(&state, "file:///app/models.py", &models);
        let owner = "class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    posts: Mapped[list[\"Post\"]] = relationship(\"Post\", order_by=\"Post.name\")\n";
        let offered = |import: &str| {
            let src = format!("{TOGGLE_HDR}{import}\n\n\n{owner}");
            let u = index_into(&state, "file:///app/user.py", &src);
            toggles_at(&state, &u, "\"Post.name\"").len()
        };
        // `Post` there is some other class: the expression would use it.
        assert_eq!(offered("from app.schemas import Post"), 0);
        assert_eq!(offered("from app.models import Post"), 1);
    }

    #[test]
    fn req_ca_27_09_string_kwarg_names_are_not_shadowed_by_the_class_body() {
        let post = user_class("Post", "posts", "");
        let owner = |shadow: &str| {
            format!(
                "{TOGGLE_HDR}from sqlalchemy import desc\n\n\n{post}class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n{shadow}    posts: Mapped[list[\"Post\"]] = relationship(order_by=\"desc(Post.id)\")\n"
            )
        };
        // An attribute named `desc` rebinds it in the class body: `desc(...)` would call it.
        let (state, u) = index_src(&owner("    desc: Mapped[str] = mapped_column()\n"));
        assert!(toggles_at(&state, &u, "\"desc(Post.id)\"").is_empty());
        let (state, u) = index_src(&owner(""));
        assert_eq!(
            toggles_at(&state, &u, "\"desc(Post.id)\"").len(),
            1,
            "control: offered without the shadowing attribute"
        );
    }

    #[test]
    fn req_ca_26_05_imperative_table_column_converts_by_its_key() {
        let legacy = "class Legacy(Base):\n    __table__ = Table(\"legacy\", Base.metadata, Column(\"code\", Integer, key=\"kode\", primary_key=True))\n\n\n";
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a_id: Mapped[int] = mapped_column(ForeignKey(\"legacy.kode\"))\n    b_id: Mapped[int] = mapped_column(ForeignKey(\"legacy.code\"))\n    c_id: Mapped[int] = mapped_column(ForeignKey(Legacy.kode))\n";
        let src = format!("{TOGGLE_HDR}{legacy}{post}");
        let (state, u) = index_src(&src);
        // The FK string is matched by the column's key, and the attribute is that key too.
        assert_eq!(
            toggles_at(&state, &u, "\"legacy.kode\""),
            one(
                "Convert to `ForeignKey(Legacy.kode)`",
                src.replace("ForeignKey(\"legacy.kode\")", "ForeignKey(Legacy.kode)")
            )
        );
        assert!(toggles_at(&state, &u, "\"legacy.code\"").is_empty());
        assert_eq!(
            toggles_at(&state, &u, "Legacy.kode)"),
            one(
                "Convert to `ForeignKey(\"legacy.kode\")`",
                src.replace("ForeignKey(Legacy.kode)", "ForeignKey(\"legacy.kode\")")
            )
        );
    }

    #[test]
    fn req_ca_27_10_string_path_needs_its_module_to_match_the_model_file() {
        let state = WorkspaceState::new();
        index_into(
            &state,
            "file:///app/models.py",
            &format!("{TOGGLE_HDR}{USER}"),
        );
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a: Mapped[\"User\"] = relationship(\"lib.auth.User\")\n    b: Mapped[\"User\"] = relationship(\"app.models.User\")\n";
        let src = format!("{TOGGLE_HDR}from app.models import User\n\n\n{post}");
        let u = index_into(&state, "file:///app/post.py", &src);
        // `lib.auth.User` is not indexed: it is not `app.models.User`.
        assert!(toggles_at(&state, &u, "(\"lib.auth.User\")").is_empty());
        assert_eq!(toggles_at(&state, &u, "(\"app.models.User\")").len(), 1);
    }

    #[test]
    fn req_ca_27_11_expression_head_must_be_bound_to_the_indexed_model() {
        let state = WorkspaceState::new();
        index_into(
            &state,
            "file:///app/models.py",
            &format!("{TOGGLE_HDR}{USER}"),
        );
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(User.id))\n    author: Mapped[\"User\"] = relationship(User)\n    tags: Mapped[list[\"User\"]] = relationship(\"User\", order_by=User.name)\n";
        let offered = |import: &str| {
            let src = format!("{TOGGLE_HDR}{import}\n\n\n{post}");
            let u = index_into(&state, "file:///app/post.py", &src);
            [
                toggles_at(&state, &u, "User.id)").len(),
                toggles_at(&state, &u, "(User)").len(),
            ]
        };
        // `User` there is a class outside the index, not the model.
        assert_eq!(offered("from lib.auth import User"), [0, 0]);
        assert_eq!(offered("from app.models import User"), [1, 1]);
        // A module-qualified head resolves only through its import.
        let dotted = post.replace("(User.id)", "(models.User.id)");
        let src = format!("{TOGGLE_HDR}from app import models\n\n\n{dotted}");
        let u = index_into(&state, "file:///app/post.py", &src);
        assert_eq!(toggles_at(&state, &u, "User.id)").len(), 1);
        let src = format!("{TOGGLE_HDR}from lib import models\n\n\n{dotted}");
        let u = index_into(&state, "file:///app/post.py", &src);
        assert!(toggles_at(&state, &u, "User.id)").is_empty());
    }

    #[test]
    fn req_ca_27_12_bare_owner_attribute_is_refused_when_the_owner_name_is_shared() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column()\n    author: Mapped[\"User\"] = relationship(\"User\", foreign_keys=[author_id])\n";
        let src = format!("{TOGGLE_HDR}{post}");
        let state = WorkspaceState::new();
        let u = index_into(&state, "file:///app/a.py", &src);
        assert_eq!(toggles_at(&state, &u, "[author_id]").len(), 1);
        // A second `Post`: `"[Post.author_id]"` would raise "Multiple classes found".
        index_into(
            &state,
            "file:///app/b.py",
            &src.replace("\"posts\"", "\"posts_b\""),
        );
        let u = index_into(&state, "file:///app/a.py", &src);
        assert!(toggles_at(&state, &u, "[author_id]").is_empty());
    }

    #[test]
    fn req_ca_27_13_qualified_path_must_resolve_to_exactly_the_bound_model() {
        let user = format!("{TOGGLE_HDR}{USER}");
        let state = WorkspaceState::new();
        index_into(&state, "file:///app/models/user.py", &user);
        index_into(&state, "file:///x/models/user.py", &user);
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author: Mapped[\"User\"] = relationship(User)\n";
        // `models.user.User` ends both files' module paths.
        let src = format!("{TOGGLE_HDR}from models.user import User\n\n\n{post}");
        let u = index_into(&state, "file:///app/post.py", &src);
        assert!(toggles_at(&state, &u, "(User)").is_empty());
        let src = format!("{TOGGLE_HDR}from app.models.user import User\n\n\n{post}");
        let u = index_into(&state, "file:///app/post.py", &src);
        assert_eq!(
            toggles_at(&state, &u, "(User)"),
            one(
                "Convert to `relationship(\"app.models.user.User\")`",
                src.replace(
                    "relationship(User)",
                    "relationship(\"app.models.user.User\")"
                )
            )
        );
    }

    #[test]
    fn req_ca_26_06_imperative_column_renamed_in_the_class_body_uses_that_attribute() {
        let old = "class Old(Base):\n    __table__ = Table(\"old\", Base.metadata, Column(\"code\", Integer, primary_key=True))\n    the_code = __table__.c.code\n\n\n";
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a_id: Mapped[int] = mapped_column(ForeignKey(\"old.code\"))\n    b_id: Mapped[int] = mapped_column(ForeignKey(Old.the_code))\n    c_id: Mapped[int] = mapped_column(ForeignKey(Old.code))\n";
        let src = format!("{TOGGLE_HDR}{old}{post}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "\"old.code\""),
            one(
                "Convert to `ForeignKey(Old.the_code)`",
                src.replace("ForeignKey(\"old.code\")", "ForeignKey(Old.the_code)")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "Old.the_code)"),
            one(
                "Convert to `ForeignKey(\"old.code\")`",
                src.replace("ForeignKey(Old.the_code)", "ForeignKey(\"old.code\")")
            )
        );
        // `Old.code` is not an attribute of the mapped class.
        assert!(toggles_at(&state, &u, "Old.code)").is_empty());
    }
}
