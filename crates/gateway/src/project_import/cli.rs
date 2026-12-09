use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};

#[cfg(target_os = "linux")]
use super::{Mode, export, plan};
use super::{Plan, apply, http::Http};

#[derive(Parser)]
#[command(
    bin_name = "orbit-gateway import",
    about = "Import Projects, development seeds and production settings"
)]
struct Import {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read the source Gateway and its existing snapshots.
    #[cfg(target_os = "linux")]
    Plan(PlanArgs),
    /// Export adopted snapshots into seed archives.
    #[cfg(target_os = "linux")]
    Export(ExportArgs),
    /// Import Projects into the destination Gateway.
    Apply(ApplyArgs),
    /// Store a production Instance's dotenv in the destination Gateway database.
    ProductionEnv(ProductionEnvArgs),
}

#[derive(Args)]
#[cfg(target_os = "linux")]
struct PlanArgs {
    /// Source Gateway /api/v1 URL.
    #[arg(long)]
    api: String,
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long, default_value = orbit_incus::DEFAULT_SOCKET)]
    incus_socket: String,
    #[arg(long, default_value = "plan.json")]
    out: PathBuf,
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
}

#[derive(Args)]
#[cfg(target_os = "linux")]
struct ExportArgs {
    #[arg(long, default_value = "plan.json")]
    plan: PathBuf,
    #[arg(long)]
    archives: PathBuf,
    #[arg(long, default_value = orbit_incus::DEFAULT_SOCKET)]
    incus_socket: String,
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
}

#[derive(Args)]
struct ApplyArgs {
    /// Destination Gateway /api/v1 URL.
    #[arg(long)]
    api: String,
    #[arg(long, default_value = "plan.json")]
    plan: PathBuf,
    #[arg(long, default_value = "archives")]
    archives: PathBuf,
    /// Destination app-dev node.
    #[arg(long, default_value = "")]
    node: String,
    #[arg(long, default_value = "")]
    domain_suffix: String,
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Show the decisions and gaps without making changes.
    #[arg(long, conflicts_with = "records_only")]
    dry_run: bool,
    /// Import Project records, including production definitions before cloning.
    #[arg(long)]
    records_only: bool,
}

#[derive(Args)]
struct ProductionEnvArgs {
    #[arg(long, default_value = "plan.json")]
    plan: PathBuf,
    #[arg(long)]
    project: String,
    /// Destination Gateway's existing SQLite database.
    #[arg(long)]
    database: PathBuf,
    /// Local dotenv file supplied for this Project. Its values are never written to the plan.
    #[arg(long)]
    env_file: PathBuf,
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
        #[cfg(target_os = "linux")]
        Command::Plan(args) => {
            let source = Http::new(&args.api, args.token_file.as_deref())?;
            let snapshots = plan::IncusSnapshots::at(&args.incus_socket);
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
        #[cfg(target_os = "linux")]
        Command::Export(args) => {
            tokio::task::spawn_blocking(move || {
                let plan = Plan::open(&args.plan)?;
                export::run(&plan, &args.archives, &args.only, &args.incus_socket)
            })
            .await?
        }
        Command::Apply(args) => {
            let plan = Plan::open(&args.plan)?;
            let destination = Http::new(&args.api, None)?;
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
        Command::ProductionEnv(args) => {
            if args.project == crate::import::SKIPPED_PROJECT {
                println!("{}: skipped", args.project);
                return Ok(());
            }
            let plan = Plan::open(&args.plan)?;
            let settings = plan
                .selected(std::slice::from_ref(&args.project))
                .next()
                .and_then(|entry| entry.production.as_ref())
                .context("Project has no production settings in the plan")?;
            ensure!(
                args.database.is_file(),
                "destination Gateway database is missing"
            );
            let app = crate::app::offline_tool(&args.database, false);
            let count = app
                .scope(async || {
                    crate::app::check_key()?;
                    settings
                        .import_environment(&args.project, &args.env_file)
                        .await
                })
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            println!(
                "{}: {count} production environment keys changed",
                args.project
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::{Parser, error::ErrorKind};

    use super::{Command, Import, execute};

    #[test]
    fn apply_uses_wireguard_identity_without_a_token_file_option() {
        let args = [
            "import",
            "apply",
            "--api",
            "http://destination/api/v1",
            "--node",
            "app-dev",
            "--domain-suffix",
            "omega",
        ];
        assert!(matches!(
            Import::try_parse_from(args).unwrap().command,
            Command::Apply(_)
        ));
        let result = Import::try_parse_from(args.into_iter().chain(["--token-file", "token"]));
        assert!(matches!(result, Err(error) if error.kind() == ErrorKind::UnknownArgument));
    }

    #[tokio::test]
    async fn production_env_skips_the_retired_project_before_opening_files() {
        let command = Import::try_parse_from([
            "import",
            "production-env",
            "--project",
            crate::import::SKIPPED_PROJECT,
            "--plan",
            "absent-plan",
            "--database",
            "absent-database",
            "--env-file",
            "absent-env",
        ])
        .unwrap()
        .command;
        execute(command).await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plan_accepts_a_source_token_and_export_accepts_a_socket() {
        let source = Import::try_parse_from([
            "import",
            "plan",
            "--api",
            "http://source/api/v1",
            "--token-file",
            "token",
        ])
        .unwrap();
        assert!(matches!(source.command, Command::Plan(args) if args.token_file.is_some()));
        let export = Import::try_parse_from([
            "import",
            "export",
            "--archives",
            "archives",
            "--incus-socket",
            "custom.sock",
        ])
        .unwrap();
        assert!(
            matches!(export.command, Command::Export(args) if args.incus_socket == "custom.sock")
        );
    }
}
