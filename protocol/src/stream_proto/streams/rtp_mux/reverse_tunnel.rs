use std::{io, net::SocketAddr, sync::Arc, time::Instant};

use async_trait::async_trait;
use common::{
    error::AnyResult,
    loading,
    proxy_runtime::{addr::RouteAddr, context::Runtime},
    session::SessionSpawner,
};
use serde::Deserialize;
use tokio_chacha20::config::ConfigBuilder;
use tracing::warn;

use crate::mux_contract::SocketAddrPair;
use crate::reverse_tunnel::{
    BuildError, REVERSE_TUNNEL_RTP_PROTOCOL, ReverseTunnelResponderHandler,
    transport::{
        ReverseTunnelInitiatorContext, ReverseTunnelInitiatorSession,
        ReverseTunnelInitiatorTransport, ReverseTunnelResponderServerImpl,
        ReverseTunnelResponderTransport, ReverseTunnelSessionDriver, ReverseTunnelStreamAccepter,
        ReverseTunnelStreamOpener, ReverseTunnelTransportSpec,
    },
    wire::{ReverseTunnelSessionError, send_registration},
};

use super::{RTP_MUX_BLOCK_NAME, RTP_MUX_PROTOCOL, RtpMuxPorts, parse_rtpmux_host};

pub const RTP_RESPONDER_LOADER_KIND: crate::reverse_tunnel::transport::ResponderLoaderKind =
    crate::reverse_tunnel::transport::ResponderLoaderKind::new("rtp_responder");

fn initiator_cc_hub() -> Arc<rtp::cc::CcSignalHub> {
    super::process_cc_hub()
}

fn responder_cc_hub() -> Arc<rtp::cc::CcSignalHub> {
    super::process_cc_hub()
}

fn initiator_connector_config(
    bind: ::rtp_mux::BindSelector,
    obfuscation_key: Option<::rtp_mux::ObfuscationKey>,
    zero_nonce_prefix: bool,
    bulk_port: u16,
) -> ::rtp_mux::RtpMuxConnectorConfig {
    let mut config = ::rtp_mux::RtpMuxConnectorConfig::standard(bind)
        .with_obfuscation_key(obfuscation_key)
        .with_zero_nonce_prefix(zero_nonce_prefix);
    config.bulk_addr =
        Arc::new(move |interactive: SocketAddr| Ok(SocketAddr::new(interactive.ip(), bulk_port)));
    config.cc_link = Some((*initiator_cc_hub()).clone());
    config
}

fn responder_server_config(
    obfuscation_key: Option<::rtp_mux::ObfuscationKey>,
    zero_nonce_prefix: bool,
    bulk_listen_addr: Option<SocketAddr>,
) -> ::rtp_mux::RtpMuxServerConfig {
    ::rtp_mux::RtpMuxServerConfig {
        obfuscation_key,
        zero_nonce_prefix,
        cc_link: Some((*responder_cc_hub()).clone()),
        bulk_listen_addr,
    }
}

pub struct ReverseTunnelRtpMuxSpec;
impl ReverseTunnelTransportSpec for ReverseTunnelRtpMuxSpec {
    fn physical_protocol(&self) -> &'static str {
        RTP_MUX_PROTOCOL
    }
    fn block_name(&self) -> &'static str {
        RTP_MUX_BLOCK_NAME
    }
    fn responder_loader_kind(&self) -> crate::reverse_tunnel::transport::ResponderLoaderKind {
        RTP_RESPONDER_LOADER_KIND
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
            ports: RtpMuxPorts,
        }
        let seed: Seed =
            serde_json::from_value(block).map_err(|error| BuildError::Config(error.to_string()))?;
        let responder_addr =
            parse_rtpmux_host(&seed.responder_addr, seed.ports, seed.zero_nonce_prefix)
                .map_err(|error| BuildError::Config(error.to_string()))?;
        Ok(Box::new(RtpMuxReverseTunnelInitiatorTransport::new(
            responder_addr,
            seed.header_key,
            seed.payload_key,
            seed.zero_nonce_prefix,
            seed.ports,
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
            ports: RtpMuxPorts,
        }
        let seed: Seed =
            serde_json::from_value(block).map_err(|error| BuildError::Config(error.to_string()))?;
        let listen_addr = parse_rtpmux_host(&seed.listen_addr, seed.ports, seed.zero_nonce_prefix)
            .map_err(|error| BuildError::Config(error.to_string()))?;
        Ok(Box::new(RtpMuxReverseTunnelResponderTransport::new(
            listen_addr,
            seed.header_key,
            seed.zero_nonce_prefix,
            seed.ports,
        )))
    }
}

