//! The deployed-path diagnosis: is the proxy chain adding a tail the
//! `rtp_mux`-direct arms cannot see, at matched end-to-end client-to-echo RTT?
//!

#![recursion_limit = "256"]

use std::{
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::{
    header::{codec::timed_write_header_async, preamble},
    proxy_runtime::{addr::RouteAddr, header::StreamRequestHeader},
};
use netem_test::{NetemConfig, NetemPair};
use protocol::stream_proto::streams::mux::{MuxFlowKind, write_flow_kind};
use rtp_mux::{
    LaneClass, ObfuscationKey, RtpMuxConnector, RtpMuxConnectorConfig, RtpMuxServer,
    RtpMuxServerConfig, SessionSpawner,
};
use serde_json::json;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

const HEADER_KEY: &str = "cHJveHktZXhhbXBsZS1rZXk";
const OBFUSCATION_KEY: [u8; 32] = [0x42; 32];

const MESSAGE_BYTES: usize = 256;

const RTT_MATCH_TOL: Duration = Duration::from_millis(20);

const BULK_CAPACITY_BPS: u64 = 8_000_000;
const BULK_WARMUP: Duration = Duration::from_secs(3);
const BULK_WINDOW: Duration = Duration::from_secs(5);
const DIRECT_BULK_SATURATION: f64 = 0.5;

const POOL_READY_MIN: f64 = 1.0;
const POOL_READY_DEADLINE: Duration = Duration::from_secs(120);
const POOL_READY_DEADLINE_FAULT: Duration = Duration::from_secs(10);
const POOL_REPLICATIONS: usize = 3;
const POOL_SETTLE: Duration = Duration::from_secs(3);
const POOL_READY_POLL: Duration = Duration::from_millis(50);
const POOL_READY_METRIC: &str = "stream_pool_ready";

fn alloc_adjacent_udp_pair() -> (u16, u16) {
    for _ in 0..256 {
        let Ok(first) = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else {
            continue;
        };
        let port = first.local_addr().unwrap().port();
        match port.checked_add(1) {
            None => continue,
            Some(next) => {
                let Ok(second) = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, next)) else {
                    continue;
                };
                drop(first);
                drop(second);
                return (port, next);
            }
        }
    }
    panic!("no adjacent free UDP port pair in 256 draws");
}

fn alloc_tcp_port() -> u16 {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)
}

#[derive(Clone, Copy)]
struct Regime {
    name: &'static str,
    owd: Duration,
    jitter: Duration,
    loss: u32,
    rate_bps: u64,
    seed: u64,
}

impl Regime {
    const fn clean25() -> Self {
        Self {
            name: "clean25",
            owd: Duration::from_millis(25),
            jitter: Duration::from_millis(5),
            loss: u32::MAX / 50,
            rate_bps: 0,
            seed: 42,
        }
    }

    const fn field100() -> Self {
        Self {
            name: "field100",
            owd: Duration::from_millis(100),
            jitter: Duration::from_millis(5),
            loss: u32::MAX / 50,
            rate_bps: 0,
            seed: 43,
        }
    }

    const fn jitter25() -> Self {
        Self {
            name: "jitter25",
            loss: 0,
            ..Self::clean25()
        }
    }

    const fn clean25_shaped() -> Self {
        Self {
            name: "clean25_shaped",
            rate_bps: BULK_CAPACITY_BPS,
            ..Self::clean25()
        }
    }

    fn c2s(&self, extra_owd: Duration) -> NetemConfig {
        NetemConfig {
            latency: self.owd + extra_owd,
            jitter: self.jitter,
            loss: self.loss,
            rate: self.rate_bps,
            seed: self.seed,
            ..NetemConfig::default()
        }
    }

    fn s2c(&self, extra_owd: Duration) -> NetemConfig {
        NetemConfig {
            seed: self.seed.wrapping_add(1),
            ..self.c2s(extra_owd)
        }
    }
}

struct ImpairedHop {
    interactive: NetemPair,
    bulk: NetemPair,
    client_addr: SocketAddr,
    bulk_client_addr: SocketAddr,
}

impl ImpairedHop {
    fn spawn(
        server_interactive: SocketAddr,
        server_bulk: SocketAddr,
        c2s: &NetemConfig,
        s2c: &NetemConfig,
    ) -> Self {
        let (client_port, bulk_client_port) = alloc_adjacent_udp_pair();
        let interactive = NetemPair::spawn_on(
            server_interactive,
            c2s.clone(),
            s2c.clone(),
            localhost(client_port),
            localhost(0),
        )
        .expect("bind the interactive-lane netem pair");
        let bulk = NetemPair::spawn_on(
            server_bulk,
            c2s.clone(),
            s2c.clone(),
            localhost(bulk_client_port),
            localhost(0),
        )
        .expect("bind the bulk-lane netem pair");
        let client_addr = interactive.client_addr();
        let bulk_client_addr = bulk.client_addr();
        Self {
            interactive,
            bulk,
            client_addr,
            bulk_client_addr,
        }
    }

    fn stop(self) {
        self.interactive.stop();
        self.bulk.stop();
    }
}

#[derive(Clone)]
struct TaskScope {
    tasks: Arc<std::sync::Mutex<JoinSet<()>>>,
}

impl TaskScope {
    fn new() -> Self {
        Self {
            tasks: Arc::new(std::sync::Mutex::new(JoinSet::new())),
        }
    }

    fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tasks.lock().unwrap().spawn(fut);
    }

    fn session_spawner(&self) -> SessionSpawner {
        let scope = self.clone();
        SessionSpawner::new(move |fut| scope.spawn(fut))
    }

    fn reap_ready(&self) {
        let mut tasks = self.tasks.lock().unwrap();
        while let Some(joined) = tasks.try_join_next() {
            joined.expect("a scoped task panicked");
        }
    }
}

async fn spawn_tcp_echo() -> (SocketAddr, TaskScope) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let scope = TaskScope::new();
    let accepted = scope.clone();
    scope.spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            accepted.spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    (addr, scope)
}

struct ChainHandle {
    child: tokio::process::Child,
    hop: ImpairedHop,
    access_addr: SocketAddr,
    dir: PathBuf,
}

fn chain_config_text(
    hop_addr: SocketAddr,
    hop_bulk: SocketAddr,
    proxy_addr: SocketAddr,
    proxy_bulk: u16,
    access_port: u16,
    echo: SocketAddr,
    pool_key: Option<&str>,
) -> String {
    let pool = match pool_key {
        Some(key) => format!("[stream]\npool = [\"{key}\"]\n\n"),
        None => String::new(),
    };
    format!(
        r#"{pool}[stream.upstream]
"hop" = {{ rtp_mux = {{ address = "{hop_host}", header_key = "{HEADER_KEY}", ports = {{ interactive = {hop_port}, bulk = {hop_bulk_port} }} }} }}

[access_server.stream.conn_selector]
"default" = {{ chains = [ {{ weight = 1, chain = ["hop"] }} ], probe_rtt = false, active_chains = 1 }}

[[access_server.tcp_server]]
listen_addr = "127.0.0.1:{access_port}"
destination = "tcp://{echo}"
conn_selector = "default"

[[proxy_server.rtp_mux_server]]
allow_loopback = true
rtp_mux = {{ listen_host = "{proxy_host}", header_key = "{HEADER_KEY}", ports = {{ interactive = {proxy_port}, bulk = {proxy_bulk_port} }} }}
"#,
        hop_host = hop_addr.ip(),
        hop_port = hop_addr.port(),
        hop_bulk_port = hop_bulk.port(),
        proxy_host = proxy_addr.ip(),
        proxy_port = proxy_addr.port(),
        proxy_bulk_port = proxy_bulk,
    )
}

fn write_chain_config(
    dir: &Path,
    hop_addr: SocketAddr,
    hop_bulk: SocketAddr,
    proxy_addr: SocketAddr,
    proxy_bulk: u16,
    access_port: u16,
    echo: SocketAddr,
) -> PathBuf {
    write_config_text(
        dir,
        chain_config_text(
            hop_addr,
            hop_bulk,
            proxy_addr,
            proxy_bulk,
            access_port,
            echo,
            None,
        ),
    )
}

fn write_pooled_chain_config(
    dir: &Path,
    hop_addr: SocketAddr,
    hop_bulk: SocketAddr,
    proxy_addr: SocketAddr,
    proxy_bulk: u16,
    access_port: u16,
    echo: SocketAddr,
) -> PathBuf {
    write_config_text(
        dir,
        chain_config_text(
            hop_addr,
            hop_bulk,
            proxy_addr,
            proxy_bulk,
            access_port,
            echo,
            Some("hop"),
        ),
    )
}

fn write_config_text(dir: &Path, config: String) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, config).unwrap();
    path
}

async fn start_chain(
    tag: &str,
    regime: &Regime,
    extra_owd: Duration,
    echo: SocketAddr,
) -> ChainHandle {
    start_chain_inner(tag, regime, extra_owd, echo, false, None)
        .await
        .0
}

async fn start_pooled_chain(
    tag: &str,
    regime: &Regime,
    extra_owd: Duration,
    echo: SocketAddr,
) -> (ChainHandle, SocketAddr) {
    let monitor_port = alloc_tcp_port();
    let (chain, monitor) =
        start_chain_inner(tag, regime, extra_owd, echo, true, Some(monitor_port)).await;
    (
        chain,
        monitor.expect("a pooled chain always attaches its monitor listener"),
    )
}

async fn start_chain_inner(
    tag: &str,
    regime: &Regime,
    extra_owd: Duration,
    echo: SocketAddr,
    pool: bool,
    monitor_port: Option<u16>,
) -> (ChainHandle, Option<SocketAddr>) {
    let (proxy_port, proxy_bulk) = alloc_adjacent_udp_pair();
    let proxy_addr = localhost(proxy_port);
    let hop = ImpairedHop::spawn(
        proxy_addr,
        localhost(proxy_bulk),
        &regime.c2s(extra_owd),
        &regime.s2c(extra_owd),
    );
    let access_port = alloc_tcp_port();
    let dir = unique_temp_dir(tag);
    let path = if pool {
        write_pooled_chain_config(
            &dir,
            hop.client_addr,
            hop.bulk_client_addr,
            proxy_addr,
            proxy_bulk,
            access_port,
            echo,
        )
    } else {
        write_chain_config(
            &dir,
            hop.client_addr,
            hop.bulk_client_addr,
            proxy_addr,
            proxy_bulk,
            access_port,
            echo,
        )
    };

    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_proxy"));
    command.arg(&path);
    if let Some(port) = monitor_port {
        command.arg("--monitor").arg(format!("127.0.0.1:{port}"));
    }
    let child = command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the proxy binary");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if TcpStream::connect(localhost(access_port)).await.is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the proxy binary never opened its access listener"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    (
        ChainHandle {
            child,
            hop,
            access_addr: localhost(access_port),
            dir,
        },
        monitor_port.map(localhost),
    )
}

impl ChainHandle {
    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
        self.hop.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "proxy-path-perf-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RelayImpl {
    Tokio,
    ProxyTimeout,
    ProxyTimed,
}

