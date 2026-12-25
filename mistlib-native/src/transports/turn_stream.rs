//! TURN over TCP and TLS (RFC 8656 §3.1) for networks that block UDP.
//!
//! Only the connection to the TURN server is a stream; the server still relays
//! over UDP. The TURN client of webrtc-rs sends and receives datagrams, so
//! [`TurnStream`] presents the stream to it as a `Conn`.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_native_tls::{native_tls, TlsConnector};
use util::{Conn, Error, Result};
use webrtc::ice::agent::agent_gather::{set_turn_stream_dialer, TurnStreamFuture};
use webrtc::ice::url::{SchemeType, Url};

/// TCP connect, proxy handshake and TLS handshake together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages waiting for the stream. Beyond it they are dropped, as a UDP
/// socket would, so that congestion control above sees the congestion.
const SEND_QUEUE: usize = 512;

/// Lets ICE agents use `transport=tcp` TURN URLs. Repeated calls do nothing.
pub(super) fn install() {
    set_turn_stream_dialer(dial);
}

fn dial(url: Url) -> TurnStreamFuture {
    Box::pin(async move {
        let connect = async {
            let tcp = crate::proxy::connect(true, &url.host, url.port).await?;
            let tls = match url.scheme {
                SchemeType::Turns => Some(native_tls::TlsConnector::new().map_err(tls_error)?),
                _ => None,
            };
            open(tcp, &url.host, tls).await
        };
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        Ok(Arc::new(stream) as Arc<dyn Conn + Send + Sync>)
    })
}

fn tls_error(error: native_tls::Error) -> io::Error {
    io::Error::other(format!("TLS: {error}"))
}

/// With `tls`, the server certificate must be valid for `host`.
pub(super) async fn open(
    tcp: tokio::net::TcpStream,
    host: &str,
    tls: Option<native_tls::TlsConnector>,
) -> io::Result<TurnStream> {
    tcp.set_nodelay(true)?;
    let (local, remote) = (tcp.local_addr()?, tcp.peer_addr()?);
    Ok(match tls {
        Some(tls) => {
            let tls = TlsConnector::from(tls)
                .connect(host, tcp)
                .await
                .map_err(tls_error)?;
            TurnStream::new(tls, local, remote)
        }
        None => TurnStream::new(tcp, local, remote),
    })
}

pub(super) struct TurnStream {
    local: SocketAddr,
    /// The peer of the TCP connection, which is the proxy if there is one. The
    /// TURN client only uses it as a label for the server.
    remote: SocketAddr,
    reader: Mutex<Reader>,
    outgoing: mpsc::Sender<Bytes>,
    /// Writing in a task keeps messages whole when a caller drops `send_to`.
    writer: JoinHandle<()>,
}

struct Reader {
    stream: Box<dyn AsyncRead + Send + Unpin>,
    buffer: BytesMut,
}

impl TurnStream {
    fn new(
        stream: impl AsyncRead + AsyncWrite + Send + 'static,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Self {
        let (read, mut write) = tokio::io::split(stream);
        let (outgoing, mut queue) = mpsc::channel::<Bytes>(SEND_QUEUE);
        let writer = tokio::spawn(async move {
            while let Some(message) = queue.recv().await {
                let sent = async {
                    write.write_all(&message).await?;
                    write.flush().await
                };
                if let Err(error) = sent.await {
                    tracing::debug!("TURN stream closed: {error}");
                    return;
                }
            }
        });
        Self {
            local,
            remote,
            reader: Mutex::new(Reader {
                stream: Box::new(read),
                buffer: BytesMut::new(),
            }),
            outgoing,
            writer,
        }
    }
}

impl Drop for TurnStream {
    fn drop(&mut self) {
        self.writer.abort();
    }
}

