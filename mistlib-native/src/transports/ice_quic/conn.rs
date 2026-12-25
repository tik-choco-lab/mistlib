//! The connection a link runs on: QUIC, or QMux over TCP/TLS (SPEC-28).
//!
//! Both offer the same streams and datagrams, so [`super::link`] and media have
//! one implementation. They differ where the transport does:
//!
//! | | QUIC | QMux |
//! | --- | --- | --- |
//! | Loss on one stream | delays that stream | delays everything behind it |
//! | Datagram once sent | may be lost, reordered | arrives, in order, possibly late |
//! | Waiting datagrams | oldest dropped at 1 MiB | dropped by age and count |
//! | Largest datagram | path MTU | one QMux record (16 KiB) |

#[cfg(feature = "qmux")]
use std::sync::Arc;

use bytes::Bytes;

use super::IceQuicError;
#[cfg(feature = "qmux")]
use super::{qmux::QmuxConnection, IceQuicStats};
#[cfg(feature = "qmux")]
use web_transport_trait::{RecvStream as _, SendStream as _, Session as _};

/// Most stream data handed to a QMux session at once.
#[cfg(feature = "qmux")]
const QMUX_WRITE: usize = 16 * 1024;

#[derive(Clone)]
pub(super) enum Connection {
    Quic(quinn::Connection),
    #[cfg(feature = "qmux")]
    Qmux(Arc<QmuxConnection>),
}

