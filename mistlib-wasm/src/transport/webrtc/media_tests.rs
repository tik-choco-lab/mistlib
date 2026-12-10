//! Media between real browser PeerConnections, signaled in memory.
use super::*;
use crate::app::Session;
use mistlib_core::events::{MEDIA_EVENT_TRACK_ADDED, MEDIA_EVENT_TRACK_REMOVED};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

type Nodes = RefCell<HashMap<NodeId, Arc<WasmWebRtcTransport>>>;

/// Every node has its own room id here, because deferred renegotiation finds
/// its transport through the page-wide session map.
struct Loopback(Weak<Nodes>);

#[async_trait(?Send)]
impl Signaler for Loopback {
    async fn send_signaling(
        &self,
        to: &NodeId,
        message: MessageContent,
    ) -> mistlib_core::error::Result<()> {
        let target = self
            .0
            .upgrade()
            .and_then(|nodes| nodes.borrow().get(to).cloned());
        if let (Some(target), MessageContent::Data(mut data)) = (target, message) {
            data.room_id = room_of(to);
            wasm_bindgen_futures::spawn_local(async move {
                let _ = target.handle_message(MessageContent::Data(data)).await;
            });
        }
        Ok(())
    }

    async fn close(&self) -> mistlib_core::error::Result<()> {
        Ok(())
    }
}

struct Event {
    kind: u32,
    from: String,
    track_id: String,
    track: MediaStreamTrack,
    room: String,
}

struct Net {
    nodes: Rc<Nodes>,
    events: Rc<RefCell<Vec<Event>>>,
    previous: Option<js_sys::Function>,
    _callback: Closure<dyn FnMut(js_sys::Array)>,
}

fn room_of(node: &NodeId) -> String {
    format!("media-test-{}", node.0)
}

impl Net {
    fn new() -> Self {
        let events = Rc::new(RefCell::new(Vec::new()));
        let received = events.clone();
        let callback = Closure::<dyn FnMut(js_sys::Array)>::new(move |args: js_sys::Array| {
            received.borrow_mut().push(Event {
                kind: args.get(0).as_f64().unwrap() as u32,
                from: args.get(1).as_string().unwrap(),
                track_id: args.get(2).as_string().unwrap(),
                track: args.get(4).dyn_into().unwrap(),
                room: args.get(6).as_string().unwrap(),
            });
        });
        let variadic = js_sys::Function::new_with_args("f", "return (...args) => f(args)")
            .call1(&JsValue::NULL, callback.as_ref())
            .unwrap()
            .unchecked_into();
        let previous =
            crate::app::MEDIA_EVENT_CALLBACK.with(|slot| slot.borrow_mut().replace(variadic));
        Self {
            nodes: Default::default(),
            events,
            previous,
            _callback: callback,
        }
    }

    #[allow(clippy::arc_with_non_send_sync)]
    fn node(&self, name: &str) -> (NodeId, Arc<WasmWebRtcTransport>) {
        let id = NodeId(name.into());
        let signaler: Arc<dyn Signaler> = Arc::new(Loopback(Rc::downgrade(&self.nodes)));
        let webrtc = Arc::new(WasmWebRtcTransport::new(signaler, id.clone()));
        webrtc.set_ice_servers(vec![]);
        webrtc.set_room_id(room_of(&id));
        self.nodes.borrow_mut().insert(id.clone(), webrtc.clone());
        let engine = mistlib_core::engine::MistEngine::new(Arc::new(crate::runtime::WasmRuntime));
        let l1_transport = Arc::new(crate::layers::wasm_l1::WasmL1Transport::new(
            webrtc.clone(),
            engine.node_store.clone(),
            id.clone(),
        ));
        crate::app::insert_session(
            room_of(&id),
            Session {
                engine,
                relayed: None,
                l1_transport,
                webrtc: webrtc.clone(),
            },
        );
        (id, webrtc)
    }

    async fn connect(&self, from: &NodeId, to: &NodeId) {
        let (a, b) = {
            let nodes = self.nodes.borrow();
            (nodes[from].clone(), nodes[to].clone())
        };
        a.connect(to).await.unwrap();
        until("connection", || {
            a.get_connection_state(to) == ConnectionState::Connected
                && b.get_connection_state(from) == ConnectionState::Connected
        })
        .await;
    }

