//! Configuration types, the loader/prepare pipeline, and build errors for
//! reverse tunnels.

use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    io,
    sync::Arc,
};

use common::{
    config::Merge,
    error::{AnyError, AnyResult},
    loading,
    proxy_runtime::context::Runtime,
};
use serde::Deserialize;
use serde::de::Error as _;
use thiserror::Error;
use tokio::task::JoinSet;

use super::{
    initiator::ReverseTunnelInitiatorBuilder,
    responder::{ReverseTunnelResponderHandler, responder_handler},
    transport::{
        ReverseTunnelInitiatorTransport, ReverseTunnelResponderServerImpl,
        ReverseTunnelResponderTransport, ReverseTunnelTransportSpec,
    },
};
use crate::loading_commit::commit_failures;

#[derive(Debug, Deserialize, Default)]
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

#[derive(Debug)]
pub struct ReverseTunnelInitiatorConfig {
    pub name: Arc<str>,
    pub allow_loopback: bool,
    pub protocol: Box<dyn ReverseTunnelInitiatorTransport>,
}

#[derive(Debug)]
pub struct ReverseTunnelResponderConfig {
    pub protocol: Box<dyn ReverseTunnelResponderTransport>,
}

#[derive(Deserialize)]
struct InitiatorSeed {
    name: Arc<str>,
    responder_addr: String,
    #[serde(default)]
    allow_loopback: bool,
    #[serde(flatten)]
    blocks: HashMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct ResponderSeed {
    listen_addr: String,
    #[serde(flatten)]
    blocks: HashMap<String, serde_json::Value>,
}

static TRANSPORT_SPECS: &[&dyn ReverseTunnelTransportSpec] = &[
    &crate::transport::tcp::ReverseTunnelTcpSpec,
    &crate::stream_proto::streams::rtp_mux::reverse_tunnel::ReverseTunnelRtpMuxSpec,
];

fn transport_spec_for_scheme(scheme: &str) -> Option<&'static dyn ReverseTunnelTransportSpec> {
    TRANSPORT_SPECS
        .iter()
        .copied()
        .find(|spec| spec.physical_protocol() == scheme)
}

#[cfg(test)]
pub(crate) fn transport_spec_for_address(
    addr: &common::proxy_runtime::addr::RouteAddr,
) -> Result<&'static dyn ReverseTunnelTransportSpec, BuildError> {
    transport_spec_for_scheme(addr.protocol())
        .ok_or_else(|| BuildError::UnsupportedPhysicalTransport(Arc::from(addr.protocol())))
}

fn single_block(
    blocks: &mut HashMap<String, serde_json::Value>,
    raw_address: &str,
    role: &str,
) -> Result<(String, serde_json::Value), String> {
    if blocks.len() != 1 {
        return Err(format!(
            "reverse tunnel {role} `{raw_address}` requires exactly one protocol block, found {}",
            if blocks.is_empty() {
                "none".to_string()
            } else {
                blocks.keys().cloned().collect::<Vec<_>>().join(", ")
            }
        ));
    }
    Ok(blocks.drain().next().unwrap())
}

impl<'de> Deserialize<'de> for ReverseTunnelInitiatorConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut seed = InitiatorSeed::deserialize(deserializer)?;
        let raw = seed.responder_addr.clone();
        let (scheme, host) = raw.split_once("://").ok_or_else(|| {
            D::Error::custom(BuildError::UnsupportedPhysicalTransport(raw.clone().into()))
        })?;
        let spec = transport_spec_for_scheme(scheme).ok_or_else(|| {
            D::Error::custom(BuildError::UnsupportedPhysicalTransport(scheme.into()))
        })?;
        let (found, block) =
            single_block(&mut seed.blocks, &raw, "initiator").map_err(D::Error::custom)?;
        if found != spec.block_name() {
            return Err(D::Error::custom(format!(
                "reverse tunnel initiator `{}` address uses `{scheme}`; expected block `{}`",
                seed.name,
                spec.block_name()
            )));
        }
        let protocol = spec
            .parse_initiator(block, host)
            .map_err(D::Error::custom)?;
        Ok(ReverseTunnelInitiatorConfig {
            name: seed.name,
            allow_loopback: seed.allow_loopback,
            protocol,
        })
    }
}

impl<'de> Deserialize<'de> for ReverseTunnelResponderConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut seed = ResponderSeed::deserialize(deserializer)?;
        let raw = seed.listen_addr.clone();
        let (scheme, host) = raw.split_once("://").ok_or_else(|| {
            D::Error::custom(BuildError::UnsupportedPhysicalTransport(raw.clone().into()))
        })?;
        let spec = transport_spec_for_scheme(scheme).ok_or_else(|| {
            D::Error::custom(BuildError::UnsupportedPhysicalTransport(scheme.into()))
        })?;
        let (found, block) =
            single_block(&mut seed.blocks, &raw, "responder").map_err(D::Error::custom)?;
        if found != spec.block_name() {
            return Err(D::Error::custom(format!(
                "reverse tunnel responder `{raw}` address uses `{scheme}`; expected block `{}`",
                spec.block_name()
            )));
        }
        let protocol = spec
            .parse_responder(block, host)
            .map_err(D::Error::custom)?;
        Ok(ReverseTunnelResponderConfig { protocol })
    }
}

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("invalid reverse tunnel name")]
    InvalidName,
    #[error("unsupported reverse tunnel transport `{0}`")]
    UnsupportedPhysicalTransport(Arc<str>),
    #[error("header crypto: {0}")]
    HeaderCrypto(String),
    #[error("payload crypto: {0}")]
    PayloadCrypto(String),
    #[error("failed to bind reverse tunnel responder: {0}")]
    Bind(#[from] io::Error),
    #[error("duplicate reverse tunnel configuration key `{0}`")]
    DuplicateKey(Arc<str>),
    #[error("{0}")]
    Config(String),
}

