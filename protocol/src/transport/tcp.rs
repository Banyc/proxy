use std::{io, net::SocketAddr, sync::Arc, time::Instant};

use async_trait::async_trait;
use common::{
    addr::InternetAddr,
    error::AnyResult,
    loading,
    proxy_runtime::{addr::RouteAddr, connect::stream::StreamObfuscation, context::Runtime},
};
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    task::JoinSet,
};
use tokio_chacha20::config::ConfigBuilder;
use tracing::warn;

use crate::reverse_tunnel::{
    BuildError, REVERSE_TUNNEL_TCP_BLOCK, REVERSE_TUNNEL_TCP_PROTOCOL,
    ReverseTunnelResponderHandler,
    transport::{
        ReverseTunnelInitiatorContext, ReverseTunnelInitiatorSession,
        ReverseTunnelInitiatorTransport, ReverseTunnelResponderServerImpl,
        ReverseTunnelResponderTransport, ReverseTunnelSessionDriver, ReverseTunnelStreamAccepter,
        ReverseTunnelStreamOpener, ReverseTunnelTransportSpec,
    },
    wire::{ReverseTunnelSessionError, send_registration},
};
use crate::stream_proto::streams::mux::{SocketAddrPair, client_mux_config, server_mux_config};

pub const TCP_PROTOCOL: &str = "tcp";
pub const TCP_BLOCK_NAME: &str = TCP_PROTOCOL;
pub const TCP_RESPONDER_LOADER_KIND: &str = "tcp_responder";

pub fn route_addr(address: InternetAddr) -> RouteAddr {
    RouteAddr::from_parts(TCP_PROTOCOL, address)
}

#[derive(Debug)]
pub struct ReverseTunnelTcpSpec;
impl ReverseTunnelTransportSpec for ReverseTunnelTcpSpec {
    fn physical_protocol(&self) -> &'static str {
        TCP_PROTOCOL
    }
    fn block_name(&self) -> &'static str {
        TCP_BLOCK_NAME
    }
    fn responder_loader_kind(&self) -> &'static str {
        TCP_RESPONDER_LOADER_KIND
    }
    fn parse_initiator(
        &self,
        block: serde_json::Value,
    ) -> Result<Box<dyn ReverseTunnelInitiatorTransport>, BuildError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Seed {
            responder_addr: String,
            header_key: ConfigBuilder,
            payload_key: Option<ConfigBuilder>,
            #[serde(default)]
            zero_nonce_prefix: bool,
        }
        let seed: Seed =
            serde_json::from_value(block).map_err(|error| BuildError::Config(error.to_string()))?;
        if seed.zero_nonce_prefix {
            return Err(BuildError::Config(
                "reverse tunnel tcp does not accept `zero_nonce_prefix`".into(),
            ));
        }
        let responder_addr = parse_tcp_route(&seed.responder_addr)?;
        Ok(Box::new(TcpReverseTunnelInitiatorTransport::new(
            responder_addr,
            seed.header_key,
            seed.payload_key,
        )))
    }
    fn parse_responder(
        &self,
        block: serde_json::Value,
    ) -> Result<Box<dyn ReverseTunnelResponderTransport>, BuildError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Seed {
            listen_addr: String,
            header_key: ConfigBuilder,
            #[serde(default)]
            zero_nonce_prefix: bool,
        }
        let seed: Seed =
            serde_json::from_value(block).map_err(|error| BuildError::Config(error.to_string()))?;
        if seed.zero_nonce_prefix {
            return Err(BuildError::Config(
                "reverse tunnel tcp responder does not accept `zero_nonce_prefix`".into(),
            ));
        }
        let listen_addr = parse_tcp_route(&seed.listen_addr)?;
        Ok(Box::new(TcpReverseTunnelResponderTransport::new(
            listen_addr,
            seed.header_key,
        )))
    }
}

fn parse_tcp_route(host_part: &str) -> Result<RouteAddr, BuildError> {
    format!("{TCP_PROTOCOL}://{host_part}")
        .parse::<RouteAddr>()
        .map_err(|_| {
            BuildError::Config(format!("invalid tcp reverse tunnel address `{host_part}`"))
        })
}

