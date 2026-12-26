//! Per-peer data stream over successive circuits: FIFO admission, window,
//! fragmentation, E2E cumulative acks, resend after failover and reassembly.
use super::crypto::{CircuitKeys, ReplayWindow};
use super::wire::Frame;
use super::{is_reliable, Ctx, Effect, Inner, FRAME_OVERHEAD, QUEUE_FRAMES};
use crate::error::{MistError, Result};
use crate::transport::send::{closed_send, SendReceipt};
use crate::transport::NetworkEvent;
use crate::types::{ConnectionState, DeliveryMethod, NodeId};
use bytes::Bytes;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Weak;
use tokio::sync::oneshot;
use web_time::{Duration, Instant};

type Done = oneshot::Sender<Result<()>>;

const REC_MSG: u8 = 1;
const REC_ACK: u8 = 2;
const REC_BYE: u8 = 3;
const MSG_HEADER: usize = 21;
const ACK_EVERY: u32 = 32;
/// Unacked messages per peer; keeps in-flight frames well inside the
/// receiver's replay window.
const MAX_UNACKED: usize = 4096;
const MAX_FRAGMENTS: usize = 1024;
const MAX_UNRELIABLE_PARTIALS: usize = 8;
const PARTIAL_TTL: Duration = Duration::from_secs(2);

static PUMP_IDS: AtomicU64 = AtomicU64::new(1);

pub(super) struct Circuit {
    pub id: u64,
    pub relay: NodeId,
    keys: CircuitKeys,
    counters: [u64; 4],
    replay: [ReplayWindow; 4],
    pub last_tx: Instant,
}

impl Circuit {
    pub fn new(id: u64, relay: NodeId, keys: CircuitKeys, now: Instant) -> Self {
        Self {
            id,
            relay,
            keys,
            counters: [0; 4],
            replay: Default::default(),
            last_tx: now,
        }
    }

    fn seal(&mut self, ctx: &Ctx, method: DeliveryMethod, plain: &[u8]) -> Bytes {
        let m = method as u32 as u8;
        let counter = &mut self.counters[m as usize];
        *counter += 1;
        let counter = *counter;
        self.last_tx = ctx.now;
        ctx.encode(&Frame::Data {
            circuit: self.id,
            method: m,
            counter,
            sealed: Bytes::from(self.keys.seal(self.id, m, counter, plain)),
        })
    }

    /// Tells the other endpoint not to fail over. Sealed, because a relay able
    /// to forge it could end the sealed state and see later plaintext.
    pub fn seal_bye(&mut self, ctx: &Ctx) -> Bytes {
        self.seal(ctx, DeliveryMethod::ReliableOrdered, &[REC_BYE])
    }

    pub fn open(&mut self, method: DeliveryMethod, counter: u64, sealed: &[u8]) -> Option<Vec<u8>> {
        let m = method as u32 as u8;
        let window = &mut self.replay[m as usize];
        if !window.accepts(counter) {
            return None;
        }
        let plain = self.keys.open(self.id, m, counter, sealed)?;
        window.insert(counter);
        Some(plain)
    }
}

struct Outgoing {
    data: Bytes,
    method: DeliveryMethod,
    done: Option<Done>,
}

struct Unacked {
    first: u64,
    last: u64,
    data: Bytes,
    method: DeliveryMethod,
    done: Option<Done>,
}

struct Partial {
    group: u32,
    count: u16,
    parts: Vec<Option<Bytes>>,
    got: u16,
    size: usize,
    at: Instant,
}

impl Partial {
    fn new(group: u32, count: u16, at: Instant) -> Self {
        Self {
            group,
            count,
            parts: vec![None; count as usize],
            got: 0,
            size: 0,
            at,
        }
    }

    fn add(&mut self, index: u16, data: &[u8], limit: usize) -> bool {
        let slot = &mut self.parts[index as usize];
        if slot.is_some() {
            return true;
        }
        if self.size + data.len() > limit {
            return false;
        }
        *slot = Some(Bytes::copy_from_slice(data));
        self.got += 1;
        self.size += data.len();
        true
    }

    fn join(self) -> Bytes {
        let mut out = Vec::with_capacity(self.size);
        for part in self.parts.into_iter().flatten() {
            out.extend_from_slice(&part);
        }
        Bytes::from(out)
    }
}

enum Record<'a> {
    Msg {
        epoch: u32,
        rseq: u64,
        group: u32,
        index: u16,
        count: u16,
        data: &'a [u8],
    },
    Ack {
        epoch: u32,
        cum: u64,
    },
}

