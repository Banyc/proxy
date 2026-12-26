use async_trait::async_trait;
use common::{
    connect::{ConnectorBindReader, ConnectorResetSignal},
    proxy_runtime::connect::{
        stream::{StreamConnect, StreamObfuscation},
        udp::{UdpConnection, UdpMuxDialer},
    },
    stream_runtime::{HasIoAddr, IoConnection, OwnedIoStream},
};
use rtp_mux::LaneClass;
use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, RwLock},
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::stream_proto::streams::mux::{
    ConnectorDriverError, MuxConnectorDriver, MuxFlowKind, write_flow_kind,
};
#[derive(Debug)]
pub struct RtpMuxConnector {
    inner: Arc<::rtp_mux::RtpMuxConnector>,
    bulk_ports: Arc<RwLock<HashMap<SocketAddr, u16>>>,
}

impl RtpMuxConnector {
    pub fn new(
        config: ConnectorBindReader,
        reset: ConnectorResetSignal,
        cc_link: Option<rtp::cc::CcSignalHub>,
    ) -> (Self, MuxConnectorDriver) {
        let bulk_ports = Arc::new(RwLock::new(HashMap::new()));
        let addr_bulk_ports = Arc::clone(&bulk_ports);
        let bind = Arc::new(move |addr: SocketAddr| config.bind_addr_for(addr));
        let mut connector_config = ::rtp_mux::RtpMuxConnectorConfig::standard(bind);
        connector_config.bulk_addr =
            Arc::new(move |interactive: SocketAddr| {
                match addr_bulk_ports.read().unwrap().get(&interactive).copied() {
                    Some(bulk) => Ok(SocketAddr::new(interactive.ip(), bulk)),
                    None => ::rtp_mux::bulk_lane_addr(interactive),
                }
            });
        // The process-level per-egress-path congestion-signalling router,
        // shared with every other connector and server in this process. The
        // `server` always passes `Some`, so this is on for every mux session.
        connector_config.cc_link = cc_link;
        let (inner, inner_driver) = ::rtp_mux::RtpMuxConnector::with_config(connector_config);
        let inner = Arc::new(inner);
        let reset_driver = {
            let inner = Arc::clone(&inner);
            async move {
                let mut waiter = reset.0.subscription();
                loop {
                    waiter.notified().await;
                    if inner.reset().await.is_err() {
                        break;
                    }
                }
            }
        };
        let driver = MuxConnectorDriver::new(async move {
            tokio::select! {
                () = inner_driver => ConnectorDriverError::ConnectorExited,
                () = reset_driver => ConnectorDriverError::ResetListenerExited,
            }
        });
        (Self { inner, bulk_ports }, driver)
    }

    fn remember_bulk_port(&self, addr: SocketAddr, bulk_port: Option<u16>) {
        let changed = {
            let mut ports = self.bulk_ports.write().unwrap();
            match bulk_port {
                Some(port) => match ports.insert(addr, port) {
                    Some(old) => old != port,
                    None => false,
                },
                None => ports.remove(&addr).is_some(),
            }
        };
        if changed {
            self.inner.force_redial(addr);
        }
    }
}
#[async_trait]
impl StreamConnect for RtpMuxConnector {
    async fn connect(
        &self,
        addr: SocketAddr,
        obfuscation: StreamObfuscation,
    ) -> io::Result<Box<dyn IoConnection>> {
        let (ports, zero_nonce_prefix) =
            crate::stream_proto::streams::rtp_mux::decode_rtp_mux_dial_params(
                &obfuscation.route_params,
            )
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "missing rtp_mux dial parameters",
                )
            })?;
        self.remember_bulk_port(addr, Some(ports.bulk_port()));
        let mut stream = self
            .inner
            .connect_stream_with_lane_and_obfuscation(
                addr,
                LaneClass::Interactive,
                obfuscation.key.map(::rtp_mux::ObfuscationKey::from_bytes),
                Some(zero_nonce_prefix),
            )
            .await?;
        write_flow_kind(&mut stream, MuxFlowKind::Stream).await?;
        Ok(Box::new(ProxyRtpMuxClientStream(stream)))
    }
    fn reset_addr(&self, addr: SocketAddr) {
        self.inner.force_redial(addr);
    }
    fn reoptimize(&self, addr: SocketAddr) {
        self.inner.reoptimize(addr);
    }
    fn session_stats(&self, addr: SocketAddr) -> Option<String> {
        self.inner
            .probe_session(addr)
            .and_then(|session| session.stats())
            .map(|stats| stats.to_string())
    }
    fn reports_session_stats(&self) -> bool {
        true
    }
}
#[async_trait]
impl UdpMuxDialer for RtpMuxConnector {
    async fn dial_udp(
        &self,
        addr: SocketAddr,
        obfuscation: StreamObfuscation,
    ) -> io::Result<UdpConnection> {
        let (ports, zero_nonce_prefix) =
            crate::stream_proto::streams::rtp_mux::decode_rtp_mux_dial_params(
                &obfuscation.route_params,
            )
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "missing rtp_mux dial parameters",
                )
            })?;
        self.remember_bulk_port(addr, Some(ports.bulk_port()));
        let mut stream = self
            .inner
            .connect_stream_with_lane_and_obfuscation(
                addr,
                LaneClass::Interactive,
                obfuscation.key.map(::rtp_mux::ObfuscationKey::from_bytes),
                Some(zero_nonce_prefix),
            )
            .await?;
        write_flow_kind(&mut stream, MuxFlowKind::Udp).await?;
        let addr = stream.addr();
        let (reader, writer) = tokio::io::split(stream);
        Ok(UdpConnection::mux_io(
            reader,
            writer,
            addr.local_addr,
            addr.peer_addr,
        ))
    }
}
#[derive(Debug)]
struct ProxyRtpMuxClientStream(::rtp_mux::ClientStream);
impl AsyncRead for ProxyRtpMuxClientStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl AsyncWrite for ProxyRtpMuxClientStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
impl OwnedIoStream for ProxyRtpMuxClientStream {}
impl IoConnection for ProxyRtpMuxClientStream {
    fn set_stream_name(&self, name: &str) {
        self.0.set_name(name);
    }
}
impl HasIoAddr for ProxyRtpMuxClientStream {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.0.addr().peer_addr)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.0.addr().local_addr)
    }
}

pub fn build_connector(
    config: common::connect::ConnectorBindReader,
    reset: common::connect::ConnectorResetSignal,
    cc_link: Option<rtp::cc::CcSignalHub>,
    drivers: &mut tokio::task::JoinSet<common::error::AnyResult>,
) -> (
    Arc<dyn common::proxy_runtime::connect::stream::StreamConnect>,
    Option<Arc<dyn common::proxy_runtime::connect::udp::UdpMuxDialer>>,
) {
    let (connector, driver) = RtpMuxConnector::new(config, reset, cc_link);
    crate::stream_proto::streams::mux::spawn_mux_connector(connector, driver, drivers)
}

pub const STREAM_SPEC: crate::stream_proto::protos::StreamProtocolSpec =
    crate::stream_proto::protos::StreamProtocolSpec {
        name: super::RTP_MUX_PROTOCOL,
        build: build_connector,
    };