const IN_PROCESS_ECHO: u8 = 0;
const RELAY_TOKIO: u8 = 1;
const RELAY_PROXY_TIMEOUT: u8 = 2;
const RELAY_PROXY_TIMED: u8 = 3;

fn relay_impl_of(mode: u8) -> RelayImpl {
    match mode {
        RELAY_PROXY_TIMEOUT => RelayImpl::ProxyTimeout,
        RELAY_PROXY_TIMED => RelayImpl::ProxyTimed,
        _ => RelayImpl::Tokio,
    }
}

async fn relay_leg<A, B>(a: A, b: B, impl_: RelayImpl)
where
    A: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use common::proxy_runtime::relay::copy as proxy_copy;
    match impl_ {
        RelayImpl::Tokio => {
            let (mut a, mut b) = (a, b);
            let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
        }
        RelayImpl::ProxyTimeout => {
            let mut a = proxy_copy::TimeoutStreamShared::new(a);
            let mut b = proxy_copy::TimeoutStreamShared::new(b);
            a.set_timeout(Some(common::STREAM_IO_TIMEOUT));
            b.set_timeout(Some(common::STREAM_IO_TIMEOUT));
            let mut a = Box::pin(a);
            let mut b = Box::pin(b);
            let _ = proxy_copy::copy_bidirectional(&mut a, &mut b).await;
        }
        RelayImpl::ProxyTimed => {
            let _ = proxy_copy::timed_copy_bidirectional(
                a,
                b,
                async_speed_limit::Limiter::new(f64::INFINITY),
            )
            .await;
        }
    }
}

struct DirectHandle {
    scope: TaskScope,
    hop: ImpairedHop,
    connector: Arc<RtpMuxConnector>,
    addr: SocketAddr,
    relay_mode: Arc<std::sync::atomic::AtomicU8>,
}