#[derive(Debug)]
pub struct RtpMuxReverseTunnelInitiatorTransport {
    responder_addr: RouteAddr,
    header_key: ConfigBuilder,
    payload_key: Option<ConfigBuilder>,
    zero_nonce_prefix: bool,
    ports: RtpMuxPorts,
}
impl RtpMuxReverseTunnelInitiatorTransport {
    pub fn new(
        responder_addr: RouteAddr,
        header_key: ConfigBuilder,
        payload_key: Option<ConfigBuilder>,
        zero_nonce_prefix: bool,
        ports: RtpMuxPorts,
    ) -> Self {
        Self {
            responder_addr,
            header_key,
            payload_key,
            zero_nonce_prefix,
            ports,
        }
    }
}
#[async_trait]
impl ReverseTunnelInitiatorTransport for RtpMuxReverseTunnelInitiatorTransport {
    fn virtual_protocol(&self) -> &'static str {
        REVERSE_TUNNEL_RTP_PROTOCOL
    }
    fn physical_protocol(&self) -> &'static str {
        RTP_MUX_PROTOCOL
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
        let mut last_error = None;
        for addr in sock_addrs.iter().copied() {
            let connector_table = Arc::clone(&ctx.stream_runtime.connector_table);
            let bind: ::rtp_mux::BindSelector =
                Arc::new(move |peer| connector_table.bind_addr_for(peer));
            let connector_config = initiator_connector_config(
                bind,
                Some(::rtp_mux::ObfuscationKey::from_bytes(
                    *ctx.registration_crypto.key(),
                )),
                self.zero_nonce_prefix,
                self.ports.bulk_port(),
            );
            match ::rtp_mux::connect_bidirectional_session(addr, connector_config).await {
                Ok(session) => {
                    let (opener, accepter, pair, driver) = session.into_parts();
                    let (reader, writer) = opener
                        .open(::rtp_mux::LaneClass::Interactive)
                        .await
                        .map_err(|error| ReverseTunnelSessionError::Mux(format!("{error:?}")))?;
                    let mut registration =
                        tokio_chacha20::stream::DuplexStream::new(reader, writer);
                    send_registration(
                        &mut registration,
                        &ctx.name,
                        &ctx.registration_crypto,
                        &ctx.stream_runtime.replay_validator,
                    )
                    .await?;
                    drop(registration);
                    drop(opener);
                    return Ok(ReverseTunnelInitiatorSession {
                        accepter: Box::new(RtpMuxStreamAccepter { inner: accepter }),
                        driver: Box::new(RtpMuxSessionDriver { inner: driver }),
                        addr: pair.into(),
                    });
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error
            .unwrap_or_else(|| io::Error::other("responder resolved to no addresses"))
            .into())
    }
}

struct RtpMuxStreamAccepter {
    inner: mux::DualStreamAccepter,
}
#[async_trait]
impl ReverseTunnelStreamAccepter for RtpMuxStreamAccepter {
    async fn accept(
        &mut self,
    ) -> Result<(mux::StreamReader, mux::StreamWriter), ReverseTunnelSessionError> {
        let (reader, writer, _) = self
            .inner
            .accept()
            .await
            .map_err(|_| ReverseTunnelSessionError::Closed)?;
        Ok((reader, writer))
    }
}

struct RtpMuxSessionDriver {
    inner: ::rtp_mux::BidirectionalSessionDriver,
}
#[async_trait]
impl ReverseTunnelSessionDriver for RtpMuxSessionDriver {
    async fn wait(&mut self) -> ReverseTunnelSessionError {
        let error = (&mut self.inner).await;
        ReverseTunnelSessionError::Mux(format!("{error:?}"))
    }
}

