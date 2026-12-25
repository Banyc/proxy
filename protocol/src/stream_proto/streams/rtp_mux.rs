use common::{
    loading,
    proxy_runtime::{
        conn_handler::{
            ListenerBindError,
            stream::{StreamProxyConnHandlerBuilder, StreamProxyServerBuildError},
        },
        context::{Runtime, UdpRuntime},
    },
    session::SessionSpawner,
};
use serde::Deserialize;
use std::{io, net::SocketAddr, sync::Arc};
use thiserror::Error;
use tokio::net::ToSocketAddrs;
mod connector;
mod server;
pub use super::mux::{ConnectorDriverError, MuxConnectorDriver};
use crate::stream_proto::streams::mux::{
    MuxProxyHandler, MuxProxyUdpBuildError, build_udp_proxy_handler,
};
pub use connector::RtpMuxConnector;
pub use server::{RtpMuxServer, ServeError};
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtpMuxListenerProtocolConfig {
    pub header_key: tokio_chacha20::config::ConfigBuilder,
    pub payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
    /// The bulk lane's port; when absent it is the interactive address's
    /// port plus one (rtp_mux's adjacent-pair derivation).
    #[serde(default)]
    pub bulk_port: Option<u16>,
    /// Opt into the eight-zero-byte obfuscation nonce prefix for this
    /// listener's writers (probes included). Default false keeps full random
    /// 24-byte nonces.
    #[serde(default)]
    pub zero_nonce_prefix: bool,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtpMuxProxyServerConfig {
    pub listen_addr: Arc<str>,
    #[serde(default)]
    pub allow_loopback: bool,
    #[serde(default)]
    pub speed_limit: Option<f64>,
    pub rtp_mux: RtpMuxListenerProtocolConfig,
}
impl RtpMuxProxyServerConfig {
    pub fn into_builder(
        self,
        runtime: Runtime,
        cc_link: Option<rtp::cc::CcSignalHub>,
    ) -> RtpMuxProxyServerBuilder {
        let listen_addr = Arc::clone(&self.listen_addr);
        let zero_nonce_prefix = self.rtp_mux.zero_nonce_prefix;
        let bulk_port = self.rtp_mux.bulk_port;
        let inner = StreamProxyConnHandlerBuilder::from_parts(
            self.rtp_mux.header_key,
            self.rtp_mux.payload_key,
            self.allow_loopback,
            self.speed_limit,
            runtime.stream,
            listen_addr,
        );
        RtpMuxProxyServerBuilder {
            listen_addr: self.listen_addr,
            bulk_port,
            zero_nonce_prefix,
            inner,
            udp_context: runtime.udp,
            cc_link,
        }
    }
}
#[derive(Debug, Clone)]
pub struct RtpMuxProxyServerBuilder {
    pub listen_addr: Arc<str>,
    pub bulk_port: Option<u16>,
    pub zero_nonce_prefix: bool,
    pub inner: StreamProxyConnHandlerBuilder,
    pub udp_context: UdpRuntime,
    /// The process-level per-egress-path congestion-signalling router, shared
    /// with the connector table; `server` always sets it.
    pub cc_link: Option<rtp::cc::CcSignalHub>,
}
impl loading::Build for RtpMuxProxyServerBuilder {
    type ConnHandler = MuxProxyHandler;
    type Server = RtpMuxServer<Self::ConnHandler>;
    type Err = RtpMuxProxyServerBuildError;
    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        let listen_addr = self.listen_addr.clone();
        let bulk_port = self.bulk_port;
        let zero_nonce_prefix = self.zero_nonce_prefix;
        let session_spawner = self.inner.stream_context.session_spawner.clone();
        let cc_link = self.cc_link.clone();
        let handler = self.build_conn_handler()?;
        build_rtp_mux_proxy_server(
            listen_addr.as_ref(),
            bulk_port,
            zero_nonce_prefix,
            handler,
            session_spawner,
            cc_link,
        )
        .await
        .map_err(Into::into)
    }
    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        let stream = self
            .inner
            .clone()
            .build()
            .map_err(RtpMuxProxyServerBuildError::Hook)?;
        let udp = build_udp_proxy_handler(
            self.inner.header_key,
            self.inner.payload_key,
            self.udp_context,
            self.inner.allow_loopback,
        )
        .map_err(RtpMuxProxyServerBuildError::Udp)?;
        Ok(MuxProxyHandler { stream, udp })
    }
    fn key(&self) -> &Arc<str> {
        &self.listen_addr
    }
}
#[derive(Debug, Error)]
pub enum RtpMuxProxyServerBuildError {
    #[error("{0}")]
    Hook(#[from] StreamProxyServerBuildError),
    #[error("{0}")]
    Udp(#[from] MuxProxyUdpBuildError),
    #[error("{0}")]
    Server(#[from] ListenerBindError),
}
pub async fn build_rtp_mux_proxy_server(
    listen_addr: impl ToSocketAddrs + Clone + std::fmt::Debug,
    bulk_port: Option<u16>,
    zero_nonce_prefix: bool,
    handler: MuxProxyHandler,
    session_spawner: SessionSpawner,
    cc_link: Option<rtp::cc::CcSignalHub>,
) -> Result<RtpMuxServer<MuxProxyHandler>, ListenerBindError> {
    let interactive_addr = tokio::net::lookup_host(listen_addr.clone())
        .await
        .map_err(ListenerBindError)?
        .next()
        .ok_or_else(|| {
            ListenerBindError(io::Error::new(
                io::ErrorKind::InvalidInput,
                "interactive listen address resolved to no socket address",
            ))
        })?;
    let bulk_listen_addr = bulk_port.map(|port| SocketAddr::new(interactive_addr.ip(), port));
    let server = ::rtp_mux::RtpMuxServer::bind(
        interactive_addr,
        ::rtp_mux::RtpMuxServerConfig {
            obfuscation_key: Some(::rtp_mux::ObfuscationKey::from_bytes(
                *handler.stream.header_crypto().key(),
            )),
            zero_nonce_prefix,
            cc_link,
            bulk_listen_addr,
        },
    )
    .await
    .map_err(ListenerBindError)?;
    Ok(RtpMuxServer::from_core(server, handler, session_spawner))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_config_rejects_removed_fec_option() {
        let error = serde_json::from_str::<RtpMuxProxyServerConfig>(
            r#"{ "listen_addr": "127.0.0.1:7000", "rtp_mux": { "header_key": "aGVsbG8", "fec": true } }"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("fec"), "{error}");
    }

    #[test]
    fn server_config_owns_bulk_port_and_zero_nonce_prefix_and_rejects_old_keys() {
        let default = serde_json::from_str::<RtpMuxProxyServerConfig>(
            r#"{ "listen_addr": "127.0.0.1:7000", "rtp_mux": { "header_key": "aGVsbG8" } }"#,
        )
        .unwrap();
        assert!(!default.rtp_mux.zero_nonce_prefix);
        assert_eq!(default.rtp_mux.bulk_port, None);
        let opted = serde_json::from_str::<RtpMuxProxyServerConfig>(
            r#"{ "listen_addr": "127.0.0.1:7000", "rtp_mux": { "header_key": "aGVsbG8", "bulk_port": 123, "zero_nonce_prefix": true } }"#,
        )
        .unwrap();
        assert!(opted.rtp_mux.zero_nonce_prefix);
        assert_eq!(opted.rtp_mux.bulk_port, Some(123));
        let old_flat = serde_json::from_str::<RtpMuxProxyServerConfig>(
            r#"{ "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8" }"#,
        );
        assert!(old_flat.is_err(), "flat listener keys must be rejected");
        let old_bulk_addr = serde_json::from_str::<RtpMuxProxyServerConfig>(
            r#"{ "listen_addr": "127.0.0.1:7000", "rtp_mux": { "header_key": "aGVsbG8", "bulk_listen_addr": "0.0.0.0:123" } }"#,
        );
        assert!(
            old_bulk_addr.is_err(),
            "bulk_listen_addr is replaced by the listener's bulk_port"
        );
    }
}
