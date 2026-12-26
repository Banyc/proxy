pub use crate::transport::tcp::{TCP_BLOCK_NAME, TCP_PROTOCOL};
pub use proxy_server::STREAM_SPEC;

pub mod access_server;
pub mod listener;
pub mod proxy_server;

pub struct TcpHopSpec;
impl crate::route::HopProtocolSpec for TcpHopSpec {
    fn scheme(&self) -> &'static str {
        TCP_PROTOCOL
    }
    fn block_name(&self) -> &'static str {
        TCP_BLOCK_NAME
    }
    fn parse(
        &self,
        block: serde_json::Value,
        _host_part: &str,
        raw_address: &str,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        let seed: crate::route::HopAuthSeed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = crate::route::parse_plain_address(raw_address)?;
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
