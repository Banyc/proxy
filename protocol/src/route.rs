use std::{collections::HashMap, fmt, str::FromStr, sync::Arc};

use common::{
    proxy_runtime::{addr::RouteAddr, connect::stream::StreamObfuscation},
    route::RouteHop,
};
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::stream_proto::streams::rtp::RtpHopConfig;
use crate::stream_proto::streams::rtp_mux::{RtpMuxHopConfig, RtpMuxPorts};

/// A protocol-owned hop parser. Each protocol module implements this next to
/// its own config schema, address parsing, and dial-parameter codec.
pub trait HopProtocolSpec: Send + Sync {
    fn scheme(&self) -> &'static str;
    fn block_name(&self) -> &'static str;
    fn parse(
        &self,
        block: serde_json::Value,
        host_part: &str,
        raw_address: &str,
    ) -> Result<ParsedHop, HopConfigBuildError>;
}

pub struct ParsedHop {
    pub address: RouteAddr,
    pub protocol: HopProtocolConfig,
    pub stream_obfuscation: StreamObfuscation,
}

#[derive(Debug, Clone, Serialize)]
pub struct HopAuthConfig {
    pub header_crypto: tokio_chacha20::config::Config,
    pub payload_crypto: Option<tokio_chacha20::config::Config>,
}

/// Protocol-owned per-hop configuration. The address scheme chooses exactly
/// one variant, so an option for one transport is never accepted on another.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HopProtocolConfig {
    Udp(HopAuthConfig),
    Tcp(HopAuthConfig),
    TcpMux(HopAuthConfig),
    Kcp(HopAuthConfig),
    Mptcp(HopAuthConfig),
    Rtp(RtpHopConfig),
    RtpMux(RtpMuxHopConfig),
    RevTunTcp(HopAuthConfig),
    RevTunRtp(HopAuthConfig),
}

impl HopProtocolConfig {
    pub fn auth(&self) -> &HopAuthConfig {
        match self {
            Self::Udp(auth)
            | Self::Tcp(auth)
            | Self::TcpMux(auth)
            | Self::Kcp(auth)
            | Self::Mptcp(auth)
            | Self::RevTunTcp(auth)
            | Self::RevTunRtp(auth) => auth,
            Self::Rtp(rtp) => &rtp.auth,
            Self::RtpMux(rtp_mux) => &rtp_mux.auth,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HopConfig {
    /// The conn's name, kept from the config key (or an inline `name`
    /// field) so logs can print it instead of the raw address.
    pub name: Option<Arc<str>>,
    pub address: RouteAddr,
    pub protocol: HopProtocolConfig,
    pub stream_obfuscation: StreamObfuscation,
}
impl HopConfig {
    pub fn from_parts(
        name: Option<Arc<str>>,
        address: RouteAddr,
        protocol: HopProtocolConfig,
        stream_obfuscation: StreamObfuscation,
    ) -> Self {
        Self {
            name,
            address,
            protocol,
            stream_obfuscation,
        }
    }

    pub fn stream_obfuscation(&self) -> StreamObfuscation {
        self.stream_obfuscation.clone()
    }

    pub fn rtp_mux_ports(&self) -> Option<RtpMuxPorts> {
        match &self.protocol {
            HopProtocolConfig::RtpMux(rtp_mux) => Some(rtp_mux.ports),
            _ => None,
        }
    }

    pub fn rtp_mux_bulk_port(&self) -> Option<u16> {
        self.rtp_mux_ports().map(RtpMuxPorts::bulk_port)
    }

    pub fn header_crypto(&self) -> &tokio_chacha20::config::Config {
        &self.protocol.auth().header_crypto
    }

    pub fn payload_crypto(&self) -> Option<&tokio_chacha20::config::Config> {
        self.protocol.auth().payload_crypto.as_ref()
    }

    pub fn with_payload_crypto(
        mut self,
        payload_crypto: Option<tokio_chacha20::config::Config>,
    ) -> Self {
        let auth = match &mut self.protocol {
            HopProtocolConfig::Udp(auth)
            | HopProtocolConfig::Tcp(auth)
            | HopProtocolConfig::TcpMux(auth)
            | HopProtocolConfig::Kcp(auth)
            | HopProtocolConfig::Mptcp(auth)
            | HopProtocolConfig::RevTunTcp(auth)
            | HopProtocolConfig::RevTunRtp(auth) => auth,
            HopProtocolConfig::Rtp(rtp) => &mut rtp.auth,
            HopProtocolConfig::RtpMux(rtp_mux) => &mut rtp_mux.auth,
        };
        auth.payload_crypto = payload_crypto;
        self
    }
}
impl RouteHop for HopConfig {
    fn name(&self) -> Option<&Arc<str>> {
        self.name.as_ref()
    }
    fn address(&self) -> &RouteAddr {
        &self.address
    }
    fn header_crypto(&self) -> &tokio_chacha20::config::Config {
        self.header_crypto()
    }
    fn payload_crypto(&self) -> Option<&tokio_chacha20::config::Config> {
        self.payload_crypto()
    }
    fn stream_obfuscation(&self) -> StreamObfuscation {
        self.stream_obfuscation.clone()
    }
    fn set_name(&mut self, name: Arc<str>) {
        self.name = Some(name);
    }
}
impl fmt::Display for HopConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{name}"),
            None => write!(f, "{}", self.address),
        }
    }
}

