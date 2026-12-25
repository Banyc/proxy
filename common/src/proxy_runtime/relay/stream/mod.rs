use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime},
};

use async_speed_limit::Limiter;
use copy::BytesCopied;
use metrics::{counter, gauge};
use monitor_table::table::RowOwnedGuard;
use scopeguard::defer;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_throughput::{ReadGauge, WriteGauge};

pub use crate::proxy_runtime::log::stream::IoCopyFinished;

use crate::{
    log::Timing,
    proxy_runtime::{
        addr::RouteAddr,
        log::stream::{LOGGER, StreamLog, StreamProxyLog},
        metrics::stream::{StreamSession, StreamSessionTable},
        relay::{EncryptionDirection, retain_dead_session, same_key_nonce_ciphertext},
    },
};

use super::copy;

pub struct CopyBidirectional<Downstream, Upstream> {
    pub downstream: Downstream,
    pub upstream: Upstream,
    pub payload_crypto: Option<tokio_chacha20::config::Config>,
    pub speed_limiter: Limiter,
    pub conn_context: ConnContext,
    pub retention: crate::lifecycle::retention::RetentionActorSender,
}

impl<Downstream, Upstream> CopyBidirectional<Downstream, Upstream>
where
    Upstream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    Downstream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    pub async fn serve_as_proxy_server(self) -> (IoCopyFinished, Result<(), copy::CopyBiError>) {
        let session = self.session();
        let destination = self.conn_context.destination.clone();

        let (finished, metrics, res) = self.serve(session, EncryptionDirection::Decrypt).await;
        log(metrics, destination);

        (finished, res)
    }

    pub async fn serve_as_access_server(self) -> (IoCopyFinished, Result<(), copy::CopyBiError>) {
        let session = self.session();
        let destination = self.conn_context.destination.clone();

        let (finished, metrics, res) = self.serve(session, EncryptionDirection::Encrypt).await;
        log(metrics, destination);

        (finished, res)
    }

    fn session(&self) -> Option<(RowOwnedGuard<StreamSession>, ReadGauge, WriteGauge)> {
        self.conn_context.session_table.as_ref().map(|s| {
            let (up_handle, up) = tokio_throughput::gauge();
            let (dn_handle, dn) = tokio_throughput::gauge();
            let r = ReadGauge(up);
            let w = WriteGauge(dn);

            let session = StreamSession {
                start: SystemTime::now(),
                end: None,
                destination: self.conn_context.destination.clone(),
                upstream_local: self.conn_context.upstream_local,
                upstream_remote: self.conn_context.upstream_remote.clone(),
                downstream_local: Arc::clone(&self.conn_context.downstream_local),
                downstream_remote: self.conn_context.downstream_remote,
                up_gauge: Some(Mutex::new(up_handle)),
                dn_gauge: Some(Mutex::new(dn_handle)),
            };
            let session = s.set_scope_owned(session);
            (session, r, w)
        })
    }

    async fn serve(
        self,
        session: Option<(
            monitor_table::table::RowOwnedGuard<StreamSession>,
            ReadGauge,
            WriteGauge,
        )>,
        en_dir: EncryptionDirection,
    ) -> (IoCopyFinished, StreamLog, Result<(), copy::CopyBiError>) {
        let destination = self.conn_context.destination.clone();
        let res = match session {
            Some((session, r, w)) => {
                let downstream = tokio_throughput::WholeStream::new(self.downstream, r, w);
                let res = copy_bidirectional_with_payload_crypto(
                    downstream,
                    self.upstream,
                    self.payload_crypto.as_ref(),
                    self.speed_limiter,
                    en_dir,
                )
                .await;
                session.inspect_mut(|session| {
                    session.end = Some(SystemTime::now());
                });
                retain_dead_session(session, &self.retention).await;
                res
            }
            None => {
                copy_bidirectional_with_payload_crypto(
                    self.downstream,
                    self.upstream,
                    self.payload_crypto.as_ref(),
                    self.speed_limiter,
                    en_dir,
                )
                .await
            }
        };
        let (log, res) = get_log_from_copy_result(self.conn_context, res);
        let finished = IoCopyFinished {
            timing: log.timing.clone(),
            bytes_uplink: log.bytes_uplink,
            bytes_downlink: log.bytes_downlink,
            upstream_addr: log.upstream_addr.clone(),
            upstream_sock_addr: log.upstream_sock_addr,
            downstream_addr: log.downstream_addr,
            destination: destination.map(|d| d.address().clone()),
        };
        (finished, log, res)
    }
}

