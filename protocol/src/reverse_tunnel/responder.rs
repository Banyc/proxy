//! The responder side of a reverse tunnel: validates the initiator's
//! registration and registers named stream/UDP connectors on the incoming
//! tunnel. Physical listeners and transport sessions live in the transport
//! modules implementing [`super::transport::ReverseTunnelResponderTransport`].

use std::{io, sync::Arc, time::Instant};

use async_trait::async_trait;
use common::{
    header::codec::{timed_read_header_async, timed_write_header_async},
    loading,
    proxy_runtime::{
        connect::{
            stream::NamedStreamConnect,
            udp::{NamedUdpConnect, UdpConnection},
        },
        context::{StreamRuntime, UdpRuntime},
    },
    stream_runtime::IoConnection,
};
use metrics::{counter, gauge};
use tokio_chacha20::config::Config;

use crate::stream_proto::streams::mux::{
    AddressedMuxStream, MuxFlowKind, SocketAddrPair, write_flow_kind,
};

use super::{
    loading::BuildError,
    transport::{ReverseTunnelRegistrationGuard, ReverseTunnelStreamOpener},
    validate_reverse_tunnel_name,
    wire::{
        REGISTER_VERSION, RegisterError, RegisterRequest, RegisterResponse,
        ReverseTunnelSessionError,
    },
};

#[derive(Debug)]
struct RegisteredTunnel {
    opener: Arc<dyn ReverseTunnelStreamOpener>,
    addr: SocketAddrPair,
    connected_at: Instant,
}

#[derive(Debug)]
struct RegisteredUdpTunnel {
    opener: Arc<dyn ReverseTunnelStreamOpener>,
    addr: SocketAddrPair,
    connected_at: Instant,
}

#[async_trait]
impl NamedStreamConnect for RegisteredTunnel {
    async fn connect(&self) -> io::Result<Box<dyn IoConnection>> {
        let (reader, mut writer) = self.opener.open().await?;
        write_flow_kind(&mut writer, MuxFlowKind::Stream).await?;
        counter!("revtun.stream.opened").increment(1);
        let stream = AddressedMuxStream::new(
            tokio_chacha20::stream::DuplexStream::new(reader, writer),
            self.addr,
        );
        Ok(Box::new(stream))
    }
    fn session_stats(&self) -> Option<String> {
        Some(format!(
            "peer={},uptime={:?}",
            self.addr.peer_addr,
            self.connected_at.elapsed()
        ))
    }
}

#[async_trait]
impl NamedUdpConnect for RegisteredUdpTunnel {
    async fn connect(&self) -> io::Result<UdpConnection> {
        let (reader, mut writer) = self.opener.open().await?;
        write_flow_kind(&mut writer, MuxFlowKind::Udp).await?;
        counter!("revtun.udp.opened").increment(1);
        Ok(UdpConnection::mux_io(
            reader,
            writer,
            self.addr.local_addr,
            self.addr.peer_addr,
        ))
    }
    fn session_stats(&self) -> Option<String> {
        Some(format!(
            "peer={},uptime={:?}",
            self.addr.peer_addr,
            self.connected_at.elapsed()
        ))
    }
}

#[derive(Debug)]
pub struct ReverseTunnelResponderHandler {
    pub(crate) registration_crypto: Config,
    pub(crate) stream_runtime: StreamRuntime,
    pub(crate) udp_runtime: UdpRuntime,
}
impl loading::HandleConn for ReverseTunnelResponderHandler {}

impl ReverseTunnelResponderHandler {
    pub(crate) async fn register<Stream>(
        &self,
        stream: &mut Stream,
    ) -> Result<Arc<str>, ReverseTunnelSessionError>
    where
        Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let validator =
            ae::anti_replay::ValidatorRef::Replay(&self.stream_runtime.replay_validator);
        let request: RegisterRequest = timed_read_header_async(
            stream,
            *self.registration_crypto.key(),
            &validator,
            common::STREAM_IO_TIMEOUT,
        )
        .await?;
        let result = if request.version != REGISTER_VERSION {
            Err(RegisterError::UnsupportedVersion)
        } else if validate_reverse_tunnel_name(&request.name).is_err() {
            Err(RegisterError::InvalidName)
        } else {
            Ok(())
        };
        timed_write_header_async(
            stream,
            &RegisterResponse {
                result: result.clone(),
            },
            *self.registration_crypto.key(),
            common::STREAM_IO_TIMEOUT,
        )
        .await?;
        result.map_err(ReverseTunnelSessionError::Registration)?;
        Ok(request.name)
    }

    pub(crate) fn register_session(
        &self,
        virtual_protocol: &'static str,
        name: Arc<str>,
        opener: Arc<dyn ReverseTunnelStreamOpener>,
        addr: SocketAddrPair,
        connected_at: Instant,
    ) -> ReverseTunnelRegistrationGuard {
        let connector = Arc::new(RegisteredTunnel {
            opener: Arc::clone(&opener),
            addr,
            connected_at,
        });
        let stream_registration = self.stream_runtime.connector_table.register_named(
            Arc::from(virtual_protocol),
            Arc::clone(&name),
            connector,
        );
        let udp_connector = Arc::new(RegisteredUdpTunnel {
            opener,
            addr,
            connected_at,
        });
        let udp_registration = self.udp_runtime.connector.register_named(
            Arc::from(virtual_protocol),
            Arc::clone(&name),
            udp_connector,
        );
        let active = registered(&name, virtual_protocol);
        ReverseTunnelRegistrationGuard {
            _stream: stream_registration,
            _udp: udp_registration,
            _active: active,
        }
    }
}

fn registered(name: &str, virtual_protocol: &'static str) -> ActiveSessionGauge {
    tracing::info!(
        name,
        protocol = virtual_protocol,
        "Reverse tunnel registered"
    );
    counter!("revtun.registration.accepted").increment(1);
    gauge!("revtun.active_sessions").increment(1.);
    ActiveSessionGauge
}

#[derive(Debug)]
pub(crate) struct ActiveSessionGauge;
impl Drop for ActiveSessionGauge {
    fn drop(&mut self) {
        gauge!("revtun.active_sessions").decrement(1.);
    }
}

pub(crate) fn responder_handler(
    header_key: tokio_chacha20::config::ConfigBuilder,
    runtime: common::proxy_runtime::context::Runtime,
) -> Result<ReverseTunnelResponderHandler, BuildError> {
    let registration_crypto = header_key
        .build()
        .map_err(|error| BuildError::HeaderCrypto(error.source.to_string()))?;
    Ok(ReverseTunnelResponderHandler {
        registration_crypto,
        stream_runtime: runtime.stream,
        udp_runtime: runtime.udp,
    })
}
