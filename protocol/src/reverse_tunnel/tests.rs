#![allow(clippy::disallowed_methods)]
use super::ReverseTunnelTransport;
use super::*;
use crate::route::RouteChain;
use crate::stream_proto::streams::rtp_mux::RtpMuxPorts;
use crate::stream_proto::streams::rtp_mux::reverse_tunnel::{
    RtpMuxReverseTunnelInitiatorTransport, RtpMuxReverseTunnelResponderServer,
    RtpMuxReverseTunnelResponderTransport,
};
use crate::transport::tcp::{
    TcpReverseTunnelInitiatorTransport, TcpReverseTunnelResponderServer,
    TcpReverseTunnelResponderTransport,
};
use ae::anti_replay::{ReplayValidator, TimeValidator};
use bytes::BytesMut;
use common::{
    anti_replay::{VALIDATOR_CAPACITY, VALIDATOR_TIME_FRAME},
    connect::{
        ConnectorConfig, ConnectorConfigReader, ConnectorResetSignal, connector_config_cell,
    },
    loading::{self, Serve},
    notify::Notify,
    proxy_runtime::{
        addr::RouteAddr,
        client::{
            stream,
            udp::{ProbeFlowEnd, UdpProxyClient, probe_rtt},
        },
        conn_handler::{SpeedLimit, stream::StreamProxyConnHandler, udp::UdpProxyConnHandler},
        connect::udp::UdpConnector,
        context::{Runtime, StreamRuntime, UdpRuntime},
    },
    route::ProbeRtt,
    stream_runtime::pool::StreamConnPool,
    udp_runtime::PACKET_BUFFER_LENGTH,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use swap::Swap;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinSet,
};
use tokio_chacha20::config::ConfigBuilder;

use crate::stream_proto::connect::build_concrete_stream_connector_table;

/// Actively-polled scope of test-owned background tasks. The test body
/// runs through [`TestScope::run`], which races it against `join_next()`
/// on the scope, so a background task that panics fails the test
/// immediately instead of being observed only when the scope is dropped.
/// A `spawn_required` actor completing before the body does is equally a
/// failure (the wrapper turns the completion into a panic); tasks that
/// end normally are drained silently (e.g. the origin server finishing
/// its single accept). Dropping the scope remains the abort backstop for
/// tasks still running when the body completes.
struct TestScope {
    tasks: JoinSet<()>,
    /// Handles the scope's required actors depend on, held for the scope's
    /// whole life. The mux connector drivers, the retention actor and the
    /// session spawner all end when the runtime's last handle drops, and a test
    /// body owns a handle of its own (it moves the runtime into the builder or
    /// prepare it is testing). Without a handle here, a body that drops its own
    /// ends those actors, and whether `run` observes the end before the body
    /// returns is a scheduling race. Holding one here keeps the required-actor
    /// check a property of the actors alone.
    kept: Vec<Box<dyn std::any::Any>>,
}
impl TestScope {
    fn new() -> Self {
        Self {
            tasks: JoinSet::new(),
            kept: Vec::new(),
        }
    }
    /// Keep `value` alive until the scope ends.
    fn keep(&mut self, value: impl std::any::Any) {
        self.kept.push(Box::new(value));
    }
    fn spawn(&mut self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(task);
    }
    /// Spawn a long-lived actor that must stay alive for the whole
    /// [`TestScope::run`] body (runtime actors, the responder server,
    /// the initiator). A normal completion while the body is still
    /// running panics the test with a message naming the task; a panic
    /// inside the future propagates unchanged.
    fn spawn_required(
        &mut self,
        name: &'static str,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.tasks.spawn(async move {
            task.await;
            panic!("required task '{name}' exited before the test body completed");
        });
    }
    async fn run<F: std::future::Future>(mut self, body: F) -> F::Output {
        tokio::pin!(body);
        loop {
            tokio::select! {
                biased;
                joined = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    // A background task exited before the body. Re-raise
                    // any panic it surfaced immediately; a normal
                    // completion is a legitimate shutdown (e.g. the
                    // origin server finishing its single accept) and is
                    // drained silently.
                    let joined = joined.expect("background task exists");
                    joined.unwrap();
                }
                value = &mut body => {
                    // The body completed. Drain tasks that exited in the
                    // same poll cycle so a required actor that ended
                    // right as the body finished still fails the test.
                    while let Some(joined) = self.tasks.try_join_next() {
                        joined.unwrap();
                    }
                    return value;
                }
            }
        }
    }
}

#[test]
fn config_has_no_destination_field() {
    let config: ReverseTunnelConfig = serde_json::from_str(
            r#"{
                "initiator": [{ "name": "private-a", "tcp": { "responder_addr": "127.0.0.1:7000", "header_key": "aGVsbG8" } }],
                "responder": [{ "rtp_mux": { "listen_addr": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }]
            }"#,
        )
        .unwrap();
    assert_eq!(config.initiator[0].name.as_ref(), "private-a");
    assert_eq!(
        config.responder[0].protocol.listen_addr().protocol(),
        "rtpmux"
    );
}

#[test]
fn unsupported_physical_transports_are_rejected() {
    assert!(super::loading::transport_spec_for_block("rtp").is_none());
}