#[derive(Debug)]
pub struct RtpMuxReverseTunnelResponderTransport {
    listen_addr: RouteAddr,
    header_key: ConfigBuilder,
    zero_nonce_prefix: bool,
    ports: RtpMuxPorts,
}
impl RtpMuxReverseTunnelResponderTransport {
    pub fn new(
        listen_addr: RouteAddr,
        header_key: ConfigBuilder,
        zero_nonce_prefix: bool,
        ports: RtpMuxPorts,
    ) -> Self {
        Self {
            listen_addr,
            header_key,
            zero_nonce_prefix,
            ports,
        }
    }
}
#[async_trait]
impl ReverseTunnelResponderTransport for RtpMuxReverseTunnelResponderTransport {
    fn virtual_protocol(&self) -> &'static str {
        REVERSE_TUNNEL_RTP_PROTOCOL
    }
    fn physical_protocol(&self) -> &'static str {
        RTP_MUX_PROTOCOL
    }
    fn loader_kind(&self) -> crate::reverse_tunnel::transport::ResponderLoaderKind {
        RTP_RESPONDER_LOADER_KIND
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
        let obfuscation_key = self
            .header_key
            .build()
            .map_err(|error| BuildError::HeaderCrypto(error.source.to_string()))?;
        let interactive_addr = tokio::net::lookup_host(self.listen_addr.address().to_string())
            .await?
            .next()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "reverse tunnel listen address resolved to no socket address",
                )
            })?;
        let bulk_listen_addr = Some(SocketAddr::new(
            interactive_addr.ip(),
            self.ports.bulk_port(),
        ));
        let server = ::rtp_mux::RtpMuxServer::bind(
            interactive_addr,
            responder_server_config(
                Some(::rtp_mux::ObfuscationKey::from_bytes(
                    *obfuscation_key.key(),
                )),
                self.zero_nonce_prefix,
                bulk_listen_addr,
            ),
        )
        .await?;
        let handler =
            crate::reverse_tunnel::responder_handler(self.header_key.clone(), runtime.clone())?;
        Ok(Box::new(RtpMuxReverseTunnelResponderServer::new(
            server,
            handler,
            runtime.session_spawner,
        )))
    }
}

pub struct RtpMuxReverseTunnelResponderServer {
    server: ::rtp_mux::RtpMuxServer,
    handler: ReverseTunnelResponderHandler,
    session_spawner: SessionSpawner,
}
impl RtpMuxReverseTunnelResponderServer {
    pub fn new(
        server: ::rtp_mux::RtpMuxServer,
        handler: ReverseTunnelResponderHandler,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self {
            server,
            handler,
            session_spawner,
        }
    }
}
impl loading::Serve for RtpMuxReverseTunnelResponderServer {
    type ConnHandler = ReverseTunnelResponderHandler;
    async fn serve(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<Self::ConnHandler>,
    ) -> AnyResult {
        ReverseTunnelResponderServerImpl::serve(Box::new(self), set_conn_handler_rx).await
    }
}
#[async_trait]
impl ReverseTunnelResponderServerImpl for RtpMuxReverseTunnelResponderServer {
    async fn serve(
        self: Box<Self>,
        mut replacement_rx: loading::ReplaceConnHandlerRx<ReverseTunnelResponderHandler>,
    ) -> AnyResult {
        let handler = Arc::new(std::sync::RwLock::new(Arc::new(self.handler)));
        let handler_for_session = Arc::clone(&handler);
        let session_spawner = self.session_spawner.clone();
        let rtp_session_spawner = ::rtp_mux::SessionSpawner::new({
            let session_spawner = session_spawner.clone();
            move |session| {
                if let Err(error) = session_spawner.try_spawn(async move {
                    session.await;
                    Ok(())
                }) {
                    common::session::log_rejection("revtun_rtp_mux", error);
                }
            }
        });
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let serving = self.server.serve_sessions_with_shutdown(
            rtp_session_spawner,
            move |session| {
                let handler = handler_for_session.read().unwrap().clone();
                let session_spawner = session_spawner.clone();
                if let Err(error) = session_spawner.try_spawn(async move {
                    if let Err(error) = handle_rtp_session(handler, session).await {
                        warn!(?error, "RTP reverse tunnel session failed");
                    }
                    Ok(())
                }) {
                    common::session::log_rejection("revtun_rtp_session", error);
                }
            },
            shutdown_rx,
        );
        tokio::pin!(serving);
        loop {
            tokio::select! {
                result = &mut serving => return result.map_err(Into::into),
                replacement = replacement_rx.recv() => {
                    match replacement {
                        Ok(new_handler) => {
                            *handler.write().unwrap() = new_handler;
                        }
                        Err(_) => {
                            shutdown.send_replace(true);
                            return serving.await.map_err(Into::into);
                        }
                    }
                }
            }
        }
    }
}

