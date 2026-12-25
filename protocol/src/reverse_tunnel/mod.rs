//! Reverse tunnels: a named connection registered by an initiator with a
//! responder, over a mux transport (TCP or RTP mux). The initiator keeps
//! reconnecting until the responder accepts its registration; accepted
//! streams are dispatched to the initiator's stream/UDP proxy handlers so
//! the wire format is identical to a regular mux proxy hop.
//!
//! Module layout:
//! - `wire` — registration wire protocol plus shared session plumbing.
//! - `initiator` — the connecting side (handler, reconnect loop, builders).
//! - `responder` — the accepting side (registration, named connectors,
//!   TCP/RTP listeners, builders).
//! - `loading` — config types, the loader/prepare pipeline, and build
//!   errors.

mod initiator;
mod loading;
mod responder;
mod wire;

pub use initiator::{
    ReverseTunnelInitiator, ReverseTunnelInitiatorBuilder, ReverseTunnelInitiatorHandler,
};
pub use loading::{
    BuildError, PreparedReverseTunnel, ReverseTunnelConfig, ReverseTunnelInitiatorConfig,
    ReverseTunnelInitiatorProtocol, ReverseTunnelLoader, ReverseTunnelLoaderSnapshot,
    ReverseTunnelResponderConfig, ReverseTunnelResponderProtocol, prepare,
};
pub use responder::{
    ReverseTunnelResponderHandler, RtpReverseTunnelResponder, RtpReverseTunnelResponderBuilder,
    TcpReverseTunnelResponder, TcpReverseTunnelResponderBuilder,
};

#[cfg(test)]
mod tests;

use std::sync::Arc;

use common::{
    addr::InternetAddr,
    proxy_runtime::addr::{RouteAddr, RouteAddrKind, RouteAddrParams},
};

pub const REVERSE_TUNNEL_TCP_PROTOCOL: &str = "revtuntcp";
pub const REVERSE_TUNNEL_RTP_PROTOCOL: &str = "revtunrtp";
pub const MAX_REVERSE_TUNNEL_NAME_LEN: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReverseTunnelTransport {
    Tcp,
    Rtp,
}
impl ReverseTunnelTransport {
    pub fn from_protocol(protocol: &str) -> Option<Self> {
        match protocol {
            REVERSE_TUNNEL_TCP_PROTOCOL => Some(Self::Tcp),
            REVERSE_TUNNEL_RTP_PROTOCOL => Some(Self::Rtp),
            _ => None,
        }
    }
    pub fn protocol(self) -> &'static str {
        match self {
            Self::Tcp => REVERSE_TUNNEL_TCP_PROTOCOL,
            Self::Rtp => REVERSE_TUNNEL_RTP_PROTOCOL,
        }
    }
}

pub fn validate_reverse_tunnel_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > MAX_REVERSE_TUNNEL_NAME_LEN
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("invalid reverse tunnel name `{name}`"));
    }
    Ok(())
}

pub fn parse_reverse_tunnel_addr(
    protocol: &str,
    name: &str,
) -> Result<RouteAddr, crate::route::HopConfigBuildError> {
    validate_reverse_tunnel_name(name)
        .map_err(crate::route::HopConfigBuildError::InvalidReverseTunnelName)?;
    let address = InternetAddr::from_host_and_port(name, 0).map_err(|_| {
        crate::route::HopConfigBuildError::InvalidReverseTunnelName(name.to_string())
    })?;
    Ok(RouteAddr::new(
        protocol,
        address,
        RouteAddrParams::empty(),
        format!("{protocol}://{name}"),
        RouteAddrKind::ReverseTunnel(Arc::from(name)),
    ))
}

pub struct RevTunTcpHopSpec;
impl crate::route::HopProtocolSpec for RevTunTcpHopSpec {
    fn scheme(&self) -> &'static str {
        REVERSE_TUNNEL_TCP_PROTOCOL
    }
    fn block_name(&self) -> &'static str {
        "revtun_tcp"
    }
    fn parse(
        &self,
        block: serde_json::Value,
        host_part: &str,
        _raw_address: &str,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        let seed: crate::route::HopAuthSeed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = parse_reverse_tunnel_addr(REVERSE_TUNNEL_TCP_PROTOCOL, host_part)?;
        Ok(crate::route::ParsedHop {
            address,
            protocol: crate::route::HopProtocolConfig::RevTunTcp(auth),
            stream_obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation::default(
            ),
        })
    }
}

pub struct RevTunRtpHopSpec;
impl crate::route::HopProtocolSpec for RevTunRtpHopSpec {
    fn scheme(&self) -> &'static str {
        REVERSE_TUNNEL_RTP_PROTOCOL
    }
    fn block_name(&self) -> &'static str {
        "revtun_rtp"
    }
    fn parse(
        &self,
        block: serde_json::Value,
        host_part: &str,
        _raw_address: &str,
    ) -> Result<crate::route::ParsedHop, crate::route::HopConfigBuildError> {
        let seed: crate::route::HopAuthSeed = serde_json::from_value(block)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let auth = crate::route::build_auth::<serde_json::Error>(seed.header_key, seed.payload_key)
            .map_err(|e| crate::route::HopConfigBuildError::InvalidAddress(e.to_string()))?;
        let address = parse_reverse_tunnel_addr(REVERSE_TUNNEL_RTP_PROTOCOL, host_part)?;
        Ok(crate::route::ParsedHop {
            address,
            protocol: crate::route::HopProtocolConfig::RevTunRtp(auth),
            stream_obfuscation: common::proxy_runtime::connect::stream::StreamObfuscation::default(
            ),
        })
    }
}

pub fn hop_config(
    name: Option<Arc<str>>,
    address: RouteAddr,
    header_crypto: tokio_chacha20::config::Config,
    payload_crypto: Option<tokio_chacha20::config::Config>,
) -> Result<crate::route::HopConfig, crate::route::HopConfigBuildError> {
    let auth = crate::route::HopAuthConfig {
        header_crypto,
        payload_crypto,
    };
    let protocol = match address.protocol() {
        REVERSE_TUNNEL_TCP_PROTOCOL => crate::route::HopProtocolConfig::RevTunTcp(auth),
        REVERSE_TUNNEL_RTP_PROTOCOL => crate::route::HopProtocolConfig::RevTunRtp(auth),
        other => {
            return Err(crate::route::HopConfigBuildError::UnsupportedProtocol(
                Arc::from(other),
            ));
        }
    };
    Ok(crate::route::HopConfig::from_parts(
        name,
        address,
        protocol,
        common::proxy_runtime::connect::stream::StreamObfuscation::default(),
    ))
}

#[cfg(test)]
mod hop_tests {
    use crate::route::HopConfig;

    #[test]
    fn reverse_tunnel_hops_keep_their_virtual_name() {
        let hop: HopConfig = serde_json::from_str(
            r#"{"address": "revtuntcp://private-a", "revtun_tcp": {"header_key": "aGVsbG8"}}"#,
        )
        .unwrap();
        assert_eq!(hop.address.reverse_tunnel_name(), Some("private-a"));
        assert_eq!(hop.address.protocol(), "revtuntcp");
        assert_eq!(hop.address.display(), "revtuntcp://private-a");
        assert!(serde_json::from_str::<HopConfig>(
            r#"{"address": "revtuntcp://private-a", "revtun_tcp": {"header_key": "aGVsbG8", "zero_nonce_prefix": true}}"#
        )
        .is_err());
    }
}
