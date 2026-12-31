use common::addr::InternetAddr;
use common::proxy_runtime::addr::{RouteAddr, RouteAddrKind, RouteAddrParams};
pub const RTP_MUX_PROTOCOL: &str = "rtpmux";
pub const RTP_MUX_BLOCK_NAME: &str = "rtp_mux";

use common::{
    loading,
    proxy_runtime::{
        conn_handler::{
            ListenerBindError,
            stream::{StreamProxyConnHandlerBuilder, StreamProxyServerBuildError},
        },
        context::{Runtime, UdpRuntime},
    },
    session::SessionSpawner,
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    num::NonZeroU16,
    sync::{Arc, OnceLock},
};
use thiserror::Error;
mod connector;
pub mod reverse_tunnel;
mod server;
pub use super::mux::{ConnectorDriverError, MuxConnectorDriver};
use crate::stream_proto::streams::mux::MuxProxyHandler;
pub use connector::{RtpMuxConnector, STREAM_SPEC};
pub use server::{RtpMuxServer, ServeError};

static PROCESS_CC_HUB: OnceLock<Arc<rtp::cc::CcSignalHub>> = OnceLock::new();

/// The process-scoped congestion-signalling hub shared by every rtp_mux
/// connector and server in this process.
pub fn process_cc_hub() -> Arc<rtp::cc::CcSignalHub> {
    PROCESS_CC_HUB
        .get_or_init(|| Arc::new(rtp::cc::CcSignalHub::new()))
        .clone()
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtpMuxListenerProtocolConfig {
    pub listen_host: Arc<str>,
    pub header_key: tokio_chacha20::config::ConfigBuilder,
    pub payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
    pub ports: RtpMuxPorts,
    /// Eight-zero-byte obfuscation nonce prefix for this listener.
    #[serde(default)]
    pub zero_nonce_prefix: bool,
}
#[derive(Debug, Clone)]
pub struct RtpMuxProxyServerConfig {
    pub allow_loopback: bool,
    pub speed_limit: Option<f64>,
    pub rtp_mux: RtpMuxListenerProtocolConfig,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RtpMuxProxyServerConfigSeed {
    #[serde(default)]
    allow_loopback: bool,
    #[serde(default)]
    speed_limit: Option<f64>,
    rtp_mux: RtpMuxListenerProtocolConfig,
}
impl<'de> Deserialize<'de> for RtpMuxProxyServerConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let seed = RtpMuxProxyServerConfigSeed::deserialize(deserializer)?;
        validate_host_only(&seed.rtp_mux.listen_host).map_err(D::Error::custom)?;
        Ok(Self {
            allow_loopback: seed.allow_loopback,
            speed_limit: seed.speed_limit,
            rtp_mux: seed.rtp_mux,
        })
    }
}
impl RtpMuxProxyServerConfig {
    pub fn into_builder(self, runtime: Runtime) -> RtpMuxProxyServerBuilder {
        let listen_label: Arc<str> = Arc::from(format!(
            "{}:{}/{}",
            self.rtp_mux.listen_host,
            self.rtp_mux.ports.interactive_port(),
            self.rtp_mux.ports.bulk_port()
        ));
        let zero_nonce_prefix = self.rtp_mux.zero_nonce_prefix;
        let ports = self.rtp_mux.ports;
        let inner = StreamProxyConnHandlerBuilder::from_parts(
            self.rtp_mux.header_key,
            self.rtp_mux.payload_key,
            self.allow_loopback,
            self.speed_limit,
            runtime.stream,
            listen_label.clone(),
        );
        RtpMuxProxyServerBuilder {
            listen_host: self.rtp_mux.listen_host,
            listen_label,
            ports,
            zero_nonce_prefix,
            inner,
            udp_context: runtime.udp,
            cc_link: process_cc_hub(),
        }
    }
}
#[derive(Debug, Clone)]
pub struct RtpMuxProxyServerBuilder {
    pub listen_host: Arc<str>,
    pub listen_label: Arc<str>,
    pub ports: RtpMuxPorts,
    pub zero_nonce_prefix: bool,
    pub inner: StreamProxyConnHandlerBuilder,
    pub udp_context: UdpRuntime,
    /// The process-level per-egress-path congestion-signalling router, shared
    /// with the connector table.
    pub cc_link: Arc<rtp::cc::CcSignalHub>,
}
impl loading::Build for RtpMuxProxyServerBuilder {
    type ConnHandler = MuxProxyHandler;
    type Server = RtpMuxServer<Self::ConnHandler>;
    type Err = RtpMuxProxyServerBuildError;
    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_host = self.listen_host.clone();
        let ports = self.ports;
        let zero_nonce_prefix = self.zero_nonce_prefix;
        let session_spawner = self.inner.stream_context.session_spawner.clone();
        let cc_link = self.cc_link.clone();
        let handler = self.build_conn_handler()?;
        build_rtp_mux_proxy_server(
            listen_host.as_ref(),
            ports,
            zero_nonce_prefix,
            handler,
            session_spawner,
            cc_link,
        )
        .await
        .map_err(Into::into)
    }
    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        let stream = self
            .inner
            .clone()
            .build()
            .map_err(RtpMuxProxyServerBuildError::Hook)?;
        let udp = crate::udp_proto::build_mux_udp_handler(
            self.inner.header_key,
            self.inner.payload_key,
            self.udp_context,
            self.inner.allow_loopback,
        )
        .map_err(RtpMuxProxyServerBuildError::Udp)?;
        Ok(MuxProxyHandler { stream, udp })
    }
}
#[derive(Debug, Error)]
pub enum RtpMuxProxyServerBuildError {
    #[error("{0}")]
    Hook(#[from] StreamProxyServerBuildError),
    #[error("{0}")]
    Udp(#[from] crate::udp_proto::MuxUdpBuildError),
    #[error("{0}")]
    Server(#[from] ListenerBindError),
}
pub async fn build_rtp_mux_proxy_server(
    listen_host: impl AsRef<str>,
    ports: RtpMuxPorts,
    zero_nonce_prefix: bool,
    handler: MuxProxyHandler,
    session_spawner: SessionSpawner,
    cc_link: Arc<rtp::cc::CcSignalHub>,
) -> Result<RtpMuxServer<MuxProxyHandler>, ListenerBindError> {
    let host = listen_host.as_ref().trim();
    let raw_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    let interactive_addr = tokio::net::lookup_host((raw_host, ports.interactive_port()))
        .await
        .map_err(ListenerBindError)?
        .next()
        .ok_or_else(|| {
            ListenerBindError(io::Error::new(
                io::ErrorKind::InvalidInput,
                "interactive listen host resolved to no socket address",
            ))
        })?;
    let bulk_listen_addr = Some(SocketAddr::new(interactive_addr.ip(), ports.bulk_port()));
    let server = ::rtp_mux::RtpMuxServer::bind(
        interactive_addr,
        ::rtp_mux::RtpMuxServerConfig {
            obfuscation_key: Some(::rtp_mux::ObfuscationKey::from_bytes(
                *handler.stream.header_crypto().key(),
            )),
            zero_nonce_prefix,
            cc_link: Some((*cc_link).clone()),
            bulk_listen_addr,
        },
    )
    .await
    .map_err(ListenerBindError)?;
    Ok(RtpMuxServer::from_core(server, handler, session_spawner))
}

impl crate::proxy_server::ProxyServerConfigKind for RtpMuxProxyServerConfig {
    type ConnHandler = MuxProxyHandler;
    type Server = RtpMuxServer<MuxProxyHandler>;
    type Builder = RtpMuxProxyServerBuilder;
    fn into_builder(self, context: &Runtime) -> Self::Builder {
        RtpMuxProxyServerConfig::into_builder(self, context.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_config_rejects_removed_fec_option() {
        let error = serde_json::from_str::<RtpMuxProxyServerConfig>(
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 4500, "bulk": 123 }, "fec": true } }"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("fec"), "{error}");
    }

    #[test]
    fn server_config_requires_explicit_ports_and_rejects_address_ports_and_old_keys() {
        let valid = serde_json::from_str::<RtpMuxProxyServerConfig>(
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 4500, "bulk": 123 }, "zero_nonce_prefix": true } }"#,
        )
        .unwrap();
        assert!(valid.rtp_mux.zero_nonce_prefix);
        assert_eq!(valid.rtp_mux.ports.interactive_port(), 4500);
        assert_eq!(valid.rtp_mux.ports.bulk_port(), 123);
        for bad in [
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1:4500", "header_key": "aGVsbG8", "ports": { "interactive": 4500, "bulk": 123 } } }"#,
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8" } }"#,
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 0, "bulk": 123 } } }"#,
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 4500, "bulk": 4500 } } }"#,
            r#"{ "rtp_mux": { "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "ports": { "interactive": 4500, "bulk": 123 } } }"#,
            r#"{ "listen_host": "127.0.0.1", "header_key": "aGVsbG8" }"#,
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8", "bulk_port": 123 } }"#,
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 4500, "bulk": 123 }, "bulk_listen_addr": "0.0.0.0:123" } }"#,
        ] {
            assert!(
                serde_json::from_str::<RtpMuxProxyServerConfig>(bad).is_err(),
                "invalid rtp_mux listener config must be rejected: {bad}"
            );
        }
    }
}

