use std::{io, net::SocketAddr, num::NonZeroUsize, sync::Arc};

use async_trait::async_trait;
use metrics::counter;
use mptcp::{listen::MptcpListener, stream::MptcpStream};
use serde::Deserialize;
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::ToSocketAddrs,
};
use tracing::instrument;

pub const MPTCP_PROTOCOL: &str = "mptcp";
pub const MPTCP_BLOCK_NAME: &str = MPTCP_PROTOCOL;

use common::{
    error::AnyResult,
    loading,
    proxy_runtime::{
        conn_handler::{
            ListenerBindError,
            stream::{
                StreamProxyConnHandler, StreamProxyConnHandlerBuilder, StreamProxyServerBuildError,
            },
        },
        connect::stream::StreamConnect,
        context::{Runtime, StreamRuntime},
    },
    session::{SessionSpawner, log_rejection},
    stream_runtime::{HasIoAddr, IoConnection, OwnedIoStream, StreamServerHandleConn},
};

const STREAMS: usize = 4;

#[derive(Debug)]
pub struct MptcpServer<ConnHandler> {
    listener: MptcpListener,
    conn_handler: ConnHandler,
    session_spawner: SessionSpawner,
}
impl<ConnHandler> MptcpServer<ConnHandler> {
    pub fn new(
        listener: MptcpListener,
        conn_handler: ConnHandler,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self {
            listener,
            conn_handler,
            session_spawner,
        }
    }

    pub fn listener(&self) -> &MptcpListener {
        &self.listener
    }
}
impl<ConnHandler> loading::Serve for MptcpServer<ConnHandler>
where
    ConnHandler: StreamServerHandleConn + Send + Sync + 'static,
{
    type ConnHandler = ConnHandler;

    async fn serve(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<ConnHandler>,
    ) -> AnyResult {
        self.serve_(set_conn_handler_rx).await.map_err(|e| e.into())
    }
}
impl<ConnHandler> MptcpServer<ConnHandler>
where
    ConnHandler: StreamServerHandleConn + Send + Sync + 'static,
{
    #[instrument(skip_all)]
    async fn serve_(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<ConnHandler>,
    ) -> Result<(), ServeLoopError> {
        let addr = self
            .listener
            .local_addrs()
            .next()
            .unwrap()
            .map_err(ServeLoopError::LocalAddr)?;
        let listener = Arc::new(tokio::sync::Mutex::new(self.listener));
        let accept_listener = Arc::clone(&listener);
        let session_spawner = self.session_spawner.clone();
        let mut state = ();
        common::lifecycle::serve_loop::serve_loop(
            addr,
            Arc::new(self.conn_handler),
            set_conn_handler_rx,
            |_| {},
            || {
                let accept_listener = Arc::clone(&accept_listener);
                async move { accept_listener.lock().await.accept().await }
            },
            |_, stream: MptcpStream, conn_handler: Arc<ConnHandler>| {
                let session_spawner = session_spawner.clone();
                Box::pin(async move {
                    if let Err(error) = session_spawner
                        .spawn(async move {
                            conn_handler
                                .handle_stream(AddressedMptcpStream(stream))
                                .await;
                            Ok(())
                        })
                        .await
                    {
                        log_rejection(MPTCP_PROTOCOL, error);
                    }
                })
            },
            &mut state,
            |_| Box::pin(std::future::pending::<()>()),
            common::lifecycle::serve_loop::ServeLoopConfig {
                label: MPTCP_PROTOCOL,
                counter_name: Some("stream.mptcp.accepts"),
                counts_dispatch_errors: false,
            },
        )
        .await
    }
}
pub use common::lifecycle::serve_loop::ServeLoopError;

#[derive(Debug, Clone, Copy)]
pub struct MptcpConnector;
#[async_trait]
impl StreamConnect for MptcpConnector {
    async fn connect(
        &self,
        addr: SocketAddr,
        _obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation,
    ) -> io::Result<Box<dyn IoConnection>> {
        let addrs = std::iter::repeat_n((), STREAMS).map(|()| addr);
        let stream = MptcpStream::connect(addrs).await?;
        counter!("stream.mptcp.connects").increment(1);
        Ok(Box::new(AddressedMptcpStream(stream)))
    }
}

#[derive(Debug)]
pub struct AddressedMptcpStream(pub MptcpStream);
impl AsyncWrite for AddressedMptcpStream {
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
impl AsyncRead for AddressedMptcpStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl IoConnection for AddressedMptcpStream {}
impl OwnedIoStream for AddressedMptcpStream {}
impl HasIoAddr for AddressedMptcpStream {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.0.peer_addr().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "MptcpStream may not have a unified peer address",
            )
        })
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "MptcpStream may not have a unified local address",
            )
        })
    }
}