async fn start_direct(regime: &Regime, extra_owd: Duration, echo: SocketAddr) -> DirectHandle {
    let scope = TaskScope::new();
    let spawner = scope.session_spawner();
    let server = RtpMuxServer::bind(
        "127.0.0.1:0",
        RtpMuxServerConfig {
            obfuscation_key: Some(ObfuscationKey::from_bytes(OBFUSCATION_KEY)),
            ..Default::default()
        },
    )
    .await
    .expect("bind the direct rtp_mux server");
    let server_addr = server.listener().local_addr();
    let server_bulk = server.bulk_listener().local_addr();
    let relay_mode = Arc::new(std::sync::atomic::AtomicU8::new(IN_PROCESS_ECHO));
    let server_relay_mode = Arc::clone(&relay_mode);
    let handler_scope = scope.clone();
    scope.spawn(async move {
        let _ = server
            .serve(spawner, move |stream| {
                let mode = server_relay_mode.load(Ordering::Relaxed);
                handler_scope.spawn(async move {
                    if mode != IN_PROCESS_ECHO {
                        let Ok(tcp) = TcpStream::connect(echo).await else {
                            return;
                        };
                        relay_leg(stream, tcp, relay_impl_of(mode)).await;
                        return;
                    }
                    let mut stream = stream;
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if stream.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            })
            .await;
    });

    let hop = ImpairedHop::spawn(
        server_addr,
        server_bulk,
        &regime.c2s(extra_owd),
        &regime.s2c(extra_owd),
    );

    let bind: rtp_mux::BindSelector = Arc::new(|_addr: SocketAddr| localhost(0));
    let (connector, driver) = RtpMuxConnector::with_config(
        RtpMuxConnectorConfig::standard(bind)
            .with_obfuscation_key(Some(ObfuscationKey::from_bytes(OBFUSCATION_KEY))),
    );
    let connector = Arc::new(connector);
    scope.spawn(driver);
    DirectHandle {
        scope,
        addr: hop.client_addr,
        hop,
        connector,
        relay_mode,
    }
}

impl DirectHandle {
    fn shutdown(self) {
        self.hop.stop();
    }
}

struct ProtoServerHandle {
    child: tokio::process::Child,
    hop: ImpairedHop,
    addr: SocketAddr,
    connector: Arc<RtpMuxConnector>,
    scope: TaskScope,
    dir: PathBuf,
}

fn write_proto_config(
    dir: &Path,
    proxy_addr: SocketAddr,
    proxy_bulk: u16,
    probe_port: u16,
) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let config = format!(
        r#"[[proxy_server.rtp_mux_server]]
allow_loopback = true
rtp_mux = {{ listen_host = "{proxy_host}", header_key = "{HEADER_KEY}", ports = {{ interactive = {proxy_port}, bulk = {proxy_bulk} }} }}

# Process-readiness probe only; see `ProtoServerHandle`.
[[proxy_server.tcp_server]]
allow_loopback = true
tcp = {{ listen_addr = "127.0.0.1:{probe_port}", header_key = "{HEADER_KEY}" }}
"#,
        proxy_host = proxy_addr.ip(),
        proxy_port = proxy_addr.port(),
        proxy_bulk = proxy_bulk,
    );
    let path = dir.join("config.toml");
    std::fs::write(&path, config).unwrap();
    path
}

async fn start_proto_server(
    tag: &str,
    regime: &Regime,
    extra_owd: Duration,
    proto: &ProtoClient,
) -> ProtoServerHandle {
    let (proxy_port, proxy_bulk) = alloc_adjacent_udp_pair();
    let proxy_addr = localhost(proxy_port);
    let hop = ImpairedHop::spawn(
        proxy_addr,
        localhost(proxy_bulk),
        &regime.c2s(extra_owd),
        &regime.s2c(extra_owd),
    );
    let probe_port = alloc_tcp_port();
    let dir = unique_temp_dir(tag);
    let path = write_proto_config(&dir, proxy_addr, proxy_bulk, probe_port);

    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_proxy"))
        .arg(&path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the proxy binary");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if TcpStream::connect(localhost(probe_port)).await.is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the proxy binary never opened its readiness listener"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let scope = TaskScope::new();
    let bind: rtp_mux::BindSelector = Arc::new(|_addr: SocketAddr| localhost(0));
    let (connector, driver) = RtpMuxConnector::with_config(
        RtpMuxConnectorConfig::standard(bind)
            .with_obfuscation_key(Some(ObfuscationKey::from_bytes(*proto.header_crypto.key()))),
    );
    let connector = Arc::new(connector);
    scope.spawn(driver);
    ProtoServerHandle {
        child,
        addr: hop.client_addr,
        hop,
        connector,
        scope,
        dir,
    }
}

impl ProtoServerHandle {
    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
        self.hop.stop();
        self.scope.reap_ready();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    RoundTrip {
        window: Duration,
    },
    Cadence {
        window: Duration,
        interval: Duration,
    },
    CadenceSteady {
        window: Duration,
        interval: Duration,
    },
    Flows {
        flows: usize,
        window: Duration,
    },
    Ingress {
        window: Duration,
        ingress_at: Duration,
    },
    Bulk {
        warmup: Duration,
        window: Duration,
    },
}

impl Shape {
    fn name(self) -> String {
        match self {
            Shape::RoundTrip { .. } => "rr".into(),
            Shape::Cadence { .. } => "cadence".into(),
            Shape::CadenceSteady { .. } => "cadence_steady".into(),
            Shape::Flows { flows, .. } => format!("flows{flows}"),
            Shape::Ingress { .. } => "ingress1".into(),
            Shape::Bulk { .. } => "bulk".into(),
        }
    }
    fn is_bulk(self) -> bool {
        matches!(self, Shape::Bulk { .. })
    }
}

trait DynStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> DynStream for T {}

fn elapsed_ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

struct ProtoClient {
    header_crypto: tokio_chacha20::config::Config,
    upstream: RouteAddr,
}

fn proto_client(echo: SocketAddr) -> ProtoClient {
    ProtoClient {
        header_crypto: tokio_chacha20::config::ConfigBuilder(HEADER_KEY.to_string())
            .build()
            .expect("the config's own header key must build"),
        upstream: format!("tcp://{echo}")
            .parse()
            .expect("the echo destination parses as a route address"),
    }
}

async fn speak_proxy_protocol<S>(
    stream: &mut S,
    header_crypto: &tokio_chacha20::config::Config,
    upstream: &RouteAddr,
) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    write_flow_kind(stream, MuxFlowKind::Stream).await?;
    preamble::send_upgrade(stream, common::STREAM_IO_TIMEOUT, header_crypto)
        .await
        .map_err(io::Error::other)?;
    let header = StreamRequestHeader {
        upstream: Some(upstream.clone()),
    };
    timed_write_header_async(
        stream,
        &header,
        *header_crypto.key(),
        common::STREAM_IO_TIMEOUT,
    )
    .await
    .map_err(io::Error::other)
}

#[derive(Clone, Copy, Debug)]
struct Dial {
    connect_ms: f64,
    mux_dial_ms: Option<f64>,
    protocol_ms: Option<f64>,
    mux_session_reused: bool,
}

#[derive(Clone, Copy, Debug)]
struct IngressReading {
    first_ms: f64,
    index: usize,
    reused: Option<bool>,
    offset_ms: f64,
}

impl Default for IngressReading {
    fn default() -> Self {
        Self {
            first_ms: f64::NAN,
            index: 0,
            reused: None,
            offset_ms: 0.0,
        }
    }
}

#[derive(Clone)]
struct Target {
    kind: TargetKind,
    dials: Arc<std::sync::Mutex<Vec<Dial>>>,
}

#[derive(Clone)]
enum TargetKind {
    Access(SocketAddr),
    Direct {
        connector: Arc<RtpMuxConnector>,
        addr: SocketAddr,
    },
    Proto {
        connector: Arc<RtpMuxConnector>,
        addr: SocketAddr,
        header_crypto: tokio_chacha20::config::Config,
        upstream: RouteAddr,
    },
}

impl Target {
    fn new(kind: TargetKind) -> Self {
        Self {
            kind,
            dials: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn access(addr: SocketAddr) -> Self {
        Self::new(TargetKind::Access(addr))
    }

    fn direct(connector: Arc<RtpMuxConnector>, addr: SocketAddr) -> Self {
        Self::new(TargetKind::Direct { connector, addr })
    }

    fn proto(
        connector: Arc<RtpMuxConnector>,
        addr: SocketAddr,
        header_crypto: tokio_chacha20::config::Config,
        upstream: RouteAddr,
    ) -> Self {
        Self::new(TargetKind::Proto {
            connector,
            addr,
            header_crypto,
            upstream,
        })
    }

    fn take_dials(&self) -> Vec<Dial> {
        std::mem::take(&mut *self.dials.lock().unwrap())
    }

    async fn connect(&self) -> Box<dyn DynStream> {
        let started = Instant::now();
        let (stream, mut dial): (Box<dyn DynStream>, Dial) = match &self.kind {
            TargetKind::Access(addr) => (
                Box::new(
                    TcpStream::connect(addr)
                        .await
                        .expect("connect the access listener"),
                ),
                Dial {
                    connect_ms: 0.0,
                    mux_dial_ms: None,
                    protocol_ms: None,
                    mux_session_reused: false,
                },
            ),
            TargetKind::Direct { connector, addr } => {
                let reused = connector.probe_session(*addr).is_some();
                let paired = Instant::now();
                let stream = connector
                    .connect_stream_with_lane(*addr, LaneClass::Interactive)
                    .await
                    .expect("connect the direct rtp_mux stream");
                (
                    Box::new(stream),
                    Dial {
                        connect_ms: 0.0,
                        mux_dial_ms: Some(elapsed_ms(paired)),
                        protocol_ms: None,
                        mux_session_reused: reused,
                    },
                )
            }
            TargetKind::Proto {
                connector,
                addr,
                header_crypto,
                upstream,
            } => {
                let reused = connector.probe_session(*addr).is_some();
                let paired = Instant::now();
                let mut stream = connector
                    .connect_stream_with_lane_and_key(
                        *addr,
                        LaneClass::Interactive,
                        Some(ObfuscationKey::from_bytes(*header_crypto.key())),
                    )
                    .await
                    .expect("connect the direct_proto rtp_mux stream");
                let mux_dial_ms = elapsed_ms(paired);
                let spoke = Instant::now();
                speak_proxy_protocol(&mut stream, header_crypto, upstream)
                    .await
                    .expect("write the proxy protocol to the proxy_server");
                (
                    Box::new(stream),
                    Dial {
                        connect_ms: 0.0,
                        mux_dial_ms: Some(mux_dial_ms),
                        protocol_ms: Some(elapsed_ms(spoke)),
                        mux_session_reused: reused,
                    },
                )
            }
        };
        dial.connect_ms = elapsed_ms(started);
        self.dials.lock().unwrap().push(dial);
        stream
    }
}

fn payload_for(seq: u64) -> [u8; MESSAGE_BYTES] {
    let mut buf = [0u8; MESSAGE_BYTES];
    buf[..8].copy_from_slice(&seq.to_le_bytes());
    for (i, byte) in buf.iter_mut().enumerate().skip(8) {
        *byte = (i as u8) ^ (seq as u8);
    }
    buf
}

#[derive(Default)]
struct ArmOutcome {
    topology: &'static str,
    regime: &'static str,
    shape: String,
    owd_ms: u64,
    bulk: bool,
    base_rtt_ms: f64,
    latencies_ms: Vec<f64>,
    unanswered: u64,
    mismatches: u64,
    offered_bytes: u64,
    delivered_bytes: u64,
    wire_interactive_c2s_bytes: u64,
    wire_interactive_s2c_bytes: u64,
    wire_bulk_c2s_bytes: u64,
    netem_dropped: u64,
    netem_delayed: u64,
    netem_forwarded: u64,
    goodput_mib_s: Option<f64>,
    echo_elapsed_s: Option<f64>,
    dials: usize,
    connect_ms: Option<f64>,
    mux_dial_ms: Option<f64>,
    protocol_ms: Option<f64>,
    mux_session_reused: bool,
    first_ms: Option<f64>,
    cold_total_ms: Option<f64>,
    pool_key: Option<String>,
    pool_ready: Option<f64>,
    pool_wait_ms: Option<f64>,
    pool_settle_ms: Option<f64>,
    pool_replicate: Option<usize>,
    ingress: Option<IngressReading>,
}

impl ArmOutcome {
    fn label(&self) -> String {
        format!("{}/{}", self.topology, self.shape)
    }

    fn percentile(&self, q: f64) -> f64 {
        percentile(&self.latencies_ms, q)
    }

    fn over_ceiling(&self) -> usize {
        self.latencies_ms.iter().filter(|&&v| v > SLOW_MS).count()
    }

    fn wire_multiple(&self) -> f64 {
        if self.offered_bytes == 0 {
            f64::NAN
        } else {
            self.wire_interactive_c2s_bytes as f64 / self.offered_bytes as f64
        }
    }

    fn record_dials(&mut self, dials: &[Dial]) {
        self.dials += dials.len();
        let Some(dial) = dials.first() else {
            return;
        };
        self.connect_ms = Some(dial.connect_ms);
        self.mux_dial_ms = dial.mux_dial_ms;
        self.protocol_ms = dial.protocol_ms;
        self.mux_session_reused = dial.mux_session_reused;
        self.first_ms = self.latencies_ms.first().copied();
        self.cold_total_ms = self.first_ms.map(|first| dial.connect_ms + first);
    }

    fn assert_sane(&self) {
        if self.bulk {
            assert!(
                self.offered_bytes > 0,
                "INSTRUMENT: bulk arm {} offered zero bytes",
                self.label()
            );
        } else {
            assert!(
                !self.latencies_ms.is_empty(),
                "INSTRUMENT: arm {} measured zero samples",
                self.label()
            );
        }
        assert!(
            self.unanswered == 0,
            "INSTRUMENT: arm {} left {} request(s) unanswered",
            self.label(),
            self.unanswered
        );
        assert!(
            self.mismatches == 0,
            "INSTRUMENT: arm {} had {} echo mismatch(es); delivery integrity broken",
            self.label(),
            self.mismatches
        );
        assert!(
            self.delivered_bytes == self.offered_bytes,
            "INSTRUMENT: arm {} delivered {} of {} offered bytes",
            self.label(),
            self.delivered_bytes,
            self.offered_bytes
        );
        assert!(
            self.dials > 0,
            "INSTRUMENT: arm {} never dialed, so it measured no connection",
            self.label()
        );
    }

    fn assert_ingress_interleaved(&self) {
        let Some(ingress) = self.ingress else {
            return;
        };
        assert_eq!(
            self.dials,
            2,
            "INSTRUMENT: the mid-window-ingress arm {} dialed {} connection(s), not 2 (the \
             established flow plus the fresh ingress), so it did not measure the ingress it \
             claims",
            self.label(),
            self.dials
        );
        assert!(
            ingress.first_ms.is_finite(),
            "INSTRUMENT: the ingress of arm {} was issued {:.0} ms into the window but never \
             completed a round trip (first echo = {:?} ms)",
            self.label(),
            ingress.offset_ms,
            ingress.first_ms
        );
        assert!(
            ingress.index > 0 && ingress.index < self.latencies_ms.len(),
            "INSTRUMENT: the ingress of arm {} landed at established-sample index {} of {} — it \
             must be strictly inside the window, or there is no before/after to compare",
            self.label(),
            ingress.index,
            self.latencies_ms.len()
        );
    }
}

const SLOW_MS: f64 = 250.0;

struct SlowShape {
    count: usize,
    first: Option<usize>,
    last: Option<usize>,
    episodes: usize,
    max_run: usize,
}

fn slow_shape(latencies: &[f64]) -> SlowShape {
    let mut shape = SlowShape {
        count: 0,
        first: None,
        last: None,
        episodes: 0,
        max_run: 0,
    };
    let mut run = 0usize;
    for (index, value) in latencies.iter().enumerate() {
        if *value > SLOW_MS {
            shape.count += 1;
            shape.first.get_or_insert(index);
            shape.last = Some(index);
            run += 1;
            shape.max_run = shape.max_run.max(run);
        } else {
            if run > 0 {
                shape.episodes += 1;
            }
            run = 0;
        }
    }
    if run > 0 {
        shape.episodes += 1;
    }
    shape
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let mut v = sorted.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rank = (q * (v.len() as f64 - 1.0)).round() as usize;
    v[rank.min(v.len() - 1)]
}

async fn run_shape(
    topology: &'static str,
    regime: &Regime,
    target: &Target,
    shape: Shape,
    hop: &ImpairedHop,
    fault: Option<Fault>,
) -> ArmOutcome {
    let mut outcome = ArmOutcome {
        topology,
        regime: regime.name,
        shape: shape.name(),
        owd_ms: regime.owd.as_millis() as u64,
        bulk: shape.is_bulk(),
        ..ArmOutcome::default()
    };

    if fault == Some(Fault::ZeroSamples) {
        let mut latencies = Vec::new();
        latencies.clear();
        outcome.latencies_ms = latencies;
        return outcome;
    }

    if fault == Some(Fault::ZeroSamples) {
        return outcome;
    }

    let hop_before = hop.interactive.snapshot_c2s();
    let hop_before_s2c = hop.interactive.snapshot_s2c();
    let hop_before_bulk = hop.bulk.snapshot_c2s();
    let _ = target.take_dials();

    let latencies = match shape {
        Shape::RoundTrip { window } => {
            let (latencies, unanswered) = round_trip_arm(target, window, fault).await;
            outcome.unanswered = unanswered;
            latencies
        }
        Shape::Cadence { window, interval } => {
            let (latencies, unanswered) = cadence_arm(target, window, interval, false, None).await;
            outcome.unanswered = unanswered;
            latencies
        }
        Shape::CadenceSteady { window, interval } => {
            let (latencies, unanswered) = cadence_arm(target, window, interval, true, fault).await;
            outcome.unanswered = unanswered;
            latencies
        }
        Shape::Flows { flows, window } => {
            let (latencies, unanswered) = flows_arm(target, flows, window).await;
            outcome.unanswered = unanswered;
            latencies
        }
        Shape::Ingress { window, ingress_at } => {
            let (latencies, unanswered, ingress) =
                ingress_arm(target, window, ingress_at, fault).await;
            outcome.unanswered = unanswered;
            outcome.ingress = Some(ingress);
            latencies
        }
        Shape::Bulk { warmup, window } => {
            let (goodput_mib_s, sent, delivered) = bulk_arm(target, warmup, window).await;
            outcome.goodput_mib_s = Some(goodput_mib_s);
            outcome.echo_elapsed_s = Some(window.as_secs_f64());
            outcome.offered_bytes = sent;
            outcome.delivered_bytes = delivered;
            Vec::new()
        }
    };

    if !shape.is_bulk() {
        outcome.offered_bytes = latencies.len() as u64 * MESSAGE_BYTES as u64;
        outcome.delivered_bytes = outcome.offered_bytes;
    }
    outcome.latencies_ms = latencies;

    let c2s = hop.interactive.snapshot_c2s();
    let s2c = hop.interactive.snapshot_s2c();
    let bulk = hop.bulk.snapshot_c2s();
    outcome.wire_interactive_c2s_bytes = c2s
        .stats
        .forwarded_bytes
        .saturating_sub(hop_before.stats.forwarded_bytes);
    outcome.wire_interactive_s2c_bytes = s2c
        .stats
        .forwarded_bytes
        .saturating_sub(hop_before_s2c.stats.forwarded_bytes);
    outcome.wire_bulk_c2s_bytes = bulk
        .stats
        .forwarded_bytes
        .saturating_sub(hop_before_bulk.stats.forwarded_bytes);
    outcome.netem_dropped = c2s.stats.dropped.saturating_sub(hop_before.stats.dropped)
        + s2c
            .stats
            .dropped
            .saturating_sub(hop_before_s2c.stats.dropped);
    outcome.netem_delayed = c2s.stats.delayed.saturating_sub(hop_before.stats.delayed)
        + s2c
            .stats
            .delayed
            .saturating_sub(hop_before_s2c.stats.delayed);
    outcome.netem_forwarded = c2s
        .stats
        .forwarded
        .saturating_sub(hop_before.stats.forwarded)
        + s2c
            .stats
            .forwarded
            .saturating_sub(hop_before_s2c.stats.forwarded);
    outcome.base_rtt_ms = outcome
        .latencies_ms
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    if !outcome.base_rtt_ms.is_finite() {
        outcome.base_rtt_ms = 0.0;
    }
    let mut dials = target.take_dials();
    if fault == Some(Fault::Undialed) {
        dials.clear();
    }
    outcome.record_dials(&dials);
    outcome
}

async fn round_trip_arm(
    target: &Target,
    window: Duration,
    fault: Option<Fault>,
) -> (Vec<f64>, u64) {
    let mut stream = target.connect().await;
    let deadline = Instant::now() + window;
    let mut latencies = Vec::new();
    let mut unanswered = 0u64;
    let mut seq = 0u64;
    let mut buf = [0u8; MESSAGE_BYTES];
    while Instant::now() < deadline {
        let sent = payload_for(seq);
        let start = Instant::now();
        if fault == Some(Fault::Unanswered) && seq >= 3 {
            let _ = stream.write_all(&sent).await;
            unanswered += 1;
            break;
        }
        if stream.write_all(&sent).await.is_err() {
            break;
        }
        match tokio::time::timeout(Duration::from_secs(30), stream.read_exact(&mut buf)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => {
                unanswered += 1;
                break;
            }
        }
        latencies.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(
            &buf[..],
            &sent[..],
            "INSTRUMENT: request/response payload mismatch at seq {seq}"
        );
        seq += 1;
    }
    (latencies, unanswered)
}

async fn cadence_arm(
    target: &Target,
    window: Duration,
    interval: Duration,
    warm: bool,
    fault: Option<Fault>,
) -> (Vec<f64>, u64) {
    let mut stream = target.connect().await;
    if warm {
        let sent = payload_for(u64::MAX);
        let mut buf = [0u8; MESSAGE_BYTES];
        let answered = if fault == Some(Fault::WarmUnanswered) {
            false
        } else {
            stream.write_all(&sent).await.is_ok()
                && matches!(
                    tokio::time::timeout(Duration::from_secs(30), stream.read_exact(&mut buf))
                        .await,
                    Ok(Ok(_))
                )
        };
        if !answered {
            return (Vec::new(), 1);
        }
        assert_eq!(
            &buf[..],
            &sent[..],
            "INSTRUMENT: warm-up payload mismatch before the cadence window"
        );
    }
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Instant>(65536);
    let send_deadline = Instant::now() + window;
    let writer_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_finished_flag = Arc::clone(&writer_finished);
    let drain_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_drain = Arc::clone(&drain_done);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let mut seq = 0u64;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while Instant::now() < send_deadline {
            ticker.tick().await;
            let sent = payload_for(seq);
            let start = Instant::now();
            if writer.write_all(&sent).await.is_err() {
                break;
            }
            if tx.send(start).await.is_err() {
                break;
            }
            seq += 1;
        }
        writer_finished_flag.store(true, Ordering::Relaxed);
        while !writer_drain.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _ = writer.shutdown().await;
    });

    const SILENCE_GRACE: Duration = Duration::from_secs(2);
    let mut latencies = Vec::new();
    let mut buf = [0u8; MESSAGE_BYTES];
    let mut expected = 0u64;
    let read_deadline = Instant::now() + window + Duration::from_secs(10);
    loop {
        let read = if writer_finished.load(Ordering::Relaxed) {
            tokio::time::timeout(SILENCE_GRACE, reader.read_exact(&mut buf)).await
        } else {
            tokio::time::timeout_at(
                tokio::time::Instant::from_std(read_deadline),
                reader.read_exact(&mut buf),
            )
            .await
        };
        match read {
            Ok(Ok(_)) => {
                let start = match rx.recv().await {
                    Some(start) => start,
                    None => break,
                };
                let sent = payload_for(expected);
                assert_eq!(
                    &buf[..],
                    &sent[..],
                    "INSTRUMENT: cadence payload mismatch at seq {expected}"
                );
                latencies.push(start.elapsed().as_secs_f64() * 1000.0);
                expected += 1;
            }
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    drain_done.store(true, Ordering::Relaxed);
    let _ = tasks.join_next().await;
    let mut unanswered = 0u64;
    while rx.try_recv().is_ok() {
        unanswered += 1;
    }
    (latencies, unanswered)
}

async fn flows_arm(target: &Target, flows: usize, window: Duration) -> (Vec<f64>, u64) {
    let mut set = JoinSet::new();
    for _ in 0..flows {
        let target = target.clone();
        set.spawn(async move { round_trip_arm(&target, window, None).await });
    }
    let mut pooled = Vec::new();
    let mut unanswered = 0u64;
    while let Some(joined) = set.join_next().await {
        let (latencies, missing) = joined.expect("a flow panicked");
        pooled.extend(latencies);
        unanswered += missing;
    }
    (pooled, unanswered)
}

async fn ingress_arm(
    target: &Target,
    window: Duration,
    ingress_at: Duration,
    fault: Option<Fault>,
) -> (Vec<f64>, u64, IngressReading) {
    let mut stream = target.connect().await;
    let started = Instant::now();
    let deadline = started + window;
    let ingress_due = started + ingress_at;
    let mut ingress = IngressReading::default();
    let mut ingress_opened = false;
    let mut set: JoinSet<(bool, f64, Option<bool>)> = JoinSet::new();
    let mut latencies: Vec<f64> = Vec::new();
    let mut unanswered = 0u64;
    let mut seq = 0u64;
    let mut buf = [0u8; MESSAGE_BYTES];
    while Instant::now() < deadline {
        if !ingress_opened && Instant::now() >= ingress_due {
            ingress_opened = true;
            ingress.index = latencies.len();
            ingress.offset_ms = elapsed_ms(started);
            if fault == Some(Fault::IngressAtEdge) {
                ingress.index = 0;
            }
            if fault != Some(Fault::IngressMissing) {
                let ingress_target = target.clone();
                set.spawn(async move {
                    let mut s = ingress_target.connect().await;
                    let reused = {
                        let dials = ingress_target.dials.lock().unwrap();
                        dials
                            .last()
                            .and_then(|d| d.mux_dial_ms.map(|_| d.mux_session_reused))
                    };
                    let sent = payload_for(u64::MAX);
                    let mut b = [0u8; MESSAGE_BYTES];
                    let t = Instant::now();
                    let ok = fault != Some(Fault::IngressUnanswered)
                        && s.write_all(&sent).await.is_ok()
                        && matches!(
                            tokio::time::timeout(Duration::from_secs(30), s.read_exact(&mut b))
                                .await,
                            Ok(Ok(_))
                        );
                    assert!(
                        !ok || b[..] == sent[..],
                        "INSTRUMENT: the ingress's echo did not match what it wrote"
                    );
                    (ok, elapsed_ms(t), reused)
                });
            }
        }
        let sent = payload_for(seq);
        let start = Instant::now();
        if stream.write_all(&sent).await.is_err() {
            break;
        }
        match tokio::time::timeout(Duration::from_secs(30), stream.read_exact(&mut buf)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => {
                unanswered += 1;
                break;
            }
        }
        latencies.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(
            &buf[..],
            &sent[..],
            "INSTRUMENT: request/response payload mismatch at seq {seq}"
        );
        seq += 1;
    }
    if ingress_opened && fault != Some(Fault::IngressMissing) {
        match tokio::time::timeout(Duration::from_secs(30), set.join_next()).await {
            Ok(Some(Ok((ok, first_ms, reused)))) => {
                ingress.reused = reused;
                if ok {
                    ingress.first_ms = first_ms;
                } else if fault != Some(Fault::IngressUnanswered) {
                    unanswered += 1;
                }
            }
            Ok(Some(Err(join_error))) => panic!("the ingress task panicked: {join_error}"),
            Ok(None) => {}
            Err(_) => panic!("the ingress never completed within 30 s of the window closing"),
        }
    }
    (latencies, unanswered, ingress)
}

async fn bulk_arm(target: &Target, warmup: Duration, window: Duration) -> (f64, u64, u64) {
    let stream = target.connect().await;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let delivered = Arc::new(AtomicU64::new(0));
    let sent = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let reader_count = Arc::clone(&delivered);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    reader_count.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
        }
    });

    let writer_count = Arc::clone(&sent);
    let writer_stop = Arc::clone(&stop);
    let drain_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_drain = Arc::clone(&drain_done);
    let writer_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_finished_flag = Arc::clone(&writer_finished);
    tasks.spawn(async move {
        let chunk = vec![0x5au8; 64 * 1024];
        while !writer_stop.load(Ordering::Relaxed) {
            if writer.write_all(&chunk).await.is_err() {
                return;
            }
            writer_count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        writer_finished_flag.store(true, Ordering::Relaxed);
        while !writer_drain.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = writer.shutdown().await;
    });

    tokio::time::sleep(warmup).await;
    let before = delivered.load(Ordering::Relaxed);
    tokio::time::sleep(window).await;
    let after = delivered.load(Ordering::Relaxed);
    let goodput_mib_s = (after - before) as f64 / window.as_secs_f64() / (1024.0 * 1024.0);

    stop.store(true, Ordering::Relaxed);
    let settle = Instant::now() + Duration::from_secs(10);
    while !writer_finished.load(Ordering::Relaxed) && Instant::now() < settle {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let total_sent = sent.load(Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(30);
    while delivered.load(Ordering::Relaxed) < total_sent && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drain_done.store(true, Ordering::Relaxed);
    while let Some(joined) = tasks.join_next().await {
        joined.expect("a bulk task panicked");
    }
    let total_delivered = delivered.load(Ordering::Relaxed);
    (goodput_mib_s, total_sent, total_delivered)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    ZeroSamples,
    Unanswered,
    WarmUnanswered,
    Undialed,
    PoolUnwarmed,
    IngressMissing,
    IngressUnanswered,
    IngressAtEdge,
}

fn fault_from_env() -> Option<Fault> {
    match std::env::var("PROXY_PATH_PERF_FAULT").ok().as_deref() {
        Some("zero_samples") => Some(Fault::ZeroSamples),
        Some("unanswered") => Some(Fault::Unanswered),
        Some("warm_unanswered") => Some(Fault::WarmUnanswered),
        Some("undialed") => Some(Fault::Undialed),
        Some("pool_unwarmed") => Some(Fault::PoolUnwarmed),
        Some("ingress_missing") => Some(Fault::IngressMissing),
        Some("ingress_unanswered") => Some(Fault::IngressUnanswered),
        Some("ingress_at_edge") => Some(Fault::IngressAtEdge),
        _ => None,
    }
}

async fn spawn_tcp_front(
    connector: Arc<RtpMuxConnector>,
    upstream: SocketAddr,
    relay_impl: RelayImpl,
) -> (SocketAddr, TaskScope) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let scope = TaskScope::new();
    let accepted = scope.clone();
    scope.spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let connector = Arc::clone(&connector);
            accepted.spawn(async move {
                let Ok(stream) = connector
                    .connect_stream_with_lane(upstream, LaneClass::Interactive)
                    .await
                else {
                    return;
                };
                relay_leg(tcp, stream, relay_impl).await;
            });
        }
    });
    (addr, scope)
}

