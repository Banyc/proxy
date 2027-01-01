use std::{io, net::SocketAddr, sync::Arc};

use common::{addr::InternetAddr, error::AnyResult, loading, proxy_runtime::addr::RouteAddr};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
};

pub const TCP_PROTOCOL: &str = "tcp";
pub const TCP_BLOCK_NAME: &str = TCP_PROTOCOL;

pub fn route_addr(address: InternetAddr) -> RouteAddr {
    RouteAddr::from_parts(TCP_PROTOCOL, address)
}

#[derive(Debug)]
pub struct AddressedTcpStream(pub tokio::net::TcpStream);
impl AsyncWrite for AddressedTcpStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
impl AsyncRead for AddressedTcpStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl common::stream_runtime::IoConnection for AddressedTcpStream {}
impl common::stream_runtime::OwnedIoStream for AddressedTcpStream {}
impl common::stream_runtime::HasIoAddr for AddressedTcpStream {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.0.peer_addr()
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

#[derive(Debug)]
pub struct TcpServer<ConnHandler> {
    listener: TcpListener,
    conn_handler: ConnHandler,
    session_spawner: common::session::SessionSpawner,
}
impl<ConnHandler> TcpServer<ConnHandler> {
    pub fn new(
        listener: TcpListener,
        conn_handler: ConnHandler,
        session_spawner: common::session::SessionSpawner,
    ) -> Self {
        Self {
            listener,
            conn_handler,
            session_spawner,
        }
    }
    pub fn listener(&self) -> &TcpListener {
        &self.listener
    }
}
impl<ConnHandler> loading::Serve for TcpServer<ConnHandler>
where
    ConnHandler: common::stream_runtime::StreamServerHandleConn + Send + Sync + 'static,
{
    type ConnHandler = ConnHandler;
    async fn serve(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<Self::ConnHandler>,
    ) -> AnyResult {
        self.serve_(set_conn_handler_rx).await.map_err(|e| e.into())
    }
}
impl<ConnHandler> TcpServer<ConnHandler>
where
    ConnHandler: common::stream_runtime::StreamServerHandleConn + Send + Sync + 'static,
{
    #[tracing::instrument(skip_all)]
    async fn serve_(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<ConnHandler>,
    ) -> Result<(), ServeLoopError> {
        let addr = self
            .listener
            .local_addr()
            .map_err(ServeLoopError::LocalAddr)?;
        let listener = &self.listener;
        let session_spawner = self.session_spawner.clone();
        let mut loop_state = ();
        common::lifecycle::serve_loop::serve_loop(
            addr,
            Arc::new(self.conn_handler),
            set_conn_handler_rx,
            |_| {},
            || listener.accept(),
            |_,
             (stream, _): (tokio::net::TcpStream, SocketAddr),
             conn_handler: Arc<ConnHandler>| {
                let session_spawner = session_spawner.clone();
                Box::pin(async move {
                    if let Err(error) = session_spawner
                        .spawn(async move {
                            conn_handler.handle_stream(AddressedTcpStream(stream)).await;
                            Ok(())
                        })
                        .await
                    {
                        common::session::log_rejection(TCP_PROTOCOL, error);
                    }
                })
            },
            &mut loop_state,
            |_| Box::pin(std::future::pending::<()>()),
            common::lifecycle::serve_loop::ServeLoopConfig {
                label: TCP_PROTOCOL,
                counter_name: Some("stream.tcp.accepts"),
                counts_dispatch_errors: false,
            },
        )
        .await
    }
}
pub use common::lifecycle::serve_loop::ServeLoopError;
