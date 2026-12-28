use std::{io, net::SocketAddr, pin::Pin, sync::Arc};

use async_trait::async_trait;
use metrics::counter;
use serde::Deserialize;
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::ToSocketAddrs,
};
use tracing::instrument;

pub const RTP_PROTOCOL: &str = "rtp";
pub const RTP_BLOCK_NAME: &str = RTP_PROTOCOL;

use common::{
    connect::ConnectorBindReader,
    error::AnyResult,
    loading,
    proxy_runtime::addr::{RouteAddr, RouteAddrKind, RouteAddrParams},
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
pub struct RtpServer<ConnHandler> {
    listener: rtp::udp::Listener,
    conn_handler: ConnHandler,
    fec: bool,
    session_spawner: SessionSpawner,
}
impl<ConnHandler> RtpServer<ConnHandler> {
    pub fn new(
        listener: rtp::udp::Listener,
        conn_handler: ConnHandler,
        fec: bool,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self {
            listener,
            conn_handler,
            fec,
            session_spawner,
        }
    }

    pub fn listener(&self) -> &rtp::udp::Listener {
        &self.listener
    }
}
impl<ConnHandler> loading::Serve for RtpServer<ConnHandler>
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
impl<ConnHandler> RtpServer<ConnHandler>
where
    ConnHandler: StreamServerHandleConn + Send + Sync + 'static,
{
    #[instrument(skip_all)]
    async fn serve_(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<ConnHandler>,
    ) -> Result<(), ServeLoopError> {
        let addr = self.listener.local_addr();
        let listener = &self.listener;
        let fec = self.fec;
        let session_spawner = self.session_spawner.clone();
        let mut state = ();
        common::lifecycle::serve_loop::serve_loop(
            addr,
            Arc::new(self.conn_handler),
            set_conn_handler_rx,
            |_| {},
            || {
                listener.accept_without_handshake_with(rtp::udp::AcceptConfig {
                    fec,
                    ..rtp::udp::AcceptConfig::default()
                })
            },
            |_, stream: rtp::udp::Accepted, conn_handler: Arc<ConnHandler>| {
                let stream = AddressedRtpStream {
                    read: stream.read.into_async_read(),
                    write: stream.write.into_async_write(),
                    local_addr: listener.local_addr(),
                    peer_addr: stream.peer_addr,
                    _supervisor: stream.supervisor,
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
                        log_rejection(RTP_PROTOCOL, error);
                    }
                })
            },
            &mut state,
            |_| Box::pin(std::future::pending::<()>()),
            common::lifecycle::serve_loop::ServeLoopConfig {
                label: RTP_PROTOCOL,
                counter_name: Some("stream.rtp.accepts"),
                counts_dispatch_errors: true,
            },
        )
        .await
    }
}
pub use common::lifecycle::serve_loop::ServeLoopError;

#[derive(Debug, Clone)]
pub struct RtpConnector {
    config: ConnectorBindReader,
    fec: bool,
}
impl RtpConnector {
    pub fn new(config: ConnectorBindReader, fec: bool) -> Self {
        Self { config, fec }
    }
}
#[async_trait]
impl StreamConnect for RtpConnector {
    async fn connect(
        &self,
        addr: SocketAddr,
        obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation,
    ) -> io::Result<Box<dyn IoConnection>> {
        let bind = self.config.bind_addr_for(addr);
        let connected = rtp::udp::connect_with(
            bind,
            addr,
            rtp::udp::ConnectConfig {
                handshake: false,
                fec: self.fec,
                obfuscation_key: obfuscation.key,
                obfuscation_zero_nonce_prefix: decode_rtp_dial_params(&obfuscation.route_params),
                ..rtp::udp::ConnectConfig::default()
            },
        )
        .await?;
        let stream = AddressedRtpStream {
            read: connected.read.into_async_read(),
            write: connected.write.into_async_write(),
            local_addr: connected.local_addr,
            peer_addr: connected.peer_addr,
            _supervisor: connected.supervisor,
        };
        counter!("stream.rtp.connects").increment(1);
        Ok(Box::new(stream))
    }
}

