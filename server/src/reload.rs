//! Hot-reload controller for the proxy server.
//!
//! A reload is driven by a small state machine ([`ReloadMachine`]) that

use std::{collections::HashMap, pin::Pin, sync::Arc, time::Duration};

use crate::config::ReadConfig;
#[allow(unused_imports)]
use common::route::ProbeRtt;
use common::{
    connect::{ConnectorConfig, ConnectorConfigUpdater},
    error::{AnyError, AnyResult},
    matcher::Matcher,
    notify::Subscription,
    proxy_runtime::{
        client::stream::StreamTracer,
        context::{Runtime, StreamRuntimeSection},
    },
    stream_runtime::pool::StreamConnPool,
};
use protocol::{
    access_server::{self, PreparedAccessServer},
    proxy_server::{self, PreparedProxyServer},
    reverse_tunnel::{self, PreparedReverseTunnel},
    route::{HopConfig, Registries, RouteSelector},
};
use tokio_util::sync::CancellationToken;

use crate::{ServerConfig, ServerLoader, ServerLoaderSnapshot, ServerServeError};

const RELOAD_DEBOUNCE: Duration = Duration::from_secs(1);

type PrepareReloadFuture =
    Pin<Box<dyn Future<Output = Result<PreparedReload, ServerServeError>> + Send + 'static>>;

pub type ServerReloadMachine = ReloadMachine<PrepareReloadFuture>;

enum ReloadState<Prepare> {
    Idle,
    Debouncing(Pin<Box<tokio::time::Sleep>>),
    Preparing(Prepare),
}

pub struct ReloadMachine<Prepare> {
    state: ReloadState<Prepare>,
}
impl<Prepare> ReloadMachine<Prepare> {
    pub fn new() -> Self {
        Self {
            state: ReloadState::Idle,
        }
    }
    fn is_idle(&self) -> bool {
        matches!(self.state, ReloadState::Idle)
    }
    fn is_debouncing(&self) -> bool {
        matches!(self.state, ReloadState::Debouncing(_))
    }
    #[cfg_attr(not(test), allow(dead_code))]
    fn is_preparing(&self) -> bool {
        matches!(self.state, ReloadState::Preparing(_))
    }
    fn on_config_changed(&mut self) {
        self.state = ReloadState::Debouncing(Box::pin(tokio::time::sleep(RELOAD_DEBOUNCE)));
    }
    pub fn begin_preparing(&mut self, prepare: Prepare) {
        self.state = ReloadState::Preparing(prepare);
    }
}
impl<Prepare> Default for ReloadMachine<Prepare> {
    fn default() -> Self {
        Self::new()
    }
}
pub enum ReloadStep<Prepared> {
    ConfigChanged,
    DebounceElapsed,
    Prepared(Result<Prepared, ServerServeError>),
}

async fn reload_step<Prepare, Prepared>(
    machine: &mut ReloadMachine<Prepare>,
) -> ReloadStep<Prepared>
where
    Prepare: Future<Output = Result<Prepared, ServerServeError>> + Unpin,
{
    loop {
        match &mut machine.state {
            ReloadState::Debouncing(debounce) => {
                debounce.as_mut().await;
                return ReloadStep::DebounceElapsed;
            }
            ReloadState::Preparing(prepare) => {
                let result = Pin::new(prepare).await;
                machine.state = ReloadState::Idle;
                return ReloadStep::Prepared(result);
            }
            ReloadState::Idle => std::future::pending::<()>().await,
        }
    }
}

pub async fn drive_reload<Prepare, Prepared>(
    machine: &mut ReloadMachine<Prepare>,
    server_tasks: &mut tokio::task::JoinSet<AnyResult>,
    config_changed: &mut Subscription,
) -> Result<ReloadStep<Prepared>, ServerServeError>
where
    Prepare: Future<Output = Result<Prepared, ServerServeError>> + Unpin,
{
    loop {
        tokio::select! {
            Some(res) = server_tasks.join_next() => {
                res.unwrap().map_err(ServerServeError::ServerTask)?;
            }
            _ = config_changed.notified(), if machine.is_idle() || machine.is_debouncing() => {
                machine.on_config_changed();
                return Ok(ReloadStep::ConfigChanged);
            }
            step = reload_step(machine) => {
                return Ok(step);
            }
        }
    }
}
pub struct PreparedReload {
    parts: Option<PreparedReloadParts>,
}

impl PreparedReload {
    fn into_parts(mut self) -> PreparedReloadParts {
        self.parts
            .take()
            .expect("PreparedReload parts already taken")
    }
}