/// Shared auth-block seed used by the simple transports. Protocol modules
/// deserialize their own block into this shape and build their own variant.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HopAuthSeed {
    pub header_key: String,
    pub payload_key: Option<String>,
}
pub fn build_auth<E: serde::de::Error>(
    header_key: String,
    payload_key: Option<String>,
) -> Result<HopAuthConfig, E> {
    let header_crypto = tokio_chacha20::config::ConfigBuilder(header_key)
        .build()
        .map_err(|e| E::custom(HopConfigBuildError::HeaderCrypto(e.source.to_string())))?;
    let payload_crypto = payload_key
        .map(|p| tokio_chacha20::config::ConfigBuilder(p).build())
        .transpose()
        .map_err(|e| E::custom(HopConfigBuildError::PayloadCrypto(e.source.to_string())))?;
    Ok(HopAuthConfig {
        header_crypto,
        payload_crypto,
    })
}

#[derive(Deserialize)]
struct HopConfigSeed {
    #[serde(default)]
    name: Option<Arc<str>>,
    address: String,
    #[serde(flatten)]
    blocks: HashMap<String, serde_json::Value>,
}

static PROTOCOL_SPECS: &[&dyn HopProtocolSpec] = &[
    &crate::stream_proto::streams::tcp::TcpHopSpec,
    &crate::stream_proto::streams::tcp_mux::TcpMuxHopSpec,
    &crate::stream_proto::streams::kcp::KcpHopSpec,
    &crate::stream_proto::streams::mptcp::MptcpHopSpec,
    &crate::stream_proto::streams::rtp::RtpHopSpec,
    &crate::stream_proto::streams::rtp_mux::RtpMuxHopSpec,
    &crate::udp_proto::UdpHopSpec,
    &crate::reverse_tunnel::RevTunTcpHopSpec,
    &crate::reverse_tunnel::RevTunRtpHopSpec,
];

fn spec_for_scheme(scheme: &str) -> Option<&'static dyn HopProtocolSpec> {
    PROTOCOL_SPECS
        .iter()
        .copied()
        .find(|spec| spec.scheme() == scheme)
}