async fn handle_rtp_session(
    handler: Arc<ReverseTunnelResponderHandler>,
    session: ::rtp_mux::BidirectionalSession,
) -> Result<(), ReverseTunnelSessionError> {
    let (opener, mut accepter, addr, mut driver) = session.into_parts();
    let (reader, writer, _) = accepter
        .accept()
        .await
        .map_err(|_| ReverseTunnelSessionError::Closed)?;
    let mut registration = tokio_chacha20::stream::DuplexStream::new(reader, writer);
    let name = handler.register(&mut registration).await?;
    drop(registration);
    drop(accepter);
    let addr: SocketAddrPair = addr.into();
    let opener: Arc<dyn ReverseTunnelStreamOpener> = Arc::new(RtpMuxOpener { inner: opener });
    let _guard = handler.register_session(
        REVERSE_TUNNEL_RTP_PROTOCOL,
        name,
        opener,
        addr,
        Instant::now(),
    );
    let error = (&mut driver).await;
    Err(ReverseTunnelSessionError::Mux(format!("{error:?}")))
}

#[derive(Debug)]
struct RtpMuxOpener {
    inner: mux::DualStreamOpener,
}
#[async_trait]
impl ReverseTunnelStreamOpener for RtpMuxOpener {
    async fn open(&self) -> io::Result<(mux::StreamReader, mux::StreamWriter)> {
        let (reader, writer) = self
            .inner
            .open(::rtp_mux::LaneClass::Interactive)
            .await
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        Ok((reader, writer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_tunnel_rtp_mux_paths_use_the_process_cc_hub() {
        let process_hub = super::super::process_cc_hub();
        assert!(Arc::ptr_eq(&initiator_cc_hub(), &process_hub));
        assert!(Arc::ptr_eq(&responder_cc_hub(), &process_hub));
        let initiator = initiator_connector_config(Arc::new(|peer| peer), None, false, 123);
        assert!(initiator.cc_link.is_some());
        let responder = responder_server_config(None, false, None);
        assert!(responder.cc_link.is_some());
    }

    #[test]
    fn reverse_tunnel_rtp_mux_responder_identity_has_each_port_once() {
        let header_key = ConfigBuilder("aGVsbG8".to_owned());
        let ports = RtpMuxPorts::new(7000, 123).unwrap();
        let addr = parse_rtpmux_host("127.0.0.1", ports, false).unwrap();
        let transport = RtpMuxReverseTunnelResponderTransport::new(addr, header_key, false, ports);
        let identity = transport.responder_identity();
        assert_eq!(identity.as_ref(), "rtpmux://127.0.0.1:7000/123");
        assert!(!identity.contains("/123/123"));
        let other_ports = RtpMuxPorts::new(7000, 124).unwrap();
        let other_addr = parse_rtpmux_host("127.0.0.1", other_ports, false).unwrap();
        let other = RtpMuxReverseTunnelResponderTransport::new(
            other_addr,
            ConfigBuilder("aGVsbG8".to_owned()),
            false,
            other_ports,
        );
        assert_ne!(identity, other.responder_identity());
    }
}
