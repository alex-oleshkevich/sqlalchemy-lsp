use std::path::PathBuf;

use super::check::{collect_entries, in_targets, resolve};
use crate::pipeline::build_workspace_index_with;

#[derive(Debug, clap::Args)]
pub struct StatsArgs {
    /// Files or directories to analyse (default: current directory)
    #[arg()]
    pub paths: Vec<PathBuf>,

    /// Enable specific codes, class tokens (SQLA-3xx), or presets (all/none/recommended)
    #[arg(long, value_delimiter = ',')]
    pub select: Vec<String>,

    /// Disable specific codes, class tokens, or presets
    #[arg(long, value_delimiter = ',')]
    pub ignore: Vec<String>,

    /// Output format: text (default) or json
    #[arg(long = "output-format", default_value = "text", value_parser = ["text", "json"])]
    pub format: String,
}

pub fn run_stats(args: StatsArgs) -> i32 {
    let resolved = match resolve(&args.paths, &args.select, &args.ignore) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 2;
        }
    };
    let root = resolved.root.clone();

    let state = build_workspace_index_with(&root, &resolved.config);
    let files_checked = state.file_sources.len();

    // Models, columns, relationships and FKs of files under the target paths.
    let scoped_models: Vec<crate::model::types::Model> = state
        .file_models
        .iter()
        .filter(|e| {
            e.key()
                .to_file_path()
                .is_some_and(|p| in_targets(&p, &resolved.targets))
        })
        .flat_map(|e| e.value().clone())
        .collect();
    let model_count = scoped_models.len();
    let col_count: usize = scoped_models.iter().map(|m| m.columns.len()).sum();
    let rel_count: usize = scoped_models.iter().map(|m| m.relationships.len()).sum();
    let fk_count: usize = scoped_models
        .iter()
        .map(|m| {
            m.columns
                .values()
                .filter(|c| c.foreign_key.is_some())
                .count()
        })
        .sum();

    // Migration heads: revisions not referenced as a down_revision by any other migration
    use crate::alembic::DownRevision;
    let all_revisions: std::collections::HashSet<String> = state
        .migration_files
        .iter()
        .filter_map(|e| e.value().revision.clone())
        .collect();
    let pointed_to: std::collections::HashSet<String> = state
        .migration_files
        .iter()
        .flat_map(|e| match &e.value().down_revision {
            DownRevision::None => vec![],
            DownRevision::Single(s) => vec![s.clone()],
            DownRevision::Multiple(v) => v.clone(),
        })
        .collect();
    let head_count = all_revisions.difference(&pointed_to).count();

    // Finding counts by code — same config, overrides and `# noqa` handling as `check`.
    let mut code_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for entry in collect_entries(&state, &resolved) {
        *code_counts.entry(entry.finding.code).or_default() += 1;
    }
    let total_findings: usize = code_counts.values().sum();

    // Model names for summary
    let mut model_names: Vec<String> = scoped_models.iter().map(|m| m.name.clone()).collect();
    model_names.sort();

    if args.format == "json" {
        let obj = serde_json::json!({
            "workspace": root.display().to_string(),
            "files_checked": files_checked,
            "models": model_count,
            "columns": col_count,
            "relationships": rel_count,
            "foreign_keys": fk_count,
            "migration_heads": head_count,
            "findings_by_code": code_counts,
            "total_findings": total_findings,
        });
        println!("{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
    } else {
        println!(
            "Workspace: {}   (checked {files_checked} files)",
            root.display()
        );
        println!();
        let names_str = if model_names.is_empty() {
            "none".to_string()
        } else {
            format!("({})", model_names.join(", "))
        };
        println!("  Models           {model_count:<5} {names_str}");
        println!("  Columns          {col_count}");
        println!("  Relationships    {rel_count}");
        println!("  Foreign keys     {fk_count}");
        println!("  Migration heads  {head_count}");
        println!();
        println!("Findings by code");
        if code_counts.is_empty() {
            println!("  none");
        } else {
            for (code, count) in &code_counts {
                println!("  {code:<12} {count}");
            }
            println!("  {}", "\u{2500}".repeat(13));
            println!("  Total        {total_findings}");
        }
    }

    0
}
