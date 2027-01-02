use std::{collections::HashMap, sync::Arc};

use common::{
    config::{Merge, merge_map},
    error::AnyError,
    stream_runtime::pool::{PoolBuildError, StreamConnPool},
};
use protocol::route::{HopConfig, Registries, StreamPoolBuilder};
use serde::Deserialize;

/// One typed top-level server config section: its own schema, merge, upstream
/// map, and pool resolution (when it owns one).
pub trait ServerConfigSection: Sized {
    fn from_config(config: &crate::ServerConfig) -> &Self;
    fn upstream(&self) -> &HashMap<Arc<str>, HopConfig>;
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct StreamSection {
    #[serde(default)]
    pub pool: StreamPoolBuilder,
    #[serde(default)]
    #[serde(alias = "conn", alias = "proxy_server")]
    pub upstream: HashMap<Arc<str>, HopConfig>,
}
impl Merge for StreamSection {
    type Error = AnyError;

    fn merge(self, other: Self) -> Result<Self, Self::Error> {
        let pool = self.pool.merge(other.pool)?;
        let upstream = merge_map(self.upstream, other.upstream)?;
        Ok(Self { pool, upstream })
    }
}
impl StreamSection {
    pub fn upstream_map(&self) -> &HashMap<Arc<str>, HopConfig> {
        &self.upstream
    }
    pub fn into_parts(self) -> (StreamPoolBuilder, HashMap<Arc<str>, HopConfig>) {
        (self.pool, self.upstream)
    }
    pub fn resolve_pool(
        self,
        registries: &Registries<'_>,
    ) -> Result<StreamConnPool, PoolBuildError> {
        self.pool.resolve(registries)
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DatagramSection {
    #[serde(default)]
    #[serde(alias = "conn", alias = "proxy_server")]
    pub upstream: HashMap<Arc<str>, HopConfig>,
}
impl Merge for DatagramSection {
    type Error = AnyError;

    fn merge(self, other: Self) -> Result<Self, Self::Error> {
        let upstream = merge_map(self.upstream, other.upstream)?;
        Ok(Self { upstream })
    }
}
impl DatagramSection {
    pub fn upstream_map(&self) -> &HashMap<Arc<str>, HopConfig> {
        &self.upstream
    }
    pub fn into_upstream(self) -> HashMap<Arc<str>, HopConfig> {
        self.upstream
    }
}