fn msg_record(epoch: u32, rseq: u64, group: u32, index: u16, count: u16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MSG_HEADER + data.len());
    out.push(REC_MSG);
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(&rseq.to_le_bytes());
    out.extend_from_slice(&group.to_le_bytes());
    out.extend_from_slice(&index.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn ack_record(epoch: u32, cum: u64) -> Vec<u8> {
    let mut out = vec![REC_ACK];
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(&cum.to_le_bytes());
    out
}

fn parse(plain: &[u8]) -> Option<Record<'_>> {
    let u32_at = |i: usize| Some(u32::from_le_bytes(plain.get(i..i + 4)?.try_into().ok()?));
    let u64_at = |i: usize| Some(u64::from_le_bytes(plain.get(i..i + 8)?.try_into().ok()?));
    let u16_at = |i: usize| Some(u16::from_le_bytes(plain.get(i..i + 2)?.try_into().ok()?));
    match *plain.first()? {
        REC_MSG => Some(Record::Msg {
            epoch: u32_at(1)?,
            rseq: u64_at(5)?,
            group: u32_at(13)?,
            index: u16_at(17)?,
            count: u16_at(19)?,
            data: plain.get(MSG_HEADER..)?,
        }),
        REC_ACK if plain.len() == 13 => Some(Record::Ack {
            epoch: u32_at(1)?,
            cum: u64_at(5)?,
        }),
        _ => None,
    }
}

fn frag_count(len: usize, chunk: usize) -> usize {
    len.div_ceil(chunk).max(1)
}

pub(super) fn is_bye(plain: &[u8]) -> bool {
    plain == [REC_BYE]
}

/// Window bytes of one message: the relay counts whole frames, not payloads.
fn wire_cost(ctx: &Ctx, len: usize) -> usize {
    len + frag_count(len, ctx.inner.chunk) * FRAME_OVERHEAD
}

fn fail(done: Option<Done>, err: MistError) {
    if let Some(done) = done {
        let _ = done.send(Err(err));
    }
}

pub(super) struct Batch {
    to: NodeId,
    frames: Vec<(Bytes, DeliveryMethod)>,
    done: Option<Done>,
    circuit: Option<u64>,
}

#[derive(Default)]
pub(super) struct Stream {
    queue: VecDeque<Outgoing>,
    queued_bytes: usize,
    reserved_bytes: usize,
    reserved_frames: usize,
    unacked: VecDeque<Unacked>,
    unacked_bytes: usize,
    /// Unacked messages before this index were sent on the current circuit.
    resend_idx: usize,
    next_rseq: u64,
    send_epoch: u32,
    /// Old-circuit messages to rewrite on the direct link after an upgrade.
    to_direct: VecDeque<Outgoing>,
    recv_epoch: u32,
    recv_cum: u64,
    rel_partial: Option<Partial>,
    unrel_partials: VecDeque<Partial>,
    ack_pending: u32,
    ack_bytes: usize,
    ack_now: bool,
    ack_timer: bool,
    next_group: u32,
    pump: Option<u64>,
}

impl Stream {
    pub fn is_idle(&self) -> bool {
        self.queue.is_empty()
            && self.to_direct.is_empty()
            && self.unacked.is_empty()
            && self.reserved_frames == 0
            && self.pump.is_none()
    }

    pub fn reserve(&mut self, ctx: &Ctx, bytes: usize) -> bool {
        let frames = self.queue.len() + self.reserved_frames;
        let used = self.queued_bytes + self.reserved_bytes;
        if frames >= QUEUE_FRAMES || frames > 0 && used + bytes > ctx.inner.queue_bytes {
            return false;
        }
        self.reserved_bytes += bytes;
        self.reserved_frames += 1;
        true
    }

    pub fn release(&mut self, bytes: usize) {
        self.reserved_bytes = self.reserved_bytes.saturating_sub(bytes);
        self.reserved_frames = self.reserved_frames.saturating_sub(1);
    }

    pub fn push(
        &mut self,
        ctx: &Ctx,
        peer: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
        fx: &mut Vec<Effect>,
    ) -> Result<SendReceipt> {
        if data.len() > ctx.inner.max_message_bytes {
            return Err(MistError::MessageTooLarge {
                size: data.len(),
                limit: ctx.inner.max_message_bytes as u32,
            });
        }
        let (done, receipt) = oneshot::channel();
        self.queued_bytes += data.len();
        self.queue.push_back(Outgoing {
            data,
            method,
            done: Some(done),
        });
        self.kick(peer, fx);
        Ok(receipt)
    }