#[test]
fn responder_rejects_payload_key() {
    let error = serde_json::from_str::<ReverseTunnelConfig>(
            r#"{
                "responder": [{ "tcp": { "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "payload_key": "aGVsbG8" } }]
            }"#,
        )
        .unwrap_err();
    assert!(error.to_string().contains("payload_key"), "{error}");
}

#[test]
fn reverse_tunnel_rejects_removed_fec_option() {
    let error = serde_json::from_str::<ReverseTunnelConfig>(
            r#"{ "initiator": [{ "name": "private-a", "rtp_mux": { "responder_addr": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 }, "fec": true } }], "responder": [{ "rtp_mux": { "listen_addr": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }] }"#,
        )
        .unwrap_err();
    assert!(error.to_string().contains("fec"), "{error}");
}

#[test]
fn reverse_tunnel_configs_require_one_protocol_block_with_block_owned_address() {
    let old_flat = serde_json::from_str::<ReverseTunnelConfig>(
        r#"{ "initiator": [{ "name": "private-a", "responder_addr": "tcp://127.0.0.1:7000", "header_key": "aGVsbG8" }] }"#,
    );
    assert!(old_flat.is_err(), "old flat keys must be rejected");
    let old_top_level = serde_json::from_str::<ReverseTunnelConfig>(
        r#"{ "initiator": [{ "name": "private-a", "responder_addr": "tcp://127.0.0.1:7000", "tcp": { "header_key": "aGVsbG8" } }] }"#,
    );
    assert!(
        old_top_level.is_err(),
        "top-level responder_addr must be rejected"
    );
    let unknown = serde_json::from_str::<ReverseTunnelConfig>(
        r#"{ "responder": [{ "rtp": { "listen_addr": "127.0.0.1:7000", "header_key": "aGVsbG8" } }] }"#,
    );
    let message = unknown.unwrap_err().to_string();
    assert!(message.contains("rtp"), "{message}");
    let misplaced = serde_json::from_str::<ReverseTunnelConfig>(
        r#"{ "initiator": [{ "name": "private-a", "tcp": { "responder_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "zero_nonce_prefix": true } }] }"#,
    );
    assert!(
        misplaced.is_err(),
        "tcp reverse tunnel must reject the rtp_mux nonce option"
    );
}

#[test]
fn reverse_tunnel_ports_are_explicit_and_host_only() {
    let config: ReverseTunnelConfig = serde_json::from_str(
        r#"{
            "initiator": [{ "name": "private-a", "rtp_mux": { "responder_addr": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }],
            "responder": [{ "rtp_mux": { "listen_addr": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }]
        }"#,
    )
    .unwrap();
    assert_eq!(config.initiator[0].protocol.interactive_port(), Some(7000));
    assert_eq!(config.initiator[0].protocol.bulk_port(), Some(123));
    assert_eq!(config.responder[0].protocol.interactive_port(), Some(7000));
    assert_eq!(config.responder[0].protocol.bulk_port(), Some(123));
    for bad in [
        r#"{ "initiator": [{ "name": "private-a", "rtp_mux": { "responder_addr": "rtpmux://127.0.0.1:7000", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }] }"#,
        r#"{ "initiator": [{ "name": "private-a", "rtp_mux": { "responder_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }] }"#,
        r#"{ "initiator": [{ "name": "private-a", "rtp_mux": { "responder_addr": "127.0.0.1", "header_key": "aGVsbG8" } }] }"#,
        r#"{ "initiator": [{ "name": "private-a", "rtp_mux": { "responder_addr": "127.0.0.1", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 7000 } } }] }"#,
        r#"{ "responder": [{ "rtp_mux": { "listen_addr": "rtpmux://127.0.0.1:7000", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }] }"#,
        r#"{ "initiator": [{ "name": "private-a", "tcp": { "responder_addr": "127.0.0.1:7000", "header_key": "aGVsbG8", "ports": { "interactive": 7000, "bulk": 123 } } }] }"#,
    ] {
        assert!(
            serde_json::from_str::<ReverseTunnelConfig>(bad).is_err(),
            "invalid reverse-tunnel ports config must be rejected: {bad}"
        );
    }
}

fn free_udp_port_pair() -> (u16, u16) {
    let a = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let b = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let pa = a.local_addr().unwrap().port();
    let pb = b.local_addr().unwrap().port();
    assert_ne!(pa, pb);
    drop(a);
    drop(b);
    (pa, pb)
}

fn initiator_config(
    name: &str,
    responder_addr: RouteAddr,
    header_key: ConfigBuilder,
    payload_key: Option<ConfigBuilder>,
) -> ReverseTunnelInitiatorConfig {
    let protocol: Box<dyn ReverseTunnelInitiatorTransport> = match responder_addr.protocol() {
        "rtpmux" => {
            let interactive = responder_addr.address().port();
            let ports = RtpMuxPorts::new(interactive, interactive + 1).unwrap();
            Box::new(RtpMuxReverseTunnelInitiatorTransport::new(
                responder_addr,
                header_key,
                payload_key,
                false,
                ports,
            ))
        }
        _ => Box::new(TcpReverseTunnelInitiatorTransport::new(
            responder_addr,
            header_key,
            payload_key,
        )),
    };
    ReverseTunnelInitiatorConfig {
        name: name.into(),
        allow_loopback: true,
        protocol,
    }
}

async fn test_stream_runtime(
    tasks: &mut TestScope,
    udp_connector: &UdpConnector,
    connector_config: ConnectorConfigReader,
) -> (StreamRuntime, common::session::SessionSpawner) {
    let (session_spawner, mut session_rx) = common::session::SessionSpawner::channel();
    tasks.spawn_required("session spawner", async move {
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                Some(session) = session_rx.recv() => {
                    sessions.spawn(session);
                }
                Some(result) = sessions.join_next() => {
                    result.unwrap().unwrap();
                }
                else => break,
            }
        }
    });
    let reset = ConnectorResetSignal(Notify::new());
    let mut connector_drivers = JoinSet::new();
    let connector_table = Arc::new(build_concrete_stream_connector_table(
        connector_config,
        reset,
        None,
        &mut connector_drivers,
        udp_connector,
    ));
    tasks.spawn_required("connector drivers", async move {
        while let Some(result) = connector_drivers.join_next().await {
            result.unwrap().unwrap();
        }
    });
    let (retention_actor, retention) = common::lifecycle::retention::RetentionActor::new();
    tasks.spawn_required("retention actor", async move {
        retention_actor.run().await;
    });
    let stream = StreamRuntime {
        session_table: None,
        pool: Swap::new(StreamConnPool::empty()),
        connector_table,
        replay_validator: Arc::new(ReplayValidator::new(
            VALIDATOR_TIME_FRAME,
            VALIDATOR_CAPACITY,
        )),
        session_spawner: session_spawner.clone(),
        retention,
    };
    // Keep the runtime the required actors above watch alive for the scope.
    tasks.keep(stream.clone());
    (stream, session_spawner)
}

async fn test_runtime(tasks: &mut TestScope) -> (Runtime, common::session::SessionSpawner) {
    let (connector_config, _updater) = connector_config_cell(ConnectorConfig::default());
    let udp_connector = Arc::new(UdpConnector::new(connector_config.clone()));
    let (stream, session_spawner) =
        test_stream_runtime(tasks, &udp_connector, connector_config).await;
    let runtime = Runtime {
        stream: stream.clone(),
        udp: UdpRuntime {
            session_table: None,
            time_validator: Arc::new(TimeValidator::new(VALIDATOR_TIME_FRAME)),
            connector: udp_connector,
            session_spawner: session_spawner.clone(),
            retention: stream.retention.clone(),
        },
        session_spawner: session_spawner.clone(),
    };
    (runtime, session_spawner)
}

async fn origin(tasks: &mut TestScope) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Transient actor: it handles ONE ping/pong exchange and then
    // completes mid-body, so it is a plain spawn (a normal completion is
    // drained silently) rather than `spawn_required`; a panic inside
    // still fails the test through the scope's join reaping.
    tasks.spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"ping");
        stream.write_all(b"pong").await.unwrap();
    });
    addr
}

