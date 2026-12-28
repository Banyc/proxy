use std::{io, net::SocketAddr, pin::Pin, sync::Arc};

use async_trait::async_trait;
use metrics::counter;
use serde::Deserialize;
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{ToSocketAddrs, UdpSocket},
};
use tokio_kcp::{KcpConfig, KcpListener, KcpNoDelayConfig, KcpStream};
use tracing::instrument;

pub const KCP_PROTOCOL: &str = "kcp";
pub const KCP_BLOCK_NAME: &str = KCP_PROTOCOL;

use common::{
    addr::dialable_addr,
    connect::ConnectorBindReader,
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

#[derive(Debug)]
pub struct KcpServer<ConnHandler> {
    listener: KcpListener,
    conn_handler: ConnHandler,
    session_spawner: SessionSpawner,
}
impl<ConnHandler> KcpServer<ConnHandler> {
    pub fn new(
        listener: KcpListener,
        conn_handler: ConnHandler,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self {
            listener,
            conn_handler,
            session_spawner,
        }
    }

    pub fn listener(&self) -> &KcpListener {
        &self.listener
    }
}
impl<ConnHandler> loading::Serve for KcpServer<ConnHandler>
where
    ConnHandler: StreamServerHandleConn + Send + Sync + 'static,
{
    type ConnHandler = ConnHandler;

    async fn serve(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<Self::ConnHandler>,
    ) -> AnyResult {
        self.serve_(set_conn_handler_rx).await.map_err(|e| e.into())
    }
}
impl<ConnHandler> KcpServer<ConnHandler>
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
            .local_addr()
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
                async move {
                    accept_listener
                        .lock()
                        .await
                        .accept()
                        .await
                        .map_err(Into::into)
                }
            },
            |_, (stream, peer_addr): (KcpStream, SocketAddr), conn_handler: Arc<ConnHandler>| {
                let stream = AddressedKcpStream {
                    stream,
                    local_addr: addr,
                    peer_addr,
                };
                let session_spawner = session_spawner.clone();
                Box::pin(async move {
                    if let Err(error) = session_spawner
                        .spawn(async move {
                            conn_handler.handle_stream(stream).await;
                            Ok(())
                        })
                        .await
                    {
                        log_rejection(KCP_PROTOCOL, error);
                    }
                })
            },
            &mut state,
            |_| Box::pin(std::future::pending::<()>()),
            common::lifecycle::serve_loop::ServeLoopConfig {
                label: KCP_PROTOCOL,
                counter_name: Some("stream.kcp.accepts"),
                counts_dispatch_errors: false,
            },
        )
        .await
    }
}
pub use common::lifecycle::serve_loop::ServeLoopError;

#[derive(Debug, Clone)]
pub struct KcpConnector {
    config: ConnectorBindReader,
}
impl KcpConnector {
    pub fn new(config: ConnectorBindReader) -> Self {
        Self { config }
    }
}
#[async_trait]
impl StreamConnect for KcpConnector {
    async fn connect(
        &self,
        addr: SocketAddr,
        _obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation,
    ) -> io::Result<Box<dyn IoConnection>> {
        let bind = self.config.bind_addr_for(addr);
        let socket = UdpSocket::bind(bind).await?;
        let local_addr = socket.local_addr()?;
        let config = fast_kcp_config();
        let stream = KcpStream::connect_with_socket(&config, socket, dialable_addr(addr)).await?;
        let stream = AddressedKcpStream {
            stream,
            local_addr,
            peer_addr: addr,
        };
        counter!("stream.kcp.connects").increment(1);
        Ok(Box::new(stream))
    }
}

pub fn fast_kcp_config() -> KcpConfig {
    KcpConfig {
        /* cSpell:disable */
        nodelay: KcpNoDelayConfig::fastest(),
        ..Default::default()
    }
}

#[derive(Debug)]
pub struct AddressedKcpStream {
    stream: KcpStream,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
}
impl IoConnection for AddressedKcpStream {}
impl OwnedIoStream for AddressedKcpStream {}
impl HasIoAddr for AddressedKcpStream {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.peer_addr)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
}
impl AsyncRead for AddressedKcpStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}
impl AsyncWrite for AddressedKcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, io::Error>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KcpListenerProtocolConfig {
    #[serde(deserialize_with = "crate::route::deserialize_plain_listen_addr")]
    pub listen_addr: Arc<str>,
    pub header_key: tokio_chacha20::config::ConfigBuilder,
    pub payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KcpProxyServerConfig {
    #[serde(default)]
    pub allow_loopback: bool,
    #[serde(default)]
    pub speed_limit: Option<f64>,
    pub kcp: KcpListenerProtocolConfig,
}
impl KcpProxyServerConfig {
    pub fn into_builder(self, stream_context: StreamRuntime) -> KcpProxyServerBuilder {
        let listen_addr = Arc::clone(&self.kcp.listen_addr);
        let inner = StreamProxyConnHandlerBuilder::from_parts(
            self.kcp.header_key,
            self.kcp.payload_key,
            self.allow_loopback,
            self.speed_limit,
            stream_context,
            listen_addr.clone(),
        );
        KcpProxyServerBuilder {
            listen_addr: listen_addr.clone(),
            inner,
        }
    }
}

#[derive(Debug, Clone)]
pub struct KcpProxyServerBuilder {
    pub listen_addr: Arc<str>,
    pub inner: StreamProxyConnHandlerBuilder,
}
impl loading::Build for KcpProxyServerBuilder {
    type ConnHandler = StreamProxyConnHandler;
    type Server = KcpServer<Self::ConnHandler>;
    type Err = KcpProxyServerBuildError;

    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_addr = self.listen_addr.clone();
        let session_spawner = self.inner.stream_context.session_spawner.clone();
        let stream_proxy = self.build_conn_handler()?;
        build_kcp_proxy_server(listen_addr.as_ref(), stream_proxy, session_spawner)
            .await
            .map_err(|e| e.into())
    }

    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        self.inner.build().map_err(|e| e.into())
    }
}
#[derive(Debug, Error)]
pub enum KcpProxyServerBuildError {
    #[error("{0}")]
    Hook(#[from] StreamProxyServerBuildError),
    #[error("{0}")]
    Server(#[from] ListenerBindError),
}
pub async fn build_kcp_proxy_server(
    listen_addr: impl ToSocketAddrs,
    stream_proxy: StreamProxyConnHandler,
    session_spawner: SessionSpawner,
) -> Result<KcpServer<StreamProxyConnHandler>, ListenerBindError> {
    let config = fast_kcp_config();
    let listener = KcpListener::bind(config, listen_addr)
        .await
        .map_err(|e| ListenerBindError(e.into()))?;
    let server = KcpServer::new(listener, stream_proxy, session_spawner);
    Ok(server)
}
impl loading::ReloadIdentity for KcpProxyServerBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.listen_addr.clone()
    }
}

