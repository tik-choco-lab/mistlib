//! A connected ICE+QUIC link: send/receive per [`DeliveryMethod`], state,
//! stats, close.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use mistlib_core::types::DeliveryMethod;
use tokio::sync::{mpsc, oneshot, watch};
use webrtc::ice::agent::Agent;
use webrtc::ice::state::ConnectionState as IceConnectionState;

use super::media::{Control, Reassembly, CHUNK, MAX_RTP};
use super::{close_code, IceQuicError, IceQuicState, CONTROL_STREAM_PRIORITY};
use crate::transports::media_packet::TrackDescriptor;

/// First byte of the bidirectional (ordered) stream.
pub(super) const STREAM_ORDERED: u8 = 0x00;
/// First byte of a per-message unidirectional stream.
const STREAM_MESSAGE: u8 = 0x01;
/// First byte of a media track announcement stream (unidirectional): the
/// announcement payload follows up to FIN (KR 2.5, see `peers.rs`).
const STREAM_MEDIA_ANNOUNCE: u8 = 0x02;
/// First byte of a datagram.
const DATAGRAM_UNRELIABLE: u8 = 0x00;
const DATAGRAM_UNRELIABLE_ORDERED: u8 = 0x01;
/// Media datagram: `[0x02][track number][marshaled RTP packet]`.
const DATAGRAM_MEDIA: u8 = 0x02;
const STREAM_MEDIA_CONTROL: u8 = 0x03;
const DATAGRAM_RTP: u8 = 0x03;
const DATAGRAM_FRAGMENT: u8 = 0x04;
/// Largest media announcement accepted.
const MAX_MEDIA_ANNOUNCE: usize = 4096;
/// Media items queued for the consumer; media datagrams beyond it are
/// dropped (late audio is useless), announcements wait.
const MEDIA_CAPACITY: usize = 1024;
const ORDERED_FRAME_HEADER: usize = 4;

/// Received messages queued for the consumer. The readers wait when it is
/// full, so a slow consumer turns into QUIC flow control (streams) or
/// datagram drops in quinn's receive buffer, never unbounded memory.
const INCOMING_CAPACITY: usize = 1024;
/// Ordered frames queued for the stream writer.
const ORDERED_QUEUE: usize = 64;
/// How long teardown waits for CONNECTION_CLOSE to leave before ICE closes.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// One received message.
pub(crate) type Incoming = (DeliveryMethod, Bytes);

/// One received media item (RTP over QUIC DATAGRAM, KR 2.5).
#[derive(Debug)]
pub(super) enum MediaIncoming {
    /// A track announcement (opaque to the link).
    Announce(Bytes),
    /// A marshaled RTP packet of the announced track number `track`.
    Packet {
        track: u32,
        rtp: Bytes,
    },
    Control(Control),
}

/// Reserve the end frame's queue slot when announcing, so removal is synchronous
/// with audience changes even when the control writer is under backpressure.
pub(super) struct Publication {
    pub no: u32,
    pub(super) kind: String,
    end: Option<(mpsc::OwnedPermit<Bytes>, Bytes)>,
}

impl Publication {
    pub(super) fn end(self) {
        if let Some((permit, frame)) = self.end {
            permit.send(frame);
        }
    }
}

type OrderedJob = (Bytes, oneshot::Sender<Result<(), IceQuicError>>);

/// A snapshot of quinn's connection statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct IceQuicStats {
    /// Smoothed RTT.
    pub rtt: Duration,
    /// Congestion window, bytes.
    pub cwnd: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub lost_bytes: u64,
    pub congestion_events: u64,
    /// UDP payload bytes handed to / received from ICE (QUIC packets,
    /// excluding ICE's own STUN).
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

/// What [`super::connect`] hands over once QUIC and the ordered stream are
/// up.
pub(super) struct LinkParts {
    pub agent: Arc<Agent>,
    pub endpoint: quinn::Endpoint,
    pub conn: quinn::Connection,
    pub ordered_send: quinn::SendStream,
    pub ordered_recv: quinn::RecvStream,
    pub max_message_bytes: usize,
    pub media_v2: bool,
    pub state: watch::Sender<IceQuicState>,
    pub ice_state: watch::Receiver<IceConnectionState>,
}

