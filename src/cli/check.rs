use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use tower_lsp_server::ls_types::{
    CodeAction, CodeActionContext, CodeActionOrCommand, CodeActionParams, Diagnostic,
    DiagnosticSeverity, NumberOrString, PartialResultParams, PositionEncodingKind,
    TextDocumentIdentifier, TextEdit, Uri, WorkDoneProgressParams,
};

use crate::{
    codes,
    config::{self, Config},
    features::code_action,
    model::types::FixKind,
    pipeline::build_workspace_index_with,
    state::WorkspaceState,
    util::positions::range_to_byte_range,
};

use super::format::{Finding, FixResult, Reporter, render};

// ── CLI types ─────────────────────────────────────────────────────────────────

#[derive(Debug, clap::Args)]
pub struct CheckArgs {
    /// Files or directories to check (default: current directory)
    #[arg()]
    pub paths: Vec<PathBuf>,

    /// Enable specific codes, class tokens (SQLA-3xx), or presets (all/none/recommended)
    #[arg(long, value_delimiter = ',')]
    pub select: Vec<String>,

    /// Disable specific codes, class tokens, or presets
    #[arg(long, value_delimiter = ',')]
    pub ignore: Vec<String>,

    /// Output reporter — concise (default), full, json, json-lines, grouped, github, gitlab, junit, pylint
    #[arg(long, alias = "output-format", default_value = "concise")]
    pub reporter: Reporter,

    /// Apply Safe fixes to disk
    #[arg(long)]
    pub fix: bool,

    /// Also apply Unsafe fixes (requires --fix)
    #[arg(long = "unsafe")]
    pub apply_unsafe: bool,

    /// Exit 0 even when findings are present (for reporting-only CI jobs)
    #[arg(long)]
    pub exit_zero: bool,
}

// ── Shared resolution (check + stats) ─────────────────────────────────────────

/// Workspace root, absolute target paths, and the project config with the CLI
/// flags merged on top.
pub(crate) struct Resolved {
    pub root: PathBuf,
    pub targets: Vec<PathBuf>,
    pub config: Config,
}

/// Resolve root, targets and config. `--select`/`--ignore` replace the config's
/// `select`/`ignore` (including inside per-glob `overrides`); everything else
/// (severity, overrides' other keys) comes from the config. Errors are
/// user-facing messages that map to exit 2.
pub(crate) fn resolve(
    paths: &[PathBuf],
    select: &[String],
    ignore: &[String],
) -> Result<Resolved, String> {
    for token in select.iter().chain(ignore.iter()) {
        if !is_valid_filter_token(token) {
            return Err(format!(
                "unknown diagnostic code or token `{token}`\nhint: use `SQLA-<letter><digits>`, a class token like `SQLA-3xx`, or a preset (`all`, `none`, `recommended`)"
            ));
        }
    }

    let root = determine_root(paths);
    let targets: Vec<PathBuf> = if paths.is_empty() {
        vec![root.clone()]
    } else {
        paths.iter().map(|p| absolutize(p)).collect()
    };

    let mut config = config::load_config_checked(&root)?;
    let unknown = config
        .diagnostics
        .unknown_tokens()
        .into_iter()
        .chain(
            config
                .overrides
                .iter()
                .flat_map(|o| o.diagnostics.unknown_tokens()),
        )
        .next();
    if let Some(token) = unknown {
        return Err(format!(
            "unknown diagnostic code or token `{token}` in config"
        ));
    }

    if !select.is_empty() {
        config.diagnostics.select = select.to_vec();
        config.diagnostics.select_set = true;
        for o in &mut config.overrides {
            o.diagnostics.select_set = false;
        }
    }
    if !ignore.is_empty() {
        config.diagnostics.ignore = ignore.to_vec();
        for o in &mut config.overrides {
            o.diagnostics.ignore.clear();
        }
    }

    Ok(Resolved {
        root,
        targets,
        config,
    })
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

pub fn run_check(args: CheckArgs) -> i32 {
    // --unsafe without --fix is a usage error
    if args.apply_unsafe && !args.fix {
        eprintln!("error: --unsafe requires --fix");
        return 2;
    }

    let resolved = match resolve(&args.paths, &args.select, &args.ignore) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 2;
        }
    };

    // Build the full workspace index
    let state = build_workspace_index_with(&resolved.root, &resolved.config);
    let files_checked = state.file_sources.len();

    // Findings under the target paths, with config select/ignore/severity,
    // per-glob overrides, and `# noqa` (plus SQLA-W901) applied.
    let mut entries = collect_entries(&state, &resolved);

    // Apply --fix / --fix --unsafe
    let fix_result = if args.fix {
        Some(apply_fixes(&mut entries, &state, args.apply_unsafe))
    } else {
        None
    };

    let findings: Vec<Finding> = entries.into_iter().map(|e| e.finding).collect();

    // Render
    let use_color = !args.reporter.is_machine()
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
        && std::env::var("NO_COLOR").is_err();

    let mut stdout = std::io::stdout();
    render(
        &findings,
        &args.reporter,
        files_checked,
        fix_result.as_ref(),
        use_color,
        &mut stdout,
    );

    // Exit code
    if args.exit_zero || findings.is_empty() {
        0
    } else {
        1
    }
}

