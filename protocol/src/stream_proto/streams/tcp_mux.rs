use std::{io, net::SocketAddr, sync::Arc};

use async_trait::async_trait;
use common::{
    connect::{ConnectorBindReader, ConnectorResetSignal},
    error::AnyResult,
    loading::{self, ReloadableHandler},
    proxy_runtime::{
        conn_handler::{
            ListenerBindError,
            stream::{StreamProxyConnHandlerBuilder, StreamProxyServerBuildError},
        },
        connect::{
            stream::StreamConnect,
            udp::{UdpConnection, UdpMuxDialer},
        },
        context::Runtime,
    },
    session::{SessionSpawner, log_rejection},
    stream_runtime::IoConnection,
};
use metrics::counter;
use mux::{MuxError, spawn_mux_no_reconnection};
use serde::Deserialize;
use thiserror::Error;
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream, ToSocketAddrs},
    task::JoinSet,
};
use tracing::{instrument, warn};

pub const TCP_MUX_PROTOCOL: &str = "tcpmux";
pub const TCP_MUX_BLOCK_NAME: &str = "tcp_mux";

use crate::stream_proto::streams::mux::{
    AddressedMuxStream, ConnectRequestTx, ConnectorDriverError, MuxConnectorDriver, MuxFlowKind,
    MuxProxyConnHandler, MuxProxyHandler, SocketAddrPair, connect_request_channel,
    dispatch_mux_flow, run_mux_accepter, run_mux_connector, server_mux_config, write_flow_kind,
};

struct MuxState {
    mux: JoinSet<MuxError>,
    accepting: JoinSet<()>,
}

#[derive(Debug)]
pub struct TcpMuxServer<ConnHandler> {
    listener: TcpListener,
    mux: JoinSet<MuxError>,
    reloadable: ReloadableHandler<ConnHandler>,
    session_spawner: SessionSpawner,
}
impl<ConnHandler> TcpMuxServer<ConnHandler> {
    pub fn new(
        listener: TcpListener,
        conn_handler: ConnHandler,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self::with_reloadable(
            listener,
            ReloadableHandler::new(conn_handler),
            session_spawner,
        )
    }
    /// Construct with a caller-owned [`ReloadableHandler`], so a test can
    /// subscribe to its generation watch for deterministic reload
    /// acknowledgement.
    pub fn with_reloadable(
        listener: TcpListener,
        reloadable: ReloadableHandler<ConnHandler>,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self {
            listener,
            mux: JoinSet::new(),
            reloadable,
            session_spawner,
        }
    }
    pub fn listener(&self) -> &TcpListener {
        &self.listener
    }
}
impl<ConnHandler> loading::Serve for TcpMuxServer<ConnHandler>
where
    ConnHandler: MuxProxyConnHandler,
{
    type ConnHandler = ConnHandler;

    async fn serve(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<ConnHandler>,
    ) -> AnyResult {
        self.serve_(set_conn_handler_rx).await.map_err(|e| e.into())
    }
}
impl<ConnHandler> TcpMuxServer<ConnHandler>
where
    ConnHandler: MuxProxyConnHandler,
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
        let mut state = MuxState {
            mux: self.mux,
            accepting: JoinSet::new(),
        };
        let listener = &self.listener;
        let session_spawner = self.session_spawner.clone();
        // The current handler, shared with every established TCP mux session.
        // A reload replaces it here (via `on_handler_replaced`) and bumps the
        // generation watch; each accepted mux substream clones whatever is
        // current, so reloads reach substreams opened on sessions that
        // predate the reload instead of being pinned to the TCP-accept-time
        // handler.
        let reloadable = self.reloadable.clone();
        common::lifecycle::serve_loop::serve_loop(
            addr,
            reloadable.current(),
            set_conn_handler_rx,
            {
                let reloadable = reloadable.clone();
                move |new_handler: Arc<ConnHandler>| {
                    reloadable.replace(new_handler);
                }
            },
            || listener.accept(),
            |state: &mut MuxState,
             (stream, _): (TcpStream, SocketAddr),
             _conn_handler: Arc<ConnHandler>| {
                let addr = match socket_addr_pair(&stream) {
                    Ok(addr) => addr,
                    Err(_) => return Box::pin(async {}),
                };
                let (r, w) = stream.into_split();
                let (_, accepter) =
                    spawn_mux_no_reconnection(r, w, server_mux_config(), &mut state.mux);
                let session_spawner = session_spawner.clone();
                let reloadable = reloadable.clone();
                state.accepting.spawn(async move {
                    run_mux_accepter(accepter, addr, |(reader, writer)| {
                        counter!("stream.tcp_mux.mux.accepts").increment(1);
                        let conn_handler = reloadable.current();
                        let session_spawner = session_spawner.clone();
                        Box::pin(async move {
                            if let Err(error) = session_spawner
                                .spawn(async move {
                                    let stream =
                                        tokio_chacha20::stream::DuplexStream::new(reader, writer);
                                    dispatch_mux_flow(
                                        stream,
                                        addr,
                                        conn_handler,
                                        AddressedMuxStream::new,
                                        "stream.tcp_mux.udp.flows",
                                    )
                                    .await;
                                    Ok(())
                                })
                                .await
                            {
                                log_rejection(TCP_MUX_BLOCK_NAME, error);
                            }
                        })
                    })
                    .await;
                });
                Box::pin(async {})
            },
            &mut state,
            |state: &mut MuxState| {
                Box::pin(async move {
                    tokio::select! {
                        Some(res) = state.mux.join_next() => {
                            let error = res.unwrap();
                            warn!(?error, ?addr, "MUX error");
                        }
                        Some(result) = state.accepting.join_next() => {
                            result.unwrap();
                        }
                        _ = std::future::pending::<()>() => {}
                    }
                })
            },
            common::lifecycle::serve_loop::ServeLoopConfig {
                label: TCP_MUX_BLOCK_NAME,
                counter_name: Some("stream.tcp_mux.tcp.accepts"),
                counts_dispatch_errors: false,
            },
        )
        .await
    }
}
pub use common::lifecycle::serve_loop::ServeLoopError;