impl loading::ReloadIdentity for RtpMuxProxyServerBuilder {
    fn reload_identity(&self) -> Arc<str> {
        Arc::from(format!(
            "{}:{}/{}",
            self.listen_host,
            self.ports.interactive_port(),
            self.ports.bulk_port()
        ))
    }
}

/// The two UDP ports an `rtp_mux` endpoint owns: the interactive lane and the
/// bulk lane. Both are required and must differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RtpMuxPorts {
    pub interactive: NonZeroU16,
    pub bulk: NonZeroU16,
}
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum RtpMuxPortsError {
    #[error("rtp_mux `{0}` port must be non-zero")]
    Zero(&'static str),
    #[error("rtp_mux interactive and bulk ports must differ, both are {0}")]
    Same(u16),
}
impl RtpMuxPorts {
    pub fn new(interactive: u16, bulk: u16) -> Result<Self, RtpMuxPortsError> {
        let interactive =
            NonZeroU16::new(interactive).ok_or(RtpMuxPortsError::Zero("interactive"))?;
        let bulk = NonZeroU16::new(bulk).ok_or(RtpMuxPortsError::Zero("bulk"))?;
        if interactive == bulk {
            return Err(RtpMuxPortsError::Same(interactive.get()));
        }
        Ok(Self { interactive, bulk })
    }
    pub fn interactive_port(self) -> u16 {
        self.interactive.get()
    }
    pub fn bulk_port(self) -> u16 {
        self.bulk.get()
    }
    pub fn addresses(self, ip: IpAddr) -> (SocketAddr, SocketAddr) {
        (
            SocketAddr::new(ip, self.interactive_port()),
            SocketAddr::new(ip, self.bulk_port()),
        )
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RtpMuxPortsSeed {
    interactive: u16,
    bulk: u16,
}
impl<'de> Deserialize<'de> for RtpMuxPorts {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let seed = RtpMuxPortsSeed::deserialize(deserializer)?;
        Self::new(seed.interactive, seed.bulk).map_err(serde::de::Error::custom)
    }
}

pub fn validate_host_only(host: &str) -> Result<(), String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("host address must not be empty".into());
    }
    let bracketed = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'));
    let raw_host = bracketed.unwrap_or(host);
    if bracketed.is_none() && raw_host.parse::<IpAddr>().is_err() && raw_host.contains(':') {
        return Err(format!(
            "host `{host}` must not include a port; specify ports separately"
        ));
    }
    Ok(())
}

