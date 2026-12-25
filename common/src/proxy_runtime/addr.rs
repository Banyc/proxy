use std::{fmt::Display, str::FromStr, sync::Arc};

use hdv_derive::HdvSerde;
use serde::{Deserialize, Serialize};

use crate::addr::{InternetAddr, InternetAddrHostPort, ParseInternetAddrError};

/// Opaque, protocol-owned route parameters. Common routing treats these as
/// part of the route identity and carries them on the wire; the protocol that
/// owns the route encodes and decodes them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct RouteAddrParams(Vec<u8>);
impl RouteAddrParams {
    pub fn empty() -> Self {
        Self(Vec::new())
    }
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Whether a route names a directly dialable endpoint or a registered reverse
/// tunnel. This is a genuine routing selector, not an optional field.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RouteAddrKind {
    Direct,
    ReverseTunnel(Arc<str>),
}

/// A protocol-agnostic route address. The protocol owns the address syntax,
/// display text, and any protocol-specific parameters; common routing only
/// carries the result as part of the route identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RouteAddr {
    protocol: Arc<str>,
    address: InternetAddr,
    params: RouteAddrParams,
    display: Arc<str>,
    kind: RouteAddrKind,
}
impl Display for RouteAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display)
    }
}
impl RouteAddr {
    pub fn new(
        protocol: impl Into<Arc<str>>,
        address: InternetAddr,
        params: RouteAddrParams,
        display: impl Into<Arc<str>>,
        kind: RouteAddrKind,
    ) -> Self {
        Self {
            protocol: protocol.into(),
            address,
            params,
            display: display.into(),
            kind,
        }
    }
    pub fn from_parts(protocol: impl Into<Arc<str>>, address: InternetAddr) -> Self {
        let protocol = protocol.into();
        let display: Arc<str> = format!("{protocol}://{address}").into();
        Self {
            protocol,
            address,
            params: RouteAddrParams::empty(),
            display,
            kind: RouteAddrKind::Direct,
        }
    }
    pub fn protocol(&self) -> &str {
        &self.protocol
    }
    pub fn address(&self) -> &InternetAddr {
        &self.address
    }
    pub fn params(&self) -> &RouteAddrParams {
        &self.params
    }
    pub fn display(&self) -> &str {
        &self.display
    }
    pub fn kind(&self) -> &RouteAddrKind {
        &self.kind
    }
    pub fn reverse_tunnel_name(&self) -> Option<&str> {
        match &self.kind {
            RouteAddrKind::Direct => None,
            RouteAddrKind::ReverseTunnel(name) => Some(name),
        }
    }
}
impl FromStr for RouteAddr {
    type Err = ParseInternetAddrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (protocol, address) = s.split_once("://").unwrap_or(("udp", s));
        let address = address.parse()?;
        Ok(Self::from_parts(protocol, address))
    }
}

#[derive(Debug, Clone, HdvSerde)]
pub struct RouteAddrHdv {
    pub addr: InternetAddrHostPort,
    pub ty: Arc<str>,
}
impl From<&RouteAddr> for RouteAddrHdv {
    fn from(value: &RouteAddr) -> Self {
        let addr = value.address().into();
        let ty = value.protocol().to_string().into();
        Self { addr, ty }
    }
}

#[derive(Debug, Clone)]
pub struct RouteAddrStr(pub RouteAddr);
impl Serialize for RouteAddrStr {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0.to_string())
    }
}
impl<'de> Deserialize<'de> for RouteAddrStr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_str(RouteAddrStrVisitor)
    }
}

struct RouteAddrStrVisitor;
impl serde::de::Visitor<'_> for RouteAddrStrVisitor {
    type Value = RouteAddrStr;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("Route address")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        let v: RouteAddr = v.parse().map_err(|e| serde::de::Error::custom(e))?;
        Ok(RouteAddrStr(v))
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, ops::Deref};

    use crate::addr::InternetAddrKind;

    use super::*;

    #[test]
    fn from_str_to_route_addr() {
        let addr: RouteAddr = "tcp://0.0.0.0:0".parse().unwrap();
        assert_eq!(
            addr,
            RouteAddr::from_parts("tcp", "0.0.0.0:0".parse::<SocketAddr>().unwrap().into())
        );
    }

    #[test]
    fn a_plain_address_defaults_to_the_udp_tag() {
        let addr: RouteAddr = "127.0.0.1:1".parse().unwrap();
        assert_eq!(
            addr,
            RouteAddr::from_parts("udp", "127.0.0.1:1".parse::<SocketAddr>().unwrap().into())
        );
    }

    #[test]
    fn route_identity_includes_protocol_params() {
        let address: InternetAddr = "127.0.0.1:4500".parse::<SocketAddr>().unwrap().into();
        let first = RouteAddr::new(
            "rtpmux",
            address.clone(),
            RouteAddrParams::from_bytes(vec![1, 2, 3]),
            "rtpmux://127.0.0.1:4500/123",
            RouteAddrKind::Direct,
        );
        let second = RouteAddr::new(
            "rtpmux",
            address,
            RouteAddrParams::from_bytes(vec![1, 2, 4]),
            "rtpmux://127.0.0.1:4500/124",
            RouteAddrKind::Direct,
        );
        assert_ne!(first, second);
    }

    #[test]
    fn serde() {
        let s = "\"tcp://127.0.0.1:1\"";
        let v: RouteAddrStr = serde_json::from_str(s).unwrap();
        assert_eq!(
            v.0.address().deref(),
            &InternetAddrKind::SocketAddr("127.0.0.1:1".parse().unwrap())
        );
        assert_eq!(v.0.protocol(), "tcp");
        let new_s = serde_json::to_string(&v).unwrap();
        assert_eq!(s, new_s);
    }
}
