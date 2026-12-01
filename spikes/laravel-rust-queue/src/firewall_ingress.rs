//! Private PHP-to-Rust transport. TCP requests always retain their actual socket peer.
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::ExitCode;

use laravel::Application;
use laravel::axum::{
    self,
    extract::{ConnectInfo, Request},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};

pub fn serve(app: io::Result<Application>, path: &Path) -> ExitCode {
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .and_then(|rt| {
            rt.block_on(async {
                let app = app?;
                let dir = path
                    .parent()
                    .ok_or_else(|| io::Error::other("missing socket directory"))?;
                if std::fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
                    return Err(io::Error::other(
                        "firewall socket needs a private directory",
                    ));
                }
                app.boot().await.map_err(io::Error::other)?;
                let listener = tokio::net::UnixListener::bind(path)?;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                let router = app.into_router().layer(middleware::from_fn(original_peer));
                axum::serve(listener, router).await
            })
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("firewall ingress: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn original_peer(mut request: Request, next: Next) -> Result<Response, StatusCode> {
    let ip: IpAddr = request
        .headers_mut()
        .remove("x-orbit-ingress-peer")
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(ip, 0)));
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        "x-orbit-spike-handler",
        "rust".parse().expect("static header"),
    );
    Ok(response)
}