struct PairResult {
    proxy: ArmOutcome,
    direct: ArmOutcome,
    fronted: Option<ArmOutcome>,
    relayed: Option<ArmOutcome>,
    front_relayed: Option<ArmOutcome>,
    front_relay_tout: Option<ArmOutcome>,
    front_relay_timed: Option<ArmOutcome>,
    applied_correction: Duration,
    matched_base_proxy_ms: f64,
    matched_base_direct_ms: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Controls {
    front: bool,
    relay: bool,
    front_relay: bool,
    relay_stack: bool,
}

async fn run_pair(
    regime: &Regime,
    shape: Shape,
    calibration: Duration,
    echo: SocketAddr,
    fault: Option<Fault>,
    controls: Controls,
) -> PairResult {
    let chain = start_chain(
        &format!("pair-{}", regime.name),
        regime,
        Duration::ZERO,
        echo,
    )
    .await;
    let proxy = run_shape(
        "proxy_chain",
        regime,
        &Target::access(chain.access_addr),
        shape,
        &chain.hop,
        fault,
    )
    .await;
    chain.shutdown().await;

    let direct_handle = start_direct(regime, calibration, echo).await;
    let direct_target = Target::direct(Arc::clone(&direct_handle.connector), direct_handle.addr);
    let direct = run_shape(
        "direct_transport",
        regime,
        &direct_target,
        shape,
        &direct_handle.hop,
        fault,
    )
    .await;
    let fronted = if controls.front {
        let (front_addr, front_scope) = spawn_tcp_front(
            Arc::clone(&direct_handle.connector),
            direct_handle.addr,
            RelayImpl::Tokio,
        )
        .await;
        let outcome = run_shape(
            "direct_tcp_front",
            regime,
            &Target::access(front_addr),
            shape,
            &direct_handle.hop,
            fault,
        )
        .await;
        front_scope.reap_ready();
        Some(outcome)
    } else {
        None
    };
    let relayed = if controls.relay {
        direct_handle
            .relay_mode
            .store(RELAY_TOKIO, Ordering::Relaxed);
        Some(
            run_shape(
                "direct_relay",
                regime,
                &direct_target,
                shape,
                &direct_handle.hop,
                fault,
            )
            .await,
        )
    } else {
        None
    };
    let front_relayed = if controls.front_relay {
        direct_handle
            .relay_mode
            .store(RELAY_TOKIO, Ordering::Relaxed);
        let (front_addr, front_scope) = spawn_tcp_front(
            Arc::clone(&direct_handle.connector),
            direct_handle.addr,
            RelayImpl::Tokio,
        )
        .await;
        let outcome = run_shape(
            "direct_front_relay",
            regime,
            &Target::access(front_addr),
            shape,
            &direct_handle.hop,
            fault,
        )
        .await;
        front_scope.reap_ready();
        Some(outcome)
    } else {
        None
    };
    let front_relay_tout = if controls.relay_stack {
        Some(
            run_relay_stack_arm(
                &direct_handle,
                regime,
                shape,
                fault,
                RelayImpl::ProxyTimeout,
                RELAY_PROXY_TIMEOUT,
            )
            .await,
        )
    } else {
        None
    };
    let front_relay_timed = if controls.relay_stack {
        Some(
            run_relay_stack_arm(
                &direct_handle,
                regime,
                shape,
                fault,
                RelayImpl::ProxyTimed,
                RELAY_PROXY_TIMED,
            )
            .await,
        )
    } else {
        None
    };
    direct_handle.scope.reap_ready();
    direct_handle.shutdown();

    PairResult {
        proxy,
        direct,
        fronted,
        relayed,
        front_relayed,
        front_relay_tout,
        front_relay_timed,
        applied_correction: calibration,
        matched_base_proxy_ms: 0.0,
        matched_base_direct_ms: 0.0,
    }
}

async fn run_relay_stack_arm(
    direct_handle: &DirectHandle,
    regime: &Regime,
    shape: Shape,
    fault: Option<Fault>,
    relay_impl: RelayImpl,
    mode: u8,
) -> ArmOutcome {
    let topology = match relay_impl {
        RelayImpl::ProxyTimeout => "direct_front_relay_tout",
        RelayImpl::ProxyTimed => "direct_front_relay_timed",
        RelayImpl::Tokio => "direct_front_relay",
    };
    direct_handle.relay_mode.store(mode, Ordering::Relaxed);
    let (front_addr, front_scope) = spawn_tcp_front(
        Arc::clone(&direct_handle.connector),
        direct_handle.addr,
        relay_impl,
    )
    .await;
    let outcome = run_shape(
        topology,
        regime,
        &Target::access(front_addr),
        shape,
        &direct_handle.hop,
        fault,
    )
    .await;
    front_scope.reap_ready();
    outcome
}

async fn run_proto_arm(
    regime: &Regime,
    shape: Shape,
    calibration: Duration,
    echo: SocketAddr,
    fault: Option<Fault>,
) -> ArmOutcome {
    let proto = proto_client(echo);
    let server = start_proto_server(
        &format!("proto-{}", regime.name),
        regime,
        calibration,
        &proto,
    )
    .await;
    let target = Target::proto(
        Arc::clone(&server.connector),
        server.addr,
        proto.header_crypto.clone(),
        proto.upstream.clone(),
    );
    let outcome = run_shape("direct_proto", regime, &target, shape, &server.hop, fault).await;
    server.shutdown().await;
    outcome
}

async fn http_get(addr: SocketAddr, path: &str) -> io::Result<String> {
    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "monitor connect timed out"))??;
    let request = format!("GET {path} HTTP/1.1\r\nHost: monitor\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "monitor read timed out"))??;
    Ok(response)
}