    pub fn kick(&mut self, peer: &NodeId, fx: &mut Vec<Effect>) {
        if self.pump.is_none() {
            let id = PUMP_IDS.fetch_add(1, Ordering::Relaxed);
            self.pump = Some(id);
            fx.push(Effect::SpawnPump(peer.clone(), id));
        }
    }

    pub fn request_ack(&mut self, peer: &NodeId, fx: &mut Vec<Effect>) {
        self.ack_now = true;
        self.kick(peer, fx);
    }

    pub fn ack_timer_fired(&mut self, peer: &NodeId, fx: &mut Vec<Effect>) {
        self.ack_timer = false;
        if self.ack_pending > 0 {
            self.request_ack(peer, fx);
        }
    }

    pub fn all_acked(&self) -> bool {
        self.unacked.is_empty()
    }

    pub fn ack_owed(&self) -> bool {
        self.ack_pending > 0
    }

    pub fn circuit_activated(&mut self) {
        self.resend_idx = 0;
        self.ack_now = true;
    }

    pub fn circuit_lost(&mut self) {
        self.resend_idx = 0;
    }

    pub fn unacked_to_direct(&mut self) {
        if self.unacked.is_empty() {
            return;
        }
        for u in self.unacked.drain(..) {
            self.to_direct.push_back(Outgoing {
                data: u.data,
                method: u.method,
                done: u.done,
            });
        }
        self.unacked_bytes = 0;
        self.resend_idx = 0;
        // These sequence numbers will never be resent on a circuit, so a
        // later circuit starts a fresh epoch instead of leaving a gap.
        self.send_epoch = 0;
        self.next_rseq = 0;
    }

    pub fn requeue_to_direct(&mut self) {
        while let Some(o) = self.to_direct.pop_back() {
            self.queued_bytes += o.data.len();
            self.queue.push_front(o);
        }
    }

    pub fn fail_queued(&mut self, ctx: &Ctx) {
        if self.queue.is_empty() {
            return;
        }
        for o in self.queue.drain(..) {
            fail(o.done, closed_send());
        }
        self.queued_bytes = 0;
        ctx.inner.notify_space();
    }

    /// Ends the logical stream: pending sends fail and both directions
    /// restart under a new epoch.
    pub fn reset(&mut self, ctx: &Ctx) {
        self.fail_queued(ctx);
        for o in self.to_direct.drain(..) {
            fail(o.done, closed_send());
        }
        for u in self.unacked.drain(..) {
            fail(u.done, closed_send());
        }
        let (reserved_bytes, reserved_frames, pump) =
            (self.reserved_bytes, self.reserved_frames, self.pump);
        *self = Self {
            reserved_bytes,
            reserved_frames,
            pump,
            ..Self::default()
        };
        ctx.inner.notify_space();
    }

    pub fn expire_partials(&mut self, now: Instant) {
        self.unrel_partials.retain(|p| now - p.at < PARTIAL_TTL);
    }

    fn epoch(&mut self) -> u32 {
        while self.send_epoch == 0 {
            self.send_epoch = rand::random();
        }
        self.send_epoch
    }

    fn fragments(
        &mut self,
        ctx: &Ctx,
        circuit: &mut Circuit,
        first: u64,
        group: u32,
        data: &[u8],
        method: DeliveryMethod,
    ) -> Vec<(Bytes, DeliveryMethod)> {
        let epoch = self.epoch();
        let chunk = ctx.inner.chunk;
        // Acks are cumulative, and links carry ordered and unordered reliable
        // frames on separate channels, so one ordered channel takes both.
        let method = if is_reliable(method) {
            DeliveryMethod::ReliableOrdered
        } else {
            method
        };
        let count = frag_count(data.len(), chunk);
        (0..count)
            .map(|i| {
                let part = &data[(i * chunk).min(data.len())..((i + 1) * chunk).min(data.len())];
                let rseq = if first == 0 { 0 } else { first + i as u64 };
                let record = msg_record(epoch, rseq, group, i as u16, count as u16, part);
                (circuit.seal(ctx, method, &record), method)
            })
            .collect()
    }

