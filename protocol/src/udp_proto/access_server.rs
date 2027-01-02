use std::{collections::HashMap, io, sync::Arc};

use crate::route::{HopConfig, Registries, RouteSelector, RouteSelectorBuilder};
use async_speed_limit::Limiter;
use common::{
    addr::{InternetAddr, InternetAddrStr},
    config::{Merge, SharableConfig, merge_map},
    error::AnyError,
    loading,
    matcher::Matcher,
    proxy_runtime::{
        client::{self, udp::UdpProxyClient},
        conn::udp::{FlowKey, UpstreamAddr},
        connect::stream::StreamConnectorTable,
        context::{Runtime, UdpRuntime},
        relay::udp::{CopyBiError, CopyBidirectional, DownstreamParts, UpstreamParts},
    },
    route::{ProbeFutures, ProbeRtt, RouteSelectorBuildError},
    udp_runtime::{
        Packet,
        server::{UdpPacketRoute, UdpServer, UdpServerHandleConn},
    },
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::{ToSocketAddrs, UdpSocket};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use udp_listener::Conn;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct UdpAccessSection {
    #[serde(default)]
    #[serde(alias = "proxy_group")]
    pub conn_selector: HashMap<Arc<str>, RouteSelectorBuilder>,
}
impl Merge for UdpAccessSection {
    type Error = AnyError;

    fn merge(self, other: Self) -> Result<Self, Self::Error>
    where
        Self: Sized,
    {
        let conn_selector = merge_map(self.conn_selector, other.conn_selector)?;
        Ok(Self { conn_selector })
    }
}

struct UdpAccessPrepared<'a> {
    conn_selector: HashMap<Arc<str>, RouteSelector>,
    conn: &'a HashMap<Arc<str>, HopConfig>,
    matcher: Arc<HashMap<Arc<str>, Matcher>>,
    tracer: Arc<dyn ProbeRtt<HopConfig> + Send + Sync>,
    connector_table: &'a Arc<StreamConnectorTable>,
    cancellation: CancellationToken,
}
impl crate::access_server::AccessDatagramContext for UdpAccessPrepared<'_> {
    fn conn_selector(&self) -> &HashMap<Arc<str>, RouteSelector> {
        &self.conn_selector
    }
    fn registries(&self) -> Registries<'_> {
        Registries {
            conn: self.conn,
            matcher: &self.matcher,
            conn_selector: &self.conn_selector,
            tracer: &self.tracer,
            connector_table: self.connector_table,
            cancellation: self.cancellation.clone(),
        }
    }
    fn upstream_route(&self) -> fn(InternetAddr) -> common::proxy_runtime::conn::udp::UpstreamAddr {
        access_upstream
    }
}

pub struct UdpDatagramModule;
impl crate::access_server::sealed::Sealed for UdpDatagramModule {}
impl crate::access_server::AccessDatagramModule for UdpDatagramModule {
    type Config = UdpAccessSection;

    fn prepare<'a>(
        config: Self::Config,
        conn: &'a HashMap<Arc<str>, HopConfig>,
        matcher: Arc<HashMap<Arc<str>, Matcher>>,
        connector_table: &'a Arc<StreamConnectorTable>,
        cancellation: CancellationToken,
        runtime: &Runtime,
        probes: &mut ProbeFutures,
    ) -> Result<Box<dyn crate::access_server::AccessDatagramContext + 'a>, AnyError> {
        let tracer: Arc<dyn ProbeRtt<HopConfig> + Send + Sync> =
            Arc::new(crate::udp_proto::UdpTracer::new(runtime.udp.clone()));
        let empty = HashMap::new();
        let registries = Registries {
            conn,
            matcher: &matcher,
            conn_selector: &empty,
            tracer: &tracer,
            connector_table,
            cancellation: cancellation.clone(),
        };
        let conn_selector =
            crate::access_server::resolve_conn_selector(&registries, config.conn_selector, probes)?;
        Ok(Box::new(UdpAccessPrepared {
            conn_selector,
            conn,
            matcher,
            tracer,
            connector_table,
            cancellation,
        }))
    }
}