fn pool_ready_from_metrics(exposition: &str, key: &str) -> Option<f64> {
    let needle = format!("{POOL_READY_METRIC}{{");
    exposition.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix(&needle)?;
        let (labels, value) = rest.split_once('}')?;
        if !labels.contains(&format!("key=\"{key}\"")) {
            return None;
        }
        value.trim().parse::<f64>().ok()
    })
}

async fn wait_pool_ready(
    monitor: SocketAddr,
    key: &str,
    min: f64,
    deadline: Duration,
) -> (f64, f64) {
    let started = Instant::now();
    let give_up_at = started + deadline;
    let mut last_exposition = String::new();
    let mut last_error: Option<String>;
    loop {
        match http_get(monitor, "/metrics").await {
            Ok(exposition) => {
                last_exposition = exposition;
                last_error = None;
                if let Some(ready) = pool_ready_from_metrics(&last_exposition, key)
                    && ready >= min
                {
                    return (ready, elapsed_ms(started));
                }
            }
            Err(error) => last_error = Some(error.to_string()),
        }
        assert!(
            Instant::now() < give_up_at,
            "INSTRUMENT: the stream pool never banked {min} ready connection(s) for key {key} \
             within {} s, so this arm cannot tell a warm pool from a cold one and must not claim \
             to have measured one (last error: {:?}; pool samples seen: {:?})",
            deadline.as_secs(),
            last_error,
            last_exposition
                .lines()
                .filter(|line| line.contains(POOL_READY_METRIC))
                .collect::<Vec<_>>(),
        );
        tokio::time::sleep(POOL_READY_POLL).await;
    }
}

struct PoolReplication {
    control: ArmOutcome,
    ready: ArmOutcome,
    settled: ArmOutcome,
}

#[derive(Default)]
struct PoolArmSet {
    control: Vec<ArmOutcome>,
    ready: Vec<ArmOutcome>,
    settled: Vec<ArmOutcome>,
}

impl PoolArmSet {
    fn all(&self) -> impl Iterator<Item = &ArmOutcome> {
        self.control.iter().chain(&self.ready).chain(&self.settled)
    }

    fn is_empty(&self) -> bool {
        self.settled.is_empty()
    }
}

async fn run_pool_replication(
    regime: &Regime,
    shape: Shape,
    echo: SocketAddr,
    replicate: usize,
    fault: Option<Fault>,
) -> PoolReplication {
    let cold_chain = start_chain(
        &format!("poolctl-{}", regime.name),
        regime,
        Duration::ZERO,
        echo,
    )
    .await;
    let mut control = run_shape(
        "proxy_chain_nopool",
        regime,
        &Target::access(cold_chain.access_addr),
        shape,
        &cold_chain.hop,
        None,
    )
    .await;
    control.pool_replicate = Some(replicate);
    cold_chain.shutdown().await;

    let ready = run_pooled_chain_arm(regime, shape, echo, replicate, fault, Duration::ZERO).await;
    let settled = run_pooled_chain_arm(regime, shape, echo, replicate, fault, POOL_SETTLE).await;
    PoolReplication {
        control,
        ready,
        settled,
    }
}

async fn run_pooled_chain_arm(
    regime: &Regime,
    shape: Shape,
    echo: SocketAddr,
    replicate: usize,
    fault: Option<Fault>,
    settle: Duration,
) -> ArmOutcome {
    let tag = format!("pool-{}", regime.name);
    let (chain, monitor) = if fault == Some(Fault::PoolUnwarmed) {
        let (chain, monitor) = start_chain_inner(
            &tag,
            regime,
            Duration::ZERO,
            echo,
            false,
            Some(alloc_tcp_port()),
        )
        .await;
        (chain, monitor.expect("the injection attaches a monitor"))
    } else {
        start_pooled_chain(&tag, regime, Duration::ZERO, echo).await
    };

    let key = format!("rtpmux://{}", chain.hop.client_addr);
    let ready_deadline = if fault.is_some() {
        POOL_READY_DEADLINE_FAULT
    } else {
        POOL_READY_DEADLINE
    };
    let (pool_ready, pool_wait_ms) =
        wait_pool_ready(monitor, &key, POOL_READY_MIN, ready_deadline).await;
    if !settle.is_zero() {
        tokio::time::sleep(settle).await;
    }

    let target = Target::access(chain.access_addr);
    let topology = if settle.is_zero() {
        "proxy_chain_pool_ready"
    } else {
        "proxy_chain_pool"
    };
    let mut pooled = run_shape(topology, regime, &target, shape, &chain.hop, None).await;
    pooled.pool_key = Some(key);
    pooled.pool_ready = Some(pool_ready);
    pooled.pool_wait_ms = Some(pool_wait_ms);
    pooled.pool_settle_ms = Some(settle.as_secs_f64() * 1000.0);
    pooled.pool_replicate = Some(replicate);
    chain.shutdown().await;
    pooled
}

fn assert_proto_rtt_matched(regime: &Regime, arm: &ArmOutcome, calibrated_direct_ms: f64) {
    let delta = (arm.base_rtt_ms - calibrated_direct_ms).abs();
    assert!(
        Duration::from_secs_f64(delta / 1000.0) <= RTT_MATCH_TOL,
        "INSTRUMENT: direct_proto / {} compared at mismatched base RTT: arm {:.1} ms vs the \
         regime's calibrated direct base {:.1} ms (delta {:.1} ms > tolerance {} ms)",
        regime.name,
        arm.base_rtt_ms,
        calibrated_direct_ms,
        delta,
        RTT_MATCH_TOL.as_millis(),
    );
}

