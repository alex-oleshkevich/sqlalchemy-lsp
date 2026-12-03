use tower_lsp_server::ls_types::{
    ParameterInformation, ParameterLabel, Position, SignatureHelp, SignatureInformation, Uri,
};

use crate::{
    model::types::{ColumnArgs, MappedType},
    state::WorkspaceState,
};

// ── Static signatures ─────────────────────────────────────────────────────────

struct SigInfo {
    label: &'static str,
    params: &'static [(&'static str, &'static str)],
}

const OP_SIGNATURES: &[SigInfo] = &[
    SigInfo {
        label: "op.add_column(table_name, column, *, schema=None)",
        params: &[
            ("table_name", "Table to add the column to."),
            ("column", "sa.Column() object to add."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.drop_column(table_name, column_name, *, schema=None)",
        params: &[
            ("table_name", "Table to remove the column from."),
            ("column_name", "Name of the column to remove."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.alter_column(table_name, column_name, *, nullable=None, new_column_name=None, type_=None, server_default=None, existing_type=None)",
        params: &[
            ("table_name", "Table containing the column."),
            ("column_name", "Column to alter."),
            ("nullable=None", "New nullable setting."),
            ("new_column_name=None", "Rename the column."),
            ("type_=None", "New type for the column."),
            ("server_default=None", "New server-side default expression."),
            ("existing_type=None", "Current type (required by some DBs)."),
        ],
    },
    SigInfo {
        label: "op.create_table(table_name, *columns, **kw)",
        params: &[
            ("table_name", "Name of the new table."),
            ("*columns", "sa.Column() objects."),
            ("**kw", "Additional keyword arguments."),
        ],
    },
    SigInfo {
        label: "op.drop_table(table_name, *, schema=None)",
        params: &[
            ("table_name", "Table to drop."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.create_index(index_name, table_name, columns, *, unique=False, schema=None)",
        params: &[
            ("index_name", "Index name."),
            ("table_name", "Table to index."),
            ("columns", "List of column names or expressions."),
            ("unique=False", "Create a unique index."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.drop_index(index_name, table_name=None, *, schema=None)",
        params: &[
            ("index_name", "Index to drop."),
            ("table_name=None", "Table (required for some dialects)."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.create_unique_constraint(constraint_name, table_name, columns, *, schema=None)",
        params: &[
            ("constraint_name", "Constraint name."),
            ("table_name", "Table to constrain."),
            ("columns", "Columns to include."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.drop_constraint(constraint_name, table_name, *, type_=None, schema=None)",
        params: &[
            ("constraint_name", "Constraint to drop."),
            ("table_name", "Table holding the constraint."),
            ("type_=None", "Constraint type hint."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.create_foreign_key(constraint_name, source_table, referent_table, local_cols, remote_cols)",
        params: &[
            ("constraint_name", "Constraint name."),
            ("source_table", "Table holding the FK."),
            ("referent_table", "Table being referenced."),
            ("local_cols", "Local column names."),
            ("remote_cols", "Referenced column names."),
        ],
    },
    SigInfo {
        label: "op.create_check_constraint(constraint_name, table_name, condition, *, schema=None)",
        params: &[
            ("constraint_name", "Constraint name."),
            ("table_name", "Table to constrain."),
            ("condition", "SQL condition expression."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.rename_table(old_table_name, new_table_name, *, schema=None)",
        params: &[
            ("old_table_name", "Current table name."),
            ("new_table_name", "New table name."),
            ("schema=None", "Optional schema name."),
        ],
    },
    SigInfo {
        label: "op.execute(sqltext, *, execution_options=immutabledict({}))",
        params: &[
            ("sqltext", "SQL string or ClauseElement to execute."),
            ("execution_options=immutabledict({})", "Execution options."),
        ],
    },
    SigInfo {
        label: "op.bulk_insert(table, rows, *, multiinsert=True)",
        params: &[
            ("table", "Table object to insert into."),
            ("rows", "List of dicts to insert."),
            ("multiinsert=True", "Use multi-row INSERT syntax."),
        ],
    },
];

const FK_SIG: SigInfo = SigInfo {
    label: "ForeignKey(target: str)",
    params: &[("target: str", r#"Target column in "table.column" format."#)],
};

const REL_SIG: SigInfo = SigInfo {
    label: "relationship(target, *, back_populates=, lazy=, uselist=, secondary=, cascade=, order_by=, foreign_keys=, viewonly=)",
    params: &[
        ("target", "The target model class or its name as a string."),
        (
            "back_populates=",
            "Attribute name on the target that mirrors this relationship.",
        ),
        (
            "lazy=",
            "Loading strategy: select, joined, subquery, selectin, raise, dynamic, noload.",
        ),
        (
            "uselist=",
            "True for collection, False for scalar (defaults based on cardinality).",
        ),
        (
            "secondary=",
            "Association table for many-to-many relationships.",
        ),
        (
            "cascade=",
            "Cascade rules: save-update, merge, delete, delete-orphan, all.",
        ),
        ("order_by=", "Ordering applied to the collection."),
        (
            "foreign_keys=",
            "Explicit FK columns when multiple FKs ambiguate the join.",
        ),
        ("viewonly=", "True makes the relationship read-only."),
    ],
};

const MC_SIG: SigInfo = SigInfo {
    label: "mapped_column(type_=, *, primary_key=, nullable=, unique=, index=, default=, server_default=, name=, ForeignKey())",
    params: &[
        (
            "type_=",
            "Column type (e.g. String, Integer). Often inferred from Mapped[…].",
        ),
        (
            "primary_key=",
            "True to mark as primary key (default: False).",
        ),
        (
            "nullable=",
            "Allow NULL values (default: True unless primary_key).",
        ),
        ("unique=", "Add a unique constraint (default: False)."),
        ("index=", "Add a column index (default: False)."),
        ("default=", "Python-side default value or callable."),
        ("server_default=", "Server-side default SQL expression."),
        (
            "name=",
            "Explicit DB column name when different from the attribute name.",
        ),
        ("ForeignKey()", "Foreign-key constraint for this column."),
    ],
};

// ── Text helpers ──────────────────────────────────────────────────────────────

/// The innermost named call enclosing the cursor, found by scanning the source text before
/// the cursor across lines.
struct CallCtx<'a> {
    /// Dotted callee name, e.g. `sa.ForeignKey`.
    full_name: &'a str,
    /// Top-level commas between the opening `(` and the cursor.
    active: u32,
    /// Byte offset where the current argument starts.
    arg_start: usize,
}

struct Frame {
    bracket: u8,
    pos: usize,
    commas: u32,
    arg_start: usize,
}

/// Dotted name immediately before the `(` at byte offset `open`.
fn callee_before(text: &str, open: usize) -> &str {
    let trimmed = text[..open].trim_end_matches(char::is_whitespace);
    let start = trimmed
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .map(|i| i + trimmed[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    &trimmed[start..]
}

/// Scan `prefix` (all text before the cursor) tracking brackets of every kind, strings
/// (including triple-quoted) and comments, and return the innermost named call. Commas
/// nested inside `[...]`, `{...}`, `(...)` or strings do not count.
fn enclosing_call(prefix: &str) -> Option<CallCtx<'_>> {
    let b = prefix.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            q @ (b'"' | b'\'') => {
                let triple = b[i..].starts_with(&[q, q, q]);
                i += if triple { 3 } else { 1 };
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if triple {
                        if b[i..].starts_with(&[q, q, q]) {
                            i += 3;
                            break;
                        }
                    } else if b[i] == q {
                        i += 1;
                        break;
                    } else if b[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            c @ (b'(' | b'[' | b'{') => stack.push(Frame {
                bracket: c,
                pos: i,
                commas: 0,
                arg_start: i + 1,
            }),
            b')' | b']' | b'}' => {
                stack.pop();
            }
            b',' => {
                if let Some(top) = stack.last_mut() {
                    top.commas += 1;
                    top.arg_start = i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    stack.iter().rev().find_map(|f| {
        if f.bracket != b'(' {
            return None;
        }
        let full_name = callee_before(prefix, f.pos);
        if full_name.is_empty() {
            return None;
        }
        Some(CallCtx {
            full_name,

            active: f.commas,
            arg_start: f.arg_start.min(prefix.len()),
        })
    })
}

/// When the cursor is inside a keyword argument (`key=`), return the key name so
/// we can match it against parameter labels for REQ-SIG-09.
fn kwarg_key(arg_text: &str) -> Option<String> {
    let trimmed = arg_text.trim_start();
    let key: String = trimmed
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if key.is_empty() {
        return None;
    }
    let rest = trimmed[key.len()..].trim_start();
    (rest.starts_with('=') && !rest.starts_with("==")).then_some(key)
}

/// Index of the parameter whose label is `key=` in a static signature.
fn static_kwarg_index(sig: &SigInfo, key: &str) -> Option<u32> {
    sig.params
        .iter()
        .position(|(p, _)| p.trim_end_matches('=') == key)
        .map(|i| i as u32)
}

fn col_param_label(name: &str, mt: &MappedType, args: &ColumnArgs) -> String {
    let optional = args.nullable || args.default.is_some() || args.server_default.is_some();
    if optional {
        if matches!(mt, MappedType::Optional(_)) {
            format!("{name}: {mt} = …")
        } else {
            format!("{name}: Optional[{mt}] = …")
        }
    } else {
        format!("{name}: {mt}")
    }
}

fn col_param_doc(args: &ColumnArgs) -> &'static str {
    let optional = args.nullable || args.default.is_some() || args.server_default.is_some();
    if optional { "optional" } else { "required" }
}

// ── Synthesized constructor ───────────────────────────────────────────────────

fn synthesize_constructor(
    model_name: &str,
    arg_text: &str,
    active_commas: u32,
    state: &WorkspaceState,
) -> Option<SignatureHelp> {
    let (_, model) = state.find_model(model_name)?;

    // Inherited columns first (base-class order), then the model's own, each in
    // declaration order; a declared column overrides an inherited one of the same name.
    let mut inherited: Vec<_> = model
        .inherited
        .columns
        .values()
        .filter(|c| !model.columns.contains_key(&c.name))
        .collect();
    inherited.sort_by(|a, b| {
        (a.name_range.start_line, a.name_range.start_col, &a.name).cmp(&(
            b.name_range.start_line,
            b.name_range.start_col,
            &b.name,
        ))
    });
    let mut own: Vec<_> = model.columns.values().collect();
    own.sort_by(|a, b| {
        (a.name_range.start_line, a.name_range.start_col, &a.name).cmp(&(
            b.name_range.start_line,
            b.name_range.start_col,
            &b.name,
        ))
    });
    let cols: Vec<_> = inherited.into_iter().chain(own).collect();

    let param_labels: Vec<String> = cols
        .iter()
        .map(|c| col_param_label(&c.name, &c.mapped_type, &c.args))
        .collect();
    let label = format!("{}({})", model_name, param_labels.join(", "));

    let parameters: Vec<ParameterInformation> = cols
        .iter()
        .zip(&param_labels)
        .map(|(c, l)| ParameterInformation {
            label: ParameterLabel::Simple(l.clone()),
            documentation: Some(tower_lsp_server::ls_types::Documentation::String(
                col_param_doc(&c.args).into(),
            )),
        })
        .collect();

    // REQ-SIG-09: if inside a kwarg, find that column's index
    let last = cols.len().saturating_sub(1) as u32;
    let active = kwarg_key(arg_text)
        .and_then(|key| cols.iter().position(|c| c.name == key))
        .map(|i| i as u32)
        .unwrap_or(active_commas)
        .min(last);

    Some(SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation: Some(tower_lsp_server::ls_types::Documentation::String(format!(
                "Synthesized from {model_name}'s mapped columns."
            ))),
            parameters: Some(parameters),
            active_parameter: Some(active),
        }],
        active_signature: Some(0),
        active_parameter: Some(active),
    })
}

// ── Static signature builder ──────────────────────────────────────────────────

fn static_sig(sig: &SigInfo, active: u32) -> SignatureHelp {
    let clamped = active.min(sig.params.len().saturating_sub(1) as u32);
    let parameters = sig
        .params
        .iter()
        .map(|(label, doc)| ParameterInformation {
            label: ParameterLabel::Simple(label.to_string()),
            documentation: Some(tower_lsp_server::ls_types::Documentation::String(
                doc.to_string(),
            )),
        })
        .collect();

    SignatureHelp {
        signatures: vec![SignatureInformation {
            label: sig.label.to_string(),
            documentation: None,
            parameters: Some(parameters),
            active_parameter: Some(clamped),
        }],
        active_signature: Some(0),
        active_parameter: Some(clamped),
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// All text of `source` before `pos` (character column converted to a byte offset).
fn text_before(source: &str, pos: Position) -> Option<&str> {
    let mut offset = 0usize;
    let mut lines = source.split_inclusive('\n');
    for _ in 0..pos.line {
        offset += lines.next()?.len();
    }
    let line = lines.next().unwrap_or("");
    let content = line.trim_end_matches(['\n', '\r']);
    let col = crate::util::positions::safe_byte_col(content, pos.character as usize);
    Some(&source[..offset + col])
}

pub fn provide_signature_help(
    _uri: &Uri,
    source: &str,
    pos: Position,
    state: &WorkspaceState,
) -> Option<SignatureHelp> {
    let prefix = text_before(source, pos)?;
    let call = enclosing_call(prefix)?;
    let base_name = call.full_name.rsplit('.').next().unwrap_or(call.full_name);
    let active = call.active;
    let arg_text = &prefix[call.arg_start..];

    // Dispatch on base name
    match base_name {
        "ForeignKey" => Some(static_sig(&FK_SIG, active)),
        "relationship" => {
            // REQ-SIG-09: kwarg-aware active param for relationship too
            let active_kw = kwarg_key(arg_text)
                .and_then(|key| static_kwarg_index(&REL_SIG, &key))
                .unwrap_or(active);
            Some(static_sig(&REL_SIG, active_kw))
        }
        "mapped_column" => {
            let active_kw = kwarg_key(arg_text)
                .and_then(|key| static_kwarg_index(&MC_SIG, &key))
                .unwrap_or(active);
            Some(static_sig(&MC_SIG, active_kw))
        }
        // op.* — only in Alembic context
        name if source.contains("op.") => {
            if let Some(op_name) = call.full_name.strip_prefix("op.") {
                let sig = OP_SIGNATURES
                    .iter()
                    .find(|s| s.label.starts_with(&format!("op.{op_name}(")))?;
                Some(static_sig(sig, active))
            } else {
                // Not an op call — try model constructor
                synthesize_constructor(name, arg_text, active, state)
            }
        }
        name => synthesize_constructor(name, arg_text, active, state),
    }
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{Column, ColumnArgs, MappedType, Range};
    use crate::state::WorkspaceState;
    use std::collections::HashMap;

    fn uri(s: &str) -> tower_lsp_server::ls_types::Uri {
        s.parse().unwrap()
    }
    fn rng(sl: u32, sc: u32, el: u32, ec: u32) -> Range {
        Range {
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
        }
    }
    fn pos(line: u32, ch: u32) -> Position {
        Position {
            line,
            character: ch,
        }
    }

    fn col(name: &str, mt: MappedType, nullable: bool, rng: Range) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: mt,
            args: ColumnArgs {
                nullable,
                explicit_nullable_false: false,
                explicit_nullable_true: false,
                primary_key: false,
                unique: false,
                index: false,
                default: None,
                server_default: None,
                unresolved_alias: false,
            },
            foreign_key: None,
            doc: None,
            name_range: rng,
            full_range: rng,
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    // ── REQ-SIG-04: ForeignKey signature ─────────────────────────────────────

    #[test]
    fn req_sig_04_foreignkey_signature() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let src = "    x = ForeignKey(\"users.|id\")";
        // Cursor after "users. (pos 25 = inside the string)
        let help = provide_signature_help(&u, src, pos(0, 24), &state).unwrap();
        assert!(help.signatures[0].label.contains("ForeignKey(target"));
        assert_eq!(help.active_parameter, Some(0));
    }

    // ── REQ-SIG-05: relationship signature ───────────────────────────────────

    #[test]
    fn req_sig_05_relationship_signature() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let src = "    posts = relationship(\"Post\", back_populates=";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        assert!(help.signatures[0].label.contains("relationship(target"));
        // back_populates is param index 1
        assert_eq!(help.active_parameter, Some(1));
    }

    // ── REQ-SIG-06: mapped_column signature ──────────────────────────────────

    #[test]
    fn req_sig_06_mapped_column_signature() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let src = "    id = mapped_column(";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        assert!(help.signatures[0].label.contains("mapped_column(type_="));
        assert_eq!(help.active_parameter, Some(0));
    }

    // ── REQ-SIG-07/08: synthesized constructor ────────────────────────────────

    #[test]
    fn req_sig_07_08_constructor_synthesized() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");

        let id_col = col("id", MappedType::Int, false, rng(1, 4, 1, 6));
        let email_col = col("email", MappedType::Str, false, rng(2, 4, 2, 9));
        let bio_col = col("bio", MappedType::Str, true, rng(3, 4, 3, 7));

        let mut model = crate::model::types::Model {
            name: "User".to_string(),
            table_name: Some("users".to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        };
        model.columns.insert("id".into(), id_col);
        model.columns.insert("email".into(), email_col);
        model.columns.insert("bio".into(), bio_col);
        state.update_file(&u, vec![model]);

        let src = "u = User(";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        let label = &help.signatures[0].label;
        assert!(label.starts_with("User("), "label: {label}");
        assert!(label.contains("id: int"), "label: {label}");
        assert!(label.contains("email: str"), "label: {label}");
        assert!(
            label.contains("Optional"),
            "nullable bio should be optional: {label}"
        );
    }

    // ── REQ-SIG-09: kwarg-aware active param ─────────────────────────────────

    #[test]
    fn req_sig_09_kwarg_active_param() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");

        let id_col = col("id", MappedType::Int, false, rng(1, 4, 1, 6));
        let email_col = col("email", MappedType::Str, false, rng(2, 4, 2, 9));

        let mut model = crate::model::types::Model {
            name: "User".to_string(),
            table_name: Some("users".to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        };
        model.columns.insert("id".into(), id_col);
        model.columns.insert("email".into(), email_col);
        state.update_file(&u, vec![model]);

        // Cursor inside email= kwarg (second column alphabetically: email(0), id(1) by sort order)
        // Actually sorted by line: id is line 1, email is line 2 → id=0, email=1
        let src = "u = User(email=";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        // email is the second param (index 1 when sorted by line: id=0, email=1)
        assert_eq!(
            help.active_parameter,
            Some(1),
            "email kwarg should highlight param 1"
        );
    }

    // ── REQ-SIG-10: op.* signatures ──────────────────────────────────────────

    #[test]
    fn req_sig_10_op_add_column() {
        let state = WorkspaceState::new();
        let u = uri("file:///mig.py");
        let src = "    op.add_column(\"posts\", ";
        // source must contain "op." to hit the Alembic branch
        let src_with_op = format!("# alembic op.\n{src}");
        let help =
            provide_signature_help(&u, &src_with_op, pos(1, (src.len()) as u32), &state).unwrap();
        assert!(
            help.signatures[0]
                .label
                .contains("op.add_column(table_name, column")
        );
        assert_eq!(help.active_parameter, Some(1)); // after 1 comma
    }

    // ── REQ-SIG-11: plain Python → None ──────────────────────────────────────

    #[test]
    fn req_sig_11_plain_python_no_signature() {
        let state = WorkspaceState::new();
        let u = uri("file:///plain.py");
        let src = "result = print(";
        assert!(provide_signature_help(&u, src, pos(0, src.len() as u32), &state).is_none());
    }

    #[test]
    fn does_not_panic_mid_multibyte_char() {
        // "х" (Cyrillic) occupies bytes 2..4; character=3 lands inside it.
        let state = WorkspaceState::new();
        let u = uri("file:///plain.py");
        let src = "x х y";
        assert!(provide_signature_help(&u, src, pos(0, 3), &state).is_none());
    }

    #[test]
    fn sig_03_continuation_line_counts_across_lines() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let src =
            "    posts = relationship(\n        \"Post\",\n        foreign_keys=[a, b], \n        ";
        let help = provide_signature_help(&u, src, pos(3, 8), &state).unwrap();
        assert!(help.signatures[0].label.contains("relationship(target"));
        assert_eq!(help.active_parameter, Some(2));
    }

    #[test]
    fn sig_03_commas_in_brackets_and_strings_ignored() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let src =
            "x = relationship(\"Post\", foreign_keys=[a, b], order_by={1: 2, 3: 4}, lazy=\"a,b\", ";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        assert_eq!(help.active_parameter, Some(4));
    }

    #[test]
    fn sig_08_no_double_optional() {
        let args = ColumnArgs::default();
        let mt = MappedType::Optional(Box::new(MappedType::Str));
        assert_eq!(col_param_label("bio", &mt, &args), "bio: Optional[str] = …");
    }

    fn user_model() -> crate::model::types::Model {
        crate::model::types::Model {
            name: "User".to_string(),
            table_name: Some("users".to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    #[test]
    fn sig_09_kwarg_branch_clamped() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let mut model = user_model();
        model.columns.insert(
            "id".into(),
            col("id", MappedType::Int, false, rng(1, 4, 1, 6)),
        );
        state.update_file(&u, vec![model]);
        let src = "u = User(zzz=1, yyy=2, xxx=";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        assert_eq!(help.active_parameter, Some(0));
    }

    #[test]
    fn sig_07_constructor_includes_inherited_columns() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let mut model = user_model();
        model.columns.insert(
            "email".into(),
            col("email", MappedType::Str, false, rng(5, 4, 5, 9)),
        );
        model.inherited.columns.insert(
            "id".into(),
            col("id", MappedType::Int, false, rng(2, 4, 2, 6)),
        );
        state.update_file(&u, vec![model]);
        let src = "u = User(";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        assert_eq!(help.signatures[0].label, "User(id: int, email: str)");
    }

    #[test]
    fn sig_07_zero_column_model_has_empty_parameter_list() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        state.update_file(&u, vec![user_model()]);
        let src = "u = User(";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        assert_eq!(help.signatures[0].label, "User()");
        assert_eq!(
            help.signatures[0].parameters.as_ref().map(Vec::len),
            Some(0)
        );
        assert_eq!(help.active_parameter, Some(0));
    }

    #[test]
    fn sig_10_unsupported_op_has_no_signature() {
        let state = WorkspaceState::new();
        let u = uri("file:///mig.py");
        let src = "from alembic import op\nop.not_a_real_op(";
        assert!(provide_signature_help(&u, src, pos(1, 17), &state).is_none());
        // A supported op in the same file still answers.
        let src = "from alembic import op\nop.drop_table(";
        assert!(provide_signature_help(&u, src, pos(1, 14), &state).is_some());
    }

    #[test]
    fn sig_12_unknown_typed_column_renders_its_annotation_text() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let mut model = user_model();
        model.columns.insert(
            "payload".into(),
            col(
                "payload",
                MappedType::Unknown("Decimal".to_string()),
                false,
                rng(1, 4, 1, 11),
            ),
        );
        state.update_file(&u, vec![model]);
        let src = "u = User(";
        let help = provide_signature_help(&u, src, pos(0, src.len() as u32), &state).unwrap();
        assert_eq!(help.signatures[0].label, "User(payload: Decimal)");
    }
}
