use std::net::SocketAddr;

use axum::Router;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

struct TlsListener(TcpListener, TlsAcceptor);

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, address) = self.0.accept().await.unwrap();
            if let Ok(stream) = self.1.accept(stream).await {
                return (stream, address);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

pub(crate) fn serve_https(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    router: Router,
) -> JoinHandle<()> {
    serve_https_with_certificate_pending(listener, acceptor, router, false)
}

pub(crate) fn serve_https_with_certificate_pending(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    router: Router,
    certificate_pending: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if certificate_pending {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut record = [0; 5];
            stream.read_exact(&mut record).await.unwrap();
            let mut hello = vec![0; usize::from(u16::from_be_bytes([record[3], record[4]]))];
            stream.read_exact(&mut hello).await.unwrap();
            // TLS alert record: fatal internal_error (80), as Caddy sends before issuance.
            stream.write_all(&[21, 3, 3, 0, 2, 2, 80]).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        axum::serve(TlsListener(listener, acceptor), router)
            .await
            .unwrap()
    })
}