async fn calibrate(regime: &Regime, echo: SocketAddr) -> (Duration, PairResult) {
    let shape = Shape::RoundTrip {
        window: Duration::from_secs(4),
    };
    let first = run_pair(
        regime,
        shape,
        Duration::ZERO,
        echo,
        None,
        Controls::default(),
    )
    .await;
    let correction_ms =
        ((first.proxy.base_rtt_ms - first.direct.base_rtt_ms) / 2.0).clamp(-150.0, 150.0);
    let correction = if correction_ms.abs() < 1.0 {
        Duration::ZERO
    } else {
        Duration::from_millis(correction_ms.round() as u64)
    };
    if correction.is_zero() {
        (correction, first)
    } else {
        let second = run_pair(regime, shape, correction, echo, None, Controls::default()).await;
        (correction, second)
    }
}

fn out_path() -> PathBuf {
    if let Ok(path) = std::env::var("PROXY_PATH_PERF_OUT") {
        return PathBuf::from(path);
    }
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target"));
    base.join("proxy_path_perf").join("report.json")
}

fn arm_json(arm: &ArmOutcome) -> serde_json::Value {
    let slow = slow_shape(&arm.latencies_ms);
    json!({
        "topology": arm.topology,
        "regime": arm.regime,
        "shape": arm.shape,
        "owd_ms": arm.owd_ms,
        "samples": arm.latencies_ms.len(),
        "unanswered": arm.unanswered,
        "mismatches": arm.mismatches,
        "base_rtt_ms": arm.base_rtt_ms,
        "p50_ms": arm.percentile(0.50),
        "p90_ms": arm.percentile(0.90),
        "p99_ms": arm.percentile(0.99),
        "p999_ms": arm.percentile(0.999),
        "max_ms": arm.percentile(1.0),
        "over_250ms": arm.over_ceiling(),
        "slow_first_index": slow.first,
        "slow_last_index": slow.last,
        "slow_episodes": slow.episodes,
        "slow_max_run": slow.max_run,
        "p75_ms": arm.percentile(0.75),
        "p95_ms": arm.percentile(0.95),
        "offered_bytes": arm.offered_bytes,
        "delivered_bytes": arm.delivered_bytes,
        "wire_segment": "rtpmux lanes, client->server",
        "wire_dominant_segment": if arm.wire_interactive_c2s_bytes
            >= arm.wire_bulk_c2s_bytes
        {
            "interactive"
        } else {
            "bulk"
        },
        "wire_interactive_c2s_bytes": arm.wire_interactive_c2s_bytes,
        "wire_interactive_s2c_bytes": arm.wire_interactive_s2c_bytes,
        "wire_bulk_lane_c2s_bytes": arm.wire_bulk_c2s_bytes,
        "wire_multiple_interactive": arm.wire_multiple(),
        "wire_multiple_dominant_lane": if arm.offered_bytes == 0 {
            f64::NAN
        } else {
            arm.wire_interactive_c2s_bytes.max(arm.wire_bulk_c2s_bytes) as f64
                / arm.offered_bytes as f64
        },
        "netem_interactive_forwarded_events": arm.netem_forwarded,
        "netem_interactive_dropped_events": arm.netem_dropped,
        "netem_interactive_delayed_events": arm.netem_delayed,
        "goodput_mib_s": arm.goodput_mib_s,
        "echo_elapsed_s": arm.echo_elapsed_s,
        "dials": arm.dials,
        "connect_ms": arm.connect_ms,
        "mux_dial_ms": arm.mux_dial_ms,
        "protocol_ms": arm.protocol_ms,
        "mux_session_reused": arm.mux_session_reused,
        "first_ms": arm.first_ms,
        "cold_total_ms": arm.cold_total_ms,
        "pool_key": arm.pool_key,
        "pool_ready_connections": arm.pool_ready,
        "pool_ready_wait_ms": arm.pool_wait_ms,
        "pool_settle_ms": arm.pool_settle_ms,
        "pool_replicate": arm.pool_replicate,
        "ingress_offset_ms": arm.ingress.map(|i| i.offset_ms),
        "ingress_index": arm.ingress.map(|i| i.index),
        "ingress_first_ms": arm.ingress.map(|i| i.first_ms),
        "ingress_reused": arm.ingress.and_then(|i| i.reused),
    })
}

fn record_json(
    results: &[PairResult],
    proto_arms: &[ArmOutcome],
    pool: &PoolArmSet,
) -> serde_json::Value {
    let arms: Vec<serde_json::Value> = results
        .iter()
        .flat_map(|pair| {
            [
                Some(&pair.proxy),
                Some(&pair.direct),
                pair.fronted.as_ref(),
                pair.relayed.as_ref(),
                pair.front_relayed.as_ref(),
                pair.front_relay_tout.as_ref(),
                pair.front_relay_timed.as_ref(),
            ]
            .into_iter()
            .flatten()
        })
        .chain(proto_arms.iter())
        .map(arm_json)
        .collect();

    let deltas: Vec<serde_json::Value> = results
        .iter()
        .map(|pair| {
            json!({
                "regime": pair.proxy.regime,
                "shape": pair.proxy.shape,
                "applied_direct_owd_correction_ms": pair.applied_correction.as_millis() as u64,
                "regime_matched_base_proxy_ms": pair.matched_base_proxy_ms,
                "regime_matched_base_direct_ms": pair.matched_base_direct_ms,
                "regime_matched_base_delta_ms": pair.matched_base_proxy_ms
                    - pair.matched_base_direct_ms,
                "proxy_base_rtt_ms": pair.proxy.base_rtt_ms,
                "direct_base_rtt_ms": pair.direct.base_rtt_ms,
                "matched_rtt_delta_ms": pair.matched_base_proxy_ms
                    - pair.matched_base_direct_ms,
                "proxy_minus_direct_p50_ms": pair.proxy.percentile(0.50) - pair.direct.percentile(0.50),
                "proxy_minus_direct_p99_ms": pair.proxy.percentile(0.99) - pair.direct.percentile(0.99),
                "proxy_minus_direct_p999_ms": pair.proxy.percentile(0.999) - pair.direct.percentile(0.999),
                "proxy_minus_direct_max_ms": pair.proxy.percentile(1.0) - pair.direct.percentile(1.0),
                "proxy_over_250ms": pair.proxy.over_ceiling(),
                "direct_over_250ms": pair.direct.over_ceiling(),
                "fronted_p99_ms": pair.fronted.as_ref().map(|f| f.percentile(0.99)),
                "fronted_over_250ms": pair.fronted.as_ref().map(|f| f.over_ceiling()),
                "proxy_minus_fronted_p99_ms": pair
                    .fronted
                    .as_ref()
                    .map(|f| pair.proxy.percentile(0.99) - f.percentile(0.99)),
                "relayed_p99_ms": pair.relayed.as_ref().map(|r| r.percentile(0.99)),
                "relayed_over_250ms": pair.relayed.as_ref().map(|r| r.over_ceiling()),
                "relayed_minus_direct_p99_ms": pair
                    .relayed
                    .as_ref()
                    .map(|r| r.percentile(0.99) - pair.direct.percentile(0.99)),
                "proxy_minus_relayed_p99_ms": pair
                    .relayed
                    .as_ref()
                    .map(|r| pair.proxy.percentile(0.99) - r.percentile(0.99)),
                "front_relayed_p99_ms": pair.front_relayed.as_ref().map(|f| f.percentile(0.99)),
                "front_relayed_over_250ms": pair.front_relayed.as_ref().map(|f| f.over_ceiling()),
                "front_relayed_minus_direct_p99_ms": pair
                    .front_relayed
                    .as_ref()
                    .map(|f| f.percentile(0.99) - pair.direct.percentile(0.99)),
                "front_relay_timed_over_250ms": pair
                    .front_relay_timed
                    .as_ref()
                    .map(|f| f.over_ceiling()),
                "front_relay_tout_p99_ms": pair
                    .front_relay_tout
                    .as_ref()
                    .map(|f| f.percentile(0.99)),
                "front_relay_tout_over_250ms": pair
                    .front_relay_tout
                    .as_ref()
                    .map(|f| f.over_ceiling()),
                "front_relay_timed_p99_ms": pair
                    .front_relay_timed
                    .as_ref()
                    .map(|f| f.percentile(0.99)),
                "proxy_minus_front_relay_tout_p99_ms": pair
                    .front_relay_tout
                    .as_ref()
                    .map(|f| pair.proxy.percentile(0.99) - f.percentile(0.99)),
                "proxy_minus_front_relay_timed_p99_ms": pair
                    .front_relay_timed
                    .as_ref()
                    .map(|f| pair.proxy.percentile(0.99) - f.percentile(0.99)),
            })
        })
        .collect();

    json!({
        "scenario": "proxy_path_perf",
        "kind": "diagnosis",
        "bounds_authority": "crates/rtp_mux/GATE.md §Performance (not restated here)",
        "binary": env!("CARGO_BIN_EXE_proxy"),
        "emulated_bulk_shaped_rate_bps": BULK_CAPACITY_BPS,
        "effective_capacity_note": "the direct arm's own measured bulk goodput is the effective \
            capacity; no fraction is computed against the shaped rate because neither arm \
            reaches it",
        "rtt_match_tolerance_ms": RTT_MATCH_TOL.as_millis() as u64,
        "cold_connection_note": "connect_ms + first_ms is the same clock on every topology: \
            the client's first act of connecting (a TCP accept for the chain, the rtp_mux lane \
            pairing for the direct arms, the pairing plus the proxy protocol for direct_proto) \
            to its first echo. mux_dial_ms and protocol_ms are the parts of connect_ms the arm's \
            own topology performs; the chain's parts run inside the binary, after its window \
            opened, and so appear in its first sample instead.",
        "pool_note": "proxy_chain_pool is the chain arm with exactly one dimension varied: the \
            hop is pre-paired by a configured [stream.pool], and the arm waits for the pool's \
            exported ready-connection gauge to report at least one established-and-unpulled \
            entry for the hop key and then settles for 3 s before its measured window opens. \
            proxy_chain_pool_ready is the same arm with the settle removed (one dimension), and \
            proxy_chain_nopool is the unpooled control run immediately before both on its own \
            fresh process, so all three are on one clock; pool_pairs reports all three arms' \
            numbers per replication.",
        "arms": arms,
        "proto_arms": proto_arms.iter().map(arm_json).collect::<Vec<_>>(),
        "pool_arms": pool.settled.iter().map(arm_json).collect::<Vec<_>>(),
        "pool_ready_arms": pool.ready.iter().map(arm_json).collect::<Vec<_>>(),
        "pool_control_arms": pool.control.iter().map(arm_json).collect::<Vec<_>>(),
        "deltas": deltas,
        "pool_pairs": pool_pairs(pool),
    })
}

