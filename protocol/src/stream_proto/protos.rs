use std::sync::Arc;

use common::{
    connect::{ConnectorConfigReader, ConnectorResetSignal},
    error::AnyResult,
    proxy_runtime::connect::{stream::StreamConnect, udp::UdpMuxDialer},
};
use rtp::cc::CcSignalHub;

pub type StreamConnectorBuilder = fn(
    ConnectorConfigReader,
    ConnectorResetSignal,
    Option<CcSignalHub>,
    &mut tokio::task::JoinSet<AnyResult>,
) -> (Arc<dyn StreamConnect>, Option<Arc<dyn UdpMuxDialer>>);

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
}