/// Shared between the handle and the background tasks.
struct Shared {
    media_v2: bool,
    control_received: AtomicBool,
    conn: quinn::Connection,
    endpoint: quinn::Endpoint,
    /// Taken by whichever teardown runs first.
    agent: StdMutex<Option<Arc<Agent>>>,
    state: watch::Sender<IceQuicState>,
}

impl Shared {
    /// Close the connection, recording `state` unless a terminal state was
    /// already recorded.
    fn close(&self, code: u32, state: IceQuicState, reason: &'static [u8]) {
        record_end(&self.state, state);
        self.conn.close(code.into(), reason);
    }

    fn protocol_violation(&self, what: &str) {
        tracing::warn!(what, "ICE+QUIC: peer violated the link protocol; closing");
        self.close(
            close_code::PROTOCOL_VIOLATION,
            IceQuicState::Failed,
            b"protocol violation",
        );
    }

    /// Let CONNECTION_CLOSE drain through ICE, then close the ICE agent.
    async fn teardown(&self) {
        let drained = self.endpoint.wait_idle();
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, drained).await;
        let agent = self.agent.lock().expect("agent mutex poisoned").take();
        if let Some(agent) = agent {
            if let Err(error) = agent.close().await {
                tracing::debug!(%error, "ICE+QUIC: ICE agent close");
            }
        }
    }
}

/// Record the first terminal state; later ones (e.g. the connection-end
/// watcher after a local close) do not overwrite it.
fn record_end(state: &watch::Sender<IceQuicState>, end: IceQuicState) {
    state.send_if_modified(|current| {
        let open = matches!(current, IceQuicState::Connecting | IceQuicState::Connected);
        if open {
            *current = end;
        }
        open
    });
}

/// The state a connection end maps to, for an end we did not initiate.
fn terminal_state(error: &quinn::ConnectionError) -> IceQuicState {
    match error {
        quinn::ConnectionError::ApplicationClosed(close)
            if close.error_code == close_code::NORMAL.into() =>
        {
            IceQuicState::Disconnected
        }
        quinn::ConnectionError::LocallyClosed => IceQuicState::Disconnected,
        _ => IceQuicState::Failed,
    }
}

/// A connected ICE+QUIC link.
///
/// Dropping it closes the connection normally (the peer sees
/// `Disconnected`); [`Self::close`] does the same and also waits for the
/// close to drain and ICE to shut down.
pub(crate) struct IceQuicLink {
    shared: Arc<Shared>,
    ordered: mpsc::Sender<OrderedJob>,
    ordered_seq: AtomicU16,
    packet_id: AtomicU32,
    media_controls: mpsc::Sender<Bytes>,
    max_message_bytes: usize,
    incoming: StdMutex<Option<mpsc::Receiver<Incoming>>>,
    media: StdMutex<Option<mpsc::Receiver<MediaIncoming>>>,
}

impl IceQuicLink {
    pub(super) fn start(parts: LinkParts) -> Self {
        let LinkParts {
            agent,
            endpoint,
            conn,
            ordered_send,
            ordered_recv,
            max_message_bytes,
            media_v2,
            state,
            mut ice_state,
        } = parts;
        state.send_replace(IceQuicState::Connected);
        let shared = Arc::new(Shared {
            media_v2,
            control_received: AtomicBool::new(false),
            conn: conn.clone(),
            endpoint,
            agent: StdMutex::new(Some(agent)),
            state,
        });
        let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_CAPACITY);
        let (media_tx, media_rx) = mpsc::channel(MEDIA_CAPACITY);

        // Connection end: record the state, then release ICE.
        let watcher = shared.clone();
        tokio::spawn(async move {
            let error = super::diagnostics::watch_close(&watcher.conn).await;
            tracing::debug!(%error, "ICE+QUIC: connection closed");
            record_end(&watcher.state, terminal_state(&error));
            watcher.teardown().await;
        });

