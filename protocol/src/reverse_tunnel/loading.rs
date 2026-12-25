//! Configuration types, the loader/prepare pipeline, and build errors for
//! reverse tunnels.

use std::{collections::HashSet, convert::Infallible, io, sync::Arc};

use super::ReverseTunnelTransport;
use crate::loading_commit::commit_failures;
use crate::stream_proto::streams::rtp_mux::{RtpMuxPorts, parse_rtpmux_host};
use common::{
    config::Merge,
    error::{AnyError, AnyResult},
    loading,
    proxy_runtime::{addr::RouteAddr, context::Runtime},
};
use serde::Deserialize;
use thiserror::Error;
use tokio::task::JoinSet;

use super::initiator::{
    ReverseTunnelInitiatorBuilder, ReverseTunnelInitiatorHandler, initiator_transport,
};
use super::responder::{
    ReverseTunnelResponderHandler, RtpReverseTunnelResponderBuilder,
    TcpReverseTunnelResponderBuilder,
};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ReverseTunnelConfig {
    #[serde(default)]
    pub initiator: Vec<ReverseTunnelInitiatorConfig>,
    #[serde(default)]
    pub responder: Vec<ReverseTunnelResponderConfig>,
}
impl Merge for ReverseTunnelConfig {
    type Error = Infallible;
    fn merge(mut self, other: Self) -> Result<Self, Self::Error> {
        self.initiator.extend(other.initiator);
        self.responder.extend(other.responder);
        Ok(self)
    }
}