#[derive(Debug)]
pub struct TcpReverseTunnelInitiatorTransport {
    responder_addr: RouteAddr,
    header_key: ConfigBuilder,
    payload_key: Option<ConfigBuilder>,
}
impl TcpReverseTunnelInitiatorTransport {
    pub fn new(
        responder_addr: RouteAddr,
        header_key: ConfigBuilder,
        payload_key: Option<ConfigBuilder>,
    ) -> Self {
        Self {
            responder_addr,
            header_key,
            payload_key,
        }
    }
}
#[async_trait]
impl ReverseTunnelInitiatorTransport for TcpReverseTunnelInitiatorTransport {
    fn virtual_protocol(&self) -> &'static str {
        REVERSE_TUNNEL_TCP_PROTOCOL
    }
    fn physical_protocol(&self) -> &'static str {
        TCP_PROTOCOL
    }
    fn responder_addr(&self) -> &RouteAddr {
        &self.responder_addr
    }
    fn header_key(&self) -> &ConfigBuilder {
        &self.header_key
    }
    fn payload_key(&self) -> Option<&ConfigBuilder> {
        self.payload_key.as_ref()
    }
    async fn connect(
        &self,
        ctx: ReverseTunnelInitiatorContext,
    ) -> Result<ReverseTunnelInitiatorSession, ReverseTunnelSessionError> {
        let sock_addrs = ctx.responder_addr.address().to_socket_addrs().await?;
        let (mut stream, addr) = ctx
            .stream_runtime
            .connector_table
            .timed_connect_any(
                TCP_PROTOCOL,
                sock_addrs.iter().copied(),
                StreamObfuscation::default(),
                common::STREAM_IO_TIMEOUT,
            )
            .await?;
        send_registration(
            &mut stream,
            &ctx.name,
            &ctx.registration_crypto,
            &ctx.stream_runtime.replay_validator,
        )
        .await?;
        let pair = SocketAddrPair {
            local_addr: stream.local_addr()?,
            peer_addr: addr,
        };
        let (reader, writer) = tokio::io::split(stream);
        let mut supervisor = JoinSet::new();
        let (_opener, accepter) =
            mux::spawn_mux_no_reconnection(reader, writer, client_mux_config(), &mut supervisor);
        Ok(ReverseTunnelInitiatorSession {
            accepter: Box::new(MuxStreamAccepter { inner: accepter }),
            driver: Box::new(MuxSupervisorDriver { supervisor }),
            addr: pair,
        })
    }
}

struct MuxStreamAccepter {
    inner: mux::StreamAccepter,
}
#[async_trait]
impl ReverseTunnelStreamAccepter for MuxStreamAccepter {
    async fn accept(
        &mut self,
    ) -> Result<(mux::StreamReader, mux::StreamWriter), ReverseTunnelSessionError> {
        self.inner
            .accept()
            .await
            .map_err(|_| ReverseTunnelSessionError::Closed)
    }
}

struct MuxSupervisorDriver {
    supervisor: JoinSet<mux::MuxError>,
}
#[async_trait]
impl ReverseTunnelSessionDriver for MuxSupervisorDriver {
    async fn wait(&mut self) -> ReverseTunnelSessionError {
        let error = crate::reverse_tunnel::wire::mux_result(self.supervisor.join_next().await);
        ReverseTunnelSessionError::Mux(format!("{error:?}"))
    }
}

#[derive(Debug)]
pub struct TcpReverseTunnelResponderTransport {
    listen_addr: RouteAddr,
    header_key: ConfigBuilder,
}
impl TcpReverseTunnelResponderTransport {
    pub fn new(listen_addr: RouteAddr, header_key: ConfigBuilder) -> Self {
        Self {
            listen_addr,
            header_key,
        }
    }
}
#[async_trait]
impl ReverseTunnelResponderTransport for TcpReverseTunnelResponderTransport {
    fn virtual_protocol(&self) -> &'static str {
        REVERSE_TUNNEL_TCP_PROTOCOL
    }
    fn physical_protocol(&self) -> &'static str {
        TCP_PROTOCOL
    }
    fn loader_kind(&self) -> &'static str {
        TCP_RESPONDER_LOADER_KIND
    }
    fn listen_addr(&self) -> &RouteAddr {
        &self.listen_addr
    }
    fn header_key(&self) -> &ConfigBuilder {
        &self.header_key
    }
    fn responder_identity(&self) -> Arc<str> {
        Arc::from(self.listen_addr.to_string())
    }
    async fn build_server(
        &self,
        runtime: Runtime,
    ) -> Result<Box<dyn ReverseTunnelResponderServerImpl>, BuildError> {
        let handler = crate::reverse_tunnel::responder_handler(self.header_key.clone(), runtime)?;
        let listener = TcpListener::bind(self.listen_addr.address().to_string()).await?;
        Ok(Box::new(TcpReverseTunnelResponderServer::new(
            listener, handler,
        )))
    }
}