        // ICE failure under a live connection (backstop; QUIC idle timeout
        // normally fires first).
        let ice_watch = shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = ice_state.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        if *ice_state.borrow_and_update() == IceConnectionState::Failed {
                            ice_watch.close(
                                close_code::ICE_FAILED,
                                IceQuicState::Failed,
                                b"ICE failed",
                            );
                            return;
                        }
                    }
                    _ = ice_watch.conn.closed() => return,
                }
            }
        });

        tokio::spawn(read_ordered(
            shared.clone(),
            ordered_recv,
            max_message_bytes,
            incoming_tx.clone(),
        ));
        tokio::spawn(accept_messages(
            shared.clone(),
            max_message_bytes,
            incoming_tx.clone(),
            media_tx.clone(),
        ));
        tokio::spawn(read_datagrams(shared.clone(), incoming_tx, media_tx));

        let (ordered, jobs) = mpsc::channel(ORDERED_QUEUE);
        tokio::spawn(write_ordered(ordered_send, jobs));

        let (media_controls, controls) = mpsc::channel(2 * super::media::MAX_TRACKS + 1);
        tokio::spawn(write_media_controls(shared.clone(), controls));
        Self {
            shared,
            packet_id: AtomicU32::new(0),
            media_controls,
            ordered,
            ordered_seq: AtomicU16::new(0),
            max_message_bytes,
            incoming: StdMutex::new(Some(incoming_rx)),
            media: StdMutex::new(Some(media_rx)),
        }
    }

    /// The media receive side (announcements and RTP datagrams). Returns
    /// `None` after the first call.
    pub(super) fn take_media_receiver(&self) -> Option<mpsc::Receiver<MediaIncoming>> {
        self.media.lock().expect("media mutex poisoned").take()
    }

    pub(super) fn media_v2(&self) -> bool {
        self.shared.media_v2
    }

    fn queue_media_control(&self, data: Vec<u8>) -> Result<(), IceQuicError> {
        if data.len() > MAX_MEDIA_ANNOUNCE {
            return Err(IceQuicError::TooLarge {
                method: DeliveryMethod::ReliableOrdered,
                size: data.len(),
                limit: MAX_MEDIA_ANNOUNCE,
            });
        }
        self.media_controls
            .try_send(data.into())
            .map_err(|error| match error {
                mpsc::error::TrySendError::Closed(_) => self.closed_error(),
                mpsc::error::TrySendError::Full(_) => IceQuicError::MediaControlBusy,
            })
    }

    pub(super) fn announce(&self, desc: TrackDescriptor) -> Result<Publication, IceQuicError> {
        let no = desc.no;
        let kind = desc.kind.clone();
        let end = if self.media_v2() {
            let permit = self
                .media_controls
                .clone()
                .try_reserve_owned()
                .map_err(|error| match error {
                    mpsc::error::TrySendError::Closed(_) => self.closed_error(),
                    mpsc::error::TrySendError::Full(_) => IceQuicError::MediaControlBusy,
                })?;
            let frame = serde_json::to_vec(&Control::End(no))
                .map_err(|e| IceQuicError::Signal(e.to_string()))?;
            self.control(&Control::Announce(desc))?;
            Some((permit, frame.into()))
        } else {
            self.queue_media_control(
                serde_json::to_vec(&desc).map_err(|e| IceQuicError::Signal(e.to_string()))?,
            )?;
            None
        };
        Ok(Publication { no, kind, end })
    }

    pub(super) fn control(&self, control: &Control) -> Result<(), IceQuicError> {
        if !self.media_v2() {
            return Err(IceQuicError::Signal("unnegotiated media control".into()));
        }
        self.queue_media_control(
            serde_json::to_vec(control).map_err(|e| IceQuicError::Signal(e.to_string()))?,
        )
    }

    pub(super) fn send_media(&self, track: u32, rtp: Bytes) -> Result<(), IceQuicError> {
        let method = DeliveryMethod::Unreliable;
        if !self.media_v2() {
            let no = u8::try_from(track)
                .map_err(|_| IceQuicError::Signal("invalid legacy track".into()))?;
            return self.send_datagram(method, &[DATAGRAM_MEDIA, no], rtp);
        }
        let max = self
            .shared
            .conn
            .max_datagram_size()
            .ok_or(IceQuicError::DatagramUnsupported)?;
        let mut header = [0u8; 11];
        header[1..5].copy_from_slice(&track.to_be_bytes());
        if rtp.len() <= max.saturating_sub(5) {
            header[0] = DATAGRAM_RTP;
            return self.send_datagram(method, &header[..5], rtp);
        }
        if rtp.len() > MAX_RTP {
            return Err(IceQuicError::TooLarge {
                method,
                size: rtp.len(),
                limit: MAX_RTP,
            });
        }
        header[0] = DATAGRAM_FRAGMENT;
        let packet = self.packet_id.fetch_add(1, Ordering::Relaxed);
        header[5..9].copy_from_slice(&packet.to_be_bytes());
        header[10] = rtp.len().div_ceil(CHUNK) as u8;
        for (index, offset) in (0..rtp.len()).step_by(CHUNK).enumerate() {
            header[9] = index as u8;
            self.send_datagram(
                method,
                &header,
                rtp.slice(offset..(offset + CHUNK).min(rtp.len())),
            )?;
        }
        Ok(())
    }

    /// The receive side. Yields every message the peer sent, tagged with the
    /// method it was sent with, and ends (`None`) when the connection ends.
    /// Returns `None` after the first call.
    pub(crate) fn take_receiver(&self) -> Option<mpsc::Receiver<Incoming>> {
        let mut incoming = self.incoming.lock().expect("incoming mutex poisoned");
        incoming.take()
    }

    /// Send one message.
    ///
    /// Reliable methods return once the message is in quinn's send buffer
    /// (they wait for flow-control credit). Unreliable methods never wait.
    /// Cancelling the future never leaves a partial message on the wire: an
    /// ordered frame is either queued whole or not at all, and a per-message
    /// stream is written by its own task.
    pub(crate) async fn send(
        &self,
        method: DeliveryMethod,
        data: Bytes,
    ) -> Result<(), IceQuicError> {
        if let Some(error) = self.shared.conn.close_reason() {
            return Err(IceQuicError::Connection(error));
        }
        match method {
            DeliveryMethod::ReliableOrdered => {
                self.check_reliable(method, data.len())?;
                let (reply, done) = oneshot::channel();
                self.ordered
                    .reserve()
                    .await
                    .map_err(|_| self.closed_error())?
                    .send((data, reply));
                done.await.map_err(|_| self.closed_error())?
            }
            DeliveryMethod::ReliableUnordered => {
                self.check_reliable(method, data.len())?;
                let conn = self.shared.conn.clone();
                tokio::spawn(async move {
                    let mut stream = conn.open_uni().await?;
                    stream
                        .write_all_chunks(&mut [Bytes::from_static(&[STREAM_MESSAGE]), data])
                        .await?;
                    stream.finish().map_err(|_| IceQuicError::Closed)
                })
                .await
                .map_err(|_| IceQuicError::Closed)?
            }
            DeliveryMethod::Unreliable => self.send_datagram(method, &[DATAGRAM_UNRELIABLE], data),
            DeliveryMethod::UnreliableOrdered => {
                let seq = self.ordered_seq.fetch_add(1, Ordering::Relaxed);
                let [hi, lo] = seq.to_be_bytes();
                self.send_datagram(method, &[DATAGRAM_UNRELIABLE_ORDERED, hi, lo], data)
            }
        }
    }

    fn check_reliable(&self, method: DeliveryMethod, size: usize) -> Result<(), IceQuicError> {
        if size > self.max_message_bytes {
            return Err(IceQuicError::TooLarge {
                method,
                size,
                limit: self.max_message_bytes,
            });
        }
        Ok(())
    }

    fn closed_error(&self) -> IceQuicError {
        self.shared
            .conn
            .close_reason()
            .map_or(IceQuicError::Closed, IceQuicError::Connection)
    }

    fn send_datagram(
        &self,
        method: DeliveryMethod,
        header: &[u8],
        data: Bytes,
    ) -> Result<(), IceQuicError> {
        let max = self
            .shared
            .conn
            .max_datagram_size()
            .ok_or(IceQuicError::DatagramUnsupported)?;
        let limit = max.saturating_sub(header.len());
        if data.len() > limit {
            return Err(IceQuicError::TooLarge {
                method,
                size: data.len(),
                limit,
            });
        }
        let mut datagram = BytesMut::with_capacity(header.len() + data.len());
        datagram.put_slice(header);
        datagram.put_slice(&data);
        self.shared
            .conn
            .send_datagram(datagram.freeze())
            .map_err(|error| match error {
                quinn::SendDatagramError::ConnectionLost(error) => IceQuicError::Connection(error),
                quinn::SendDatagramError::TooLarge => IceQuicError::TooLarge {
                    method,
                    size: data.len(),
                    limit,
                },
                _ => IceQuicError::DatagramUnsupported,
            })
    }

    /// Largest payload [`Self::send`] accepts for `method`. Reliable methods:
    /// the negotiated `min(local, remote)` `max_message_bytes`. Datagram
    /// methods: the current QUIC DATAGRAM limit minus this link's header
    /// (`None` if the peer does not support DATAGRAM). The datagram limit
    /// follows the path MTU (fixed at the 1200-byte initial MTU while PMTU
    /// discovery is off).
    pub(crate) fn message_size_limit(&self, method: DeliveryMethod) -> Option<usize> {
        match method {
            DeliveryMethod::ReliableOrdered | DeliveryMethod::ReliableUnordered => {
                Some(self.max_message_bytes)
            }
            DeliveryMethod::Unreliable | DeliveryMethod::UnreliableOrdered => {
                self.max_datagram_payload(method)
            }
        }
    }

    /// See [`Self::message_size_limit`]; `None` for reliable methods.
    pub(crate) fn max_datagram_payload(&self, method: DeliveryMethod) -> Option<usize> {
        let header = match method {
            DeliveryMethod::Unreliable => 1,
            DeliveryMethod::UnreliableOrdered => 3,
            _ => return None,
        };
        self.shared
            .conn
            .max_datagram_size()
            .map(|max| max.saturating_sub(header))
    }

    /// Connection state. `Connected` while the link is up, then
    /// `Disconnected` (normal close by either side) or `Failed`.
    pub(crate) fn state(&self) -> watch::Receiver<IceQuicState> {
        self.shared.state.subscribe()
    }

    /// Process-local identifier for correlating congestion samples with peers.
    pub(super) fn connection_id(&self) -> usize {
        self.shared.conn.stable_id()
    }

    /// Why the connection ended, once it has.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn close_reason(&self) -> Option<quinn::ConnectionError> {
        self.shared.conn.close_reason()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn stats(&self) -> IceQuicStats {
        let stats = self.shared.conn.stats();
        IceQuicStats {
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

    /// Close normally and wait (bounded) for the close to reach the peer and
    /// ICE to shut down. Idempotent.
    pub(crate) async fn close(&self) {
        self.shared
            .close(close_code::NORMAL, IceQuicState::Disconnected, b"closed");
        self.shared.teardown().await;
    }
}

impl Drop for IceQuicLink {
    fn drop(&mut self) {
        // The connection-end watcher task finishes the teardown.
        self.shared
            .close(close_code::NORMAL, IceQuicState::Disconnected, b"closed");
    }
}

/// Writes ordered frames in queue order. A failed write ends the stream;
/// later jobs see the channel closed.
async fn write_ordered(mut stream: quinn::SendStream, mut jobs: mpsc::Receiver<OrderedJob>) {
    while let Some((data, reply)) = jobs.recv().await {
        // check_reliable bounds the size by a u32 limit.
        let header = Bytes::copy_from_slice(&(data.len() as u32).to_be_bytes());
        let result = stream.write_all_chunks(&mut [header, data]).await;
        let failed = result.is_err();
        let _ = reply.send(result.map_err(IceQuicError::from));
        if failed {
            return;
        }
    }
}

/// One writer preserves publication order and owns partial writes even if callers cancel.
async fn write_media_controls(shared: Arc<Shared>, mut jobs: mpsc::Receiver<Bytes>) {
    let write = async {
        let mut ordered = None;
        while let Some(data) = jobs.recv().await {
            if shared.media_v2 {
                if ordered.is_none() {
                    let mut stream = shared.conn.open_uni().await?;
                    stream
                        .set_priority(CONTROL_STREAM_PRIORITY)
                        .map_err(|_| IceQuicError::Closed)?;
                    stream.write_all(&[STREAM_MEDIA_CONTROL]).await?;
                    ordered = Some(stream);
                }
                let len = Bytes::copy_from_slice(&(data.len() as u16).to_be_bytes());
                ordered
                    .as_mut()
                    .unwrap()
                    .write_all_chunks(&mut [len, data])
                    .await?;
            } else {
                let mut stream = shared.conn.open_uni().await?;
                stream
                    .set_priority(CONTROL_STREAM_PRIORITY)
                    .map_err(|_| IceQuicError::Closed)?;
                stream
                    .write_all_chunks(&mut [Bytes::from_static(&[STREAM_MEDIA_ANNOUNCE]), data])
                    .await?;
                stream.finish().map_err(|_| IceQuicError::Closed)?;
            }
        }
        Ok::<(), IceQuicError>(())
    };
    if let Err(error) = write.await {
        if shared.conn.close_reason().is_none() {
            tracing::warn!(%error, "ICE+QUIC: media control write failed");
            shared.close(
                close_code::MEDIA_CONTROL_FAILED,
                IceQuicState::Failed,
                b"media control",
            );
        }
    }
}

async fn read_ordered(
    shared: Arc<Shared>,
    mut stream: quinn::RecvStream,
    max: usize,
    tx: mpsc::Sender<Incoming>,
) {
    loop {
        let mut header = [0; ORDERED_FRAME_HEADER];
        if let Err(error) = stream.read_exact(&mut header).await {
            return ordered_read_failed(&shared, error);
        }
        let len = u32::from_be_bytes(header) as usize;
        if len > max {
            return shared.protocol_violation("ordered frame above maxMessageBytes");
        }
        let mut data = vec![0; len];
        if let Err(error) = stream.read_exact(&mut data).await {
            return ordered_read_failed(&shared, error);
        }
        // A dropped receiver means nobody consumes; keep draining.
        let message = (DeliveryMethod::ReliableOrdered, Bytes::from(data));
        let _ = tx.send(message).await;
    }
}

fn ordered_read_failed(shared: &Shared, error: quinn::ReadExactError) {
    match error {
        quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(_)) => {}
        other => {
            tracing::debug!(error = %other, "ICE+QUIC: ordered stream ended");
            shared.protocol_violation("ordered stream ended or was reset");
        }
    }
}