pub struct ConnContext {
    pub start: (Instant, SystemTime),
    pub upstream_remote: RouteAddr,
    pub upstream_remote_sock: SocketAddr,
    pub downstream_remote: Option<SocketAddr>,
    pub downstream_local: Arc<str>,
    pub upstream_local: Option<SocketAddr>,
    pub session_table: Option<StreamSessionTable>,
    pub destination: Option<RouteAddr>,
}

fn log(log: StreamLog, destination: Option<RouteAddr>) {
    match destination {
        Some(d) => {
            let log = StreamProxyLog {
                stream: log,
                destination: d.address().clone(),
            };
            let record = (&log).into();
            if let Some(x) = LOGGER.lock().unwrap().as_ref() {
                x.write(&record);
            }
        }
        None => {
            let record = (&log).into();
            if let Some(x) = LOGGER.lock().unwrap().as_ref() {
                x.write(&record);
            }
        }
    }
}

pub async fn copy_bidirectional_with_payload_crypto<Downstream, Upstream>(
    downstream: Downstream,
    upstream: Upstream,
    payload_crypto: Option<&tokio_chacha20::config::Config>,
    speed_limiter: Limiter,
    en_dir: EncryptionDirection,
) -> copy::TimedCopyBidirectionalResult
where
    Upstream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    Downstream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    counter!("stream.io_copies").increment(1);
    gauge!("stream.current_io_copies").increment(1.);
    defer!(gauge!("stream.current_io_copies").decrement(1.));
    match payload_crypto {
        Some(crypto) => {
            match en_dir {
                EncryptionDirection::Encrypt => {
                    // Establish encrypted stream
                    let (r, w) = tokio::io::split(upstream);
                    let (r, w) = same_key_nonce_ciphertext(crypto.key(), r, w);
                    let upstream = tokio_chacha20::stream::DuplexStream::new(r, w);
                    copy::timed_copy_bidirectional(downstream, upstream, speed_limiter).await
                }
                EncryptionDirection::Decrypt => {
                    // Establish encrypted stream
                    let (r, w) = tokio::io::split(downstream);
                    let (r, w) = same_key_nonce_ciphertext(crypto.key(), r, w);
                    let downstream = tokio_chacha20::stream::DuplexStream::new(r, w);
                    copy::timed_copy_bidirectional(downstream, upstream, speed_limiter).await
                }
            }
        }
        None => copy::timed_copy_bidirectional(downstream, upstream, speed_limiter).await,
    }
}

