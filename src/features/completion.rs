/// F03 — Context-aware completions for SQLAlchemy and Alembic constructs.
///
/// Fires only inside recognized SA/Alembic call sites (the companion gate, REQ-CMP-15).
/// Uses tree-sitter to classify the cursor's context and then returns the matching item set.
use tower_lsp_server::ls_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, InsertTextFormat, Position, Range,
    TextEdit, Uri,
};

use crate::{
    model::types::{Column, Model, Relationship},
    parsing::python::node_text,
    query::{CASCADE_TOKENS, LAZY_VALUES, root_module_segments, with_model, with_table_model},
    state::WorkspaceState,
};

// ── Constants ─────────────────────────────────────────────────────────────────

/// The relationship kwargs we complete (REQ-CMP-06).
const REL_KWARGS: &[(&str, &str, &str)] = &[
    (
        "back_populates",
        "back_populates=\"$1\"",
        "Reverse relationship name",
    ),
    ("lazy", "lazy=\"$1\"", "Loading strategy"),
    ("uselist", "uselist=$1", "Whether to return a list"),
    ("secondary", "secondary=\"$1\"", "Association table"),
    ("cascade", "cascade=\"$1\"", "Cascade rules"),
    ("order_by", "order_by=$1", "Default sort"),
    (
        "foreign_keys",
        "foreign_keys=[$1]",
        "Disambiguate FK columns",
    ),
    ("viewonly", "viewonly=$1", "Read-only relationship"),
    ("primaryjoin", "primaryjoin=$1", "Custom join condition"),
    (
        "secondaryjoin",
        "secondaryjoin=$1",
        "Secondary join condition",
    ),
];

/// The `mapped_column()` kwargs (REQ-CMP-11).
const MC_KWARGS: &[(&str, &str, &str)] = &[
    ("primary_key", "primary_key=True", "Mark as primary key"),
    ("nullable", "nullable=$1", "Allow NULL values"),
    ("unique", "unique=True", "Unique constraint"),
    ("index", "index=True", "Create an index"),
    ("default", "default=$1", "Python-side default"),
    (
        "server_default",
        "server_default=$1",
        "Database-side default",
    ),
    ("name", "name=\"$1\"", "Override column name in DB"),
    ("type_", "type_=$1", "Explicit SA type"),
    (
        "ForeignKey",
        "ForeignKey(\"${1:table.col}\")",
        "Add a foreign key",
    ),
];

// ── Snippet catalogue (REQ-CMP-14) ────────────────────────────────────────────

struct Snippet {
    prefix: &'static str,
    label: &'static str,
    body: &'static str,
    root_only: bool,
    class_only: bool,
}

const SNIPPETS: &[Snippet] = &[
    Snippet {
        prefix: "sa",
        label: "sa",
        body: "import sqlalchemy as sa",
        root_only: true,
        class_only: false,
    },
    Snippet {
        prefix: "saorm",
        label: "saorm",
        body: "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship",
        root_only: true,
        class_only: false,
    },
    Snippet {
        prefix: "saimport",
        label: "saimport",
        body: "import sqlalchemy as sa\nfrom sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship",
        root_only: true,
        class_only: false,
    },
    Snippet {
        prefix: "sabase",
        label: "sabase",
        body: "class Base(DeclarativeBase):\n    pass",
        root_only: true,
        class_only: false,
    },
    Snippet {
        prefix: "samodel",
        label: "samodel",
        body: "class ${1:Model}(Base):\n    __tablename__ = \"${2:table_name}\"\n\n    id: Mapped[int] = mapped_column(primary_key=True)\n    $0",
        root_only: true,
        class_only: false,
    },
    Snippet {
        prefix: "sapk",
        label: "sapk",
        body: "id: Mapped[int] = mapped_column(primary_key=True)",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "sacol",
        label: "sacol",
        body: "${1:name}: Mapped[${2:str}] = mapped_column()",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "saopt",
        label: "saopt",
        body: "${1:name}: Mapped[Optional[${2:str}]] = mapped_column(nullable=True)",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "safk",
        label: "safk",
        body: "${1:target_id}: Mapped[int] = mapped_column(ForeignKey(\"${2:table.id}\"))",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "sarel",
        label: "sarel",
        body: "${1:target}: Mapped[\"${2:Model}\"] = relationship(back_populates=\"${3:reverse}\")",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "sarelmany",
        label: "sarelmany",
        body: "${1:targets}: Mapped[list[\"${2:Model}\"]] = relationship(back_populates=\"${3:reverse}\")",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "sam2m",
        label: "sam2m",
        body: "${1:targets}: Mapped[list[\"${2:Model}\"]] = relationship(secondary=${3:assoc_table}, back_populates=\"${4:reverse}\")",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "satable",
        label: "satable",
        body: "__tablename__ = \"${1:table_name}\"",
        root_only: false,
        class_only: true,
    },
    Snippet {
        prefix: "saidx",
        label: "saidx",
        body: "__table_args__ = (\n    sa.Index(\"ix_${1:table}_${2:col}\", \"${2:col}\"),\n)",
        root_only: false,
        class_only: true,
    },
];

// ── Alembic op catalogue (REQ-CMP-03) ─────────────────────────────────────────

struct OpInfo {
    name: &'static str,
    doc: &'static str,
    snippet: &'static str,
}

const OP_CATALOGUE: &[OpInfo] = &[
    OpInfo {
        name: "add_column",
        doc: "Add a column to an existing table.",
        snippet: "add_column(\"${1:table}\", sa.Column(\"${2:name}\", sa.${3:String}))",
    },
    OpInfo {
        name: "drop_column",
        doc: "Drop a column from a table.",
        snippet: "drop_column(\"${1:table}\", \"${2:column}\")",
    },
    OpInfo {
        name: "alter_column",
        doc: "Alter a column's type or constraints.",
        snippet: "alter_column(\"${1:table}\", \"${2:column}\", nullable=${3:True})",
    },
    OpInfo {
        name: "create_table",
        doc: "Create a new table.",
        snippet: "create_table(\n    \"${1:table_name}\",\n    sa.Column(\"id\", sa.Integer, primary_key=True),\n)",
    },
    OpInfo {
        name: "drop_table",
        doc: "Drop a table.",
        snippet: "drop_table(\"${1:table}\")",
    },
    OpInfo {
        name: "create_index",
        doc: "Create a new index.",
        snippet: "create_index(\"${1:name}\", \"${2:table}\", [\"${3:column}\"])",
    },
    OpInfo {
        name: "drop_index",
        doc: "Drop an index.",
        snippet: "drop_index(\"${1:name}\", table_name=\"${2:table}\")",
    },
    OpInfo {
        name: "create_unique_constraint",
        doc: "Add a unique constraint.",
        snippet: "create_unique_constraint(\"${1:name}\", \"${2:table}\", [\"${3:column}\"])",
    },
    OpInfo {
        name: "drop_constraint",
        doc: "Drop a named constraint.",
        snippet: "drop_constraint(\"${1:name}\", \"${2:table}\", type_=\"${3:unique}\")",
    },
    OpInfo {
        name: "create_foreign_key",
        doc: "Add a foreign-key constraint.",
        snippet: "create_foreign_key(\"${1:name}\", \"${2:src}\", \"${3:ref}\", [\"${4:local}\"], [\"${5:remote}\"])",
    },
    OpInfo {
        name: "create_check_constraint",
        doc: "Add a CHECK constraint.",
        snippet: "create_check_constraint(\"${1:name}\", \"${2:table}\", ${3:condition})",
    },
    OpInfo {
        name: "rename_table",
        doc: "Rename a table.",
        snippet: "rename_table(\"${1:old}\", \"${2:new}\")",
    },
    OpInfo {
        name: "execute",
        doc: "Execute arbitrary SQL.",
        snippet: "execute(\"${1:sql}\")",
    },
    OpInfo {
        name: "bulk_insert",
        doc: "Bulk-insert rows.",
        snippet: "bulk_insert(${1:table}, [${2:rows}])",
    },
];

fn op_items(word: &str) -> Vec<CompletionItem> {
    OP_CATALOGUE
        .iter()
        .filter(|op| op.name.starts_with(word))
        .map(|op| CompletionItem {
            label: op.name.to_string(),
            kind: Some(CompletionItemKind::FUNCTION),
            detail: Some(op.doc.to_string()),
            insert_text: Some(op.snippet.to_string()),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            ..Default::default()
        })
        .collect()
}

// ── Item constructors ─────────────────────────────────────────────────────────

/// A kwarg item: labelled `key=` when the snippet inserts `key=…`, filtered on the bare key.
fn kwarg_item(label: &str, snippet: &str, detail: &str) -> CompletionItem {
    let is_kwarg = snippet.starts_with(&format!("{label}="));
    CompletionItem {
        label: if is_kwarg {
            format!("{label}=")
        } else {
            label.to_string()
        },
        filter_text: is_kwarg.then(|| label.to_string()),
        kind: Some(CompletionItemKind::PROPERTY),
        detail: Some(detail.to_string()),
        insert_text: Some(snippet.to_string()),
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..Default::default()
    }
}

fn value_item(label: &str, detail: &str) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(CompletionItemKind::ENUM_MEMBER),
        detail: Some(detail.to_string()),
        ..Default::default()
    }
}

fn field_item(label: &str, detail: &str) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(CompletionItemKind::FIELD),
        detail: Some(detail.to_string()),
        ..Default::default()
    }
}

fn reference_item(label: &str, detail: &str) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(CompletionItemKind::REFERENCE),
        detail: Some(detail.to_string()),
        ..Default::default()
    }
}

fn snippet_item(label: &str, body: &str) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(CompletionItemKind::SNIPPET),
        insert_text: Some(body.to_string()),
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..Default::default()
    }
}

// ── Text helpers ──────────────────────────────────────────────────────────────

fn line_prefix(source: &str, line: u32, col: u32) -> String {
    source
        .lines()
        .nth(line as usize)
        .map(|l| l[..crate::util::positions::safe_byte_col(l, col as usize)].to_string())
        .unwrap_or_default()
}

/// Return the word currently being typed (identifier chars before cursor).
fn current_word(source: &str, line: u32, col: u32) -> String {
    let prefix = line_prefix(source, line, col);
    prefix
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

/// Wrappers that may surround the target model inside `Mapped[...]`.
const MAPPED_WRAPPERS: &[&str] = &[
    "list[",
    "List[",
    "Optional[",
    "Sequence[",
    "set[",
    "Set[",
    "Collection[",
];

/// Extract the target model from an annotation such as `Mapped["X"]`, `Mapped[List["X"]]` or
/// `Mapped[Optional[X]]`.
fn mapped_target_from_annotation(annotation: &str) -> Option<String> {
    let start = annotation.find("Mapped[")?;
    let mut rest = &annotation[start + "Mapped[".len()..];
    loop {
        rest = rest.trim_start();
        match MAPPED_WRAPPERS.iter().find_map(|w| rest.strip_prefix(w)) {
            Some(inner) => rest = inner,
            None => break,
        }
    }
    let rest = rest.trim_start_matches(['"', '\'']);
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() { None } else { Some(name) }
}

/// Net count of unclosed `(` on a line.
fn paren_balance(line: &str) -> i32 {
    line.chars().fold(0, |d, c| match c {
        '(' => d + 1,
        ')' => d - 1,
        _ => d,
    })
}

/// Text fallback for a broken parse tree: the `Mapped[...]` annotation on the cursor line, or on
/// the line that opened the call the cursor line continues.
fn back_populates_target_from_text(source: &str, line: u32) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();
    let cur = *lines.get(line as usize)?;
    if cur.contains("Mapped[") {
        return mapped_target_from_annotation(cur);
    }
    let mut depth = 0i32;
    for k in (line.saturating_sub(8) as usize..(line as usize).min(lines.len())).rev() {
        depth += paren_balance(lines[k]);
        if depth > 0 {
            return mapped_target_from_annotation(lines[k]);
        }
    }
    None
}

/// First positional (non-keyword, non-comment) argument of an `argument_list`.
fn first_positional_arg(args: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut c = args.walk();
    args.named_children(&mut c)
        .find(|n| !matches!(n.kind(), "comment" | "keyword_argument"))
}

/// The text of a string literal node without its quotes, or `None` for other nodes.
fn string_literal_value(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    Some(
        node_text(node, source)
            .trim_matches('"')
            .trim_matches('\'')
            .to_string(),
    )
}

/// Resolve the relationship target around `leaf` through the tree: the enclosing
/// `relationship(...)` call's first positional argument, else the `Mapped[...]` annotation of the
/// assignment that call is the value of.
fn back_populates_target_from_tree(leaf: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    let mut node = leaf;
    let call = loop {
        if node.kind() == "call"
            && node
                .child_by_field_name("function")
                .is_some_and(|f| node_text(f, source).rsplit('.').next() == Some("relationship"))
        {
            break node;
        }
        if matches!(
            node.kind(),
            "module" | "class_definition" | "function_definition"
        ) {
            return None;
        }
        node = node.parent()?;
    };
    if let Some(first) = call
        .child_by_field_name("arguments")
        .and_then(first_positional_arg)
    {
        match first.kind() {
            "string" => return string_literal_value(first, source).filter(|s| !s.is_empty()),
            // A bare identifier is a target only when a `,`/`)` follows it. In a broken parse
            // `back_populates=)` yields `(identifier) (ERROR)` — a kwarg key, not a target.
            "identifier"
                if first
                    .next_sibling()
                    .is_none_or(|s| matches!(s.kind(), "," | ")")) =>
            {
                return Some(node_text(first, source).to_string());
            }
            _ => {}
        }
    }
    let mut n = call;
    while let Some(p) = n.parent() {
        match p.kind() {
            "assignment" => {
                let ann = p.child_by_field_name("type")?;
                return mapped_target_from_annotation(node_text(ann, source));
            }
            "expression_statement" | "block" | "module" | "class_definition" => return None,
            _ => n = p,
        }
    }
    None
}

// ── Context classification via tree-sitter ────────────────────────────────────

/// Whether the cursor is on a kwarg key or inside a kwarg value.
#[derive(Debug)]
enum KwargPos {
    Key,
    Value,
}

/// Find the enclosing `call` node walking up from `leaf`.
/// Walk up the AST from `node` to find the enclosing `keyword_argument` and return its key.
fn kwarg_key_from_ast(mut node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    loop {
        if node.kind() == "keyword_argument" {
            return node
                .child_by_field_name("name")
                .map(|n| node_text(n, source).to_string());
        }
        node = node.parent()?;
    }
}

fn find_enclosing_call(leaf: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut node = leaf;
    loop {
        let kind = node.kind();
        if kind == "call" {
            return Some(node);
        }
        if matches!(kind, "module" | "class_definition" | "decorated_definition") {
            return None;
        }
        node = node.parent()?;
    }
}