#[derive(Debug, Clone)]
pub enum ReverseTunnelInitiatorProtocol {
    Tcp {
        header_key: tokio_chacha20::config::ConfigBuilder,
        payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
    },
    RtpMux {
        header_key: tokio_chacha20::config::ConfigBuilder,
        payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
        zero_nonce_prefix: bool,
        ports: RtpMuxPorts,
    },
}
impl ReverseTunnelInitiatorProtocol {
    pub fn header_key(&self) -> &tokio_chacha20::config::ConfigBuilder {
        match self {
            Self::Tcp { header_key, .. } | Self::RtpMux { header_key, .. } => header_key,
        }
    }
    pub fn payload_key(&self) -> Option<&tokio_chacha20::config::ConfigBuilder> {
        match self {
            Self::Tcp { payload_key, .. } | Self::RtpMux { payload_key, .. } => {
                payload_key.as_ref()
            }
        }
    }
    pub fn zero_nonce_prefix(&self) -> bool {
        match self {
            Self::Tcp { .. } => false,
            Self::RtpMux {
                zero_nonce_prefix, ..
            } => *zero_nonce_prefix,
        }
    }
    pub fn bulk_port(&self) -> Option<u16> {
        match self {
            Self::Tcp { .. } => None,
            Self::RtpMux { ports, .. } => Some(ports.bulk_port()),
        }
    }
    pub fn interactive_port(&self) -> Option<u16> {
        match self {
            Self::Tcp { .. } => None,
            Self::RtpMux { ports, .. } => Some(ports.interactive_port()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReverseTunnelInitiatorConfig {
    pub name: Arc<str>,
    pub responder_addr: RouteAddr,
    pub allow_loopback: bool,
    pub protocol: ReverseTunnelInitiatorProtocol,
}

#[derive(Debug, Clone)]
pub enum ReverseTunnelResponderProtocol {
    Tcp {
        header_key: tokio_chacha20::config::ConfigBuilder,
    },
    RtpMux {
        header_key: tokio_chacha20::config::ConfigBuilder,
        zero_nonce_prefix: bool,
        ports: RtpMuxPorts,
    },
}
impl ReverseTunnelResponderProtocol {
    pub fn header_key(&self) -> &tokio_chacha20::config::ConfigBuilder {
        match self {
            Self::Tcp { header_key } | Self::RtpMux { header_key, .. } => header_key,
        }
    }
    pub fn zero_nonce_prefix(&self) -> bool {
        match self {
            Self::Tcp { .. } => false,
            Self::RtpMux {
                zero_nonce_prefix, ..
            } => *zero_nonce_prefix,
        }
    }
    pub fn bulk_port(&self) -> Option<u16> {
        match self {
            Self::Tcp { .. } => None,
            Self::RtpMux { ports, .. } => Some(ports.bulk_port()),
        }
    }
    pub fn interactive_port(&self) -> Option<u16> {
        match self {
            Self::Tcp { .. } => None,
            Self::RtpMux { ports, .. } => Some(ports.interactive_port()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReverseTunnelResponderConfig {
    pub listen_addr: RouteAddr,
    pub protocol: ReverseTunnelResponderProtocol,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitiatorProtocolSeed {
    header_key: tokio_chacha20::config::ConfigBuilder,
    payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
    #[serde(default)]
    zero_nonce_prefix: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RtpMuxInitiatorSeed {
    header_key: tokio_chacha20::config::ConfigBuilder,
    payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
    #[serde(default)]
    zero_nonce_prefix: bool,
    ports: RtpMuxPorts,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResponderProtocolSeed {
    header_key: tokio_chacha20::config::ConfigBuilder,
    #[serde(default)]
    zero_nonce_prefix: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RtpMuxResponderSeed {
    header_key: tokio_chacha20::config::ConfigBuilder,
    #[serde(default)]
    zero_nonce_prefix: bool,
    ports: RtpMuxPorts,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitiatorSeed {
    name: Arc<str>,
    responder_addr: String,
    #[serde(default)]
    allow_loopback: bool,
    tcp: Option<InitiatorProtocolSeed>,
    rtp_mux: Option<RtpMuxInitiatorSeed>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResponderSeed {
    listen_addr: String,
    tcp: Option<ResponderProtocolSeed>,
    rtp_mux: Option<RtpMuxResponderSeed>,
}

fn parse_rtpmux_addr(
    host: &str,
    ports: RtpMuxPorts,
    zero_nonce_prefix: bool,
) -> Result<RouteAddr, String> {
    parse_rtpmux_host(host, ports, zero_nonce_prefix).map_err(|e| e.to_string())
}

impl<'de> Deserialize<'de> for ReverseTunnelInitiatorConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let seed = InitiatorSeed::deserialize(deserializer)?;
        let raw = seed.responder_addr.clone();
        let (scheme, host) = raw.split_once("://").ok_or_else(|| {
            D::Error::custom(BuildError::UnsupportedPhysicalTransport(raw.clone().into()))
        })?;
        let expected = match scheme {
            "tcp" => "tcp",
            "rtpmux" => "rtp_mux",
            other => {
                return Err(D::Error::custom(BuildError::UnsupportedPhysicalTransport(
                    other.into(),
                )));
            }
        };
        match (seed.tcp, seed.rtp_mux) {
            (Some(protocol), None) if expected == "tcp" => {
                if protocol.zero_nonce_prefix {
                    return Err(D::Error::custom(
                        "reverse tunnel tcp does not accept `zero_nonce_prefix`",
                    ));
                }
                let responder_addr = raw.parse::<RouteAddr>().map_err(D::Error::custom)?;
                Ok(ReverseTunnelInitiatorConfig {
                    name: seed.name,
                    responder_addr,
                    allow_loopback: seed.allow_loopback,
                    protocol: ReverseTunnelInitiatorProtocol::Tcp {
                        header_key: protocol.header_key,
                        payload_key: protocol.payload_key,
                    },
                })
            }
            (None, Some(protocol)) if expected == "rtp_mux" => {
                let responder_addr =
                    parse_rtpmux_addr(host, protocol.ports, protocol.zero_nonce_prefix)
                        .map_err(D::Error::custom)?;
                Ok(ReverseTunnelInitiatorConfig {
                    name: seed.name,
                    responder_addr,
                    allow_loopback: seed.allow_loopback,
                    protocol: ReverseTunnelInitiatorProtocol::RtpMux {
                        header_key: protocol.header_key,
                        payload_key: protocol.payload_key,
                        zero_nonce_prefix: protocol.zero_nonce_prefix,
                        ports: protocol.ports,
                    },
                })
            }
            (None, None) => Err(D::Error::custom(format!(
                "reverse tunnel initiator `{}` requires a `{expected}` protocol block",
                seed.name
            ))),
            (Some(_), Some(_)) => Err(D::Error::custom(format!(
                "reverse tunnel initiator `{}` has more than one protocol block",
                seed.name
            ))),
            _ => Err(D::Error::custom(format!(
                "reverse tunnel initiator `{}` address uses `{scheme}`; expected block `{expected}`",
                seed.name
            ))),
        }
    }
}

impl<'de> Deserialize<'de> for ReverseTunnelResponderConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let seed = ResponderSeed::deserialize(deserializer)?;
        let raw = seed.listen_addr.clone();
        let (scheme, host) = raw.split_once("://").ok_or_else(|| {
            D::Error::custom(BuildError::UnsupportedPhysicalTransport(raw.clone().into()))
        })?;
        let expected = match scheme {
            "tcp" => "tcp",
            "rtpmux" => "rtp_mux",
            other => {
                return Err(D::Error::custom(BuildError::UnsupportedPhysicalTransport(
                    other.into(),
                )));
            }
        };
        match (seed.tcp, seed.rtp_mux) {
            (Some(protocol), None) if expected == "tcp" => {
                if protocol.zero_nonce_prefix {
                    return Err(D::Error::custom(
                        "reverse tunnel tcp responder does not accept `zero_nonce_prefix`",
                    ));
                }
                let listen_addr = raw.parse::<RouteAddr>().map_err(D::Error::custom)?;
                Ok(ReverseTunnelResponderConfig {
                    listen_addr,
                    protocol: ReverseTunnelResponderProtocol::Tcp {
                        header_key: protocol.header_key,
                    },
                })
            }
            (None, Some(protocol)) if expected == "rtp_mux" => {
                let listen_addr =
                    parse_rtpmux_addr(host, protocol.ports, protocol.zero_nonce_prefix)
                        .map_err(D::Error::custom)?;
                Ok(ReverseTunnelResponderConfig {
                    listen_addr,
                    protocol: ReverseTunnelResponderProtocol::RtpMux {
                        header_key: protocol.header_key,
                        zero_nonce_prefix: protocol.zero_nonce_prefix,
                        ports: protocol.ports,
                    },
                })
            }
            (None, None) => Err(D::Error::custom(format!(
                "reverse tunnel responder `{raw}` requires a `{expected}` protocol block"
            ))),
            (Some(_), Some(_)) => Err(D::Error::custom(format!(
                "reverse tunnel responder `{raw}` has more than one protocol block"
            ))),
            _ => Err(D::Error::custom(format!(
                "reverse tunnel responder `{raw}` uses `{scheme}`; expected block `{expected}`"
            ))),
        }
    }
}

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("invalid reverse tunnel name")]
    InvalidName,
    #[error("unsupported reverse tunnel transport `{0}`; expected `tcp` or `rtpmux`")]
    UnsupportedPhysicalTransport(Arc<str>),
    #[error("header crypto: {0}")]
    HeaderCrypto(String),
    #[error("payload crypto: {0}")]
    PayloadCrypto(String),
    #[error("failed to bind reverse tunnel responder: {0}")]
    Bind(#[from] io::Error),
    #[error("duplicate reverse tunnel configuration key `{0}`")]
    DuplicateKey(Arc<str>),
}

fn responder_transport(addr: &RouteAddr) -> Result<ReverseTunnelTransport, BuildError> {
    initiator_transport(addr)
}

#[derive(Debug)]
pub struct ReverseTunnelLoader {
    initiator: loading::Loader<ReverseTunnelInitiatorHandler>,
    tcp_responder: loading::Loader<ReverseTunnelResponderHandler>,
    rtp_responder: loading::Loader<ReverseTunnelResponderHandler>,
}
impl ReverseTunnelLoader {
    pub fn new() -> Self {
        Self {
            initiator: loading::Loader::new(),
            tcp_responder: loading::Loader::new(),
            rtp_responder: loading::Loader::new(),
        }
    }
    /// Commit a previously-prepared reverse-tunnel reload: hot-swap handlers
    /// on existing listeners, spawn new listener tasks, and drop handles for
    /// removed listeners. Returns an error if a listener died between
    /// prepare and commit (a handler update would be silently lost).
    ///
    /// Every kind is attempted even when an earlier one fails: the kinds are
    /// independent loaders, so a listener lost in one must not suppress a
    /// kind whose listeners are healthy and whose commit cannot fail. Each
    /// failure is reported by kind, so the returned error means "these kinds
    /// lost a handler update", not "the reload stopped here".
    pub fn commit(
        &mut self,
        tasks: &mut JoinSet<AnyResult>,
        prepared: PreparedReverseTunnel,
    ) -> AnyResult {
        let mut failures: Vec<(&'static str, AnyError)> = Vec::new();
        if let Err(error) = self.initiator.commit(tasks, prepared.initiator) {
            failures.push(("initiator", error));
        }
        if let Err(error) = self.tcp_responder.commit(tasks, prepared.tcp_responder) {
            failures.push(("tcp_responder", error));
        }
        if let Err(error) = self.rtp_responder.commit(tasks, prepared.rtp_responder) {
            failures.push(("rtp_responder", error));
        }
        commit_failures(failures)
    }

    /// A read-only snapshot of the live loaders, for preparation. The
    /// snapshot resolves against the same live listeners but cannot commit.
    pub fn snapshot(&self) -> ReverseTunnelLoaderSnapshot {
        ReverseTunnelLoaderSnapshot {
            initiator: self.initiator.snapshot(),
            tcp_responder: self.tcp_responder.snapshot(),
            rtp_responder: self.rtp_responder.snapshot(),
        }
    }
}
impl Default for ReverseTunnelLoader {
    fn default() -> Self {
        Self::new()
    }
}

/// An immutable snapshot of the live [`ReverseTunnelLoader`]s, taken by
/// [`ReverseTunnelLoader::snapshot`] for preparation. It can resolve and
/// bind builders against the live listener set, but it cannot commit —
/// replacement authority stays with the single owning loader.
pub struct ReverseTunnelLoaderSnapshot {
    initiator: loading::LoaderSnapshot<ReverseTunnelInitiatorHandler>,
    tcp_responder: loading::LoaderSnapshot<ReverseTunnelResponderHandler>,
    rtp_responder: loading::LoaderSnapshot<ReverseTunnelResponderHandler>,
}

pub struct PreparedReverseTunnel {
    initiator: loading::PreparedOps<ReverseTunnelInitiatorHandler>,
    tcp_responder: loading::PreparedOps<ReverseTunnelResponderHandler>,
    rtp_responder: loading::PreparedOps<ReverseTunnelResponderHandler>,
}

pub async fn prepare(
    config: ReverseTunnelConfig,
    loader: &ReverseTunnelLoaderSnapshot,
    runtime: Runtime,
) -> Result<PreparedReverseTunnel, AnyError> {
    let mut keys = HashSet::new();
    let mut initiators = Vec::with_capacity(config.initiator.len());
    for config in config.initiator {
        let builder = ReverseTunnelInitiatorBuilder::new(config, runtime.clone())?;
        if !keys.insert(builder.key.clone()) {
            return Err(BuildError::DuplicateKey(builder.key).into());
        }
        initiators.push(builder);
    }
    let mut responder_keys = HashSet::new();
    let mut tcp_responders = Vec::new();
    let mut rtp_responders = Vec::new();
    for config in config.responder {
        let listen_addr = config.listen_addr;
        let transport = responder_transport(&listen_addr)?;
        let header_key = config.protocol.header_key().clone();
        let zero_nonce_prefix = config.protocol.zero_nonce_prefix();
        let bulk_port = config.protocol.bulk_port();
        let key: Arc<str> = match bulk_port {
            Some(bulk) => Arc::from(format!("{listen_addr}/{bulk}")),
            None => Arc::from(listen_addr.to_string()),
        };
        if !responder_keys.insert(key.clone()) {
            return Err(BuildError::DuplicateKey(key).into());
        }
        match transport {
            ReverseTunnelTransport::Tcp => tcp_responders.push(TcpReverseTunnelResponderBuilder {
                key,
                listen_addr,
                header_key,
                runtime: runtime.clone(),
            }),
            ReverseTunnelTransport::Rtp => rtp_responders.push(RtpReverseTunnelResponderBuilder {
                key,
                listen_addr,
                header_key,
                zero_nonce_prefix,
                bulk_port,
                runtime: runtime.clone(),
            }),
        }
    }
    Ok(PreparedReverseTunnel {
        initiator: loader.initiator.prepare(initiators).await?,
        tcp_responder: loader.tcp_responder.prepare(tcp_responders).await?,
        rtp_responder: loader.rtp_responder.prepare(rtp_responders).await?,
    })
}
