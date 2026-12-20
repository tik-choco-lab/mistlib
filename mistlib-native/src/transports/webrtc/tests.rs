use super::*;
use async_trait::async_trait;
use mistlib_core::{
    error::Result as MistResult,
    signaling::{MessageContent, Signaler},
    types::NodeId,
};
use std::sync::Arc;

pub struct MockSignaler;

#[async_trait]
impl Signaler for MockSignaler {
    async fn send_signaling(&self, _to: &NodeId, _msg: MessageContent) -> MistResult<()> {
        Ok(())
    }

    async fn close(&self) -> MistResult<()> {
        Ok(())
    }
}

/// Tests that end without closing their peer connections keep those sockets
/// open until the process exits. Under `cargo test`, which runs every test in
/// one process, they add up past the usual soft limit of 1024.
#[cfg(unix)]
pub(super) fn raise_open_file_limit() {
    const WANTED: libc::rlim_t = 8192;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid rlimit for both calls.
        unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < WANTED {
                limit.rlim_cur = WANTED.min(limit.rlim_max);
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }
        }
    });
}

pub fn make_transport() -> WebRtcTransport {
    WebRtcTransport::new(Arc::new(MockSignaler), NodeId("local".to_string()))
}

pub mod basic;
pub mod cleanup;
pub mod conn_timing;
pub mod disconnect;
pub mod ice_restart;
pub mod ice_servers;
pub mod limits;
pub mod message_size;
pub mod peer_restart;
pub mod pending_candidates;
pub mod publish;
pub mod reorder;
pub mod send_queues;
pub mod signaling;
pub mod sweeper;
pub mod takeover;
pub mod turn_transports;