    fn next_batch(
        &mut self,
        ctx: &Ctx,
        peer: &NodeId,
        direct: bool,
        circuit: Option<&mut Circuit>,
    ) -> Option<Batch> {
        let mut circuit = circuit;
        if std::mem::take(&mut self.ack_now) {
            if let Some(c) = circuit.as_deref_mut() {
                self.ack_pending = 0;
                self.ack_bytes = 0;
                let record = ack_record(self.recv_epoch, self.recv_cum);
                let method = DeliveryMethod::ReliableOrdered;
                return Some(Batch {
                    to: c.relay.clone(),
                    frames: vec![(c.seal(ctx, method, &record), method)],
                    done: None,
                    circuit: Some(c.id),
                });
            }
        }
        if direct {
            // The pump can observe the new direct state before the host's
            // connection callback. Keep the old window ahead of queued data.
            if circuit.is_none() {
                self.unacked_to_direct();
            }
            let o = match self.to_direct.pop_front() {
                Some(o) => o,
                None => {
                    let o = self.queue.pop_front()?;
                    self.queued_bytes -= o.data.len();
                    ctx.inner.notify_space();
                    o
                }
            };
            return Some(Batch {
                to: peer.clone(),
                frames: vec![(o.data, o.method)],
                done: o.done,
                circuit: None,
            });
        }
        let c = circuit?;
        if self.resend_idx < self.unacked.len() {
            let (first, data, method) = {
                let u = &self.unacked[self.resend_idx];
                (u.first, u.data.clone(), u.method)
            };
            self.resend_idx += 1;
            let frames = self.fragments(ctx, c, first, 0, &data, method);
            return Some(Batch {
                to: c.relay.clone(),
                frames,
                done: None,
                circuit: Some(c.id),
            });
        }
        let front = self.queue.front()?;
        let (len, reliable) = (front.data.len(), is_reliable(front.method));
        if reliable
            && !self.unacked.is_empty()
            && (self.unacked_bytes + wire_cost(ctx, len) > ctx.inner.t.window_bytes
                || self.unacked.len() >= MAX_UNACKED)
        {
            return None;
        }
        let o = self.queue.pop_front().expect("front exists");
        self.queued_bytes -= len;
        ctx.inner.notify_space();
        let to = c.relay.clone();
        let id = c.id;
        if reliable {
            let first = self.next_rseq + 1;
            self.next_rseq += frag_count(len, ctx.inner.chunk) as u64;
            let frames = self.fragments(ctx, c, first, 0, &o.data, o.method);
            self.unacked.push_back(Unacked {
                first,
                last: self.next_rseq,
                data: o.data,
                method: o.method,
                done: o.done,
            });
            self.unacked_bytes += wire_cost(ctx, len);
            self.resend_idx = self.unacked.len();
            Some(Batch {
                to,
                frames,
                done: None,
                circuit: Some(id),
            })
        } else {
            self.next_group = self.next_group.wrapping_add(1);
            let group = self.next_group;
            let frames = self.fragments(ctx, c, 0, group, &o.data, o.method);
            Some(Batch {
                to,
                frames,
                done: o.done,
                circuit: Some(id),
            })
        }
    }

    fn on_ack(&mut self, ctx: &Ctx, peer: &NodeId, cum: u64, fx: &mut Vec<Effect>) {
        let mut freed = false;
        while self.unacked.front().is_some_and(|u| u.last <= cum) {
            let u = self.unacked.pop_front().expect("front exists");
            self.unacked_bytes -= wire_cost(ctx, u.data.len());
            self.resend_idx = self.resend_idx.saturating_sub(1);
            if let Some(done) = u.done {
                let _ = done.send(Ok(()));
            }
            freed = true;
        }
        if freed {
            ctx.inner.notify_space();
            if !self.queue.is_empty() {
                self.kick(peer, fx);
            }
        }
    }

    fn deliver(peer: &NodeId, data: Bytes, fx: &mut Vec<Effect>) {
        // A peer must not reach relay functions through a circuit (no multi-hop).
        if super::wire::is_relay_frame(&data) {
            return;
        }
        fx.push(Effect::Deliver(NetworkEvent {
            from: peer.clone(),
            data,
        }));
    }

