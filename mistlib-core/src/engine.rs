use crate::config::Config;
use crate::overlay::node_store::NodeStore;
use crate::runtime::AsyncRuntime;
use crate::types::NodeId;
use std::collections::HashSet;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

mod action;
mod events;
mod inbox;
mod lifecycle;
mod network;
mod tick;
mod types;

pub use inbox::{network_inbox, QueuedNetworkEvent};
pub use types::{EngineEvent, EngineEventHandler, EngineState, RunningContext};

use events::DummyEngineEventHandler;

pub struct MistEngine {
    pub self_id: Arc<Mutex<NodeId>>,
    pub config: Arc<Mutex<Config>>,
    pub node_store: Arc<Mutex<NodeStore>>,
    pub state: Arc<Mutex<EngineState>>,
    pub runtime: Arc<dyn AsyncRuntime>,
    pub aoi_nodes: Arc<Mutex<HashSet<NodeId>>>,
    run_generation: AtomicU64,
    connection_loss: crate::events::ConnectionLossTracker,
    signaling_quota: crate::signaling::SignalingQuota,
    // Synchronous per-peer admission, with one async transport writer per queue.
    send_queues: action::SendQueues,
    // Inner Arc lets us clone the handler out of the Mutex before calling on_event,
    // so the lock is not held during the (potentially slow) handler invocation.
    event_handler: Arc<Mutex<Arc<dyn EngineEventHandler>>>,
    // Signals when the previous leave_room()'s disconnect cleanup has
    // finished, so a subsequent run() can wait for it instead of racing it.
    cleanup_done: Mutex<Option<oneshot::Receiver<()>>>,
}

impl MistEngine {
    pub fn new(runtime: Arc<dyn AsyncRuntime>) -> Arc<Self> {
        Arc::new(Self {
            self_id: Arc::new(Mutex::new(NodeId("local".to_string()))),
            config: Arc::new(Mutex::new(Config::new_default())),
            node_store: Arc::new(Mutex::new(NodeStore::new())),
            state: Arc::new(Mutex::new(EngineState::Idle)),
            runtime,
            aoi_nodes: Arc::new(Mutex::new(HashSet::new())),
            run_generation: AtomicU64::new(0),
            connection_loss: Default::default(),
            signaling_quota: Default::default(),
            send_queues: Default::default(),
            event_handler: Arc::new(Mutex::new(Arc::new(DummyEngineEventHandler))),
            cleanup_done: Mutex::new(None),
        })
    }

    pub fn set_event_handler(&self, handler: Arc<dyn EngineEventHandler>) {
        *self
            .event_handler
            .lock()
            .expect("event_handler lock poisoned") = handler;
    }

    /// The active session's geometry. Look up the running router rather
    /// than mutable configuration, which may describe a future join.
    pub fn nd(&self) -> Option<Arc<crate::overlay::nd::NdStrategy>> {
        self.running_context()?.overlay.as_ref()?.nd().cloned()
    }

    /// Returns the current `RunningContext` if the engine is running, otherwise `None`.
    pub(super) fn running_context(&self) -> Option<Arc<RunningContext>> {
        let state = self.state.lock().expect("state lock poisoned");
        if let EngineState::Running(c) = &*state {
            Some(c.clone())
        } else {
            None
        }
    }
}