#[derive(Debug)]
pub struct ReverseTunnelResponderBuilder {
    pub(crate) key: Arc<str>,
    protocol: Box<dyn ReverseTunnelResponderTransport>,
    runtime: Runtime,
}
impl loading::ReloadIdentity for ReverseTunnelResponderBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.key.clone()
    }
}
impl loading::Build for ReverseTunnelResponderBuilder {
    type ConnHandler = ReverseTunnelResponderHandler;
    type Server = ReverseTunnelResponderServer;
    type Err = BuildError;
    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let inner = self.protocol.build_server(self.runtime).await?;
        Ok(ReverseTunnelResponderServer { inner })
    }
    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        responder_handler(self.protocol.header_key().clone(), self.runtime)
    }
}

pub struct ReverseTunnelResponderServer {
    inner: Box<dyn ReverseTunnelResponderServerImpl>,
}
impl loading::Serve for ReverseTunnelResponderServer {
    type ConnHandler = ReverseTunnelResponderHandler;
    async fn serve(
        self,
        set_conn_handler_rx: loading::ReplaceConnHandlerRx<Self::ConnHandler>,
    ) -> AnyResult {
        self.inner.serve(set_conn_handler_rx).await
    }
}

#[derive(Debug)]
pub struct ReverseTunnelLoader {
    initiator: loading::Loader<super::ReverseTunnelInitiatorHandler>,
    responder: HashMap<&'static str, loading::Loader<ReverseTunnelResponderHandler>>,
}
impl ReverseTunnelLoader {
    pub fn new() -> Self {
        Self {
            initiator: loading::Loader::new(),
            responder: TRANSPORT_SPECS
                .iter()
                .map(|spec| (spec.responder_loader_kind(), loading::Loader::new()))
                .collect(),
        }
    }
    pub fn commit(
        &mut self,
        tasks: &mut JoinSet<AnyResult>,
        prepared: PreparedReverseTunnel,
    ) -> AnyResult {
        let mut failures: Vec<(&'static str, AnyError)> = Vec::new();
        if let Err(error) = self.initiator.commit(tasks, prepared.initiator) {
            failures.push(("initiator", error));
        }
        for (kind, ops) in prepared.responder {
            if let Some(loader) = self.responder.get_mut(kind)
                && let Err(error) = loader.commit(tasks, ops)
            {
                failures.push((kind, error));
            }
        }
        commit_failures(failures)
    }
    pub fn snapshot(&self) -> ReverseTunnelLoaderSnapshot {
        ReverseTunnelLoaderSnapshot {
            initiator: self.initiator.snapshot(),
            responder: self
                .responder
                .iter()
                .map(|(kind, loader)| (*kind, loader.snapshot()))
                .collect(),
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
    initiator: loading::LoaderSnapshot<super::ReverseTunnelInitiatorHandler>,
    responder: HashMap<&'static str, loading::LoaderSnapshot<ReverseTunnelResponderHandler>>,
}

pub struct PreparedReverseTunnel {
    initiator: loading::PreparedOps<super::ReverseTunnelInitiatorHandler>,
    responder: HashMap<&'static str, loading::PreparedOps<ReverseTunnelResponderHandler>>,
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
    let mut responders: HashMap<&'static str, Vec<ReverseTunnelResponderBuilder>> = HashMap::new();
    for config in config.responder {
        let protocol = config.protocol;
        let listen_addr = protocol.listen_addr().clone();
        let bulk_port = protocol.bulk_port();
        let key: Arc<str> = match bulk_port {
            Some(bulk) => Arc::from(format!("{listen_addr}/{bulk}")),
            None => Arc::from(listen_addr.to_string()),
        };
        if !responder_keys.insert(key.clone()) {
            return Err(BuildError::DuplicateKey(key).into());
        }
        let kind = protocol.loader_kind();
        responders
            .entry(kind)
            .or_default()
            .push(ReverseTunnelResponderBuilder {
                key,
                protocol,
                runtime: runtime.clone(),
            });
    }
    for kind in responders.keys() {
        if !loader.responder.contains_key(kind) {
            return Err(BuildError::Config(format!(
                "unknown reverse tunnel responder kind `{kind}`"
            ))
            .into());
        }
    }
    let mut prepared_responders = HashMap::new();
    for (kind, snapshot) in &loader.responder {
        let builders = responders.remove(kind).unwrap_or_default();
        prepared_responders.insert(*kind, snapshot.prepare(builders).await?);
    }
    Ok(PreparedReverseTunnel {
        initiator: loader.initiator.prepare(initiators).await?,
        responder: prepared_responders,
    })
}
