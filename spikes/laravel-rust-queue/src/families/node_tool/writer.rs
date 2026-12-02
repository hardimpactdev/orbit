// The descriptor protocol has a dedicated Unix listener and never runs on the HTTP router.
// This entry point belongs to the family-local writer binary.
mod cluster_router_unset;
#[path = "../../unix_descriptor.rs"]
mod unix_descriptor;
#[path = "../../writable_gateway.rs"]
mod writable_gateway;

fn main() -> std::process::ExitCode {
    use std::{io, path::PathBuf, process::ExitCode};

    use laravel::config::database::ConnectionConfig as DatabaseConnection;
    use laravel::db::sqlx::sqlite::SqliteConnectOptions;

    let Some((main, socket, lock_root)) = std::env::var_os("DB_DATABASE")
        .zip(std::env::var_os("ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET"))
        .zip(std::env::var_os("ORBIT_HOME"))
        .map(|((main, socket), home)| {
            (
                PathBuf::from(main),
                PathBuf::from(socket),
                PathBuf::from(home).join("locks/cluster-router"),
            )
        })
    else {
        eprintln!(
            "Cluster Router writer requires DB_DATABASE, ORBIT_HOME and ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET"
        );
        return ExitCode::FAILURE;
    };
    let database = main.clone();
    let encryption_env = laravel::config::Env::from_iter(
        ["APP_KEY", "APP_CIPHER", "APP_PREVIOUS_KEYS"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    let app = laravel::Application::configure()
        .replace_env(encryption_env)
        .with_config(move |config, _| {
            let options = SqliteConnectOptions::new()
                .filename(database)
                .create_if_missing(false);
            config.database.default = "gateway".into();
            config
                .database
                .add_connection("gateway", DatabaseConnection::sqlite(options));
        })
        .try_create()
        .map_err(io::Error::other);
    cluster_router_unset::serve(app, &socket, &main, lock_root)
}

fn bind_private(
    path: &std::path::Path,
) -> std::io::Result<(tokio::net::UnixListener, std::fs::File)> {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    let dir = path.parent().ok_or_else(writable_gateway::unqualified)?;
    let dir_metadata = dir.symlink_metadata()?;
    if !dir_metadata.is_dir()
        || dir_metadata.uid() != unix_descriptor::owner()
        || dir_metadata.mode() & 0o777 != 0o700
        || dir.canonicalize()? != dir
    {
        return Err(writable_gateway::unqualified());
    }
    let guard = File::open(dir)?;
    guard.try_lock().map_err(std::io::Error::other)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == dir_metadata.uid() => {
            match std::os::unix::net::UnixStream::connect(path) {
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(path)?;
                }
                Ok(_) => return Err(std::io::Error::from(std::io::ErrorKind::AddrInUse)),
                Err(error) => return Err(error),
            }
        }
        Ok(_) => return Err(writable_gateway::unqualified()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}