impl Drop for PreparedReload {
    fn drop(&mut self) {
        if let Some(parts) = &self.parts {
            parts.cancellation.cancel();
        }
    }
}

struct PreparedReloadParts {
    cancellation: CancellationToken,
    stream_pool: StreamConnPool,
    connector_config: ConnectorConfig,
    access_server: PreparedAccessServer,
    proxy_server: PreparedProxyServer,
    reverse_tunnel: PreparedReverseTunnel,
}

pub async fn prepare_reload<CR>(
    config_reader: Arc<CR>,
    server_loader: ServerLoaderSnapshot,
    cancellation: CancellationToken,
    runtime: Runtime,
) -> Result<PreparedReload, ServerServeError>
where
    CR: ReadConfig<Config = ServerConfig> + Send + Sync + 'static,
{
    let mut guard = CancelOnDrop(Some(cancellation.clone()));
    let config = config_reader
        .read_config()
        .await
        .map_err(ServerServeError::Config)?;

    let ServerConfig {
        connector: connector_config,
        access_server: access_config,
        proxy_server: proxy_config,
        reverse_tunnel: reverse_tunnel_config,
        stream: stream_section,
        udp: datagram_section,
    } = config;
    let (stream_pool_builder, stream_conn) = stream_section.into_parts();
    let datagram_conn = datagram_section.into_upstream();

    let stream_runtime = runtime.section::<StreamRuntimeSection>();
    let stream_tracer: Arc<dyn ProbeRtt<HopConfig> + Send + Sync> =
        Arc::new(StreamTracer::new(stream_runtime.clone()));
    let empty_matcher: Arc<HashMap<Arc<str>, Matcher>> = Arc::new(HashMap::new());
    let empty_conn_selector: HashMap<Arc<str>, RouteSelector> = HashMap::new();
    let stream_registries = Registries {
        conn: &stream_conn,
        matcher: &empty_matcher,
        conn_selector: &empty_conn_selector,
        tracer: &stream_tracer,
        connector_table: &stream_runtime.connector_table,
        cancellation: cancellation.clone(),
    };
    let stream_pool = stream_pool_builder
        .resolve(&stream_registries)
        .map_err(|e| ServerServeError::Load(e.into()))?;

    let access_server = access_server::prepare(
        access_config,
        &server_loader.access_server,
        cancellation.clone(),
        runtime.clone(),
        &stream_conn,
        &datagram_conn,
    )
    .await
    .map_err(ServerServeError::Load)?;
    let proxy_server =
        proxy_server::prepare(proxy_config, &server_loader.proxy_server, runtime.clone())
            .await
            .map_err(ServerServeError::Load)?;
    let reverse_tunnel = reverse_tunnel::prepare(
        reverse_tunnel_config,
        &server_loader.reverse_tunnel,
        runtime.clone(),
    )
    .await
    .map_err(ServerServeError::Load)?;

    guard.disarm();
    Ok(PreparedReload {
        parts: Some(PreparedReloadParts {
            cancellation,
            stream_pool,
            connector_config,
            access_server,
            proxy_server,
            reverse_tunnel,
        }),
    })
}

struct CancelOnDrop(Option<CancellationToken>);
impl CancelOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            token.cancel();
        }
    }
}