/// Why a connection ended.
#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum CloseReason {
    #[error(transparent)]
    Quic(#[from] quinn::ConnectionError),
    #[cfg(feature = "qmux")]
    #[error("QMux: {0}")]
    Qmux(#[from] qmux::Error),
}

impl CloseReason {
    /// The peer closed with this application code.
    pub(super) fn application_code(&self) -> Option<u64> {
        match self {
            Self::Quic(quinn::ConnectionError::ApplicationClosed(close)) => {
                Some(close.error_code.into_inner())
            }
            Self::Quic(_) => None,
            #[cfg(feature = "qmux")]
            Self::Qmux(qmux::Error::ConnectionClosed { code, .. }) => Some(code.into_inner()),
            #[cfg(feature = "qmux")]
            Self::Qmux(_) => None,
        }
    }

    pub(super) fn is_local(&self) -> bool {
        matches!(self, Self::Quic(quinn::ConnectionError::LocallyClosed))
    }
}

pub(super) enum SendStream {
    Quic(quinn::SendStream),
    #[cfg(feature = "qmux")]
    Qmux(qmux::SendStream, Arc<super::qmux::IoStats>),
}

pub(super) enum RecvStream {
    Quic(quinn::RecvStream),
    #[cfg(feature = "qmux")]
    Qmux(qmux::RecvStream),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ReadError {
    #[error("connection lost")]
    ConnectionLost,
    #[error("message too long")]
    TooLong,
    #[error("{0}")]
    Stream(String),
}

impl Connection {
    pub(super) async fn open_uni(&self) -> Result<SendStream, IceQuicError> {
        Ok(match self {
            Self::Quic(conn) => SendStream::Quic(conn.open_uni().await.map_err(CloseReason::from)?),
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => {
                let stream = conn.session.open_uni().await.map_err(CloseReason::from)?;
                SendStream::Qmux(stream, conn.io.clone())
            }
        })
    }

    pub(super) async fn accept_uni(&self) -> Result<RecvStream, IceQuicError> {
        Ok(match self {
            Self::Quic(conn) => {
                RecvStream::Quic(conn.accept_uni().await.map_err(CloseReason::from)?)
            }
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => {
                RecvStream::Qmux(conn.session.accept_uni().await.map_err(CloseReason::from)?)
            }
        })
    }

    /// Never waits; a datagram the connection cannot send soon is dropped.
    pub(super) fn send_datagram(&self, data: Bytes) -> Result<(), IceQuicError> {
        match self {
            Self::Quic(conn) => conn.send_datagram(data).map_err(|error| match error {
                quinn::SendDatagramError::ConnectionLost(error) => CloseReason::from(error).into(),
                // The caller checked the size; the path MTU shrank since.
                _ => IceQuicError::DatagramUnsupported,
            }),
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => {
                conn.send_datagram(data);
                Ok(())
            }
        }
    }

    pub(super) async fn read_datagram(&self) -> Result<Bytes, CloseReason> {
        Ok(match self {
            Self::Quic(conn) => conn.read_datagram().await?,
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => conn.session.recv_datagram().await?,
        })
    }

    pub(super) fn max_datagram_size(&self) -> Option<usize> {
        match self {
            Self::Quic(conn) => conn.max_datagram_size(),
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => Some(conn.session.max_datagram_size()).filter(|max| *max > 0),
        }
    }

    pub(super) fn close(&self, code: u32, reason: &'static [u8]) {
        match self {
            Self::Quic(conn) => conn.close(code.into(), reason),
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => conn.session.close(code, &String::from_utf8_lossy(reason)),
        }
    }

    pub(super) async fn closed(&self) -> CloseReason {
        match self {
            Self::Quic(conn) => conn.closed().await.into(),
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => conn.session.closed().await.into(),
        }
    }

    pub(super) fn close_reason(&self) -> Option<CloseReason> {
        match self {
            Self::Quic(conn) => conn.close_reason().map(CloseReason::from),
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => {
                futures::FutureExt::now_or_never(conn.session.closed()).map(CloseReason::from)
            }
        }
    }

    pub(super) fn id(&self) -> usize {
        match self {
            Self::Quic(conn) => conn.stable_id(),
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => conn.id(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn stats(&self) -> super::IceQuicStats {
        match self {
            Self::Quic(conn) => {
                let stats = conn.stats();
                super::IceQuicStats {
                    rtt: stats.path.rtt,
                    cwnd: stats.path.cwnd,
                    sent_packets: stats.path.sent_packets,
                    lost_packets: stats.path.lost_packets,
                    lost_bytes: stats.path.lost_bytes,
                    congestion_events: stats.path.congestion_events,
                    bytes_sent: stats.udp_tx.bytes,
                    bytes_received: stats.udp_rx.bytes,
                }
            }
            #[cfg(feature = "qmux")]
            Self::Qmux(conn) => {
                let (bytes_sent, bytes_received) = conn.io.bytes();
                IceQuicStats {
                    rtt: web_transport_trait::Stats::rtt(&conn.session.stats()).unwrap_or_default(),
                    bytes_sent,
                    bytes_received,
                    ..Default::default()
                }
            }
        }
    }
}

impl SendStream {
    pub(super) fn set_priority(&mut self, priority: i32) -> Result<(), IceQuicError> {
        match self {
            Self::Quic(stream) => stream
                .set_priority(priority)
                .map_err(|_| IceQuicError::Closed),
            #[cfg(feature = "qmux")]
            Self::Qmux(stream, _) => {
                stream.set_priority(priority);
                Ok(())
            }
        }
    }

    pub(super) async fn write_all(
        &mut self,
        chunks: impl IntoIterator<Item = Bytes>,
    ) -> Result<(), IceQuicError> {
        match self {
            Self::Quic(stream) => {
                let mut chunks: Vec<Bytes> = chunks.into_iter().collect();
                Ok(stream.write_all_chunks(&mut chunks).await?)
            }
            #[cfg(feature = "qmux")]
            Self::Qmux(stream, io) => {
                // The session writes all it was given before it looks for a
                // datagram, so give it little while the socket is full.
                for mut chunk in chunks {
                    while !chunk.is_empty() {
                        let part = chunk.split_to(chunk.len().min(QMUX_WRITE));
                        io.writable().await;
                        stream.write_chunk(part).await.map_err(CloseReason::from)?;
                    }
                }
                Ok(())
            }
        }
    }

    pub(super) fn finish(&mut self) -> Result<(), IceQuicError> {
        match self {
            Self::Quic(stream) => stream.finish().map_err(|_| IceQuicError::Closed),
            #[cfg(feature = "qmux")]
            Self::Qmux(stream, _) => stream.finish().map_err(|e| CloseReason::from(e).into()),
        }
    }
}

impl RecvStream {
    pub(super) async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ReadError> {
        match self {
            Self::Quic(stream) => stream.read_exact(buf).await.map_err(|error| match error {
                quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(_)) => {
                    ReadError::ConnectionLost
                }
                other => ReadError::Stream(other.to_string()),
            }),
            #[cfg(feature = "qmux")]
            Self::Qmux(stream) => {
                let mut filled = 0;
                while filled < buf.len() {
                    match stream.read(&mut buf[filled..]).await {
                        Ok(Some(read)) => filled += read,
                        Ok(None) => return Err(ReadError::Stream("finished early".into())),
                        Err(error) => return Err(qmux_read_error(error)),
                    }
                }
                Ok(())
            }
        }
    }

    pub(super) async fn read_to_end(&mut self, max: usize) -> Result<Bytes, ReadError> {
        match self {
            Self::Quic(stream) => match stream.read_to_end(max).await {
                Ok(data) => Ok(data.into()),
                Err(quinn::ReadToEndError::TooLong) => Err(ReadError::TooLong),
                Err(quinn::ReadToEndError::Read(quinn::ReadError::ConnectionLost(_))) => {
                    Err(ReadError::ConnectionLost)
                }
                Err(error) => Err(ReadError::Stream(error.to_string())),
            },
            #[cfg(feature = "qmux")]
            Self::Qmux(stream) => {
                let mut data = bytes::BytesMut::new();
                while let Some(chunk) = stream
                    .read_chunk(usize::MAX)
                    .await
                    .map_err(qmux_read_error)?
                {
                    if data.len() + chunk.len() > max {
                        return Err(ReadError::TooLong);
                    }
                    data.extend_from_slice(&chunk);
                }
                Ok(data.freeze())
            }
        }
    }
}

#[cfg(feature = "qmux")]
fn qmux_read_error(error: qmux::Error) -> ReadError {
    match error {
        qmux::Error::StreamReset(_) | qmux::Error::StreamStop(_) | qmux::Error::StreamClosed => {
            ReadError::Stream(error.to_string())
        }
        _ => ReadError::ConnectionLost,
    }
}