    pub fn on_record(
        &mut self,
        ctx: &Ctx,
        peer: &NodeId,
        method: DeliveryMethod,
        plain: &[u8],
        fx: &mut Vec<Effect>,
    ) {
        let limit = ctx.inner.max_message_bytes;
        match parse(plain) {
            Some(Record::Ack { epoch, cum }) => {
                if epoch != 0 && epoch == self.send_epoch {
                    self.on_ack(ctx, peer, cum, fx);
                }
            }
            Some(Record::Msg {
                epoch,
                rseq,
                group,
                index,
                count,
                data,
            }) => {
                if count == 0 || index >= count || count as usize > MAX_FRAGMENTS {
                    return;
                }
                if rseq == 0 {
                    if !is_reliable(method) {
                        self.unreliable_fragment(ctx, peer, group, index, count, data, fx);
                    }
                    return;
                }
                if !is_reliable(method) {
                    return;
                }
                if epoch != self.recv_epoch {
                    // A new sender stream, or our state was reset while the
                    // sender kept its unacked frames: start where it resumes.
                    self.recv_epoch = epoch;
                    self.recv_cum = rseq - 1;
                    self.rel_partial = None;
                }
                if rseq <= self.recv_cum {
                    return self.request_ack(peer, fx);
                }
                if rseq != self.recv_cum + 1 {
                    // Only a relay dropping frames causes an in-epoch gap. Never
                    // skip: the stream stalls until failover resends it.
                    return;
                }
                self.recv_cum = rseq;
                if count == 1 {
                    self.rel_partial = None;
                    Self::deliver(peer, Bytes::copy_from_slice(data), fx);
                } else {
                    if index == 0 {
                        self.rel_partial = Some(Partial::new(0, count, ctx.now));
                    }
                    let complete = match self.rel_partial.as_mut() {
                        Some(p) if p.count == count && p.got == index => {
                            p.add(index, data, limit).then_some(p.got == count)
                        }
                        _ => None,
                    };
                    match complete {
                        Some(true) => {
                            let p = self.rel_partial.take().expect("complete");
                            Self::deliver(peer, p.join(), fx);
                        }
                        Some(false) => {}
                        None => self.rel_partial = None,
                    }
                }
                self.ack_pending += 1;
                self.ack_bytes += data.len();
                if self.ack_pending >= ACK_EVERY || self.ack_bytes >= ctx.inner.t.window_bytes / 4 {
                    self.request_ack(peer, fx);
                } else if !self.ack_timer {
                    self.ack_timer = true;
                    fx.push(Effect::AckTimer(peer.clone()));
                }
            }
            None => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn unreliable_fragment(
        &mut self,
        ctx: &Ctx,
        peer: &NodeId,
        group: u32,
        index: u16,
        count: u16,
        data: &[u8],
        fx: &mut Vec<Effect>,
    ) {
        if count == 1 {
            return Self::deliver(peer, Bytes::copy_from_slice(data), fx);
        }
        let i = match self
            .unrel_partials
            .iter()
            .position(|p| p.group == group && p.count == count)
        {
            Some(i) => i,
            None => {
                if self.unrel_partials.len() >= MAX_UNRELIABLE_PARTIALS {
                    self.unrel_partials.pop_front();
                }
                self.unrel_partials
                    .push_back(Partial::new(group, count, ctx.now));
                self.unrel_partials.len() - 1
            }
        };
        let p = &mut self.unrel_partials[i];
        if !p.add(index, data, ctx.inner.max_message_bytes) {
            self.unrel_partials.remove(i);
        } else if p.got == count {
            let p = self.unrel_partials.remove(i).expect("index valid");
            Self::deliver(peer, p.join(), fx);
        }
    }
}

/// Writes one peer's frames in order. Exits when idle; `kick` restarts it.
pub(super) async fn pump(weak: Weak<Inner>, peer: NodeId, id: u64) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let Some(host) = inner.host() else {
            return;
        };
        let batch = inner
            .with(|st, ctx, _| {
                let direct = ctx.direct(&peer) == ConnectionState::Connected;
                let link = st.links.get_mut(&peer)?;
                if link.stream.pump != Some(id) {
                    return None;
                }
                let batch = if ctx.inner.closed.load(Ordering::SeqCst) {
                    None
                } else {
                    link.stream
                        .next_batch(ctx, &peer, direct, link.circuit.as_mut())
                };
                if batch.is_none() {
                    link.stream.pump = None;
                }
                batch
            })
            .flatten();
        drop(inner);
        let Some(batch) = batch else {
            return;
        };
        let mut result = Ok(());
        for (data, method) in batch.frames {
            if let Err(err) = host.send_direct(&batch.to, data, method).await {
                result = Err(err);
                break;
            }
        }
        drop(host);
        let failed = result.is_err();
        if let Some(done) = batch.done {
            let _ = done.send(result);
        }
        if let (true, Some(circuit), Some(inner)) = (failed, batch.circuit, weak.upgrade()) {
            inner.with(|st, ctx, fx| super::endpoint::link_failed(st, ctx, &peer, circuit, fx));
        }
    }
}