pub fn commit_reload(
    server_tasks: &mut tokio::task::JoinSet<AnyResult>,
    server_loader: &mut ServerLoader,
    prepared: PreparedReload,
    runtime: &Runtime,
    connector_config_updater: &ConnectorConfigUpdater,
) -> (tokio_util::sync::DropGuard, Option<AnyError>) {
    let PreparedReloadParts {
        cancellation,
        stream_pool,
        connector_config,
        access_server,
        proxy_server,
        reverse_tunnel,
    } = prepared.into_parts();
    runtime.stream.pool.replaced_by(stream_pool);
    connector_config_updater.replace(connector_config);
    let mut failures: Vec<(&'static str, AnyError)> = Vec::new();
    if let Err(error) = server_loader
        .access_server
        .commit(server_tasks, access_server)
    {
        failures.push(("access_server", error));
    }
    if let Err(error) = server_loader
        .proxy_server
        .commit(server_tasks, proxy_server)
    {
        failures.push(("proxy_server", error));
    }
    if let Err(error) = server_loader
        .reverse_tunnel
        .commit(server_tasks, reverse_tunnel)
    {
        failures.push(("reverse_tunnel", error));
    }
    (cancellation.drop_guard(), commit_failure(failures))
}

fn commit_failure(failures: Vec<(&'static str, AnyError)>) -> Option<AnyError> {
    if failures.is_empty() {
        return None;
    }
    let detail = failures
        .iter()
        .map(|(loader, error)| format!("{loader}: {error}"))
        .collect::<Vec<_>>()
        .join("; ");
    Some(AnyError::from(format!(
        "reload commit lost handler updates in {} loader(s): {detail}",
        failures.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerServeError;
    use common::notify::{Notify, Subscription};

    type TestPrepare = Pin<Box<dyn Future<Output = Result<(), ServerServeError>> + Send>>;

    fn test_machine() -> ReloadMachine<TestPrepare> {
        ReloadMachine::new()
    }

    fn controlled_prepare(
        rx: tokio::sync::oneshot::Receiver<Result<(), ServerServeError>>,
    ) -> TestPrepare {
        Box::pin(async move {
            rx.await
                .map_err(|_| ServerServeError::Config("prepare sender dropped".into()))?
        })
    }

    fn test_signal() -> (Notify, Subscription) {
        let signal = Notify::new();
        let subscription = signal.subscription();
        (signal, subscription)
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_during_the_debounce_window_resets_it() {
        let mut machine = test_machine();

        machine.on_config_changed();
        assert!(machine.is_debouncing());

        tokio::time::advance(RELOAD_DEBOUNCE / 2).await;
        machine.on_config_changed();
        assert!(machine.is_debouncing());

        tokio::time::advance(RELOAD_DEBOUNCE / 2).await;
        assert!(machine.is_debouncing());
        assert!(
            tokio::time::timeout(Duration::ZERO, reload_step(&mut machine))
                .await
                .is_err(),
            "the reset window must still be running after the original deadline"
        );

        tokio::time::advance(RELOAD_DEBOUNCE / 2).await;
        let step = reload_step(&mut machine).await;
        assert!(matches!(step, ReloadStep::DebounceElapsed));
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_during_preparation_is_not_lost() {
        let (signal, mut config_changed) = test_signal();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut machine = test_machine();
        let mut server_tasks = tokio::task::JoinSet::new();

        machine.begin_preparing(controlled_prepare(rx));
        assert!(machine.is_preparing());

        signal.notify_waiters();
        assert!(
            tokio::time::timeout(
                Duration::ZERO,
                drive_reload(&mut machine, &mut server_tasks, &mut config_changed)
            )
            .await
            .is_err(),
            "a change during preparation must not be consumed by the call site"
        );
        assert!(
            machine.is_preparing(),
            "the in-flight preparation must survive the change"
        );

        tx.send(Ok(())).unwrap();
        match drive_reload(&mut machine, &mut server_tasks, &mut config_changed)
            .await
            .unwrap()
        {
            ReloadStep::Prepared(result) => assert!(result.is_ok()),
            ReloadStep::ConfigChanged => {
                assert!(
                    machine.is_debouncing(),
                    "the change must start a fresh debounce window"
                );
                return;
            }
            ReloadStep::DebounceElapsed => panic!("expected a Prepared step"),
        }
        assert!(machine.is_idle());

        let step = drive_reload(&mut machine, &mut server_tasks, &mut config_changed)
            .await
            .unwrap();
        assert!(
            matches!(step, ReloadStep::ConfigChanged),
            "the change queued during preparation must not be lost"
        );
        assert!(machine.is_debouncing());
    }

    #[tokio::test(start_paused = true)]
    async fn a_prepared_reload_is_handed_out_exactly_once() {
        let mut machine = test_machine();
        let (tx, rx) = tokio::sync::oneshot::channel();

        machine.begin_preparing(controlled_prepare(rx));
        tx.send(Ok(())).unwrap();
        let step = reload_step(&mut machine).await;
        let ReloadStep::Prepared(result) = step else {
            panic!("expected a Prepared step");
        };
        assert!(result.is_ok());
        assert!(
            machine.is_idle(),
            "after the single hand-out the machine must be idle"
        );

        let (tx2, rx2) = tokio::sync::oneshot::channel();
        machine.begin_preparing(controlled_prepare(rx2));
        assert!(machine.is_preparing());
        tx2.send(Err(ServerServeError::Load("boom".into())))
            .unwrap();
        let step = reload_step(&mut machine).await;
        let ReloadStep::Prepared(result) = step else {
            panic!("expected a Prepared step");
        };
        assert!(result.is_err());
        assert!(machine.is_idle());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_preparation_returns_to_idle_without_retry() {
        let mut machine = test_machine();
        let (tx, rx) = tokio::sync::oneshot::channel();

        machine.begin_preparing(controlled_prepare(rx));
        tx.send(Err(ServerServeError::Config("synthetic".into())))
            .unwrap();
        let step = reload_step(&mut machine).await;
        let ReloadStep::Prepared(result) = step else {
            panic!("expected a Prepared step");
        };
        assert!(result.is_err());
        assert!(
            machine.is_idle(),
            "a failed preparation must return to idle, not retry"
        );
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "connector driver exploded")]
    async fn a_server_task_panic_propagates_during_debouncing() {
        let mut machine = test_machine();
        let mut server_tasks = tokio::task::JoinSet::new();
        let mut config_changed = test_signal().1;

        machine.on_config_changed();
        assert!(machine.is_debouncing());
        server_tasks.spawn(async { panic!("connector driver exploded") });
        tokio::task::yield_now().await;
        let _ = drive_reload(&mut machine, &mut server_tasks, &mut config_changed).await;
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "connector driver exploded")]
    async fn a_server_task_panic_propagates_during_preparation() {
        let mut machine = test_machine();
        let mut server_tasks = tokio::task::JoinSet::new();
        let mut config_changed = test_signal().1;
        let (_tx, rx) = tokio::sync::oneshot::channel();

        machine.begin_preparing(controlled_prepare(rx));
        assert!(machine.is_preparing());
        server_tasks.spawn(async { panic!("connector driver exploded") });
        tokio::task::yield_now().await;
        let _ = drive_reload(&mut machine, &mut server_tasks, &mut config_changed).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_task_error_propagates_during_preparation() {
        let mut machine = test_machine();
        let mut server_tasks = tokio::task::JoinSet::new();
        let mut config_changed = test_signal().1;
        let (_tx, rx) = tokio::sync::oneshot::channel();

        machine.begin_preparing(controlled_prepare(rx));
        assert!(machine.is_preparing());
        server_tasks
            .spawn(async { Err::<(), AnyError>(std::io::Error::other("connector died").into()) });
        tokio::task::yield_now().await;
        let step = drive_reload(&mut machine, &mut server_tasks, &mut config_changed).await;
        assert!(matches!(step, Err(ServerServeError::ServerTask(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_while_debouncing_is_consumed_by_the_call_site() {
        let (signal, mut config_changed) = test_signal();
        let mut machine = test_machine();
        let mut server_tasks = tokio::task::JoinSet::new();

        signal.notify_waiters();
        let step = drive_reload(&mut machine, &mut server_tasks, &mut config_changed)
            .await
            .unwrap();
        assert!(matches!(step, ReloadStep::ConfigChanged));
        assert!(machine.is_debouncing());

        signal.notify_waiters();
        let step = drive_reload(&mut machine, &mut server_tasks, &mut config_changed)
            .await
            .unwrap();
        assert!(
            matches!(step, ReloadStep::ConfigChanged),
            "a change during the debounce window must reset it, not be left pending"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_debounce_window_lasts_the_configured_interval() {
        let mut machine = test_machine();
        let start = tokio::time::Instant::now();
        machine.on_config_changed();
        let step = reload_step(&mut machine).await;
        assert!(matches!(step, ReloadStep::DebounceElapsed));
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(1),
            "the debounce window must be exactly one second"
        );
        assert_eq!(RELOAD_DEBOUNCE, Duration::from_secs(1));
    }

    #[test]
    fn a_commit_failure_names_and_counts_every_loader_that_lost_an_update() {
        let error = commit_failure(vec![
            (
                "access_server",
                AnyError::from("listener died: 127.0.0.1:1"),
            ),
            ("reverse_tunnel", AnyError::from("listener died: [::1]:2")),
        ])
        .expect("a commit with failures must report them");
        let text = error.to_string();
        assert!(
            text.contains("in 2 loader(s)"),
            "the report must count the loaders that lost an update: {text}"
        );
        assert!(
            text.contains("access_server: "),
            "the report must name the access server as a loader that lost an update: {text}"
        );
        assert!(
            text.contains("reverse_tunnel: "),
            "the report must name the reverse tunnel as a loader that lost an update: {text}"
        );
        assert!(
            text.contains("127.0.0.1:1") && text.contains("[::1]:2"),
            "the report must preserve each loader's own error text: {text}"
        );

        assert!(commit_failure(Vec::new()).is_none());
    }
}