    /// Added (`+id`) and removed (`-id`) events `node` got since the last `clear`.
    fn seen(&self, node: &NodeId) -> Vec<String> {
        self.events
            .borrow()
            .iter()
            .filter(|event| event.room == room_of(node))
            .map(|event| {
                assert_eq!(event.from, "publisher");
                let sign = match event.kind {
                    MEDIA_EVENT_TRACK_ADDED => '+',
                    MEDIA_EVENT_TRACK_REMOVED => '-',
                    other => panic!("unexpected media event {other}"),
                };
                format!("{sign}{}", event.track_id)
            })
            .collect()
    }

    /// Waits until each node has seen exactly these events, in this order for
    /// equal ids, and returns nothing more shortly afterwards.
    async fn expect(&self, nodes: &[&NodeId], expected: &[&str]) {
        for node in nodes {
            until(&format!("{expected:?} at {}", node.0), || {
                self.seen(node).len() >= expected.len()
            })
            .await;
        }
        gloo_timers::future::TimeoutFuture::new(200).await;
        for node in nodes {
            let by_id = |mut events: Vec<String>| {
                events.sort_by_key(|event| event[1..].to_owned());
                events
            };
            assert_eq!(
                by_id(self.seen(node)),
                by_id(expected.iter().map(|e| e.to_string()).collect()),
                "events at {}",
                node.0
            );
        }
    }

    fn clear(&self) {
        self.events.borrow_mut().clear();
    }

    fn added(&self, node: &NodeId, id: &str) -> MediaStreamTrack {
        let events = self.events.borrow();
        let event = events
            .iter()
            .rfind(|e| {
                e.kind == MEDIA_EVENT_TRACK_ADDED && e.room == room_of(node) && e.track_id == id
            })
            .unwrap();
        share_track(&event.track)
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        for (id, node) in self.nodes.borrow_mut().drain() {
            crate::app::remove_session(&room_of(&id));
            node.stop_session_sweeper();
            node.close_all_peer_connections();
        }
        crate::app::MEDIA_EVENT_CALLBACK.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ready() {
            return;
        }
        gloo_timers::future::TimeoutFuture::new(50).await;
    }
    panic!("timed out waiting for {what}");
}

fn js(body: &str, arg: &JsValue) -> JsValue {
    js_sys::Function::new_with_args("arg", body)
        .call1(&JsValue::NULL, arg)
        .unwrap()
}

/// A continuously repainted canvas of the given width.
fn video(width: u32) -> MediaStreamTrack {
    js(
        "const c = document.createElement('canvas'); c.width = arg; c.height = 120;
         const g = c.getContext('2d'); let n = 0;
         const track = c.captureStream(20).getVideoTracks()[0];
         const timer = setInterval(() => {
           if (track.readyState === 'ended') return clearInterval(timer);
           g.fillStyle = n++ % 2 ? 'red' : 'blue'; g.fillRect(0, 0, c.width, c.height);
         }, 40);
         return track;",
        &width.into(),
    )
    .unchecked_into()
}

fn audio() -> MediaStreamTrack {
    js(
        "const c = new AudioContext();
         return c.createMediaStreamDestination().stream.getAudioTracks()[0];",
        &JsValue::UNDEFINED,
    )
    .unchecked_into()
}

/// Waits until decoded frames of `track` have this width.
async fn expect_width(track: &MediaStreamTrack, width: f64) {
    let element = js(
        "const v = document.createElement('video'); v.muted = true;
         v.srcObject = new MediaStream([arg]); v.play().catch(() => {}); return v;",
        track,
    );
    until(&format!("{width}px video"), || {
        Reflect::get(&element, &"videoWidth".into())
            .unwrap()
            .as_f64()
            == Some(width)
    })
    .await;
    js("arg.srcObject = null;", &element);
}

fn renegotiate(node: &Arc<WasmWebRtcTransport>, changed: ChangedPeers) {
    let node = node.clone();
    wasm_bindgen_futures::spawn_local(async move { node.renegotiate_changed_peers(changed).await });
}

fn publish(node: &Arc<WasmWebRtcTransport>, id: &str, track: &MediaStreamTrack) {
    node.register_local_track(id.into(), share_track(track))
        .unwrap();
    renegotiate(node, node.start_publishing(id).unwrap());
}

