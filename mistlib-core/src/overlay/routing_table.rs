use crate::types::NodeId;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

/// SPEC-26: peers whose traffic must stay end-to-end sealed (peer relay).
pub type SealedPeers = Arc<RwLock<HashSet<NodeId>>>;

/// Learned routes kept per next hop. Sources are claimed by the sender, so one
/// neighbour must not be able to grow the table without limit or displace the
/// routes learned through others.
pub const MAX_ROUTES_PER_HOP: usize = 1024;

#[derive(Default)]
pub struct RoutingTable {
    pub connected_nodes: HashSet<NodeId>,
    routes: HashMap<NodeId, NodeId>,
    /// Number of entries in `routes` per next hop.
    routes_per_hop: HashMap<NodeId, usize>,
    sealed: SealedPeers,
}

impl RoutingTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_sealed_peers(&mut self, sealed: SealedPeers) {
        self.sealed = sealed;
    }

    /// A sealed peer that is not a direct neighbour never resolves to another
    /// next hop: plaintext multi-hop would bypass the E2E-encrypted relay link.
    pub fn is_sealed(&self, node: &NodeId) -> bool {
        !self.connected_nodes.contains(node)
            && self
                .sealed
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(node)
    }

    pub fn on_connected(&mut self, id: NodeId) {
        self.connected_nodes.insert(id);
    }

    pub fn on_disconnected(&mut self, id: &NodeId) {
        self.connected_nodes.remove(id);
        self.remove_route(id);
        self.clear_routes_via(id);
    }

    fn clear_routes_via(&mut self, hop: &NodeId) {
        if self.routes_per_hop.remove(hop).is_some() {
            self.routes.retain(|_, next_hop| next_hop != hop);
        }
    }

    pub fn add_route(&mut self, target: NodeId, next_hop: NodeId) {
        if target == next_hop || self.connected_nodes.contains(&target) || self.is_sealed(&target) {
            return;
        }
        if self.routes.get(&target) == Some(&next_hop) {
            return;
        }
        self.remove_route(&target);
        // Live routes come back with the next frame, so starting over costs
        // less than tracking recency for every received frame.
        if self
            .routes_per_hop
            .get(&next_hop)
            .is_some_and(|count| *count >= MAX_ROUTES_PER_HOP)
        {
            self.clear_routes_via(&next_hop);
        }
        *self.routes_per_hop.entry(next_hop.clone()).or_default() += 1;
        self.routes.insert(target, next_hop);
    }

    pub fn remove_route(&mut self, target: &NodeId) {
        let Some(hop) = self.routes.remove(target) else {
            return;
        };
        if let Some(count) = self.routes_per_hop.get_mut(&hop) {
            *count -= 1;
            if *count == 0 {
                self.routes_per_hop.remove(&hop);
            }
        }
    }

    pub fn get_next_hop(&self, node: &NodeId) -> Option<NodeId> {
        if self.connected_nodes.contains(node) {
            return Some(node.clone());
        }
        if self.is_sealed(node) {
            return None;
        }
        self.routes
            .get(node)
            .filter(|next_hop| self.connected_nodes.contains(*next_hop))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::{RoutingTable, MAX_ROUTES_PER_HOP};
    use crate::types::NodeId;

    #[test]
    fn direct_connection_is_preferred_as_next_hop() {
        let mut table = RoutingTable::new();
        table.on_connected(NodeId("peer-a".into()));
        table.add_route(NodeId("peer-a".into()), NodeId("relay".into()));

        assert_eq!(
            table.get_next_hop(&NodeId("peer-a".into())),
            Some(NodeId("peer-a".into()))
        );
    }

    #[test]
    fn routes_are_bounded_per_hop_without_displacing_other_hops() {
        let id = |s: String| NodeId(s);
        let (honest, attacker) = (id("honest".into()), id("attacker".into()));
        let mut table = RoutingTable::new();
        table.on_connected(honest.clone());
        table.on_connected(attacker.clone());
        table.add_route(id("peer".into()), honest.clone());
        for i in 0..MAX_ROUTES_PER_HOP * 3 + 1 {
            table.add_route(id(format!("fake-{i}")), attacker.clone());
            assert!(table.routes.len() <= MAX_ROUTES_PER_HOP + 1);
        }
        assert_eq!(table.get_next_hop(&id("peer".into())), Some(honest.clone()));

        // Moving a route and dropping hops keeps the counts consistent.
        table.add_route(id("peer".into()), attacker.clone());
        assert!(!table.routes_per_hop.contains_key(&honest));
        table.on_disconnected(&attacker);
        assert!(table.routes.is_empty() && table.routes_per_hop.is_empty());
    }

    #[test]
    fn learned_route_is_used_when_next_hop_is_connected() {
        let mut table = RoutingTable::new();
        table.on_connected(NodeId("relay".into()));
        table.add_route(NodeId("peer-c".into()), NodeId("relay".into()));

        assert_eq!(
            table.get_next_hop(&NodeId("peer-c".into())),
            Some(NodeId("relay".into()))
        );
    }

    #[test]
    fn routes_via_disconnected_hop_are_dropped() {
        let mut table = RoutingTable::new();
        let relay = NodeId("relay".into());
        let target = NodeId("peer-c".into());
        table.on_connected(relay.clone());
        table.add_route(target.clone(), relay.clone());

        table.on_disconnected(&relay);

        assert_eq!(table.get_next_hop(&target), None);
    }

    // 不変条件 (3): 自己ループは登録されない
    #[test]
    fn add_route_to_self_is_ignored() {
        let mut table = RoutingTable::new();
        let node = NodeId("a".into());
        table.add_route(node.clone(), node.clone());

        assert_eq!(table.get_next_hop(&node), None);
    }

    // 不変条件 (4): 直接接続済みノードへのルートは登録されない
    #[test]
    fn add_route_to_directly_connected_node_is_ignored() {
        let mut table = RoutingTable::new();
        let target = NodeId("peer".into());
        let relay = NodeId("relay".into());
        table.on_connected(target.clone());
        table.on_connected(relay.clone());
        table.add_route(target.clone(), relay.clone());

        // 直接接続優先であること（ルートではなく自身が返る）
        assert_eq!(table.get_next_hop(&target), Some(target));
    }

    // 不変条件 (5): target が切断されたとき、そのノードへのルートも消える
    #[test]
    fn on_disconnected_removes_routes_where_node_is_target() {
        let mut table = RoutingTable::new();
        let relay = NodeId("relay".into());
        let target = NodeId("peer-c".into());
        table.on_connected(relay.clone());
        table.on_connected(target.clone());
        table.add_route(NodeId("peer-d".into()), relay.clone());

        // target を直接切断し、target 宛てのルートが残らないことを確認
        // (ここでは connected から外れたあと get_next_hop が None になること)
        table.on_disconnected(&target);

        assert_eq!(table.get_next_hop(&target), None);
    }

    // 不変条件 (5) 追加: next_hop として使われていたノードが切断されると
    // そのノード経由のルートが別 target 分もすべて消える
    #[test]
    fn on_disconnected_removes_all_routes_via_that_hop() {
        let mut table = RoutingTable::new();
        let relay = NodeId("relay".into());
        table.on_connected(relay.clone());
        table.add_route(NodeId("peer-x".into()), relay.clone());
        table.add_route(NodeId("peer-y".into()), relay.clone());

        table.on_disconnected(&relay);

        assert_eq!(table.get_next_hop(&NodeId("peer-x".into())), None);
        assert_eq!(table.get_next_hop(&NodeId("peer-y".into())), None);
    }

    #[test]
    fn sealed_peer_never_resolves_to_another_hop_until_directly_connected() {
        let mut table = RoutingTable::new();
        let relay = NodeId("relay".into());
        let target = NodeId("peer-c".into());
        let sealed = super::SealedPeers::default();
        table.set_sealed_peers(sealed.clone());
        table.on_connected(relay.clone());
        table.add_route(target.clone(), relay.clone());
        sealed.write().unwrap().insert(target.clone());
        assert_eq!(table.get_next_hop(&target), None);
        // Learning cannot install a plaintext route while sealed.
        table.remove_route(&target);
        table.add_route(target.clone(), relay.clone());
        sealed.write().unwrap().clear();
        assert_eq!(table.get_next_hop(&target), None);
        table.add_route(target.clone(), relay.clone());
        assert_eq!(table.get_next_hop(&target), Some(relay.clone()));
        sealed.write().unwrap().insert(target.clone());
        table.on_connected(target.clone());
        assert_eq!(table.get_next_hop(&target), Some(target));
    }
}