fn get_log_from_copy_result(
    conn_context: ConnContext,
    result: copy::TimedCopyBidirectionalResult,
) -> (StreamLog, Result<(), copy::CopyBiError>) {
    let BytesCopied {
        a_to_b: bytes_uplink,
        b_to_a: bytes_downlink,
    } = result.amounts;

    // The `stream.up.bytes`/`stream.dn.bytes` series is published live by
    // `BytePublishingStream` as each chunk is written, so a long-lived
    // session reports its bytes while it runs. These sums are the completion
    // log's own figure, not a second publish of the same counter.
    let timing = Timing {
        start: conn_context.start,
        end: result.end,
    };
    let log = StreamLog {
        timing,
        bytes_uplink,
        bytes_downlink,
        upstream_addr: conn_context.upstream_remote,
        upstream_sock_addr: conn_context.upstream_remote_sock,
        downstream_addr: conn_context.downstream_remote,
    };

    (log, result.io_result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// `a_to_b` on the access-server copy is client-to-server (uplink) and
    /// `b_to_a` is server-to-client (downlink); swapping them mislabels every
    /// session record.
    #[tokio::test]
    async fn access_server_copy_reports_uplink_and_downlink_separately() {
        let (downstream, mut downstream_peer) = tokio::io::duplex(64);
        let (upstream, mut upstream_peer) = tokio::io::duplex(64);

        // 6 bytes client -> server (uplink), 3 bytes server -> client (downlink).
        downstream_peer.write_all(b"uplink").await.unwrap();
        downstream_peer.shutdown().await.unwrap();
        upstream_peer.write_all(b"dnl").await.unwrap();
        upstream_peer.shutdown().await.unwrap();

        let (_actor, retention) = crate::lifecycle::retention::RetentionActor::new();
        let copy = CopyBidirectional {
            downstream,
            upstream,
            payload_crypto: None,
            speed_limiter: async_speed_limit::Limiter::new(f64::INFINITY),
            conn_context: ConnContext {
                start: (Instant::now(), SystemTime::now()),
                upstream_remote: "tcp://127.0.0.1:1".parse().unwrap(),
                upstream_remote_sock: "127.0.0.1:1".parse().unwrap(),
                downstream_remote: None,
                downstream_local: Arc::from("local"),
                upstream_local: None,
                session_table: None,
                destination: None,
            },
            retention,
        };
        let (finished, result) = copy.serve_as_access_server().await;
        result.unwrap();
        assert_eq!(
            finished.bytes_uplink, 6,
            "client->server bytes must be reported as uplink"
        );
        assert_eq!(
            finished.bytes_downlink, 3,
            "server->client bytes must be reported as downlink"
        );
    }

    fn access_server_copy(
        downstream: tokio::io::DuplexStream,
        upstream: tokio::io::DuplexStream,
    ) -> CopyBidirectional<tokio::io::DuplexStream, tokio::io::DuplexStream> {
        let (_actor, retention) = crate::lifecycle::retention::RetentionActor::new();
        CopyBidirectional {
            downstream,
            upstream,
            payload_crypto: None,
            speed_limiter: async_speed_limit::Limiter::new(f64::INFINITY),
            conn_context: ConnContext {
                start: (Instant::now(), SystemTime::now()),
                upstream_remote: "tcp://127.0.0.1:1".parse().unwrap(),
                upstream_remote_sock: "127.0.0.1:1".parse().unwrap(),
                downstream_remote: None,
                downstream_local: Arc::from("local"),
                upstream_local: None,
                session_table: None,
                destination: None,
            },
            retention,
        }
    }

    /// A stream that is still transferring must publish the bytes it has
    /// moved *now*, not only when it closes. A counter that reads zero until
    /// end is blind to exactly the long-lived sessions the product exists
    /// for, so this drives bytes in both directions, holds the stream open,
    /// and reads the byte series while the relay is still running.
    #[test]
    fn a_live_stream_publishes_bytes_before_it_closes() {
        let recorder = crate::test_metrics::LiveCounterRecorder::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                let (mut client, downstream) = tokio::io::duplex(64);
                let (upstream, mut server) = tokio::io::duplex(64);
                let mut serving = tokio::task::JoinSet::new();
                serving.spawn(access_server_copy(downstream, upstream).serve_as_access_server());

                // 12 bytes client -> server (uplink), 8 bytes server -> client
                // (downlink), with the stream left open in between.
                client.write_all(b"uplink-bytes").await.unwrap();
                let mut uplink = [0u8; 12];
                server.read_exact(&mut uplink).await.unwrap();
                server.write_all(b"downlink").await.unwrap();
                let mut downlink = [0u8; 8];
                client.read_exact(&mut downlink).await.unwrap();

                assert!(
                    serving.try_join_next().is_none(),
                    "the stream must still be open for this reading to mean anything"
                );
                assert_eq!(
                    recorder.counter_value("stream.up.bytes"),
                    12,
                    "a live stream must publish its uplink bytes as they move"
                );
                assert_eq!(
                    recorder.counter_value("stream.dn.bytes"),
                    8,
                    "a live stream must publish its downlink bytes as they move"
                );

                drop(client);
                drop(server);
                serving.join_next().await.unwrap().unwrap().1.unwrap();
            });
        });
    }
}
