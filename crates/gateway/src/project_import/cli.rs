use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

#[cfg(target_os = "linux")]
use super::{Mode, export, plan};
use super::{Plan, apply, http::Http};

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
    #[cfg(target_os = "linux")]
    Plan(PlanArgs),
    /// Export adopted snapshots into seed archives.
    #[cfg(target_os = "linux")]
    Export(ExportArgs),
    /// Import Projects into the destination Gateway.
    Apply(ApplyArgs),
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
    }
}

#[cfg(test)]
mod tests {
    use clap::{Parser, error::ErrorKind};

    use super::{Command, Import};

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