/// Scope of a statement-level cursor: `Some(true)` in a class body, `Some(false)` at module
/// level, `None` inside a function body, string or comment (no snippets there).
fn snippet_scope(leaf: tree_sitter::Node) -> Option<bool> {
    let mut node = leaf;
    loop {
        match node.kind() {
            "comment" | "string" | "function_definition" | "lambda" => return None,
            "class_definition" => return Some(true),
            "module" => return Some(false),
            _ => node = node.parent()?,
        }
    }
}

/// True when `prefix` has a `#` comment start outside any string literal.
fn in_line_comment(prefix: &str) -> bool {
    let mut quote: Option<char> = None;
    for ch in prefix.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '#' => return true,
                _ => {}
            },
        }
    }
    false
}

/// The partial operation name typed after `op.` (REQ-CMP-03), or `None` when the cursor does
/// not follow `op.`.
fn op_dot_word(prefix: &str) -> Option<&str> {
    let word_start = prefix
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .len();
    let (head, word) = prefix.split_at(word_start);
    let head = if word.is_empty() {
        head.trim_end()
    } else {
        head
    };
    let before = head.strip_suffix("op.")?;
    let bare = !before
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
    bare.then_some(word)
}

/// Determine the kwarg position relative to the cursor inside a call's argument list.
fn kwarg_position(args_node: tree_sitter::Node, pos: Position, _source: &[u8]) -> Option<KwargPos> {
    let cursor_row = pos.line as usize;
    let cursor_col = pos.character as usize;
    let mut c = args_node.walk();
    for child in args_node.named_children(&mut c) {
        if child.kind() != "keyword_argument" {
            continue;
        }
        // Check if cursor is within this keyword_argument
        let start = child.start_position();
        let end = child.end_position();
        let in_range = (cursor_row > start.row
            || (cursor_row == start.row && cursor_col >= start.column))
            && (cursor_row < end.row || (cursor_row == end.row && cursor_col <= end.column));
        if !in_range {
            continue;
        }
        // Find the `=` separator — anything to the right of it is the value
        let name_node = child.child_by_field_name("name")?;
        let eq_end = name_node.end_position();
        // If cursor is after the name node's end we're in the value
        if cursor_row > eq_end.row || (cursor_row == eq_end.row && cursor_col > eq_end.column) {
            return Some(KwargPos::Value);
        }
        return Some(KwargPos::Key);
    }
    None
}

/// Count the positional argument index (0-based) at the cursor.
/// Commas inside strings and nested parens are not counted.
fn positional_arg_index(args_node: tree_sitter::Node, pos: Position, source: &[u8]) -> usize {
    let end_byte = args_node.end_byte();
    let start_byte = args_node.start_byte();
    let cursor_row = pos.line as usize;
    let cursor_col = pos.character as usize;

    // Determine cursor byte offset within source.
    let source_str = std::str::from_utf8(source).unwrap_or("");
    let cursor_byte = source_str
        .split_inclusive('\n')
        .take(cursor_row)
        .map(str::len)
        .sum::<usize>()
        + cursor_col;

    if cursor_byte <= start_byte {
        return 0;
    }
    let rel_end = cursor_byte.min(end_byte).saturating_sub(start_byte);
    let slice = &source[start_byte..start_byte + rel_end];
    let text = std::str::from_utf8(slice).unwrap_or("");

    let mut depth = 0i32;
    let mut in_str = false;
    let mut quote_ch = ' ';
    let mut commas = 0usize;
    let mut past_open = false;
    for ch in text.chars() {
        if !in_str {
            match ch {
                '(' | '[' | '{' => {
                    depth += 1;
                    past_open = true;
                }
                ')' | ']' | '}' => depth -= 1,
                '"' | '\'' if depth >= 1 => {
                    in_str = true;
                    quote_ch = ch;
                }
                ',' if depth == 1 && past_open => commas += 1,
                _ => {}
            }
        } else if ch == quote_ch {
            in_str = false;
        }
    }
    commas
}

// ── Completion sets ───────────────────────────────────────────────────────────

/// Sort deterministically (sortText, else label), drop duplicate labels, and fill sortText.
/// Returns `None` for an empty list so the Python LSP keeps the floor.
fn finalize(mut items: Vec<CompletionItem>) -> Option<Vec<CompletionItem>> {
    fn key(i: &CompletionItem) -> &str {
        i.sort_text.as_deref().unwrap_or(&i.label)
    }
    items.sort_by(|a, b| key(a).cmp(key(b)).then_with(|| a.label.cmp(&b.label)));
    items.dedup_by(|a, b| a.label == b.label);
    if items.is_empty() {
        return None;
    }
    for item in &mut items {
        if item.sort_text.is_none() {
            item.sort_text = Some(item.label.clone());
        }
    }
    Some(items)
}

/// Declared and inherited columns, each attribute once (declared wins).
fn model_columns(model: &Model) -> Vec<&Column> {
    let mut seen = std::collections::HashSet::new();
    model
        .all_columns()
        .filter(|c| seen.insert(c.name.as_str()))
        .collect()
}

/// Declared and inherited relationships, each attribute once (declared wins).
fn model_relationships(model: &Model) -> Vec<(&String, &Relationship)> {
    let mut seen = std::collections::HashSet::new();
    model
        .relationships
        .iter()
        .chain(model.inherited.relationships.iter())
        .filter(|(k, _)| seen.insert(k.as_str()))
        .collect()
}

/// Rewrite each item's insert text as the quoted string of its label.
fn quote_items(items: Vec<CompletionItem>) -> Vec<CompletionItem> {
    items
        .into_iter()
        .map(|mut i| {
            i.insert_text = Some(format!("\"{}\"", i.label));
            i
        })
        .collect()
}

/// Everything the completion sets need to know about the cursor.
#[derive(Clone, Copy)]
struct Site<'a> {
    source: &'a str,
    pos: Position,
    prefix: &'a str,
    str_pfx: &'a str,
    word_pfx: &'a str,
    in_string: bool,
    leaf: Option<tree_sitter::Node<'a>>,
    roots: &'a [Uri],
}

fn complete_fk(prefix: &str, state: &WorkspaceState) -> Option<Vec<CompletionItem>> {
    let mut items = Vec::new();
    for entry in state.file_models.iter() {
        for m in entry.value() {
            let Some(table) = m.table_name.as_deref() else {
                continue;
            };
            for col in model_columns(m) {
                let label = format!("{table}.{}", col.db_name());
                if !label.starts_with(prefix) {
                    continue;
                }
                let detail = format!("{}.{} ({})", m.name, col.name, col.mapped_type);
                items.push(reference_item(&label, &detail));
            }
        }
    }
    finalize(items)
}

fn complete_relationship_kwargs(prefix: &str) -> Option<Vec<CompletionItem>> {
    let items: Vec<CompletionItem> = REL_KWARGS
        .iter()
        .filter(|(k, _, _)| k.starts_with(prefix))
        .map(|(k, snip, doc)| kwarg_item(k, snip, doc))
        .collect();
    if items.is_empty() { None } else { Some(items) }
}

fn complete_lazy_values(prefix: &str) -> Option<Vec<CompletionItem>> {
    let items: Vec<CompletionItem> = LAZY_VALUES
        .iter()
        .filter(|(v, _)| v.starts_with(prefix))
        .map(|(v, d)| value_item(v, d))
        .collect();
    if items.is_empty() { None } else { Some(items) }
}

fn complete_cascade_values(text_in_string: &str) -> Option<Vec<CompletionItem>> {
    // Filter by the token after the last comma. Single tokens sort before combinations.
    let prefix = text_in_string.rsplit(',').next().unwrap_or("").trim();
    let items: Vec<CompletionItem> = CASCADE_TOKENS
        .iter()
        .enumerate()
        .filter(|(_, (t, _))| t.starts_with(prefix))
        .map(|(i, (t, d))| {
            let mut item = value_item(t, d);
            let group = if t.contains(',') { '1' } else { '0' };
            item.sort_text = Some(format!("{group}{i:02}"));
            item
        })
        .collect();
    if items.is_empty() { None } else { Some(items) }
}

fn complete_back_populates(
    target_model: &str,
    prefix: &str,
    state: &WorkspaceState,
) -> Option<Vec<CompletionItem>> {
    let items = with_model(state, target_model, |_, model| {
        model_relationships(model)
            .into_iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| field_item(k, &format!("{target_model}.{k}")))
            .collect::<Vec<_>>()
    })?;
    finalize(items)
}

/// The relationship target at the cursor: from the tree, else from the source text.
fn back_populates_target(site: &Site) -> Option<String> {
    site.leaf
        .and_then(|l| back_populates_target_from_tree(l, site.source.as_bytes()))
        .or_else(|| back_populates_target_from_text(site.source, site.pos.line))
}

/// If the text before the cursor ends in `key=` (optionally followed by a partially typed bare
/// value), return `key`: the cursor is in a kwarg value, not on a kwarg key.
fn kwarg_key_before_value(prefix: &str) -> Option<String> {
    let t = prefix
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .trim_end();
    let t = t.strip_suffix('=')?;
    if t.ends_with(['=', '!', '<', '>']) {
        return None;
    }
    let key: String = t
        .trim_end()
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if key.is_empty() { None } else { Some(key) }
}

/// REQ-CMP-06..10 for the cursor inside a `relationship(...)` call.
fn complete_relationship_site(site: &Site, state: &WorkspaceState) -> Option<Vec<CompletionItem>> {
    if site.in_string {
        let key = kwarg_key_for_string_value(site.prefix).or_else(|| {
            site.leaf
                .and_then(|l| kwarg_key_from_ast(l, site.source.as_bytes()))
        });
        return match key.as_deref() {
            Some("lazy") => complete_lazy_values(site.str_pfx),
            Some("cascade") => complete_cascade_values(site.str_pfx),
            Some("back_populates") => {
                let target = back_populates_target(site)?;
                complete_back_populates(&target, site.str_pfx, state)
            }
            Some("secondary") if plain_string_at(site) => {
                complete_secondary_tables(site.str_pfx, state)
            }
            Some("foreign_keys" | "order_by" | "remote_side" | "primaryjoin" | "secondaryjoin")
                if plain_string_at(site) =>
            {
                complete_string_expression(site, state)
            }
            None if plain_string_at(site) => {
                complete_rel_target_models(site.str_pfx, site.roots, state)
            }
            _ => None,
        };
    }
    if let Some(key) = kwarg_key_before_value(site.prefix) {
        return match key.as_str() {
            "lazy" => complete_lazy_values(site.word_pfx).map(quote_items),
            "cascade" => complete_cascade_values(site.word_pfx).map(quote_items),
            "back_populates" => {
                let target = back_populates_target(site)?;
                complete_back_populates(&target, site.word_pfx, state).map(quote_items)
            }
            // A bare `secondary=` takes a string; a typed identifier is a Core table variable
            // that the Python LSP completes (REQ-SEK-02).
            "secondary" if site.word_pfx.is_empty() => {
                complete_secondary_tables("", state).map(quote_items)
            }
            _ => None,
        };
    }
    complete_relationship_kwargs(site.word_pfx)
}

fn complete_model_names(prefix: &str, state: &WorkspaceState) -> Option<Vec<CompletionItem>> {
    let items: Vec<CompletionItem> = state
        .model_index
        .iter()
        .filter(|e| e.key().starts_with(prefix))
        .map(|e| CompletionItem {
            label: e.key().clone(),
            kind: Some(CompletionItemKind::CLASS),
            ..Default::default()
        })
        .collect();
    finalize(items)
}

/// REQ-CMP-10 / REQ-CMP-24: model names, or module path segments once the target has a `.`.
fn complete_rel_target_models(
    prefix: &str,
    roots: &[Uri],
    state: &WorkspaceState,
) -> Option<Vec<CompletionItem>> {
    if prefix.contains('.') {
        return complete_dotted_target(prefix, roots, state);
    }
    complete_model_names(prefix, state)
}

/// REQ-CMP-24: the typed complete segments must match a contiguous run of a model's module
/// path; offer the segment after the run, or the class name when the run ends at the file stem.
fn complete_dotted_target(
    typed: &str,
    roots: &[Uri],
    state: &WorkspaceState,
) -> Option<Vec<CompletionItem>> {
    let (head, frag) = typed.rsplit_once('.')?;
    let run: Vec<&str> = head.split('.').collect();
    if run.iter().any(|s| s.is_empty()) {
        return None;
    }
    let mut items = Vec::new();
    for entry in state.file_models.iter() {
        let Some(segs) = root_module_segments(entry.key(), roots, state) else {
            continue;
        };
        for model in entry.value() {
            let name = &model.name;
            for start in 0..segs.len() {
                let Some(window) = segs.get(start..start + run.len()) else {
                    break;
                };
                if !window.iter().map(String::as_str).eq(run.iter().copied()) {
                    continue;
                }
                let (label, kind) = match segs.get(start + run.len()) {
                    Some(next) => (next.clone(), CompletionItemKind::MODULE),
                    None => (name.clone(), CompletionItemKind::CLASS),
                };
                if label.starts_with(frag) {
                    items.push(CompletionItem {
                        label,
                        kind: Some(kind),
                        ..Default::default()
                    });
                }
            }
        }
    }
    finalize(items)
}

/// True when the string under the cursor is a plain literal: not an f-string or other prefixed
/// string (REQ-CMP-17).
fn plain_string_at(site: &Site) -> bool {
    if let Some(open) = open_quote_pos(site.prefix) {
        if site.prefix[..open]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphabetic())
        {
            return false;
        }
    }
    let Some(mut node) = site.leaf else {
        return true;
    };
    loop {
        if node.kind() == "string" {
            let text = node_text(node, site.source.as_bytes());
            let prefix_letters: String = text.chars().take_while(|c| c.is_alphabetic()).collect();
            return !prefix_letters.chars().any(|c| matches!(c, 'f' | 'F'));
        }
        match node.parent() {
            Some(p) => node = p,
            None => return true,
        }
    }
}

/// REQ-SEK-02: every table name — ORM tables and Core `Table(...)` declarations — matching `prefix`.
/// Tables are named as SQLAlchemy keys them in `MetaData.tables`: `schema.name` when the table
/// has a schema, so the string resolves at runtime.
fn complete_secondary_tables(prefix: &str, state: &WorkspaceState) -> Option<Vec<CompletionItem>> {
    let key = |schema: Option<&str>, name: &str| match schema {
        Some(s) => format!("{s}.{name}"),
        None => name.to_string(),
    };
    let mut tables: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for e in state.table_index.iter() {
        let schema = with_model(state, e.value(), |_, m| m.schema.clone()).flatten();
        let name = key(schema.as_deref(), e.key());
        if name.starts_with(prefix) {
            tables.insert(name, format!("Model {}", e.value()));
        }
    }
    for facts in state.file_facts.iter() {
        let path = facts.key().path().as_str();
        let mut segs = path.rsplit('/');
        let file = match (segs.next(), segs.next()) {
            (Some(f), Some(d)) if !d.is_empty() => format!("{d}/{f}"),
            (Some(f), _) => f.to_string(),
            _ => String::new(),
        };
        for t in &facts.value().core_tables {
            let name = key(t.schema.as_deref(), &t.name);
            if name.starts_with(prefix) {
                tables
                    .entry(name)
                    .or_insert_with(|| format!("Core table {} ({file})", t.name));
            }
        }
    }
    let items: Vec<CompletionItem> = tables
        .into_iter()
        .map(|(name, detail)| CompletionItem {
            label: name,
            kind: Some(CompletionItemKind::STRUCT),
            detail: Some(detail),
            ..Default::default()
        })
        .collect();
    finalize(items)
}