const MAX_SESSION_STREAMS: usize = 4;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MptcpListenerProtocolConfig {
    #[serde(deserialize_with = "crate::route::deserialize_plain_listen_addr")]
    pub listen_addr: Arc<str>,
    pub header_key: tokio_chacha20::config::ConfigBuilder,
    pub payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MptcpProxyServerConfig {
    #[serde(default)]
    pub allow_loopback: bool,
    #[serde(default)]
    pub speed_limit: Option<f64>,
    pub mptcp: MptcpListenerProtocolConfig,
}
impl MptcpProxyServerConfig {
    pub fn into_builder(self, stream_context: StreamRuntime) -> MptcpProxyServerBuilder {
        let listen_addr = Arc::clone(&self.mptcp.listen_addr);
        let inner = StreamProxyConnHandlerBuilder::from_parts(
            self.mptcp.header_key,
            self.mptcp.payload_key,
            self.allow_loopback,
            self.speed_limit,
            stream_context,
            listen_addr.clone(),
        );
        MptcpProxyServerBuilder {
            listen_addr: listen_addr.clone(),
            inner,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MptcpProxyServerBuilder {
    pub listen_addr: Arc<str>,
    pub inner: StreamProxyConnHandlerBuilder,
}
impl loading::Build for MptcpProxyServerBuilder {
    type ConnHandler = StreamProxyConnHandler;
    type Server = MptcpServer<Self::ConnHandler>;
    type Err = MptcpProxyServerBuildError;

    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_addr = self.listen_addr.clone();
        let session_spawner = self.inner.stream_context.session_spawner.clone();
        let stream_proxy = self.build_conn_handler()?;
        build_mptcp_proxy_server(listen_addr.as_ref(), stream_proxy, session_spawner)
            .await
            .map_err(|e| e.into())
    }

    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        self.inner.build().map_err(|e| e.into())
    }
}
#[derive(Debug, Error)]
pub enum MptcpProxyServerBuildError {
    #[error("{0}")]
    Hook(#[from] StreamProxyServerBuildError),
    #[error("{0}")]
    Server(#[from] ListenerBindError),
}
pub async fn build_mptcp_proxy_server(
    listen_addr: impl ToSocketAddrs,
    stream_proxy: StreamProxyConnHandler,
    session_spawner: SessionSpawner,
) -> Result<MptcpServer<StreamProxyConnHandler>, ListenerBindError> {
    let listener = MptcpListener::bind(
        [listen_addr].iter(),
        NonZeroUsize::new(MAX_SESSION_STREAMS).unwrap(),
    )
    .await
    .map_err(ListenerBindError)?;
    let server = MptcpServer::new(listener, stream_proxy, session_spawner);
    Ok(server)
}

impl loading::ReloadIdentity for MptcpProxyServerBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.listen_addr.clone()
    }
}

pub struct MptcpHopSpec;
impl crate::route::HopProtocolSpec for MptcpHopSpec {
    fn block_name(&self) -> &'static str {
        MPTCP_BLOCK_NAME
    }
    fn parse(
        &self,
        block: serde_json::Value,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        let seed: crate::route::PlainHopSeed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = crate::route::parse_plain_address(MPTCP_PROTOCOL, &seed.address)?;
        Ok(crate::route::ParsedHop {
            address,
            auth,
            stream_obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation::default(
            ),
        })
    }
}

pub fn hop_config(
    name: Option<std::sync::Arc<str>>,
    address: common::proxy_runtime::addr::RouteAddr,
    header_crypto: tokio_chacha20::config::Config,
    payload_crypto: Option<tokio_chacha20::config::Config>,
) -> Result<crate::route::HopConfig, crate::route::HopConfigBuildError> {
    let auth = crate::route::HopAuthConfig {
        header_crypto,
        payload_crypto,
    };
    Ok(crate::route::HopConfig::from_parts(
        name,
        address,
        auth,
        common::proxy_runtime::connect::stream::StreamObfuscation::default(),
    ))
}

pub fn build_connector(
    _config: common::connect::ConnectorBindReader,
    _reset: common::connect::ConnectorResetSignal,
    _cc_link: Option<rtp::cc::CcSignalHub>,
    _drivers: &mut tokio::task::JoinSet<common::error::AnyResult>,
) -> (
    Arc<dyn common::proxy_runtime::connect::stream::StreamConnect>,
    Option<Arc<dyn common::proxy_runtime::connect::udp::UdpMuxDialer>>,
) {
    (Arc::new(MptcpConnector), None)
}

pub const STREAM_SPEC: crate::stream_proto::protos::StreamProtocolSpec =
    crate::stream_proto::protos::StreamProtocolSpec {
        name: MPTCP_PROTOCOL,
        build: build_connector,
    };

impl crate::proxy_server::ProxyServerConfigKind for MptcpProxyServerConfig {
    type ConnHandler = StreamProxyConnHandler;
    type Server = MptcpServer<StreamProxyConnHandler>;
    type Builder = MptcpProxyServerBuilder;
    fn into_builder(
        self,
        context: &Runtime,
        _cc_link: Option<rtp::cc::CcSignalHub>,
    ) -> Self::Builder {
        MptcpProxyServerConfig::into_builder(self, context.stream.clone())
    }
}
