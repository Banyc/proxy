pub use ::rtp_mux::ServeError;
use common::{
    error::AnyResult,
    loading,
    session::{SessionSpawner, log_rejection},
    stream_runtime::{HasIoAddr, IoConnection, OwnedIoStream},
};
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::stream_proto::streams::mux::{MuxProxyConnHandler, SocketAddrPair, dispatch_mux_flow};

impl From<::rtp_mux::SocketAddrPair> for SocketAddrPair {
    fn from(value: ::rtp_mux::SocketAddrPair) -> Self {
        Self {
            local_addr: value.local_addr,
            peer_addr: value.peer_addr,
        }
    }
}

#[derive(Debug)]
pub struct RtpMuxServer<ConnHandler> {
    inner: ::rtp_mux::RtpMuxServer,
    conn_handler: ConnHandler,
    session_spawner: SessionSpawner,
}
impl<ConnHandler> RtpMuxServer<ConnHandler> {
    pub fn new(
        interactive_listener: ::rtp_mux::Listener,
        bulk_listener: ::rtp_mux::Listener,
        conn_handler: ConnHandler,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self::from_core(
            ::rtp_mux::RtpMuxServer::new(interactive_listener, bulk_listener),
            conn_handler,
            session_spawner,
        )
    }
    pub(crate) fn from_core(
        inner: ::rtp_mux::RtpMuxServer,
        conn_handler: ConnHandler,
        session_spawner: SessionSpawner,
    ) -> Self {
        Self {
            inner,
            conn_handler,
            session_spawner,
        }
    }
    pub fn listener(&self) -> &::rtp_mux::Listener {
        self.inner.listener()
    }
}
impl<ConnHandler> loading::Serve for RtpMuxServer<ConnHandler>
where
    ConnHandler: MuxProxyConnHandler,
{
    type ConnHandler = ConnHandler;
    async fn serve(
        self,
        mut set_conn_handler_rx: loading::ReplaceConnHandlerRx<Self::ConnHandler>,
    ) -> AnyResult {
        let Self {
            inner,
            conn_handler,
            session_spawner,
        } = self;
        let reloadable = loading::ReloadableHandler::new(conn_handler);
        let handler_for_stream = reloadable.clone();
        let mux_session_spawner = rtp_mux::SessionSpawner::new({
            let session_spawner = session_spawner.clone();
            move |session| match session_spawner.try_spawn(async move {
                session.await;
                Ok(())
            }) {
                Ok(()) => {}
                Err(error) => log_rejection("rtp_mux_session", error),
            }
        });
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let serving = inner.serve_with_shutdown(
            mux_session_spawner,
            move |stream| {
                let handler = handler_for_stream.current();
                let session_spawner = session_spawner.clone();
                match session_spawner.try_spawn(async move {
                    let addr: SocketAddrPair = stream.addr().into();
                    dispatch_mux_flow(
                        stream,
                        addr,
                        handler,
                        |stream, _addr| ProxyRtpMuxStream(stream),
                        "stream.rtp_mux.udp.flows",
                    )
                    .await;
                    Ok(())
                }) {
                    Ok(()) => {}
                    Err(error) => log_rejection("rtp_mux_stream", error),
                }
            },
            shutdown_rx,
        );
        tokio::pin!(serving);
        loop {
            tokio::select! {
                result = &mut serving => return result.map_err(Into::into),
                replacement = set_conn_handler_rx.recv() => {
                    match replacement {
                        Ok(Some(new_handler)) => {
                            reloadable.replace(new_handler);
                        }
                        Ok(None) => {}
                        Err(()) => {
                            // The server was removed: signal shutdown and keep
                            // polling the serving future until every nested
                            // rtp_mux scope has been reaped.
                            shutdown.send_replace(true);
                            return serving.await.map_err(Into::into);
                        }
                    }
                }
            }
        }
    }
}
#[derive(Debug)]
struct ProxyRtpMuxStream(::rtp_mux::ServerStream);
impl AsyncRead for ProxyRtpMuxStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl AsyncWrite for ProxyRtpMuxStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
impl OwnedIoStream for ProxyRtpMuxStream {}
impl IoConnection for ProxyRtpMuxStream {}
impl HasIoAddr for ProxyRtpMuxStream {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.0.addr().peer_addr)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.0.addr().local_addr)
    }
}