fn assert_sends(
    node: &WasmWebRtcTransport,
    receivers: &[&NodeId],
    id: &str,
    track: &MediaStreamTrack,
) {
    let senders = node.peer_senders.read().unwrap();
    for receiver in receivers {
        assert_eq!(
            senders[*receiver][id].track().as_ref(),
            Some(track),
            "the host's own track must be sent, not a copy"
        );
    }
}

const CAMERA: &str = "メイン camera:1";

#[wasm_bindgen_test(async)]
async fn logical_tracks_reach_every_peer_through_their_whole_life() {
    let net = Net::new();
    let (p, publisher) = net.node("publisher");
    let (a, _) = net.node("a");
    let (b, _) = net.node("b");
    let (late, _) = net.node("late");
    // The publisher is once the initial offerer and once the answerer.
    net.connect(&p, &a).await;
    net.connect(&b, &p).await;

    // Publish two tracks back to back.
    let (camera, mic) = (video(160), audio());
    publish(&publisher, CAMERA, &camera);
    publish(&publisher, "mic", &mic);
    net.expect(&[&a, &b], &[&format!("+{CAMERA}"), "+mic"])
        .await;
    assert_sends(&publisher, &[&a, &b], CAMERA, &camera);
    assert_eq!(publisher.get_local_track(CAMERA).as_ref(), Some(&camera));
    for node in [&a, &b] {
        assert_eq!(net.added(node, "mic").kind(), "audio");
        expect_width(&net.added(node, CAMERA), 160.0).await;
    }

    // A peer that connects later gets running tracks.
    net.connect(&late, &p).await;
    net.expect(&[&late], &[&format!("+{CAMERA}"), "+mic"]).await;
    expect_width(&net.added(&late, CAMERA), 160.0).await;

    // Replacing the source keeps the remote track and needs no events.
    let all = [&a, &b, &late];
    let remote: Vec<_> = all.iter().map(|node| net.added(node, CAMERA)).collect();
    net.clear();
    let replacement = video(240);
    publisher
        .register_local_track(CAMERA.into(), share_track(&replacement))
        .unwrap();
    for track in &remote {
        expect_width(track, 240.0).await;
    }
    camera.stop();
    net.expect(&all, &[]).await;
    assert_sends(&publisher, &all, CAMERA, &replacement);
    assert!(publisher
        .register_local_track(CAMERA.into(), share_track(&mic))
        .is_err());

    // A lost connection ends the tracks; the next one brings them back.
    publisher.disconnect(&a).await.unwrap();
    net.nodes.borrow()[&a].clone().disconnect(&p).await.unwrap();
    net.expect(&[&a], &[&format!("-{CAMERA}"), "-mic"]).await;
    net.expect(&[&b, &late], &[]).await;
    net.clear();
    net.connect(&a, &p).await;
    net.expect(&[&a], &[&format!("+{CAMERA}"), "+mic"]).await;
    expect_width(&net.added(&a, CAMERA), 240.0).await;

    // Stopping one track leaves the other alone.
    net.clear();
    renegotiate(&publisher, publisher.stop_publishing("mic").unwrap());
    net.expect(&all, &["-mic"]).await;

    // Remove and publish under the same id without waiting in between.
    net.clear();
    renegotiate(&publisher, publisher.forget_local_track(CAMERA).unwrap());
    let next = video(320);
    publish(&publisher, CAMERA, &next);
    net.expect(&all, &[&format!("-{CAMERA}"), &format!("+{CAMERA}")])
        .await;
    for node in all {
        expect_width(&net.added(node, CAMERA), 320.0).await;
    }

    // The host stays in control of its own track.
    publisher.set_local_track_enabled(CAMERA, false).unwrap();
    assert!(!next.enabled());
    for track in [mic, replacement, next] {
        track.stop();
    }
}

#[wasm_bindgen_test(async)]
async fn one_track_can_be_published_under_two_ids() {
    let net = Net::new();
    let (p, publisher) = net.node("publisher");
    let (a, _) = net.node("a");
    net.connect(&p, &a).await;
    let track = video(160);
    publish(&publisher, "first", &track);
    publish(&publisher, "second", &track);
    net.expect(&[&a], &["+first", "+second"]).await;
    assert_sends(&publisher, &[&a], "first", &track);
    assert_sends(&publisher, &[&a], "second", &track);
    expect_width(&net.added(&a, "second"), 160.0).await;
    net.clear();
    renegotiate(&publisher, publisher.stop_publishing("first").unwrap());
    net.expect(&[&a], &["-first"]).await;
    track.stop();
}
