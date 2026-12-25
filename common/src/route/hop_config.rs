use std::{fmt, sync::Arc};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::proxy_runtime::{addr::RouteAddr, connect::stream::StreamObfuscation};

/// The protocol-agnostic view of one hop in a route chain. Protocol crates
/// own the concrete hop type, its config parsing, and its dial parameters.
pub trait RouteHop: Clone + fmt::Debug + fmt::Display + Send + Sync + 'static {
    fn name(&self) -> Option<&Arc<str>>;
    fn address(&self) -> &RouteAddr;
    fn header_crypto(&self) -> &tokio_chacha20::config::Config;
    fn payload_crypto(&self) -> Option<&tokio_chacha20::config::Config>;
    fn stream_obfuscation(&self) -> StreamObfuscation;
    fn set_name(&mut self, name: Arc<str>);
}

/// A minimal hop used by common's own tests and generic plumbing. Protocol
/// crates define their own hop type implementing [`RouteHop`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HopConfig {
    pub name: Option<Arc<str>>,
    pub address: RouteAddr,
    pub header_crypto: tokio_chacha20::config::Config,
    pub payload_crypto: Option<tokio_chacha20::config::Config>,
    #[serde(default)]
    pub stream_obfuscation: StreamObfuscation,
}
impl HopConfig {
    pub fn new(
        name: Option<Arc<str>>,
        address: RouteAddr,
        header_crypto: tokio_chacha20::config::Config,
        payload_crypto: Option<tokio_chacha20::config::Config>,
    ) -> Result<Self, HopConfigBuildError> {
        Ok(Self {
            name,
            address,
            header_crypto,
            payload_crypto,
            stream_obfuscation: StreamObfuscation::default(),
        })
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
        &self.header_crypto
    }
    fn payload_crypto(&self) -> Option<&tokio_chacha20::config::Config> {
        self.payload_crypto.as_ref()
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

#[derive(Debug, Error)]
pub enum HopConfigBuildError {
    #[error("{0}")]
    Invalid(String),
}
