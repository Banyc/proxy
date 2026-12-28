use std::{collections::HashMap, fmt::Debug, sync::Arc};

use crate::loading_commit::commit_failures;
use crate::route::{
    HopConfig, Registries, RouteSelector, RouteSelectorBuilder, RouteTable, RouteTableBuilder,
};
use crate::udp_proto::access_server::AccessServerUdp;
use common::{
    config::{Merge, merge_map},
    error::{AnyError, AnyResult},
    loading,
    matcher::Matcher,
    proxy_runtime::{client::stream::StreamTracer, context::Runtime},
    route::{ProbeFutures, ProbeRtt},
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AccessServerStream {
    #[serde(default)]
    #[serde(alias = "proxy_table")]
    pub route_table: HashMap<Arc<str>, RouteTableBuilder>,
    #[serde(default)]
    #[serde(alias = "proxy_group")]
    pub conn_selector: HashMap<Arc<str>, RouteSelectorBuilder>,
}
impl Merge for AccessServerStream {
    type Error = AnyError;

    fn merge(self, other: Self) -> Result<Self, Self::Error>
    where
        Self: Sized,
    {
        let route_table = merge_map(self.route_table, other.route_table)?;
        let conn_selector = merge_map(self.conn_selector, other.conn_selector)?;
        Ok(Self {
            route_table,
            conn_selector,
        })
    }
}

/// The resolved route inputs for preparing one access-server protocol kind.
/// The protocol config type owns its conversion into its builder.
pub struct AccessPrepareContext<'a> {
    pub stream_conn_selector: &'a HashMap<Arc<str>, RouteSelector>,
    pub stream_route_tables: &'a HashMap<Arc<str>, RouteTable>,
    pub udp_conn_selector: &'a HashMap<Arc<str>, RouteSelector>,
    pub stream_registries: Registries<'a>,
    pub udp_registries: Registries<'a>,
    pub runtime: &'a Runtime,
}

/// One access-listener protocol kind: its config type owns validation and
/// preparation into its module's builder. Central `access_server` only
/// composes registration rows over these kinds.
pub trait AccessServerConfigKind {
    type ConnHandler: loading::HandleConn + Debug + Send + Sync + 'static;
    type Server: loading::Serve<ConnHandler = Self::ConnHandler> + Send + 'static;
    type Builder: loading::Build<ConnHandler = Self::ConnHandler, Server = Self::Server>
        + loading::ReloadIdentity;
    fn into_builder(
        self,
        context: &AccessPrepareContext<'_>,
        probes: &mut ProbeFutures,
    ) -> Result<Self::Builder, AnyError>;
}

async fn prepare_kind<K>(
    configs: Vec<K>,
    loader: &loading::LoaderSnapshot<K::ConnHandler>,
    context: &AccessPrepareContext<'_>,
    probes: &mut ProbeFutures,
) -> Result<loading::PreparedOps<K::ConnHandler>, AnyError>
where
    K: AccessServerConfigKind,
    K::Builder:
        loading::Build<ConnHandler = K::ConnHandler, Server = K::Server> + loading::ReloadIdentity,
{
    let mut builders = Vec::with_capacity(configs.len());
    for config in configs {
        builders.push(config.into_builder(context, probes)?);
    }
    loader.prepare(builders).await
}