pub fn encode_rtp_mux_dial_params(ports: RtpMuxPorts, zero_nonce_prefix: bool) -> RouteAddrParams {
    let mut bytes = Vec::with_capacity(5);
    bytes.push(u8::from(zero_nonce_prefix));
    bytes.extend_from_slice(&ports.interactive_port().to_be_bytes());
    bytes.extend_from_slice(&ports.bulk_port().to_be_bytes());
    RouteAddrParams::from_bytes(bytes)
}
pub fn decode_rtp_mux_dial_params(params: &RouteAddrParams) -> Option<(RtpMuxPorts, bool)> {
    let bytes = params.as_bytes();
    if bytes.len() != 5 {
        return None;
    }
    let interactive = u16::from_be_bytes([bytes[1], bytes[2]]);
    let bulk = u16::from_be_bytes([bytes[3], bytes[4]]);
    Some((RtpMuxPorts::new(interactive, bulk).ok()?, bytes[0] != 0))
}

#[derive(Debug, Error)]
pub enum RtpMuxHopBuildError {
    #[error("rtpmux address `{0}` must not include a port; put both ports in rtp_mux.ports")]
    PortInAddress(String),
    #[error("invalid rtpmux host address `{0}`")]
    InvalidHost(String),
    #[error(
        "rtpmux address port {address_port} must equal rtp_mux.ports.interactive {interactive_port}"
    )]
    InteractivePortMismatch {
        address_port: u16,
        interactive_port: u16,
    },
    #[error("protocol `{protocol}` does not accept `ports`")]
    UnexpectedProtocol { protocol: Arc<str> },
}

