use super::*;
use crate::{runtime::BoxTask, transport::NetworkEventHandler, DeliveryMethod};
use bytes::Bytes;
use futures::{executor::block_on, task::noop_waker};
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Context;
use tokio::sync::oneshot;

#[derive(Default)]
struct Manual(Mutex<Vec<BoxTask>>);

#[async_trait]
impl AsyncRuntime for Manual {
    fn spawn(&self, task: BoxTask) {
        self.0.lock().unwrap().push(task);
    }
    async fn sleep(&self, _: Duration) {
        unreachable!()
    }
}

#[derive(Default)]
struct Network {
    quota: u32,
    generation: AtomicU64,
    pause: Mutex<Option<oneshot::Receiver<()>>>,
    sent: Mutex<Vec<OverlayEnvelope>>,
}

#[async_trait]
impl Transport for Network {
    async fn start(&self, _: Arc<dyn NetworkEventHandler>) -> Result<()> {
        Ok(())
    }
    async fn send(&self, _: &NodeId, _: Bytes, _: DeliveryMethod) -> Result<()> {
        panic!("must wait for local write completion")
    }
    async fn send_wait(&self, _: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        assert_eq!(method, DeliveryMethod::ReliableOrdered);
        assert!(data.len() <= self.quota as usize);
        let pause = self.pause.lock().unwrap().take();
        if let Some(resume) = pause {
            resume.await.unwrap();
        }
        let frame = envelope_wire::deserialize(&data).unwrap();
        self.sent.lock().unwrap().push(frame);
        Ok(())
    }
    fn send_generation(&self, _: &NodeId) -> Option<u64> {
        Some(self.generation.load(Ordering::SeqCst))
    }
    fn message_size_limit(&self, _: &NodeId) -> Option<u32> {
        Some(self.quota)
    }
    async fn broadcast(&self, _: Bytes, _: DeliveryMethod) -> Result<()> {
        unreachable!()
    }
    fn get_connection_state(&self, _: &NodeId) -> ConnectionState {
        ConnectionState::Connected
    }
    async fn connect(&self, _: &NodeId) -> Result<()> {
        Ok(())
    }
    async fn disconnect(&self, _: &NodeId) -> Result<()> {
        Ok(())
    }
    fn get_connected_nodes(&self) -> Vec<NodeId> {
        vec![]
    }
}

#[test]
fn a_slow_link_keeps_only_the_newest_refresh_and_discards_obsolete_work() {
    let cfg = config(7);
    let r = router(&cfg, "self");
    let nd = r.nd().unwrap();
    let discovery = Arc::new(Discovery(crate::protocol::PeerProtocols::new(Some(
        nd.protocol_features(),
    ))));
    let rt = Arc::new(Manual::default());
    nd.runtime.get_or_init(|| rt.clone());
    let network = Arc::new(Network {
        quota: 512,
        ..Network::default()
    });
    nd.bind_session(&discovery, network.clone());
    let links = [connected("peer")];
    discovery.confirm(&links[0].0);
    let now = Instant::now();
    let tick = |t| {
        nd.update_position(&[t as f32; 7]).unwrap();
        let actions = nd.tick_at(&cfg, &links, now + Duration::from_secs(t));
        assert!(frames(nd.submit_refreshes(actions), POSITION).is_empty());
    };
    let (resume, paused) = oneshot::channel();
    *network.pause.lock().unwrap() = Some(paused);
    tick(1);
    let mut worker = rt.0.lock().unwrap().pop().unwrap();
    assert!(worker
        .as_mut()
        .poll(&mut Context::from_waker(&noop_waker()))
        .is_pending());
    for t in 2..=100 {
        tick(t);
    }
    assert!(rt.0.lock().unwrap().is_empty());
    resume.send(()).unwrap();
    block_on(worker);
    let revisions: Vec<_> = network
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|frame| nd.codec.decode(&nd.id, POSITION, payload(frame)).unwrap()[0].revision)
        .collect();
    assert_eq!(revisions, [1, 100]);
    tick(101);
    network.generation.fetch_add(1, Ordering::SeqCst);
    block_on(rt.0.lock().unwrap().pop().unwrap());
    tick(102);
    nd.forget_peer(&links[0].0);
    block_on(rt.0.lock().unwrap().pop().unwrap());
    tick(103);
    assert!(!discovery
        .0
        .observe("peer", &discovery.0.announcement(&[]), &[]));
    block_on(rt.0.lock().unwrap().pop().unwrap());
    assert_eq!(network.sent.lock().unwrap().len(), 2);
}

#[test]
fn smaller_negotiated_budget_repages_lists_or_refuses_an_oversized_position() {
    let cfg = config(20);
    let r = router(&cfg, "self");
    let nd = r.nd().unwrap();
    let discovery = Arc::new(Discovery(crate::protocol::PeerProtocols::new(Some(
        nd.protocol_features(),
    ))));
    let network = Arc::new(Network {
        quota: 319,
        ..Network::default()
    });
    nd.bind_session(&discovery, network.clone());
    let links = [connected("peer")];
    discovery.confirm(&links[0].0);
    nd.update_position(&[1.0; 20]).unwrap();
    let actions = nd.tick(&cfg, &links);
    assert!(matches!(actions.as_slice(), [OverlayAction::Disconnect { to }] if to == &links[0].0));
    let points: Vec<_> = (0..LIST_ROWS)
        .map(|i| point(&format!("{i:064}"), &[1.0; 20]))
        .collect();
    let rows: Vec<_> = points.iter().collect();
    let codec = nd.codec.for_link(Some(320));
    let pages = frames(codec.send(&nd.id, &links[0].0, LIST, &rows), LIST);
    assert_eq!(pages.len(), LIST_ROWS);
    for p in pages {
        assert!(envelope_wire::serialize(&p).unwrap().len() <= 320);
        assert!(nd.codec.decode(&nd.id, LIST, payload(&p)).is_some());
    }
}
