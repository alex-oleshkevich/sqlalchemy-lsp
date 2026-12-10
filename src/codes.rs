//! Central diagnostic-code registry (E15 REQ-CFG-14).
//!
//! The one place that knows every `SQLA-` code the server can emit: its rule
//! name, default severity, and whether it is on by default. Class-token and
//! preset expansion, `--select`/`--ignore` validation, and the default-off set
//! (REQ-CFG-07) are all derived from [`REGISTRY`].

use tower_lsp_server::ls_types::DiagnosticSeverity;

/// One registered diagnostic code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeInfo {
    pub code: &'static str,
    #[allow(
        dead_code,
        reason = "rule slug kept for the rule catalog; read only by tests"
    )]
    pub name: &'static str,
    /// Default severity letter: `E`, `W`, `I`, or `H` (mnemonic, REQ-CFG-05).
    #[allow(
        dead_code,
        reason = "read by `default_severity`, which the rule catalog will use"
    )]
    pub severity: char,
    /// `false` for the eight off-by-default rules (REQ-CFG-07).
    pub default_on: bool,
}

impl CodeInfo {
    /// Hundreds digit of the code (`SQLA-W303` → `'3'`).
    pub fn class(&self) -> char {
        self.code.chars().nth(6).unwrap_or('0')
    }

    #[allow(
        dead_code,
        reason = "default-severity lookup reserved for the rule catalog"
    )]
    pub fn default_severity(&self) -> DiagnosticSeverity {
        severity_from_letter(self.severity)
    }
}

#[allow(dead_code, reason = "used by `default_severity`")]
pub fn severity_from_letter(letter: char) -> DiagnosticSeverity {
    match letter {
        'E' => DiagnosticSeverity::ERROR,
        'W' => DiagnosticSeverity::WARNING,
        'I' => DiagnosticSeverity::INFORMATION,
        _ => DiagnosticSeverity::HINT,
    }
}

const fn on(code: &'static str, name: &'static str, severity: char) -> CodeInfo {
    CodeInfo {
        code,
        name,
        severity,
        default_on: true,
    }
}

const fn off(code: &'static str, name: &'static str, severity: char) -> CodeInfo {
    CodeInfo {
        code,
        name,
        severity,
        default_on: false,
    }
}

/// Every code the server can emit (F01, F02, F13, F20, E15). A `FixKind` is not
/// stored here: the quick-fix catalog in `features::code_action` owns which codes
/// have a fix and how safe it is (E15 REQ-CFG-14 amended, see the changelog).
pub const REGISTRY: &[CodeInfo] = &[
    // F01 — structure & constraints (1xx)
    on("SQLA-W101", "missing-tablename", 'W'),
    on("SQLA-E102", "duplicate-tablename", 'E'),
    on("SQLA-E103", "duplicate-column", 'E'),
    on("SQLA-W104", "missing-primary-key", 'W'),
    on("SQLA-E105", "table-arg-column-not-found", 'E'),
    on("SQLA-H106", "unnamed-constraint", 'H'),
    on("SQLA-H107", "no-naming-convention", 'H'),
    // columns & types (2xx)
    on("SQLA-W201", "nullable-not-optional", 'W'),
    on("SQLA-H202", "optional-without-nullable", 'H'),
    on("SQLA-W203", "mutable-default", 'W'),
    off("SQLA-W204", "default-and-server-default", 'W'),
    on("SQLA-H205", "naive-datetime", 'H'),
    on("SQLA-H206", "unbounded-string", 'H'),
    off("SQLA-I207", "missing-column-comment", 'I'),
    // foreign keys (3xx)
    on("SQLA-E301", "unknown-fk-table", 'E'),
    on("SQLA-E302", "fk-column-not-found", 'E'),
    on("SQLA-W303", "fk-type-mismatch", 'W'),
    on("SQLA-W304", "ambiguous-foreign-keys", 'W'),
    on("SQLA-W305", "composite-fk-no-foreign-keys", 'W'),
    // relationships (4xx)
    on("SQLA-E401", "rel-target-not-found", 'E'),
    on("SQLA-W402", "back-populates-mismatch", 'W'),
    on("SQLA-W403", "back-populates-not-found", 'W'),
    on("SQLA-W404", "uselist-mismatch", 'W'),
    on("SQLA-W405", "target-mismatch", 'W'),
    on("SQLA-H406", "missing-fk-for-relationship", 'H'),
    on("SQLA-H407", "unique-missing-one-to-one", 'H'),
    on("SQLA-W408", "unknown-cascade", 'W'),
    on("SQLA-W409", "orphan-without-delete", 'W'),
    on("SQLA-H410", "circular-relationship", 'H'),
    on("SQLA-W411", "missing-remote-side", 'W'),
    on("SQLA-H412", "secondary-with-data-columns", 'H'),
    on("SQLA-W413", "non-collection-mapped", 'W'),
    off("SQLA-H414", "lazy-select-scalar", 'H'),
    on("SQLA-H415", "lazy-joined-collection", 'H'),
    off("SQLA-H416", "viewonly-write", 'H'),
    // modernization & conventions (5xx)
    on("SQLA-W501", "legacy-backref", 'W'),
    on("SQLA-W502", "legacy-declarative-base", 'W'),
    on("SQLA-I503", "legacy-query-api", 'I'),
    on("SQLA-W504", "missing-mapped-annotation", 'W'),
    on("SQLA-I505", "import-alias", 'I'),
    off("SQLA-I506", "missing-repr", 'I'),
    // ORM extensions (6xx)
    on("SQLA-H601", "hybrid-without-expression", 'H'),
    off("SQLA-H602", "association-proxy-misconfigured", 'H'),
    on("SQLA-H603", "validates-without-include-removes", 'H'),
    // Alembic (7xx, F13)
    on("SQLA-W701", "broken-migration-chain", 'W'),
    on("SQLA-W702", "multiple-heads", 'W'),
    on("SQLA-H703", "unknown-migration-table", 'H'),
    on("SQLA-W704", "null-constraint-name", 'W'),
    // Model ↔ migration-history consistency (F20, ADR-011)
    off("SQLA-I705", "model-table-never-migrated", 'I'),
    off("SQLA-I706", "model-column-never-migrated", 'I'),
    on("SQLA-W707", "duplicate-revision", 'W'),
    // tooling (9xx)
    on("SQLA-W901", "unused-noqa", 'W'),
];

