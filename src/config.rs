use std::{collections::HashMap, path::Path};

use globset::{Glob, GlobSetBuilder};
use serde::Deserialize;
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

use crate::codes;

// ── Raw config types (as parsed from TOML) ───────────────────────────────────

fn default_select() -> Vec<String> {
    vec!["recommended".to_string()]
}

/// On-disk shape of a `diagnostics` block. `select` is optional so a layer
/// that does not name it does not clobber a lower layer's choice.
#[derive(Deserialize)]
struct RawDiagnostics {
    select: Option<Vec<String>>,
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    severity: HashMap<String, String>,
}

impl From<RawDiagnostics> for DiagnosticsConfig {
    fn from(raw: RawDiagnostics) -> Self {
        Self {
            select_set: raw.select.is_some(),
            select: raw.select.unwrap_or_else(default_select),
            ignore: raw.ignore,
            severity: raw.severity,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(from = "RawDiagnostics")]
pub struct DiagnosticsConfig {
    pub select: Vec<String>,
    pub ignore: Vec<String>,
    pub severity: HashMap<String, String>,
    /// `true` when `select` was written explicitly (rather than defaulted), so
    /// merging layers knows whether the layer overrides the one below.
    pub select_set: bool,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            select: default_select(),
            ignore: vec![],
            severity: HashMap::new(),
            select_set: false,
        }
    }
}

impl DiagnosticsConfig {
    /// Layer `overlay` on top of `self`: an explicit `select` replaces,
    /// `ignore` accumulates, `severity` merges with the overlay winning per entry.
    pub fn layer(&mut self, overlay: DiagnosticsConfig) {
        if overlay.select_set {
            self.select = overlay.select;
            self.select_set = true;
        }
        self.ignore.extend(overlay.ignore);
        self.severity.extend(overlay.severity);
    }

    /// `select`/`ignore` entries that are not a preset, registered code, or
    /// known class token.
    pub fn unknown_tokens(&self) -> Vec<String> {
        self.select
            .iter()
            .chain(self.ignore.iter())
            .filter(|t| !codes::is_valid_token(t))
            .cloned()
            .collect()
    }

    /// LSP load path (REQ-CFG-08): drop `select`/`ignore` tokens that are not valid, so
    /// a typo cannot silence every code. A `select` emptied by this falls back to
    /// `recommended` (base layer) or inherits (override layer).
    pub fn drop_unknown_tokens(&mut self, is_override: bool) {
        let before = self.select.len();
        self.select.retain(|t| codes::is_valid_token(t));
        self.ignore.retain(|t| codes::is_valid_token(t));
        if self.select.is_empty() && before > 0 {
            if is_override {
                self.select_set = false;
            } else {
                self.select = default_select();
            }
        }
    }

    fn problems(&self, scope: &str, out: &mut Vec<String>) {
        for t in self.unknown_tokens() {
            out.push(format!("{scope}unknown diagnostic code or token `{t}`"));
        }
        for (k, v) in &self.severity {
            if !codes::is_known_code(k) && !codes::is_known_class_token(k) {
                out.push(format!(
                    "{scope}unknown code or class token `{k}` in severity"
                ));
            }
            if parse_severity(v).is_none() {
                out.push(format!(
                    "{scope}unknown severity `{v}` for `{k}` (use error, warning, info, hint)"
                ));
            }
        }
    }
}

/// A glob-scoped config layer (REQ-CFG-13).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct OverrideConfig {
    #[serde(default)]
    pub includes: Vec<String>,
    #[serde(default)]
    pub diagnostics: DiagnosticsConfig,
}

impl OverrideConfig {
    fn matches(&self, rel_path: &str) -> bool {
        let mut builder = GlobSetBuilder::new();
        for pattern in &self.includes {
            if let Ok(glob) = Glob::new(pattern) {
                builder.add(glob);
            }
        }
        builder.build().is_ok_and(|set| set.is_match(rel_path))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub model_paths: Vec<String>,
    pub alembic_path: Option<String>,
    pub target_dialect: Option<String>,
    #[serde(default)]
    pub diagnostics: DiagnosticsConfig,
    #[serde(default)]
    pub overrides: Vec<OverrideConfig>,
    pub log_level: Option<String>,
    pub log_file: Option<String>,
}

impl Config {
    /// Merge two raw configs with per-key precedence: `overlay` wins per scalar key,
    /// list keys accumulate (except an explicit `select`, which replaces), map keys
    /// merge (overlay wins per entry).
    pub fn merge(mut self, overlay: Config) -> Config {
        // Scalar keys: overlay wins if set
        if overlay.alembic_path.is_some() {
            self.alembic_path = overlay.alembic_path;
        }
        if overlay.target_dialect.is_some() {
            self.target_dialect = overlay.target_dialect;
        }
        if overlay.log_level.is_some() {
            self.log_level = overlay.log_level;
        }
        if overlay.log_file.is_some() {
            self.log_file = overlay.log_file;
        }
        // model_paths / overrides: accumulate
        self.model_paths.extend(overlay.model_paths);
        self.overrides.extend(overlay.overrides);
        self.diagnostics.layer(overlay.diagnostics);
        self
    }