async fn accept_messages(
    shared: Arc<Shared>,
    max: usize,
    tx: mpsc::Sender<Incoming>,
    media: mpsc::Sender<MediaIncoming>,
) {
    let mut readers = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = shared.conn.accept_uni() => {
                let Ok(stream) = accepted else { return };
                readers.spawn(read_message(shared.clone(), stream, max, tx.clone(), media.clone()));
            }
            Some(_) = readers.join_next(), if !readers.is_empty() => {}
        }
    }
}

/// One per-message stream: the tag byte, then the payload up to FIN.
/// Streams are read concurrently; a message never waits for another's FIN.
async fn read_message(
    shared: Arc<Shared>,
    mut stream: quinn::RecvStream,
    max: usize,
    tx: mpsc::Sender<Incoming>,
    media: mpsc::Sender<MediaIncoming>,
) {
    let mut tag = [0];
    match stream.read_exact(&mut tag).await {
        Ok(()) if tag[0] == STREAM_MESSAGE => {}
        Ok(()) if tag[0] == STREAM_MEDIA_CONTROL && shared.media_v2 => {
            if shared.control_received.swap(true, Ordering::Relaxed) {
                return shared.protocol_violation("duplicate media control stream");
            }
            loop {
                let mut len = [0; 2];
                if stream.read_exact(&mut len).await.is_err() {
                    break;
                }
                let len = usize::from(u16::from_be_bytes(len));
                if len > MAX_MEDIA_ANNOUNCE {
                    break;
                }
                let mut data = vec![0; len];
                if stream.read_exact(&mut data).await.is_err() {
                    break;
                }
                let Ok(control) = serde_json::from_slice(&data) else {
                    break;
                };
                if media.send(MediaIncoming::Control(control)).await.is_err() {
                    return;
                }
            }
            if shared.conn.close_reason().is_none() {
                shared.protocol_violation("invalid or closed media control stream");
            }
            return;
        }
        Ok(()) if tag[0] == STREAM_MEDIA_ANNOUNCE && !shared.media_v2 => {
            match stream.read_to_end(MAX_MEDIA_ANNOUNCE).await {
                Ok(data) => {
                    let _ = media.send(MediaIncoming::Announce(Bytes::from(data))).await;
                }
                Err(quinn::ReadToEndError::TooLong) => {
                    shared.protocol_violation("media announcement too long");
                }
                Err(error) => tracing::debug!(%error, "ICE+QUIC: media announcement failed"),
            }
            return;
        }
        Ok(()) => return shared.protocol_violation("unknown stream tag"),
        Err(quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(_))) => return,
        Err(error) => {
            tracing::debug!(%error, "ICE+QUIC: message stream ended before its tag");
            return;
        }
    }
    match stream.read_to_end(max).await {
        Ok(data) => {
            let message = (DeliveryMethod::ReliableUnordered, Bytes::from(data));
            let _ = tx.send(message).await;
        }
        Err(quinn::ReadToEndError::TooLong) => {
            shared.protocol_violation("message stream above maxMessageBytes");
        }
        Err(error) => {
            // Reset by the sender or connection loss: no message.
            tracing::debug!(%error, "ICE+QUIC: message stream failed");
        }
    }
}