// ── Workspace root discovery ──────────────────────────────────────────────────

const ROOT_MARKERS: &[&str] = &[
    "pyproject.toml",
    "sqlalchemy-lsp.toml",
    "alembic.ini",
    ".git",
];

/// The workspace root for `paths`: the nearest ancestor of the first path
/// (inclusive) holding a root marker, else the path's own directory.
///
/// The pipeline skips hidden directories below the root, so when the target
/// sits under a hidden directory of that root the target's directory is used
/// instead — an explicitly given path is never filtered out.
pub fn determine_root(paths: &[PathBuf]) -> PathBuf {
    let start = paths
        .first()
        .map(|p| absolutize(p))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let start = if start.is_file() {
        start.parent().unwrap_or(&start).to_path_buf()
    } else {
        start
    };

    let root = start
        .ancestors()
        .find(|d| ROOT_MARKERS.iter().any(|m| d.join(m).exists()))
        .unwrap_or(&start)
        .to_path_buf();

    let hidden_below_root = start.strip_prefix(&root).is_ok_and(|rel| {
        rel.components()
            .any(|c| matches!(c, Component::Normal(n) if n.to_string_lossy().starts_with('.')))
    });
    if hidden_below_root { start } else { root }
}

// ── Finding collection ────────────────────────────────────────────────────────

/// A reportable finding plus its quick-fix offer (needed by `--fix`).
pub(crate) struct Entry {
    pub finding: Finding,
    /// `None` when no quick-fix is offered for this finding.
    pub fix: Option<Fix>,
}

/// A quick-fix offer as listed by `code_action` (edits not yet resolved): safety,
/// catalog rank and the action to resolve when `--fix` applies it.
pub(crate) struct Fix {
    pub safe: bool,
    pub rank: usize,
    action: CodeAction,
}

/// The quick-fix `code_action` offers for `diag` at list time (REQ-CLI-09: "fixable"
/// means the editor offers a fix for this very diagnostic, not that the code has one).
/// Edits are resolved later, only for fixes `--fix` will apply.
fn quickfix_for(uri: &Uri, diag: &Diagnostic, state: &Arc<WorkspaceState>) -> Option<Fix> {
    let params = CodeActionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        range: diag.range,
        context: CodeActionContext {
            diagnostics: vec![diag.clone()],
            only: None,
            trigger_kind: None,
        },
        work_done_progress_params: WorkDoneProgressParams {
            work_done_token: None,
        },
        partial_result_params: PartialResultParams {
            partial_result_token: None,
        },
    };
    let action: CodeAction = code_action::provide_code_actions(&params, state)
        .into_iter()
        .find_map(|a| match a {
            CodeActionOrCommand::CodeAction(a)
                if a.kind == Some(tower_lsp_server::ls_types::CodeActionKind::QUICKFIX)
                    && a.diagnostics.as_ref().is_some_and(|ds| {
                        ds.iter()
                            .any(|d| d.code == diag.code && d.range == diag.range)
                    }) =>
            {
                Some(a)
            }
            _ => None,
        })?;
    let data: Option<code_action::ActionData> = action
        .data
        .clone()
        .and_then(|v| serde_json::from_value(v).ok());
    let (safe, rank) = data.map_or((false, usize::MAX), |d| {
        (d.safe, code_action::catalog_rank(&d.action_id))
    });
    Some(Fix { safe, rank, action })
}