fn pool_pairs(pool: &PoolArmSet) -> Vec<serde_json::Value> {
    let pair = |a: &ArmOutcome, b: &ArmOutcome| -> serde_json::Value {
        json!({
            "control": {
                "first_ms": a.first_ms,
                "cold_total_ms": a.cold_total_ms,
            },
            "pool": {
                "pool_ready_connections": b.pool_ready,
                "pool_ready_wait_ms": b.pool_wait_ms,
                "pool_settle_ms": b.pool_settle_ms,
                "first_ms": b.first_ms,
                "cold_total_ms": b.cold_total_ms,
            },
            "cold_total_ms_saved": a.cold_total_ms.zip(b.cold_total_ms).map(|(c, p)| c - p),
            "cold_total_ms_ratio": a.cold_total_ms.zip(b.cold_total_ms).map(|(c, p)| p / c),
        })
    };
    pool.settled
        .iter()
        .zip(&pool.ready)
        .zip(&pool.control)
        .map(|((settled, ready), control)| {
            json!({
                "regime": settled.regime,
                "shape": settled.shape,
                "replicate": settled.pool_replicate,
                "pool_key": settled.pool_key,
                "at_readiness_only": pair(control, ready),
                "after_settle": pair(control, settled),
                "settle_saved_ms": settled
                    .pool_settle_ms
                    .map(|_| {
                        ready
                            .cold_total_ms
                            .zip(settled.cold_total_ms)
                            .map(|(r, s)| r - s)
                            .unwrap_or_default()
                    }),
            })
        })
        .collect()
}

fn print_arm(arm: &ArmOutcome) {
    let dominant = arm.wire_interactive_c2s_bytes.max(arm.wire_bulk_c2s_bytes);
    let multiple = if arm.offered_bytes == 0 {
        f64::NAN
    } else {
        dominant as f64 / arm.offered_bytes as f64
    };
    println!(
        "{:<16} {:<10} {:<8} {:>7.1} {:>7.1} {:>8.1} {:>8.1} {:>8.1} {:>9} {:>8} {:>7} {:>6.2} {:>6}",
        arm.topology,
        arm.regime,
        arm.shape,
        arm.base_rtt_ms,
        arm.percentile(0.50),
        arm.percentile(0.99),
        arm.percentile(0.999),
        arm.percentile(1.0),
        arm.over_ceiling(),
        arm.latencies_ms.len(),
        arm.unanswered,
        multiple,
        arm.netem_dropped,
    );
    let slow = slow_shape(&arm.latencies_ms);
    if slow.count > 0 {
        println!(
            "  slow {}: n={} first_idx={} last_idx={} episodes={} max_run={} \
             (250 ms ceiling, emission order)",
            arm.label(),
            slow.count,
            slow.first.unwrap_or(0),
            slow.last.unwrap_or(0),
            slow.episodes,
            slow.max_run,
        );
    }
}

fn print_cold_table(results: &[PairResult], proto_arms: &[ArmOutcome], pool: &PoolArmSet) {
    println!("\n=== cold connection: connect() + first echo, request/response shape (ms) ===");
    println!(
        "{:<10} {:<17} {:>9} {:>10} {:>9} {:>8} {:>11} {:>7} {:>9}",
        "regime",
        "topology",
        "connect",
        "mux_dial",
        "protocol",
        "first",
        "cold_total",
        "reused",
        "dials"
    );
    let cell = |arm: &ArmOutcome| {
        let ms = |v: Option<f64>| match v {
            Some(v) => format!("{v:.1}"),
            None => "-".to_string(),
        };
        println!(
            "{:<10} {:<17} {:>9} {:>10} {:>9} {:>8} {:>11} {:>7} {:>9}",
            arm.regime,
            arm.topology,
            ms(arm.connect_ms),
            ms(arm.mux_dial_ms),
            ms(arm.protocol_ms),
            ms(arm.first_ms),
            ms(arm.cold_total_ms),
            if arm.mux_session_reused {
                "reused"
            } else {
                "no"
            },
            arm.dials,
        );
    };
    for pair in results {
        if pair.proxy.shape != "rr" {
            continue;
        }
        cell(&pair.proxy);
        cell(&pair.direct);
    }
    for arm in proto_arms {
        if arm.shape != "rr" {
            continue;
        }
        cell(arm);
    }
    for arm in pool.all() {
        if arm.shape != "rr" {
            continue;
        }
        cell(arm);
    }
}

fn print_pool_table(pool: &PoolArmSet) {
    if pool.is_empty() {
        return;
    }
    println!("\n=== stream.pool mitigation: cold connection, rr shape, one clock (ms) ===");
    println!(
        "{:<10} {:>4} {:>9} {:>10} {:>11} {:>12} {:>13} {:>10} {:>8}",
        "regime",
        "rep",
        "pool_wait",
        "pool_ready",
        "ctl_total",
        "ready_total",
        "settled_total",
        "saved",
        "ratio"
    );
    let ms = |v: Option<f64>| match v {
        Some(v) => format!("{v:.1}"),
        None => "-".to_string(),
    };
    for ((settled, ready), control) in pool.settled.iter().zip(&pool.ready).zip(&pool.control) {
        let saved = control
            .cold_total_ms
            .zip(settled.cold_total_ms)
            .map(|(c, p)| c - p);
        let ratio = control
            .cold_total_ms
            .zip(settled.cold_total_ms)
            .map(|(c, p)| p / c);
        println!(
            "{:<10} {:>4} {:>9} {:>10} {:>11} {:>12} {:>13} {:>10} {:>8}",
            settled.regime,
            settled
                .pool_replicate
                .map_or("-".to_string(), |r| r.to_string()),
            ms(settled.pool_wait_ms),
            ms(settled.pool_ready),
            ms(control.cold_total_ms),
            ms(ready.cold_total_ms),
            ms(settled.cold_total_ms),
            ms(saved),
            ratio.map_or("-".to_string(), |r| format!("{r:.3}")),
        );
    }
    let mut regimes: Vec<&str> = Vec::new();
    for arm in &pool.settled {
        if !regimes.contains(&arm.regime) {
            regimes.push(arm.regime);
        }
    }
    for regime in regimes {
        let mut controls: Vec<f64> = Vec::new();
        let mut readies: Vec<f64> = Vec::new();
        let mut settleds: Vec<f64> = Vec::new();
        let mut ratios: Vec<f64> = Vec::new();
        let mut waits: Vec<f64> = Vec::new();
        for ((settled, ready), control) in pool.settled.iter().zip(&pool.ready).zip(&pool.control) {
            if settled.regime != regime {
                continue;
            }
            if let Some(wait) = settled.pool_wait_ms {
                waits.push(wait);
            }
            if let Some(v) = control.cold_total_ms {
                controls.push(v);
            }
            if let Some(v) = ready.cold_total_ms {
                readies.push(v);
            }
            if let Some(v) = settled.cold_total_ms {
                settleds.push(v);
            }
            if let Some((c, p)) = control.cold_total_ms.zip(settled.cold_total_ms) {
                ratios.push(p / c);
            }
        }
        println!(
            "{:<10} {:>4} {:>9} {:>10} {:>11} {:>12} {:>13} {:>10} {:>8}",
            regime,
            "med",
            ms(Some(percentile(&waits, 0.5))),
            "-",
            ms(Some(percentile(&controls, 0.5))),
            ms(Some(percentile(&readies, 0.5))),
            ms(Some(percentile(&settleds, 0.5))),
            ms(Some(
                percentile(&controls, 0.5) - percentile(&settleds, 0.5)
            )),
            format!("{:.3}", percentile(&ratios, 0.5)),
        );
    }
}

fn print_table(results: &[PairResult], proto_arms: &[ArmOutcome], pool: &PoolArmSet) {
    println!("\n=== proxy-path diagnosis: per-arm measurements ===");
    println!(
        "{:<16} {:<10} {:<8} {:>7} {:>7} {:>8} {:>8} {:>8} {:>9} {:>8} {:>7} {:>6} {:>6}",
        "topology",
        "regime",
        "shape",
        "base",
        "p50",
        "p99",
        "p99.9",
        "max",
        ">250ms",
        "n",
        "unans",
        "wire",
        "drop_ev"
    );
    for pair in results {
        for arm in [
            Some(&pair.proxy),
            Some(&pair.direct),
            pair.fronted.as_ref(),
            pair.relayed.as_ref(),
            pair.front_relayed.as_ref(),
            pair.front_relay_tout.as_ref(),
            pair.front_relay_timed.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            print_arm(arm);
        }
        if let Some(goodput) = pair.proxy.goodput_mib_s {
            let direct = pair.direct.goodput_mib_s.unwrap_or(f64::NAN);
            println!(
                "  bulk: proxy {:.3} MiB/s vs direct {:.3} MiB/s (effective capacity = direct; \
                 shaped rate {:.3} MiB/s, reached by neither) => proxy = {:.3}x direct",
                goodput,
                direct,
                BULK_CAPACITY_BPS as f64 / 8.0 / (1024.0 * 1024.0),
                goodput / direct,
            );
        }
    }
    for arm in proto_arms {
        print_arm(arm);
    }
    for arm in pool.all() {
        print_arm(arm);
    }
    println!("\n=== matched-RTT delta: proxy - direct (ms) ===");
    println!(
        "{:<10} {:<8} {:>9} {:>9} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "regime",
        "shape",
        "cal_P",
        "cal_D",
        "corr",
        "d_p50",
        "d_p99",
        "d_p99.9",
        "p99vfront",
        "p99vrelay",
        "p99vfr"
    );
    for pair in results {
        let fronted = match &pair.fronted {
            Some(fronted) => {
                format!(
                    "{:>9.1}",
                    pair.proxy.percentile(0.99) - fronted.percentile(0.99)
                )
            }
            None => "        -".to_string(),
        };
        let relayed = match &pair.relayed {
            Some(relayed) => {
                format!(
                    "{:>9.1}",
                    pair.proxy.percentile(0.99) - relayed.percentile(0.99)
                )
            }
            None => "        -".to_string(),
        };
        let front_relayed = match &pair.front_relayed {
            Some(front_relayed) => {
                format!(
                    "{:>9.1}",
                    pair.proxy.percentile(0.99) - front_relayed.percentile(0.99)
                )
            }
            None => "        -".to_string(),
        };
        println!(
            "{:<10} {:<8} {:>9.1} {:>9.1} {:>8} {:>9.1} {:>9.1} {:>9.1} {:>9} {:>9} {:>9}",
            pair.proxy.regime,
            pair.proxy.shape,
            pair.matched_base_proxy_ms,
            pair.matched_base_direct_ms,
            pair.applied_correction.as_millis(),
            pair.proxy.percentile(0.50) - pair.direct.percentile(0.50),
            pair.proxy.percentile(0.99) - pair.direct.percentile(0.99),
            pair.proxy.percentile(0.999) - pair.direct.percentile(0.999),
            fronted,
            relayed,
            front_relayed,
        );
    }
    print_relay_stack(results);
    println!();
}