pub struct KcpHopSpec;
impl crate::route::HopProtocolSpec for KcpHopSpec {
    fn block_name(&self) -> &'static str {
        KCP_BLOCK_NAME
    }
    fn parse(
        &self,
        block: serde_json::Value,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        let seed: crate::route::PlainHopSeed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = crate::route::parse_plain_address(KCP_PROTOCOL, &seed.address)?;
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
    config: common::connect::ConnectorBindReader,
    _reset: common::connect::ConnectorResetSignal,
    _cc_link: Option<rtp::cc::CcSignalHub>,
    _drivers: &mut tokio::task::JoinSet<common::error::AnyResult>,
) -> (
    Arc<dyn common::proxy_runtime::connect::stream::StreamConnect>,
    Option<Arc<dyn common::proxy_runtime::connect::udp::UdpMuxDialer>>,
) {
    (Arc::new(KcpConnector::new(config)), None)
}

pub const STREAM_SPEC: crate::stream_proto::protos::StreamProtocolSpec =
    crate::stream_proto::protos::StreamProtocolSpec {
        name: KCP_PROTOCOL,
        build: build_connector,
    };
impl crate::proxy_server::ProxyServerConfigKind for KcpProxyServerConfig {
    type ConnHandler = StreamProxyConnHandler;
    type Server = KcpServer<StreamProxyConnHandler>;
    type Builder = KcpProxyServerBuilder;
    fn into_builder(
        self,
        context: &Runtime,
        _cc_link: Option<rtp::cc::CcSignalHub>,
    ) -> Self::Builder {
        KcpProxyServerConfig::into_builder(self, context.stream.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::addr::DualStackBind;
    use common::connect::ConnectorConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn a_connected_stream_reports_the_address_the_kernel_assigned() {
        let listener = KcpListener::bind(fast_kcp_config(), "127.0.0.1:0")
            .await
            .unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let mut accept_tasks = tokio::task::JoinSet::new();
        accept_tasks.spawn(async move {
            let mut listener = listener;
            let _ = listener.accept().await;
        });
        let connector = KcpConnector::new(
            common::connect::connector_config_cell(ConnectorConfig {
                bind: DualStackBind { v4: None, v6: None },
            })
            .0,
        );
        let stream = connector
            .connect(
                listen_addr,
                common::proxy_runtime::connect::stream::StreamObfuscation::default(),
            )
            .await
            .unwrap();
        let local_addr = stream.local_addr().unwrap();
        assert_ne!(local_addr.port(), 0, "{local_addr}");
        drop(accept_tasks);
    }

    /// A listener bound to `0.0.0.0` reports `0.0.0.0:<port>` as its
    /// address. Dialing that verbatim names no host and fails (macOS
    /// refuses UDP to `0.0.0.0` with `EHOSTUNREACH`), so the connector must
    /// canonicalize an unspecified dial address to the matching loopback
    /// address, exactly as the RTP transport does.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unspecified_dial_address_reaches_the_bound_listener() {
        let listener = KcpListener::bind(fast_kcp_config(), "0.0.0.0:0")
            .await
            .unwrap();
        let listen_addr = listener.local_addr().unwrap();
        assert!(listen_addr.ip().is_unspecified(), "{listen_addr}");
        let mut accept_tasks = tokio::task::JoinSet::new();
        accept_tasks.spawn(async move {
            let mut listener = listener;
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            stream.write_all(b"pong").await.unwrap();
            stream.flush().await.unwrap();
        });
        let connector = KcpConnector::new(
            common::connect::connector_config_cell(ConnectorConfig {
                bind: DualStackBind { v4: None, v6: None },
            })
            .0,
        );
        // Dial the exact address the listener reported (unspecified).
        let mut stream = connector
            .connect(
                listen_addr,
                common::proxy_runtime::connect::stream::StreamObfuscation::default(),
            )
            .await
            .unwrap();
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_exact(&mut buf),
        )
        .await
        .expect("dialing the listener's unspecified address must reach it")
        .unwrap();
        assert_eq!(&buf, b"pong");
        drop(accept_tasks);
    }
}