/// Resolve a listed offer into its edits; empty when it yields none.
fn resolve_fix_edits(fix: &Fix, state: &Arc<WorkspaceState>) -> Vec<(Uri, TextEdit)> {
    let resolved = code_action::resolve_code_action(fix.action.clone(), state);
    resolved
        .edit
        .and_then(|e| e.changes)
        .into_iter()
        .flatten()
        .flat_map(|(u, es)| es.into_iter().map(move |t| (u.clone(), t)))
        .collect()
}

pub(crate) fn in_targets(file_path: &Path, targets: &[PathBuf]) -> bool {
    targets.iter().any(|t| file_path.starts_with(t))
}

pub(crate) fn collect_entries(state: &Arc<WorkspaceState>, resolved: &Resolved) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();

    for item in state.diagnostics.iter() {
        let uri = item.key();
        let diags = item.value();

        let Some(file_path) = uri.to_file_path() else {
            continue;
        };

        // Only include findings under one of the target paths
        if !in_targets(&file_path, &resolved.targets) {
            continue;
        }

        let rel_path = file_path
            .strip_prefix(&resolved.root)
            .unwrap_or(&file_path)
            .to_string_lossy()
            .into_owned();

        let source = state
            .file_sources
            .get(uri)
            .map(|s| s.clone())
            .unwrap_or_default();

        // Same engine as the LSP: select/ignore/severity, then `# noqa` + W901.
        let diag_config = resolved.config.diagnostics_for(&rel_path);
        let diags = config::filter_diagnostics(diags.clone(), &diag_config);
        let diags = config::apply_noqa_with_config(diags, &source, &diag_config);

        for diag in diags {
            let code = match &diag.code {
                Some(NumberOrString::String(s)) => s.clone(),
                _ => continue,
            };

            let source_line = source
                .lines()
                .nth(diag.range.start.line as usize)
                .map(|l| l.to_string());

            let fix = quickfix_for(uri, &diag, state);
            let finding = Finding {
                rel_path: rel_path.clone(),
                code: code.clone(),
                message: diag.message.clone(),
                severity: diag.severity.unwrap_or(DiagnosticSeverity::WARNING),
                line: diag.range.start.line + 1,
                col: diag.range.start.character + 1,
                end_line: diag.range.end.line + 1,
                end_col: diag.range.end.character + 1,
                fix_kind: fix.as_ref().map_or(FixKind::None, |f| {
                    if f.safe {
                        FixKind::Safe
                    } else {
                        FixKind::Unsafe
                    }
                }),
                source_line,
            };
            entries.push(Entry { finding, fix });
        }
    }

    // Sort deterministically: by file, then line, then col
    entries.sort_by(|a, b| {
        let (a, b) = (&a.finding, &b.finding);
        a.rel_path
            .cmp(&b.rel_path)
            .then(a.line.cmp(&b.line))
            .then(a.col.cmp(&b.col))
    });

    entries
}

// ── Filter tokens (--select / --ignore) ───────────────────────────────────────

/// `true` for a preset, a registered code, or a class token with codes in it.
pub fn is_valid_filter_token(token: &str) -> bool {
    codes::is_valid_token(token)
}

// ── --fix application ─────────────────────────────────────────────────────────

/// One finding's fix: every edit of the quick-fix, possibly spanning files.
struct FixGroup {
    entry_idx: usize,
    rank: usize,
    edits: Vec<(Uri, TextEdit)>,
}

fn pos_key(p: tower_lsp_server::ls_types::Position) -> (u32, u32) {
    (p.line, p.character)
}

/// Two distinct edits clash when their ranges overlap or start at the same
/// position (two inserts at one point have no defined order).
fn edits_conflict(a: &TextEdit, b: &TextEdit) -> bool {
    let (as_, ae) = (pos_key(a.range.start), pos_key(a.range.end));
    let (bs, be) = (pos_key(b.range.start), pos_key(b.range.end));
    as_ == bs || (as_ < be && bs < ae)
}