fn print_ingress_table(results: &[PairResult]) {
    let mut printed_header = false;
    for pair in results {
        if pair.proxy.shape != "ingress1" {
            continue;
        }
        if !printed_header {
            println!("\n=== mid-window fresh ingress: established flow before vs after (ms) ===");
            println!(
                "{:<16} {:<10} {:<10} {:>7} {:>7} {:>7} {:>8} {:>6} {:>8} {:>9} {:>7}",
                "topology",
                "regime",
                "phase",
                "p50",
                "p90",
                "p99",
                "max",
                "n",
                "ing_off",
                "ing_1st",
                "reused"
            );
            printed_header = true;
        }
        let baseline = results
            .iter()
            .find(|p| p.proxy.regime == pair.proxy.regime && p.proxy.shape == "rr");
        for arm in [&pair.proxy, &pair.direct] {
            let Some(ing) = arm.ingress else {
                continue;
            };
            let split = ing.index.min(arm.latencies_ms.len());
            for (phase, slice) in [
                ("before", &arm.latencies_ms[..split]),
                ("before ex. 1st", &arm.latencies_ms[1.min(split)..split]),
                ("after", &arm.latencies_ms[split..]),
                ("full", &arm.latencies_ms[..]),
            ] {
                let after = phase == "after";
                println!(
                    "{:<16} {:<10} {:<10} {:>7.1} {:>7.1} {:>7.1} {:>8.1} {:>6} {:>8} {:>9} {:>7}",
                    arm.topology,
                    arm.regime,
                    phase,
                    percentile(slice, 0.50),
                    percentile(slice, 0.90),
                    percentile(slice, 0.99),
                    percentile(slice, 1.0),
                    slice.len(),
                    if after {
                        format!("{:.0}", ing.offset_ms)
                    } else {
                        "-".to_string()
                    },
                    if after {
                        format!("{:.1}", ing.first_ms)
                    } else {
                        "-".to_string()
                    },
                    if !after {
                        "-".to_string()
                    } else {
                        match ing.reused {
                            Some(true) => "yes".to_string(),
                            Some(false) => "no".to_string(),
                            None => "-".to_string(),
                        }
                    },
                );
            }
            if let Some(base) = baseline {
                let b = if arm.topology == "proxy_chain" {
                    &base.proxy
                } else {
                    &base.direct
                };
                println!(
                    "{:<16} {:<10} {:<10} {:>7.1} {:>7.1} {:>7.1} {:>8.1} {:>6} {:>8} {:>9} {:>7}",
                    b.topology,
                    b.regime,
                    "rr (none)",
                    b.percentile(0.50),
                    b.percentile(0.90),
                    b.percentile(0.99),
                    b.percentile(1.0),
                    b.latencies_ms.len(),
                    "-",
                    "-",
                    "-",
                );
            }
        }
    }
}

fn print_relay_stack(results: &[PairResult]) {
    println!("\n=== relay-stack arms: p99 ms (over-250 ms count) ===");
    println!(
        "{:<10} {:<8} {:>18} {:>16} {:>16} {:>18} {:>18}",
        "regime", "shape", "proxy_chain", "direct", "fr/tokio", "fr/proxy_tout", "fr/proxy_timed"
    );
    let cell = |arm: Option<&ArmOutcome>| match arm {
        Some(arm) => format!("{:.1} ({})", arm.percentile(0.99), arm.over_ceiling()),
        None => "-".to_string(),
    };
    for pair in results {
        if pair.front_relay_tout.is_none() && pair.front_relay_timed.is_none() {
            continue;
        }
        println!(
            "{:<10} {:<8} {:>18} {:>16} {:>16} {:>18} {:>18}",
            pair.proxy.regime,
            pair.proxy.shape,
            cell(Some(&pair.proxy)),
            cell(Some(&pair.direct)),
            cell(pair.front_relayed.as_ref()),
            cell(pair.front_relay_tout.as_ref()),
            cell(pair.front_relay_timed.as_ref()),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "diagnosis: drives the real proxy binary under seeded impairment; opt-in, see GATE.md"]
async fn proxy_path_matched_rtt_delta() {
    let fault = fault_from_env();
    let (echo, echo_scope) = spawn_tcp_echo().await;
    let mut results: Vec<PairResult> = Vec::new();
    let mut proto_arms: Vec<ArmOutcome> = Vec::new();
    let mut pool = PoolArmSet::default();

    let interactive_window = if fault.is_some() {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(4)
    };
    let regimes: Vec<Regime> = if fault.is_some() {
        vec![Regime::clean25()]
    } else {
        vec![Regime::clean25(), Regime::jitter25(), Regime::field100()]
    };

    for regime in &regimes {
        let (correction, mut cal_pair) = calibrate(regime, echo).await;
        let matched_proxy_base = cal_pair.proxy.base_rtt_ms;
        let matched_direct_base = cal_pair.direct.base_rtt_ms;
        println!(
            "CALIBRATION regime={} correction_ms={} proxy_base={:.1} direct_base={:.1}",
            regime.name,
            correction.as_millis(),
            cal_pair.proxy.base_rtt_ms,
            cal_pair.direct.base_rtt_ms
        );
        if fault.is_none() {
            cal_pair.proxy.assert_sane();
            cal_pair.direct.assert_sane();
            assert_matched_rtt(&cal_pair);
            cal_pair.matched_base_proxy_ms = matched_proxy_base;
            cal_pair.matched_base_direct_ms = matched_direct_base;
            results.push(cal_pair);
        }

        let mut shapes = vec![
            Shape::RoundTrip {
                window: interactive_window,
            },
            Shape::Cadence {
                window: interactive_window,
                interval: Duration::from_millis(5),
            },
        ];
        if (fault.is_none() || fault == Some(Fault::WarmUnanswered)) && regime.name != "field100" {
            shapes.push(Shape::CadenceSteady {
                window: interactive_window,
                interval: Duration::from_millis(5),
            });
        }
        if fault.is_none()
            || matches!(
                fault,
                Some(Fault::IngressMissing | Fault::IngressUnanswered | Fault::IngressAtEdge)
            )
        {
            shapes.push(Shape::Ingress {
                window: interactive_window,
                ingress_at: interactive_window / 2,
            });
        }
        for shape in shapes {
            if fault.is_none() && matches!(shape, Shape::RoundTrip { .. }) {
                continue;
            }
            let cadence = fault.is_none() && matches!(shape, Shape::Cadence { .. });
            let not_field_scale = regime.name != "field100";
            let controls = Controls {
                front: cadence,
                relay: cadence && not_field_scale,
                front_relay: cadence,
                relay_stack: cadence && not_field_scale,
            };
            let pair = run_pair(regime, shape, correction, echo, fault, controls).await;
            pair.proxy.assert_sane();
            pair.direct.assert_sane();
            if matches!(shape, Shape::Ingress { .. }) {
                pair.proxy.assert_ingress_interleaved();
                pair.direct.assert_ingress_interleaved();
            }
            if let Some(fronted) = &pair.fronted {
                fronted.assert_sane();
            }
            if let Some(relayed) = &pair.relayed {
                relayed.assert_sane();
            }
            if let Some(front_relayed) = &pair.front_relayed {
                front_relayed.assert_sane();
            }
            if let Some(front_relay_tout) = &pair.front_relay_tout {
                front_relay_tout.assert_sane();
            }
            if let Some(front_relay_timed) = &pair.front_relay_timed {
                front_relay_timed.assert_sane();
            }
            let mut pair = pair;
            pair.matched_base_proxy_ms = matched_proxy_base;
            pair.matched_base_direct_ms = matched_direct_base;
            results.push(pair);
        }

        if fault.is_none() || fault == Some(Fault::PoolUnwarmed) {
            let replications = if fault.is_some() {
                1
            } else {
                POOL_REPLICATIONS
            };
            for replicate in 0..replications {
                let rep = run_pool_replication(
                    regime,
                    Shape::RoundTrip {
                        window: interactive_window,
                    },
                    echo,
                    replicate,
                    fault,
                )
                .await;
                rep.control.assert_sane();
                rep.ready.assert_sane();
                rep.settled.assert_sane();
                pool.control.push(rep.control);
                pool.ready.push(rep.ready);
                pool.settled.push(rep.settled);
            }
        }

        if fault.is_none() {
            for shape in [
                Shape::RoundTrip {
                    window: interactive_window,
                },
                Shape::Cadence {
                    window: interactive_window,
                    interval: Duration::from_millis(5),
                },
            ] {
                let outcome = run_proto_arm(regime, shape, correction, echo, fault).await;
                outcome.assert_sane();
                if matches!(shape, Shape::RoundTrip { .. }) {
                    assert_proto_rtt_matched(regime, &outcome, matched_direct_base);
                }
                proto_arms.push(outcome);
            }
        }

        if fault.is_none() && regime.name == "clean25" {
            let pair = run_pair(
                regime,
                Shape::Flows {
                    flows: 4,
                    window: interactive_window,
                },
                correction,
                echo,
                None,
                Controls::default(),
            )
            .await;
            pair.proxy.assert_sane();
            pair.direct.assert_sane();
            let mut pair = pair;
            pair.matched_base_proxy_ms = matched_proxy_base;
            pair.matched_base_direct_ms = matched_direct_base;
            results.push(pair);
        }
    }

    let clean25_matched = results
        .iter()
        .find(|pair| pair.proxy.regime == Regime::clean25().name)
        .map(|pair| (pair.matched_base_proxy_ms, pair.matched_base_direct_ms))
        .unwrap_or((0.0, 0.0));

    if fault.is_none() {
        let shaped = Regime::clean25_shaped();
        let pair = run_pair(
            &shaped,
            Shape::Bulk {
                warmup: BULK_WARMUP,
                window: BULK_WINDOW,
            },
            Duration::ZERO,
            echo,
            None,
            Controls::default(),
        )
        .await;
        pair.proxy.assert_sane();
        pair.direct.assert_sane();
        let direct_goodput = pair.direct.goodput_mib_s.unwrap_or(0.0);
        let shaped_mib_s = BULK_CAPACITY_BPS as f64 / 8.0 / (1024.0 * 1024.0);
        assert!(
            direct_goodput >= DIRECT_BULK_SATURATION * shaped_mib_s,
            "INSTRUMENT: the direct arm carried only {direct_goodput:.3} MiB/s over a link shaped \
             at {shaped_mib_s:.3} MiB/s, so the bulk comparison is not measuring bulk traffic"
        );
        let mut pair = pair;
        pair.matched_base_proxy_ms = clean25_matched.0;
        pair.matched_base_direct_ms = clean25_matched.1;
        results.push(pair);
    }

    print_table(&results, &proto_arms, &pool);
    print_cold_table(&results, &proto_arms, &pool);
    print_pool_table(&pool);
    print_ingress_table(&results);
    echo_scope.reap_ready();
    let report = record_json(&results, &proto_arms, &pool);
    let path = out_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    println!("JSON written to {}", path.display());
}

fn assert_matched_rtt(pair: &PairResult) {
    let delta = (pair.proxy.base_rtt_ms - pair.direct.base_rtt_ms).abs();
    assert!(
        Duration::from_secs_f64(delta / 1000.0) <= RTT_MATCH_TOL,
        "INSTRUMENT: {} / {} compared at mismatched base RTT: proxy {:.1} ms vs direct {:.1} ms \
         (delta {:.1} ms > tolerance {} ms), so the delta below would measure path length, not \
         the proxy layer",
        pair.proxy.regime,
        pair.proxy.shape,
        pair.proxy.base_rtt_ms,
        pair.direct.base_rtt_ms,
        delta,
        RTT_MATCH_TOL.as_millis(),
    );
}
