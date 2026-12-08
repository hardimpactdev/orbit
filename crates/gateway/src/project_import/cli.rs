use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use super::{Mode, Plan, apply, export, http::Http, plan};

#[derive(Parser)]
#[command(
    bin_name = "orbit-gateway import",
    about = "Import Projects and development seeds"
)]
struct Import {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read the source Gateway and its existing snapshots.
    Plan(PlanArgs),
    /// Export adopted snapshots into seed archives.
    Export(ExportArgs),
    /// Import Projects into the destination Gateway.
    Apply(ApplyArgs),
}

#[derive(Args)]
struct PlanArgs {
    /// Source Gateway /api/v1 URL.
    #[arg(long)]
    api: String,
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long, default_value = "/var/lib/incus/unix.socket")]
    incus_socket: PathBuf,
    #[arg(long, default_value = "plan.json")]
    out: PathBuf,
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
}

#[derive(Args)]
struct ExportArgs {
    #[arg(long, default_value = "plan.json")]
    plan: PathBuf,
    #[arg(long)]
    archives: PathBuf,
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
}

#[derive(Args)]
struct ApplyArgs {
    /// Destination Gateway /api/v1 URL.
    #[arg(long)]
    api: String,
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long, default_value = "plan.json")]
    plan: PathBuf,
    #[arg(long, default_value = "archives")]
    archives: PathBuf,
    /// Destination app-dev node.
    #[arg(long)]
    node: String,
    #[arg(long)]
    domain_suffix: String,
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Show the decisions and gaps without making changes.
    #[arg(long, conflicts_with = "records_only")]
    dry_run: bool,
    /// Import Projects, steps and processes.
    #[arg(long)]
    records_only: bool,
}

pub(crate) fn run() -> ExitCode {
    let args =
        std::iter::once(OsString::from("orbit-gateway import")).chain(std::env::args_os().skip(2));
    let import = match Import::try_parse_from(args) {
        Ok(import) => import,
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            return if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            };
        }
    };
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => match runtime.block_on(execute(import.command)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("orbit-gateway import: {error:#}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("orbit-gateway import: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(command: Command) -> Result<()> {
    match command {
        Command::Plan(args) => {
            let source = Http::new(&args.api, args.token_file.as_deref())?;
            let snapshots = plan::IncusSnapshots::at(&args.incus_socket)?;
            let plan = plan::build(&source, &snapshots, &args.only).await?;
            plan::write(&plan, &args.out)?;
            let adopted = plan
                .projects
                .iter()
                .filter(|p| p.default.mode == Mode::Adopt)
                .count();
            println!(
                "plan: {} Projects, {adopted} seeds to adopt -> {}",
                plan.projects.len(),
                args.out.display()
            );
            if !plan.missing.is_empty() {
                println!("missing in the running Orbit: {}", plan.missing.join(", "));
            }
            Ok(())
        }
        Command::Export(args) => {
            let plan = Plan::open(&args.plan)?;
            export::run(&plan, &args.archives, &args.only)
        }
        Command::Apply(args) => {
            let plan = Plan::open(&args.plan)?;
            let destination = Http::new(&args.api, args.token_file.as_deref())?;
            let mode = if args.dry_run {
                apply::ApplyMode::Dry
            } else if args.records_only {
                apply::ApplyMode::Records
            } else {
                apply::ApplyMode::Real
            };
            apply::run(
                &destination,
                &plan,
                apply::Options {
                    mode,
                    only: &args.only,
                    archives: &args.archives,
                    node: &args.node,
                    suffix: &args.domain_suffix,
                },
            )
            .await
        }
    }
}
