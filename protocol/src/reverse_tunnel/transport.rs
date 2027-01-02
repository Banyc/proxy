use std::{fmt::Debug, io};

use async_trait::async_trait;
use common::{
    error::AnyResult,
    loading::ReplaceConnHandlerRx,
    proxy_runtime::{
        addr::RouteAddr,
        context::{Runtime, StreamRuntime},
    },
};
use mux::{StreamReader, StreamWriter};
use tokio_chacha20::config::{Config, ConfigBuilder};

use super::{
    loading::BuildError, responder::ReverseTunnelResponderHandler, wire::ReverseTunnelSessionError,
};
use crate::mux_contract::SocketAddrPair;

/// Context passed to a transport when establishing one initiator session.
pub struct ReverseTunnelInitiatorContext {
    pub name: Arc<str>,
    pub responder_addr: RouteAddr,
    pub registration_crypto: Config,
    pub stream_runtime: StreamRuntime,
}

use std::sync::Arc;

/// One accepted/openable mux stream source, independent of the physical
/// transport that carries it.
#[async_trait]
pub trait ReverseTunnelStreamAccepter: Send {
    async fn accept(&mut self) -> Result<(StreamReader, StreamWriter), ReverseTunnelSessionError>;
}

/// Watches a live session and reports its terminal transport error.
#[async_trait]
pub trait ReverseTunnelSessionDriver: Send {
    async fn wait(&mut self) -> ReverseTunnelSessionError;
}

/// A live initiator session after its registration handshake.
pub struct ReverseTunnelInitiatorSession {
    pub accepter: Box<dyn ReverseTunnelStreamAccepter>,
    pub driver: Box<dyn ReverseTunnelSessionDriver>,
    pub addr: SocketAddrPair,
}

/// One opened or openable mux-side stream, used by the responder to open
/// named streams/UDP flows back to the initiator.
#[async_trait]
pub trait ReverseTunnelStreamOpener: Debug + Send + Sync + 'static {
    async fn open(&self) -> io::Result<(StreamReader, StreamWriter)>;
}

/// Config and runtime behavior for one reverse-tunnel physical transport,
/// implemented by the owning transport module.
#[async_trait]
pub trait ReverseTunnelInitiatorTransport: Debug + Send + Sync + 'static {
    fn virtual_protocol(&self) -> &'static str;
    fn physical_protocol(&self) -> &'static str;
    fn responder_addr(&self) -> &RouteAddr;
    fn header_key(&self) -> &ConfigBuilder;
    fn payload_key(&self) -> Option<&ConfigBuilder>;
    async fn connect(
        &self,
        ctx: ReverseTunnelInitiatorContext,
    ) -> Result<ReverseTunnelInitiatorSession, ReverseTunnelSessionError>;
}

/// A responder server object whose concrete transport listener lives in the
/// owning transport module.
#[async_trait]
pub trait ReverseTunnelResponderServerImpl: Send {
    async fn serve(
        self: Box<Self>,
        replacement_rx: ReplaceConnHandlerRx<ReverseTunnelResponderHandler>,
    ) -> AnyResult;
}

/// Typed key for one reverse-tunnel responder transport's loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResponderLoaderKind(&'static str);
impl ResponderLoaderKind {
    pub const fn new(kind: &'static str) -> Self {
        Self(kind)
    }
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Config and runtime behavior for one reverse-tunnel responder transport.
#[async_trait]
pub trait ReverseTunnelResponderTransport: Debug + Send + Sync + 'static {
    fn virtual_protocol(&self) -> &'static str;
    fn physical_protocol(&self) -> &'static str;
    fn loader_kind(&self) -> ResponderLoaderKind;
    fn listen_addr(&self) -> &RouteAddr;
    fn header_key(&self) -> &ConfigBuilder;
    fn responder_identity(&self) -> Arc<str>;
    async fn build_server(
        &self,
        runtime: Runtime,
    ) -> Result<Box<dyn ReverseTunnelResponderServerImpl>, BuildError>;
}

/// Registration point for one physical reverse-tunnel transport.
pub trait ReverseTunnelTransportSpec: Send + Sync {
    fn physical_protocol(&self) -> &'static str;
    fn block_name(&self) -> &'static str;
    fn responder_loader_kind(&self) -> ResponderLoaderKind;
    fn parse_initiator(
        &self,
        block: serde_json::Value,
    ) -> Result<Box<dyn ReverseTunnelInitiatorTransport>, BuildError>;
    fn parse_responder(
        &self,
        block: serde_json::Value,
    ) -> Result<Box<dyn ReverseTunnelResponderTransport>, BuildError>;
}

/// Guard that keeps a responder's named stream/UDP registrations and active
/// session gauge alive for the lifetime of its tunnel session.
pub struct ReverseTunnelRegistrationGuard {
    pub(crate) _stream: common::proxy_runtime::connect::stream::NamedStreamRegistration,
    pub(crate) _udp: common::proxy_runtime::connect::udp::NamedUdpRegistration,
    pub(crate) _active: super::responder::ActiveSessionGauge,
}