async fn read_datagrams(
    shared: Arc<Shared>,
    tx: mpsc::Sender<Incoming>,
    media: mpsc::Sender<MediaIncoming>,
) {
    // Newest UnreliableOrdered sequence delivered.
    let mut newest: Option<u16> = None;
    let mut fragments = Reassembly::default();
    loop {
        fragments.expire(tokio::time::Instant::now());
        let datagram = if let Some(deadline) = fragments.deadline() {
            match tokio::time::timeout_at(deadline, shared.conn.read_datagram()).await {
                Ok(item) => item,
                Err(_) => {
                    fragments.expire(tokio::time::Instant::now());
                    continue;
                }
            }
        } else {
            shared.conn.read_datagram().await
        };
        let Ok(datagram) = datagram else { return };
        let message = match datagram.first() {
            Some(&DATAGRAM_FRAGMENT) if shared.media_v2 => {
                if let Some((track, rtp)) =
                    fragments.push(datagram.slice(1..), tokio::time::Instant::now())
                {
                    let _ = media.try_send(MediaIncoming::Packet { track, rtp });
                }
                continue;
            }
            Some(&DATAGRAM_RTP) if shared.media_v2 && datagram.len() >= 5 => {
                let track = u32::from_be_bytes(datagram[1..5].try_into().unwrap());
                let _ = media.try_send(MediaIncoming::Packet {
                    track,
                    rtp: datagram.slice(5..),
                });
                continue;
            }
            Some(&DATAGRAM_MEDIA) if !shared.media_v2 && datagram.len() >= 2 => {
                let packet = MediaIncoming::Packet {
                    track: u32::from(datagram[1]),
                    rtp: datagram.slice(2..),
                };
                // Never block the datagram reader on media.
                let _ = media.try_send(packet);
                continue;
            }
            Some(&DATAGRAM_UNRELIABLE) => (DeliveryMethod::Unreliable, datagram.slice(1..)),
            Some(&DATAGRAM_UNRELIABLE_ORDERED) if datagram.len() >= 3 => {
                let seq = u16::from_be_bytes([datagram[1], datagram[2]]);
                // RFC 1982 serial comparison: deliver only datagrams newer
                // than the newest delivered; drop late and duplicate ones.
                if newest.is_some_and(|n| (seq.wrapping_sub(n) as i16) <= 0) {
                    continue;
                }
                newest = Some(seq);
                (DeliveryMethod::UnreliableOrdered, datagram.slice(3..))
            }
            _ => {
                let len = datagram.len();
                tracing::debug!(len, "ICE+QUIC: dropping malformed datagram");
                continue;
            }
        };
        deliver_datagram(&tx, message, &mut fragments).await;
    }
}