/// The class enclosing the cursor: from the tree, else by scanning up for a less-indented `class`.
fn enclosing_class_name(site: &Site) -> Option<String> {
    let mut node = site.leaf;
    while let Some(n) = node {
        if n.kind() == "class_definition" {
            let name = n.child_by_field_name("name")?;
            return Some(node_text(name, site.source.as_bytes()).to_string());
        }
        node = n.parent();
    }
    let lines: Vec<&str> = site.source.lines().collect();
    let cur = *lines.get(site.pos.line as usize)?;
    let indent = cur.len() - cur.trim_start().len();
    for line in lines[..=site.pos.line as usize].iter().rev() {
        let t = line.trim_start();
        if line.len() - t.len() < indent || indent == 0 {
            if let Some(rest) = t.strip_prefix("class ") {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                return if name.is_empty() { None } else { Some(name) };
            }
        }
    }
    None
}

/// Target model of the relationship attribute being written at the cursor (best effort).
fn relationship_target_at(site: &Site, own: &str, state: &WorkspaceState) -> Option<String> {
    let lines: Vec<&str> = site.source.lines().collect();
    let end = (site.pos.line as usize).min(lines.len().checked_sub(1)?);
    let first = end.saturating_sub(20);
    for line in lines[first..=end].iter().rev() {
        let t = line.trim_start();
        if t.contains("relationship(") {
            let attr: String = t
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            return with_model(state, own, |_, m| {
                m.relationships.get(&attr).map(|r| r.target_model.clone())
            })
            .flatten();
        }
    }
    None
}

/// REQ-SEK-03: model names at a head position, a model's columns after `Model.`, nothing after a
/// second dot or after a non-model head.
fn complete_string_expression(site: &Site, state: &WorkspaceState) -> Option<Vec<CompletionItem>> {
    let text = site.str_pfx;
    let chain_start = text
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .map_or(0, |i| {
            i + text[i..].chars().next().map_or(1, char::len_utf8)
        });
    let chain = &text[chain_start..];
    match chain.split_once('.') {
        None => {
            if chain.starts_with(|c: char| c.is_ascii_digit()) {
                return None;
            }
            let own = enclosing_class_name(site);
            let target = own
                .as_deref()
                .and_then(|o| relationship_target_at(site, o, state));
            let items: Vec<CompletionItem> = state
                .model_index
                .iter()
                .filter(|e| e.key().starts_with(chain))
                .map(|e| {
                    let name = e.key();
                    let rank = if own.as_deref() == Some(name.as_str()) {
                        '0'
                    } else if target.as_deref() == Some(name.as_str()) {
                        '1'
                    } else {
                        '2'
                    };
                    CompletionItem {
                        label: name.clone(),
                        kind: Some(CompletionItemKind::CLASS),
                        sort_text: Some(format!("{rank}{name}")),
                        ..Default::default()
                    }
                })
                .collect();
            finalize(items)
        }
        Some((head, frag)) => {
            if frag.contains('.') {
                return None;
            }
            let items = with_model(state, head, |_, model| {
                model_columns(model)
                    .into_iter()
                    .filter(|c| c.name.starts_with(frag))
                    .map(|c| {
                        field_item(
                            &c.name,
                            &format!("{} · {}.{}", c.mapped_type, model.name, c.name),
                        )
                    })
                    .collect::<Vec<_>>()
            })?;
            finalize(items)
        }
    }
}

fn complete_mapped_column_kwargs(prefix: &str) -> Option<Vec<CompletionItem>> {
    let items: Vec<CompletionItem> = MC_KWARGS
        .iter()
        .filter(|(k, _, _)| k.starts_with(prefix))
        .map(|(k, snip, doc)| kwarg_item(k, snip, doc))
        .collect();
    if items.is_empty() { None } else { Some(items) }
}

/// REQ-CMP-11: kwargs at a key position; nothing after `key=` (no value vocabulary).
fn complete_mapped_column_site(prefix: &str, word_pfx: &str) -> Option<Vec<CompletionItem>> {
    if kwarg_key_before_value(prefix).is_some() {
        return None;
    }
    complete_mapped_column_kwargs(word_pfx)
}

/// The `keyword_argument` of `call`'s own argument list that contains `leaf`, as its key.
fn kwarg_key_in_call(
    leaf: tree_sitter::Node,
    call: tree_sitter::Node,
    source: &[u8],
) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut node = leaf;
    loop {
        if node.id() == call.id() {
            return None;
        }
        if node.kind() == "keyword_argument" && node.parent().map(|p| p.id()) == Some(args.id()) {
            return node
                .child_by_field_name("name")
                .map(|n| node_text(n, source).to_string());
        }
        node = node.parent()?;
    }
}

/// REQ-CMP-12: column strings in `Index`/`UniqueConstraint`/`PrimaryKeyConstraint`.
fn complete_table_arg_columns(
    prefix: &str,
    leaf: tree_sitter::Node,
    source: &[u8],
    state: &WorkspaceState,
) -> Option<Vec<CompletionItem>> {
    // Walk up to find the enclosing class to get the model's columns.
    let mut node = leaf;
    let class_name = loop {
        match node.kind() {
            "class_definition" => {
                let name_node = node.child_by_field_name("name")?;
                break node_text(name_node, source).to_string();
            }
            "module" => return None,
            _ => node = node.parent()?,
        }
    };
    let items = with_model(state, &class_name, |_, model| {
        model_columns(model)
            .into_iter()
            .filter(|c| c.db_name().starts_with(prefix))
            .map(|c| field_item(c.db_name(), &c.mapped_type.to_string()))
            .collect::<Vec<_>>()
    })?;
    finalize(items)
}

fn complete_model_constructor(
    model_name: &str,
    prefix: &str,
    state: &WorkspaceState,
) -> Option<Vec<CompletionItem>> {
    let items = with_model(state, model_name, |_, model| {
        let mut items: Vec<CompletionItem> = model_columns(model)
            .into_iter()
            .filter(|c| c.name.starts_with(prefix))
            .map(|c| {
                let k = &c.name;
                let mut item = kwarg_item(k, &format!("{k}=$1"), &c.mapped_type.to_string());
                // sort_text: "0" prefix so columns appear before relationships
                item.sort_text = Some(format!("0{k}"));
                item
            })
            .collect();
        items.extend(
            model_relationships(model)
                .into_iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, rel)| {
                    let detail = rel_detail(rel);
                    let mut item = kwarg_item(k, &format!("{k}=$1"), &detail);
                    item.sort_text = Some(format!("1{k}"));
                    item
                }),
        );
        items
    })?;
    finalize(items)
}

/// An `op.<name>(...)` / `batch_op.<name>(...)` call under the cursor.
struct OpCall<'a> {
    batch: bool,
    name: &'a str,
    call: tree_sitter::Node<'a>,
    leaf: tree_sitter::Node<'a>,
    arg_idx: usize,
}

/// Split a callee `op.<name>` / `batch_op.<name>` into (is_batch, name).
fn op_callee(func_text: &str) -> Option<(bool, &str)> {
    let (recv, name) = func_text.trim().split_once('.')?;
    if name.is_empty() || name.contains('.') {
        return None;
    }
    match recv {
        "op" => Some((false, name)),
        "batch_op" => Some((true, name)),
        _ => None,
    }
}

/// Where an op names the table its column list belongs to.
#[derive(Clone, Copy)]
enum TableSrc {
    /// The table of the enclosing `batch_alter_table`.
    Batch,
    /// A string argument: keyword `kwarg`, else positional `idx`.
    Arg { idx: usize, kwarg: &'static str },
}

enum OpSlot {
    Table,
    Column,
    /// A column list of the table named by the source.
    Columns(TableSrc),
}

/// REQ-CMP-19/20: the column-list slots of `create_index`, `create_unique_constraint`,
/// `create_primary_key` and `create_foreign_key`.
fn column_list_slot(
    batch: bool,
    op_name: &str,
    kwarg: Option<&str>,
    arg_idx: usize,
) -> Option<OpSlot> {
    // (keyword, positional index, table source)
    let lists: &[(&str, usize, TableSrc)] = match (op_name, batch) {
        ("create_index" | "create_unique_constraint" | "create_primary_key", false) => &[(
            "columns",
            2,
            TableSrc::Arg {
                idx: 1,
                kwarg: "table_name",
            },
        )],
        ("create_index" | "create_unique_constraint" | "create_primary_key", true) => {
            &[("columns", 1, TableSrc::Batch)]
        }
        ("create_foreign_key", false) => &[
            (
                "local_cols",
                3,
                TableSrc::Arg {
                    idx: 1,
                    kwarg: "source_table",
                },
            ),
            (
                "remote_cols",
                4,
                TableSrc::Arg {
                    idx: 2,
                    kwarg: "referent_table",
                },
            ),
        ],
        ("create_foreign_key", true) => &[
            ("local_cols", 2, TableSrc::Batch),
            (
                "remote_cols",
                3,
                TableSrc::Arg {
                    idx: 1,
                    kwarg: "referent_table",
                },
            ),
        ],
        _ => return None,
    };
    lists
        .iter()
        .find(|(k, i, _)| match kwarg {
            Some(kw) => kw == *k,
            None => *i == arg_idx,
        })
        .map(|(_, _, src)| OpSlot::Columns(*src))
}

/// Which kind of name (if any) the op's argument at the cursor takes.
fn op_slot(batch: bool, op_name: &str, kwarg: Option<&str>, arg_idx: usize) -> Option<OpSlot> {
    if let Some(slot) = column_list_slot(batch, op_name, kwarg, arg_idx) {
        return Some(slot);
    }
    if batch && op_name == "create_foreign_key" {
        let referent = match kwarg {
            Some(k) => k == "referent_table",
            None => arg_idx == 1,
        };
        return referent.then_some(OpSlot::Table);
    }
    let table_args: &[usize] = if batch {
        &[]
    } else {
        match op_name {
            "create_table" | "drop_table" | "rename_table" | "add_column" | "drop_column"
            | "alter_column" => &[0],
            "create_index" | "create_unique_constraint" | "create_primary_key" => &[1],
            "create_foreign_key" => &[1, 2],
            _ => &[],
        }
    };
    let column_arg = match (op_name, batch) {
        ("drop_column" | "alter_column", false) => Some(1),
        ("drop_column" | "alter_column", true) => Some(0),
        _ => None,
    };
    if let Some(k) = kwarg {
        return match k {
            "table_name" | "source_table" | "referent_table" if !batch => Some(OpSlot::Table),
            "column_name" if column_arg.is_some() => Some(OpSlot::Column),
            _ => None,
        };
    }
    if table_args.contains(&arg_idx) {
        Some(OpSlot::Table)
    } else if column_arg == Some(arg_idx) {
        Some(OpSlot::Column)
    } else {
        None
    }
}

fn find_batch_call<'t>(
    node: tree_sitter::Node<'t>,
    source: &[u8],
) -> Option<tree_sitter::Node<'t>> {
    if node.kind() == "call"
        && node
            .child_by_field_name("function")
            .is_some_and(|f| node_text(f, source).ends_with("batch_alter_table"))
    {
        return Some(node);
    }
    let mut c = node.walk();
    for child in node.named_children(&mut c) {
        if let Some(found) = find_batch_call(child, source) {
            return Some(found);
        }
    }
    None
}

/// Table of a `batch_op.*` call: the first argument of the enclosing
/// `with op.batch_alter_table("t") as batch_op:`.
fn batch_table_name(call: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let mut node = call;
    let with = loop {
        node = node.parent()?;
        match node.kind() {
            "with_statement" => break node,
            "module" | "function_definition" => return None,
            _ => {}
        }
    };
    let mut c = with.walk();
    let clause = with
        .named_children(&mut c)
        .find(|n| n.kind() == "with_clause")?;
    let batch_call = find_batch_call(clause, source)?;
    let first = first_positional_arg(batch_call.child_by_field_name("arguments")?)?;
    string_literal_value(first, source)
}

/// The table an op call names through `src`.
fn op_arg_table(op: &OpCall, src: TableSrc, source: &[u8]) -> Option<String> {
    let (idx, kwarg) = match src {
        TableSrc::Batch => return batch_table_name(op.call, source),
        TableSrc::Arg { idx, kwarg } => (idx, kwarg),
    };
    let args = op.call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    for child in args.named_children(&mut c) {
        if child.kind() != "keyword_argument"
            || child
                .child_by_field_name("name")
                .is_none_or(|n| node_text(n, source) != kwarg)
        {
            continue;
        }
        if let Some(v) = child
            .child_by_field_name("value")
            .and_then(|v| string_literal_value(v, source))
        {
            return Some(v);
        }
    }
    let mut c = args.walk();
    args.named_children(&mut c)
        .filter(|n| !matches!(n.kind(), "comment" | "keyword_argument"))
        .nth(idx)
        .and_then(|n| string_literal_value(n, source))
}

/// The table an op call names: a `table_name=` kwarg, else the first positional string.
fn op_table_name(op: &OpCall, source: &[u8]) -> Option<String> {
    let src = if op.batch {
        TableSrc::Batch
    } else {
        TableSrc::Arg {
            idx: 0,
            kwarg: "table_name",
        }
    };
    op_arg_table(op, src, source)
}

/// The columns of the model mapping `table`, by database name, filtered by `partial`.
fn table_column_items(
    table: &str,
    partial: &str,
    state: &WorkspaceState,
) -> Option<Vec<CompletionItem>> {
    let items = with_table_model(state, table, |_, model| {
        model_columns(model)
            .into_iter()
            .filter(|c| c.db_name().starts_with(partial))
            .map(|c| field_item(c.db_name(), &c.mapped_type.to_string()))
            .collect::<Vec<_>>()
    })?;
    finalize(items)
}