fn initiator_handler(
    name: &str,
    responder_addr: RouteAddr,
    transport: ReverseTunnelTransport,
    crypto: tokio_chacha20::config::Config,
    runtime: Runtime,
) -> ReverseTunnelInitiatorHandler {
    let virtual_addr: Arc<str> = Arc::from(format!("{}://{name}", transport.protocol()));
    let protocol: Arc<dyn ReverseTunnelInitiatorTransport> = match transport {
        ReverseTunnelTransport::Tcp => Arc::new(TcpReverseTunnelInitiatorTransport::new(
            responder_addr.clone(),
            ConfigBuilder("aGVsbG8".into()),
            None,
        )),
        ReverseTunnelTransport::Rtp => {
            let interactive = responder_addr.address().port();
            let ports = RtpMuxPorts::new(interactive, interactive + 1).unwrap();
            Arc::new(RtpMuxReverseTunnelInitiatorTransport::new(
                responder_addr.clone(),
                ConfigBuilder("aGVsbG8".into()),
                None,
                false,
                ports,
            ))
        }
    };
    ReverseTunnelInitiatorHandler {
        name: name.into(),
        responder_addr,
        transport: protocol,
        registration_crypto: crypto.clone(),
        stream_proxy: Arc::new(StreamProxyConnHandler::new(
            crypto.clone(),
            None,
            runtime.stream.clone(),
            virtual_addr,
            true,
            SpeedLimit::UNLIMITED,
        )),
        udp_proxy: Arc::new(UdpProxyConnHandler::new(
            crypto,
            None,
            runtime.udp,
            true,
            SpeedLimit::UNLIMITED,
        )),
        stream_runtime: runtime.stream,
    }
}