impl<'de> Deserialize<'de> for HopConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let seed = HopConfigSeed::deserialize(deserializer)?;
        let raw_address = seed.address.clone();
        let (scheme, host_part) = raw_address
            .split_once("://")
            .map(|(scheme, rest)| (scheme, rest))
            .unwrap_or(("udp", raw_address.as_str()));
        let spec = spec_for_scheme(scheme).ok_or_else(|| {
            D::Error::custom(HopConfigBuildError::UnsupportedProtocol(scheme.into()))
        })?;
        if seed.blocks.len() != 1 {
            return Err(D::Error::custom(format!(
                "hop address `{raw_address}` requires exactly one protocol block, found {}",
                if seed.blocks.is_empty() {
                    "none".to_string()
                } else {
                    seed.blocks.keys().cloned().collect::<Vec<_>>().join(", ")
                }
            )));
        }
        let (found, block) = seed.blocks.into_iter().next().unwrap();
        if found != spec.block_name() {
            return Err(D::Error::custom(HopConfigBuildError::MisplacedBlock {
                protocol: Arc::from(scheme),
                found,
                expected: spec.block_name(),
            }));
        }
        let parsed = spec
            .parse(block, host_part, &raw_address)
            .map_err(D::Error::custom)?;
        Ok(HopConfig {
            name: seed.name,
            address: parsed.address,
            protocol: parsed.protocol,
            stream_obfuscation: parsed.stream_obfuscation,
        })
    }
}

/// Parse a plain `scheme://host:port` address for the simple transports.
pub fn parse_plain_address(raw_address: &str) -> Result<RouteAddr, HopConfigBuildError> {
    RouteAddr::from_str(raw_address)
        .map_err(|_| HopConfigBuildError::InvalidAddress(raw_address.to_string()))
}

#[derive(Debug, Error)]
pub enum HopConfigBuildError {
    #[error("HeaderCrypto: {0}")]
    HeaderCrypto(String),
    #[error("PayloadCrypto: {0}")]
    PayloadCrypto(String),
    #[error("unsupported hop protocol `{0}`")]
    UnsupportedProtocol(Arc<str>),
    #[error("protocol `{protocol}` does not accept `{option}`")]
    MisplacedOption {
        protocol: Arc<str>,
        option: &'static str,
    },
    #[error("hop address uses protocol `{protocol}`; expected block `{expected}`, found `{found}`")]
    MisplacedBlock {
        protocol: Arc<str>,
        found: String,
        expected: &'static str,
    },
    #[error("rtpmux hop requires explicit interactive and bulk ports in rtp_mux.ports")]
    RtpMuxPortsRequired,
    #[error("rtpmux address `{0}` must not include a port; put both ports in rtp_mux.ports")]
    RtpMuxPortInAddress(String),
    #[error("invalid rtpmux host address `{0}`")]
    InvalidRtpMuxAddress(String),
    #[error("invalid reverse tunnel name: {0}")]
    InvalidReverseTunnelName(String),
    #[error("invalid hop address `{0}`")]
    InvalidAddress(String),
    #[error(
        "rtpmux address port {address_port} must equal rtp_mux.ports.interactive {interactive_port}"
    )]
    RtpMuxInteractivePortMismatch {
        address_port: u16,
        interactive_port: u16,
    },
}

pub type RouteChain = [HopConfig];
pub type WeightedRouteChain = common::route::WeightedRouteChain<HopConfig>;
pub type WeightedRouteChainBuilder = common::route::WeightedRouteChainBuilder<HopConfig>;
pub type RouteSelector = common::route::RouteSelector<HopConfig>;
pub type RouteSelectorBuilder = common::route::RouteSelectorBuilder<HopConfig>;
pub type RouteTable = common::route::RouteTable<HopConfig>;
pub type RouteTableBuilder = common::route::RouteTableBuilder<HopConfig>;
pub type RouteAction = common::route::RouteAction<HopConfig>;
pub type RouteTableEntry = common::route::RouteTableEntry<HopConfig>;
pub type Registries<'a> = common::route::Registries<'a, HopConfig>;
pub type PoolBuilder = common::stream_runtime::pool::PoolBuilder<HopConfig>;
pub type StreamPoolBuilder = common::stream_runtime::pool::PoolBuilder<HopConfig>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_protocols_missing_blocks_and_mismatched_blocks_are_rejected() {
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"address": "nope://127.0.0.1:1", "nope": {"header_key": "aGVsbG8"}}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<HopConfig>(r#"{"address": "tcp://127.0.0.1:1"}"#).is_err());
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"address": "tcp://127.0.0.1:1", "udp": {"header_key": "aGVsbG8"}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}"#
            )
            .is_err()
        );
    }
}