pub fn parse_rtpmux_host(
    host: &str,
    ports: RtpMuxPorts,
    zero_nonce_prefix: bool,
) -> Result<RouteAddr, RtpMuxHopBuildError> {
    let host = host.trim();
    if host.is_empty() {
        return Err(RtpMuxHopBuildError::InvalidHost(host.to_string()));
    }
    let bracketed = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'));
    let raw_host = bracketed.unwrap_or(host);
    if bracketed.is_none() && raw_host.parse::<IpAddr>().is_err() && raw_host.contains(':') {
        return Err(RtpMuxHopBuildError::PortInAddress(host.to_string()));
    }
    let address = InternetAddr::from_host_and_port(raw_host, ports.interactive_port())
        .map_err(|_| RtpMuxHopBuildError::InvalidHost(host.to_string()))?;
    Ok(RouteAddr::new(
        RTP_MUX_PROTOCOL,
        address.clone(),
        encode_rtp_mux_dial_params(ports, zero_nonce_prefix),
        format!("{}://{address}/{}", RTP_MUX_PROTOCOL, ports.bulk_port()),
        RouteAddrKind::Direct,
    ))
}

pub struct RtpMuxHopSpec;
impl crate::route::HopProtocolSpec for RtpMuxHopSpec {
    fn block_name(&self) -> &'static str {
        RTP_MUX_BLOCK_NAME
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
            ports: RtpMuxPorts,
        }
        let seed: Seed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = parse_rtpmux_host(&seed.address, seed.ports, seed.zero_nonce_prefix)
            .map_err(|e| crate::route::HopConfigBuildError::Protocol(e.to_string()))?;
        let stream_obfuscation = common::proxy_runtime::connect::stream::StreamObfuscation::new(
            Some(*auth.header_crypto.key()),
            encode_rtp_mux_dial_params(seed.ports, seed.zero_nonce_prefix),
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
    ports: RtpMuxPorts,
) -> Result<crate::route::HopConfig, RtpMuxHopBuildError> {
    if address.protocol() != RTP_MUX_PROTOCOL {
        return Err(RtpMuxHopBuildError::UnexpectedProtocol {
            protocol: Arc::from(address.protocol()),
        });
    }
    if address.address().port() != ports.interactive_port() {
        return Err(RtpMuxHopBuildError::InteractivePortMismatch {
            address_port: address.address().port(),
            interactive_port: ports.interactive_port(),
        });
    }
    let auth = crate::route::HopAuthConfig {
        header_crypto,
        payload_crypto,
    };
    let address = RouteAddr::new(
        RTP_MUX_PROTOCOL,
        address.address().clone(),
        encode_rtp_mux_dial_params(ports, false),
        format!(
            "{}://{}/{}",
            RTP_MUX_PROTOCOL,
            address.address(),
            ports.bulk_port()
        ),
        RouteAddrKind::Direct,
    );
    let stream_obfuscation = common::proxy_runtime::connect::stream::StreamObfuscation::new(
        Some(*auth.header_crypto.key()),
        encode_rtp_mux_dial_params(ports, false),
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

    fn conn(src: &str) -> HopConfig {
        serde_json::from_str(src).unwrap()
    }

    #[test]
    fn rtp_mux_hop_owns_its_ports_and_other_protocols_reject_them() {
        let hop = conn(
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 123}}}"#,
        );
        assert_eq!(hop.address.address().port(), 4500);
        assert_eq!(hop.address.display(), "rtpmux://127.0.0.1:4500/123");
        assert_eq!(
            decode_rtp_mux_dial_params(hop.address.params()).unwrap(),
            (RtpMuxPorts::new(4500, 123).unwrap(), false)
        );
        for bad in [
            r#"{"address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8"}, "rtp_mux": {"header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 123}}}"#,
            r#"{"address": "rtpmux://127.0.0.1", "tcp": {"header_key": "aGVsbG8"}}"#,
        ] {
            assert!(serde_json::from_str::<HopConfig>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rtp_mux_hop_rejects_old_and_malformed_port_forms() {
        for bad in [
            r#"{"rtp_mux": {"address": "rtpmux://127.0.0.1:4500","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 123}}}"#,
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 0, "bulk": 123}}}"#,
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 4500}}}"#,
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8"}}"#,
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 123}, "bulk_port": 123}}"#,
        ] {
            assert!(serde_json::from_str::<HopConfig>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn zero_nonce_prefix_is_opt_in_and_carried_in_the_route_params() {
        let default = conn(
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 123}}}"#,
        );
        assert!(
            !decode_rtp_mux_dial_params(default.address.params())
                .unwrap()
                .1
        );
        let opted = conn(
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 123}, "zero_nonce_prefix": true}}"#,
        );
        assert!(
            decode_rtp_mux_dial_params(opted.address.params())
                .unwrap()
                .1
        );
        assert!(
            decode_rtp_mux_dial_params(&opted.stream_obfuscation().route_params)
                .unwrap()
                .1
        );
    }

    #[test]
    fn host_only_forms_with_different_port_pairs_are_distinct_route_keys() {
        let first = conn(
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 123}}}"#,
        );
        let second = conn(
            r#"{"rtp_mux": {"address": "127.0.0.1","header_key": "aGVsbG8", "ports": {"interactive": 4500, "bulk": 124}}}"#,
        );
        assert_ne!(first.address, second.address);
    }

    #[test]
    fn proxy_server_builder_carries_the_process_cc_hub() {
        use ae::anti_replay::{ReplayValidator, TimeValidator};
        use common::{
            anti_replay::{VALIDATOR_CAPACITY, VALIDATOR_TIME_FRAME, VALIDATOR_UDP_WINDOW},
            connect::{ConnectorConfig, connector_config_cell},
            lifecycle::retention::RetentionActor,
            proxy_runtime::{
                connect::{stream::StreamConnectorTable, udp::UdpConnector},
                context::{Runtime, StreamRuntime, UdpRuntime},
            },
            session::SessionSpawner,
            stream_runtime::pool::StreamConnPool,
        };
        use std::collections::HashMap;
        use swap::Swap;

        let (connector_config, _updater) = connector_config_cell(ConnectorConfig::default());
        let udp_connector = Arc::new(UdpConnector::new(connector_config.clone()));
        let connector_table = Arc::new(StreamConnectorTable::new(connector_config, HashMap::new()));
        let (session_spawner, _session_rx) = SessionSpawner::channel();
        let (_retention_actor, retention) = RetentionActor::new();
        let runtime = Runtime {
            stream: StreamRuntime {
                session_table: None,
                pool: Swap::new(StreamConnPool::empty()),
                connector_table,
                replay_validator: Arc::new(ReplayValidator::new(
                    VALIDATOR_TIME_FRAME,
                    VALIDATOR_CAPACITY,
                )),
                session_spawner: session_spawner.clone(),
                retention: retention.clone(),
            },
            udp: UdpRuntime {
                session_table: None,
                time_validator: Arc::new(TimeValidator::new(VALIDATOR_UDP_WINDOW)),
                connector: udp_connector,
                session_spawner: session_spawner.clone(),
                retention,
            },
            session_spawner,
        };
        let config: RtpMuxProxyServerConfig = serde_json::from_str(
            r#"{ "rtp_mux": { "listen_host": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 4500, "bulk": 123 } } }"#,
        )
        .unwrap();
        let builder = config.into_builder(runtime);
        assert!(Arc::ptr_eq(&builder.cc_link, &process_cc_hub()));
    }

    #[test]
    fn hop_config_returns_owning_module_error_for_a_foreign_address() {
        let crypto = tokio_chacha20::config::Config::new([0x11; 32].into());
        let address = RouteAddr::from_parts(
            crate::transport::tcp::TCP_PROTOCOL,
            InternetAddr::from_host_and_port("127.0.0.1", 1).unwrap(),
        );
        let err = hop_config(
            None,
            address,
            crypto,
            None,
            RtpMuxPorts::new(4500, 123).unwrap(),
        )
        .unwrap_err();
        assert!(
            matches!(err, RtpMuxHopBuildError::UnexpectedProtocol { .. }),
            "{err:?}"
        );
    }
}