async fn bind_rtp_responder(key: [u8; 32]) -> rtp_mux::RtpMuxServer {
    rtp_mux::RtpMuxServer::bind(
        "127.0.0.1:0",
        rtp_mux::RtpMuxServerConfig {
            obfuscation_key: Some(rtp_mux::ObfuscationKey::from_bytes(key)),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_payload_key_is_reported_as_payload_crypto() {
    let mut scope = TestScope::new();
    let (runtime, _session_spawner) = test_runtime(&mut scope).await;
    let config = initiator_config(
        "private-a",
        "tcp://127.0.0.1:7000".parse().unwrap(),
        ConfigBuilder("aGVsbG8".into()),
        Some(ConfigBuilder("c2VjcmV0LXByb3h5LWtleQ!!".into())),
    );
    scope
        .run(async {
            let error = ReverseTunnelInitiatorBuilder::new(config, runtime)
                .unwrap()
                .handler()
                .unwrap_err();
            assert!(matches!(error, BuildError::PayloadCrypto(_)), "{error}");
            assert!(!matches!(error, BuildError::HeaderCrypto(_)), "{error}");
        })
        .await;
}

async fn verify_reverse_proxy_hop_with_payload(transport: ReverseTunnelTransport) {
    let mut scope = TestScope::new();
    let (runtime, session_spawner) = test_runtime(&mut scope).await;
    let header_key = "aGVsbG8";
    let payload_key = "cGF5bG9hZA";
    let header_crypto = ConfigBuilder(header_key.into()).build().unwrap();
    let payload_crypto = ConfigBuilder(payload_key.into()).build().unwrap();
    let responder_handler = ReverseTunnelResponderHandler {
        registration_crypto: header_crypto.clone(),
        stream_runtime: runtime.stream.clone(),
        udp_runtime: runtime.udp.clone(),
    };
    let responder_addr = match transport {
        ReverseTunnelTransport::Tcp => {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = TcpReverseTunnelResponderServer::new(listener, responder_handler);
            scope.spawn_required("tcp responder server", async move {
                let (_tx, rx) = loading::replace_conn_handler_channel();
                server.serve(rx).await.unwrap();
            });
            format!("tcp://{addr}").parse().unwrap()
        }
        ReverseTunnelTransport::Rtp => {
            let server = bind_rtp_responder(*header_crypto.key()).await;
            let addr = server.listener().local_addr();
            let server =
                RtpMuxReverseTunnelResponderServer::new(server, responder_handler, session_spawner);
            scope.spawn_required("rtp responder server", async move {
                let (_tx, rx) = loading::replace_conn_handler_channel();
                server.serve(rx).await.unwrap();
            });
            format!("rtpmux://{addr}").parse().unwrap()
        }
    };
    let config = initiator_config(
        "private-a",
        responder_addr,
        ConfigBuilder(header_key.into()),
        Some(ConfigBuilder(payload_key.into())),
    );
    let initiator = ReverseTunnelInitiator::new(
        ReverseTunnelInitiatorBuilder::new(config, runtime.clone())
            .unwrap()
            .handler()
            .unwrap(),
    );
    scope.spawn_required("initiator", async move {
        let (_tx, rx) = loading::replace_conn_handler_channel();
        initiator.serve(rx).await.unwrap();
    });
    let origin_addr = origin(&mut scope).await;
    let reverse_addr: RouteAddr =
        crate::reverse_tunnel::parse_reverse_tunnel_addr(transport.protocol(), "private-a")
            .unwrap();
    let chain = [crate::reverse_tunnel::hop_config(
        None,
        reverse_addr,
        header_crypto.clone(),
        Some(payload_crypto.clone()),
    )
    .unwrap()];
    let destination: RouteAddr = format!("tcp://{origin_addr}").parse().unwrap();
    scope
        .run(async {
            let mut stream = tokio::time::timeout(
                Duration::from_secs(10),
                stream::establish(&chain, destination, &runtime.stream),
            )
            .await
            .expect("reverse tunnel did not register")
            .unwrap()
            .stream;
            tokio::time::timeout(Duration::from_secs(10), async {
                stream.write_all(b"ping").await.unwrap();
                let mut response = [0; 4];
                stream.read_exact(&mut response).await.unwrap();
                assert_eq!(&response, b"pong");
            })
            .await
            .expect("encrypted reverse proxy stream stalled");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_reverse_tunnel_encrypts_payload() {
    verify_reverse_proxy_hop_with_payload(ReverseTunnelTransport::Tcp).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rtp_reverse_tunnel_encrypts_payload() {
    verify_reverse_proxy_hop_with_payload(ReverseTunnelTransport::Rtp).await;
}

async fn verify_reverse_udp_proxy_hop(
    transport: ReverseTunnelTransport,
    behind_regular_udp_hop: bool,
) {
    let mut scope = TestScope::new();
    let (runtime, session_spawner) = test_runtime(&mut scope).await;
    let header_key = "aGVsbG8";
    let payload_key = "cGF5bG9hZA";
    let header_crypto = ConfigBuilder(header_key.into()).build().unwrap();
    let payload_crypto = ConfigBuilder(payload_key.into()).build().unwrap();
    let responder_handler = ReverseTunnelResponderHandler {
        registration_crypto: header_crypto.clone(),
        stream_runtime: runtime.stream.clone(),
        udp_runtime: runtime.udp.clone(),
    };
    let responder_addr = match transport {
        ReverseTunnelTransport::Tcp => {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = TcpReverseTunnelResponderServer::new(listener, responder_handler);
            scope.spawn_required("tcp responder server", async move {
                let (_tx, rx) = loading::replace_conn_handler_channel();
                server.serve(rx).await.unwrap();
            });
            format!("tcp://{addr}").parse().unwrap()
        }
        ReverseTunnelTransport::Rtp => {
            let server = bind_rtp_responder(*header_crypto.key()).await;
            let addr = server.listener().local_addr();
            let server =
                RtpMuxReverseTunnelResponderServer::new(server, responder_handler, session_spawner);
            scope.spawn_required("rtp responder server", async move {
                let (_tx, rx) = loading::replace_conn_handler_channel();
                server.serve(rx).await.unwrap();
            });
            format!("rtpmux://{addr}").parse().unwrap()
        }
    };
    let config = initiator_config(
        "private-udp",
        responder_addr,
        ConfigBuilder(header_key.into()),
        Some(ConfigBuilder(payload_key.into())),
    );
    let initiator = ReverseTunnelInitiator::new(
        ReverseTunnelInitiatorBuilder::new(config, runtime.clone())
            .unwrap()
            .handler()
            .unwrap(),
    );
    scope.spawn_required("initiator", async move {
        let (_tx, rx) = loading::replace_conn_handler_channel();
        initiator.serve(rx).await.unwrap();
    });
    let origin = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    scope.spawn(async move {
        let mut packet = [0; 64];
        for (request, response) in [(b"ping".as_slice(), b"pong".as_slice()), (b"next", b"done")] {
            let (n, peer) = origin.recv_from(&mut packet).await.unwrap();
            assert_eq!(&packet[..n], request);
            origin.send_to(response, peer).await.unwrap();
        }
    });
    let reverse_addr: RouteAddr =
        crate::reverse_tunnel::parse_reverse_tunnel_addr(transport.protocol(), "private-udp")
            .unwrap();
    let mut chain = Vec::new();
    if behind_regular_udp_hop {
        let first_header_crypto = tokio_chacha20::config::Config::new([9; 32].into());
        let first_payload_crypto = tokio_chacha20::config::Config::new([10; 32].into());
        let server = UdpProxyConnHandler::new(
            first_header_crypto.clone(),
            Some(first_payload_crypto.clone()),
            runtime.udp.clone(),
            true,
            SpeedLimit::UNLIMITED,
        )
        .build("127.0.0.1:0")
        .await
        .unwrap();
        let server_addr = server.listener().local_addr().unwrap();
        scope.spawn_required("regular UDP proxy server", async move {
            let (_tx, rx) = loading::replace_conn_handler_channel();
            server.serve(rx).await.unwrap();
        });
        chain.push(
            crate::udp_proto::hop_config(
                None,
                crate::udp_proto::route_addr(server_addr.into()),
                first_header_crypto,
                Some(first_payload_crypto),
            )
            .unwrap(),
        );
    }
    chain.push(
        crate::reverse_tunnel::hop_config(None, reverse_addr, header_crypto, Some(payload_crypto))
            .unwrap(),
    );
    let chain: Arc<RouteChain> = chain.into();
    scope
        .run(async {
            let client = tokio::time::timeout(
                Duration::from_secs(10),
                UdpProxyClient::establish(
                    chain,
                    crate::udp_proto::route_addr(origin_addr.into()),
                    &runtime.udp,
                ),
            )
            .await
            .expect("UDP reverse tunnel did not register")
            .unwrap();
            let (mut read, mut write) = client.into_split();
            tokio::time::timeout(Duration::from_secs(10), async {
                write.send(b"ping").await.unwrap();
                let mut response = [0; 4];
                let n = read.recv(&mut response).await.unwrap();
                assert_eq!(n, response.len());
                assert_eq!(&response, b"pong");
                write.send(b"next").await.unwrap();
                let n = read.recv(&mut response).await.unwrap();
                assert_eq!(n, response.len());
                assert_eq!(&response, b"done");
            })
            .await
            .expect("encrypted UDP reverse proxy flow stalled");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_reverse_tunnel_carries_udp_with_payload_encryption() {
    verify_reverse_udp_proxy_hop(ReverseTunnelTransport::Tcp, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rtp_reverse_tunnel_is_a_later_udp_hop_with_per_hop_payload_encryption() {
    verify_reverse_udp_proxy_hop(ReverseTunnelTransport::Rtp, true).await;
}

/// A probe over a reverse tunnel on the rtp mux transport, driven through
/// the production [`probe_rtt`], must close the echo flow promptly once
/// its write half is shut down: the tunnel's mux stream propagates the
/// clean EOF to the initiator's echo flow, whose response writer closes,
/// observed as a clean EOF on the probe's read half and reported through
/// the flow-completion signal rather than a fixed sleep.
#[tokio::test(flavor = "multi_thread")]
async fn rtp_reverse_tunnel_probe_closes_the_flow_promptly() {
    let mut scope = TestScope::new();
    let (runtime, session_spawner) = test_runtime(&mut scope).await;
    let crypto = tokio_chacha20::config::Config::new([7; 32].into());
    let responder_handler = ReverseTunnelResponderHandler {
        registration_crypto: crypto.clone(),
        stream_runtime: runtime.stream.clone(),
        udp_runtime: runtime.udp.clone(),
    };
    let server = bind_rtp_responder(*crypto.key()).await;
    let addr = server.listener().local_addr();
    let server =
        RtpMuxReverseTunnelResponderServer::new(server, responder_handler, session_spawner);
    scope.spawn_required("rtp responder server", async move {
        let (_tx, rx) = loading::replace_conn_handler_channel();
        server.serve(rx).await.unwrap();
    });
    let responder_addr: RouteAddr = format!("rtpmux://{addr}").parse().unwrap();
    let initiator = ReverseTunnelInitiator::new(initiator_handler(
        "private-udp",
        responder_addr,
        ReverseTunnelTransport::Rtp,
        crypto.clone(),
        runtime.clone(),
    ));
    scope.spawn_required("initiator", async move {
        let (_tx, rx) = loading::replace_conn_handler_channel();
        initiator.serve(rx).await.unwrap();
    });
    let chain: Arc<RouteChain> = Arc::from([crate::reverse_tunnel::hop_config(
        None,
        crate::reverse_tunnel::parse_reverse_tunnel_addr("revtunrtp", "private-udp").unwrap(),
        crypto,
        None,
    )
    .unwrap()]);
    scope
        .run(async {
            let mut pkt_buf = BytesMut::with_capacity(PACKET_BUFFER_LENGTH);
            let (rtt, probe_epilog) = tokio::time::timeout(
                Duration::from_secs(30),
                probe_rtt(&mut pkt_buf, &chain, &runtime.udp),
            )
            .await
            .expect("timed out probing the reverse tunnel")
            .unwrap();
            assert!(rtt > Duration::ZERO);
            assert!(rtt < Duration::from_secs(1));
            // The teardown epilog is owned by the caller: spawn it into a
            // scoped JoinSet, as `probe_task` does in production, so the
            // flow's end is observed and reported.
            let mut epilogs = tokio::task::JoinSet::new();
            if let Some(fut) = probe_epilog.fut {
                epilogs.spawn(fut);
            }
            let mut flow_end = probe_epilog.end;

            // Await the actual flow termination: the completion signal must
            // report a clean EOF well under the safety timeout.
            let end = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let value = *flow_end.borrow_and_update();
                    if value != ProbeFlowEnd::Pending {
                        return value;
                    }
                    flow_end.changed().await.unwrap();
                }
            })
            .await
            .expect("the reverse-tunnel echo flow must terminate promptly");
            assert_eq!(end, ProbeFlowEnd::Eof);
        })
        .await;
}

async fn verify_reverse_proxy_hop(transport: ReverseTunnelTransport) {
    let mut scope = TestScope::new();
    let (runtime, session_spawner) = test_runtime(&mut scope).await;
    let crypto = tokio_chacha20::config::Config::new([7; 32].into());
    let responder_handler = ReverseTunnelResponderHandler {
        registration_crypto: crypto.clone(),
        stream_runtime: runtime.stream.clone(),
        udp_runtime: runtime.udp.clone(),
    };
    let responder_addr = match transport {
        ReverseTunnelTransport::Tcp => {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = TcpReverseTunnelResponderServer::new(listener, responder_handler);
            scope.spawn_required("tcp responder server", async move {
                let (_tx, rx) = loading::replace_conn_handler_channel();
                server.serve(rx).await.unwrap();
            });
            format!("tcp://{addr}").parse().unwrap()
        }
        ReverseTunnelTransport::Rtp => {
            let server = bind_rtp_responder(*crypto.key()).await;
            let addr = server.listener().local_addr();
            let server =
                RtpMuxReverseTunnelResponderServer::new(server, responder_handler, session_spawner);
            scope.spawn_required("rtp responder server", async move {
                let (_tx, rx) = loading::replace_conn_handler_channel();
                server.serve(rx).await.unwrap();
            });
            format!("rtpmux://{addr}").parse().unwrap()
        }
    };
    let initiator = ReverseTunnelInitiator::new(initiator_handler(
        "private-a",
        responder_addr,
        transport,
        crypto.clone(),
        runtime.clone(),
    ));
    scope.spawn_required("initiator", async move {
        let (_tx, rx) = loading::replace_conn_handler_channel();
        initiator.serve(rx).await.unwrap();
    });
    let origin_addr = origin(&mut scope).await;
    let reverse_addr: RouteAddr =
        crate::reverse_tunnel::parse_reverse_tunnel_addr(transport.protocol(), "private-a")
            .unwrap();
    let chain = [crate::reverse_tunnel::hop_config(None, reverse_addr, crypto, None).unwrap()];
    let destination: RouteAddr = format!("tcp://{origin_addr}").parse().unwrap();
    scope
        .run(async {
            let mut stream = tokio::time::timeout(
                Duration::from_secs(10),
                stream::establish(&chain, destination, &runtime.stream),
            )
            .await
            .expect("reverse tunnel did not register")
            .unwrap()
            .stream;
            tokio::time::timeout(Duration::from_secs(10), async {
                stream.write_all(b"ping").await.unwrap();
                let mut response = [0; 4];
                stream.read_exact(&mut response).await.unwrap();
                assert_eq!(&response, b"pong");
            })
            .await
            .expect("reverse proxy stream stalled");
            // The registered tunnel is addressable by name on both the stream
            // and UDP connector tables; each must report its peer and uptime.
            let tracer = stream::StreamTracer::new(runtime.stream.clone());
            let stream_stats = tracer.session_stats(&chain).await;
            assert!(
                stream_stats
                    .as_deref()
                    .is_some_and(|s| s.starts_with("peer=")),
                "stream named-session stats: {stream_stats:?}"
            );
            let udp_stats = runtime
                .udp
                .connector
                .named_session_stats(transport.protocol(), "private-a");
            assert!(
                udp_stats.as_deref().is_some_and(|s| s.starts_with("peer=")),
                "udp named-session stats: {udp_stats:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_reverse_tunnel_is_a_named_proxy_hop() {
    verify_reverse_proxy_hop(ReverseTunnelTransport::Tcp).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rtp_reverse_tunnel_is_a_named_proxy_hop() {
    verify_reverse_proxy_hop(ReverseTunnelTransport::Rtp).await;
}

/// A clock that follows tokio's (paused) virtual time, so a task driven under
/// `start_paused` observes the same advance that `tokio::time::sleep`
/// produces. Lets the reconnect loop's session-stability boundary be placed
/// at an exact virtual instant instead of a real 30-second wait.
#[derive(Debug)]
struct VirtualClock {
    base: std::time::Instant,
    epoch: tokio::time::Instant,
}
impl VirtualClock {
    fn new() -> Self {
        Self {
            base: std::time::Instant::now(),
            epoch: tokio::time::Instant::now(),
        }
    }
}
impl common::clock::Clock for VirtualClock {
    fn now(&self) -> std::time::Instant {
        self.base + self.epoch.elapsed()
    }
}

/// The reconnect loop folds each session's measured stability into the backoff
/// at its `on_session_ended` call site, using the injected clock. Two short
/// sessions grow the backoff (250ms, then 500ms); a stable third session must
/// reset it, so the wait before the fourth session is the initial 250ms again.
/// Removing the call (or mis-guarding its `>=` stability check) leaves the
/// grown backoff in place, and the fourth session's start instant moves.
#[tokio::test(start_paused = true)]
async fn a_stable_session_resets_the_reconnect_backoff_at_the_serve_call_site() {
    use std::sync::Mutex;

    use super::initiator::{INITIAL_RECONNECT_DELAY, STABLE_SESSION, serve_initiator_session_loop};
    use common::clock::Clock;

    let mut scope = TestScope::new();
    let (runtime, _spawner) = test_runtime(&mut scope).await;
    let handler = initiator_handler(
        "private-a",
        "tcp://127.0.0.1:7000".parse().unwrap(),
        ReverseTunnelTransport::Tcp,
        tokio_chacha20::config::Config::new([7; 32].into()),
        runtime,
    );
    let clock = Arc::new(VirtualClock::new());
    let starts = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = loading::replace_conn_handler_channel();
    let mut tx = Some(tx);
    let mut calls = 0usize;
    serve_initiator_session_loop(
        handler,
        Arc::clone(&clock) as Arc<dyn common::clock::Clock>,
        rx,
        {
            let clock = Arc::clone(&clock);
            let starts = Arc::clone(&starts);
            move |_handler| {
                let index = calls;
                calls += 1;
                starts.lock().unwrap().push(clock.now());
                if index == 3 {
                    // End the loop by dropping the replacement channel after the
                    // fourth session has started.
                    drop(tx.take());
                }
                let stable = index == 2;
                Box::pin(async move {
                    if stable {
                        tokio::time::sleep(STABLE_SESSION).await;
                    }
                    Err(super::wire::ReverseTunnelSessionError::Closed)
                })
            }
        },
    )
    .await
    .unwrap();

    let starts = starts.lock().unwrap().clone();
    assert_eq!(
        starts.len(),
        4,
        "the loop must run the four scripted sessions"
    );
    assert_eq!(
        starts[1] - starts[0],
        INITIAL_RECONNECT_DELAY,
        "the first post-session wait is the initial backoff"
    );
    assert_eq!(
        starts[2] - starts[1],
        INITIAL_RECONNECT_DELAY * 2,
        "a second short session doubles the backoff"
    );
    assert_eq!(
        starts[3] - starts[2],
        STABLE_SESSION + INITIAL_RECONNECT_DELAY,
        "a stable session must reset the backoff at the serve call site"
    );
}

/// A raw (non-initiator) client proves the responder validates the
/// registration request before it registers anything: an unsupported wire
/// version and an invalid tunnel name are each rejected with their own
/// `RegisterError` and no mux session is started.
#[tokio::test(flavor = "multi_thread")]
async fn responder_rejects_an_unsupported_version_and_an_invalid_name() {
    use super::wire::{REGISTER_VERSION, RegisterError, RegisterRequest, RegisterResponse};
    use ae::anti_replay::ValidatorRef;
    use common::header::codec::{timed_read_header_async, timed_write_header_async};

    let mut scope = TestScope::new();
    let (runtime, _session_spawner) = test_runtime(&mut scope).await;
    let crypto = tokio_chacha20::config::Config::new([9; 32].into());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = ReverseTunnelResponderHandler {
        registration_crypto: crypto.clone(),
        stream_runtime: runtime.stream.clone(),
        udp_runtime: runtime.udp.clone(),
    };
    let server = TcpReverseTunnelResponderServer::new(listener, handler);
    scope.spawn_required("tcp responder server", async move {
        let (_tx, rx) = loading::replace_conn_handler_channel();
        server.serve(rx).await.unwrap();
    });
    scope
        .run(async {
            let validator = ValidatorRef::Replay(&runtime.stream.replay_validator);
            for (version, name, expected) in [
                (
                    REGISTER_VERSION.wrapping_add(1),
                    "private-a",
                    RegisterError::UnsupportedVersion,
                ),
                (REGISTER_VERSION, "bad name!", RegisterError::InvalidName),
            ] {
                let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
                timed_write_header_async(
                    &mut client,
                    &RegisterRequest {
                        version,
                        name: name.into(),
                    },
                    *crypto.key(),
                    common::STREAM_IO_TIMEOUT,
                )
                .await
                .unwrap();
                let response: RegisterResponse = tokio::time::timeout(
                    Duration::from_secs(10),
                    timed_read_header_async(
                        &mut client,
                        *crypto.key(),
                        &validator,
                        common::STREAM_IO_TIMEOUT,
                    ),
                )
                .await
                .expect("timed out reading the register response")
                .unwrap();
                assert_eq!(
                    response.result,
                    Err(expected),
                    "version={version} name={name}"
                );
            }
        })
        .await;
}

/// The prepare pipeline rejects a duplicate initiator name and a duplicate
/// responder listen address with the offending key, and otherwise binds each
/// responder transport through its own builder.
#[tokio::test(flavor = "multi_thread")]
async fn prepare_reports_duplicate_keys_and_binds_both_responder_transports() {
    let mut scope = TestScope::new();
    let (runtime, _session_spawner) = test_runtime(&mut scope).await;
    let loader = ReverseTunnelLoader::new();
    let snapshot = loader.snapshot();
    scope
        .run(async {
            let header_key = || ConfigBuilder("aGVsbG8".into());
            let dup_initiators = ReverseTunnelConfig {
                initiator: vec![
                    initiator_config(
                        "private-a",
                        "tcp://127.0.0.1:1".parse().unwrap(),
                        header_key(),
                        None,
                    ),
                    initiator_config(
                        "private-a",
                        "tcp://127.0.0.1:2".parse().unwrap(),
                        header_key(),
                        None,
                    ),
                ],
                responder: vec![],
            };
            let err = match prepare(dup_initiators, &snapshot, runtime.clone()).await {
                Ok(_) => panic!("a duplicate initiator key must be rejected"),
                Err(err) => err,
            };
            let text = format!("{err}");
            assert!(
                text.contains("duplicate reverse tunnel configuration key")
                    && text.contains("private-a"),
                "{err}"
            );

            let tcp_responder = |addr: &str| ReverseTunnelResponderConfig {
                protocol: Box::new(TcpReverseTunnelResponderTransport::new(
                    addr.parse().unwrap(),
                    header_key(),
                )),
            };
            let rtp_responder = |ports: RtpMuxPorts| {
                let listen_addr = format!("rtpmux://127.0.0.1:{}", ports.interactive_port())
                    .parse()
                    .unwrap();
                ReverseTunnelResponderConfig {
                    protocol: Box::new(RtpMuxReverseTunnelResponderTransport::new(
                        listen_addr,
                        header_key(),
                        false,
                        ports,
                    )),
                }
            };
            let dup_responders = ReverseTunnelConfig {
                initiator: vec![],
                responder: vec![
                    tcp_responder("tcp://127.0.0.1:0"),
                    tcp_responder("tcp://127.0.0.1:0"),
                ],
            };
            let err = match prepare(dup_responders, &snapshot, runtime.clone()).await {
                Ok(_) => panic!("a duplicate responder key must be rejected"),
                Err(err) => err,
            };
            assert!(
                format!("{err}").contains("duplicate reverse tunnel configuration key"),
                "{err}"
            );

            let tcp_config = ReverseTunnelConfig {
                initiator: vec![],
                responder: vec![tcp_responder("tcp://127.0.0.1:0")],
            };
            prepare(tcp_config, &snapshot, runtime.clone())
                .await
                .expect("tcp responder prepare");
            let (interactive, bulk) = free_udp_port_pair();
            let ports = RtpMuxPorts::new(interactive, bulk).unwrap();
            let rtp_config = ReverseTunnelConfig {
                initiator: vec![],
                responder: vec![rtp_responder(ports)],
            };
            prepare(rtp_config, &snapshot, runtime.clone())
                .await
                .expect("rtp responder prepare");
        })
        .await;
}

/// A minimal `tracing::Subscriber` that renders every event's fields to an
/// in-memory buffer, so a test can assert the *content* of the responder's
/// `warn!` output (which path a failed session took) instead of only
/// counting outcomes. Installed as the thread-local default; a current-thread
/// test runtime shares it with every spawned task.
#[derive(Default)]
struct CaptureVisitor {
    parts: Vec<String>,
}
impl tracing::field::Visit for CaptureVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.parts.push(format!("{}={value:?}", field.name()));
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.parts.push(format!("{}={value}", field.name()));
    }
    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.parts.push(format!("{}={value}", field.name()));
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.parts.push(format!("{}={value}", field.name()));
    }
    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.parts.push(format!("{}={value}", field.name()));
    }
    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.parts.push(format!("{}={value}", field.name()));
    }
}
#[derive(Debug)]
struct CaptureSubscriber {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}
impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = CaptureVisitor::default();
        event.record(&mut visitor);
        let mut buf = self.buf.lock().unwrap();
        buf.extend_from_slice(
            format!(
                "[{}] {}\n",
                event.metadata().target(),
                visitor.parts.join(" ")
            )
            .as_bytes(),
        );
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

static REVTUN_LOG_BUF: std::sync::LazyLock<std::sync::Arc<std::sync::Mutex<Vec<u8>>>> =
    std::sync::LazyLock::new(std::sync::Arc::default);

/// Install the process-global capture subscriber (idempotent across tests in
/// this binary; the assertion needles are unique to the emitting test).
fn capture_revtun_logs() {
    let _ = tracing::subscriber::set_global_default(CaptureSubscriber {
        buf: std::sync::Arc::clone(&REVTUN_LOG_BUF),
    });
}

fn rendered_revtun() -> String {
    String::from_utf8(REVTUN_LOG_BUF.lock().unwrap().clone()).unwrap()
}

/// The reconnect loop replaces its handler when a replacement arrives while a
/// session is running or while the backoff is being waited out, and returns
/// `Ok` when the replacement channel closes mid-session. Each step is
/// observed through the *next* session's reported handler name.
#[tokio::test(start_paused = true)]
async fn the_reconnect_loop_swaps_the_handler_mid_session_and_mid_backoff() {
    use super::initiator::serve_initiator_session_loop;

    let mut scope = TestScope::new();
    let (runtime, _spawner) = test_runtime(&mut scope).await;
    let crypto = tokio_chacha20::config::Config::new([7; 32].into());
    let session_log: Arc<std::sync::Mutex<Vec<Arc<str>>>> = Arc::default();
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<Arc<str>>();
    let (release_tx, release_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    // Sessions run sequentially; the single release receiver is shared under
    // a mutex so each session can await its own release signal.
    let release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let clock = Arc::new(VirtualClock::new());
    let (tx, rx) = loading::replace_conn_handler_channel();
    let session_log2 = Arc::clone(&session_log);
    let started_tx2 = started_tx.clone();
    let mut tasks = tokio::task::JoinSet::new();
    let run = tx.clone();
    let loop_crypto = crypto.clone();
    let loop_runtime = runtime.clone();
    tasks.spawn(async move {
        serve_initiator_session_loop(
            initiator_handler(
                "private-a",
                "tcp://127.0.0.1:7000".parse().unwrap(),
                ReverseTunnelTransport::Tcp,
                loop_crypto,
                loop_runtime,
            ),
            Arc::clone(&clock) as Arc<dyn common::clock::Clock>,
            rx,
            move |handler| {
                session_log2.lock().unwrap().push(handler.name.clone());
                let _ = started_tx2.send(handler.name.clone());
                let release_rx2 = Arc::clone(&release_rx);
                Box::pin(async move {
                    let mut release = release_rx2.lock().await;
                    let rx = release.as_mut().expect("release receiver");
                    let _ = rx.recv().await;
                    Err(super::wire::ReverseTunnelSessionError::Closed)
                })
            },
        )
        .await
        .unwrap();
    });
    // Session 0 (handler a) starts; a replacement arrives while the session
    // is still running -> the select's replacement arm swaps the handler.
    let first = started_rx.recv().await.expect("session 0 must start");
    assert_eq!(&*first, "private-a");
    let handler_b = initiator_handler(
        "private-b",
        "tcp://127.0.0.1:7000".parse().unwrap(),
        ReverseTunnelTransport::Tcp,
        crypto.clone(),
        runtime.clone(),
    );
    run.send(handler_b).unwrap();
    let second = started_rx
        .recv()
        .await
        .expect("session 1 must start with handler b");
    assert_eq!(
        &*second, "private-b",
        "the mid-session replacement must swap the handler"
    );
    // End session 1: the loop enters its backoff wait, where a second
    // replacement is consumed by the backoff select's replacement arm.
    release_tx.send(()).unwrap();
    let handler_c = initiator_handler(
        "private-c",
        "tcp://127.0.0.1:7000".parse().unwrap(),
        ReverseTunnelTransport::Tcp,
        crypto.clone(),
        runtime,
    );
    run.send(handler_c).unwrap();
    let third = started_rx
        .recv()
        .await
        .expect("session 2 must start with handler c");
    assert_eq!(
        &*third, "private-c",
        "the backoff-period replacement must swap the handler"
    );
    // Closing the channel while a session runs makes the loop's session
    // select return `Ok` through its replacement-error arm.
    drop(run);
    drop(tx);
    timeout_join(&mut tasks).await;
    let names: Vec<String> = session_log
        .lock()
        .unwrap()
        .iter()
        .map(|n| n.as_ref().to_string())
        .collect();
    assert_eq!(names, ["private-a", "private-b", "private-c"]);
}

async fn timeout_join(tasks: &mut tokio::task::JoinSet<()>) {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(res) = tasks.join_next().await {
            res.unwrap();
        }
    });
    done.await.expect("the reconnect loop must terminate");
}

/// Committing a prepared reverse-tunnel config through the loader pipeline
/// spawns every serve task, and a second prepare+commit on the live loaders
/// produces *replacements* rather than new tasks: the existing TCP/RTP
/// responders swap their handlers through the serve loop's replacement
/// select, the initiator's reconnect loop accepts its replacement,
/// and dropping the loader closes the channels so every serve task returns.
#[tokio::test(flavor = "current_thread")]
async fn loader_commit_spawns_then_replaces_servers_and_shuts_down() {
    let mut scope = TestScope::new();
    let (runtime, _session_spawner) = test_runtime(&mut scope).await;
    capture_revtun_logs();
    let (interactive, bulk) = free_udp_port_pair();
    let ports = RtpMuxPorts::new(interactive, bulk).unwrap();
    let make_config = || ReverseTunnelConfig {
        initiator: vec![initiator_config(
            "private-a",
            "tcp://127.0.0.1:1".parse().unwrap(),
            ConfigBuilder("aGVsbG8".into()),
            None,
        )],
        responder: vec![
            ReverseTunnelResponderConfig {
                protocol: Box::new(TcpReverseTunnelResponderTransport::new(
                    "tcp://127.0.0.1:0".parse().unwrap(),
                    ConfigBuilder("aGVsbG8".into()),
                )),
            },
            ReverseTunnelResponderConfig {
                protocol: Box::new(RtpMuxReverseTunnelResponderTransport::new(
                    format!("rtpmux://127.0.0.1:{interactive}").parse().unwrap(),
                    ConfigBuilder("aGVsbG8".into()),
                    false,
                    ports,
                )),
            },
        ],
    };
    let mut loader = ReverseTunnelLoader::default();
    let mut tasks = tokio::task::JoinSet::new();
    // First commit spawns one task per configured tunnel.
    let prepared = prepare(make_config(), &loader.snapshot(), runtime.clone())
        .await
        .unwrap();
    loader.commit(&mut tasks, prepared).unwrap();
    assert_eq!(
        tasks.len(),
        3,
        "one serve task per initiator/responder config"
    );
    // Let the serve loops observe the spawned listeners before replacing.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    // Second prepare+commit produces replacements (no new spawns): every
    // live listener swaps its handler through its own replacement select.
    let prepared2 = prepare(make_config(), &loader.snapshot(), runtime)
        .await
        .unwrap();
    loader.commit(&mut tasks, prepared2).unwrap();
    assert_eq!(tasks.len(), 3, "replacements must not spawn new tasks");
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let rendered = rendered_revtun();
    assert!(
        rendered.contains("Connection handler set"),
        "the serve loops must apply the replacement handler:\n{rendered}"
    );
    // Dropping the loader closes every replacement channel; each serve task
    // then returns `Ok` through its shutdown path.
    drop(loader);
    let mut completed = 0;
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(res) = tasks.join_next().await {
            let _ = res.unwrap_or_else(|e| panic!("serve task failed: {e}"));
            completed += 1;
        }
    });
    done.await
        .expect("all serve tasks must terminate after the channels close");
    assert_eq!(completed, 3);
}

/// A responder bound to an address that is already taken is reported as a
/// `BuildError::Bind` by the prepare pipeline, not silently swallowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_responder_bind_failure_is_reported_by_prepare() {
    let mut scope = TestScope::new();
    let (runtime, _session_spawner) = test_runtime(&mut scope).await;
    // Occupy a loopback port deterministically (the rtpmux transport binds a
    // UDP socket), then try to prepare a responder on exactly that address.
    let occupant = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let occupied = occupant.local_addr().unwrap();
    let (_free_interactive, free_bulk) = free_udp_port_pair();
    let occupied_port = occupied.port();
    let ports = RtpMuxPorts::new(occupied_port, free_bulk).unwrap();
    let config = ReverseTunnelConfig {
        initiator: vec![],
        responder: vec![ReverseTunnelResponderConfig {
            protocol: Box::new(RtpMuxReverseTunnelResponderTransport::new(
                format!("rtpmux://127.0.0.1:{occupied_port}")
                    .parse()
                    .unwrap(),
                ConfigBuilder("aGVsbG8".into()),
                false,
                ports,
            )),
        }],
    };
    let loader = ReverseTunnelLoader::default();
    scope
        .run(async {
            let error = match prepare(config, &loader.snapshot(), runtime).await {
                Ok(_) => panic!("a bind onto an occupied address must fail"),
                Err(error) => error,
            };
            let text = format!("{error}");
            assert!(
                text.contains("already in use"),
                "the bind failure must be surfaced as an address-in-use error: {error}"
            );
        })
        .await;
}

/// The scope holds a handle to the runtime the required actors watch — the mux
/// connector drivers, the retention actor and the session spawner all end when
/// the last runtime handle drops — so a body that drops the runtime it was
/// handed releases only its own handle and no required actor is released.
///
/// The stage after the drop is what makes this decisive: a released actor is
/// given time to reach the scope, so a runtime the scope fails to hold would
/// fail here on every run — the drivers as `ConnectorExited`, the retention
/// actor as an early exit — instead of on the runs where the scheduler beats
/// the body's return.
#[tokio::test(flavor = "multi_thread")]
async fn the_scope_holds_the_runtime_its_required_actors_watch() {
    let mut scope = TestScope::new();
    let (runtime, _session_spawner) = test_runtime(&mut scope).await;
    scope
        .run(async move {
            drop(runtime);
            for _ in 0..64 {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        })
        .await;
}
