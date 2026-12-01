/// Deterministic finding order shared by every diagnostics engine entry point (F01 REQ-DIAG-21).
use tower_lsp_server::ls_types::{Diagnostic, NumberOrString};

fn code_str(d: &Diagnostic) -> &str {
    match &d.code {
        Some(NumberOrString::String(s)) => s,
        _ => "",
    }
}

/// Source order: range start, then range end, then code.
pub fn sort_findings(out: &mut [Diagnostic]) {
    out.sort_by(|a, b| {
        let key = |d: &Diagnostic| {
            (
                d.range.start.line,
                d.range.start.character,
                d.range.end.line,
                d.range.end.character,
            )
        };
        key(a)
            .cmp(&key(b))
            .then_with(|| code_str(a).cmp(code_str(b)))
    });
}
