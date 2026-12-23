use super::{
    dispatch_event, EVENT_ALL_CONNECTIONS_LOST, EVENT_AOI_ENTERED, EVENT_AOI_LEFT, EVENT_AOI_NODES,
    EVENT_NEIGHBORS,
};
use super::{rust_node_id, SessionCtx, ENGINE};

impl SessionCtx {
    fn connected_ids(&self) -> std::collections::HashSet<mistlib_core::NodeId> {
        if self.nd().is_some() {
            // This timer can run just before the overlay timer. Use the
            // current transport state to avoid one last stale AOI update.
            if let Some(links) = &self.link_selector {
                return links
                    .get_active_connection_states()
                    .into_iter()
                    .filter(|(_, state)| *state == mistlib_core::ConnectionState::Connected)
                    .map(|(id, _)| id)
                    .collect();
            }
        }
        self.overlay
            .as_ref()
            .map(|overlay| {
                overlay
                    .routing_table
                    .lock()
                    .unwrap()
                    .connected_nodes
                    .clone()
            })
            .unwrap_or_default()
    }

    pub async fn check_and_dispatch_aoi(&self) {
        let connected_ids = self.connected_ids();
        if let Some(nd) = self.nd() {
            for event in nd.aoi_events(&self.aoi_nodes, &connected_ids) {
                if self.cancel.is_cancelled() {
                    break;
                }
                let (code, from, payload) = event.into_application_event();
                dispatch_event(code, &self.room_id, &from, &payload);
            }
            return;
        }

        let (aoi_entered, aoi_left) = {
            let mut store = self.node_store.lock().unwrap();
            let expire_duration = {
                let cfg = ENGINE.config.lock().unwrap();
                web_time::Duration::from_secs_f32(cfg.limits.expire_node_seconds.max(0.0))
            };
            for id in &connected_ids {
                store.touch_node(id);
            }
            store.retain_recent(expire_duration);

            let cfg = ENGINE.config.lock().unwrap();
            let aoi_range = cfg.dnve.aoi_range;

            let self_id = ENGINE.self_id.lock().unwrap().clone();
            let current_aoi = store.get_nodes_in_range(&self_id, aoi_range);

            let mut aoi_lock = self.aoi_nodes.lock().unwrap();
            let entered: Vec<_> = current_aoi
                .iter()
                .filter(|id| !aoi_lock.contains(*id))
                .cloned()
                .collect();
            let left: Vec<_> = aoi_lock
                .iter()
                .filter(|id| !current_aoi.contains(*id))
                .cloned()
                .collect();
            *aoi_lock = current_aoi;
            (entered, left)
        };

        for id in aoi_entered {
            dispatch_event(EVENT_AOI_ENTERED, &self.room_id, &id, b"entered");
        }
        for id in aoi_left {
            dispatch_event(EVENT_AOI_LEFT, &self.room_id, &id, b"left");
        }

        {
            let store = self.node_store.lock().unwrap();
            let aoi_lock = self.aoi_nodes.lock().unwrap();
            let json = store.get_nodes_json(&aoi_lock).into_bytes();
            dispatch_event(EVENT_AOI_NODES, &self.room_id, &rust_node_id(), &json);
        }

        if let Some(l1) = self.l1_notifier.as_ref() {
            let store = self.node_store.lock().unwrap();
            let aoi_lock = self.aoi_nodes.lock().unwrap();
            for id in &*aoi_lock {
                if let Some(n) = store.nodes.get(id) {
                    l1.notify_node_position_updated(id, n.position.x, n.position.y, n.position.z);
                }
            }
        }
    }

    pub async fn check_and_dispatch_neighbors(&self) {
        let connected_ids = self.connected_ids();

        if self.connection_loss.update(connected_ids.len()) {
            let from = ENGINE.self_id.lock().unwrap().clone();
            dispatch_event(
                EVENT_ALL_CONNECTIONS_LOST,
                &self.room_id,
                &from,
                mistlib_core::events::ALL_CONNECTIONS_LOST_PAYLOAD,
            );
        }

        let nodes = if let Some(nd) = self.nd() {
            nd.neighbors_json(&connected_ids)
        } else {
            let store = self.node_store.lock().unwrap();
            store.get_connected_nodes_json(&connected_ids).into_bytes()
        };

        if !nodes.is_empty() {
            dispatch_event(EVENT_NEIGHBORS, &self.room_id, &rust_node_id(), &nodes);
        }
    }
}
