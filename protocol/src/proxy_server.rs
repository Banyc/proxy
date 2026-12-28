use std::{convert::Infallible, fmt::Debug};

use crate::loading_commit::commit_failures;
use common::{
    config::Merge,
    error::{AnyError, AnyResult},
    loading,
    proxy_runtime::context::Runtime,
};
use serde::Deserialize;

/// One proxy-listener protocol kind: its config type owns its builder and
/// supplies the module-owned conversion into that builder. The central
/// composition only carries registration rows over these kinds.
pub trait ProxyServerConfigKind {
    type ConnHandler: loading::HandleConn + Debug + Send + Sync + 'static;
    type Server: loading::Serve<ConnHandler = Self::ConnHandler> + Send + 'static;
    type Builder: loading::Build<ConnHandler = Self::ConnHandler, Server = Self::Server>
        + loading::ReloadIdentity;
    fn into_builder(
        self,
        context: &Runtime,
        cc_link: Option<rtp::cc::CcSignalHub>,
    ) -> Self::Builder;
}

async fn prepare_kind<C>(
    config: Vec<C>,
    loader: &loading::LoaderSnapshot<C::ConnHandler>,
    context: &Runtime,
    cc_link: Option<rtp::cc::CcSignalHub>,
) -> Result<loading::PreparedOps<C::ConnHandler>, AnyError>
where
    C: ProxyServerConfigKind,
    C::Builder:
        loading::Build<ConnHandler = C::ConnHandler, Server = C::Server> + loading::ReloadIdentity,
{
    let builders = config
        .into_iter()
        .map(|config| config.into_builder(context, cc_link.clone()))
        .collect();
    loader.prepare(builders).await
}

macro_rules! proxy_server_kinds {
    ($($field:ident : $config:ty),* $(,)?) => {
        #[derive(Debug, Clone, Deserialize, Default)]
        #[serde(deny_unknown_fields)]
        pub struct ProxyServerConfig {
            $(
                #[serde(default)]
                pub $field: Vec<$config>,
            )*
        }
        impl ProxyServerConfig {
            pub fn new() -> Self {
                Self::default()
            }
        }
        impl Merge for ProxyServerConfig {
            type Error = Infallible;
            fn merge(mut self, other: Self) -> Result<Self, Self::Error> {
                $(self.$field.extend(other.$field);)*
                Ok(self)
            }
        }

        #[derive(Debug)]
        pub struct ProxyServerLoader {
            $(pub $field: loading::Loader<<$config as ProxyServerConfigKind>::ConnHandler>,)*
        }
        impl ProxyServerLoader {
            pub fn new() -> Self {
                Self {
                    $($field: loading::Loader::new(),)*
                }
            }
            pub fn commit(
                &mut self,
                join_set: &mut tokio::task::JoinSet<AnyResult>,
                prepared: PreparedProxyServer,
            ) -> AnyResult {
                let mut failures: Vec<(&'static str, AnyError)> = Vec::new();
                $(
                    if let Err(error) = self.$field.commit(join_set, prepared.$field) {
                        failures.push((stringify!($field), error));
                    }
                )*
                commit_failures(failures)
            }
            pub fn snapshot(&self) -> ProxyServerLoaderSnapshot {
                ProxyServerLoaderSnapshot {
                    $($field: self.$field.snapshot(),)*
                }
            }
        }
        impl Default for ProxyServerLoader {
            fn default() -> Self {
                Self::new()
            }
        }

        pub struct ProxyServerLoaderSnapshot {
            $(
                $field: loading::LoaderSnapshot<<$config as ProxyServerConfigKind>::ConnHandler>,
            )*
        }

        pub struct PreparedProxyServer {
            $(
                $field: loading::PreparedOps<<$config as ProxyServerConfigKind>::ConnHandler>,
            )*
        }

        pub async fn prepare(
            config: ProxyServerConfig,
            loader: &ProxyServerLoaderSnapshot,
            context: Runtime,
            cc_link: Option<rtp::cc::CcSignalHub>,
        ) -> Result<PreparedProxyServer, AnyError> {
            Ok(PreparedProxyServer {
                $(
                    $field: prepare_kind::<$config>(
                        config.$field,
                        &loader.$field,
                        &context,
                        cc_link.clone(),
                    ).await?,
                )*
            })
        }
    };
}

proxy_server_kinds! {
    tcp_server: crate::stream_proto::streams::tcp::proxy_server::TcpProxyServerConfig,
    tcp_mux_server: crate::stream_proto::streams::tcp_mux::TcpMuxProxyServerConfig,
    udp_server: crate::udp_proto::proxy_server::UdpProxyServerConfig,
    kcp_server: crate::stream_proto::streams::kcp::KcpProxyServerConfig,
    mptcp_server: crate::stream_proto::streams::mptcp::MptcpProxyServerConfig,
    rtp_server: crate::stream_proto::streams::rtp::RtpProxyServerConfig,
    rtp_mux_server: crate::stream_proto::streams::rtp_mux::RtpMuxProxyServerConfig,
}