/// The shared routed upstream for datagram access servers whose packet
/// carries a destination address.
pub(in crate::udp_proto) fn access_upstream(destination: InternetAddr) -> UpstreamAddr {
    UpstreamAddr(crate::udp_proto::route_addr(destination))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpAccessServerConfig {
    pub listen_addr: Arc<str>,
    pub destination: InternetAddrStr,
    pub conn_selector: SharableConfig<RouteSelectorBuilder>,
    pub speed_limit: Option<f64>,
}
impl UdpAccessServerConfig {
    pub fn into_builder(
        self,
        conn_selector: &HashMap<Arc<str>, RouteSelector>,
        registries: &Registries<'_>,
        udp_runtime: UdpRuntime,
        probes: &mut ProbeFutures,
    ) -> Result<UdpAccessServerBuilder, UdpAccessBuildError> {
        let conn_selector = match self.conn_selector {
            SharableConfig::SharingKey(key) => conn_selector
                .get(&key)
                .ok_or_else(|| UdpAccessBuildError::ProxyGroupKeyNotFound(key.clone()))?
                .clone(),
            SharableConfig::Private(x) => x.resolve(registries, probes)?,
        };

        Ok(UdpAccessServerBuilder {
            listen_addr: self.listen_addr,
            destination: self.destination,
            conn_selector,
            speed_limit: self.speed_limit.unwrap_or(f64::INFINITY),
            udp_runtime,
        })
    }
}
#[derive(Debug, Error)]
pub enum UdpAccessBuildError {
    #[error("Proxy group key not found: {0}")]
    ProxyGroupKeyNotFound(Arc<str>),
    #[error("{0}")]
    ProxyGroup(#[from] RouteSelectorBuildError),
}

#[derive(Debug, Clone)]
pub struct UdpAccessServerBuilder {
    listen_addr: Arc<str>,
    destination: InternetAddrStr,
    conn_selector: RouteSelector,
    speed_limit: f64,
    udp_runtime: UdpRuntime,
}
impl loading::Build for UdpAccessServerBuilder {
    type ConnHandler = UdpAccessConnHandler;
    type Server = UdpServer<Self::ConnHandler>;
    type Err = io::Error;

    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_addr = self.listen_addr.clone();
        let access = self.build_conn_handler()?;
        let server = access.build(listen_addr.as_ref()).await?;
        Ok(server)
    }

    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        Ok(UdpAccessConnHandler::new(
            self.conn_selector,
            self.destination.0,
            self.speed_limit,
            self.udp_runtime,
        ))
    }
}

#[derive(Debug)]
pub struct UdpAccessConnHandler {
    conn_selector: RouteSelector,
    destination: InternetAddr,
    speed_limiter: Limiter,
    udp_runtime: UdpRuntime,
}
impl loading::HandleConn for UdpAccessConnHandler {}
impl UdpAccessConnHandler {
    pub fn new(
        route_table: RouteSelector,
        destination: InternetAddr,
        speed_limit: f64,
        udp_runtime: UdpRuntime,
    ) -> Self {
        Self {
            conn_selector: route_table,
            destination,
            speed_limiter: Limiter::new(speed_limit),
            udp_runtime,
        }
    }

    pub async fn build(self, listen_addr: impl ToSocketAddrs) -> io::Result<UdpServer<Self>> {
        let listener = tokio::net::UdpSocket::bind(listen_addr).await?;
        let session_spawner = self.udp_runtime.session_spawner.clone();
        Ok(UdpServer::new(listener, self, session_spawner))
    }

