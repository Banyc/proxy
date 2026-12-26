//! The initiator side of a reverse tunnel: connects to the responder,
//! registers its name, and dispatches accepted streams/UDP flows to the
//! stream/UDP proxy handlers.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use super::{ReverseTunnelInitiatorTransport, validate_reverse_tunnel_name};
use common::{
    clock::{Clock, SystemClock},
    error::AnyResult,
    loading,
    proxy_runtime::{
        addr::RouteAddr,
        conn_handler::{SpeedLimit, stream::StreamProxyConnHandler, udp::UdpProxyConnHandler},
        context::{Runtime, StreamRuntime},
    },
    session::log_rejection,
};
use metrics::counter;
use tracing::warn;

use crate::stream_proto::streams::mux::{
    AddressedMuxStream, MuxProxyConnHandler, MuxUdpFlowHandler, SocketAddrPair, dispatch_mux_flow,
};

use super::{
    loading::{BuildError, ReverseTunnelInitiatorConfig},
    transport::ReverseTunnelInitiatorContext,
    wire::ReverseTunnelSessionError,
};

pub(crate) const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(250);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
pub(crate) const STABLE_SESSION: Duration = Duration::from_secs(30);

/// The reconnect-delay policy for the initiator's serve loop. A session
/// that stayed up for at least [`STABLE_SESSION`] proves the responder is
/// reachable, so the next reconnect starts again from
/// [`INITIAL_RECONNECT_DELAY`]; a shorter session keeps doubling the delay
/// (saturating at [`MAX_RECONNECT_DELAY`]). Extracted from the loop so the
/// stability boundary and the doubling/cap can be pinned without real
/// session timing.
#[derive(Debug)]
struct ReconnectBackoff {
    delay: Duration,
}
impl ReconnectBackoff {
    fn new() -> Self {
        Self {
            delay: INITIAL_RECONNECT_DELAY,
        }
    }

    fn reset(&mut self) {
        self.delay = INITIAL_RECONNECT_DELAY;
    }

    fn on_session_ended(&mut self, elapsed: Duration) {
        if elapsed >= STABLE_SESSION {
            self.reset();
        }
    }

    fn delay(&self) -> Duration {
        self.delay
    }

    fn advance(&mut self) {
        self.delay = self.delay.saturating_mul(2).min(MAX_RECONNECT_DELAY);
    }
}

#[derive(Debug)]
pub struct ReverseTunnelInitiatorHandler {
    pub(crate) name: Arc<str>,
    pub(crate) responder_addr: RouteAddr,
    pub(crate) transport: Arc<dyn ReverseTunnelInitiatorTransport>,
    pub(crate) registration_crypto: tokio_chacha20::config::Config,
    pub(crate) stream_proxy: Arc<StreamProxyConnHandler>,
    pub(crate) udp_proxy: Arc<UdpProxyConnHandler>,
    pub(crate) stream_runtime: StreamRuntime,
}
impl loading::HandleConn for ReverseTunnelInitiatorHandler {}

#[derive(Debug)]
pub struct ReverseTunnelInitiator {
    pub(crate) handler: ReverseTunnelInitiatorHandler,
    clock: Arc<dyn Clock>,
}
impl ReverseTunnelInitiator {
    pub(crate) fn new(handler: ReverseTunnelInitiatorHandler) -> Self {
        Self::with_clock(handler, Arc::new(SystemClock))
    }

    /// Construct with an explicit clock. Production uses [`Self::new`] (the
    /// system clock); tests install a controlled clock so a session's
    /// measured stability can be driven without waiting 30 real seconds.
    pub(crate) fn with_clock(
        handler: ReverseTunnelInitiatorHandler,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self { handler, clock }
    }
}

/// The session future the reconnect loop races against a handler
/// replacement, boxed so the loop can be driven by a test session.
type SessionFuture =
    Pin<Box<dyn Future<Output = Result<(), ReverseTunnelSessionError>> + Send + 'static>>;

impl loading::Serve for ReverseTunnelInitiator {
    type ConnHandler = ReverseTunnelInitiatorHandler;
    async fn serve(
        self,
        replacement_rx: loading::ReplaceConnHandlerRx<Self::ConnHandler>,
    ) -> AnyResult {
        serve_initiator_session_loop(self.handler, self.clock, replacement_rx, |handler| {
            Box::pin(run_initiator_session(handler))
        })
        .await
    }
}