/// REQ-CMP-04: table / column names inside an `op.*` string argument.
fn complete_op_table_or_column(
    op: &OpCall,
    partial: &str,
    state: &WorkspaceState,
    source: &[u8],
) -> Option<Vec<CompletionItem>> {
    let kwarg = kwarg_key_in_call(op.leaf, op.call, source);
    match op_slot(op.batch, op.name, kwarg.as_deref(), op.arg_idx)? {
        OpSlot::Table => {
            let items: Vec<CompletionItem> = state
                .table_index
                .iter()
                .filter(|e| e.key().starts_with(partial))
                .map(|e| CompletionItem {
                    label: e.key().clone(),
                    kind: Some(CompletionItemKind::VALUE),
                    ..Default::default()
                })
                .collect();
            finalize(items)
        }
        OpSlot::Column => table_column_items(&op_table_name(op, source)?, partial, state),
        OpSlot::Columns(src) => table_column_items(&op_arg_table(op, src, source)?, partial, state),
    }
}

/// Display detail of a relationship: `Target` or `list[Target]`.
fn rel_detail(rel: &Relationship) -> String {
    if rel.is_list {
        format!("list[{}]", rel.target_model)
    } else {
        rel.target_model.clone()
    }
}

/// Column then relationship attribute names of `model`, columns first.
fn attr_items(model: &Model, prefix: &str) -> Vec<CompletionItem> {
    let mut items: Vec<CompletionItem> = model_columns(model)
        .into_iter()
        .filter(|c| c.name.starts_with(prefix))
        .map(|c| {
            let mut item = field_item(&c.name, &c.mapped_type.to_string());
            item.sort_text = Some(format!("0{}", c.name));
            item
        })
        .collect();
    items.extend(
        model_relationships(model)
            .into_iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, rel)| {
                let mut item = field_item(k, &rel_detail(rel));
                item.sort_text = Some(format!("1{k}"));
                item
            }),
    );
    items
}

/// Name of the class enclosing `leaf`, from the tree only.
fn enclosing_class_tree(leaf: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let mut node = leaf;
    loop {
        match node.kind() {
            "class_definition" => {
                return Some(node_text(node.child_by_field_name("name")?, source).to_string());
            }
            "function_definition" | "lambda" => return None,
            _ => {}
        }
        node = node.parent()?;
    }
}

/// For a call nested in `op.create_table(...)`: the table name it creates (inner `None` when
/// that argument is not a plain string); outer `None` when no such call encloses `call`.
fn enclosing_create_table(call: tree_sitter::Node, source: &[u8]) -> Option<Option<String>> {
    let mut node = call.parent();
    while let Some(n) = node {
        match n.kind() {
            "module" | "function_definition" | "class_definition" => return None,
            "call" => {
                let func = n.child_by_field_name("function")?;
                if op_callee(node_text(func, source)) == Some((false, "create_table")) {
                    return Some(
                        n.child_by_field_name("arguments")
                            .and_then(first_positional_arg)
                            .and_then(|a| string_literal_value(a, source)),
                    );
                }
            }
            _ => {}
        }
        node = n.parent();
    }
    None
}

/// REQ-CMP-18: `ForeignKeyConstraint(local_cols, refcolumns)` strings.
fn complete_fk_constraint(
    op: &OpCall,
    is_migration: bool,
    partial: &str,
    state: &WorkspaceState,
    source: &[u8],
) -> Option<Vec<CompletionItem>> {
    let kwarg = kwarg_key_in_call(op.leaf, op.call, source);
    let refs = match kwarg.as_deref() {
        Some("columns") => false,
        Some("refcolumns") => true,
        Some(_) => return None,
        None => match op.arg_idx {
            0 => false,
            1 => true,
            _ => return None,
        },
    };
    if refs {
        return complete_fk(partial, state);
    }
    complete_local_columns(op.call, op.leaf, is_migration, partial, state, source)
}

/// Column strings of a constraint call: inside `op.create_table("t", …)` the columns of the
/// model mapping `t`, else the enclosing model class's columns.
fn complete_local_columns(
    call: tree_sitter::Node,
    leaf: tree_sitter::Node,
    is_migration: bool,
    partial: &str,
    state: &WorkspaceState,
    source: &[u8],
) -> Option<Vec<CompletionItem>> {
    match is_migration
        .then(|| enclosing_create_table(call, source))
        .flatten()
    {
        Some(table) => table_column_items(&table?, partial, state),
        None => complete_table_arg_columns(partial, leaf, source, state),
    }
}

/// The relationship name an `association_proxy(...)` call names: `target_collection=` else
/// the first positional string.
fn proxy_target_collection(call: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    for child in args.named_children(&mut c) {
        if child.kind() == "keyword_argument"
            && child
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, source) == "target_collection")
        {
            return child
                .child_by_field_name("value")
                .and_then(|v| string_literal_value(v, source));
        }
    }
    string_literal_value(first_positional_arg(args)?, source)
}

/// REQ-CMP-21: `association_proxy("rel", "attr")`.
fn complete_association_proxy(
    op: &OpCall,
    partial: &str,
    state: &WorkspaceState,
    source: &[u8],
) -> Option<Vec<CompletionItem>> {
    let own = enclosing_class_tree(op.leaf, source)?;
    let kwarg = kwarg_key_in_call(op.leaf, op.call, source);
    let second = match kwarg.as_deref() {
        Some("target_collection") => false,
        Some("attr") => true,
        Some(_) => return None,
        None => match op.arg_idx {
            0 => false,
            1 => true,
            _ => return None,
        },
    };
    if !second {
        let items = with_model(state, &own, |_, m| {
            model_relationships(m)
                .into_iter()
                .filter(|(k, _)| k.starts_with(partial))
                .map(|(k, rel)| field_item(k, &rel_detail(rel)))
                .collect::<Vec<_>>()
        })?;
        return finalize(items);
    }
    let rel_name = proxy_target_collection(op.call, source)?;
    let target = with_model(state, &own, |_, m| {
        model_relationships(m)
            .into_iter()
            .find(|(k, _)| k.as_str() == rel_name)
            .map(|(_, rel)| rel.target_model.clone())
    })??;
    finalize(with_model(state, &target, |_, m| attr_items(m, partial))?)
}

/// REQ-CMP-22: `@validates("…")` on a model method.
fn complete_validates(
    op: &OpCall,
    partial: &str,
    state: &WorkspaceState,
    source: &[u8],
) -> Option<Vec<CompletionItem>> {
    let decorator = op.call.parent()?;
    if decorator.kind() != "decorator" || kwarg_key_in_call(op.leaf, op.call, source).is_some() {
        return None;
    }
    // The decorated method must sit directly in the class body.
    let in_class_body = decorator
        .parent()
        .and_then(|d| d.parent())
        .and_then(|b| b.parent())
        .is_some_and(|c| c.kind() == "class_definition");
    if !in_class_body {
        return None;
    }
    let own = enclosing_class_tree(op.leaf, source)?;
    finalize(with_model(state, &own, |_, m| attr_items(m, partial))?)
}

/// Text shape of a `Mapped[...]` annotation string on the cursor line
/// (`name: Mapped["`, `name: Mapped[list["`, `name: Mapped[Optional["`).
fn mapped_annotation_text(prefix: &str) -> bool {
    let Some(open) = open_quote_pos(prefix) else {
        return false;
    };
    let before = &prefix[..open];
    let Some(idx) = before.rfind("Mapped[") else {
        return false;
    };
    let mut rest = before[idx + "Mapped[".len()..].trim_start();
    while let Some(inner) = MAPPED_WRAPPERS.iter().find_map(|w| rest.strip_prefix(w)) {
        rest = inner.trim_start();
    }
    let lead = &before[..idx];
    rest.is_empty()
        && !lead.contains('(')
        && lead
            .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '.')
            .trim_end()
            .ends_with(':')
}

/// Text fallback: the nearest less-indented non-blank line above `line` opens a class.
fn class_body_by_text(source: &str, line: u32) -> bool {
    let lines: Vec<&str> = source.lines().collect();
    let Some(cur) = lines.get(line as usize) else {
        return false;
    };
    let indent = cur.len() - cur.trim_start().len();
    if indent == 0 {
        return false;
    }
    lines[..line as usize]
        .iter()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .find(|l| l.len() - l.trim_start().len() < indent)
        .is_some_and(|l| l.trim_start().starts_with("class "))
}

/// REQ-CMP-23: the cursor is inside a string of the `Mapped[...]` annotation of a class-body
/// assignment. The tree decides; the text shape and indentation only when it has no verdict
/// (unterminated string). Comments, docstrings, function locals and module level never match.
fn in_mapped_annotation_string(site: &Site) -> bool {
    if !mapped_annotation_text(site.prefix) || in_line_comment(site.prefix) {
        return false;
    }
    if let Some(leaf) = site.leaf {
        let mut prev = leaf;
        let mut node = leaf;
        loop {
            match node.kind() {
                "comment" => return false,
                // A docstring or bare string statement.
                "string"
                    if node
                        .parent()
                        .is_some_and(|p| p.kind() == "expression_statement") =>
                {
                    return false;
                }
                "assignment" => {
                    let in_type = node
                        .child_by_field_name("type")
                        .is_some_and(|t| t.id() == prev.id());
                    let in_class_body = node
                        .parent()
                        .filter(|p| p.kind() == "expression_statement")
                        .and_then(|p| p.parent())
                        .and_then(|b| b.parent())
                        .is_some_and(|c| c.kind() == "class_definition");
                    return in_type && in_class_body;
                }
                "function_definition" | "lambda" | "class_definition" | "module" => break,
                _ => {}
            }
            prev = node;
            match node.parent() {
                Some(p) => node = p,
                None => break,
            }
        }
    }
    class_body_by_text(site.source, site.pos.line)
}

fn complete_snippets(prefix: &str, in_class: bool) -> Option<Vec<CompletionItem>> {
    if prefix.is_empty() {
        return None;
    }
    let items: Vec<CompletionItem> = SNIPPETS
        .iter()
        .filter(|s| {
            if s.root_only && in_class {
                return false;
            }
            if s.class_only && !in_class {
                return false;
            }
            s.prefix.starts_with(prefix) || s.label.starts_with(prefix)
        })
        .map(|s| snippet_item(s.label, s.body))
        .collect();
    finalize(items)
}

/// REQ-CMP-14: snippets only at module/class-body statement level — never inside comments,
/// strings, function bodies or expressions.
fn complete_snippets_at(site: &Site) -> Option<Vec<CompletionItem>> {
    if site.in_string || in_line_comment(site.prefix) || site.prefix.trim_start() != site.word_pfx {
        return None;
    }
    // The cursor sits at the word's end, where the tree lookup can land on the enclosing
    // module/ERROR node; resolve scope from a point inside the word instead.
    let mut root = site.leaf?;
    while let Some(p) = root.parent() {
        root = p;
    }
    let col = (site.pos.character as usize).saturating_sub(site.word_pfx.len());
    let pt = tree_sitter::Point {
        row: site.pos.line as usize,
        column: col,
    };
    let inside = root.descendant_for_point_range(pt, pt)?;
    let in_class = snippet_scope(inside)?;
    complete_snippets(site.word_pfx, in_class)
}

// ── String-content extraction ─────────────────────────────────────────────────

/// Extract the text currently typed inside the string at the cursor.
fn string_prefix_at_cursor(source: &str, pos: Position) -> String {
    let prefix = line_prefix(source, pos.line, pos.character);
    // Find the last unmatched opening quote.
    let mut in_string = false;
    let mut quote_ch = ' ';
    let mut content = String::new();
    for ch in prefix.chars() {
        if !in_string {
            if ch == '"' || ch == '\'' {
                in_string = true;
                quote_ch = ch;
                content.clear();
            }
        } else if ch == quote_ch {
            // String ended — start fresh if there's another open quote later
            in_string = false;
            content.clear();
        } else {
            content.push(ch);
        }
    }
    if in_string { content } else { String::new() }
}

// ── Text-based call-context detection ─────────────────────────────────────────
// These helpers work on incomplete source (the typical editing scenario) by
// scanning the line prefix with a simple state machine.

/// True when `prefix` ends with an unclosed string literal.
fn is_in_open_string(prefix: &str) -> bool {
    let mut in_string = false;
    let mut quote_ch = ' ';
    for ch in prefix.chars() {
        if in_string {
            if ch == quote_ch {
                in_string = false;
            }
        } else if ch == '"' || ch == '\'' {
            in_string = true;
            quote_ch = ch;
        }
    }
    in_string
}

/// Return the innermost unclosed function-call's base name from `prefix`.
/// E.g. `relationship("Author", lazy="` → `"relationship"`.
fn innermost_call_name(prefix: &str) -> Option<String> {
    let chars: Vec<char> = prefix.chars().collect();
    let n = chars.len();
    let mut call_stack: Vec<String> = Vec::new();
    let mut in_string = false;
    let mut quote_ch = ' ';
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        if in_string {
            if ch == quote_ch {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match ch {
            '"' | '\'' => {
                in_string = true;
                quote_ch = ch;
            }
            '(' => {
                // Extract identifier (possibly dotted) immediately before this '('
                let func_end = i;
                let func_start = chars[..func_end]
                    .iter()
                    .rposition(|c| !c.is_alphanumeric() && *c != '_' && *c != '.')
                    .map(|p| p + 1)
                    .unwrap_or(0);
                let base: String = chars[func_start..func_end]
                    .iter()
                    .collect::<String>()
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .to_string();
                call_stack.push(base);
            }
            ')' => {
                call_stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    call_stack.last().filter(|s| !s.is_empty()).cloned()
}

/// Byte offset of the last unclosed opening quote in `prefix`.
fn open_quote_pos(prefix: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut open = None;
    for (i, ch) in prefix.char_indices() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
                open = None;
            }
            Some(_) => {}
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                open = Some(i);
            }
            None => {}
        }
    }
    open
}