    /// The base diagnostics config with every `overrides` entry whose
    /// `includes` matches `rel_path` (workspace-relative) layered on top, in
    /// array order (REQ-CFG-13).
    pub fn diagnostics_for(&self, rel_path: &str) -> DiagnosticsConfig {
        let mut out = self.diagnostics.clone();
        if self.overrides.is_empty() {
            return out;
        }
        let rel = rel_path.replace('\\', "/");
        for o in &self.overrides {
            if o.matches(&rel) {
                out.layer(o.diagnostics.clone());
            }
        }
        out
    }

    /// Whether `code` is enabled for at least one path: by the base config or by the base
    /// with one `overrides` entry on top. Only a `select` can turn a code on, so a code no
    /// single override enables is off under every combination of them too.
    pub fn may_enable(&self, code: &str) -> bool {
        let on = |d: &DiagnosticsConfig| is_code_enabled(code, &d.select, &d.ignore);
        on(&self.diagnostics)
            || self.overrides.iter().any(|o| {
                let mut d = self.diagnostics.clone();
                d.layer(o.diagnostics.clone());
                on(&d)
            })
    }

    /// Human-readable config problems (unknown codes/tokens, bad severities,
    /// invalid globs).
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.diagnostics.problems("", &mut out);
        for (i, o) in self.overrides.iter().enumerate() {
            let scope = format!("overrides[{i}]: ");
            for p in &o.includes {
                if Glob::new(p).is_err() {
                    out.push(format!("{scope}invalid glob `{p}`"));
                }
            }
            o.diagnostics.problems(&scope, &mut out);
        }
        out
    }
}

// ── Code parsing ─────────────────────────────────────────────────────────────

/// Returns `true` if `code` belongs to the group identified by `token`
/// (e.g. `"SQLA-W303"` matches `"SQLA-3xx"`).
pub fn code_matches_class_token(code: &str, token: &str) -> bool {
    let Some(code_rest) = code.strip_prefix("SQLA-") else {
        return false;
    };
    let Some(tok_rest) = token.strip_prefix("SQLA-") else {
        return false;
    };
    // token format: "<digit>xx"  (3 chars, ends with "xx")
    if tok_rest.len() != 3 || !tok_rest.ends_with("xx") {
        return false;
    }
    let Some(tok_class) = tok_rest.chars().next() else {
        return false;
    };
    // code format: "<SEV><digit><NN>"  (4 chars)
    if code_rest.len() != 4 {
        return false;
    }
    let Some(code_class) = code_rest.chars().nth(1) else {
        return false;
    };
    tok_class == code_class
}

// ── Noqa suppression (REQ-CFG-09) ────────────────────────────────────────────

/// An inline `# noqa` marker parsed from a source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoqaMarker {
    /// `# noqa` — suppresses all SQLA findings on this line.
    Bare,
    /// `# noqa: file` — suppresses all SQLA findings in the whole file.
    File,
    /// `# noqa: SQLA-W303, SQLA-W402` — suppresses only the listed codes.
    Codes(Vec<String>),
}

impl NoqaMarker {
    /// Parse a source line for a `# noqa` marker.
    #[allow(dead_code)]
    pub fn parse(line: &str) -> Option<Self> {
        Self::parse_span(line).map(|(m, _, _)| m)
    }

    /// Like [`parse`](Self::parse), also returning the byte span of the
    /// directive within `line` (from the `#` to the end of the code list,
    /// excluding any trailing `# reason`).
    ///
    /// Case-insensitive; `#noqa` is accepted; the code list stops at a
    /// trailing `#`; `# noqa # because` is a bare marker.
    pub fn parse_span(line: &str) -> Option<(Self, usize, usize)> {
        let bytes = line.as_bytes();
        let mut from = 0;
        while let Some(rel) = line[from..].find('#') {
            let hash = from + rel;
            from = hash + 1;
            let mut i = hash + 1;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            if !line
                .get(i..i + 4)
                .is_some_and(|s| s.eq_ignore_ascii_case("noqa"))
            {
                continue;
            }
            let j = i + 4;
            let rest = &line[j..];
            if !rest
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || c == ':' || c == '#')
            {
                continue;
            }
            let trimmed = rest.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() || trimmed.starts_with(['#', '\r', '\n']) {
                return Some((NoqaMarker::Bare, hash, j));
            }
            let body = trimmed.strip_prefix(':')?;
            let body_off = line.len() - body.len();
            let content = &body[..body.find('#').unwrap_or(body.len())];
            let tokens: Vec<&str> = content
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
                .collect();
            if tokens.is_empty() {
                return None;
            }
            let end = body_off + content.trim_end().len();
            if tokens.len() == 1 && tokens[0].eq_ignore_ascii_case("file") {
                return Some((NoqaMarker::File, hash, end));
            }
            let codes = tokens.into_iter().map(str::to_string).collect();
            return Some((NoqaMarker::Codes(codes), hash, end));
        }
        None
    }

    /// Returns `true` if this marker suppresses `code`.
    pub fn suppresses(&self, code: &str) -> bool {
        match self {
            // Bare and File only suppress SQLA-* codes, leaving foreign namespaces alone.
            NoqaMarker::Bare | NoqaMarker::File => code.starts_with("SQLA-"),
            NoqaMarker::Codes(codes) => codes.iter().any(|c| c.eq_ignore_ascii_case(code)),
        }
    }
}

