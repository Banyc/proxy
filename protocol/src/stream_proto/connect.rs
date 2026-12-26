use std::{collections::HashMap, sync::Arc};

use common::{
    connect::{ConnectorConfigReader, ConnectorResetSignal},
    error::AnyResult,
    proxy_runtime::connect::{
        stream::{StreamConnect, StreamConnectorTable},
        udp::UdpConnector,
    },
};

use rtp::cc::CcSignalHub;

use super::protos::STREAM_PROTOS;

/// Build the concrete [`StreamConnectorTable`] and spawn every connector
/// driver into the supplied `drivers` `JoinSet`.
///
/// Each row of [`STREAM_PROTOS`] is owned by its protocol module and supplies
/// both the wire name and the connector builder. The `config` cell is shared
/// with the [`UdpConnector`] and every mux UDP dialer, so a reload replaces
/// the configuration in one write.
pub fn build_concrete_stream_connector_table(
    config: ConnectorConfigReader,
    reset: ConnectorResetSignal,
    cc_link: Option<CcSignalHub>,
    drivers: &mut tokio::task::JoinSet<AnyResult>,
    udp_connector: &UdpConnector,
) -> StreamConnectorTable {
    let init: Vec<(&'static str, Arc<dyn StreamConnect>)> = STREAM_PROTOS
        .iter()
        .map(|spec| {
            let (connector, dialer) =
                (spec.build)(config.clone(), reset.clone(), cc_link.clone(), drivers);
            if let Some(dialer) = dialer {
                udp_connector.register_dialer(Arc::from(spec.name), dialer);
            }
            (spec.name, connector)
        })
        .collect();
    let connectors = HashMap::from_iter(init.into_iter().map(|(k, v)| (k.into(), v)));
    StreamConnectorTable::new(config, connectors)
}
