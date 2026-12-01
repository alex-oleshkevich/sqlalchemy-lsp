use crate::model::types::Range;

/// Returns `true` if the source is likely a SQLAlchemy model file.
/// Deliberately broad — a false positive means one extra parse; a false
/// negative means a model goes un-indexed.
pub fn has_sqlalchemy_indicators(source: &str) -> bool {
    source.contains("from sqlalchemy")
        || source.contains("import sqlalchemy")
        || source.contains("Mapped[")
        || source.contains("mapped_column")
        || source.contains("DeclarativeBase")
}

/// Returns `true` if the source is likely an Alembic migration file.
pub fn has_alembic_indicators(source: &str) -> bool {
    source.contains("from alembic") || source.contains("import alembic")
}

/// `text` contains `name` as a whole identifier (not as part of a longer one).
pub(crate) fn mentions_ident(text: &str, name: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, m)| {
        !text[..i].chars().next_back().is_some_and(is_ident)
            && !text[i + m.len()..].chars().next().is_some_and(is_ident)
    })
}

/// Extract the UTF-8 text of a tree-sitter node from the original source bytes.
pub fn node_text<'a>(node: tree_sitter::Node, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.start_byte()..node.end_byte()]).unwrap_or("")
}

/// Convert a tree-sitter node's span to our line/col `Range`.
pub fn ts_range(node: tree_sitter::Node) -> Range {
    Range {
        start_line: node.start_position().row as u32,
        start_col: node.start_position().column as u32,
        end_line: node.end_position().row as u32,
        end_col: node.end_position().column as u32,
    }
}

/// Unwrap an `expression_statement` node to its inner expression.
/// In tree-sitter-python 0.25, assignments and other expressions are always
/// wrapped in an `expression_statement` container node.
pub(crate) fn unwrap_expr_stmt(node: tree_sitter::Node) -> tree_sitter::Node {
    if node.kind() == "expression_statement" {
        node.named_child(0).unwrap_or(node)
    } else {
        node
    }
}

/// The content of a Python string literal: the string prefix (`r`, `b`, `f`, `u` and their
/// two-letter combinations, any case) and the quotes (single, double or triple) are removed and
/// the triple-quoted content is trimmed. Text without a prefix or quotes is returned with stray
/// quote characters trimmed from both ends.
pub(crate) fn strip_string_quotes(s: &str) -> &str {
    let s = strip_string_prefix(s);
    for delim in ["\"\"\"", "'''"] {
        if let Some(inner) = s
            .strip_prefix(delim)
            .and_then(|rest| rest.strip_suffix(delim))
        {
            return inner.trim();
        }
    }
    s.trim_matches('"').trim_matches('\'')
}

/// Drops a one- or two-letter string prefix that sits directly before the first quote.
/// Anything else (an identifier, a bracket, no quote at all) is returned unchanged.
fn strip_string_prefix(s: &str) -> &str {
    let Some(quote_at) = s.find(['"', '\'']) else {
        return s;
    };
    let (prefix, rest) = s.split_at(quote_at);
    let is_prefix =
        (1..=2).contains(&prefix.len()) && prefix.chars().all(|c| "rRbBuUfF".contains(c));
    if is_prefix { rest } else { s }
}

fn is_quote(b: u8) -> bool {
    b == b'"' || b == b'\''
}