/// Choose the fixes to write (REQ-CA-23): fixes confined to one file go through
/// the editor's fix-all merge (`code_action::merge_fixes`, start offset then
/// catalog rank); the rare fix spanning several files is accepted afterwards
/// only when none of its edits clashes. Returns the accepted edits per file and
/// the accepted group indices.
fn select_fixes(groups: &[FixGroup]) -> (HashMap<Uri, Vec<TextEdit>>, Vec<usize>) {
    let mut per_file: HashMap<Uri, Vec<code_action::FixGroup<usize>>> = HashMap::new();
    for g in groups {
        let first = g.edits.first().map(|(u, _)| u);
        if let Some(u) = first.filter(|u| g.edits.iter().all(|(v, _)| v == *u)) {
            per_file
                .entry(u.clone())
                .or_default()
                .push(code_action::FixGroup {
                    rank: g.rank,
                    // The entry index rides along so accepted fixes map back.
                    tag: g.entry_idx,
                    edits: g.edits.iter().map(|(_, t)| t.clone()).collect(),
                });
        }
    }
    let mut accepted: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    let mut taken_entries: HashSet<usize> = HashSet::new();
    for (u, gs) in per_file {
        let (entries, edits) = code_action::merge_fixes(gs);
        taken_entries.extend(entries);
        accepted.insert(u, edits);
    }
    let mut taken: Vec<usize> = Vec::new();
    for (gi, g) in groups.iter().enumerate() {
        let single_file = g
            .edits
            .first()
            .is_some_and(|(u, _)| g.edits.iter().all(|(v, _)| v == u));
        if single_file {
            if taken_entries.contains(&g.entry_idx) {
                taken.push(gi);
            }
            continue;
        }
        let clash = g.edits.iter().any(|(u, t)| {
            accepted
                .get(u)
                .is_some_and(|v| v.iter().any(|a| a != t && edits_conflict(a, t)))
        });
        if clash {
            continue;
        }
        for (u, t) in &g.edits {
            let v = accepted.entry(u.clone()).or_default();
            if !v.contains(t) {
                v.push(t.clone());
            }
        }
        taken.push(gi);
    }
    (accepted, taken)
}

/// Apply non-conflicting `edits` to `source` in one pass, from the end of the
/// file backwards so earlier offsets stay valid. Edit columns are UTF-8 bytes,
/// the encoding every feature works in.
fn apply_edits(source: &str, edits: &[TextEdit]) -> String {
    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let (s, en) = range_to_byte_range(source, e.range, &PositionEncodingKind::UTF8);
            (s, en, e.new_text.as_str())
        })
        .collect();
    spans.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut out = source.to_string();
    for (s, e, text) in spans {
        out.replace_range(s..e, text);
    }
    out
}

