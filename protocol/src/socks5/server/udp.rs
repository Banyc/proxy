use std::{collections::HashMap, io, sync::Arc};

use crate::route::{Registries, RouteSelector, RouteSelectorBuilder};
use async_speed_limit::Limiter;
use common::{
    addr::InternetAddr,
    config::SharableConfig,
    loading,
    proxy_runtime::{
        client::{self, udp::UdpProxyClient},
        conn::udp::{FlowKey, UpstreamAddr},
        context::UdpRuntime,
        relay::udp::{CopyBidirectional, DownstreamParts, UpstreamParts},
    },
    route::{ProbeFutures, RouteSelectorBuildError},
    udp_runtime::{
        Packet,
        server::{UdpPacketRoute, UdpServer, UdpServerHandleConn},
    },
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::{ToSocketAddrs, UdpSocket};
use tracing::warn;
use udp_listener::Conn;

use crate::socks5::messages::UdpRequestHeader;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Socks5ServerUdpAccessServerConfig {
    pub listen_addr: Arc<str>,
    pub conn_selector: SharableConfig<RouteSelectorBuilder>,
    pub speed_limit: Option<f64>,
}
impl Socks5ServerUdpAccessServerConfig {
    pub fn into_builder(
        self,
        conn_selector: &HashMap<Arc<str>, RouteSelector>,
        registries: &Registries<'_>,
        udp_runtime: UdpRuntime,
        upstream_route: fn(InternetAddr) -> UpstreamAddr,
        probes: &mut ProbeFutures,
    ) -> Result<Socks5ServerUdpAccessServerBuilder, Socks5UdpBuildError> {
        let conn_selector = match self.conn_selector {
            SharableConfig::SharingKey(key) => conn_selector
                .get(&key)
                .ok_or_else(|| Socks5UdpBuildError::ProxyGroupKeyNotFound(key.clone()))?
                .clone(),
            SharableConfig::Private(x) => x.resolve(registries, probes)?,
        };

        Ok(Socks5ServerUdpAccessServerBuilder {
            listen_addr: self.listen_addr,
            conn_selector,
            speed_limit: self.speed_limit.unwrap_or(f64::INFINITY),
            udp_runtime,
            upstream_route,
        })
    }
}
#[derive(Debug, Error)]
pub enum Socks5UdpBuildError {
    #[error("Proxy group key not found: {0}")]
    ProxyGroupKeyNotFound(Arc<str>),
    #[error("{0}")]
    ProxyGroup(#[from] RouteSelectorBuildError),
}

#[derive(Debug, Clone)]
pub struct Socks5ServerUdpAccessServerBuilder {
    listen_addr: Arc<str>,
    conn_selector: RouteSelector,
    speed_limit: f64,
    udp_runtime: UdpRuntime,
    upstream_route: fn(InternetAddr) -> UpstreamAddr,
}
impl loading::Build for Socks5ServerUdpAccessServerBuilder {
    type ConnHandler = Socks5ServerUdpAccessConnHandler;
    type Server = UdpServer<Self::ConnHandler>;
    type Err = io::Error;

    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_addr = self.listen_addr.clone();
        let access = self.build_conn_handler()?;
        let server = access.build(listen_addr.as_ref()).await?;
        Ok(server)
    }

    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        Ok(Socks5ServerUdpAccessConnHandler::new(
            self.conn_selector,
            self.speed_limit,
            self.udp_runtime,
            self.upstream_route,
        ))
    }
}

