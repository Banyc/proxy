use std::{collections::HashMap, fmt, sync::Arc};

use common::{
    addr::InternetAddr,
    proxy_runtime::{addr::RouteAddr, connect::stream::StreamObfuscation},
    route::RouteHop,
};
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A protocol-owned hop parser. Each protocol module implements this next to
/// its own config schema, address parsing, and dial-parameter codec.
pub trait HopProtocolSpec: Send + Sync {
    fn block_name(&self) -> &'static str;
    fn parse(&self, block: serde_json::Value) -> Result<ParsedHop, HopConfigBuildError>;
}

pub struct ParsedHop {
    pub address: RouteAddr,
    pub auth: HopAuthConfig,
    pub stream_obfuscation: StreamObfuscation,
}

#[derive(Debug, Clone, Serialize)]
pub struct HopAuthConfig {
    pub header_crypto: tokio_chacha20::config::Config,
    pub payload_crypto: Option<tokio_chacha20::config::Config>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HopConfig {
    /// The conn's name, kept from the config key (or an inline `name`
    /// field) so logs can print it instead of the raw address.
    pub name: Option<Arc<str>>,
    pub address: RouteAddr,
    pub auth: HopAuthConfig,
    pub stream_obfuscation: StreamObfuscation,
}
impl HopConfig {
    pub fn from_parts(
        name: Option<Arc<str>>,
        address: RouteAddr,
        auth: HopAuthConfig,
        stream_obfuscation: StreamObfuscation,
    ) -> Self {
        Self {
            name,
            address,
            auth,
            stream_obfuscation,
        }
    }

    pub fn stream_obfuscation(&self) -> StreamObfuscation {
        self.stream_obfuscation.clone()
    }

    pub fn header_crypto(&self) -> &tokio_chacha20::config::Config {
        &self.auth.header_crypto
    }

    pub fn payload_crypto(&self) -> Option<&tokio_chacha20::config::Config> {
        self.auth.payload_crypto.as_ref()
    }

    pub fn with_payload_crypto(
        mut self,
        payload_crypto: Option<tokio_chacha20::config::Config>,
    ) -> Self {
        self.auth.payload_crypto = payload_crypto;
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

/// Shared seed for the simple transports: the protocol block owns the
/// endpoint address and its auth keys.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlainHopSeed {
    pub address: String,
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

fn spec_for_block(block: &str) -> Option<&'static dyn HopProtocolSpec> {
    PROTOCOL_SPECS
        .iter()
        .copied()
        .find(|spec| spec.block_name() == block)
}

impl<'de> Deserialize<'de> for HopConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let seed = HopConfigSeed::deserialize(deserializer)?;
        if seed.blocks.len() != 1 {
            return Err(D::Error::custom(format!(
                "hop requires exactly one protocol block, found {}",
                if seed.blocks.is_empty() {
                    "none".to_string()
                } else {
                    seed.blocks.keys().cloned().collect::<Vec<_>>().join(", ")
                }
            )));
        }
        let (found, block) = seed.blocks.into_iter().next().unwrap();
        let spec = spec_for_block(&found).ok_or_else(|| {
            D::Error::custom(HopConfigBuildError::UnsupportedProtocol(Arc::from(found)))
        })?;
        let parsed = spec.parse(block).map_err(D::Error::custom)?;
        Ok(HopConfig {
            name: seed.name,
            address: parsed.address,
            auth: parsed.auth,
            stream_obfuscation: parsed.stream_obfuscation,
        })
    }
}

/// Parse a protocol-local `host:port` address for the simple transports.
/// The protocol block key already identifies the protocol, so a scheme
/// inside the block-local address is rejected.
pub fn deserialize_plain_listen_addr<'de, D>(deserializer: D) -> Result<Arc<str>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let addr = Arc::<str>::deserialize(deserializer)?;
    if addr.contains("://") {
        return Err(serde::de::Error::custom(format!(
            "listener address `{addr}` must not include a scheme"
        )));
    }
    Ok(addr)
}

pub fn parse_plain_address(
    protocol: &'static str,
    raw_address: &str,
) -> Result<RouteAddr, HopConfigBuildError> {
    let address: InternetAddr = raw_address
        .parse()
        .map_err(|_| HopConfigBuildError::InvalidAddress(raw_address.to_string()))?;
    Ok(RouteAddr::from_parts(protocol, address))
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
    #[error("{0}")]
    Protocol(String),
    #[error("invalid hop address `{0}`")]
    InvalidAddress(String),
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
    fn old_top_level_addresses_and_bad_block_shapes_are_rejected() {
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8"}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"address": "tcp://127.0.0.1:1", "udp": {"header_key": "aGVsbG8"}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"tcp": {"address": "127.0.0.1:1", "header_key": "aGVsbG8"}, "udp": {"address": "127.0.0.1:1", "header_key": "aGVsbG8"}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"nope": {"address": "127.0.0.1:1", "header_key": "aGVsbG8"}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<HopConfig>(
                r#"{"tcp": {"address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn hop_block_owns_its_address_and_keys() {
        let hop: HopConfig =
            serde_json::from_str(r#"{"tcp": {"address": "127.0.0.1:1", "header_key": "aGVsbG8"}}"#)
                .unwrap();
        assert_eq!(hop.address.protocol(), "tcp");
        assert_eq!(hop.address.display(), "tcp://127.0.0.1:1");
        assert!(serde_json::from_str::<HopConfig>(
            r#"{"tcp": {"address": "127.0.0.1:1", "header_key": "aGVsbG8", "ports": {"interactive": 1, "bulk": 2}}}"#
        )
        .is_err());
    }
}
