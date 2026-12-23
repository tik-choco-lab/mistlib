//! Shared network ingress for native and WASM engines. A receive may wait
//! behind earlier work while a peer leaves and rejoins with the same ID.
use crate::overlay::nd::{Arrival, NdStrategy};
use crate::overlay::OverlayRouter;
use crate::transport::{NetworkEvent, NetworkEventHandler};
use std::sync::{Arc, Weak};
use tokio::sync::mpsc;

pub type QueuedNetworkEvent = (NetworkEvent, Option<Arrival>);

struct Sender {
    tx: mpsc::UnboundedSender<QueuedNetworkEvent>,
    nd: Option<Weak<NdStrategy>>,
}

impl NetworkEventHandler for Sender {
    fn on_event(&self, event: NetworkEvent) {
        let arrival = self
            .nd
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|nd| nd.arrival());
        if self.tx.send((event, arrival)).is_err() {
            tracing::debug!("dropping network event: engine receiver closed");
            crate::stats::STATS.add_dropped_receive_event();
        }
    }
}

pub fn network_inbox(
    router: Option<&Arc<OverlayRouter>>,
) -> (
    Arc<dyn NetworkEventHandler>,
    mpsc::UnboundedReceiver<QueuedNetworkEvent>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let nd = router.and_then(|r| r.nd()).map(Arc::downgrade);
    (Arc::new(Sender { tx, nd }), rx)
}
