use std::path::PathBuf;

use crate::{
    features::schema::{render_schema, render_schema_scoped},
    pipeline::build_workspace_index_with,
};

use super::check::{in_targets, resolve};

#[derive(Debug, clap::Args)]
pub struct SchemaArgs {
    /// Files or directories to scan (default: current directory)
    #[arg()]
    pub paths: Vec<PathBuf>,

    /// Output format: mermaid (default), graphviz, ascii
    #[arg(long, default_value = "mermaid", value_parser = ["mermaid", "graphviz", "ascii"])]
    pub format: String,

    /// Write output to FILE instead of stdout
    #[arg(long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Render only the neighborhood of this model class
    #[arg(long, value_name = "NAME")]
    pub model: Option<String>,

    /// Neighborhood radius in relationship/foreign-key hops (default 1; requires --model)
    #[arg(long, value_name = "N", requires = "model")]
    pub hops: Option<usize>,
}

pub fn run_schema(args: SchemaArgs) -> i32 {
    // Same root, config and scope as `check` (REQ-CLI-12); the diagram covers the
    // models of the given files/directories.
    let resolved = match resolve(&args.paths, &[], &[]) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 2;
        }
    };
    let state = build_workspace_index_with(&resolved.root, &resolved.config);
    state.file_models.retain(|uri, _| {
        uri.to_file_path()
            .is_some_and(|p| in_targets(&p, &resolved.targets))
    });
    let rendered = match &args.model {
        Some(model) => render_schema_scoped(&state, &args.format, model, args.hops.unwrap_or(1)),
        None => Ok(render_schema(&state, &args.format)),
    };
    let diagram = match rendered {
        Ok(d) => d,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 2;
        }
    };

    match args.output {
        Some(path) => {
            if let Err(e) = std::fs::write(&path, &diagram) {
                eprintln!("error: could not write to {}: {e}", path.display());
                return 1;
            }
        }
        None => print!("{diagram}"),
    }

    0
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: SchemaArgs,
    }

    #[test]
    fn hops_without_model_is_a_usage_error_exit_2() {
        let err = Wrapper::try_parse_from(["schema", "--hops", "2"])
            .err()
            .expect("--hops needs --model");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn bad_hops_values_are_usage_errors_exit_2() {
        for bad in ["-1", "x", "1.5"] {
            let err = Wrapper::try_parse_from(["schema", "--model", "User", "--hops", bad])
                .err()
                .expect("invalid --hops must be rejected");
            assert_eq!(err.exit_code(), 2, "{bad}");
        }
    }

    #[test]
    fn model_with_optional_hops_parses() {
        let w = Wrapper::try_parse_from(["schema", "--model", "User"]).unwrap();
        assert_eq!(w.args.model.as_deref(), Some("User"));
        assert_eq!(w.args.hops, None);
        let w = Wrapper::try_parse_from(["schema", "--model", "User", "--hops", "0"]).unwrap();
        assert_eq!(w.args.hops, Some(0));
    }

    #[test]
    fn bogus_format_is_a_usage_error_exit_2() {
        let err = Wrapper::try_parse_from(["schema", "--format", "bogus"])
            .err()
            .expect("bogus format must be rejected");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn known_formats_parse() {
        for f in ["mermaid", "graphviz", "ascii"] {
            assert!(Wrapper::try_parse_from(["schema", "--format", f]).is_ok());
        }
    }
}
