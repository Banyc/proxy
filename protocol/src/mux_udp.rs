use crate::mux_contract::{MuxProxyHandler, MuxUdpAssemblyError, MuxUdpProxyAssembler};
use common::proxy_runtime::{conn_handler::stream::StreamProxyConnHandler, context::UdpRuntime};
use tokio_chacha20::config::ConfigBuilder;

static ASSEMBLER: &dyn MuxUdpProxyAssembler = &crate::udp_proto::UdpMuxProxyAssembler;

/// Composition row: assemble a mux proxy handler with the UDP protocol's
/// flow-handler implementation registered once in `udp_proto`.
pub(crate) fn assemble_mux_proxy_handler(
    stream: StreamProxyConnHandler,
    header_key: ConfigBuilder,
    payload_key: Option<ConfigBuilder>,
    udp_context: UdpRuntime,
    allow_loopback: bool,
) -> Result<MuxProxyHandler, MuxUdpAssemblyError> {
    ASSEMBLER.assemble(stream, header_key, payload_key, udp_context, allow_loopback)
}