#[derive(Debug)]
pub struct AddressedRtpStream {
    read: rtp::socket::AsyncReadAdapter,
    write: rtp::socket::AsyncWriteAdapter,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    // Held for the stream's lifetime: dropping the RTP session handle aborts
    // the session driver tasks, so the reliable transport stalls without it.
    _supervisor: rtp::socket::SessionHandle,
}
impl IoConnection for AddressedRtpStream {}
impl OwnedIoStream for AddressedRtpStream {}
impl HasIoAddr for AddressedRtpStream {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.peer_addr)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
}
impl AsyncRead for AddressedRtpStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.read).poll_read(cx, buf)
    }
}
impl AsyncWrite for AddressedRtpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, io::Error>> {
        Pin::new(&mut self.write).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        Pin::new(&mut self.write).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        Pin::new(&mut self.write).poll_shutdown(cx)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtpListenerProtocolConfig {
    #[serde(deserialize_with = "crate::route::deserialize_plain_listen_addr")]
    pub listen_addr: Arc<str>,
    pub header_key: tokio_chacha20::config::ConfigBuilder,
    pub payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
    #[serde(default)]
    pub zero_nonce_prefix: bool,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtpProxyServerConfig {
    #[serde(default)]
    pub allow_loopback: bool,
    #[serde(default)]
    pub speed_limit: Option<f64>,
    pub rtp: RtpListenerProtocolConfig,
}
impl RtpProxyServerConfig {
    pub fn into_builder(self, stream_context: StreamRuntime) -> RtpProxyServerBuilder {
        let listen_addr = Arc::clone(&self.rtp.listen_addr);
        let zero_nonce_prefix = self.rtp.zero_nonce_prefix;
        let inner = StreamProxyConnHandlerBuilder::from_parts(
            self.rtp.header_key,
            self.rtp.payload_key,
            self.allow_loopback,
            self.speed_limit,
            stream_context,
            listen_addr.clone(),
        );
        RtpProxyServerBuilder {
            listen_addr: listen_addr.clone(),
            inner,
            zero_nonce_prefix,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RtpProxyServerBuilder {
    pub listen_addr: Arc<str>,
    pub inner: StreamProxyConnHandlerBuilder,
    pub zero_nonce_prefix: bool,
}
impl loading::Build for RtpProxyServerBuilder {
    type ConnHandler = StreamProxyConnHandler;
    type Server = RtpServer<Self::ConnHandler>;
    type Err = RtpProxyServerBuildError;

    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_addr = self.listen_addr.clone();
        let session_spawner = self.inner.stream_context.session_spawner.clone();
        let zero_nonce_prefix = self.zero_nonce_prefix;
        let stream_proxy = self.build_conn_handler()?;
        build_rtp_proxy_server(
            listen_addr.as_ref(),
            stream_proxy,
            session_spawner,
            zero_nonce_prefix,
        )
        .await
        .map_err(|e| e.into())
    }

    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        self.inner.build().map_err(|e| e.into())
    }
}
#[derive(Debug, Error)]
pub enum RtpProxyServerBuildError {
    #[error("{0}")]
    Hook(#[from] StreamProxyServerBuildError),
    #[error("{0}")]
    Server(#[from] ListenerBindError),
}
pub async fn build_rtp_proxy_server(
    listen_addr: impl ToSocketAddrs,
    stream_proxy: StreamProxyConnHandler,
    session_spawner: SessionSpawner,
    zero_nonce_prefix: bool,
) -> Result<RtpServer<StreamProxyConnHandler>, ListenerBindError> {
    let fec = false;
    // The rtp transport to this hop is always obfuscated with the derived
    // header key, so the peer connector (which holds the same header key)
    // matches. The key is fixed at bind: the listener decrypts each datagram
    // once at the dispatch and routes decrypted bytes to connections.
    let obfuscation_key = Some(*stream_proxy.header_crypto().key());
    let listener = rtp::udp::Listener::bind(
        listen_addr,
        rtp::udp::ListenerConfig {
            obfuscation_key,
            obfuscation_zero_nonce_prefix: zero_nonce_prefix,
            ..rtp::udp::ListenerConfig::default()
        },
    )
    .await
    .map_err(ListenerBindError)?;
    let server = RtpServer::new(listener, stream_proxy, fec, session_spawner);
    Ok(server)
}

impl crate::proxy_server::ProxyServerConfigKind for RtpProxyServerConfig {
    type ConnHandler = StreamProxyConnHandler;
    type Server = RtpServer<StreamProxyConnHandler>;
    type Builder = RtpProxyServerBuilder;
    fn into_builder(
        self,
        context: &Runtime,
        _cc_link: Option<rtp::cc::CcSignalHub>,
    ) -> Self::Builder {
        RtpProxyServerConfig::into_builder(self, context.stream.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_config_is_protocol_owned_and_rejects_flat_keys_and_tcp_options() {
        let valid = serde_json::from_str::<RtpProxyServerConfig>(
            r#"{ "rtp": { "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "zero_nonce_prefix": true } }"#,
        )
        .unwrap();
        assert!(valid.rtp.zero_nonce_prefix);
        assert!(!valid.allow_loopback);
        let old_flat = serde_json::from_str::<RtpProxyServerConfig>(
            r#"{ "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8" }"#,
        );
        assert!(old_flat.is_err(), "flat listener keys must be rejected");
        let wrong_option = serde_json::from_str::<RtpProxyServerConfig>(
            r#"{ "rtp": { "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "bulk_listen_addr": "0.0.0.0:123" } }"#,
        );
        assert!(
            wrong_option.is_err(),
            "rtp_mux-only options must not be accepted by rtp"
        );
    }
}

impl loading::ReloadIdentity for RtpProxyServerBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.listen_addr.clone()
    }
}

pub fn encode_rtp_dial_params(zero_nonce_prefix: bool) -> RouteAddrParams {
    RouteAddrParams::from_bytes(vec![u8::from(zero_nonce_prefix)])
}
pub fn decode_rtp_dial_params(params: &RouteAddrParams) -> bool {
    params.as_bytes().first().copied().unwrap_or(0) != 0
}

pub struct RtpHopSpec;
impl crate::route::HopProtocolSpec for RtpHopSpec {
    fn block_name(&self) -> &'static str {
        RTP_BLOCK_NAME
    }
    fn parse(
        &self,
        block: serde_json::Value,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Seed {
            address: String,
            header_key: String,
            payload_key: Option<String>,
            #[serde(default)]
            zero_nonce_prefix: bool,
        }
        let seed: Seed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let parsed = crate::route::parse_plain_address(RTP_PROTOCOL, &seed.address)?;
        let address = RouteAddr::new(
            RTP_PROTOCOL,
            parsed.address().clone(),
            encode_rtp_dial_params(seed.zero_nonce_prefix),
            format!("{}://{}", RTP_PROTOCOL, parsed.address()),
            RouteAddrKind::Direct,
        );
        let stream_obfuscation = common::proxy_runtime::connect::stream::StreamObfuscation::new(
            Some(*auth.header_crypto.key()),
            encode_rtp_dial_params(seed.zero_nonce_prefix),
        );
        Ok(crate::route::ParsedHop {
            address,
            auth,
            stream_obfuscation,
        })
    }
}

pub fn hop_config(
    name: Option<Arc<str>>,
    address: RouteAddr,
    header_crypto: tokio_chacha20::config::Config,
    payload_crypto: Option<tokio_chacha20::config::Config>,
    zero_nonce_prefix: bool,
) -> Result<crate::route::HopConfig, crate::route::HopConfigBuildError> {
    let auth = crate::route::HopAuthConfig {
        header_crypto,
        payload_crypto,
    };
    let address = RouteAddr::new(
        RTP_PROTOCOL,
        address.address().clone(),
        encode_rtp_dial_params(zero_nonce_prefix),
        format!("{}://{}", RTP_PROTOCOL, address.address()),
        RouteAddrKind::Direct,
    );
    let stream_obfuscation = common::proxy_runtime::connect::stream::StreamObfuscation::new(
        Some(*auth.header_crypto.key()),
        encode_rtp_dial_params(zero_nonce_prefix),
    );
    Ok(crate::route::HopConfig::from_parts(
        name,
        address,
        auth,
        stream_obfuscation,
    ))
}

#[cfg(test)]
mod hop_tests {
    use super::*;
    use crate::route::HopConfig;

    #[test]
    fn zero_nonce_prefix_is_opt_in_and_carried_in_the_route_params() {
        let default: HopConfig = serde_json::from_str(
            r#"{"rtp": {"address": "127.0.0.1:4500", "header_key": "aGVsbG8"}}"#,
        )
        .unwrap();
        assert!(!decode_rtp_dial_params(default.address.params()));
        let opted: HopConfig = serde_json::from_str(
            r#"{"rtp": {"address": "127.0.0.1:4500", "header_key": "aGVsbG8", "zero_nonce_prefix": true}}"#,
        )
        .unwrap();
        assert!(decode_rtp_dial_params(opted.address.params()));
        assert!(decode_rtp_dial_params(
            &opted.stream_obfuscation().route_params
        ));
        assert!(serde_json::from_str::<HopConfig>(
            r#"{"tcp": {"address": "127.0.0.1:1", "header_key": "aGVsbG8", "zero_nonce_prefix": true}}"#
        )
        .is_err());
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"address": "rtp://127.0.0.1:4500", "rtp": {"header_key": "aGVsbG8"}}"#
            )
            .is_err(),
            "old top-level hop address must be rejected"
        );
    }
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
    (Arc::new(RtpConnector::new(config, false)), None)
}

pub const STREAM_SPEC: crate::stream_proto::protos::StreamProtocolSpec =
    crate::stream_proto::protos::StreamProtocolSpec {
        name: RTP_PROTOCOL,
        build: build_connector,
    };