// ── Config loading ────────────────────────────────────────────────────────────

/// Load and merge config from `sqlalchemy-lsp.toml` (lower precedence) and
/// `pyproject.toml` (higher precedence) found at `workspace_root`.
/// Missing files are silently skipped; parse errors and unknown codes are
/// logged (once) and skipped.
pub fn load_config(workspace_root: &Path) -> Config {
    let (mut config, errors) = load_layers(workspace_root);
    for e in &errors {
        tracing::warn!("{e}");
    }
    config.diagnostics.drop_unknown_tokens(false);
    for o in &mut config.overrides {
        o.diagnostics.drop_unknown_tokens(true);
    }
    config
}

/// Like [`load_config`], but a config file that cannot be parsed is an error
/// (the `check` CLI exits 2 on it).
pub fn load_config_checked(workspace_root: &Path) -> Result<Config, String> {
    let (config, errors) = load_layers(workspace_root);
    if errors.is_empty() {
        Ok(config)
    } else {
        Err(errors.join("; "))
    }
}

/// Merge the config layers, returning unreadable-file errors alongside. Config
/// problems (unknown codes etc.) are warned about here, once per load.
fn load_layers(workspace_root: &Path) -> (Config, Vec<String>) {
    let mut config = Config::default();
    let mut errors = Vec::new();

    // Layer 1: sqlalchemy-lsp.toml (lower precedence)
    let lsp_toml = workspace_root.join("sqlalchemy-lsp.toml");
    if let Ok(text) = std::fs::read_to_string(&lsp_toml) {
        match toml::from_str::<Config>(&text) {
            Ok(layer) => config = config.merge(layer),
            Err(e) => errors.push(format!("sqlalchemy-lsp.toml parse error: {e}")),
        }
    }

    // Layer 2: pyproject.toml → [tool.sqlalchemy-lsp] (wins per key, REQ-CFG-01)
    let pyproject = workspace_root.join("pyproject.toml");
    if let Ok(text) = std::fs::read_to_string(&pyproject) {
        match text.parse::<toml::Value>() {
            Ok(doc) => {
                if let Some(section) = doc.get("tool").and_then(|t| t.get("sqlalchemy-lsp")) {
                    match section.clone().try_into::<Config>() {
                        Ok(layer) => config = config.merge(layer),
                        Err(e) => errors.push(format!(
                            "pyproject.toml [tool.sqlalchemy-lsp] parse error: {e}"
                        )),
                    }
                }
            }
            Err(e) => errors.push(format!("pyproject.toml TOML parse error: {e}")),
        }
    }

    for p in config.problems() {
        tracing::warn!("config: {p}");
    }
    (config, errors)
}

// ── Diagnostic filtering ──────────────────────────────────────────────────────

// Specificity levels (REQ-CFG-12): a specific code beats a class token beats a preset.
const LEVEL_PRESET: u8 = 1;
const LEVEL_CLASS: u8 = 2;
const LEVEL_CODE: u8 = 3;

