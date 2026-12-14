use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

use buildloom::exit_code;
use buildloom::project::Project;
use buildloom::render;

#[derive(Parser)]
#[command(
    name = "buildloom",
    version,
    about = "Incremental build execution engine"
)]
struct Cli {
    /// Workspace root (the directory containing buildloom.toml).
    #[arg(short = 'C', value_name = "DIR", global = true, default_value = ".")]
    directory: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the dependency graph of the selected targets.
    Graph {
        /// Targets to include with their dependencies (default: workspace.default).
        targets: Vec<String>,
        #[arg(long, value_enum, default_value_t = GraphFormat::Text)]
        format: GraphFormat,
    },
    /// Show a target's definition, or list all targets.
    Inspect { target: Option<String> },
}

#[derive(Clone, Copy, ValueEnum)]
enum GraphFormat {
    Text,
    Dot,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(output) => {
            // A closed stdout (for example `| head`) is not an error.
            let _ = std::io::stdout().write_all(output.as_bytes());
            ExitCode::SUCCESS
        }
        Err((code, message)) => {
            let _ = writeln!(std::io::stderr(), "error: {message}");
            ExitCode::from(code as u8)
        }
    }
}

fn run(cli: Cli) -> Result<String, (i32, String)> {
    let config_error = |message: String| (exit_code::CONFIGURATION, message);
    let project = Project::load(&cli.directory).map_err(|e| config_error(e.to_string()))?;
    match cli.command {
        Command::Graph { targets, format } => {
            let nodes = project
                .closure(&targets)
                .map_err(|e| config_error(e.to_string()))?;
            Ok(match format {
                GraphFormat::Text => render::graph_text(&project, &nodes),
                GraphFormat::Dot => render::graph_dot(&project, &nodes),
            })
        }
        Command::Inspect { target: None } => Ok(render::target_list(&project)),
        Command::Inspect { target: Some(name) } => render::inspect_target(&project, &name)
            .ok_or_else(|| config_error(format!("unknown target {name:?}"))),
    }
}
