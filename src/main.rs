use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

use buildloom::build::{self, BuildError, BuildRequest};
use buildloom::clean::{self, CleanRequest};
use buildloom::exec::Timeouts;
use buildloom::exit_code;
use buildloom::explain::{self, ExplainRequest};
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
    /// Run the selected targets and their dependencies.
    Build {
        /// Targets to build (default: workspace.default).
        targets: Vec<String>,
        /// Maximum number of actions running at once (default: available CPUs).
        #[arg(short = 'j', long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        jobs: Option<u32>,
        /// Keep running actions that do not depend on a failed one.
        #[arg(short = 'k', long)]
        keep_going: bool,
        /// Print each command as it starts, with why it runs.
        #[arg(short = 'v', long)]
        verbose: bool,
        /// Run TARGET even if it is up to date (repeatable).
        #[arg(long, value_name = "TARGET")]
        force: Vec<String>,
        /// Run every action of the build, even if it is up to date.
        #[arg(long)]
        force_all: bool,
        /// Show what would run, like `explain`, without running anything.
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Show whether each action would run, and why.
    Explain {
        /// Targets to explain with their dependencies (default: workspace.default).
        targets: Vec<String>,
        /// Show the outcome of each action in the last build instead.
        #[arg(long)]
        last: bool,
    },
    /// Show the dependency graph of the selected targets.
    Graph {
        /// Targets to include with their dependencies (default: workspace.default).
        targets: Vec<String>,
        #[arg(long, value_enum, default_value_t = GraphFormat::Text)]
        format: GraphFormat,
    },
    /// Show a target's definition, record and last outcome, or list all targets.
    Inspect {
        /// Target to show (default: list every target and alias).
        target: Option<String>,
    },
    /// Delete outputs and records (all of them, or those of TARGETS).
    Clean {
        /// Targets whose outputs and records to delete (default: everything).
        targets: Vec<String>,
        /// Also clean every dependency of TARGETS.
        #[arg(long)]
        deps: bool,
        /// Also delete the state database and logs (whole workspace only).
        #[arg(long)]
        state: bool,
        /// Show what would be deleted; delete nothing.
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// List every deleted path.
        #[arg(short = 'v', long)]
        verbose: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum GraphFormat {
    Text,
    Dot,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Build {
        targets,
        jobs,
        keep_going,
        verbose,
        force,
        force_all,
        dry_run,
    } = cli.command
    {
        if dry_run {
            let request = ExplainRequest {
                targets,
                force,
                force_all,
                last: false,
            };
            return finish(explain::run(&cli.directory, &request));
        }
        let request = BuildRequest {
            targets,
            jobs: jobs.map(|j| j as usize),
            keep_going,
            verbose,
            timeouts: Timeouts::default(),
            force,
            force_all,
        };
        let code = match build::run(&cli.directory, &request) {
            Ok(code) => code,
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "error: {}", error.message);
                error.code
            }
        };
        return ExitCode::from(code as u8);
    }
    if let Command::Clean {
        targets,
        deps,
        state,
        dry_run,
        verbose,
    } = cli.command
    {
        let request = CleanRequest {
            targets,
            deps,
            state,
            dry_run,
            verbose,
        };
        return match clean::run(&cli.directory, &request) {
            Ok((output, code)) => {
                let _ = std::io::stdout().write_all(output.as_bytes());
                ExitCode::from(code as u8)
            }
            Err(error) => finish(Err(error)),
        };
    }
    if let Command::Explain { targets, last } = cli.command {
        let request = ExplainRequest {
            targets,
            last,
            ..ExplainRequest::default()
        };
        return finish(explain::run(&cli.directory, &request));
    }
    finish(run(cli))
}

fn finish(result: Result<String, BuildError>) -> ExitCode {
    match result {
        Ok(output) => {
            // A closed stdout (for example `| head`) is not an error.
            let _ = std::io::stdout().write_all(output.as_bytes());
            ExitCode::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "error: {}", error.message);
            ExitCode::from(error.code as u8)
        }
    }
}

fn run(cli: Cli) -> Result<String, BuildError> {
    let config_error = |message: String| BuildError {
        code: exit_code::CONFIGURATION,
        message,
    };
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
        Command::Inspect { target: Some(name) } => {
            let definition = render::inspect_target(&project, &name)
                .ok_or_else(|| config_error(format!("unknown target {name:?}")))?;
            Ok(definition + &explain::inspect_state(&project, &name)?)
        }
        Command::Build { .. } | Command::Explain { .. } | Command::Clean { .. } => {
            unreachable!("handled in main")
        }
    }
}