pub struct TcpReverseTunnelResponderServer {
    listener: TcpListener,
    handler: ReverseTunnelResponderHandler,
}
impl TcpReverseTunnelResponderServer {
    pub fn new(listener: TcpListener, handler: ReverseTunnelResponderHandler) -> Self {
        Self { listener, handler }
    }
}
impl loading::Serve for TcpReverseTunnelResponderServer {
    type ConnHandler = ReverseTunnelResponderHandler;
    async fn serve(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<Self::ConnHandler>,
    ) -> AnyResult {
        ReverseTunnelResponderServerImpl::serve(Box::new(self), set_conn_handler_rx).await
    }
}
#[async_trait]
impl ReverseTunnelResponderServerImpl for TcpReverseTunnelResponderServer {
    async fn serve(
        self: Box<Self>,
        replacement_rx: loading::ReplaceConnHandlerRx<ReverseTunnelResponderHandler>,
    ) -> AnyResult {
        let addr = self.listener.local_addr()?;
        let listener = self.listener;
        let mut state = ();
        common::lifecycle::serve_loop::serve_loop(
            addr,
            Arc::new(self.handler),
            replacement_rx,
            |_| {},
            || listener.accept(),
            |_state, (stream, _), handler| {
                Box::pin(async move {
                    let spawner = handler.stream_runtime.session_spawner.clone();
                    let _ = spawner
                        .spawn(async move {
                            if let Err(error) = handle_tcp_session(handler, stream).await {
                                warn!(?error, "TCP reverse tunnel session failed");
                            }
                            Ok(())
                        })
                        .await;
                })
            },
            &mut state,
            |_| Box::pin(std::future::pending()),
            common::lifecycle::serve_loop::ServeLoopConfig {
                label: REVERSE_TUNNEL_TCP_BLOCK,
                counter_name: Some("revtun.tcp.accepted"),
                counts_dispatch_errors: false,
            },
        )
        .await?;
        Ok(())
    }
}

async fn handle_tcp_session(
    handler: Arc<ReverseTunnelResponderHandler>,
    stream: tokio::net::TcpStream,
) -> Result<(), ReverseTunnelSessionError> {
    use common::stream_runtime::HasIoAddr;
    let mut wrapped = AddressedTcpStream(stream);
    let name = handler.register(&mut wrapped).await?;
    let addr = SocketAddrPair {
        local_addr: wrapped.local_addr()?,
        peer_addr: wrapped.peer_addr()?,
    };
    let (reader, writer) = tokio::io::split(wrapped);
    let mut supervisor = JoinSet::new();
    let (opener, _accepter) =
        mux::spawn_mux_no_reconnection(reader, writer, server_mux_config(), &mut supervisor);
    let opener: Arc<dyn ReverseTunnelStreamOpener> = Arc::new(TcpMuxOpener { inner: opener });
    let _guard = handler.register_session(
        REVERSE_TUNNEL_TCP_PROTOCOL,
        name,
        opener,
        addr,
        Instant::now(),
    );
    let error = crate::reverse_tunnel::wire::mux_result(supervisor.join_next().await);
    Err(ReverseTunnelSessionError::Mux(format!("{error:?}")))
}

#[derive(Debug)]
struct TcpMuxOpener {
    inner: mux::StreamOpener,
}
#[async_trait]
impl ReverseTunnelStreamOpener for TcpMuxOpener {
    async fn open(&self) -> io::Result<(mux::StreamReader, mux::StreamWriter)> {
        self.inner
            .open()
            .await
            .map_err(|error| io::Error::other(format!("{error:?}")))
    }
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