/// Apply the quick-fix of each reportable finding whose [`FixKind`] is allowed.
/// Only `quickfix` actions attached to that finding's own diagnostic are used
/// (never proactive refactors); overlapping fixes are dropped; a finding is
/// removed from `entries` only when its fix was written to disk.
fn apply_fixes(
    entries: &mut Vec<Entry>,
    state: &Arc<WorkspaceState>,
    apply_unsafe: bool,
) -> FixResult {
    let mut groups: Vec<FixGroup> = Vec::new();

    for (idx, entry) in entries.iter().enumerate() {
        let allowed = match entry.finding.fix_kind {
            FixKind::Safe => true,
            FixKind::Unsafe => apply_unsafe,
            FixKind::None => false,
        };
        if !allowed {
            continue;
        }
        let Some(fix) = &entry.fix else {
            continue;
        };
        let edits = resolve_fix_edits(fix, state);
        if edits.is_empty() {
            continue;
        }
        groups.push(FixGroup {
            entry_idx: idx,
            rank: fix.rank,
            edits,
        });
    }

    let (accepted, taken) = select_fixes(&groups);

    // Write each changed file once.
    let mut failed: HashSet<Uri> = HashSet::new();
    for (uri, edits) in &accepted {
        let source = state
            .file_sources
            .get(uri)
            .map(|s| s.clone())
            .unwrap_or_default();
        let new_source = apply_edits(&source, edits);
        let written = uri
            .to_file_path()
            .ok_or_else(|| "not a file URI".to_string())
            .and_then(|p| std::fs::write(&p, &new_source).map_err(|e| e.to_string()));
        if let Err(e) = written {
            eprintln!("error: could not write fixes to {}: {e}", uri.as_str());
            failed.insert(uri.clone());
        }
    }

    // Count and drop only the findings whose whole fix landed.
    let mut fixed_idx: HashSet<usize> = HashSet::new();
    for gi in taken {
        let g = &groups[gi];
        if g.edits.iter().all(|(u, _)| !failed.contains(u)) {
            fixed_idx.insert(g.entry_idx);
        }
    }
    let fixed = fixed_idx.len();
    let mut i = 0usize;
    entries.retain(|_| {
        let keep = !fixed_idx.contains(&i);
        i += 1;
        keep
    });

    // Findings whose fix was dropped (conflict, failed write) stay fixable and are
    // still counted below.
    let unsafe_fixable = entries
        .iter()
        .filter(|e| matches!(e.finding.fix_kind, FixKind::Unsafe))
        .count();

    FixResult {
        fixed,
        remaining: entries.len(),
        unsafe_fixable,
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::ls_types::{Position, Range};

    fn uri(path: &str) -> Uri {
        format!("file://{path}").parse().unwrap()
    }

    fn insert(line: u32, col: u32, text: &str) -> TextEdit {
        let p = Position {
            line,
            character: col,
        };
        TextEdit {
            range: Range { start: p, end: p },
            new_text: text.to_string(),
        }
    }

    // ── REQ-CLI-04: filter tokens ─────────────────────────────────────────────

    #[test]
    fn req_cli_04_unknown_token_rejected() {
        assert!(!is_valid_filter_token("SQLA-NOPE"));
        assert!(!is_valid_filter_token("not-a-code"));
        assert!(!is_valid_filter_token("SQLA-W999"));
        assert!(!is_valid_filter_token("SQLA-8xx"));
        assert!(is_valid_filter_token("all"));
        assert!(is_valid_filter_token("SQLA-3xx"));
        assert!(is_valid_filter_token("SQLA-W303"));
        assert!(is_valid_filter_token("SQLA-W901"));
    }

    #[test]
    fn req_cli_04_cli_select_replaces_config_select() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sqlalchemy-lsp.toml"),
            "[diagnostics]\nselect = [\"all\"]\nignore = [\"SQLA-W303\"]\n",
        )
        .unwrap();
        let r = resolve(&[dir.path().to_path_buf()], &["SQLA-H205".to_string()], &[]).unwrap();
        assert_eq!(r.config.diagnostics.select, ["SQLA-H205"]);
        assert_eq!(r.config.diagnostics.ignore, ["SQLA-W303"]);
    }

    #[test]
    fn req_cli_04_unknown_config_token_is_fatal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sqlalchemy-lsp.toml"),
            "[diagnostics]\nignore = [\"SQLA-W999\"]\n",
        )
        .unwrap();
        assert!(resolve(&[dir.path().to_path_buf()], &[], &[]).is_err());
    }

    #[test]
    fn req_cli_04_bad_flag_is_fatal() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve(&[dir.path().to_path_buf()], &["bogus".to_string()], &[]).is_err());
    }

    // ── root discovery ────────────────────────────────────────────────────────

    #[test]
    fn determine_root_stops_at_nearest_pyproject() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let proj = dir.path().join("proj");
        let pkg = proj.join("pkg").join("sub");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(proj.join("pyproject.toml"), "").unwrap();
        assert_eq!(determine_root(&[pkg]), proj);
    }

    #[test]
    fn determine_root_recognises_lsp_toml_and_alembic_ini() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir_all(a.join("x")).unwrap();
        std::fs::create_dir_all(b.join("x")).unwrap();
        std::fs::write(a.join("sqlalchemy-lsp.toml"), "").unwrap();
        std::fs::write(b.join("alembic.ini"), "").unwrap();
        assert_eq!(determine_root(&[a.join("x")]), a);
        assert_eq!(determine_root(&[b.join("x")]), b);
    }

    #[test]
    fn determine_root_never_hides_target_under_hidden_dir() {
        // A stray `.git` above a dot-named temp project must not make the
        // project root the parent (whose hidden child would then be skipped).
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let proj = dir.path().join(".tmpproj");
        std::fs::create_dir_all(&proj).unwrap();
        assert_eq!(determine_root(std::slice::from_ref(&proj)), proj);
    }

    // ── --fix edit merging ────────────────────────────────────────────────────

    #[test]
    fn apply_edits_three_inserts_in_one_pass() {
        let src = "a\nb\nc\n";
        let edits = vec![insert(0, 1, "1"), insert(1, 1, "2"), insert(2, 1, "3")];
        assert_eq!(apply_edits(src, &edits), "a1\nb2\nc3\n");
    }

    #[test]
    fn apply_edits_columns_are_utf8_bytes() {
        // `é` is 2 bytes / 1 UTF-16 unit: the edit after it must land on the
        // byte column the fix builders emit, not 1 column to the right.
        let src = "prénom: Mapped[str]\n";
        let at = src.find("Mapped").unwrap() as u32;
        let end = src.find("]\n").unwrap() as u32 + 1;
        let edits = vec![insert(0, at, "Optional["), insert(0, end, "]")];
        assert_eq!(apply_edits(src, &edits), "prénom: Optional[Mapped[str]]\n");
    }

    #[test]
    fn apply_edits_same_line_inserts_keep_original_positions() {
        let src = "abcdef\n";
        let edits = vec![insert(0, 1, "X"), insert(0, 4, "Y")];
        assert_eq!(apply_edits(src, &edits), "aXbcdYef\n");
    }

    #[test]
    fn overlapping_fix_groups_are_dropped_not_corrupted() {
        let u = uri("/tmp/m.py");
        let replace = |sc, ec, t: &str| TextEdit {
            range: Range {
                start: Position {
                    line: 0,
                    character: sc,
                },
                end: Position {
                    line: 0,
                    character: ec,
                },
            },
            new_text: t.to_string(),
        };
        let groups = vec![
            FixGroup {
                entry_idx: 0,
                rank: 0,
                edits: vec![(u.clone(), replace(2, 6, "AAA"))],
            },
            FixGroup {
                entry_idx: 1,
                rank: 0,
                edits: vec![(u.clone(), replace(4, 8, "BBB"))], // overlaps group 0
            },
            FixGroup {
                entry_idx: 2,
                rank: 0,
                edits: vec![(u.clone(), replace(8, 9, "C"))],
            },
            FixGroup {
                entry_idx: 3,
                rank: 0,
                edits: vec![(u.clone(), insert(0, 2, "D"))], // same start as group 0
            },
        ];
        let (accepted, taken) = select_fixes(&groups);
        assert_eq!(taken, [0, 2]);
        assert_eq!(accepted[&u].len(), 2);
        assert_eq!(apply_edits("01234567890\n", &accepted[&u]), "01AAA67C90\n");
    }

    #[test]
    fn identical_edits_from_two_findings_are_shared() {
        let u = uri("/tmp/m.py");
        let e = insert(0, 0, "x");
        let groups = vec![
            FixGroup {
                entry_idx: 0,
                rank: 0,
                edits: vec![(u.clone(), e.clone())],
            },
            FixGroup {
                entry_idx: 1,
                rank: 0,
                edits: vec![(u.clone(), e)],
            },
        ];
        let (accepted, taken) = select_fixes(&groups);
        assert_eq!(taken, [0, 1]);
        assert_eq!(accepted[&u].len(), 1);
    }

    // ── REQ-CLI-03: scope ─────────────────────────────────────────────────────

    #[test]
    fn req_cli_03_index_honours_model_paths() {
        let dir = tempfile::tempdir().unwrap();
        let src = "from sqlalchemy.orm import DeclarativeBase\n\nclass Base(DeclarativeBase):\n    pass\n\nclass T(Base):\n    __tablename__ = \"t\"\n";
        for d in ["app", "other"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
            std::fs::write(dir.path().join(d).join("models.py"), src).unwrap();
        }
        let cfg = Config {
            model_paths: vec!["app".to_string()],
            ..Default::default()
        };
        let state = build_workspace_index_with(dir.path(), &cfg);
        let files: Vec<String> = state
            .file_sources
            .iter()
            .filter_map(|e| {
                e.key()
                    .to_file_path()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].contains("app"), "{files:?}");
    }

    // ── REQ-CLI-10: exit codes ────────────────────────────────────────────────

    #[test]
    fn req_cli_10_unsafe_without_fix_is_usage_error() {
        let args = CheckArgs {
            paths: vec![],
            select: vec![],
            ignore: vec![],
            reporter: Reporter::Concise,
            fix: false,
            apply_unsafe: true,
            exit_zero: false,
        };
        assert_eq!(run_check(args), 2);
    }
}