macro_rules! access_server_kinds {
    ($($field:ident : $config:ty),* $(,)?) => {
        #[derive(Debug, Clone, Serialize, Deserialize, Default)]
        #[serde(deny_unknown_fields)]
        pub struct AccessServerConfig {
            $(
                #[serde(default)]
                pub $field: Vec<$config>,
            )*
            #[serde(default)]
            stream: AccessServerStream,
            #[serde(default)]
            udp: AccessServerUdp,
            #[serde(default)]
            pub matcher: HashMap<Arc<str>, Matcher>,
        }
        impl AccessServerConfig {
            pub fn new() -> AccessServerConfig {
                Self::default()
            }
        }
        impl Merge for AccessServerConfig {
            type Error = AnyError;

            fn merge(mut self, other: Self) -> Result<Self, Self::Error> {
                $(self.$field.extend(other.$field);)*
                let stream = self.stream.merge(other.stream)?;
                let udp = self.udp.merge(other.udp)?;
                let matcher = merge_map(self.matcher, other.matcher)?;
                Ok(Self {
                    $($field: self.$field,)*
                    stream,
                    udp,
                    matcher,
                })
            }
        }

        #[derive(Default)]
        pub struct AccessServerLoader {
            $($field: loading::Loader<<$config as AccessServerConfigKind>::ConnHandler>,)*
        }
        impl AccessServerLoader {
            pub fn new() -> Self {
                Self::default()
            }

            pub fn snapshot(&self) -> AccessServerLoaderSnapshot {
                AccessServerLoaderSnapshot {
                    $($field: self.$field.snapshot(),)*
                }
            }

            pub fn commit(
                &mut self,
                join_set: &mut tokio::task::JoinSet<AnyResult>,
                prepared: PreparedAccessServer,
            ) -> AnyResult {
                let probe_futures = prepared.probe_futures;
                for fut in probe_futures.into_futures() {
                    join_set.spawn(async move {
                        fut.await;
                        Ok(())
                    });
                }
                let mut failures: Vec<(&'static str, AnyError)> = Vec::new();
                $(
                    if let Err(error) = self.$field.commit(join_set, prepared.$field) {
                        failures.push((stringify!($field), error));
                    }
                )*
                commit_failures(failures)
            }
        }

        pub struct AccessServerLoaderSnapshot {
            $($field: loading::LoaderSnapshot<<$config as AccessServerConfigKind>::ConnHandler>,)*
        }

        pub struct PreparedAccessServer {
            $($field: loading::PreparedOps<<$config as AccessServerConfigKind>::ConnHandler>,)*
            probe_futures: ProbeFutures,
        }

        pub async fn prepare(
            config: AccessServerConfig,
            loader: &AccessServerLoaderSnapshot,
            cancellation: CancellationToken,
            context: Runtime,
            stream_conn: &HashMap<Arc<str>, HopConfig>,
            udp_conn: &HashMap<Arc<str>, HopConfig>,
        ) -> Result<PreparedAccessServer, AnyError> {
            let matcher = Arc::new(config.matcher);
            let stream_tracer: Arc<dyn ProbeRtt<HopConfig> + Send + Sync> =
                Arc::new(StreamTracer::new(context.stream.clone()));
            let mut stream_registries = Registries {
                conn: stream_conn,
                matcher: &matcher,
                conn_selector: &HashMap::new(),
                tracer: &stream_tracer,
                connector_table: &context.stream.connector_table,
                cancellation: cancellation.clone(),
            };
            let mut probe_futures = ProbeFutures::new();
            let stream_conn_selector = stream_conn_selector(
                &stream_registries,
                config.stream.conn_selector,
                &mut probe_futures,
            )?;
            stream_registries.conn_selector = &stream_conn_selector;
            let stream_route_tables = stream_route_tables(
                &stream_registries,
                config.stream.route_table,
                &mut probe_futures,
            )?;
            let udp_tracer: Arc<dyn ProbeRtt<HopConfig> + Send + Sync> =
                Arc::new(crate::udp_proto::UdpTracer::new(context.udp.clone()));
            let mut udp_registries = Registries {
                conn: udp_conn,
                matcher: &matcher,
                conn_selector: &HashMap::new(),
                tracer: &udp_tracer,
                connector_table: &context.stream.connector_table,
                cancellation,
            };
            let udp_conn_selector = udp_conn_selector(
                &udp_registries,
                config.udp.conn_selector,
                &mut probe_futures,
            )?;
            udp_registries.conn_selector = &udp_conn_selector;
            let prepare_context = AccessPrepareContext {
                stream_conn_selector: &stream_conn_selector,
                stream_route_tables: &stream_route_tables,
                udp_conn_selector: &udp_conn_selector,
                stream_registries,
                udp_registries,
                runtime: &context,
            };
            let AccessServerConfig { $($field,)* stream: _, udp: _, matcher: _ } = config;
            Ok(PreparedAccessServer {
                $(
                    $field: prepare_kind::<$config>(
                        $field,
                        &loader.$field,
                        &prepare_context,
                        &mut probe_futures,
                    ).await?,
                )*
                probe_futures,
            })
        }
    };
}

access_server_kinds! {
    tcp_server: crate::stream_proto::streams::tcp::access_server::TcpAccessServerConfig,
    udp_server: crate::udp_proto::access_server::UdpAccessServerConfig,
    http_server: crate::stream_proto::streams::http_tunnel::HttpAccessServerConfig,
    socks5_tcp_server: crate::socks5::server::tcp::Socks5ServerTcpAccessServerConfig,
    socks5_udp_server: crate::socks5::server::udp::Socks5ServerUdpAccessServerConfig,
}

fn forbid_reserved_selector_name(name: Arc<str>) -> Result<(), AnyError> {
    if matches!(name.as_ref(), "direct" | "block") {
        return Err(format!(
            "conn_selector key `{name}` is reserved: use the `direct`/`block` route action instead"
        )
        .into());
    }
    Ok(())
}
fn stream_conn_selector(
    registries: &Registries<'_>,
    config: HashMap<Arc<str>, RouteSelectorBuilder>,
    probes: &mut ProbeFutures,
) -> Result<HashMap<Arc<str>, RouteSelector>, AnyError> {
    config
        .into_iter()
        .map(|(k, v)| -> Result<(Arc<str>, RouteSelector), AnyError> {
            forbid_reserved_selector_name(k.clone())?;
            let selector = v.resolve(registries, probes)?;
            Ok((k, selector))
        })
        .collect()
}
fn udp_conn_selector(
    registries: &Registries<'_>,
    config: HashMap<Arc<str>, RouteSelectorBuilder>,
    probes: &mut ProbeFutures,
) -> Result<HashMap<Arc<str>, RouteSelector>, AnyError> {
    config
        .into_iter()
        .map(|(k, v)| -> Result<(Arc<str>, RouteSelector), AnyError> {
            forbid_reserved_selector_name(k.clone())?;
            let selector = v.resolve(registries, probes)?;
            Ok((k, selector))
        })
        .collect()
}
fn stream_route_tables(
    registries: &Registries<'_>,
    config: HashMap<Arc<str>, RouteTableBuilder>,
    probes: &mut ProbeFutures,
) -> Result<HashMap<Arc<str>, RouteTable>, AnyError> {
    config
        .into_iter()
        .map(|(k, v)| -> Result<(Arc<str>, RouteTable), AnyError> {
            let table = v.resolve(registries, probes)?;
            Ok((k, table))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conn_selector_key_may_not_shadow_the_direct_or_block_actions() {
        for reserved in ["direct", "block"] {
            let err = forbid_reserved_selector_name(Arc::from(reserved)).unwrap_err();
            assert!(err.to_string().contains(reserved), "{err}");
        }
        forbid_reserved_selector_name(Arc::from("my-chain")).unwrap();
    }
}
