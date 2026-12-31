use std::{collections::HashMap, sync::Arc};

use common::{
    connect::{ConnectorConfigReader, ConnectorResetSignal},
    error::AnyResult,
    proxy_runtime::connect::{
        stream::{StreamConnect, StreamConnectorTable},
        udp::UdpConnector,
    },
};

use super::protos::STREAM_PROTOS;

/// Build the concrete [`StreamConnectorTable`] and spawn every connector
/// driver into the supplied `drivers` `JoinSet`.
///
pub fn build_concrete_stream_connector_table(
    config: ConnectorConfigReader,
    reset: ConnectorResetSignal,
    drivers: &mut tokio::task::JoinSet<AnyResult>,
    udp_connector: &UdpConnector,
) -> StreamConnectorTable {
    let init: Vec<(&'static str, Arc<dyn StreamConnect>)> = STREAM_PROTOS
        .iter()
        .map(|spec| {
            let (connector, dialer) = (spec.build)(config.clone(), reset.clone(), drivers);
            if let Some(dialer) = dialer {
                udp_connector.register_dialer(Arc::from(spec.name), dialer);
            }
            (spec.name, connector)
        })
        .collect();
    let connectors = HashMap::from_iter(init.into_iter().map(|(k, v)| (k.into(), v)));
    StreamConnectorTable::new(config, connectors)
}
