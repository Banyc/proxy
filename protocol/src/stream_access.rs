use std::{collections::HashMap, sync::Arc};

use crate::access_server::{AccessStreamContext, AccessStreamModule, resolve_conn_selector};
use crate::route::{
    HopConfig, Registries, RouteSelector, RouteSelectorBuilder, RouteTable, RouteTableBuilder,
};
use common::{
    config::{Merge, merge_map},
    error::AnyError,
    matcher::Matcher,
    proxy_runtime::{
        client::stream::StreamTracer, connect::stream::StreamConnectorTable, context::Runtime,
    },
    route::{ProbeFutures, ProbeRtt},
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

/// The `[access_server.stream]` section: named route tables and connection
/// selectors for stream access protocols.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct StreamAccessSection {
    #[serde(default)]
    #[serde(alias = "proxy_table")]
    pub route_table: HashMap<Arc<str>, RouteTableBuilder>,
    #[serde(default)]
    #[serde(alias = "proxy_group")]
    pub conn_selector: HashMap<Arc<str>, RouteSelectorBuilder>,
}
impl Merge for StreamAccessSection {
    type Error = AnyError;

    fn merge(self, other: Self) -> Result<Self, Self::Error> {
        let route_table = merge_map(self.route_table, other.route_table)?;
        let conn_selector = merge_map(self.conn_selector, other.conn_selector)?;
        Ok(Self {
            route_table,
            conn_selector,
        })
    }
}

struct StreamAccessPrepared<'a> {
    conn_selector: HashMap<Arc<str>, RouteSelector>,
    route_tables: HashMap<Arc<str>, RouteTable>,
    conn: &'a HashMap<Arc<str>, HopConfig>,
    matcher: Arc<HashMap<Arc<str>, Matcher>>,
    tracer: Arc<dyn ProbeRtt<HopConfig> + Send + Sync>,
    connector_table: &'a Arc<StreamConnectorTable>,
    cancellation: CancellationToken,
}
impl AccessStreamContext for StreamAccessPrepared<'_> {
    fn conn_selector(&self) -> &HashMap<Arc<str>, RouteSelector> {
        &self.conn_selector
    }
    fn route_tables(&self) -> &HashMap<Arc<str>, RouteTable> {
        &self.route_tables
    }
    fn registries(&self) -> Registries<'_> {
        Registries {
            conn: self.conn,
            matcher: &self.matcher,
            conn_selector: &self.conn_selector,
            tracer: &self.tracer,
            connector_table: self.connector_table,
            cancellation: self.cancellation.clone(),
        }
    }
}

pub struct StreamAccessModule;
impl crate::access_server::sealed::Sealed for StreamAccessModule {}
impl AccessStreamModule for StreamAccessModule {
    type Config = StreamAccessSection;

    fn prepare<'a>(
        config: Self::Config,
        conn: &'a HashMap<Arc<str>, HopConfig>,
        matcher: Arc<HashMap<Arc<str>, Matcher>>,
        connector_table: &'a Arc<StreamConnectorTable>,
        cancellation: CancellationToken,
        runtime: &Runtime,
        probes: &mut ProbeFutures,
    ) -> Result<Box<dyn AccessStreamContext + 'a>, AnyError> {
        let tracer: Arc<dyn ProbeRtt<HopConfig> + Send + Sync> =
            Arc::new(StreamTracer::new(runtime.stream.clone()));
        let empty = HashMap::new();
        let registries = Registries {
            conn,
            matcher: &matcher,
            conn_selector: &empty,
            tracer: &tracer,
            connector_table,
            cancellation: cancellation.clone(),
        };
        let conn_selector = resolve_conn_selector(&registries, config.conn_selector, probes)?;
        let with_selectors = Registries {
            conn,
            matcher: &matcher,
            conn_selector: &conn_selector,
            tracer: &tracer,
            connector_table,
            cancellation: cancellation.clone(),
        };
        let route_tables = config
            .route_table
            .into_iter()
            .map(|(k, v)| -> Result<(Arc<str>, RouteTable), AnyError> {
                Ok((k, v.resolve(&with_selectors, probes)?))
            })
            .collect::<Result<_, _>>()?;
        Ok(Box::new(StreamAccessPrepared {
            conn_selector,
            route_tables,
            conn,
            matcher,
            tracer,
            connector_table,
            cancellation,
        }))
    }
}