/// Look up a code in the registry.
pub fn lookup(code: &str) -> Option<&'static CodeInfo> {
    REGISTRY.iter().find(|c| c.code == code)
}

/// `true` when `code` is registered.
pub fn is_known_code(code: &str) -> bool {
    lookup(code).is_some()
}

/// `true` unless `code` is a registered off-by-default rule. Unregistered
/// codes count as on so a stray code is never silently hidden.
pub fn is_default_on(code: &str) -> bool {
    lookup(code).is_none_or(|c| c.default_on)
}

/// The off-by-default set (REQ-CFG-07), derived from the registry.
#[cfg(test)]
pub fn default_off_codes() -> impl Iterator<Item = &'static str> {
    REGISTRY.iter().filter(|c| !c.default_on).map(|c| c.code)
}

/// `true` for a class token (`SQLA-3xx`) whose class has at least one code.
pub fn is_known_class_token(token: &str) -> bool {
    let Some(rest) = token.strip_prefix("SQLA-") else {
        return false;
    };
    let mut chars = rest.chars();
    let (Some(digit), Some('x'), Some('x'), None) =
        (chars.next(), chars.next(), chars.next(), chars.next())
    else {
        return false;
    };
    REGISTRY.iter().any(|c| c.class() == digit)
}

/// `true` for a preset, a registered code, or a known class token — the
/// spellings `select`/`ignore` accept.
pub fn is_valid_token(token: &str) -> bool {
    matches!(token, "all" | "none" | "recommended")
        || is_known_code(token)
        || is_known_class_token(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_off_is_exactly_the_eight_rules() {
        let mut off: Vec<&str> = default_off_codes().collect();
        off.sort_unstable();
        assert_eq!(
            off,
            [
                "SQLA-H414",
                "SQLA-H416",
                "SQLA-H602",
                "SQLA-I207",
                "SQLA-I506",
                "SQLA-I705",
                "SQLA-I706",
                "SQLA-W204"
            ]
        );
    }

    #[test]
    fn registry_codes_are_unique_and_well_formed() {
        for (i, c) in REGISTRY.iter().enumerate() {
            assert!(
                REGISTRY[i + 1..].iter().all(|o| o.code != c.code),
                "{} duplicated",
                c.code
            );
            let rest = c.code.strip_prefix("SQLA-").expect("namespace");
            assert_eq!(rest.len(), 4, "{}", c.code);
            assert_eq!(rest.chars().next(), Some(c.severity), "{}", c.code);
        }
    }

    #[test]
    fn registry_contains_unimplemented_f02_codes_and_w901() {
        for code in [
            "SQLA-H107",
            "SQLA-H206",
            "SQLA-W305",
            "SQLA-H412",
            "SQLA-W502",
            "SQLA-I503",
            "SQLA-W504",
            "SQLA-I505",
            "SQLA-I506",
            "SQLA-H601",
            "SQLA-H602",
            "SQLA-H603",
            "SQLA-W901",
        ] {
            assert!(is_known_code(code), "{code}");
        }
    }

    #[test]
    fn token_validation() {
        assert!(is_valid_token("all"));
        assert!(is_valid_token("SQLA-W303"));
        assert!(is_valid_token("SQLA-3xx"));
        assert!(!is_valid_token("SQLA-8xx"));
        assert!(!is_valid_token("SQLA-W999"));
        assert!(!is_valid_token("SQLA-NOPE"));
        assert!(!is_valid_token("W303"));
    }
}