/// The reconnect loop: run a session, fold its measured stability into the
/// backoff, then wait out the backoff while still accepting a replacement
/// handler. Extracted from [`loading::Serve::serve`] so a test can supply the
/// session future and drive the `on_session_ended` call site directly.
pub(crate) async fn serve_initiator_session_loop<F>(
    handler: ReverseTunnelInitiatorHandler,
    clock: Arc<dyn Clock>,
    mut replacement_rx: loading::ReplaceConnHandlerRx<ReverseTunnelInitiatorHandler>,
    mut run_session: F,
) -> AnyResult
where
    F: FnMut(Arc<ReverseTunnelInitiatorHandler>) -> SessionFuture,
{
    let mut handler = Arc::new(handler);
    let mut backoff = ReconnectBackoff::new();
    loop {
        let started = clock.now();
        tokio::select! {
            result = run_session(Arc::clone(&handler)) => {
                warn!(?result, name = %handler.name, responder = %handler.responder_addr, "Reverse tunnel session ended");
                counter!("revtun.session.disconnected").increment(1);
                backoff.on_session_ended(clock.now().saturating_duration_since(started));
            }
            replacement = replacement_rx.recv() => {
                match replacement {
                    Ok(Some(new_handler)) => {
                        handler = new_handler;
                        backoff.reset();
                        continue;
                    }
                    Ok(None) => continue,
                    Err(()) => return Ok(()),
                }
            }
        }
        tokio::select! {
            () = tokio::time::sleep(backoff.delay()) => {
                backoff.advance();
            }
            replacement = replacement_rx.recv() => {
                match replacement {
                    Ok(Some(new_handler)) => {
                        handler = new_handler;
                        backoff.reset();
                    }
                    Ok(None) => {}
                    Err(()) => return Ok(()),
                }
            }
        }
    }
}

async fn run_initiator_session(
    handler: Arc<ReverseTunnelInitiatorHandler>,
) -> Result<(), ReverseTunnelSessionError> {
    let ctx = ReverseTunnelInitiatorContext {
        name: Arc::clone(&handler.name),
        responder_addr: handler.responder_addr.clone(),
        registration_crypto: handler.registration_crypto.clone(),
        stream_runtime: handler.stream_runtime.clone(),
    };
    let session = handler.transport.connect(ctx).await?;
    let super::transport::ReverseTunnelInitiatorSession {
        mut accepter,
        mut driver,
        addr,
    } = session;
    loop {
        tokio::select! {
            accepted = accepter.accept() => {
                let (reader, writer) = accepted?;
                dispatch_tunnel_flow(reader, writer, addr, &handler);
            }
            error = driver.wait() => return Err(error),
        }
    }
}

fn dispatch_tunnel_flow(
    reader: mux::StreamReader,
    writer: mux::StreamWriter,
    addr: SocketAddrPair,
    handler: &Arc<ReverseTunnelInitiatorHandler>,
) {
    let conn_handler = Arc::new(TunnelMuxFlowHandler {
        stream: Arc::clone(&handler.stream_proxy),
        udp: Arc::clone(&handler.udp_proxy),
    });
    if let Err(error) = handler
        .stream_runtime
        .session_spawner
        .try_spawn(async move {
            let stream = tokio_chacha20::stream::DuplexStream::new(reader, writer);
            dispatch_mux_flow(
                stream,
                addr,
                conn_handler,
                AddressedMuxStream::new,
                "revtun.udp.flows",
            )
            .await;
            Ok(())
        })
    {
        log_rejection("reverse_tunnel", error);
    }
}

/// The mux flow handler for a reverse-tunnel session: dispatches accepted
/// streams to the initiator's stream/UDP proxy handlers exactly like the
/// mux proxy listeners do, so the wire format is identical on every mux
/// transport.
#[derive(Debug)]
struct TunnelMuxFlowHandler {
    stream: Arc<StreamProxyConnHandler>,
    udp: Arc<UdpProxyConnHandler>,
}
impl loading::HandleConn for TunnelMuxFlowHandler {}
impl common::stream_runtime::StreamServerHandleConn for TunnelMuxFlowHandler {
    async fn handle_stream<Stream>(&self, stream: Stream)
    where
        Stream: common::stream_runtime::IoConnection + std::fmt::Debug,
    {
        self.stream.handle_stream(stream).await;
    }
}
impl MuxProxyConnHandler for TunnelMuxFlowHandler {
    fn udp_flow_handler(&self) -> Option<&dyn MuxUdpFlowHandler> {
        Some(self.udp.as_ref())
    }
}

