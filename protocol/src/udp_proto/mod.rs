use common::{addr::InternetAddr, proxy_runtime::addr::RouteAddr};

pub const UDP_PROTOCOL: &str = "udp";
pub const UDP_BLOCK_NAME: &str = UDP_PROTOCOL;

pub fn route_addr(address: InternetAddr) -> RouteAddr {
    RouteAddr::from_parts(UDP_PROTOCOL, address)
}

pub mod access_server;
pub mod proxy_server;

pub struct UdpHopSpec;
impl crate::route::HopProtocolSpec for UdpHopSpec {
    fn block_name(&self) -> &'static str {
        UDP_BLOCK_NAME
    }
    fn parse(
        &self,
        block: serde_json::Value,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        let seed: crate::route::PlainHopSeed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = crate::route::parse_plain_address(UDP_PROTOCOL, &seed.address)?;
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

#[derive(Debug)]
pub struct UdpTracer {
    pool: std::sync::Arc<primitive::arena::obj_pool::ArcObjPool<bytes::BytesMut>>,
    context: common::proxy_runtime::context::UdpRuntime,
}
impl UdpTracer {
    pub fn new(context: common::proxy_runtime::context::UdpRuntime) -> Self {
        let pool = primitive::arena::obj_pool::ArcObjPool::new(
            None,
            std::num::NonZeroUsize::new(1).unwrap(),
            || bytes::BytesMut::with_capacity(common::udp_runtime::PACKET_BUFFER_LENGTH),
            |buf| buf.clear(),
        );
        Self {
            pool: std::sync::Arc::new(pool),
            context,
        }
    }
}
impl<H: common::route::RouteHop> common::route::ProbeRtt<H> for UdpTracer {
    fn probe_kind(&self) -> &'static str {
        UDP_PROTOCOL
    }
    fn probe_rtt(
        &self,
        chain: &[H],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = common::route::ProbeOutcome> + Send>>
    {
        let pool = self.pool.clone();
        let context = self.context.clone();
        let chain: Vec<H> = chain.to_vec();
        Box::pin(async move {
            let mut pkt_buf = pool.take();
            let outcome =
                match common::proxy_runtime::client::udp::probe_rtt(&mut pkt_buf, &chain, &context)
                    .await
                {
                    Ok((rtt, epilog)) => common::route::ProbeOutcome {
                        rtt: Ok(rtt),
                        epilog: epilog.fut,
                    },
                    Err(error) => common::route::ProbeOutcome {
                        rtt: Err(error.into()),
                        epilog: None,
                    },
                };
            pool.put(pkt_buf);
            outcome
        })
    }
}

/// Concrete mux UDP-flow adapter: owns the UDP protocol handler behind the
/// shared mux abstraction.
#[async_trait::async_trait]
impl crate::mux_contract::MuxUdpFlowHandler
    for common::proxy_runtime::conn_handler::udp::UdpProxyConnHandler
{
    async fn handle_udp_flow(
        &self,
        reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        writer: Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
        addr: crate::mux_contract::SocketAddrPair,
    ) -> common::error::AnyResult {
        let connection = common::proxy_runtime::connect::udp::UdpConnection::mux_io(
            reader,
            writer,
            addr.local_addr,
            addr.peer_addr,
        );
        let (reader, writer) = connection.into_split();
        self.handle_tunnel_flow(reader, writer, addr.peer_addr)
            .await?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MuxUdpBuildError {
    #[error("HeaderCrypto: {0}")]
    HeaderCrypto(String),
    #[error("PayloadCrypto: {0}")]
    PayloadCrypto(String),
}

pub fn build_mux_udp_handler(
    header_key: tokio_chacha20::config::ConfigBuilder,
    payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
    udp_context: common::proxy_runtime::context::UdpRuntime,
    allow_loopback: bool,
) -> Result<Box<dyn crate::mux_contract::MuxUdpFlowHandler>, MuxUdpBuildError> {
    let header_crypto = header_key
        .build()
        .map_err(|e| MuxUdpBuildError::HeaderCrypto(e.source.to_string()))?;
    let payload_crypto = match payload_key {
        Some(key) => Some(
            key.build()
                .map_err(|e| MuxUdpBuildError::PayloadCrypto(e.source.to_string()))?,
        ),
        None => None,
    };
    let handler = common::proxy_runtime::conn_handler::udp::UdpProxyConnHandler::new(
        header_crypto,
        payload_crypto,
        udp_context,
        allow_loopback,
        common::proxy_runtime::conn_handler::SpeedLimit::UNLIMITED,
    );
    Ok(Box::new(handler))
}

/// The UDP protocol module's implementation of the mux proxy-handler
/// assembly seam.
pub struct UdpMuxProxyAssembler;
impl crate::mux_contract::sealed::Sealed for UdpMuxProxyAssembler {}
impl crate::mux_contract::MuxUdpProxyAssembler for UdpMuxProxyAssembler {
    fn assemble(
        &self,
        stream: common::proxy_runtime::conn_handler::stream::StreamProxyConnHandler,
        header_key: tokio_chacha20::config::ConfigBuilder,
        payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
        udp_context: common::proxy_runtime::context::UdpRuntime,
        allow_loopback: bool,
    ) -> Result<crate::mux_contract::MuxProxyHandler, crate::mux_contract::MuxUdpAssemblyError>
    {
        let udp = build_mux_udp_handler(header_key, payload_key, udp_context, allow_loopback)
            .map_err(|error| match error {
                MuxUdpBuildError::HeaderCrypto(message) => {
                    crate::mux_contract::MuxUdpAssemblyError::HeaderCrypto(message)
                }
                MuxUdpBuildError::PayloadCrypto(message) => {
                    crate::mux_contract::MuxUdpAssemblyError::PayloadCrypto(message)
                }
            })?;
        Ok(crate::mux_contract::MuxProxyHandler { stream, udp })
    }
}
