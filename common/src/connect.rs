use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use crate::{
    addr::{DualStackBind, any_addr},
    config::Merge,
    notify::Notify,
};

/// One rtp_mux bulk-port override: an interactive destination port mapped to
/// the port its bulk lane dials.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RtpMuxBulkPort {
    pub interactive: u16,
    pub bulk: u16,
}

/// Protocol-owned connector settings for `rtp_mux` (`[connector.rtp_mux]`).
/// Other protocols never see these fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RtpMuxConnectorSettings {
    /// Bulk-lane port overrides keyed by the interactive destination port.
    /// A destination whose interactive port is absent dials the adjacent port
    /// (`interactive + 1`), as rtp_mux derives it.
    #[serde(default)]
    pub bulk_port: Vec<RtpMuxBulkPort>,
}
impl RtpMuxConnectorSettings {
    pub fn bulk_port_for(&self, interactive: u16) -> Option<u16> {
        self.bulk_port
            .iter()
            .find(|m| m.interactive == interactive)
            .map(|m| m.bulk)
    }
}
impl Merge for RtpMuxConnectorSettings {
    type Error = String;
    fn merge(mut self, other: Self) -> Result<Self, Self::Error>
    where
        Self: Sized,
    {
        let mut ports: HashMap<u16, u16> = self
            .bulk_port
            .iter()
            .map(|m| (m.interactive, m.bulk))
            .collect();
        for m in other.bulk_port {
            match ports.get(&m.interactive) {
                Some(existing) if *existing != m.bulk => {
                    return Err(format!(
                        "repeated connector.rtp_mux.bulk_port for interactive port {}",
                        m.interactive
                    ));
                }
                Some(_) => {}
                None => {
                    ports.insert(m.interactive, m.bulk);
                }
            }
        }
        self.bulk_port = ports
            .into_iter()
            .map(|(interactive, bulk)| RtpMuxBulkPort { interactive, bulk })
            .collect();
        self.bulk_port.sort_by_key(|m| m.interactive);
        Ok(self)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorConfig {
    pub bind: DualStackBind,
    /// RTP-mux-only connector settings; absent for all other protocols.
    #[serde(default)]
    pub rtp_mux: RtpMuxConnectorSettings,
}
impl Default for ConnectorConfig {
    fn default() -> Self {
        Self {
            bind: DualStackBind { v4: None, v6: None },
            rtp_mux: RtpMuxConnectorSettings::default(),
        }
    }
}
impl Merge for ConnectorConfig {
    type Error = String;
    fn merge(mut self, other: Self) -> Result<Self, Self::Error>
    where
        Self: Sized,
    {
        self.bind.v4 = option_merge(self.bind.v4, other.bind.v4)
            .map_err(|()| String::from("repeated bind.v4"))?;
        self.bind.v6 = option_merge(self.bind.v6, other.bind.v6)
            .map_err(|()| String::from("repeated bind.v6"))?;
        self.rtp_mux = self.rtp_mux.merge(other.rtp_mux)?;
        Ok(self)
    }
}

fn option_merge<T>(a: Option<T>, b: Option<T>) -> Result<Option<T>, ()> {
    Ok(match (a, b) {
        (Some(_), Some(_)) => {
            return Err(());
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    })
}

fn bind_addr_for(config: &ConnectorConfig, peer: SocketAddr) -> SocketAddr {
    config
        .bind
        .get_matched(&peer.ip())
        .map(|ip| SocketAddr::new(ip, 0))
        .unwrap_or_else(|| any_addr(&peer.ip()))
}

/// Protocol-scoped reader handed to every connector that only owns the shared
/// dial bind (`tcp`, `tcpmux`, `kcp`, `mptcp`, `rtp`, raw UDP).
#[derive(Debug, Clone)]
pub struct ConnectorBindReader(Arc<RwLock<ConnectorConfig>>);

impl ConnectorBindReader {
    pub fn bind_addr_for(&self, peer: SocketAddr) -> SocketAddr {
        bind_addr_for(&self.0.read().unwrap(), peer)
    }
}

/// Protocol-scoped reader handed only to `rtp_mux`: the shared dial bind plus
/// the rtp_mux connector settings. No other protocol receives these fields.
#[derive(Debug, Clone)]
pub struct RtpMuxConnectorConfigReader(Arc<RwLock<ConnectorConfig>>);

impl RtpMuxConnectorConfigReader {
    pub fn bind_addr_for(&self, peer: SocketAddr) -> SocketAddr {
        bind_addr_for(&self.0.read().unwrap(), peer)
    }
    pub fn bulk_port_for(&self, interactive: u16) -> Option<u16> {
        self.0.read().unwrap().rtp_mux.bulk_port_for(interactive)
    }
}

/// The process connector-configuration cell split into protocol-scoped
/// readers and the sole reload updater. The root reader is held only by the
/// server build/reload path, which hands each connector its own slice.
#[derive(Debug, Clone)]
pub struct ConnectorConfigReader {
    pub bind: ConnectorBindReader,
    pub rtp_mux: RtpMuxConnectorConfigReader,
}

#[derive(Debug)]
pub struct ConnectorConfigUpdater(Arc<RwLock<ConnectorConfig>>);

impl ConnectorConfigUpdater {
    /// Replace the shared configuration in a single write, visible to every
    /// reader. The sole updater is retained by the server reload path.
    pub fn replace(&self, config: ConnectorConfig) {
        *self.0.write().unwrap() = config;
    }
}

/// Create the shared connector-configuration cell, handing out the
/// protocol-scoped readers and the sole updater capability (for the server
/// reload path).
pub fn connector_config_cell(
    config: ConnectorConfig,
) -> (ConnectorConfigReader, ConnectorConfigUpdater) {
    let cell = Arc::new(RwLock::new(config));
    (
        ConnectorConfigReader {
            bind: ConnectorBindReader(Arc::clone(&cell)),
            rtp_mux: RtpMuxConnectorConfigReader(Arc::clone(&cell)),
        },
        ConnectorConfigUpdater(cell),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reader_clone_observes_the_same_replacement() {
        let (reader, updater) = connector_config_cell(ConnectorConfig::default());
        let stream_reader = reader.bind.clone();
        let udp_reader = reader.bind.clone();
        let replaced = ConnectorConfig {
            bind: DualStackBind {
                v4: Some("192.0.2.1".parse().unwrap()),
                v6: None,
            },
            ..Default::default()
        };
        updater.replace(replaced);
        assert_eq!(
            stream_reader
                .bind_addr_for("203.0.113.1:1".parse().unwrap())
                .ip(),
            "192.0.2.1".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(
            udp_reader
                .bind_addr_for("203.0.113.1:1".parse().unwrap())
                .ip(),
            "192.0.2.1".parse::<std::net::IpAddr>().unwrap()
        );
    }

    /// `Merge` adds keys, it never overrides them: a later config file may
    /// supply the bind family an earlier file left unset, but the family the
    /// earlier file already set must survive untouched.
    #[test]
    fn merging_connector_binds_adopts_only_the_family_the_earlier_file_left_unset() {
        let earlier = ConnectorConfig {
            bind: DualStackBind {
                v4: Some("192.0.2.1".parse().unwrap()),
                v6: None,
            },
            ..Default::default()
        };
        let later = ConnectorConfig {
            bind: DualStackBind {
                v4: None,
                v6: Some("2001:db8::1".parse().unwrap()),
            },
            ..Default::default()
        };
        let merged = earlier.merge(later).unwrap();
        assert_eq!(
            merged.bind.v4,
            Some("192.0.2.1".parse().unwrap()),
            "the earlier file's family must survive a later file that leaves it unset"
        );
        assert_eq!(
            merged.bind.v6,
            Some("2001:db8::1".parse().unwrap()),
            "the family the earlier file left unset is adopted from the later file"
        );
        let neither = ConnectorConfig {
            bind: DualStackBind { v4: None, v6: None },
            ..Default::default()
        };
        let merged = neither.merge(ConnectorConfig::default()).unwrap();
        assert_eq!((merged.bind.v4, merged.bind.v6), (None, None));
    }

    /// A later file that re-binds a family an earlier file already bound is an
    /// attempted override and must be rejected, naming the family that
    /// clashed.
    #[test]
    fn merging_connector_binds_rejects_a_family_bound_in_both_files() {
        let both = |v4: &str, v6: &str| ConnectorConfig {
            bind: DualStackBind {
                v4: Some(v4.parse().unwrap()),
                v6: Some(v6.parse().unwrap()),
            },
            ..Default::default()
        };
        let err = both("192.0.2.1", "2001:db8::1")
            .merge(both("198.51.100.1", "2001:db8::2"))
            .unwrap_err();
        assert_eq!(err, "repeated bind.v4", "the IPv4 clash is named");

        let v6_only = |v6: &str| ConnectorConfig {
            bind: DualStackBind {
                v4: None,
                v6: Some(v6.parse().unwrap()),
            },
            ..Default::default()
        };
        let err = v6_only("2001:db8::1")
            .merge(v6_only("2001:db8::2"))
            .unwrap_err();
        assert_eq!(
            err, "repeated bind.v6",
            "an IPv6-only clash names the v6 bind"
        );
    }

    #[test]
    fn rtp_mux_bulk_ports_merge_by_interactive_port_and_conflicts_are_named() {
        let map = |interactive, bulk| ConnectorConfig {
            rtp_mux: RtpMuxConnectorSettings {
                bulk_port: vec![RtpMuxBulkPort { interactive, bulk }],
            },
            ..Default::default()
        };
        let merged = map(4500, 123).merge(map(123, 4500)).unwrap();
        assert_eq!(merged.rtp_mux.bulk_port_for(4500), Some(123));
        assert_eq!(merged.rtp_mux.bulk_port_for(123), Some(4500));
        assert_eq!(merged.rtp_mux.bulk_port_for(64328), None);
        let err = map(4500, 123).merge(map(4500, 4501)).unwrap_err();
        assert!(err.contains("4500"), "the clashing port is named: {err}");
    }

    #[test]
    fn rtp_mux_settings_live_under_their_protocol_block_and_old_flat_key_is_rejected() {
        let parsed: ConnectorConfig = serde_json::from_str(
            r#"{"bind": {}, "rtp_mux": {"bulk_port": [{"interactive": 4500, "bulk": 123}]}}"#,
        )
        .unwrap();
        assert_eq!(parsed.rtp_mux.bulk_port_for(4500), Some(123));
        let old = serde_json::from_str::<ConnectorConfig>(
            r#"{"bind": {}, "rtp_mux_bulk_port": [{"interactive": 4500, "bulk": 123}]}"#,
        );
        assert!(old.is_err(), "the flat connector key must be rejected");
    }
}

#[derive(Debug, Clone)]
pub struct ConnectorResetSignal(pub Notify);