/// Highest specificity at which `tokens` name `code`; 0 when none does.
/// `recommended` names every rule except the off-by-default ones.
fn match_level(tokens: &[String], code: &str) -> u8 {
    tokens
        .iter()
        .map(|t| match t.as_str() {
            "all" => LEVEL_PRESET,
            "recommended" if codes::is_default_on(code) => LEVEL_PRESET,
            "recommended" | "none" => 0,
            t if t == code => LEVEL_CODE,
            t if code_matches_class_token(code, t) => LEVEL_CLASS,
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

/// Returns `true` if `code` is selected by `select` alone (ignore not
/// considered). An empty `select` means the default (`recommended`); off-by-default
/// codes are included only when named by a code/class token or by `all`.
pub fn is_enabled_by_default(code: &str, select: &[String]) -> bool {
    if select.is_empty() {
        return codes::is_default_on(code);
    }
    match_level(select, code) > 0
}

/// Resolve `select` then `ignore` by specificity (REQ-CFG-08/12): the code is
/// on when `select` names it and `ignore` doesn't name it at equal or higher
/// specificity.
pub fn is_code_enabled(code: &str, select: &[String], ignore: &[String]) -> bool {
    if !is_enabled_by_default(code, select) {
        return false;
    }
    let sel = if select.is_empty() {
        LEVEL_PRESET
    } else {
        match_level(select, code)
    };
    sel > match_level(ignore, code)
}

/// Parse a severity override value.
pub fn parse_severity(value: &str) -> Option<DiagnosticSeverity> {
    match value.to_ascii_lowercase().as_str() {
        "error" => Some(DiagnosticSeverity::ERROR),
        "warning" | "warn" => Some(DiagnosticSeverity::WARNING),
        "info" | "information" => Some(DiagnosticSeverity::INFORMATION),
        "hint" => Some(DiagnosticSeverity::HINT),
        _ => None,
    }
}

/// The severity override for `code`: a per-code entry beats a class-token entry.
pub fn resolve_severity(
    code: &str,
    severity: &HashMap<String, String>,
) -> Option<DiagnosticSeverity> {
    severity
        .get(code)
        .and_then(|v| parse_severity(v))
        .or_else(|| {
            severity
                .iter()
                .find(|(k, _)| code_matches_class_token(code, k))
                .and_then(|(_, v)| parse_severity(v))
        })
}

/// Apply `select`/`ignore` (with specificity) to `diags` and re-level the
/// survivors per `severity`. Unknown/non-string codes pass through untouched.
pub fn filter_diagnostics(
    diags: Vec<Diagnostic>,
    diag_config: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    diags
        .into_iter()
        .filter_map(|mut d| {
            let code = match d.code.as_ref() {
                Some(NumberOrString::String(s)) => s.as_str(),
                _ => return Some(d),
            };
            if !is_code_enabled(code, &diag_config.select, &diag_config.ignore) {
                return None;
            }
            if let Some(sev) = resolve_severity(code, &diag_config.severity) {
                d.severity = Some(sev);
            }
            Some(d)
        })
        .collect()
}

// ── # noqa suppression (LSP and CLI) ─────────────────────────────────────────

/// A `SQLA-W901` finding over `start..end`, in UTF-8 byte columns like every other
/// stored diagnostic (the publish boundary converts to the client encoding).
fn unused_noqa(line_idx: usize, start: usize, end: usize, detail: &str) -> Diagnostic {
    Diagnostic {
        range: Range {
            start: Position {
                line: line_idx as u32,
                character: start as u32,
            },
            end: Position {
                line: line_idx as u32,
                character: end as u32,
            },
        },
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("SQLA-W901".to_string())),
        source: Some("sqlalchemy-lsp".to_string()),
        message: format!("Unused `# noqa` directive{detail}"),
        ..Default::default()
    }
}

fn diag_code(d: &Diagnostic) -> Option<&str> {
    match d.code.as_ref() {
        Some(NumberOrString::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// [`apply_noqa_with_config`] under the default diagnostics config.
#[cfg(test)]
fn apply_noqa_to_diagnostics(diags: Vec<Diagnostic>, source: &str) -> Vec<Diagnostic> {
    apply_noqa_with_config(diags, source, &DiagnosticsConfig::default())
}

/// Remove diagnostics suppressed by `# noqa` comments in `source`, and report
/// unused `SQLA-` markers as `SQLA-W901` (REQ-CFG-10), itself subject to
/// `diag_config`'s select/ignore/severity.
///
/// - `# noqa: SQLA-W303` on the diagnostic's start line suppresses that code.
/// - `# noqa` (bare) on the start line suppresses all `SQLA-*` codes on that line.
///   It is shared with ruff/flake8, whose findings we cannot see, so it is
///   never reported unused.
/// - `# noqa: file` on any line in the file suppresses all `SQLA-*` findings.
pub fn apply_noqa_with_config(
    diags: Vec<Diagnostic>,
    source: &str,
    diag_config: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    if !source
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"noqa"))
    {
        return diags;
    }
    let lines: Vec<&str> = source.lines().collect();
    // (line index, marker, start byte, end byte), in line order.
    let markers: Vec<(usize, NoqaMarker, usize, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| NoqaMarker::parse_span(l).map(|(m, s, e)| (i, m, s, e)))
        .collect();
    if markers.is_empty() {
        return diags;
    }

    let is_sqla = |d: &Diagnostic| diag_code(d).is_some_and(|c| c.starts_with("SQLA-"));

    // File-level suppression: one `# noqa: file` clears every SQLA finding.
    if let Some((i, _, s, e)) = markers.iter().find(|m| m.1 == NoqaMarker::File) {
        let before = diags.len();
        let mut out: Vec<Diagnostic> = diags.into_iter().filter(|d| !is_sqla(d)).collect();
        // Foreign-namespace findings are never suppressed, so only the SQLA ones count.
        let suppressed_any = out.len() < before;
        if !suppressed_any {
            let w = unused_noqa(*i, *s, *e, " (no SQLA findings in this file)");
            out.extend(filter_diagnostics(vec![w], diag_config));
        }
        return out;
    }

    let by_line: HashMap<usize, usize> = markers
        .iter()
        .enumerate()
        .map(|(idx, m)| (m.0, idx))
        .collect();
    let mut matched: Vec<Vec<String>> = vec![Vec::new(); markers.len()];

    let mut out: Vec<Diagnostic> = Vec::with_capacity(diags.len());
    for d in diags {
        let (Some(code), Some(&idx)) = (diag_code(&d), by_line.get(&(d.range.start.line as usize)))
        else {
            out.push(d);
            continue;
        };
        if markers[idx].1.suppresses(code) {
            matched[idx].push(code.to_ascii_uppercase());
        } else {
            out.push(d);
        }
    }

    let mut unused = Vec::new();
    for (idx, (line_idx, marker, s, e)) in markers.iter().enumerate() {
        // Only SQLA code lists are judged: a bare marker may target another linter.
        let NoqaMarker::Codes(listed) = marker else {
            continue;
        };
        let dead: Vec<String> = listed
            .iter()
            .filter(|c| {
                c.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("SQLA-"))
                    && !c.eq_ignore_ascii_case("SQLA-W901")
                    && !matched[idx].contains(&c.to_ascii_uppercase())
            })
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if dead.is_empty() {
            continue;
        }
        let detail = format!(" (unused: {})", dead.join(", "));
        unused.push(unused_noqa(*line_idx, *s, *e, &detail));
    }
    out.extend(filter_diagnostics(unused, diag_config));
    out
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── code_matches_class_token ──────────────────────────────────────────────

    #[test]
    fn class_token_matches_same_class() {
        assert!(code_matches_class_token("SQLA-W303", "SQLA-3xx"));
        assert!(code_matches_class_token("SQLA-H416", "SQLA-4xx"));
        assert!(code_matches_class_token("SQLA-I207", "SQLA-2xx"));
    }

    #[test]
    fn class_token_rejects_different_class() {
        assert!(!code_matches_class_token("SQLA-W303", "SQLA-4xx"));
        assert!(!code_matches_class_token("SQLA-H416", "SQLA-3xx"));
    }

    // ── REQ-CFG-09: noqa parsing ──────────────────────────────────────────────

    #[test]
    fn noqa_bare() {
        assert_eq!(NoqaMarker::parse("x = 1  # noqa"), Some(NoqaMarker::Bare));
    }

    #[test]
    fn noqa_file() {
        assert_eq!(NoqaMarker::parse("# noqa: file"), Some(NoqaMarker::File));
    }

    #[test]
    fn noqa_single_code() {
        assert_eq!(
            NoqaMarker::parse("x = 1  # noqa: SQLA-W303"),
            Some(NoqaMarker::Codes(vec!["SQLA-W303".to_string()]))
        );
    }

    #[test]
    fn noqa_multiple_codes() {
        let m = NoqaMarker::parse("x = 1  # noqa: SQLA-W303, SQLA-W402").unwrap();
        assert_eq!(
            m,
            NoqaMarker::Codes(vec!["SQLA-W303".to_string(), "SQLA-W402".to_string()])
        );
    }

    #[test]
    fn noqa_bare_suppresses_sqla_only() {
        assert!(NoqaMarker::Bare.suppresses("SQLA-W303"));
        assert!(
            !NoqaMarker::Bare.suppresses("E501"),
            "foreign namespace not suppressed"
        );
    }

    #[test]
    fn noqa_codes_suppresses_only_listed() {
        let m = NoqaMarker::Codes(vec!["SQLA-W303".to_string()]);
        assert!(m.suppresses("SQLA-W303"));
        assert!(!m.suppresses("SQLA-W402"));
        assert!(!m.suppresses("E501"));
    }

    #[test]
    fn noqa_absent_returns_none() {
        assert!(NoqaMarker::parse("x = 1  # a normal comment").is_none());
        assert!(NoqaMarker::parse("x = 1").is_none());
    }

    // ── Default-off codes ───────────────────────────────────────────────────

    #[test]
    fn default_off_code_excluded_under_recommended() {
        assert!(!is_enabled_by_default("SQLA-W204", &default_select()));
    }

    #[test]
    fn default_off_code_included_when_explicitly_selected() {
        let select = vec!["recommended".to_string(), "SQLA-W204".to_string()];
        assert!(is_enabled_by_default("SQLA-W204", &select));
    }

    #[test]
    fn default_off_code_included_under_select_all() {
        assert!(is_enabled_by_default("SQLA-W204", &["all".to_string()]));
    }

    #[test]
    fn non_default_off_code_included_under_recommended() {
        assert!(is_enabled_by_default("SQLA-W303", &default_select()));
    }

    #[test]
    fn filter_diagnostics_drops_default_off_code() {
        let diag = Diagnostic {
            range: Default::default(),
            code: Some(NumberOrString::String("SQLA-W204".to_string())),
            message: String::new(),
            ..Default::default()
        };
        let diags = filter_diagnostics(vec![diag], &DiagnosticsConfig::default());
        assert!(diags.is_empty());
    }

    // ── REQ-CFG-01: per-key merge ─────────────────────────────────────────────

    #[test]
    fn merge_scalar_overlay_wins() {
        let base = Config {
            target_dialect: Some("sqlite".to_string()),
            ..Default::default()
        };
        let overlay = Config {
            target_dialect: Some("postgresql".to_string()),
            ..Default::default()
        };
        let merged = base.merge(overlay);
        assert_eq!(merged.target_dialect.as_deref(), Some("postgresql"));
    }

    #[test]
    fn merge_ignore_accumulates() {
        let base = Config {
            diagnostics: DiagnosticsConfig {
                ignore: vec!["SQLA-H205".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let overlay = Config {
            diagnostics: DiagnosticsConfig {
                ignore: vec!["SQLA-W303".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let merged = base.merge(overlay);
        assert_eq!(merged.diagnostics.ignore.len(), 2);
    }

    // ── helpers ───────────────────────────────────────────────────────────────

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn diag_at(code: &str, line: u32) -> Diagnostic {
        Diagnostic {
            range: Range {
                start: Position { line, character: 0 },
                end: Position { line, character: 3 },
            },
            code: Some(NumberOrString::String(code.to_string())),
            severity: Some(DiagnosticSeverity::WARNING),
            message: String::new(),
            ..Default::default()
        }
    }

    fn codes_of(diags: &[Diagnostic]) -> Vec<String> {
        diags
            .iter()
            .filter_map(|d| diag_code(d).map(str::to_string))
            .collect()
    }

    // ── select / ignore specificity (REQ-CFG-12) ──────────────────────────────

    #[test]
    fn specific_select_beats_class_ignore() {
        assert!(is_code_enabled(
            "SQLA-H205",
            &s(&["SQLA-H205"]),
            &s(&["SQLA-2xx"])
        ));
        assert!(!is_code_enabled(
            "SQLA-W203",
            &s(&["SQLA-H205"]),
            &s(&["SQLA-2xx"])
        ));
    }

    #[test]
    fn none_then_class_enables_only_that_class() {
        let select = s(&["none", "SQLA-2xx"]);
        assert!(is_code_enabled("SQLA-W203", &select, &[]));
        assert!(!is_code_enabled("SQLA-W303", &select, &[]));
    }

    #[test]
    fn class_select_enables_default_off_code_in_class() {
        assert!(is_code_enabled("SQLA-W204", &s(&["SQLA-2xx"]), &[]));
        assert!(!is_code_enabled("SQLA-W204", &s(&["recommended"]), &[]));
    }

    #[test]
    fn specific_ignore_beats_class_select() {
        let select = s(&["none", "SQLA-3xx"]);
        let ignore = s(&["SQLA-W303"]);
        assert!(!is_code_enabled("SQLA-W303", &select, &ignore));
        assert!(is_code_enabled("SQLA-E301", &select, &ignore));
    }

    #[test]
    fn same_level_ignore_wins() {
        assert!(!is_code_enabled(
            "SQLA-W303",
            &s(&["SQLA-W303"]),
            &s(&["SQLA-W303"])
        ));
        assert!(!is_code_enabled("SQLA-W303", &s(&["all"]), &s(&["all"])));
    }

    #[test]
    fn class_ignore_beats_preset_select() {
        assert!(!is_code_enabled(
            "SQLA-W402",
            &s(&["all"]),
            &s(&["SQLA-4xx"])
        ));
        assert!(is_code_enabled(
            "SQLA-W303",
            &s(&["all"]),
            &s(&["SQLA-4xx"])
        ));
    }

    #[test]
    fn empty_select_is_recommended() {
        assert!(is_code_enabled("SQLA-W303", &[], &[]));
        assert!(!is_code_enabled("SQLA-W204", &[], &[]));
    }

    // ── merge: select override (REQ-CFG-01) ───────────────────────────────────

    #[test]
    fn merge_overlay_recommended_overrides_base_all() {
        let base: Config = toml::from_str("[diagnostics]\nselect = [\"all\"]").unwrap();
        let overlay: Config = toml::from_str("[diagnostics]\nselect = [\"recommended\"]").unwrap();
        let merged = base.merge(overlay);
        assert_eq!(merged.diagnostics.select, s(&["recommended"]));
    }

    #[test]
    fn merge_overlay_without_select_keeps_base_select() {
        let base: Config = toml::from_str("[diagnostics]\nselect = [\"all\"]").unwrap();
        let overlay: Config = toml::from_str("[diagnostics]\nignore = [\"SQLA-W303\"]").unwrap();
        let merged = base.merge(overlay);
        assert_eq!(merged.diagnostics.select, s(&["all"]));
        assert_eq!(merged.diagnostics.ignore, s(&["SQLA-W303"]));
    }

    // ── severity overrides (REQ-CFG-06/12) ────────────────────────────────────

    #[test]
    fn filter_applies_severity_override_and_keeps_code() {
        let mut cfg = DiagnosticsConfig::default();
        cfg.severity.insert("SQLA-H205".into(), "error".into());
        let out = filter_diagnostics(vec![diag_at("SQLA-H205", 0)], &cfg);
        assert_eq!(out[0].severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(codes_of(&out), ["SQLA-H205"]);
    }

    #[test]
    fn severity_code_entry_beats_class_entry() {
        let mut cfg = DiagnosticsConfig::default();
        cfg.severity.insert("SQLA-4xx".into(), "warn".into());
        cfg.severity.insert("SQLA-H406".into(), "error".into());
        let out = filter_diagnostics(vec![diag_at("SQLA-H406", 0), diag_at("SQLA-H407", 1)], &cfg);
        assert_eq!(out[0].severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(out[1].severity, Some(DiagnosticSeverity::WARNING));
    }

    // ── overrides (REQ-CFG-13) ────────────────────────────────────────────────

    #[test]
    fn overrides_layer_per_path() {
        let cfg: Config = toml::from_str(
            r#"
            [diagnostics]
            ignore = ["SQLA-H205"]

            [[overrides]]
            includes = ["migrations/**"]
            diagnostics.ignore = ["SQLA-W104"]

            [[overrides]]
            includes = ["models/**"]
            diagnostics.severity = { "SQLA-W303" = "error" }
            "#,
        )
        .unwrap();
        let mig = cfg.diagnostics_for("migrations/0007_add_post.py");
        assert_eq!(mig.ignore, s(&["SQLA-H205", "SQLA-W104"]));
        assert!(mig.severity.is_empty());
        let models = cfg.diagnostics_for("models/post.py");
        assert_eq!(models.ignore, s(&["SQLA-H205"]));
        assert_eq!(
            models.severity.get("SQLA-W303").map(String::as_str),
            Some("error")
        );
        let other = cfg.diagnostics_for("app/main.py");
        assert_eq!(other.ignore, s(&["SQLA-H205"]));
        assert!(other.severity.is_empty());
    }

    #[test]
    fn override_select_replaces_base_select() {
        let cfg: Config = toml::from_str(
            r#"
            [[overrides]]
            includes = ["strict/**"]
            diagnostics.select = ["all"]
            "#,
        )
        .unwrap();
        assert_eq!(cfg.diagnostics_for("strict/a.py").select, s(&["all"]));
        assert_eq!(
            cfg.diagnostics_for("loose/a.py").select,
            s(&["recommended"])
        );
    }

    #[test]
    fn may_enable_sees_base_and_override_selects() {
        assert!(!Config::default().may_enable("SQLA-I705"));
        assert!(Config::default().may_enable("SQLA-W101"));
        let base: Config = toml::from_str("[diagnostics]\nselect = [\"SQLA-I705\"]\n").unwrap();
        assert!(base.may_enable("SQLA-I705"));
        assert!(!base.may_enable("SQLA-I706"));
        let scoped: Config = toml::from_str(
            r#"
            [[overrides]]
            includes = ["models/**"]
            diagnostics.select = ["SQLA-7xx"]
            "#,
        )
        .unwrap();
        assert!(scoped.may_enable("SQLA-I706"));
    }

    // ── config problems (REQ-CFG-08) ──────────────────────────────────────────

    #[test]
    fn unknown_codes_are_reported() {
        let cfg: Config = toml::from_str(
            r#"
            [diagnostics]
            select = ["SQLA-W999"]
            ignore = ["SQLA-8xx"]
            severity = { "SQLA-W303" = "loud" }
            "#,
        )
        .unwrap();
        let problems = cfg.problems();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(
            cfg.diagnostics.unknown_tokens(),
            s(&["SQLA-W999", "SQLA-8xx"])
        );
    }

    #[test]
    fn load_config_layers_pyproject_over_lsp_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sqlalchemy-lsp.toml"),
            "target_dialect = \"sqlite\"\nmodel_paths = [\"a\"]\n[diagnostics]\nselect = [\"all\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.sqlalchemy-lsp]\ntarget_dialect = \"postgresql\"\n[tool.sqlalchemy-lsp.diagnostics]\nselect = [\"recommended\"]\n",
        )
        .unwrap();
        let cfg = load_config(dir.path());
        assert_eq!(cfg.diagnostics.select, s(&["recommended"]));
        assert_eq!(cfg.target_dialect.as_deref(), Some("postgresql"));
        assert_eq!(cfg.model_paths, s(&["a"]));
    }

    #[test]
    fn load_config_checked_errors_on_bad_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sqlalchemy-lsp.toml"), "not = [valid").unwrap();
        assert!(load_config_checked(dir.path()).is_err());
    }

    // ── noqa parsing variants (REQ-CFG-09) ────────────────────────────────────

    #[test]
    fn noqa_is_case_insensitive_and_accepts_no_space() {
        assert_eq!(NoqaMarker::parse("x = 1  # NOQA"), Some(NoqaMarker::Bare));
        assert_eq!(NoqaMarker::parse("x = 1  #noqa"), Some(NoqaMarker::Bare));
        assert_eq!(
            NoqaMarker::parse("x  # NoQA: sqla-w303"),
            Some(NoqaMarker::Codes(s(&["sqla-w303"])))
        );
        assert!(NoqaMarker::Codes(s(&["sqla-w303"])).suppresses("SQLA-W303"));
        assert_eq!(NoqaMarker::parse("# NOQA: FILE"), Some(NoqaMarker::File));
    }

    #[test]
    fn noqa_code_list_stops_at_trailing_hash() {
        assert_eq!(
            NoqaMarker::parse("x  # noqa: SQLA-W203  # reason here"),
            Some(NoqaMarker::Codes(s(&["SQLA-W203"])))
        );
        assert_eq!(
            NoqaMarker::parse("x  # noqa # because"),
            Some(NoqaMarker::Bare)
        );
    }

    #[test]
    fn noqa_word_prefix_is_not_a_marker() {
        assert!(NoqaMarker::parse("x  # noqabc").is_none());
        assert!(NoqaMarker::parse("x = '#'  # noqa").is_some());
    }

    #[test]
    fn noqa_span_covers_directive_only() {
        let line = "x  # noqa: SQLA-W203  # reason";
        let (_, s0, e0) = NoqaMarker::parse_span(line).unwrap();
        assert_eq!(&line[s0..e0], "# noqa: SQLA-W203");
    }

    // ── noqa application + W901 (REQ-CFG-10) ──────────────────────────────────

    #[test]
    fn noqa_suppresses_and_matches_exact_line_only() {
        let src = "a  # noqa: SQLA-W303\nb\n";
        let out =
            apply_noqa_to_diagnostics(vec![diag_at("SQLA-W303", 0), diag_at("SQLA-W303", 1)], src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].range.start.line, 1);
    }

    #[test]
    fn bare_noqa_is_never_reported_unused() {
        // A bare marker may target ruff/flake8 findings we cannot see.
        let out = apply_noqa_to_diagnostics(vec![], "x = 1  # noqa\n");
        assert!(out.is_empty(), "{out:?}");
        let out = apply_noqa_to_diagnostics(vec![diag_at("SQLA-W303", 1)], "x  # noqa\ny\n");
        assert_eq!(codes_of(&out), ["SQLA-W303"]);
    }

    #[test]
    fn unused_code_list_noqa_reports_w901_at_marker() {
        let src = "x = 1  # noqa: SQLA-W303\n";
        let out = apply_noqa_to_diagnostics(vec![], src);
        assert_eq!(codes_of(&out), ["SQLA-W901"]);
        assert_eq!(out[0].range.start.character, 7);
        assert_eq!(out[0].range.end.character, 24);
    }

    #[test]
    fn unused_noqa_w901_range_is_utf8_bytes() {
        // `é` is 2 bytes but 1 UTF-16 unit; the range must be byte columns.
        let src = "é = 1  # noqa: SQLA-W303\n";
        let out = apply_noqa_to_diagnostics(vec![], src);
        assert_eq!(codes_of(&out), ["SQLA-W901"]);
        let start = src.find('#').unwrap() as u32;
        assert_eq!(out[0].range.start.character, start);
        assert_eq!(out[0].range.end.character, src.trim_end().len() as u32);
    }

    #[test]
    fn drop_unknown_tokens_keeps_valid_and_falls_back_to_recommended() {
        let mut d = DiagnosticsConfig {
            select: s(&["SQLA-W30"]),
            ignore: s(&["SQLA-W303", "bogus"]),
            ..Default::default()
        };
        d.drop_unknown_tokens(false);
        assert_eq!(d.select, default_select());
        assert_eq!(d.ignore, s(&["SQLA-W303"]));
        let mut d = DiagnosticsConfig {
            select: s(&["SQLA-W303", "nope"]),
            ..Default::default()
        };
        d.drop_unknown_tokens(false);
        assert_eq!(d.select, s(&["SQLA-W303"]));
    }

    #[test]
    fn unused_listed_code_reports_w901_but_used_one_does_not() {
        let src = "x  # noqa: SQLA-W303, SQLA-W402\n";
        let out = apply_noqa_to_diagnostics(vec![diag_at("SQLA-W303", 0)], src);
        assert_eq!(codes_of(&out), ["SQLA-W901"]);
        assert!(out[0].message.contains("SQLA-W402"));
        assert!(!out[0].message.contains("SQLA-W303"));
    }

    #[test]
    fn used_noqa_emits_no_w901() {
        let out = apply_noqa_to_diagnostics(vec![diag_at("SQLA-W303", 0)], "x  # noqa\n");
        assert!(out.is_empty());
    }

    #[test]
    fn foreign_namespace_noqa_is_not_flagged_unused() {
        let out = apply_noqa_to_diagnostics(vec![], "x  # noqa: E501\n");
        assert!(out.is_empty());
        let out = apply_noqa_to_diagnostics(vec![diag_at("SQLA-W303", 0)], "x  # noqa: E501\n");
        assert_eq!(codes_of(&out), ["SQLA-W303"]);
    }

    #[test]
    fn file_noqa_suppresses_all_and_is_unused_on_clean_file() {
        let src = "# noqa: file\nx\n";
        let out = apply_noqa_to_diagnostics(vec![diag_at("SQLA-W303", 1)], src);
        assert!(out.is_empty());
        let out = apply_noqa_to_diagnostics(vec![], src);
        assert_eq!(codes_of(&out), ["SQLA-W901"]);
    }

    #[test]
    fn w901_is_subject_to_ignore() {
        let cfg = DiagnosticsConfig {
            ignore: s(&["SQLA-W901"]),
            ..Default::default()
        };
        let out = apply_noqa_with_config(vec![], "x  # noqa: SQLA-W303\n", &cfg);
        assert!(out.is_empty());
    }

    #[test]
    fn default_off_set_matches_registry() {
        for code in [
            "SQLA-H414",
            "SQLA-H416",
            "SQLA-H602",
            "SQLA-I207",
            "SQLA-I506",
            "SQLA-W204",
        ] {
            assert!(!is_enabled_by_default(code, &default_select()), "{code}");
        }
        assert!(is_enabled_by_default("SQLA-W901", &default_select()));
    }
}
