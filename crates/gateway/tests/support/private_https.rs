use std::net::SocketAddr;

use axum::Router;
use tokio::{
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
    tokio::spawn(async move {
        axum::serve(TlsListener(listener, acceptor), router)
            .await
            .unwrap()
    })
}
