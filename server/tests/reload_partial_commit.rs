//! Pins what a reload commit installs when one listener dies between
//! preparation and commit, and what it leaves serving.
//!

use std::{
    collections::HashMap,
    io,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use ae::anti_replay::{ReplayValidator, TimeValidator};
use common::{
    anti_replay::{VALIDATOR_CAPACITY, VALIDATOR_TIME_FRAME, VALIDATOR_UDP_HDR_TTL},
    connect::{
        ConnectorConfig, ConnectorConfigReader, ConnectorConfigUpdater, ConnectorResetSignal,
        connector_config_cell,
    },
    error::{AnyError, AnyResult},
    lifecycle::retention::{RetentionActor, RetentionActorSender},
    notify::Notify,
    proxy_runtime::{
        connect::udp::UdpConnector,
        context::{Runtime, StreamRuntime, UdpRuntime},
    },
    session::SessionSpawner,
    stream_runtime::pool::StreamConnPool,
};
use protocol::{
    access_server::AccessServerLoader, proxy_server::ProxyServerLoader,
    reverse_tunnel::ReverseTunnelLoader,
    stream_proto::connect::build_concrete_stream_connector_table,
};
use server::{
    ServerConfig, ServerLoader,
    config::ReadConfig,
    reload::{PreparedReload, commit_reload, prepare_reload},
};
use swap::Swap;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_util::sync::{CancellationToken, DropGuard};

const TOKEN_LEN: usize = 16;

const HEADER_KEY: &str = "cHJveHktZXhhbXBsZS1rZXk";

const DYING_KEY: &str = "127.0.0.1:0";
const SURVIVING_KEY: &str = "[::1]:0";
const ADDED_KEY: &str = "localhost:0";

const BUDGET: Duration = Duration::from_secs(10);

const LISTEN_MESSAGE: &str = "Listening";

type Tasks = JoinSet<()>;

type ServerTasks = JoinSet<AnyResult>;

fn token(phase: u8, index: u8) -> [u8; TOKEN_LEN] {
    let mut token = [0u8; TOKEN_LEN];
    token[0] = b'T';
    token[1] = phase;
    token[2] = index;
    token
}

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

struct CaptureSubscriber {
    buf: Arc<Mutex<Vec<u8>>>,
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

fn capture_events() -> Arc<Mutex<Vec<u8>>> {
    let buf: Arc<Mutex<Vec<u8>>> = Arc::default();
    tracing::subscriber::set_global_default(CaptureSubscriber {
        buf: Arc::clone(&buf),
    })
    .expect("no subscriber is installed before this test");
    buf
}

fn rendered(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8(buf.lock().unwrap().clone()).expect("every event renders as UTF-8")
}

fn listen_addrs(buf: &Arc<Mutex<Vec<u8>>>) -> Vec<String> {
    rendered(buf)
        .lines()
        .filter(|line| line.contains(LISTEN_MESSAGE))
        .filter_map(|line| line.split("addr=").nth(1))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(|addr| addr.trim_end_matches('"').to_owned())
        .filter(|addr| !addr.is_empty())
        .collect()
}

async fn await_listen_addrs(buf: &Arc<Mutex<Vec<u8>>>, want: usize, phase: &str) -> Vec<String> {
    let deadline = Instant::now() + BUDGET;
    loop {
        let addrs = listen_addrs(buf);
        if addrs.len() >= want {
            return addrs;
        }
        assert!(
            Instant::now() < deadline,
            "{phase}: only {} listener(s) reported an address within {BUDGET:?}; expected \
             {want}. A listener a commit spawned logs its address on its first poll, so one \
             that never reports has not been served.",
            addrs.len()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn pick_addr(addrs: &[String], bracketed: bool) -> String {
    addrs
        .iter()
        .find(|addr| addr.starts_with('[') == bracketed)
        .unwrap_or_else(|| {
            panic!(
                "no {} address among the listeners that reported one: {addrs:?}",
                if bracketed { "bracketed" } else { "plain" }
            )
        })
        .clone()
}

struct Destination {
    port: u16,
    accepts: Arc<AtomicUsize>,
    received: Arc<Mutex<Vec<[u8; TOKEN_LEN]>>>,
    _tasks: JoinSet<()>,
}

impl Destination {
    async fn bind() -> Self {
        let mut listener = None;
        for _ in 0..16 {
            match TcpListener::bind("127.0.0.1:0").await {
                Ok(bound) => {
                    listener = Some(bound);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        let listener = listener.expect("an ephemeral loopback port must be available");
        let port = listener
            .local_addr()
            .expect("a bound listener has a local address")
            .port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let received = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = JoinSet::new();
        {
            let accepts = Arc::clone(&accepts);
            let received = Arc::clone(&received);
            tasks.spawn(async move {
                let mut handlers: JoinSet<()> = JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => match accepted {
                            Ok((stream, _peer)) => {
                                accepts.fetch_add(1, Ordering::SeqCst);
                                handlers.spawn(echo(stream, Arc::clone(&received)));
                            }
                            Err(_) => return,
                        },
                        Some(_) = handlers.join_next() => {}
                    }
                }
            });
        }
        Self {
            port,
            accepts,
            received,
            _tasks: tasks,
        }
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    fn saw(&self, token: &[u8; TOKEN_LEN]) -> bool {
        self.received.lock().unwrap().contains(token)
    }
}

async fn echo(mut stream: TcpStream, received: Arc<Mutex<Vec<[u8; TOKEN_LEN]>>>) {
    loop {
        let mut token = [0u8; TOKEN_LEN];
        if stream.read_exact(&mut token).await.is_err() {
            return;
        }
        received.lock().unwrap().push(token);
        let mut echoed = [0u8; TOKEN_LEN + 2];
        echoed[..2].copy_from_slice(b"E:");
        echoed[2..].copy_from_slice(&token);
        if stream.write_all(&echoed).await.is_err() {
            return;
        }
    }
}

fn ledger(destinations: &[(&str, &Destination)]) -> HashMap<String, (usize, Vec<[u8; TOKEN_LEN]>)> {
    destinations
        .iter()
        .map(|(name, destination)| {
            (
                (*name).to_owned(),
                (
                    destination.accepts(),
                    destination.received.lock().unwrap().clone(),
                ),
            )
        })
        .collect()
}

async fn open_session(addr: &str, token: [u8; TOKEN_LEN]) -> io::Result<TcpStream> {
    let mut stream = tokio::time::timeout(BUDGET, TcpStream::connect(addr))
        .await
        .map_err(|_| io::Error::other("connect timed out"))??;
    let mut expected = [0u8; TOKEN_LEN + 2];
    expected[..2].copy_from_slice(b"E:");
    expected[2..].copy_from_slice(&token);
    tokio::time::timeout(BUDGET, async {
        stream.write_all(&token).await?;
        let mut got = [0u8; TOKEN_LEN + 2];
        stream.read_exact(&mut got).await?;
        if got != expected {
            return Err(io::Error::other("the echo did not match the token"));
        }
        Ok(())
    })
    .await
    .map_err(|_| io::Error::other("relay timed out"))??;
    Ok(stream)
}

async fn relay_reaches(addr: &str, destination: &Destination, token: [u8; TOKEN_LEN]) {
    open_session(addr, token)
        .await
        .unwrap_or_else(|e| panic!("a session through {addr} must relay: {e}"));
    assert!(
        destination.saw(&token),
        "the session through {addr} relayed, but that destination never read the token: the \
         relay reached some other destination"
    );
}

async fn await_refused(addr: &str, phase: &str) {
    let deadline = Instant::now() + BUDGET;
    loop {
        if TcpStream::connect(addr).await.is_err() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{phase}: {addr} still accepted a connection within {BUDGET:?}, so the listener is \
             still serving"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn await_accepted(addr: &str, phase: &str) {
    let deadline = Instant::now() + BUDGET;
    loop {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{phase}: {addr} refused a connection for {BUDGET:?}, so the listener is not serving"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct ConfigText(String);
impl ReadConfig for ConfigText {
    type Config = ServerConfig;

    async fn read_config(&self) -> Result<ServerConfig, AnyError> {
        Ok(toml::from_str(&self.0)?)
    }
}

fn spawn_process_actors(tasks: &mut Tasks) -> (SessionSpawner, RetentionActorSender) {
    let (session_spawner, mut session_rx) = SessionSpawner::channel();
    tasks.spawn(async move {
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                Some(fut) = session_rx.recv() => { sessions.spawn(fut); }
                Some(res) = sessions.join_next() => {
                    let _ = res.expect("session task panicked");
                }
                else => break,
            }
        }
    });
    let (retention_actor, retention) = RetentionActor::new();
    tasks.spawn(async move {
        let _exit = retention_actor.run().await;
    });
    (session_spawner, retention)
}

fn runtime(tasks: &mut Tasks, connector_config: ConnectorConfigReader) -> Runtime {
    let (session_spawner, retention) = spawn_process_actors(tasks);
    let mut connector_drivers: ServerTasks = JoinSet::new();
    let udp_connector = Arc::new(UdpConnector::new(connector_config.clone()));
    let connector_table = Arc::new(build_concrete_stream_connector_table(
        connector_config,
        ConnectorResetSignal(Notify::new()),
        None,
        &mut connector_drivers,
        &udp_connector,
    ));
    tasks.spawn(async move {
        while let Some(result) = connector_drivers.join_next().await {
            result
                .expect("connector driver panicked")
                .expect("connector driver failed");
        }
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
        retention: retention.clone(),
    };
    let udp = UdpRuntime {
        session_table: None,
        time_validator: Arc::new(TimeValidator::new(
            VALIDATOR_TIME_FRAME + VALIDATOR_UDP_HDR_TTL,
        )),
        connector: udp_connector,
        session_spawner: session_spawner.clone(),
        retention,
    };
    Runtime {
        stream,
        udp,
        session_spawner,
    }
}

fn tcp_listener(listen_addr: &str, destination_port: u16) -> String {
    format!(
        "[[access_server.tcp_server]]\n\
         listen_addr = \"{listen_addr}\"\n\
         destination = \"tcp://127.0.0.1:{destination_port}\"\n\
         conn_selector = \"default\"\n\n"
    )
}

fn generation(note: &str, listeners: &[(&str, u16)], responder: bool, outbound_v4: bool) -> String {
    let mut out = format!(
        "# {note}\n\
         [access_server.stream.conn_selector]\n\
         \"default\" = {{ chains = [] }}\n\n"
    );
    if outbound_v4 {
        out.push_str("[connector.bind]\nv4 = \"127.0.0.1\"\n\n");
    }
    for (listen_addr, destination_port) in listeners {
        out.push_str(&tcp_listener(listen_addr, *destination_port));
    }
    if responder {
        out.push_str(&format!(
            "[[reverse_tunnel.responder]]\n\
             tcp = {{ listen_addr = \"127.0.0.1:0\", header_key = \"{HEADER_KEY}\" }}\n"
        ));
    }
    out
}

async fn prepare(
    reader: &Arc<ConfigText>,
    loader: &ServerLoader,
    runtime: &Runtime,
    phase: &str,
) -> PreparedReload {
    prepare_reload(
        Arc::clone(reader),
        loader.snapshot(),
        CancellationToken::new(),
        runtime.clone(),
        None,
    )
    .await
    .unwrap_or_else(|e| panic!("{phase}: preparation must succeed, but it failed: {e}"))
}

fn commit(
    runtime: &Runtime,
    loader: &mut ServerLoader,
    updater: &ConnectorConfigUpdater,
    tasks: &mut ServerTasks,
    prepared: PreparedReload,
) -> (DropGuard, Option<AnyError>) {
    commit_reload(tasks, loader, prepared, runtime, updater)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_that_loses_a_listener_installs_the_globals_and_commits_every_other_listener() {
    let events = capture_events();

    let mut tasks: Tasks = JoinSet::new();
    let (connector_reader, connector_updater) = connector_config_cell(ConnectorConfig::default());
    let runtime = runtime(&mut tasks, connector_reader.clone());

    let dying_old = Destination::bind().await;
    let dying_new = Destination::bind().await;
    let surviving_old = Destination::bind().await;
    let surviving_new = Destination::bind().await;
    let added = Destination::bind().await;

    let mut loader = ServerLoader {
        access_server: AccessServerLoader::new(),
        proxy_server: ProxyServerLoader::new(),
        reverse_tunnel: ReverseTunnelLoader::new(),
    };

    let mut dying_tasks: ServerTasks = JoinSet::new();
    let mut live_tasks: ServerTasks = JoinSet::new();

    let reader = Arc::new(ConfigText(generation(
        "g1",
        &[(DYING_KEY, dying_old.port)],
        false,
        false,
    )));
    let mut _generation_guard;
    let prepared = prepare(&reader, &loader, &runtime, "g1").await;
    let (guard, error) = commit(
        &runtime,
        &mut loader,
        &connector_updater,
        &mut dying_tasks,
        prepared,
    );
    _generation_guard = guard;
    assert!(
        error.is_none(),
        "generation 1 commits into an empty loader, so nothing can fail: {error:?}"
    );
    assert_eq!(
        dying_tasks.len(),
        1,
        "generation 1 spawns exactly one listener task, so the later abort kills exactly that \
         listener"
    );
    let addrs = await_listen_addrs(&events, 1, "g1").await;
    assert_eq!(addrs.len(), 1, "generation 1 starts exactly one listener");
    let dying_addr = addrs[0].clone();
    relay_reaches(&dying_addr, &dying_old, token(1, 0)).await;

    let reader = Arc::new(ConfigText(generation(
        "g2",
        &[
            (DYING_KEY, dying_old.port),
            (SURVIVING_KEY, surviving_old.port),
        ],
        true,
        false,
    )));
    let prepared = prepare(&reader, &loader, &runtime, "g2").await;
    let (next_guard, error) = commit(
        &runtime,
        &mut loader,
        &connector_updater,
        &mut live_tasks,
        prepared,
    );
    _generation_guard = next_guard;
    assert!(
        error.is_none(),
        "generation 2 must commit cleanly: {error:?}"
    );
    let addrs = await_listen_addrs(&events, 3, "g2").await;
    assert_eq!(
        addrs.len(),
        3,
        "generation 2 adds exactly two listeners: the survivor and the responder"
    );
    let surviving_addr = pick_addr(&addrs[1..], true);
    let responder_addr = pick_addr(&addrs[1..], false);
    relay_reaches(&surviving_addr, &surviving_old, token(2, 0)).await;
    await_accepted(&responder_addr, "g2: the responder").await;

    let reader = Arc::new(ConfigText(generation(
        "g3",
        &[
            (DYING_KEY, dying_new.port),
            (SURVIVING_KEY, surviving_new.port),
            (ADDED_KEY, added.port),
        ],
        false,
        true,
    )));
    let prepared = prepare(&reader, &loader, &runtime, "g3").await;
    let listeners_before = listen_addrs(&events).len();
    assert_eq!(
        listeners_before, 3,
        "preparation must not start a listener: it binds sockets and spawns no task"
    );

    dying_tasks.abort_all();
    while dying_tasks.join_next().await.is_some() {}

    let pool_before = runtime.stream.pool.inner();
    let (next_guard, commit_error) = commit(
        &runtime,
        &mut loader,
        &connector_updater,
        &mut live_tasks,
        prepared,
    );
    let pool_after = runtime.stream.pool.inner();
    _generation_guard = next_guard;

    let error = commit_error.expect(
        "a commit whose listener died between preparation and commit must report the lost \
         handler update rather than swallow it",
    );
    assert!(
        error.to_string().contains("listener died"),
        "the reported failure must name what happened; got: {error}"
    );

    let pool_replaced = !Arc::ptr_eq(&*pool_before, &*pool_after);
    drop(pool_before);
    drop(pool_after);
    assert!(
        pool_replaced,
        "the failed commit must still have installed the new generation's stream pool: the \
         global swap precedes the listener commit and is not rolled back"
    );
    assert_eq!(
        connector_reader
            .bind_addr_for("192.0.2.1:1".parse().unwrap())
            .ip(),
        std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
        "the failed commit must still have installed the new generation's connector \
         configuration: the shared cell is written before the listener commit"
    );

    relay_reaches(&surviving_addr, &surviving_new, token(3, 0)).await;

    let addrs = await_listen_addrs(&events, listeners_before + 1, "g3: the added listener").await;
    assert_eq!(
        addrs.len(),
        listeners_before + 1,
        "the failed commit must still have started the listener the configuration added"
    );
    let added_addr = addrs[listeners_before].clone();
    relay_reaches(&added_addr, &added, token(3, 1)).await;

    await_refused(&dying_addr, "g3: the listener that died").await;

    await_refused(
        &responder_addr,
        "g3: the responder the configuration removed",
    )
    .await;

    assert!(
        !surviving_old.saw(&token(3, 0)),
        "the surviving listener stayed on the previous generation's handler instead of adopting \
         the one the failed commit could deliver"
    );
    assert_eq!(
        (
            surviving_new.accepts(),
            dying_new.accepts(),
            added.accepts()
        ),
        (1, 0, 1),
        "a destination this generation named accepted a session other than the one routed to \
         it, or the listener that died relayed to one of them"
    );

    let reader = Arc::new(ConfigText(generation(
        "g4",
        &[
            (DYING_KEY, dying_new.port),
            (SURVIVING_KEY, surviving_new.port),
            (ADDED_KEY, added.port),
        ],
        false,
        true,
    )));
    let prepared = prepare(&reader, &loader, &runtime, "g4").await;
    let (next_guard, error) = commit(
        &runtime,
        &mut loader,
        &connector_updater,
        &mut live_tasks,
        prepared,
    );
    _generation_guard = next_guard;
    assert!(
        error.is_none(),
        "generation 4 is generation 3's configuration committed with no listener dying, so it \
         must commit cleanly: {error:?}"
    );

    let addrs = await_listen_addrs(&events, listeners_before + 2, "g4").await;
    assert_eq!(
        addrs.len(),
        listeners_before + 2,
        "generation 4 starts exactly one listener: it re-spawns the one that died, while the \
         listener the failed commit added is already serving"
    );

    let respawned_addr = addrs[listeners_before + 1].clone();
    relay_reaches(&respawned_addr, &dying_new, token(4, 0)).await;
    relay_reaches(&added_addr, &added, token(4, 1)).await;

    relay_reaches(&surviving_addr, &surviving_new, token(4, 2)).await;

    await_refused(
        &responder_addr,
        "g4: the responder the configuration removed",
    )
    .await;

    let expected: HashMap<String, (usize, Vec<[u8; TOKEN_LEN]>)> = HashMap::from([
        ("dying_old".to_owned(), (1, vec![token(1, 0)])),
        ("dying_new".to_owned(), (1, vec![token(4, 0)])),
        ("surviving_old".to_owned(), (1, vec![token(2, 0)])),
        (
            "surviving_new".to_owned(),
            (2, vec![token(3, 0), token(4, 2)]),
        ),
        ("added".to_owned(), (2, vec![token(3, 1), token(4, 1)])),
    ]);
    assert_eq!(
        ledger(&[
            ("dying_old", &dying_old),
            ("dying_new", &dying_new),
            ("surviving_old", &surviving_old),
            ("surviving_new", &surviving_new),
            ("added", &added),
        ]),
        expected,
        "the routing ledger must match exactly: every session reached the destination its \
         generation named, and no destination the configuration no longer names received one"
    );

    drop(_generation_guard);
    tasks.shutdown().await;
}