/// Injectable query for a stream's local/peer address pair.
///
/// [`TcpStream`] answers from the live socket. A fake can stand in for tests
/// that must deterministically exercise the reset path: dropping a listener
/// does not guarantee that an established connection is immediately reset,
/// and the socket's address getters may keep answering afterwards.
trait SocketAddrQuery {
    fn socket_addr_pair(&self) -> io::Result<SocketAddrPair>;
}
impl SocketAddrQuery for TcpStream {
    fn socket_addr_pair(&self) -> io::Result<SocketAddrPair> {
        Ok(SocketAddrPair {
            local_addr: self.local_addr()?,
            peer_addr: self.peer_addr()?,
        })
    }
}

fn socket_addr_pair(query: &impl SocketAddrQuery) -> io::Result<SocketAddrPair> {
    query.socket_addr_pair()
}

#[derive(Debug)]
pub struct TcpMuxConnector {
    connect_request_tx: ConnectRequestTx,
}
impl TcpMuxConnector {
    pub fn new(
        config: ConnectorBindReader,
        reset: ConnectorResetSignal,
    ) -> (Self, MuxConnectorDriver) {
        let (connect_request_tx, connect_request_rx) = connect_request_channel();
        let driver = async move {
            run_mux_connector(reset, connect_request_rx, move |addr| {
                let config = config.clone();
                async move {
                    let bind = config.bind_addr_for(addr);
                    let socket = match addr.ip() {
                        std::net::IpAddr::V4(_) => TcpSocket::new_v4()?,
                        std::net::IpAddr::V6(_) => TcpSocket::new_v6()?,
                    };
                    socket.bind(bind)?;
                    let stream = socket.connect(addr).await?;
                    let addr = socket_addr_pair(&stream)?;
                    counter!("stream.tcp_mux.tcp.connects").increment(1);
                    let (r, w) = stream.into_split();
                    Ok(((r, w), addr))
                }
            })
            .await;
            ConnectorDriverError::ConnectorExited
        };
        (Self { connect_request_tx }, MuxConnectorDriver::new(driver))
    }
}
#[async_trait]
impl UdpMuxDialer for TcpMuxConnector {
    /// Open a UDP datagram flow to a remote mux proxy.
    ///
    /// Opens a fresh mux stream, writes the UDP flow-kind byte, and frames
    /// datagrams exactly like reverse tunneling: `[kind=1]` followed by
    /// `udp_mux` length-prefixed datagrams.
    async fn dial_udp(
        &self,
        addr: SocketAddr,
        _obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation,
    ) -> io::Result<UdpConnection> {
        let ((reader, mut writer), addr) = self.connect_request_tx.send(addr).await?;
        counter!("stream.tcp_mux.mux.connects").increment(1);
        write_flow_kind(&mut writer, MuxFlowKind::Udp).await?;
        Ok(UdpConnection::mux_io(
            reader,
            writer,
            addr.local_addr,
            addr.peer_addr,
        ))
    }
}
#[async_trait]
impl StreamConnect for TcpMuxConnector {
    async fn connect(
        &self,
        addr: SocketAddr,
        _obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation,
    ) -> io::Result<Box<dyn IoConnection>> {
        let ((reader, mut writer), addr) = self.connect_request_tx.send(addr).await?;
        counter!("stream.tcp_mux.mux.connects").increment(1);
        write_flow_kind(&mut writer, MuxFlowKind::Stream).await?;
        let stream = tokio_chacha20::stream::DuplexStream::new(reader, writer);
        Ok(Box::new(AddressedMuxStream::new(stream, addr)))
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TcpMuxListenerProtocolConfig {
    #[serde(deserialize_with = "crate::route::deserialize_plain_listen_addr")]
    pub listen_addr: Arc<str>,
    pub header_key: tokio_chacha20::config::ConfigBuilder,
    pub payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TcpMuxProxyServerConfig {
    #[serde(default)]
    pub allow_loopback: bool,
    #[serde(default)]
    pub speed_limit: Option<f64>,
    pub tcp_mux: TcpMuxListenerProtocolConfig,
}
impl TcpMuxProxyServerConfig {
    pub fn into_builder(self, runtime: Runtime) -> TcpMuxProxyServerBuilder {
        let listen_addr = Arc::clone(&self.tcp_mux.listen_addr);
        let inner = StreamProxyConnHandlerBuilder::from_parts(
            self.tcp_mux.header_key,
            self.tcp_mux.payload_key,
            self.allow_loopback,
            self.speed_limit,
            runtime.stream,
            listen_addr.clone(),
        );
        TcpMuxProxyServerBuilder {
            listen_addr: listen_addr.clone(),
            inner,
            udp_context: runtime.udp,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TcpMuxProxyServerBuilder {
    pub listen_addr: Arc<str>,
    pub inner: StreamProxyConnHandlerBuilder,
    pub udp_context: common::proxy_runtime::context::UdpRuntime,
}
impl loading::Build for TcpMuxProxyServerBuilder {
    type ConnHandler = MuxProxyHandler;
    type Server = TcpMuxServer<Self::ConnHandler>;
    type Err = TcpMuxProxyServerBuildError;

    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_addr = self.listen_addr.clone();
        let session_spawner = self.inner.stream_context.session_spawner.clone();
        let handler = self.build_conn_handler()?;
        build_tcp_mux_proxy_server(listen_addr.as_ref(), handler, session_spawner)
            .await
            .map_err(|e| e.into())
    }

    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        let stream = self
            .inner
            .clone()
            .build()
            .map_err(TcpMuxProxyServerBuildError::Hook)?;
        let udp = crate::udp_proto::build_mux_udp_handler(
            self.inner.header_key,
            self.inner.payload_key,
            self.udp_context,
            self.inner.allow_loopback,
        )
        .map_err(TcpMuxProxyServerBuildError::Udp)?;
        Ok(MuxProxyHandler { stream, udp })
    }
}
#[derive(Debug, Error)]
pub enum TcpMuxProxyServerBuildError {
    #[error("{0}")]
    Hook(#[from] StreamProxyServerBuildError),
    #[error("{0}")]
    Udp(#[from] crate::udp_proto::MuxUdpBuildError),
    #[error("{0}")]
    Server(#[from] ListenerBindError),
}
pub async fn build_tcp_mux_proxy_server(
    listen_addr: impl ToSocketAddrs,
    handler: MuxProxyHandler,
    session_spawner: SessionSpawner,
) -> Result<TcpMuxServer<MuxProxyHandler>, ListenerBindError> {
    let listener = TcpListener::bind(listen_addr)
        .await
        .map_err(ListenerBindError)?;
    let server = TcpMuxServer::new(listener, handler, session_spawner);
    Ok(server)
}
impl crate::proxy_server::ProxyServerConfigKind for TcpMuxProxyServerConfig {
    type ConnHandler = MuxProxyHandler;
    type Server = TcpMuxServer<MuxProxyHandler>;
    type Builder = TcpMuxProxyServerBuilder;
    fn into_builder(
        self,
        context: &Runtime,
        _cc_link: Option<rtp::cc::CcSignalHub>,
    ) -> Self::Builder {
        TcpMuxProxyServerConfig::into_builder(self, context.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Always fails, as a connection reset does at the address-query layer.
    struct ResetAddressQuery;
    impl SocketAddrQuery for ResetAddressQuery {
        fn socket_addr_pair(&self) -> io::Result<SocketAddrPair> {
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "connection reset",
            ))
        }
    }

    #[test]
    fn a_reset_connection_is_an_error_not_a_panic() {
        let error = socket_addr_pair(&ResetAddressQuery).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn tcp_mux_listener_config_rejects_rtp_options_and_flat_keys() {
        let valid = serde_json::from_str::<TcpMuxProxyServerConfig>(
            r#"{ "tcp_mux": { "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8" } }"#,
        )
        .unwrap();
        assert!(!valid.allow_loopback);
        assert!(
            serde_json::from_str::<TcpMuxProxyServerConfig>(
                r#"{ "tcp_mux": { "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "zero_nonce_prefix": true } }"#
            )
            .is_err(),
            "tcp_mux must reject the rtp/rtp_mux nonce option"
        );
        assert!(
            serde_json::from_str::<TcpMuxProxyServerConfig>(
                r#"{ "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8" }"#
            )
            .is_err(),
            "flat listener keys must be rejected"
        );
    }
}

impl loading::ReloadIdentity for TcpMuxProxyServerBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.listen_addr.clone()
    }
}

pub struct TcpMuxHopSpec;
impl crate::route::HopProtocolSpec for TcpMuxHopSpec {
    fn block_name(&self) -> &'static str {
        TCP_MUX_BLOCK_NAME
    }
    fn parse(
        &self,
        block: serde_json::Value,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        let seed: crate::route::PlainHopSeed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = crate::route::parse_plain_address(TCP_MUX_PROTOCOL, &seed.address)?;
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
    reset: common::connect::ConnectorResetSignal,
    _cc_link: Option<rtp::cc::CcSignalHub>,
    drivers: &mut tokio::task::JoinSet<common::error::AnyResult>,
) -> (
    Arc<dyn common::proxy_runtime::connect::stream::StreamConnect>,
    Option<Arc<dyn common::proxy_runtime::connect::udp::UdpMuxDialer>>,
) {
    let (connector, driver) = TcpMuxConnector::new(config, reset);
    crate::stream_proto::streams::mux::spawn_mux_connector(connector, driver, drivers)
}

pub const STREAM_SPEC: crate::stream_proto::protos::StreamProtocolSpec =
    crate::stream_proto::protos::StreamProtocolSpec {
        name: TCP_MUX_PROTOCOL,
        build: build_connector,
    };
