use super::{EngineEvent, EngineEventHandler, MistEngine};
use crate::types::NodeId;
use std::sync::Arc;

pub(super) struct DummyEngineEventHandler;

impl EngineEventHandler for DummyEngineEventHandler {
    fn on_event(&self, _event: EngineEvent) {}
}

impl MistEngine {
    /// Clones the event handler out of its Mutex and fires an event,
    /// ensuring the lock is not held during the handler invocation.
    pub(super) fn emit(&self, event: EngineEvent) {
        self.handler().on_event(event);
    }

    /// Like [`Self::emit`], for a message handed over by the neighbour `via`.
    pub(super) fn emit_message(&self, event: EngineEvent, via: &NodeId) {
        self.handler().on_message(event, via);
    }

    fn handler(&self) -> Arc<dyn EngineEventHandler> {
        self.event_handler
            .lock()
            .expect("event_handler lock poisoned")
            .clone()
    }
}