#[derive(Debug)]
pub struct Socks5ServerUdpAccessConnHandler {
    conn_selector: RouteSelector,
    speed_limiter: Limiter,
    udp_runtime: UdpRuntime,
    upstream_route: fn(InternetAddr) -> UpstreamAddr,
}
impl loading::HandleConn for Socks5ServerUdpAccessConnHandler {}
impl Socks5ServerUdpAccessConnHandler {
    pub fn new(
        conn_selector: RouteSelector,
        speed_limit: f64,
        udp_runtime: UdpRuntime,
        upstream_route: fn(InternetAddr) -> UpstreamAddr,
    ) -> Self {
        Self {
            conn_selector,
            speed_limiter: Limiter::new(speed_limit),
            udp_runtime,
            upstream_route,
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
            common::route::RouteSelector::Some(conn_selector) => {
                conn_selector.choose_chain().chain.clone()
            }
        };
        let flow = conn
            .conn_key()
            .routed_flow()
            .cloned()
            .ok_or(AccessProxyError::InvalidFlowKey)?;
        let upstream = UdpProxyClient::establish(
            chain,
            flow.upstream.as_ref().unwrap().0.clone(),
            &self.udp_runtime,
        )
        .await?;
        let upstream_remote = upstream.remote_addr().clone();
        let (upstream_read, upstream_write) = upstream.into_split();
        let response_header = {
            let destination = flow.upstream.as_ref().unwrap().0.address().clone();
            move || {
                let mut wtr = Vec::new();
                let udp_request_header = UdpRequestHeader {
                    fragment: 0,
                    destination: destination.clone(),
                };
                futures::executor::block_on(async {
                    udp_request_header.encode(&mut wtr).await.unwrap();
                    wtr.into()
                })
            }
        };
        let speed_limiter = self.speed_limiter.clone();
        let session_table = self.udp_runtime.session_table.clone();
        let retention = self.udp_runtime.retention.clone();
        let upstream_local = upstream_read.local_addr();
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
            response_header: Some(Box::new(response_header)),
            retention,
        };
        let _ = io_copy
            .serve_as_access_server(session_table, upstream_local, upstream_remote, "SOCKS UDP")
            .await;
        Ok(())
    }
}
#[derive(Debug, Error)]
pub enum AccessProxyError {
    #[error("Failed to establish proxy chain: {0}")]
    Establish(#[from] client::udp::EstablishError),
    #[error("UDP flow key is not a routed flow")]
    InvalidFlowKey,
}
impl UdpServerHandleConn for Socks5ServerUdpAccessConnHandler {
    fn parse_packet_route(&self, buf: &mut io::Cursor<&[u8]>) -> Option<UdpPacketRoute> {
        let res = futures::executor::block_on(async move { UdpRequestHeader::decode(buf).await });
        let request_header = match res {
            Ok(header) => header,
            Err(e) => {
                warn!(?e, "Failed to decode UDP request header");
                return None;
            }
        };
        if request_header.fragment != 0 {
            return None;
        }

        Some(UdpPacketRoute::Routed {
            flow_id: None,
            upstream: Some((self.upstream_route)(request_header.destination)),
        })
    }

    async fn handle_flow(&self, accepted: Conn<UdpSocket, FlowKey, Packet>) {
        let res = self.proxy(accepted).await;
        match res {
            Ok(()) => (),
            Err(e) => {
                warn!(?e, "Failed to proxy");
            }
        }
    }
}

impl loading::ReloadIdentity for Socks5ServerUdpAccessServerBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.listen_addr.clone()
    }
}

impl crate::access_server::AccessServerConfigKind for Socks5ServerUdpAccessServerConfig {
    type ConnHandler = Socks5ServerUdpAccessConnHandler;
    type Server = UdpServer<Socks5ServerUdpAccessConnHandler>;
    type Builder = Socks5ServerUdpAccessServerBuilder;
    fn into_builder(
        self,
        context: &crate::access_server::AccessPrepareContext<'_>,
        probes: &mut ProbeFutures,
    ) -> Result<Self::Builder, common::error::AnyError> {
        let registries = context.datagram.registries();
        Ok(Socks5ServerUdpAccessServerConfig::into_builder(
            self,
            context.datagram.conn_selector(),
            &registries,
            context.runtime.udp.clone(),
            context.datagram.upstream_route(),
            probes,
        )?)
    }
}
