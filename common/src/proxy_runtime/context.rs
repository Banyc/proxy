use std::sync::Arc;

use ae::anti_replay::{ReplayValidator, TimeValidator};
use swap::Swap;
use tokio_conn_pool::ConnPool;

use crate::{
    lifecycle::retention::RetentionActorSender, session::SessionSpawner,
    stream_runtime::IoConnection,
};

use super::{
    addr::RouteAddr,
    connect::{stream::StreamConnectorTable, udp::UdpConnector},
    metrics::{stream::StreamSessionTable, udp::UdpSessionTable},
};

#[derive(Debug, Clone)]
pub struct Runtime {
    pub stream: StreamRuntime,
    pub udp: UdpRuntime,
    pub session_spawner: SessionSpawner,
}

/// Typed access to one runtime section. Section markers select their runtime
/// type at compile time; there is no string dispatch or optional capability
/// selector.
pub trait RuntimeSection {
    type Runtime;
    fn runtime(runtime: &Runtime) -> &Self::Runtime;
}
pub struct StreamRuntimeSection;
impl RuntimeSection for StreamRuntimeSection {
    type Runtime = StreamRuntime;
    fn runtime(runtime: &Runtime) -> &Self::Runtime {
        &runtime.stream
    }
}
pub struct DatagramRuntimeSection;
impl RuntimeSection for DatagramRuntimeSection {
    type Runtime = UdpRuntime;
    fn runtime(runtime: &Runtime) -> &Self::Runtime {
        &runtime.udp
    }
}
impl Runtime {
    pub fn section<S: RuntimeSection>(&self) -> &S::Runtime {
        S::runtime(self)
    }
}

#[derive(Debug, Clone)]
pub struct StreamRuntime {
    pub session_table: Option<StreamSessionTable>,
    pub pool: Swap<ConnPool<RouteAddr, Box<dyn IoConnection>>>,
    pub connector_table: Arc<StreamConnectorTable>,
    pub replay_validator: Arc<ReplayValidator>,
    pub session_spawner: SessionSpawner,
    pub retention: RetentionActorSender,
}

#[derive(Debug, Clone)]
pub struct UdpRuntime {
    pub session_table: Option<UdpSessionTable>,
    pub time_validator: Arc<TimeValidator>,
    pub connector: Arc<UdpConnector>,
    pub session_spawner: SessionSpawner,
    pub retention: RetentionActorSender,
}
