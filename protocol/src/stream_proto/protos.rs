use std::sync::Arc;

use common::{
    connect::{ConnectorConfigReader, ConnectorResetSignal},
    error::AnyResult,
    proxy_runtime::connect::{stream::StreamConnect, udp::UdpMuxDialer},
};
pub enum StreamProtocolConnector {
    StreamOnly(Arc<dyn StreamConnect>),
    StreamAndUdpMux {
        stream: Arc<dyn StreamConnect>,
        dialer: Arc<dyn UdpMuxDialer>,
    },
}

pub type StreamConnectorBuilder = fn(
    ConnectorConfigReader,
    ConnectorResetSignal,
    &mut tokio::task::JoinSet<AnyResult>,
) -> StreamProtocolConnector;

#[derive(Clone, Copy)]
pub struct StreamProtocolSpec {
    pub name: &'static str,
    pub build: StreamConnectorBuilder,
}

pub const STREAM_PROTOS: &[StreamProtocolSpec] = &[
    crate::stream_proto::streams::tcp::proxy_server::STREAM_SPEC,
    crate::stream_proto::streams::tcp_mux::STREAM_SPEC,
    crate::stream_proto::streams::kcp::STREAM_SPEC,
    crate::stream_proto::streams::mptcp::STREAM_SPEC,
    crate::stream_proto::streams::rtp::STREAM_SPEC,
    crate::stream_proto::streams::rtp_mux::STREAM_SPEC,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_protocol_rows_cover_the_wire_names_once() {
        let names: Vec<&str> = STREAM_PROTOS.iter().map(|spec| spec.name).collect();
        let expected = [
            crate::stream_proto::streams::tcp::TCP_PROTOCOL,
            crate::stream_proto::streams::tcp_mux::TCP_MUX_PROTOCOL,
            crate::stream_proto::streams::kcp::KCP_PROTOCOL,
            crate::stream_proto::streams::mptcp::MPTCP_PROTOCOL,
            crate::stream_proto::streams::rtp::RTP_PROTOCOL,
            crate::stream_proto::streams::rtp_mux::RTP_MUX_PROTOCOL,
        ];
        assert_eq!(names, expected);
        assert_eq!(
            names,
            ["tcp", "tcpmux", "kcp", "mptcp", "rtp", "rtpmux"],
            "wire names must stay pinned independently of the constants"
        );
        assert!(!names.contains(&"rtpmuxfec"));
        let mut dedup = names.clone();
        dedup.sort_unstable();
        dedup.dedup();
        assert_eq!(dedup.len(), names.len(), "duplicate stream protocol row");
    }

    #[tokio::test]
    async fn stream_protocol_rows_declare_their_udp_mux_capability_explicitly() {
        let (config, _updater) =
            common::connect::connector_config_cell(common::connect::ConnectorConfig::default());
        let mut capabilities = Vec::new();
        for spec in STREAM_PROTOS {
            let mut drivers = tokio::task::JoinSet::new();
            let reset = ConnectorResetSignal(common::notify::Notify::new());
            let connector = (spec.build)(config.clone(), reset, &mut drivers);
            capabilities.push((
                spec.name,
                matches!(connector, StreamProtocolConnector::StreamAndUdpMux { .. }),
            ));
        }
        assert_eq!(
            capabilities,
            [
                ("tcp", false),
                ("tcpmux", true),
                ("kcp", false),
                ("mptcp", false),
                ("rtp", false),
                ("rtpmux", true),
            ]
        );
    }
}