/// Length of the message at the start of `buffer` and of its padding, once the
/// header is complete (RFC 8656 §12.5: ChannelData is padded on streams).
fn message_length(buffer: &[u8]) -> io::Result<Option<(usize, usize)>> {
    let Some(header) = buffer.first_chunk::<4>() else {
        return Ok(None);
    };
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    match header[0] >> 6 {
        0 => Ok(Some((20 + length, 0))),
        1 => Ok(Some((4 + length, length.wrapping_neg() % 4))),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a STUN or ChannelData message",
        )),
    }
}

impl Reader {
    /// Cancel safe: a partial message stays in the buffer.
    async fn next(&mut self) -> io::Result<BytesMut> {
        loop {
            if let Some((message, padding)) = message_length(&self.buffer)? {
                if self.buffer.len() >= message + padding {
                    let mut frame = self.buffer.split_to(message + padding);
                    frame.truncate(message);
                    return Ok(frame);
                }
            }
            if self.stream.read_buf(&mut self.buffer).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }
}

#[async_trait]
impl Conn for TurnStream {
    async fn connect(&self, _: SocketAddr) -> Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        Ok(self.recv_from(buf).await?.0)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        let frame = self.reader.lock().await.next().await?;
        let target = buf.get_mut(..frame.len()).ok_or(Error::ErrBufferShort)?;
        target.copy_from_slice(&frame);
        Ok((frame.len(), self.remote))
    }

    async fn send(&self, buf: &[u8]) -> Result<usize> {
        self.send_to(buf, self.remote).await
    }

    async fn send_to(&self, buf: &[u8], _: SocketAddr) -> Result<usize> {
        let mut message = BytesMut::from(buf);
        message.resize(buf.len().next_multiple_of(4), 0);
        match self.outgoing.try_send(message.freeze()) {
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(io::Error::from(io::ErrorKind::BrokenPipe).into())
            }
            _ => Ok(buf.len()),
        }
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.remote)
    }

    async fn close(&self) -> Result<()> {
        self.writer.abort();
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(io: tokio::io::DuplexStream) -> TurnStream {
        let addr = SocketAddr::from(([127, 0, 0, 1], 3478));
        TurnStream::new(io, addr, addr)
    }

    #[tokio::test]
    async fn splits_the_stream_into_messages_at_any_boundary() {
        let (near, mut far) = tokio::io::duplex(1024);
        let turn = stream(near);
        let mut stun = vec![0u8; 28];
        stun[3] = 8;
        let channel_data = [0x40, 0, 0, 5, 1, 2, 3, 4, 5];
        let wire = [&stun[..], &channel_data, &[0; 3], &stun].concat();
        tokio::spawn(async move {
            for byte in wire {
                far.write_all(&[byte]).await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        let mut buffer = [0; 64];
        for expected in [&stun[..], &channel_data, &stun] {
            let (length, _) = turn.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..length], expected);
        }
        // The far end is gone.
        assert!(turn.recv_from(&mut buffer).await.is_err());
    }

    #[tokio::test]
    async fn pads_outgoing_channel_data_and_never_blocks() {
        let (near, mut far) = tokio::io::duplex(8);
        let turn = stream(near);
        assert_eq!(turn.send(&[0x40, 0, 0, 1, 9]).await.unwrap(), 5);
        let mut message = [0xff; 8];
        far.read_exact(&mut message).await.unwrap();
        assert_eq!(message, [0x40, 0, 0, 1, 9, 0, 0, 0]);

        for _ in 0..SEND_QUEUE * 2 {
            turn.send(&[0x40, 0, 0, 0]).await.unwrap();
        }
        drop(far);
        let closed = async {
            while turn.send(&[0x40, 0, 0, 0]).await.is_ok() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .expect("sending on a closed stream must fail");
    }

    #[tokio::test]
    async fn rejects_bytes_that_are_not_turn() {
        let (near, mut far) = tokio::io::duplex(64);
        far.write_all(b"\xff\xff\xff\xff").await.unwrap();
        assert!(stream(near).recv(&mut [0; 64]).await.is_err());
    }
}
