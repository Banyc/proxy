use std::{fmt, sync::Arc};

use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{proxy_runtime::addr::RouteAddrStr, proxy_runtime::connect::stream::StreamObfuscation};

#[derive(Debug, Clone, Serialize)]
pub struct HopAuthConfig {
    pub header_crypto: tokio_chacha20::config::Config,
    pub payload_crypto: Option<tokio_chacha20::config::Config>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RtpHopConfig {
    pub auth: HopAuthConfig,
    pub zero_nonce_prefix: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct RtpMuxHopConfig {
    pub auth: HopAuthConfig,
    pub zero_nonce_prefix: bool,
    pub bulk_port: Option<u16>,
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
    pub address: crate::proxy_runtime::addr::RouteAddr,
    pub protocol: HopProtocolConfig,
}
impl HopConfig {
    /// Build a hop from typed parts, selecting the protocol variant from the
    /// address scheme. `zero_nonce_prefix` is only accepted by `rtp`/`rtpmux`.
    pub fn new(
        name: Option<Arc<str>>,
        address: crate::proxy_runtime::addr::RouteAddr,
        header_crypto: tokio_chacha20::config::Config,
        payload_crypto: Option<tokio_chacha20::config::Config>,
    ) -> Result<Self, HopConfigBuildError> {
        Self::with_zero_nonce_prefix(name, address, header_crypto, payload_crypto, false)
    }

    pub fn with_zero_nonce_prefix(
        name: Option<Arc<str>>,
        address: crate::proxy_runtime::addr::RouteAddr,
        header_crypto: tokio_chacha20::config::Config,
        payload_crypto: Option<tokio_chacha20::config::Config>,
        zero_nonce_prefix: bool,
    ) -> Result<Self, HopConfigBuildError> {
        let auth = HopAuthConfig {
            header_crypto,
            payload_crypto,
        };
        let protocol = match address.protocol.as_ref() {
            "udp" if !zero_nonce_prefix => HopProtocolConfig::Udp(auth),
            "tcp" if !zero_nonce_prefix => HopProtocolConfig::Tcp(auth),
            "tcpmux" if !zero_nonce_prefix => HopProtocolConfig::TcpMux(auth),
            "kcp" if !zero_nonce_prefix => HopProtocolConfig::Kcp(auth),
            "mptcp" if !zero_nonce_prefix => HopProtocolConfig::Mptcp(auth),
            "rtp" => HopProtocolConfig::Rtp(RtpHopConfig {
                auth,
                zero_nonce_prefix,
            }),
            "rtpmux" => HopProtocolConfig::RtpMux(RtpMuxHopConfig {
                auth,
                zero_nonce_prefix,
                bulk_port: None,
            }),
            "revtuntcp" if !zero_nonce_prefix => HopProtocolConfig::RevTunTcp(auth),
            "revtunrtp" if !zero_nonce_prefix => HopProtocolConfig::RevTunRtp(auth),
            _ if zero_nonce_prefix => {
                return Err(HopConfigBuildError::MisplacedOption {
                    protocol: address.protocol,
                    option: "zero_nonce_prefix",
                });
            }
            _ => {
                return Err(HopConfigBuildError::UnsupportedProtocol(address.protocol));
            }
        };
        Ok(Self {
            name,
            address,
            protocol,
        })
    }

    /// The transport dial policy for this hop. Only rtp/rtp_mux hops carry an
    /// obfuscation key and nonce-prefix flag; only rtp_mux carries a bulk-port
    /// override.
    pub fn stream_obfuscation(&self) -> StreamObfuscation {
        match &self.protocol {
            HopProtocolConfig::Rtp(rtp) => {
                StreamObfuscation::new(Some(*rtp.auth.header_crypto.key()), rtp.zero_nonce_prefix)
            }
            HopProtocolConfig::RtpMux(rtp_mux) => StreamObfuscation::new(
                Some(*rtp_mux.auth.header_crypto.key()),
                rtp_mux.zero_nonce_prefix,
            )
            .with_rtp_mux_bulk_port(rtp_mux.bulk_port),
            _ => StreamObfuscation::default(),
        }
    }

    pub fn rtp_mux_bulk_port(&self) -> Option<u16> {
        match &self.protocol {
            HopProtocolConfig::RtpMux(rtp_mux) => rtp_mux.bulk_port,
            _ => None,
        }
    }

    pub fn with_rtp_mux_bulk_port(
        mut self,
        bulk_port: Option<u16>,
    ) -> Result<Self, HopConfigBuildError> {
        match &mut self.protocol {
            HopProtocolConfig::RtpMux(rtp_mux) => {
                rtp_mux.bulk_port = bulk_port;
                Ok(self)
            }
            _ => Err(HopConfigBuildError::MisplacedOption {
                protocol: self.address.protocol.clone(),
                option: "bulk_port",
            }),
        }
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
impl fmt::Display for HopConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{name}"),
            None => write!(f, "{}", self.address),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HopAuthSeed {
    header_key: String,
    payload_key: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RtpHopSeed {
    header_key: String,
    payload_key: Option<String>,
    #[serde(default)]
    zero_nonce_prefix: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RtpMuxHopSeed {
    header_key: String,
    payload_key: Option<String>,
    #[serde(default)]
    zero_nonce_prefix: bool,
    bulk_port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HopConfigSeed {
    #[serde(default)]
    name: Option<Arc<str>>,
    address: RouteAddrStr,
    tcp: Option<HopAuthSeed>,
    tcp_mux: Option<HopAuthSeed>,
    kcp: Option<HopAuthSeed>,
    mptcp: Option<HopAuthSeed>,
    rtp: Option<RtpHopSeed>,
    rtp_mux: Option<RtpMuxHopSeed>,
    udp: Option<HopAuthSeed>,
    revtun_tcp: Option<HopAuthSeed>,
    revtun_rtp: Option<HopAuthSeed>,
}

impl<'de> Deserialize<'de> for HopConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let seed = HopConfigSeed::deserialize(deserializer)?;
        let address = seed.address.0;
        let protocol_name = address.protocol.as_ref();
        let expected_block = match protocol_name {
            "udp" => "udp",
            "tcp" => "tcp",
            "tcpmux" => "tcp_mux",
            "kcp" => "kcp",
            "mptcp" => "mptcp",
            "rtp" => "rtp",
            "rtpmux" => "rtp_mux",
            "revtuntcp" => "revtun_tcp",
            "revtunrtp" => "revtun_rtp",
            other => {
                return Err(D::Error::custom(HopConfigBuildError::UnsupportedProtocol(
                    other.into(),
                )));
            }
        };
        let mut blocks: Vec<&'static str> = Vec::new();
        macro_rules! count_block {
            ($field:expr, $name:literal) => {
                if $field.is_some() {
                    blocks.push($name);
                }
            };
        }
        count_block!(seed.tcp, "tcp");
        count_block!(seed.tcp_mux, "tcp_mux");
        count_block!(seed.kcp, "kcp");
        count_block!(seed.mptcp, "mptcp");
        count_block!(seed.rtp, "rtp");
        count_block!(seed.rtp_mux, "rtp_mux");
        count_block!(seed.udp, "udp");
        count_block!(seed.revtun_tcp, "revtun_tcp");
        count_block!(seed.revtun_rtp, "revtun_rtp");
        if blocks.len() != 1 {
            return Err(D::Error::custom(format!(
                "hop address `{address}` requires exactly one protocol block, found {}",
                if blocks.is_empty() {
                    "none".to_string()
                } else {
                    blocks.join(", ")
                }
            )));
        }
        if blocks[0] != expected_block {
            return Err(D::Error::custom(HopConfigBuildError::MisplacedBlock {
                protocol: address.protocol.clone(),
                found: blocks[0],
                expected: expected_block,
            }));
        }
        fn build_auth<E: serde::de::Error>(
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
        let protocol = match blocks[0] {
            "tcp" => {
                let hop = seed.tcp.unwrap();
                HopProtocolConfig::Tcp(build_auth::<D::Error>(hop.header_key, hop.payload_key)?)
            }
            "tcp_mux" => {
                let hop = seed.tcp_mux.unwrap();
                HopProtocolConfig::TcpMux(build_auth::<D::Error>(hop.header_key, hop.payload_key)?)
            }
            "kcp" => {
                let hop = seed.kcp.unwrap();
                HopProtocolConfig::Kcp(build_auth::<D::Error>(hop.header_key, hop.payload_key)?)
            }
            "mptcp" => {
                let hop = seed.mptcp.unwrap();
                HopProtocolConfig::Mptcp(build_auth::<D::Error>(hop.header_key, hop.payload_key)?)
            }
            "udp" => {
                let hop = seed.udp.unwrap();
                HopProtocolConfig::Udp(build_auth::<D::Error>(hop.header_key, hop.payload_key)?)
            }
            "revtun_tcp" => {
                let hop = seed.revtun_tcp.unwrap();
                HopProtocolConfig::RevTunTcp(build_auth::<D::Error>(
                    hop.header_key,
                    hop.payload_key,
                )?)
            }
            "revtun_rtp" => {
                let hop = seed.revtun_rtp.unwrap();
                HopProtocolConfig::RevTunRtp(build_auth::<D::Error>(
                    hop.header_key,
                    hop.payload_key,
                )?)
            }
            "rtp" => {
                let rtp = seed.rtp.unwrap();
                HopProtocolConfig::Rtp(RtpHopConfig {
                    auth: build_auth::<D::Error>(rtp.header_key, rtp.payload_key)?,
                    zero_nonce_prefix: rtp.zero_nonce_prefix,
                })
            }
            "rtp_mux" => {
                let rtp_mux = seed.rtp_mux.unwrap();
                HopProtocolConfig::RtpMux(RtpMuxHopConfig {
                    auth: build_auth::<D::Error>(rtp_mux.header_key, rtp_mux.payload_key)?,
                    zero_nonce_prefix: rtp_mux.zero_nonce_prefix,
                    bulk_port: rtp_mux.bulk_port,
                })
            }
            other => {
                return Err(D::Error::custom(format!(
                    "internal: unknown hop block `{other}`"
                )));
            }
        };
        Ok(HopConfig {
            name: seed.name,
            address,
            protocol,
        })
    }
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
        found: &'static str,
        expected: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    const BAD_KEY: &str = "c2VjcmV0LXByb3h5LWtleQ!!";
    fn build(header: &str, payload: &str) -> String {
        let src = format!(
            r#"{{"address": "tcp://127.0.0.1:1", "tcp": {{"header_key": "{header}", "payload_key": "{payload}"}}}}"#
        );
        let e = serde_json::from_str::<HopConfig>(&src).unwrap_err();
        format!("{e}")
    }
    fn conn(src: &str) -> HopConfig {
        serde_json::from_str(src).unwrap()
    }
    #[test]
    fn a_key_that_fails_to_decode_is_not_repeated_back_into_the_log() {
        let e = build(BAD_KEY, "aGVsbG8");
        assert!(!e.contains("c2VjcmV0"), "{e}");
    }
    #[test]
    fn a_bad_payload_key_is_not_reported_as_a_bad_header_key() {
        let e = build("aGVsbG8", BAD_KEY);
        assert!(e.contains("PayloadCrypto"), "{e}");
        assert!(!e.contains("HeaderCrypto"), "{e}");
    }
    #[test]
    fn zero_nonce_prefix_defaults_false_and_is_opt_in_only_for_rtp_mux() {
        let default =
            conn(r#"{"address": "rtpmux://127.0.0.1:1", "rtp_mux": {"header_key": "aGVsbG8"}}"#);
        assert!(
            !matches!(&default.protocol, HopProtocolConfig::RtpMux(rtp) if rtp.zero_nonce_prefix)
        );
        let opted = conn(
            r#"{"address": "rtpmux://127.0.0.1:1", "rtp_mux": {"header_key": "aGVsbG8", "zero_nonce_prefix": true}}"#,
        );
        assert!(matches!(&opted.protocol, HopProtocolConfig::RtpMux(rtp) if rtp.zero_nonce_prefix));
        assert!(opted.stream_obfuscation().zero_nonce_prefix);
        assert_eq!(
            opted.stream_obfuscation().key,
            Some(*opted.header_crypto().key())
        );
        let misplaced = serde_json::from_str::<HopConfig>(
            r#"{"address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8", "zero_nonce_prefix": true}}"#,
        );
        assert!(misplaced.is_err(), "tcp must reject the rtp_mux option");
    }
    #[test]
    fn rtp_mux_hop_owns_its_bulk_port_and_other_protocols_reject_it() {
        let hop = conn(
            r#"{"address": "rtpmux://127.0.0.1:1", "rtp_mux": {"header_key": "aGVsbG8", "bulk_port": 123}}"#,
        );
        assert_eq!(hop.rtp_mux_bulk_port(), Some(123));
        assert_eq!(hop.stream_obfuscation().rtp_mux_bulk_port, Some(123));
        let adjacent =
            conn(r#"{"address": "rtpmux://127.0.0.1:1", "rtp_mux": {"header_key": "aGVsbG8"}}"#);
        assert_eq!(adjacent.rtp_mux_bulk_port(), None);
        assert_eq!(adjacent.stream_obfuscation().rtp_mux_bulk_port, None);
        for wrong in [
            r#"{"address": "rtp://127.0.0.1:1", "rtp": {"header_key": "aGVsbG8", "bulk_port": 123}}"#,
            r#"{"address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8", "bulk_port": 123}}"#,
        ] {
            assert!(
                serde_json::from_str::<HopConfig>(wrong).is_err(),
                "only rtp_mux accepts bulk_port: {wrong}"
            );
        }
    }

    #[test]
    fn a_hop_rejects_a_mismatched_or_missing_protocol_block() {
        let old_flat = serde_json::from_str::<HopConfig>(
            r#"{"address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}"#,
        );
        assert!(old_flat.is_err(), "old flat hop keys must be rejected");
        let missing = serde_json::from_str::<HopConfig>(r#"{"address": "tcp://127.0.0.1:1"}"#);
        assert!(missing.is_err(), "missing protocol block must be rejected");
        let mismatch = serde_json::from_str::<HopConfig>(
            r#"{"address": "tcp://127.0.0.1:1", "rtp_mux": {"header_key": "aGVsbG8"}}"#,
        );
        let message = mismatch.unwrap_err().to_string();
        assert!(message.contains("tcp"), "{message}");
        assert!(message.contains("rtp_mux"), "{message}");
    }
    #[test]
    fn a_conn_definition_name_is_optional() {
        let named = conn(
            r#"{"name": "tcp1", "address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8"}}"#,
        );
        assert_eq!(named.name.as_deref(), Some("tcp1"));
        let unnamed = conn(r#"{"address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8"}}"#);
        assert_eq!(unnamed.name, None);
    }
    #[test]
    fn a_named_conn_prints_its_name_and_an_unnamed_one_its_address() {
        let named = conn(
            r#"{"name": "tcp1", "address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8"}}"#,
        );
        assert_eq!(named.to_string(), "tcp1");
        let unnamed = conn(r#"{"address": "tcp://127.0.0.1:1", "tcp": {"header_key": "aGVsbG8"}}"#);
        assert_eq!(unnamed.to_string(), "tcp://127.0.0.1:1");
    }
}