    async fn proxy(&self, conn: Conn<UdpSocket, FlowKey, Packet>) -> Result<(), AccessProxyError> {
        let chain = match &self.conn_selector {
            common::route::RouteSelector::Empty => [].into(),
            common::route::RouteSelector::Some(non_empty_conn_selector) => {
                non_empty_conn_selector.choose_chain().chain.clone()
            }
        };
        let upstream = UdpProxyClient::establish(
            chain,
            crate::udp_proto::route_addr(self.destination.clone()),
            &self.udp_runtime,
        )
        .await?;
        let upstream_remote = upstream.remote_addr().clone();
        let (upstream_read, upstream_write) = upstream.into_split();
        let speed_limiter = self.speed_limiter.clone();
        let session_table = self.udp_runtime.session_table.clone();
        let retention = self.udp_runtime.retention.clone();
        let upstream_local = upstream_read.local_addr();
        let flow = conn
            .conn_key()
            .routed_flow()
            .cloned()
            .ok_or(AccessProxyError::InvalidFlowKey)?;
        let (dn_read, dn_write) = conn.split();
        let io_copy = CopyBidirectional {
            flow,
            upstream: UpstreamParts {
                read: upstream_read,
                write: upstream_write,
            },
            downstream: DownstreamParts {
                read: dn_read,
                write: dn_write,
            },
            speed_limiter,
            payload_crypto: None,
            response_header: None,
            retention,
        };
        let _ = io_copy
            .serve_as_access_server(session_table, upstream_local, upstream_remote, "UDP")
            .await;
        Ok(())
    }
}
#[derive(Debug, Error)]
pub enum AccessProxyError {
    #[error("Failed to establish proxy chain: {0}")]
    Establish(#[from] client::udp::EstablishError),
    #[error("Failed to copy: {0}")]
    Copy(#[from] CopyBiError),
    #[error("UDP flow key is not a routed flow")]
    InvalidFlowKey,
}
impl UdpServerHandleConn for UdpAccessConnHandler {
    fn parse_packet_route(&self, _buf: &mut io::Cursor<&[u8]>) -> Option<UdpPacketRoute> {
        Some(UdpPacketRoute::Routed {
            flow_id: None,
            upstream: Some(access_upstream(self.destination.clone())),
        })
    }

    async fn handle_flow(&self, accepted: Conn<UdpSocket, FlowKey, Packet>) {
        let res = self.proxy(accepted).await;
        match res {
            Ok(()) => (),
            Err(e) => {
                warn!(%e, "Failed to proxy");
            }
        }
    }
}

impl loading::ReloadIdentity for UdpAccessServerBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.listen_addr.clone()
    }
}
impl crate::access_server::AccessServerConfigKind for UdpAccessServerConfig {
    type ConnHandler = UdpAccessConnHandler;
    type Server = UdpServer<UdpAccessConnHandler>;
    type Builder = UdpAccessServerBuilder;
    fn into_builder(
        self,
        context: &crate::access_server::AccessPrepareContext<'_>,
        probes: &mut ProbeFutures,
    ) -> Result<Self::Builder, common::error::AnyError> {
        let registries = context.datagram.registries();
        Ok(UdpAccessServerConfig::into_builder(
            self,
            context.datagram.conn_selector(),
            &registries,
            context.runtime.udp.clone(),
            probes,
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ae::anti_replay::TimeValidator;
    use common::{
        connect::{ConnectorConfig, connector_config_cell},
        proxy_runtime::connect::udp::UdpConnector,
        route::RouteSelector,
        udp_runtime::server::UdpPacketRoute,
    };
    use std::time::Duration;

    fn udp_runtime() -> UdpRuntime {
        UdpRuntime {
            session_table: None,
            time_validator: Arc::new(TimeValidator::new(Duration::from_secs(1))),
            connector: Arc::new(UdpConnector::new(
                connector_config_cell(ConnectorConfig::default()).0,
            )),
            session_spawner: {
                let (spawner, _rx) = common::session::SessionSpawner::channel();
                spawner
            },
            retention: {
                let (_actor, sender) = common::lifecycle::retention::RetentionActor::new();
                sender
            },
        }
    }

    #[test]
    fn udp_access_schema_rejects_route_table_and_accepts_conn_selector() {
        let empty: UdpAccessSection = serde_json::from_str("{}").unwrap();
        assert!(empty.conn_selector.is_empty());
        assert!(
            serde_json::from_str::<UdpAccessSection>(
                r#"{"route_table": {"default": [{"matcher": {}, "action": "block"}]}}"#
            )
            .is_err(),
            "udp access route_table is dead schema and must be rejected"
        );
        let selector: UdpAccessSection =
            serde_json::from_str(r#"{"conn_selector": {"default": {"chains": []}}}"#).unwrap();
        assert!(selector.conn_selector.contains_key("default"));
    }

    /// Accepted datagrams route to the configured destination under a
    /// routed key.
    #[test]
    fn a_routed_access_packet_carries_the_configured_destination_as_its_upstream() {
        let destination: InternetAddr = "10.0.0.7:9000".parse().unwrap();
        let handler = UdpAccessConnHandler::new(
            RouteSelector::Empty,
            destination.clone(),
            f64::INFINITY,
            udp_runtime(),
        );
        let route = UdpServerHandleConn::parse_packet_route(&handler, &mut io::Cursor::new(&[]));
        assert_eq!(
            route,
            Some(UdpPacketRoute::Routed {
                flow_id: None,
                upstream: Some(access_upstream(destination)),
            })
        );
    }
}