#[derive(Debug)]
pub struct ReverseTunnelInitiatorBuilder {
    pub(crate) key: Arc<str>,
    config: ReverseTunnelInitiatorConfig,
    runtime: Runtime,
}
impl ReverseTunnelInitiatorBuilder {
    pub(crate) fn new(
        config: ReverseTunnelInitiatorConfig,
        runtime: Runtime,
    ) -> Result<Self, BuildError> {
        validate_reverse_tunnel_name(&config.name).map_err(|_| BuildError::InvalidName)?;
        let key = Arc::from(format!(
            "{}://{}",
            config.protocol.virtual_protocol(),
            config.name
        ));
        Ok(Self {
            key,
            config,
            runtime,
        })
    }
    pub(crate) fn handler(self) -> Result<ReverseTunnelInitiatorHandler, BuildError> {
        let registration_crypto = self
            .config
            .protocol
            .header_key()
            .build()
            .map_err(|error| BuildError::HeaderCrypto(error.source.to_string()))?;
        let payload_crypto = build_payload_crypto(self.config.protocol.payload_key().cloned())?;
        let responder_addr = self.config.protocol.responder_addr().clone();
        let allow_loopback = self.config.allow_loopback;
        let stream_proxy = Arc::new(StreamProxyConnHandler::new(
            registration_crypto.clone(),
            payload_crypto.clone(),
            self.runtime.stream.clone(),
            self.key.clone(),
            allow_loopback,
            SpeedLimit::UNLIMITED,
        ));
        let udp_proxy = Arc::new(UdpProxyConnHandler::new(
            registration_crypto.clone(),
            payload_crypto,
            self.runtime.udp,
            allow_loopback,
            SpeedLimit::UNLIMITED,
        ));
        Ok(ReverseTunnelInitiatorHandler {
            name: self.config.name,
            responder_addr,
            transport: Arc::from(self.config.protocol),
            registration_crypto,
            stream_proxy,
            udp_proxy,
            stream_runtime: self.runtime.stream,
        })
    }
}

fn build_payload_crypto(
    payload_key: Option<tokio_chacha20::config::ConfigBuilder>,
) -> Result<Option<tokio_chacha20::config::Config>, BuildError> {
    payload_key
        .map(|key| key.build())
        .transpose()
        .map_err(|error| BuildError::PayloadCrypto(error.source.to_string()))
}
impl loading::Build for ReverseTunnelInitiatorBuilder {
    type ConnHandler = ReverseTunnelInitiatorHandler;
    type Server = ReverseTunnelInitiator;
    type Err = BuildError;
    async fn build_server(self) -> Result<Self::Server, Self::Err> {
        Ok(ReverseTunnelInitiator::new(self.handler()?))
    }
    fn build_conn_handler(self) -> Result<Self::ConnHandler, Self::Err> {
        self.handler()
    }
}

impl loading::ReloadIdentity for ReverseTunnelInitiatorBuilder {
    fn reload_identity(&self) -> Arc<str> {
        self.key.clone()
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A session that lasted at least `STABLE_SESSION` must reset the delay
    /// to the initial value; one that lasted even a nanosecond less must
    /// keep the grown delay. This is the only place the stability boundary
    /// (`>=`) is observable without a real 30-second session.
    #[test]
    fn a_stable_session_resets_the_backoff_and_a_shorter_one_does_not() {
        let mut backoff = ReconnectBackoff::new();
        backoff.advance();
        backoff.advance();
        assert_eq!(backoff.delay(), INITIAL_RECONNECT_DELAY * 4);

        backoff.on_session_ended(STABLE_SESSION);
        assert_eq!(
            backoff.delay(),
            INITIAL_RECONNECT_DELAY,
            "a session at the stability threshold must reset the delay"
        );

        let mut backoff = ReconnectBackoff::new();
        backoff.advance();
        let grown = backoff.delay();
        assert_ne!(grown, INITIAL_RECONNECT_DELAY);
        backoff.on_session_ended(STABLE_SESSION - Duration::from_nanos(1));
        assert_eq!(
            backoff.delay(),
            grown,
            "a session below the stability threshold must not reset the delay"
        );
    }

    #[test]
    fn the_backoff_doubles_and_caps_at_max_reconnect_delay() {
        let mut backoff = ReconnectBackoff::new();
        let mut seen = vec![backoff.delay()];
        for _ in 0..32 {
            backoff.advance();
            seen.push(backoff.delay());
        }
        assert_eq!(seen[1], INITIAL_RECONNECT_DELAY * 2);
        assert_eq!(seen[2], INITIAL_RECONNECT_DELAY * 4);
        assert_eq!(*seen.last().unwrap(), MAX_RECONNECT_DELAY);
    }
}