/// Content range (between the quotes) of the plain string literal `r` covers. Accepts the node
/// range (quotes included) or an already-trimmed content range; anything else (an attribute, a
/// class symbol, an f-string, a multi-line literal) is not a string site. Extractors differ on
/// whether a literal's range includes its quotes, so consumers normalise through this.
pub(crate) fn content_range(source: &str, r: Range) -> Option<Range> {
    if r.start_line != r.end_line || r.end_col <= r.start_col {
        return None;
    }
    let line = source.lines().nth(r.start_line as usize)?.as_bytes();
    let (start, end) = (r.start_col as usize, r.end_col as usize);
    if end > line.len() {
        return None;
    }
    // Already the content: bracketed by one matching quote on each side.
    if start > 0 && end < line.len() && is_quote(line[start - 1]) && line[start - 1] == line[end] {
        return Some(r);
    }
    let slice = &line[start..end];
    let prefix = slice.iter().take_while(|b| b.is_ascii_alphabetic()).count();
    if prefix > 2 || slice[..prefix].iter().any(|b| matches!(b, b'f' | b'F')) {
        return None;
    }
    let body = &slice[prefix..];
    let q = *body.first()?;
    if !is_quote(q) {
        return None;
    }
    let qlen = if body.len() >= 6 && body[1] == q && body[2] == q {
        3
    } else {
        1
    };
    if body.len() <= 2 * qlen || !body[body.len() - qlen..].iter().all(|b| *b == q) {
        return None;
    }
    Some(Range {
        start_line: r.start_line,
        start_col: (start + prefix + qlen) as u32,
        end_line: r.end_line,
        end_col: (end - qlen) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sa_indicators_detect_common_patterns() {
        assert!(has_sqlalchemy_indicators("from sqlalchemy import String"));
        assert!(has_sqlalchemy_indicators("import sqlalchemy as sa"));
        assert!(has_sqlalchemy_indicators("id: Mapped[int]"));
        assert!(has_sqlalchemy_indicators("mapped_column(Integer)"));
        assert!(has_sqlalchemy_indicators(
            "class Base(DeclarativeBase): pass"
        ));
        assert!(!has_sqlalchemy_indicators("x = 1\nprint(x)"));
    }

    #[test]
    fn alembic_indicators_detect_imports() {
        assert!(has_alembic_indicators("from alembic import op"));
        assert!(has_alembic_indicators("import alembic"));
        assert!(!has_alembic_indicators("# just a comment"));
    }

    #[test]
    fn strip_string_quotes_handles_degenerate_triple_quotes() {
        assert_eq!(strip_string_quotes("\"\"\""), "");
        assert_eq!(strip_string_quotes("'''"), "");
        assert_eq!(strip_string_quotes("\"\"\"\"\"\""), "");
        assert_eq!(strip_string_quotes("\"\"\"\""), "");
        assert_eq!(strip_string_quotes("''''"), "");
        assert_eq!(strip_string_quotes("\"\"\" hi \"\"\""), "hi");
        assert_eq!(strip_string_quotes("\"\"\" doc \"\"\""), "doc");
        assert_eq!(strip_string_quotes("\"users\""), "users");
    }

    #[test]
    fn strip_string_quotes_removes_every_prefix_case() {
        let prefixes = [
            "", "r", "R", "b", "B", "u", "U", "f", "F", "rb", "Rb", "br", "BR",
        ];
        for prefix in prefixes.iter().chain(["fr", "rf", "Rf"].iter()) {
            for literal in [format!("{prefix}\"users\""), format!("{prefix}'users'")] {
                assert_eq!(strip_string_quotes(&literal), "users", "{literal}");
            }
            for literal in [
                format!("{prefix}\"\"\"doc\"\"\""),
                format!("{prefix}'''doc'''"),
            ] {
                assert_eq!(strip_string_quotes(&literal), "doc", "{literal}");
            }
        }
    }

    #[test]
    fn strip_string_quotes_keeps_raw_triple_quoted_docstring_content() {
        assert_eq!(strip_string_quotes("r\"\"\"doc\"\"\""), "doc");
        assert_eq!(strip_string_quotes("rb'''  doc  '''"), "doc");
    }

    #[test]
    fn strip_string_quotes_leaves_unprefixed_text_alone() {
        assert_eq!(strip_string_quotes("Mapped[int]"), "Mapped[int]");
        assert_eq!(strip_string_quotes("rb"), "rb");
        assert_eq!(strip_string_quotes("Foo\""), "Foo");
        assert_eq!(strip_string_quotes("ab\"x\""), "ab\"x");
        assert_eq!(strip_string_quotes("xyz'a'"), "xyz'a");
    }

    #[test]
    fn unwrap_expr_stmt_yields_the_inner_expression() {
        let src = "name\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        let tree = parser.parse(src, None).expect("parse");
        let stmt = tree.root_node().named_child(0).expect("statement");
        assert_eq!(stmt.kind(), "expression_statement");
        assert_eq!(unwrap_expr_stmt(stmt).kind(), "identifier");
        assert_eq!(
            unwrap_expr_stmt(unwrap_expr_stmt(stmt)).kind(),
            "identifier"
        );
    }

    #[test]
    fn content_range_accepts_node_and_content_ranges_only() {
        let src = "x(\"users.id\") y(User.id) z('a.b') w(f\"a.{b}\")";
        let r = |s: u32, e: u32| Range {
            start_line: 0,
            start_col: s,
            end_line: 0,
            end_col: e,
        };
        // Node range with quotes → content.
        assert_eq!(content_range(src, r(2, 12)), Some(r(3, 11)));
        // Already content.
        assert_eq!(content_range(src, r(3, 11)), Some(r(3, 11)));
        // Attribute, not a string.
        assert_eq!(content_range(src, r(16, 23)), None);
        // Single quotes.
        assert_eq!(content_range(src, r(27, 32)), Some(r(28, 31)));
        // f-string.
        assert_eq!(content_range(src, r(36, 44)), None);
    }
}