/// If the cursor is inside a string that is the value of `key="…`, return the key name.
fn kwarg_key_for_string_value(prefix: &str) -> Option<String> {
    if !is_in_open_string(prefix) {
        return None;
    }
    // Find position of the last unclosed opening quote.
    let mut in_string = false;
    let mut quote_ch = ' ';
    let mut open_pos: Option<usize> = None;
    for (i, ch) in prefix.char_indices() {
        if in_string {
            if ch == quote_ch {
                in_string = false;
                open_pos = None;
            }
        } else if ch == '"' || ch == '\'' {
            in_string = true;
            quote_ch = ch;
            open_pos = Some(i);
        }
    }
    let open_pos = open_pos?;
    // Text before the opening quote must end with `key=`
    let before = prefix[..open_pos].trim_end();
    let before_eq = before.strip_suffix('=')?.trim_end();
    let key: String = before_eq
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if key.is_empty() { None } else { Some(key) }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Return completions for `pos` in `source`, or `None` outside recognized contexts (REQ-CMP-15).
/// Every item carries a `textEdit` over the text it completes (REQ-CMP-25).
pub fn provide_completions(
    uri: &Uri,
    source: &str,
    pos: Position,
    state: &WorkspaceState,
    roots: &[Uri],
) -> Option<Vec<CompletionItem>> {
    let mut items = complete_unanchored(uri, source, pos, state, roots)?;
    let prefix = line_prefix(source, pos.line, pos.character);
    let typed_string = is_in_open_string(&prefix).then(|| string_prefix_at_cursor(source, pos));
    let word = current_word(source, pos.line, pos.character);
    let cursor = Position {
        line: pos.line,
        character: prefix.len() as u32,
    };
    anchor_items(&mut items, cursor, typed_string.as_deref(), &word);
    Some(items)
}

/// REQ-CMP-25: replace exactly what the user typed. Without a `textEdit` a client replaces only
/// its own word (`[A-Za-z0-9_]`) before the cursor, so a value with a `.`, `-` or `, ` in it
/// (`tags.created_at`, `delete-orphan`) would land after the part already typed.
///
/// In a string the item completes the longest tail of the string text that its filter key
/// starts with (the whole `tags.cr`, the `na` of `Tag.na`); elsewhere it completes the word.
fn anchor_items(
    items: &mut [CompletionItem],
    pos: Position,
    typed_string: Option<&str>,
    word: &str,
) {
    for item in items {
        let key = item.filter_text.as_deref().unwrap_or(&item.label);
        let typed = match typed_string {
            Some(text) => text
                .char_indices()
                .map(|(i, _)| &text[i..])
                .find(|tail| key.starts_with(tail))
                .unwrap_or(""),
            None => word,
        };
        let start = Position {
            line: pos.line,
            character: pos.character.saturating_sub(typed.len() as u32),
        };
        let new_text = item
            .insert_text
            .take()
            .unwrap_or_else(|| item.label.clone());
        item.text_edit = Some(CompletionTextEdit::Edit(TextEdit {
            range: Range { start, end: pos },
            new_text,
        }));
    }
}

fn complete_unanchored(
    uri: &Uri,
    source: &str,
    pos: Position,
    state: &WorkspaceState,
    roots: &[Uri],
) -> Option<Vec<CompletionItem>> {
    let prefix = line_prefix(source, pos.line, pos.character);
    let str_pfx = string_prefix_at_cursor(source, pos);
    let word_pfx = current_word(source, pos.line, pos.character);
    let in_open_str = is_in_open_string(&prefix);

    // REQ-CMP-03: `op.` → Alembic operation names.
    if let Some(word) = op_dot_word(&prefix).filter(|_| state.migration_files.contains_key(uri)) {
        let items = op_items(word);
        return (!items.is_empty()).then_some(items);
    }

    let source_bytes = source.as_bytes();
    let tree_ref = state.tree_for(uri);
    let leaf = tree_ref.as_ref().map(|t| {
        let root = t.root_node();
        let cursor_pt = tree_sitter::Point {
            row: pos.line as usize,
            column: pos.character as usize,
        };
        root.descendant_for_point_range(cursor_pt, cursor_pt)
            .unwrap_or(root)
    });
    let site = Site {
        source,
        pos,
        prefix: &prefix,
        str_pfx: &str_pfx,
        word_pfx: &word_pfx,
        in_string: in_open_str,
        leaf,
        roots,
    };

    // REQ-CMP-23: strings inside a `Mapped[...]` annotation → model names.
    if in_open_str && in_mapped_annotation_string(&site) {
        return complete_model_names(&str_pfx, state);
    }

    // Text-based context detection — robust against incomplete source.
    match innermost_call_name(&prefix).as_deref() {
        // REQ-CMP-05: ForeignKey("…") → table.column targets
        Some("ForeignKey") if in_open_str => return complete_fk(&str_pfx, state),

        // REQ-CMP-06..10: relationship(…)
        Some("relationship") => return complete_relationship_site(&site, state),

        // REQ-CMP-11: mapped_column(…) kwargs (not inside a string)
        Some("mapped_column") if !in_open_str => {
            return complete_mapped_column_site(&prefix, &word_pfx);
        }

        _ => {}
    }

    // Tree-sitter for structural queries that need the full parse tree.
    let leaf = leaf?;

    let Some(call_node) = find_enclosing_call(leaf) else {
        // REQ-CMP-14: snippets at a non-call position
        return complete_snippets_at(&site);
    };

    let func_node = call_node.child_by_field_name("function")?;
    let func_text = node_text(func_node, source_bytes);
    let base_name = func_text
        .rsplit('.')
        .next()
        .unwrap_or(func_text)
        .to_string();
    let args_node = call_node.child_by_field_name("arguments");
    let arg_idx = args_node
        .map(|a| positional_arg_index(a, pos, source_bytes))
        .unwrap_or(0);
    let in_string_ts = matches!(
        leaf.kind(),
        "string" | "string_content" | "string_end" | "string_start"
    );

    // REQ-CMP-04: op.<name>(...) / batch_op.<name>(...) args → table/column. Any other callee
    // (`sa.Column`, `foo`) gets nothing from this rule.
    if in_string_ts && state.migration_files.contains_key(uri) {
        if let Some((batch, name)) = op_callee(func_text) {
            let op = OpCall {
                batch,
                name,
                call: call_node,
                leaf,
                arg_idx,
            };
            return complete_op_table_or_column(&op, &str_pfx, state, source_bytes);
        }
    }

    match base_name.as_str() {
        // REQ-CMP-12: __table_args__ constraint column strings. `Index`'s first positional is
        // its name; every other positional string of the constructs is a column.
        "Index" | "UniqueConstraint" | "PrimaryKeyConstraint" if in_string_ts => {
            let first_col_arg = usize::from(base_name == "Index");
            if arg_idx >= first_col_arg
                && kwarg_key_in_call(leaf, call_node, source_bytes).is_none()
            {
                return complete_local_columns(
                    call_node,
                    leaf,
                    state.migration_files.contains_key(uri),
                    &str_pfx,
                    state,
                    source_bytes,
                );
            }
        }

        // REQ-CMP-05 (multi-line): ForeignKey("…") → table.column targets
        "ForeignKey" if in_string_ts => return complete_fk(&str_pfx, state),

        // REQ-CMP-18/21/22 (strings in constructs outside the op rules)
        "ForeignKeyConstraint" | "association_proxy" | "validates" if in_string_ts => {
            let op = OpCall {
                batch: false,
                name: "",
                call: call_node,
                leaf,
                arg_idx,
            };
            return match base_name.as_str() {
                "ForeignKeyConstraint" => complete_fk_constraint(
                    &op,
                    state.migration_files.contains_key(uri),
                    &str_pfx,
                    state,
                    source_bytes,
                ),
                "association_proxy" => {
                    complete_association_proxy(&op, &str_pfx, state, source_bytes)
                }
                _ => complete_validates(&op, &str_pfx, state, source_bytes),
            };
        }

        // REQ-CMP-06..10 (multi-line): relationship(…) kwarg completions via AST
        "relationship" => {
            let site = Site {
                in_string: in_string_ts,
                leaf: Some(leaf),
                ..site
            };
            return complete_relationship_site(&site, state);
        }

        // REQ-CMP-11 (multi-line): mapped_column(…) kwargs
        "mapped_column" if !in_string_ts => {
            return complete_mapped_column_site(&prefix, &word_pfx);
        }

        // REQ-CMP-13: Model constructor → column/relationship keywords
        model_name if state.model_index.contains_key(model_name) => {
            let kwarg_pos_ts = args_node.and_then(|a| kwarg_position(a, pos, source_bytes));
            if !matches!(kwarg_pos_ts, Some(KwargPos::Value)) {
                return complete_model_constructor(model_name, &word_pfx, state);
            }
        }

        _ => {}
    }

    None
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{ColumnArgs, MappedType, Range};
    use crate::state::WorkspaceState;
    use std::collections::HashMap;
    use tower_lsp_server::ls_types::Uri;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }
    fn def_range() -> Range {
        Range::default()
    }

    fn parse_and_store(src: &str, u: &Uri, state: &WorkspaceState) {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(src, None).unwrap();
        state.parse_trees.insert(u.clone(), tree);
        state.file_sources.insert(u.clone(), src.to_string());
    }

    fn col(name: &str, key: Option<&str>) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: key.map(str::to_string),
            mapped_type: MappedType::Str,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: def_range(),
            full_range: def_range(),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn rel(name: &str, target: &str, is_list: bool) -> Relationship {
        Relationship {
            name: name.to_string(),
            target_model: target.to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: None,
            lazy: None,
            uselist: None,
            secondary: None,
            cascade: None,
            is_list,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: def_range(),
            full_range: def_range(),
            target_range: None,
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        }
    }

    fn new_model(name: &str, table: &str, cols: Vec<Column>) -> Model {
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: cols.into_iter().map(|c| (c.name.clone(), c)).collect(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: def_range(),
            full_range: def_range(),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn make_model_with_cols(
        state: &WorkspaceState,
        u: &Uri,
        name: &str,
        table: &str,
        cols: &[&str],
    ) {
        let cols = cols.iter().map(|c| col(c, None)).collect();
        state.update_file(u, vec![new_model(name, table, cols)]);
    }

    /// `User` (table `users`): own `email` stored as DB column `email_addr`, inherited `id`,
    /// own relationship `posts`, inherited relationship `audit`.
    fn make_user_with_inherited(state: &WorkspaceState, u: &Uri) {
        let mut m = new_model("User", "users", vec![col("email", Some("email_addr"))]);
        m.inherited
            .columns
            .insert("id".to_string(), col("id", None));
        m.relationships
            .insert("posts".to_string(), rel("posts", "Post", true));
        m.inherited
            .relationships
            .insert("audit".to_string(), rel("audit", "Audit", true));
        state.update_file(u, vec![m]);
    }

    fn mark_migration(state: &WorkspaceState, u: &Uri) {
        use crate::alembic::{DownRevision, MigrationFile};
        state.migration_files.insert(
            u.clone(),
            MigrationFile {
                revision: Some("a1".to_string()),
                down_revision: DownRevision::None,
                message: None,
                revision_range: None,
                down_revision_range: None,
                branch_labels: Vec::new(),
                depends_on: Vec::new(),
                op_calls: vec![],
                down_revision_refs: vec![],
                depends_on_refs: vec![],
            },
        );
    }

    /// Split `marked` at the `¦` cursor marker into (source, byte-column position).
    fn cursor(marked: &str) -> (String, Position) {
        let idx = marked.find('¦').unwrap();
        let before = &marked[..idx];
        let line = before.matches('\n').count() as u32;
        let col = (idx - before.rfind('\n').map(|i| i + 1).unwrap_or(0)) as u32;
        (
            marked.replacen('¦', "", 1),
            Position {
                line,
                character: col,
            },
        )
    }

    /// The text an item's `textEdit` writes.
    fn new_text(item: &CompletionItem) -> Option<&str> {
        match item.text_edit.as_ref()? {
            CompletionTextEdit::Edit(e) => Some(&e.new_text),
            CompletionTextEdit::InsertAndReplace(e) => Some(&e.new_text),
        }
    }

    /// The cursor line after accepting `label` the way a client applies a `textEdit`.
    fn accept(marked: &str, label: &str, u: &Uri, state: &WorkspaceState) -> String {
        let (src, pos) = cursor(marked);
        let items = complete_at(marked, u, state).unwrap_or_default();
        let item = items
            .iter()
            .find(|i| i.label == label)
            .unwrap_or_else(|| panic!("{label} not offered: {items:?}"));
        let Some(CompletionTextEdit::Edit(e)) = &item.text_edit else {
            panic!("{label} has no textEdit");
        };
        assert_eq!(e.range.end, pos, "the edit ends at the cursor");
        let line = src.lines().nth(pos.line as usize).unwrap_or_default();
        let (s, end) = (
            e.range.start.character as usize,
            e.range.end.character as usize,
        );
        format!("{}{}{}", &line[..s], e.new_text, &line[end..])
    }

    #[test]
    fn req_cmp_25_accepting_an_item_replaces_exactly_the_typed_text() {
        let state = string_kwarg_state();
        let u = uri("file:///models/post.py");
        // A dotted FK value replaces the whole typed `table.col` prefix (byte columns, so the
        // non-ASCII identifier before it must not shift the edit).
        assert_eq!(
            accept(
                "ü_id = mapped_column(ForeignKey(\"users.i¦\"))",
                "users.id",
                &u,
                &state
            ),
            "ü_id = mapped_column(ForeignKey(\"users.id\"))"
        );
        let rel = "    author = relationship(\"User\", ";
        // A hyphenated cascade token after a comma.
        assert_eq!(
            accept(
                &format!("{REL_HEAD}cascade=\"all, delete-or¦\")"),
                "delete-orphan",
                &u,
                &state
            ),
            format!("{rel}cascade=\"all, delete-orphan\")")
        );
        // A column after `Model.` inside an expression string.
        assert_eq!(
            accept(
                &format!("{REL_HEAD}order_by=\"Tag.la¦\")"),
                "label",
                &u,
                &state
            ),
            format!("{rel}order_by=\"Tag.label\")")
        );
        // Outside a string the quoted value replaces the typed word.
        assert_eq!(
            accept(&format!("{REL_HEAD}secondary=¦"), "tags", &u, &state),
            format!("{rel}secondary=\"tags\"")
        );
    }

    fn complete_at(marked: &str, u: &Uri, state: &WorkspaceState) -> Option<Vec<CompletionItem>> {
        complete_at_in(marked, u, state, &[])
    }

    fn complete_at_in(
        marked: &str,
        u: &Uri,
        state: &WorkspaceState,
        roots: &[Uri],
    ) -> Option<Vec<CompletionItem>> {
        let (src, pos) = cursor(marked);
        parse_and_store(&src, u, state);
        provide_completions(u, &src, pos, state, roots)
    }

    fn labels(items: &Option<Vec<CompletionItem>>) -> Vec<String> {
        items
            .as_ref()
            .map(|v| v.iter().map(|i| i.label.clone()).collect())
            .unwrap_or_default()
    }

    // ── REQ-CMP-03: op. completions ───────────────────────────────────────────

    #[test]
    fn req_cmp_03_op_dot_in_migration_returns_ops() {
        let state = WorkspaceState::new();
        let u = uri("file:///v1.py");
        let src = "from alembic import op\nrevision = 'a1'\ndef upgrade():\n    op.";
        parse_and_store(src, &u, &state);
        // Mark as migration file
        use crate::alembic::{DownRevision, MigrationFile};
        state.migration_files.insert(
            u.clone(),
            MigrationFile {
                revision: Some("a1".to_string()),
                down_revision: DownRevision::None,
                message: None,
                revision_range: None,
                down_revision_range: None,
                branch_labels: Vec::new(),
                depends_on: Vec::new(),
                op_calls: vec![],
                down_revision_refs: vec![],
                depends_on_refs: vec![],
            },
        );
        let pos = Position {
            line: 3,
            character: 7,
        }; // after "op."
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap();
        assert!(items.iter().any(|i| i.label == "add_column"), "{items:?}");
        assert!(items.iter().any(|i| i.label == "create_table"), "{items:?}");
    }

    #[test]
    fn req_cmp_03_op_dot_outside_migration_returns_none() {
        let state = WorkspaceState::new();
        let u = uri("file:///models.py");
        let src = "op.";
        parse_and_store(src, &u, &state);
        // No migration file registered
        let pos = Position {
            line: 0,
            character: 3,
        };
        assert!(provide_completions(&u, src, pos, &state, &[]).is_none());
    }

    // ── REQ-CMP-05: FK completions ────────────────────────────────────────────

    #[test]
    fn req_cmp_05_fk_string_returns_table_dot_col() {
        let state = WorkspaceState::new();
        let model_u = uri("file:///user.py");
        make_model_with_cols(&state, &model_u, "User", "users", &["id", "email"]);

        let u = uri("file:///post.py");
        let src =
            "from sqlalchemy import ForeignKey\nauthor_id = mapped_column(ForeignKey(\"us\"))";
        parse_and_store(src, &u, &state);
        let pos = Position {
            line: 1,
            character: 39,
        }; // inside "us" (on the 's')
        let items = provide_completions(&u, src, pos, &state, &[]);
        let items = items.unwrap_or_default();
        assert!(
            items.iter().any(|i| i.label.starts_with("users.")),
            "expected users.* items, got {items:?}"
        );
    }

    // ── REQ-CMP-06: relationship kwargs ──────────────────────────────────────

    #[test]
    fn req_cmp_06_relationship_kwarg_at_empty() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let src = "from sqlalchemy.orm import relationship\nauthor = relationship(";
        parse_and_store(src, &u, &state);
        let pos = Position {
            line: 1,
            character: src.lines().nth(1).unwrap().len() as u32,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(
            items.iter().any(|i| i.label == "back_populates="),
            "{items:?}"
        );
        assert!(items.iter().any(|i| i.label == "lazy="), "{items:?}");
    }

    #[test]
    fn req_cmp_06_kwarg_items_filter_on_the_bare_key() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let items = complete_at("author = relationship(back¦)", &u, &state).unwrap();
        let bp = items
            .iter()
            .find(|i| i.label == "back_populates=")
            .expect("back_populates= offered");
        assert_eq!(bp.filter_text.as_deref(), Some("back_populates"));
        assert_eq!(new_text(bp), Some("back_populates=\"$1\""));
    }

    #[test]
    fn req_cmp_08_cascade_singles_sort_before_combinations() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let items = complete_at("author = relationship(cascade=\"¦\")", &u, &state).unwrap();
        let got: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            got,
            vec![
                "save-update",
                "merge",
                "expunge",
                "delete",
                "delete-orphan",
                "refresh-expire",
                "all",
                "none",
                "all, delete-orphan",
                "save-update, merge",
            ]
        );
    }

    #[test]
    fn req_cmp_03_op_items_carry_one_line_detail() {
        let (state, u) = migration_with_users();
        let items = complete_at("def upgrade():\n    op.¦", &u, &state).unwrap();
        let add = items.iter().find(|i| i.label == "add_column").unwrap();
        // A partial name after `op.` keeps completing, filtered (clients re-request per key).
        let partial = labels(&complete_at("def upgrade():\n    op.add_¦", &u, &state));
        assert_eq!(partial, vec!["add_column"]);
        assert!(complete_at("def upgrade():\n    op.zzz¦", &u, &state).is_none());
        assert!(complete_at("def upgrade():\n    foo.op.add¦", &u, &state).is_none());
        assert!(
            add.detail
                .as_deref()
                .is_some_and(|d| !d.is_empty() && !d.contains('\n'))
        );
    }

    #[test]
    fn req_cmp_04_table_keyword_selects_table_slot_for_any_op() {
        let (state, u) = migration_with_users();
        for call in [
            "op.drop_index(\"ix\", table_name=\"¦\")",
            "op.drop_constraint(\"c\", table_name=\"¦\")",
            "op.create_foreign_key(\"fk\", source_table=\"¦\", referent_table=\"users\", local_cols=[\"a\"], remote_cols=[\"id\"])",
            "op.create_foreign_key(\"fk\", \"users\", referent_table=\"¦\", local_cols=[\"a\"], remote_cols=[\"id\"])",
        ] {
            let src = format!("def upgrade():\n    {call}");
            assert_eq!(
                labels(&complete_at(&src, &u, &state)),
                vec!["users"],
                "{call}"
            );
        }
        // Batch ops never complete a table.
        let src = "def upgrade():\n    with op.batch_alter_table(\"users\") as batch_op:\n        batch_op.drop_index(\"ix\", table_name=\"¦\")";
        assert!(complete_at(src, &u, &state).is_none());
    }

    // ── REQ-CMP-07: lazy= values ──────────────────────────────────────────────

    #[test]
    fn req_cmp_07_lazy_value_completions() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let src = "from sqlalchemy.orm import relationship\nauthor = relationship(lazy=\"";
        parse_and_store(src, &u, &state);
        let pos = Position {
            line: 1,
            character: src.lines().nth(1).unwrap().len() as u32,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(items.iter().any(|i| i.label == "joined"), "{items:?}");
        assert!(items.iter().any(|i| i.label == "selectin"), "{items:?}");
    }

    // ── REQ-CMP-08: cascade= values ───────────────────────────────────────────

    #[test]
    fn req_cmp_08_cascade_value_completions() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let src = "from sqlalchemy.orm import relationship\nauthor = relationship(cascade=\"";
        parse_and_store(src, &u, &state);
        let pos = Position {
            line: 1,
            character: src.lines().nth(1).unwrap().len() as u32,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(
            items.iter().any(|i| i.label == "all, delete-orphan"),
            "{items:?}"
        );
        assert!(
            items.iter().any(|i| i.label == "delete-orphan"),
            "{items:?}"
        );
    }

    #[test]
    fn req_cmp_08_cascade_after_existing_token() {
        // Regression: cascade="all, $CURSOR" on a multi-line relationship call.
        // innermost_call_name returns None (no `(` on the continuation line),
        // so the tree-sitter fallback must handle it.
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let src = "from sqlalchemy.orm import relationship\nauthor = relationship(\n    back_populates=\"bp\",\n    cascade=\"all, \"\n)";
        parse_and_store(src, &u, &state);
        // Line 3 is `    cascade="all, "` — cursor before the closing quote
        let line3 = src.lines().nth(3).unwrap();
        let char_pos = line3.find("all, ").unwrap() as u32 + "all, ".len() as u32;
        let pos = Position {
            line: 3,
            character: char_pos,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(
            items.iter().any(|i| i.label == "delete-orphan"),
            "multi-line cascade after existing token should offer delete-orphan; got {items:?}"
        );
    }

    // ── REQ-CMP-11: mapped_column kwargs ──────────────────────────────────────

    #[test]
    fn req_cmp_11_mapped_column_kwargs() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let src = "from sqlalchemy.orm import mapped_column\nid = mapped_column(";
        parse_and_store(src, &u, &state);
        let pos = Position {
            line: 1,
            character: src.lines().nth(1).unwrap().len() as u32,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(items.iter().any(|i| i.label == "primary_key="), "{items:?}");
        assert!(items.iter().any(|i| i.label == "nullable="), "{items:?}");
    }

    // ── REQ-CMP-14: snippets ──────────────────────────────────────────────────

    #[test]
    fn req_cmp_14_samodel_at_file_root() {
        let state = WorkspaceState::new();
        let u = uri("file:///new_model.py");
        let src = "samodel";
        parse_and_store(src, &u, &state);
        let pos = Position {
            line: 0,
            character: 7,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(items.iter().any(|i| i.label == "samodel"), "{items:?}");
    }

    // ── Multi-line call regressions ───────────────────────────────────────────

    #[test]
    fn multiline_fk_string_completions() {
        // ForeignKey(\n    "us|"\n) — ForeignKey( is on a different line
        let state = WorkspaceState::new();
        let model_u = uri("file:///user.py");
        make_model_with_cols(&state, &model_u, "User", "users", &["id"]);
        let u = uri("file:///post.py");
        let src = "from sqlalchemy import ForeignKey\nauthor_id = mapped_column(\n    ForeignKey(\n        \"us\"\n    )\n)";
        parse_and_store(src, &u, &state);
        // cursor inside "us" on line 3
        let pos = Position {
            line: 3,
            character: 10,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(
            items.iter().any(|i| i.label.starts_with("users.")),
            "multi-line ForeignKey should offer FK targets; got {items:?}"
        );
    }

    #[test]
    fn multiline_mapped_column_kwargs() {
        // mapped_column( on line 1, cursor before existing kwarg on line 2.
        // Needs complete source so tree-sitter can identify the enclosing call.
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let src =
            "from sqlalchemy.orm import mapped_column\nid = mapped_column(\n    nullable=False\n)";
        parse_and_store(src, &u, &state);
        // Cursor at (2, 4) — start of `nullable` but word_pfx="" since only spaces to the left
        let pos = Position {
            line: 2,
            character: 4,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(
            items.iter().any(|i| i.label == "primary_key="),
            "multi-line mapped_column should offer kwargs; got {items:?}"
        );
    }

    #[test]
    fn multiline_relationship_positional_string() {
        // relationship(\n    "Us|"\n) — positional model-name string on continuation line
        let state = WorkspaceState::new();
        let model_u = uri("file:///user.py");
        make_model_with_cols(&state, &model_u, "User", "users", &["id"]);
        let u = uri("file:///post.py");
        let src = "from sqlalchemy.orm import relationship\nauthor = relationship(\n    \"Us\"\n)";
        parse_and_store(src, &u, &state);
        // cursor inside "Us" on line 2 (after "Us")
        let pos = Position {
            line: 2,
            character: 7,
        };
        let items = provide_completions(&u, src, pos, &state, &[]).unwrap_or_default();
        assert!(
            items.iter().any(|i| i.label == "User"),
            "multi-line relationship positional string should offer model names; got {items:?}"
        );
    }

    // ── REQ-CMP-15: negative — plain Python → None ────────────────────────────

    #[test]
    fn req_cmp_15_plain_python_returns_none() {
        let state = WorkspaceState::new();
        let u = uri("file:///plain.py");
        let src = "def slugify(title):\n    return title.lower()";
        parse_and_store(src, &u, &state);
        // Cursor after "title." — no SA context
        let pos = Position {
            line: 1,
            character: 18,
        }; // after "title."
        // This line ends with "title.lower()" and cursor is inside lower() call
        // but "lower" is not an SA call, so should return None
        assert!(provide_completions(&u, src, pos, &state, &[]).is_none());
    }

    // ── 95p.1: op. boundary, op-call gating, kwarg values ─────────────────────

    #[test]
    fn cmp_03_op_dot_requires_word_boundary() {
        let state = WorkspaceState::new();
        let u = uri("file:///v1.py");
        mark_migration(&state, &u);
        assert!(complete_at("def upgrade():\n    loop.¦", &u, &state).is_none());
        assert!(complete_at("def upgrade():\n    foo.op.¦", &u, &state).is_none());
        let items = complete_at("def upgrade():\n    x = (op.¦", &u, &state);
        assert!(labels(&items).contains(&"add_column".to_string()));
    }

    fn migration_with_users() -> (WorkspaceState, Uri) {
        let state = WorkspaceState::new();
        make_user_with_inherited(&state, &uri("file:///models.py"));
        let u = uri("file:///v1.py");
        mark_migration(&state, &u);
        (state, u)
    }

    #[test]
    fn cmp_04_op_string_completes_only_in_table_or_column_positions() {
        let (state, u) = migration_with_users();
        // Not table positions → nothing.
        assert!(complete_at("def upgrade():\n    op.execute(\"¦\")", &u, &state).is_none());
        assert!(complete_at("def upgrade():\n    sa.Column(\"¦x\")", &u, &state).is_none());
        assert!(
            complete_at(
                "def upgrade():\n    op.create_index(\"¦\", \"users\", [\"a\"])",
                &u,
                &state
            )
            .is_none()
        );
        // Table positions.
        let items = complete_at(
            "def upgrade():\n    op.add_column(\"¦\", sa.Column(\"x\"))",
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["users"]);
        let items = complete_at(
            "def upgrade():\n    op.create_index(\"ix\", \"¦\", [\"a\"])",
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["users"]);
    }

    #[test]
    fn cmp_04_op_drop_column_offers_db_names_with_inherited() {
        let (state, u) = migration_with_users();
        let items = complete_at(
            "def upgrade():\n    op.drop_column(\"users\", \"¦\")",
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["email_addr", "id"]);
        let items = complete_at(
            "def upgrade():\n    op.drop_column(table_name=\"users\", column_name=\"¦\")",
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["email_addr", "id"]);
        let items = complete_at(
            "def upgrade():\n    with op.batch_alter_table(\"users\") as batch_op:\n        batch_op.drop_column(\"¦\")",
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["email_addr", "id"]);
    }

    #[test]
    fn cmp_06_value_after_equals_offers_only_that_vocabulary() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let items = complete_at("author = relationship(lazy=¦)", &u, &state);
        let l = labels(&items);
        assert!(!l.is_empty());
        assert!(
            l.iter().all(|x| LAZY_VALUES.iter().any(|(v, _)| v == x)),
            "{l:?}"
        );
        let sel = items
            .unwrap()
            .into_iter()
            .find(|i| i.label == "selectin")
            .unwrap();
        assert_eq!(new_text(&sel), Some("\"selectin\""));

        let items = complete_at("author = relationship(\"User\", cascade=¦)", &u, &state);
        assert!(labels(&items).contains(&"delete-orphan".to_string()));
        assert!(!labels(&items).contains(&"lazy".to_string()));

        // Unknown value vocabulary → nothing, never the kwarg list.
        assert!(complete_at("author = relationship(uselist=¦)", &u, &state).is_none());
        assert!(complete_at("id = mapped_column(default=¦)", &u, &state).is_none());
        // Key position still completes kwargs.
        let items = complete_at("id = mapped_column(primary_key=True, ¦)", &u, &state);
        assert!(labels(&items).contains(&"nullable=".to_string()));
    }

    // ── 95p.2: __table_args__ columns ─────────────────────────────────────────

    #[test]
    fn cmp_12_table_args_columns_offer_db_names_with_inherited() {
        let state = WorkspaceState::new();
        let mut m = new_model("Post", "posts", vec![col("title", Some("post_title"))]);
        m.inherited
            .columns
            .insert("id".to_string(), col("id", None));
        state.update_file(&uri("file:///models.py"), vec![m]);
        let u = uri("file:///post.py");
        let wrap = |call: &str| {
            format!(
                "class Post(Base):\n    __tablename__ = \"posts\"\n    __table_args__ = ({call},)"
            )
        };
        for call in [
            "Index(\"ix\", \"¦\")",
            "UniqueConstraint(\"¦\")",
            "PrimaryKeyConstraint(\"¦\")",
        ] {
            let items = complete_at(&wrap(call), &u, &state);
            assert_eq!(labels(&items), vec!["id", "post_title"], "{call}");
        }
        // Index name argument and `name=` kwarg are not columns.
        assert!(complete_at(&wrap("Index(\"¦\")"), &u, &state).is_none());
        assert!(complete_at(&wrap("UniqueConstraint(\"a\", name=\"¦\")"), &u, &state).is_none());
    }

    // ── 95p.3: back_populates target resolution ───────────────────────────────

    #[test]
    fn cmp_09_back_populates_reads_target_from_enclosing_assignment() {
        let state = WorkspaceState::new();
        make_user_with_inherited(&state, &uri("file:///user.py"));
        let u = uri("file:///post.py");
        for ann in [
            "Mapped[\"User\"]",
            "Mapped[List[\"User\"]]",
            "Mapped[list[\"User\"]]",
            "Mapped[Optional[\"User\"]]",
        ] {
            let src = format!(
                "class Post(Base):\n    author: {ann} = relationship(\n        back_populates=\"¦\",\n    )"
            );
            let items = complete_at(&src, &u, &state);
            assert_eq!(labels(&items), vec!["audit", "posts"], "{ann}");
        }
        // The relationship's positional target wins over the annotation.
        let src = "class Post(Base):\n    x: Mapped[list[\"Wrong\"]] = relationship(\n        \"User\",\n        back_populates=\"¦\",\n    )";
        assert_eq!(
            labels(&complete_at(src, &u, &state)),
            vec!["audit", "posts"]
        );
        // Unterminated source falls back to the text.
        let src =
            "class Post(Base):\n    author: Mapped[\"User\"] = relationship(back_populates=\"¦";
        assert_eq!(
            labels(&complete_at(src, &u, &state)),
            vec!["audit", "posts"]
        );
        // After `=` (no quote yet) values are inserted quoted.
        let src =
            "class Post(Base):\n    author: Mapped[\"User\"] = relationship(back_populates=¦)";
        let items = complete_at(src, &u, &state).unwrap();
        assert_eq!(new_text(&items[0]), Some("\"audit\""));
    }

    // ── 95p.4: snippets ───────────────────────────────────────────────────────

    #[test]
    fn cmp_14_snippets_only_at_statement_level() {
        let state = WorkspaceState::new();
        let u = uri("file:///new.py");
        assert!(complete_at("def f():\n    sa¦", &u, &state).is_none());
        assert!(complete_at("class A:\n    def f(self):\n        sa¦", &u, &state).is_none());
        assert!(complete_at("# sa¦", &u, &state).is_none());
        assert!(complete_at("x = 1  # sa¦", &u, &state).is_none());
        assert!(complete_at("x = \"sa¦\"", &u, &state).is_none());
        assert!(complete_at("x = sa¦", &u, &state).is_none());
    }

    #[test]
    fn cmp_14_root_and_class_snippet_sets() {
        let state = WorkspaceState::new();
        let u = uri("file:///new.py");
        let root = labels(&complete_at("sa¦", &u, &state));
        assert_eq!(root, vec!["sa", "sabase", "saimport", "samodel", "saorm"]);
        let class = labels(&complete_at("class A:\n    sa¦", &u, &state));
        assert!(class.contains(&"sapk".to_string()) && class.contains(&"sacol".to_string()));
        assert!(!class.contains(&"sabase".to_string()));
    }

    // ── 95p.5 / f5e: DB names, ordering, inherited attributes ─────────────────

    #[test]
    fn cmp_05_fk_targets_use_db_names_and_inherited_columns() {
        let state = WorkspaceState::new();
        make_user_with_inherited(&state, &uri("file:///user.py"));
        let u = uri("file:///post.py");
        let items = complete_at("author_id = mapped_column(ForeignKey(\"¦\"))", &u, &state);
        assert_eq!(labels(&items), vec!["users.email_addr", "users.id"]);
        let items = items.unwrap();
        assert!(items.iter().all(|i| i.sort_text.is_some()));
        assert_eq!(items[1].detail.as_deref(), Some("User.id (str)"));
    }

    #[test]
    fn cmp_13_constructor_includes_inherited_attributes_in_order() {
        let state = WorkspaceState::new();
        make_user_with_inherited(&state, &uri("file:///user.py"));
        let u = uri("file:///use.py");
        let items = complete_at("u = User(¦)", &u, &state);
        assert_eq!(labels(&items), vec!["email=", "id=", "audit=", "posts="]);
    }

    // ── Non-char-boundary column safety ──────────────────────────────────────

    #[test]
    fn line_prefix_does_not_panic_mid_multibyte_char() {
        // "х" (Cyrillic) is bytes 2..4; col=3 lands inside it.
        let src = "x х y";
        assert_eq!(line_prefix(src, 0, 3), "x ");
        // Also safe when col is past the line entirely.
        assert_eq!(line_prefix(src, 0, 1000), src);
    }

    // ── REQ-CMP-17 / REQ-SEK-02,03: string-evaluated relationship kwargs ─────────

    /// `Post` (rel `author` → `User`), `User` (email + inherited id), `Tag`, and a Core table
    /// `post_tags` declared in `models/tables.py`.
    fn string_kwarg_state() -> WorkspaceState {
        use crate::model::types::{CoreTable, FileFacts};
        let state = WorkspaceState::new();
        let mut post = new_model("Post", "posts", vec![col("title", None)]);
        post.relationships
            .insert("author".to_string(), rel("author", "User", false));
        state.update_file(&uri("file:///models/post.py"), vec![post]);
        make_user_with_inherited(&state, &uri("file:///models/user.py"));
        make_model_with_cols(
            &state,
            &uri("file:///models/tag.py"),
            "Tag",
            "tags",
            &["label"],
        );
        state.file_facts.insert(
            uri("file:///models/tables.py"),
            FileFacts {
                core_tables: vec![CoreTable {
                    name: "post_tags".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        state
    }

    const REL_HEAD: &str = "class Post(Base):\n    author = relationship(\"User\", ";

    #[test]
    fn req_cmp_17_secondary_completes_orm_and_core_tables() {
        let state = string_kwarg_state();
        let u = uri("file:///models/post.py");
        let items = complete_at(&format!("{REL_HEAD}secondary=\"po¦"), &u, &state).unwrap();
        let got: Vec<(&str, Option<&str>)> = items
            .iter()
            .map(|i| (i.label.as_str(), i.detail.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("post_tags", Some("Core table post_tags (models/tables.py)")),
                ("posts", Some("Model Post")),
            ]
        );
        assert!(
            items
                .iter()
                .all(|i| i.kind == Some(CompletionItemKind::STRUCT))
        );
        let all = complete_at(&format!("{REL_HEAD}secondary=\"¦"), &u, &state);
        assert_eq!(labels(&all), vec!["post_tags", "posts", "tags", "users"]);
    }

    #[test]
    fn req_cmp_17_bare_secondary_value_offers_quoted_tables_only_when_empty() {
        let state = string_kwarg_state();
        let u = uri("file:///models/post.py");
        let items = complete_at(&format!("{REL_HEAD}secondary=¦"), &u, &state).unwrap();
        let tags = items.iter().find(|i| i.label == "tags").unwrap();
        assert_eq!(new_text(tags), Some("\"tags\""));
        // A typed identifier is a Core table variable: the Python LSP's.
        assert!(complete_at(&format!("{REL_HEAD}secondary=po¦"), &u, &state).is_none());
    }

    #[test]
    fn req_cmp_17_schema_tables_complete_as_schema_dot_name() {
        use crate::model::types::{CoreTable, FileFacts};
        let state = string_kwarg_state();
        state.file_facts.insert(
            uri("file:///models/audit.py"),
            FileFacts {
                core_tables: vec![CoreTable {
                    name: "link".to_string(),
                    schema: Some("s".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let u = uri("file:///models/post.py");
        assert_eq!(
            labels(&complete_at(
                &format!("{REL_HEAD}secondary=\"s.li¦"),
                &u,
                &state
            )),
            vec!["s.link"]
        );
        assert_eq!(
            accept(
                &format!("{REL_HEAD}secondary=\"s.li¦\")"),
                "s.link",
                &u,
                &state
            ),
            "    author = relationship(\"User\", secondary=\"s.link\")"
        );
        // The bare name is not how SQLAlchemy keys a schema table.
        assert!(
            !labels(&complete_at(
                &format!("{REL_HEAD}secondary=\"li¦"),
                &u,
                &state
            ))
            .contains(&"link".to_string())
        );
    }

    #[test]
    fn req_cmp_17_head_position_offers_models_own_and_target_first() {
        let state = string_kwarg_state();
        let u = uri("file:///models/post.py");
        let items = complete_at(&format!("{REL_HEAD}foreign_keys=\"[¦"), &u, &state);
        // Own model (Post), then the relationship target (User), then the rest.
        assert_eq!(labels(&items), vec!["Post", "User", "Tag"]);
        assert!(
            items
                .unwrap()
                .iter()
                .all(|i| i.kind == Some(CompletionItemKind::CLASS))
        );
        let after_op = complete_at(
            &format!("{REL_HEAD}primaryjoin=\"Post.id == U¦"),
            &u,
            &state,
        );
        assert_eq!(labels(&after_op), vec!["User"]);
    }

    #[test]
    fn req_cmp_17_after_model_dot_offers_columns_including_inherited() {
        let state = string_kwarg_state();
        let u = uri("file:///models/post.py");
        let items = complete_at(&format!("{REL_HEAD}foreign_keys=\"[User.¦"), &u, &state).unwrap();
        let got: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        // Declared `email` and inherited `id`; relationships (`posts`, `audit`) are not offered.
        assert_eq!(got, vec!["email", "id"]);
        assert!(
            items
                .iter()
                .all(|i| i.kind == Some(CompletionItemKind::FIELD))
        );
        assert!(items[1].detail.as_deref().unwrap().ends_with(" · User.id"));
        let filtered = complete_at(&format!("{REL_HEAD}order_by=\"User.e¦"), &u, &state);
        assert_eq!(labels(&filtered), vec!["email"]);
    }

    #[test]
    fn req_cmp_17_silent_for_second_dot_unknown_head_and_other_calls() {
        let state = string_kwarg_state();
        let u = uri("file:///models/post.py");
        // Second dot: ColumnElement members belong to the Python LSP.
        assert!(complete_at(&format!("{REL_HEAD}order_by=\"User.id.¦"), &u, &state).is_none());
        // Not an indexed model.
        assert!(complete_at(&format!("{REL_HEAD}primaryjoin=\"Nope.¦"), &u, &state).is_none());
        // f-string values are skipped.
        assert!(complete_at(&format!("{REL_HEAD}secondary=f\"¦"), &u, &state).is_none());
        assert!(complete_at(&format!("{REL_HEAD}foreign_keys=f\"[User.¦"), &u, &state).is_none());
        // A lookalike call is not a relationship.
        let lookalike = complete_at(
            "class Post(Base):\n    x = other(secondary=\"po¦",
            &u,
            &state,
        );
        assert!(lookalike.is_none());
        // `lazy` keeps its own completions (no model names leak in).
        let lazy = complete_at(&format!("{REL_HEAD}lazy=\"sel¦"), &u, &state);
        assert_eq!(labels(&lazy), vec!["select", "selectin"]);
    }

    #[test]
    fn req_cmp_17_terminated_multiline_call() {
        let state = string_kwarg_state();
        let u = uri("file:///models/post.py");
        let src = "class Post(Base):\n    author = relationship(\n        \"User\",\n        foreign_keys=\"[User.¦]\",\n    )\n";
        let items = complete_at(src, &u, &state);
        assert_eq!(labels(&items), vec!["email", "id"]);
    }

    // ── REQ-CMP-18..24: strings naming columns, relationships and models ──────

    /// `User` (users: email_addr, id; rels audit, posts) and `Post` (posts: title, user_id).
    fn str_site_state() -> WorkspaceState {
        let state = WorkspaceState::new();
        make_user_with_inherited(&state, &uri("file:///models.py"));
        make_model_with_cols(
            &state,
            &uri("file:///posts.py"),
            "Post",
            "posts",
            &["title", "user_id"],
        );
        state
    }

    fn str_site_migration() -> (WorkspaceState, Uri) {
        let state = str_site_state();
        let u = uri("file:///v1.py");
        mark_migration(&state, &u);
        (state, u)
    }

    #[test]
    fn req_cmp_18_fk_constraint_lists() {
        let state = str_site_state();
        let u = uri("file:///user.py");
        let wrap = |call: &str| {
            format!(
                "class User(Base):\n    __tablename__ = \"users\"\n    __table_args__ = ({call},)"
            )
        };
        let items = complete_at(
            &wrap("ForeignKeyConstraint([\"¦\"], [\"posts.title\"])"),
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["email_addr", "id"]);
        let items = complete_at(
            &wrap("ForeignKeyConstraint(columns=[\"¦\"], refcolumns=[])"),
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["email_addr", "id"]);
        let items = complete_at(&wrap("ForeignKeyConstraint([\"id\"], [\"¦\"])"), &u, &state);
        assert_eq!(
            labels(&items),
            vec![
                "posts.title",
                "posts.user_id",
                "users.email_addr",
                "users.id"
            ]
        );
        let items = complete_at(
            &wrap("ForeignKeyConstraint([\"id\"], [\"users.i¦\"])"),
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["users.id"]);
        // Name kwarg and cursor outside any string → nothing.
        assert!(
            complete_at(
                &wrap("ForeignKeyConstraint([\"id\"], [\"posts.id\"], name=\"¦\")"),
                &u,
                &state
            )
            .is_none()
        );
        assert!(
            complete_at(
                &wrap("ForeignKeyConstraint([¦], [\"posts.id\"])"),
                &u,
                &state
            )
            .is_none()
        );
    }

    #[test]
    fn req_cmp_18_fk_constraint_inside_create_table() {
        let (state, u) = str_site_migration();
        let wrap = |t: &str| {
            format!(
                "def upgrade():\n    op.create_table(\"{t}\", sa.Column(\"x\"), sa.ForeignKeyConstraint([\"¦\"], [\"users.id\"]))"
            )
        };
        let items = complete_at(&wrap("posts"), &u, &state);
        assert_eq!(labels(&items), vec!["title", "user_id"]);
        // No model maps the table → nothing.
        assert!(complete_at(&wrap("badges"), &u, &state).is_none());
        let items = complete_at(
            "def upgrade():\n    op.create_table(\"posts\", sa.ForeignKeyConstraint([\"user_id\"], [\"¦\"]))",
            &u,
            &state,
        );
        assert!(labels(&items).contains(&"users.id".to_string()));
    }

    #[test]
    fn req_cmp_19_create_foreign_key_columns() {
        let (state, u) = str_site_migration();
        let at = |call: &str| complete_at(&format!("def upgrade():\n    {call}"), &u, &state);
        let posts = vec!["title", "user_id"];
        let users = vec!["email_addr", "id"];
        assert_eq!(
            labels(&at(
                "op.create_foreign_key(\"fk\", \"posts\", \"users\", [\"¦\"], [\"id\"])"
            )),
            posts
        );
        assert_eq!(
            labels(&at(
                "op.create_foreign_key(\"fk\", \"posts\", \"users\", [\"user_id\"], [\"¦\"])"
            )),
            users
        );
        assert_eq!(
            labels(&at(
                "op.create_foreign_key(\"fk\", source_table=\"posts\", referent_table=\"users\", local_cols=[\"¦\"], remote_cols=[\"id\"])"
            )),
            posts
        );
        assert_eq!(
            labels(&at(
                "op.create_foreign_key(\"fk\", \"posts\", \"users\", [\"user_id\"], remote_cols=[\"¦\"])"
            )),
            users
        );
        // Unknown tables → nothing.
        assert!(
            at("op.create_foreign_key(\"fk\", \"nope\", \"users\", [\"¦\"], [\"id\"])").is_none()
        );
        assert!(
            at("op.create_foreign_key(\"fk\", \"posts\", \"nope\", [\"user_id\"], [\"¦\"])")
                .is_none()
        );
        // Batch: local list uses the batch table, remote the referent at positional 1.
        let batch = |call: &str| {
            complete_at(
                &format!(
                    "def upgrade():\n    with op.batch_alter_table(\"posts\") as batch_op:\n        {call}"
                ),
                &u,
                &state,
            )
        };
        assert_eq!(
            labels(&batch(
                "batch_op.create_foreign_key(\"fk\", \"users\", [\"¦\"], [\"id\"])"
            )),
            posts
        );
        assert_eq!(
            labels(&batch(
                "batch_op.create_foreign_key(\"fk\", \"users\", [\"user_id\"], [\"¦\"])"
            )),
            users
        );
    }

    #[test]
    fn req_cmp_20_index_constraint_columns() {
        let (state, u) = str_site_migration();
        let at = |call: &str| complete_at(&format!("def upgrade():\n    {call}"), &u, &state);
        let posts = vec!["title", "user_id"];
        for op in [
            "create_index",
            "create_unique_constraint",
            "create_primary_key",
        ] {
            assert_eq!(
                labels(&at(&format!("op.{op}(\"n\", \"posts\", [\"¦\"])"))),
                posts,
                "{op}"
            );
            assert_eq!(
                labels(&at(&format!(
                    "op.{op}(\"n\", table_name=\"posts\", columns=[\"¦\"])"
                ))),
                posts,
                "{op}"
            );
        }
        let items = complete_at(
            "def upgrade():\n    with op.batch_alter_table(\"posts\") as batch_op:\n        batch_op.create_index(\"ix\", [\"¦\"])",
            &u,
            &state,
        );
        assert_eq!(labels(&items), posts);
        // The table slot offers workspace tables; the name slot nothing.
        assert_eq!(
            labels(&at("op.create_index(\"ix\", \"¦\")")),
            vec!["posts", "users"]
        );
        assert_eq!(
            labels(&at("op.create_index(table_name=\"¦\")")),
            vec!["posts", "users"]
        );
        assert!(at("op.create_index(\"¦\", \"posts\", [\"a\"])").is_none());
        // Unknown table → nothing.
        assert!(at("op.create_index(\"ix\", \"nope\", [\"¦\"])").is_none());
    }

    fn proxy_state() -> WorkspaceState {
        let state = WorkspaceState::new();
        let mut user = new_model("User", "users", vec![col("id", None)]);
        user.relationships
            .insert("tags".to_string(), rel("tags", "Tag", true));
        let mut tag = new_model("Tag", "tags", vec![col("id", None), col("name", None)]);
        tag.relationships
            .insert("owner".to_string(), rel("owner", "User", false));
        state.update_file(&uri("file:///user.py"), vec![user]);
        state.update_file(&uri("file:///tag.py"), vec![tag]);
        state
    }

    #[test]
    fn req_cmp_21_association_proxy() {
        let state = proxy_state();
        let u = uri("file:///user.py");
        let wrap = |call: &str| format!("class User(Base):\n    names = {call}");
        let items = complete_at(&wrap("association_proxy(\"¦\", \"name\")"), &u, &state);
        assert_eq!(labels(&items), vec!["tags"]);
        assert_eq!(items.unwrap()[0].detail.as_deref(), Some("list[Tag]"));
        let items = complete_at(&wrap("association_proxy(\"tags\", \"¦\")"), &u, &state);
        assert_eq!(labels(&items), vec!["id", "name", "owner"]);
        let items = complete_at(
            &wrap("association_proxy(target_collection=\"tags\", attr=\"na¦\")"),
            &u,
            &state,
        );
        assert_eq!(labels(&items), vec!["name"]);
        // Unresolved relationship, other kwargs, cursor outside the string → nothing.
        assert!(complete_at(&wrap("association_proxy(\"tagz\", \"¦\")"), &u, &state).is_none());
        assert!(
            complete_at(
                &wrap("association_proxy(\"tags\", creator=\"¦\")"),
                &u,
                &state
            )
            .is_none()
        );
        assert!(complete_at(&wrap("association_proxy(\"tags\", ¦)"), &u, &state).is_none());
        // Outside a model class → nothing.
        assert!(complete_at("names = association_proxy(\"¦\", \"name\")", &u, &state).is_none());
    }

    #[test]
    fn req_cmp_22_validates() {
        let state = str_site_state();
        let u = uri("file:///user.py");
        let src = "class User(Base):\n    @validates(\"¦\")\n    def check(self, key, value):\n        return value";
        let items = complete_at(src, &u, &state);
        assert_eq!(labels(&items), vec!["email", "id", "audit", "posts"]);
        let src = "class User(Base):\n    @orm.validates(\"email\", \"po¦\")\n    def check(self, key, value):\n        return value";
        assert_eq!(labels(&complete_at(src, &u, &state)), vec!["posts"]);
        // Keyword arguments, non-model classes, module-level functions → nothing.
        let src = "class User(Base):\n    @validates(\"email\", include_removes=\"¦\")\n    def check(self, key, value):\n        return value";
        assert!(complete_at(src, &u, &state).is_none());
        let src = "class Plain:\n    @validates(\"¦\")\n    def check(self, key, value):\n        return value";
        assert!(complete_at(src, &u, &state).is_none());
        let src = "@validates(\"¦\")\ndef check(key, value):\n    return value";
        assert!(complete_at(src, &u, &state).is_none());
    }

    #[test]
    fn req_cmp_23_mapped_annotation_strings() {
        let state = str_site_state();
        let u = uri("file:///comment.py");
        for ann in [
            "Mapped[\"¦\"]",
            "Mapped[list[\"¦\"]]",
            "Mapped[List[\"¦\"]]",
            "Mapped[Optional[\"¦\"]]",
        ] {
            let src = format!("class Comment(Base):\n    author: {ann} = relationship()");
            assert_eq!(
                labels(&complete_at(&src, &u, &state)),
                vec!["Post", "User"],
                "{ann}"
            );
        }
        let src = "class Comment(Base):\n    author: Mapped[\"Us¦\"] = relationship()";
        assert_eq!(labels(&complete_at(src, &u, &state)), vec!["User"]);
        // Other strings and positions are not model names.
        for src in [
            "class Comment(Base):\n    author: int = foo(\"¦\")",
            "class Comment(Base):\n    author = other[\"¦\"]",
            "class Comment(Base):\n    author: Mapped[int] = mapped_column(\"¦\")",
            "def f(author: Mapped[\"¦\"]):\n    pass",
        ] {
            assert!(
                !labels(&complete_at(src, &u, &state)).contains(&"User".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn req_cmp_24_dotted_relationship_target() {
        let state = WorkspaceState::new();
        let model = |name: &str, table: &str| new_model(name, table, vec![col("id", None)]);
        state.update_file(
            &uri("file:///work/src/app/models/user.py"),
            vec![model("User", "users")],
        );
        state.update_file(
            &uri("file:///work/src/pkg/__init__.py"),
            vec![model("Item", "items")],
        );
        state.update_file(
            &uri("file:///elsewhere/out/side.py"),
            vec![model("Out", "outs")],
        );
        let roots = [uri("file:///work")];
        let u = uri("file:///work/post.py");
        let at = |t: &str| {
            complete_at_in(
                &format!("class Post(Base):\n    author = relationship(\"{t}¦\")"),
                &u,
                &state,
                &roots,
            )
        };
        assert_eq!(labels(&at("models.")), vec!["user"]);
        assert_eq!(labels(&at("models.user.")), vec!["User"]);
        assert_eq!(labels(&at("app.models.")), vec!["user"]);
        assert_eq!(labels(&at("app.models.user.")), vec!["User"]);
        // The leading `src` segment is not a module path segment.
        assert!(at("src.").is_none());
        assert!(at("src.app.").is_none());
        assert_eq!(labels(&at("app.")), vec!["models"]);
        assert_eq!(labels(&at("models.us")), vec!["user"]);
        assert_eq!(labels(&at("pkg.")), vec!["Item"]);
        // No contiguous match, nothing after the class, empty segment → nothing.
        assert!(at("nomatch.").is_none());
        assert!(at("models.user.User.").is_none());
        assert!(at("user.models.").is_none());
        assert!(at("models..").is_none());
        // Absolute-path segments and models outside every root are not module paths.
        assert!(at("work.").is_none());
        assert!(at("elsewhere.").is_none());
        assert!(at("out.").is_none());
        // Without a root nothing is relative to anything.
        assert!(
            complete_at(
                "class Post(Base):\n    author = relationship(\"models.¦\")",
                &u,
                &state
            )
            .is_none()
        );
        // Undotted targets are still model names.
        assert_eq!(labels(&at("Us")), vec!["User"]);
    }

    #[test]
    fn req_cmp_18_create_table_constraint_columns() {
        let (state, u) = str_site_migration();
        let at = |t: &str, c: &str| {
            complete_at(
                &format!("def upgrade():\n    op.create_table(\"{t}\", sa.Column(\"x\"), {c})"),
                &u,
                &state,
            )
        };
        let posts = vec!["title", "user_id"];
        for c in [
            "sa.UniqueConstraint(\"¦\")",
            "sa.PrimaryKeyConstraint(\"¦\")",
            "sa.Index(\"ix\", \"¦\")",
        ] {
            assert_eq!(labels(&at("posts", c)), posts, "{c}");
            // No model maps the table → nothing.
            assert!(at("badges", c).is_none(), "{c}");
        }
        // Index's first argument is its name.
        assert!(at("posts", "sa.Index(\"¦\")").is_none());
        assert!(at("posts", "sa.UniqueConstraint(\"title\", name=\"¦\")").is_none());
    }

    #[test]
    fn req_cmp_19_batch_referent_table_names() {
        let (state, u) = str_site_migration();
        let batch = |call: &str| {
            complete_at(
                &format!(
                    "def upgrade():\n    with op.batch_alter_table(\"posts\") as batch_op:\n        {call}"
                ),
                &u,
                &state,
            )
        };
        let tables = vec!["posts", "users"];
        assert_eq!(
            labels(&batch(
                "batch_op.create_foreign_key(\"fk\", \"¦\", [\"a\"], [\"b\"])"
            )),
            tables
        );
        assert_eq!(
            labels(&batch(
                "batch_op.create_foreign_key(\"fk\", referent_table=\"¦\", local_cols=[\"a\"], remote_cols=[\"id\"])"
            )),
            tables
        );
        // The constraint name is not a table.
        assert!(batch("batch_op.create_foreign_key(\"¦\", \"users\", [\"a\"], [\"b\"])").is_none());
    }

    #[test]
    fn req_cmp_19_crlf_source_counts_arguments() {
        let (state, u) = str_site_migration();
        let src = "def upgrade():\r\n    op.create_foreign_key(\r\n        \"fk\",\r\n        \"posts\",\r\n        \"users\",\r\n        [\"user_id\"],\r\n        [\"¦\"],\r\n    )";
        assert_eq!(
            labels(&complete_at(src, &u, &state)),
            vec!["email_addr", "id"]
        );
    }

    #[test]
    fn req_cmp_21_association_proxy_ignores_methods() {
        let state = proxy_state();
        let u = uri("file:///user.py");
        let src = "class User(Base):\n    def m(self):\n        names = association_proxy(\"¦\", \"name\")";
        assert!(complete_at(src, &u, &state).is_none());
    }

    #[test]
    fn req_cmp_22_validates_ignores_nested_functions() {
        let state = str_site_state();
        let u = uri("file:///user.py");
        let src = "class User(Base):\n    def m(self):\n        @validates(\"¦\")\n        def inner(key, value):\n            return value";
        assert!(complete_at(src, &u, &state).is_none());
    }

    #[test]
    fn req_cmp_23_mapped_annotation_strings_only_in_class_body_code() {
        let state = str_site_state();
        let u = uri("file:///comment.py");
        for src in [
            "class C(Base):\n    # author: Mapped[\"¦\"]",
            "class C(Base):\n    \"\"\"Doc\n    author: Mapped[\"¦\"]\n    \"\"\"",
            "def f():\n    author: Mapped[\"¦\"] = None",
            "author: Mapped[\"¦\"] = None",
        ] {
            assert!(
                !labels(&complete_at(src, &u, &state)).contains(&"User".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn req_cmp_24_dotted_target_keeps_same_named_classes() {
        let state = WorkspaceState::new();
        for dir in ["a", "b"] {
            state.update_file(
                &uri(&format!("file:///work/{dir}/user.py")),
                vec![new_model(
                    "User",
                    &format!("{dir}_users"),
                    vec![col("id", None)],
                )],
            );
        }
        let roots = [uri("file:///work")];
        let u = uri("file:///work/post.py");
        let at = |t: &str| {
            complete_at_in(
                &format!("class Post(Base):\n    author = relationship(\"{t}¦\")"),
                &u,
                &state,
                &roots,
            )
        };
        // Both files contribute although the class name repeats.
        assert_eq!(labels(&at("a.user.")), vec!["User"]);
        assert_eq!(labels(&at("b.user.")), vec!["User"]);
        assert_eq!(labels(&at("a.")), vec!["user"]);
        assert_eq!(labels(&at("b.")), vec!["user"]);
    }

    #[test]
    fn req_cmp_24_dotted_target_uses_outermost_root() {
        let state = WorkspaceState::new();
        state.update_file(
            &uri("file:///work/pkg/app/models/user.py"),
            vec![new_model("User", "users", vec![col("id", None)])],
        );
        let u = uri("file:///work/post.py");
        for roots in [
            [uri("file:///work"), uri("file:///work/pkg")],
            [uri("file:///work/pkg"), uri("file:///work")],
        ] {
            let items = complete_at_in(
                "class Post(Base):\n    author = relationship(\"pkg.app.¦\")",
                &u,
                &state,
                &roots,
            );
            assert_eq!(labels(&items), vec!["models"]);
        }
    }
}
