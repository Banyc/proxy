use std::{fmt, sync::Arc};

use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{proxy_runtime::addr::RouteAddrStr, proxy_runtime::connect::stream::StreamObfuscation};

#[derive(Debug, Clone, Serialize)]
pub struct HopConfig {
    /// The conn's name, kept from the config key (or an inline `name`
    /// field) so logs can print it instead of the raw address.
    pub name: Option<Arc<str>>,
    pub address: crate::proxy_runtime::addr::RouteAddr,
    pub header_crypto: tokio_chacha20::config::Config,
    pub payload_crypto: Option<tokio_chacha20::config::Config>,
    /// Per-hop opt-in for the rtp/rtpmux obfuscation nonce's eight-zero-byte
    /// prefix. Default false: full 24-byte random nonce.
    pub zero_nonce_prefix: bool,
}
impl HopConfig {
    /// The datagram-obfuscation policy for dialling this hop's protocol.
    pub fn stream_obfuscation(&self) -> StreamObfuscation {
        StreamObfuscation::new(Some(*self.header_crypto.key()), self.zero_nonce_prefix)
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
impl<'de> Deserialize<'de> for HopConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct HopConfigSeed {
            #[serde(default)]
            name: Option<Arc<str>>,
            address: RouteAddrStr,
            header_key: String,
            payload_key: Option<String>,
            #[serde(default)]
            zero_nonce_prefix: bool,
        }
        let HopConfigSeed {
            name,
            address,
            header_key,
            payload_key,
            zero_nonce_prefix,
        } = HopConfigSeed::deserialize(deserializer)?;
        let header_crypto = tokio_chacha20::config::ConfigBuilder(header_key)
            .build()
            .map_err(|e| {
                D::Error::custom(HopConfigBuildError::HeaderCrypto(e.source.to_string()))
            })?;
        let payload_crypto = payload_key
            .map(|p| tokio_chacha20::config::ConfigBuilder(p).build())
            .transpose()
            .map_err(|e| {
                D::Error::custom(HopConfigBuildError::PayloadCrypto(e.source.to_string()))
            })?;
        Ok(HopConfig {
            name,
            address: address.0,
            header_crypto,
            payload_crypto,
            zero_nonce_prefix,
        })
    }
}
#[derive(Debug, Error)]
pub enum HopConfigBuildError {
    #[error("HeaderCrypto: {0}")]
    HeaderCrypto(String),
    #[error("PayloadCrypto: {0}")]
    PayloadCrypto(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    const BAD_KEY: &str = "c2VjcmV0LXByb3h5LWtleQ!!";
    fn build(header: &str, payload: &str) -> String {
        let src = format!(
            r#"{{"address": "tcp://127.0.0.1:1", "header_key": "{header}", "payload_key": "{payload}"}}"#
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
    fn zero_nonce_prefix_defaults_false_and_parses_when_opted_in() {
        let default = conn(r#"{"address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}"#);
        assert!(!default.zero_nonce_prefix);
        let opted = conn(
            r#"{"address": "rtpmux://127.0.0.1:1", "header_key": "aGVsbG8", "zero_nonce_prefix": true}"#,
        );
        assert!(opted.zero_nonce_prefix);
        assert!(opted.stream_obfuscation().zero_nonce_prefix);
        assert_eq!(
            opted.stream_obfuscation().key,
            Some(*opted.header_crypto.key())
        );
    }

    #[test]
    fn a_conn_definition_name_is_optional() {
        let named =
            conn(r#"{"name": "tcp1", "address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}"#);
        assert_eq!(named.name.as_deref(), Some("tcp1"));
        let unnamed = conn(r#"{"address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}"#);
        assert_eq!(unnamed.name, None);
    }
    #[test]
    fn a_named_conn_prints_its_name_and_an_unnamed_one_its_address() {
        let named =
            conn(r#"{"name": "tcp1", "address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}"#);
        assert_eq!(named.to_string(), "tcp1");
        let unnamed = conn(r#"{"address": "tcp://127.0.0.1:1", "header_key": "aGVsbG8"}"#);
        assert_eq!(unnamed.to_string(), "tcp://127.0.0.1:1");
    }
}
