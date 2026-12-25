use super::*;
use crate::signaling::WasmNostrSignaler;
use crate::transport::direct_links::DirectLinks;
use mistlib_core::signaling::{MessageContent, SignalingData, SignalingHandler, SignalingType};
use wasm_bindgen_test::wasm_bindgen_test;

fn id(name: &str) -> NodeId {
    NodeId(name.into())
}

fn link(connect: Option<&str>) -> (Arc<WasmWebRtcTransport>, Option<LocalLink>) {
    let signaler = Arc::new(WasmNostrSignaler::new(id("local"), Default::default()));
    let webrtc = Arc::new(WasmWebRtcTransport::new(signaler.clone(), id("local")));
    let mut config = Config::default();
    config.local_link.connect = connect.map(Into::into);
    let link = LocalLink::new(
        webrtc.clone(),
        signaler,
        &config,
        id("local"),
        "room".into(),
    );
    (webrtc, link)
}

/// A link that is up. Nothing listens on the port, so its socket stays unopened.
fn active() -> (Arc<WasmWebRtcTransport>, LocalLink) {
    let (webrtc, link) = link(Some("ws://127.0.0.1:9"));
    let link = link.unwrap();
    let (socket, _) = Socket::open(&link.0.url).unwrap();
    link.0.set_active(Some(Active {
        node: id("native"),
        socket,
        limit: 8,
    }));
    (webrtc, link)
}

#[wasm_bindgen_test]
fn the_link_is_opt_in() {
    assert!(link(None).1.is_none());
}

#[wasm_bindgen_test]
async fn sends_only_to_its_node_and_within_the_limit() {
    let (_, link) = active();
    let method = DeliveryMethod::ReliableOrdered;
    let error = link.send(&id("other"), Bytes::new(), method).await;
    assert!(matches!(error, Err(MistError::RouteNotFound(_))));
    let error = link
        .send(&id("native"), Bytes::from_static(&[0; 9]), method)
        .await;
    assert!(matches!(
        error,
        Err(MistError::MessageTooLarge { size: 9, limit: 8 })
    ));
    // Not open: an error rather than silent loss.
    let error = link
        .send(&id("native"), Bytes::from_static(&[0; 8]), method)
        .await;
    assert!(matches!(error, Err(MistError::Network(_))));
}

#[wasm_bindgen_test]
async fn the_local_node_counts_once_and_gets_no_second_link() {
    let (webrtc, local) = active();
    let mut states = webrtc.connection_states.write().unwrap();
    states.insert(id("native"), ConnectionState::Connecting);
    states.insert(id("other"), ConnectionState::Connected);
    drop(states);
    let links = DirectLinks {
        webrtc: webrtc.clone(),
        local: Some(local),
    };
    let native = id("native");
    let state = links.get_connection_state(&native);
    assert_eq!(state, ConnectionState::Connected);
    assert_eq!(links.get_active_connection_states().len(), 2);
    assert_eq!(links.get_connected_nodes().len(), 2);
    assert_eq!(webrtc.external_links.load(Ordering::SeqCst), 1);

    webrtc.connection_states.write().unwrap().remove(&native);
    links.connect(&native).await.unwrap();
    let offer = SignalingData {
        sender_id: native.clone(),
        receiver_id: id("local"),
        room_id: "room".into(),
        data: "{}".into(),
        signaling_type: SignalingType::Offer,
    };
    links
        .handle_message(MessageContent::Data(offer))
        .await
        .unwrap();
    let state = webrtc.get_connection_state(&native);
    assert_eq!(state, ConnectionState::Disconnected);

    links.close();
    assert!(!links.is_reachable(&native));
    assert_eq!(webrtc.external_links.load(Ordering::SeqCst), 0);
}