async fn deliver_datagram(
    tx: &mpsc::Sender<Incoming>,
    message: Incoming,
    fragments: &mut Reassembly,
) {
    // Reserve once; while backpressured, independently expire partial media.
    let reserve = tx.reserve();
    tokio::pin!(reserve);
    loop {
        if let Some(deadline) = fragments.deadline() {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    fragments.expire(tokio::time::Instant::now());
                }
                permit = &mut reserve => {
                    if let Ok(permit) = permit {
                        permit.send(message);
                    }
                    return;
                }
            }
        } else {
            if let Ok(permit) = reserve.await {
                permit.send(message);
            }
            return;
        }
    }
}

#[cfg(test)]
mod datagram_tests {
    use super::*;

    #[tokio::test]
    async fn backpressured_datagram_delivery_expires_partial_media() {
        use super::super::media::EXPIRY;
        let (tx, mut rx) = mpsc::channel(1);
        let message = (DeliveryMethod::Unreliable, Bytes::from_static(b"ordinary"));
        tx.try_send(message.clone()).unwrap();
        let mut fragment = vec![0; 10 + CHUNK];
        fragment[9] = 2;
        let mut fragments = Reassembly::default();
        fragments.push(fragment.into(), tokio::time::Instant::now());
        assert!(fragments.deadline().is_some());
        tokio::join!(
            deliver_datagram(&tx, message.clone(), &mut fragments),
            async {
                tokio::time::sleep(EXPIRY + Duration::from_millis(50)).await;
                assert_eq!(rx.recv().await, Some(message.clone()));
            }
        );
        assert!(fragments.deadline().is_none());
        assert_eq!(rx.recv().await, Some(message));
    }
}
