use std::sync::Arc;

use mistlib_core::engine::{network_inbox, QueuedNetworkEvent};
use mistlib_core::signaling::{MessageContent, Signaler};
use mistlib_core::transport::{NetworkEventHandler, Transport};
use tokio::sync::mpsc;

use crate::runtime::TokioRuntime;

use super::SessionCtx;

struct DummyActionHandler;
impl mistlib_core::overlay::ActionHandler for DummyActionHandler {
    fn handle_action(&self, _action: mistlib_core::action::OverlayAction) {}
}

impl super::MistEngine {
    /// Starts one session's stack (bootstrap signaling, transports, overlay
    /// tick machinery, room announce), then pumps that session's network
    /// events until it's torn down. `ctx.cancel` (set by
    /// `leave_room`/`leave_room_id`) is what ends this loop and the
    /// signaling loop spawned alongside it -- each session runs entirely
    /// independently of any other active room.
    pub async fn run(&self, ctx: Arc<SessionCtx>) -> crate::error::Result<()> {
        let network_rx = self.start_session(&ctx, false).await?;
        self.process_network_events(network_rx, ctx).await;
        Ok(())
    }

    /// Completes startup before the room layer reports readiness. The network
    /// pump is kept separate so ROOM_JOINED never waits for the session to end.
    /// `background`: see `BootstrapSignaler::connect`.
    pub(crate) async fn start_session(
        &self,
        ctx: &Arc<SessionCtx>,
        background: bool,
    ) -> crate::error::Result<mpsc::UnboundedReceiver<QueuedNetworkEvent>> {
        // Shared across rooms. Refuse an unsupported layout before announcing
        // the room and report it via the normal ROOM_JOIN_FAILED path.
        let storage_config = self.config.lock().unwrap().storage.clone();
        crate::storage::try_init_storage(&storage_config, None).await?;
        let (adapter, network_rx) = network_inbox(ctx.overlay.as_ref());
        let (sig_tx, sig_rx) = mpsc::channel::<MessageContent>(1024);
        ctx.reset_connection_loss_tracking();
        self.connect_bootstrap_signaler(ctx, sig_tx, background)
            .await?;
        self.start_transports(ctx, adapter).await?;
        self.start_overlay(ctx).await;
        self.announce_to_room(ctx).await?;
        self.spawn_signaling_loop(sig_rx, ctx.clone());
        Ok(network_rx)
    }

    async fn connect_bootstrap_signaler(
        &self,
        ctx: &SessionCtx,
        sig_tx: mpsc::Sender<MessageContent>,
        background: bool,
    ) -> crate::error::Result<()> {
        if let Some(signaler) = ctx.bootstrap_signaler.as_ref() {
            if let Some(webrtc) = ctx.link_selector.as_ref() {
                // Weak: the transport owns the signaler that stores this hook.
                let webrtc = Arc::downgrade(webrtc);
                signaler.set_on_session_reestablished(Arc::new(move || {
                    let Some(webrtc) = webrtc.upgrade() else {
                        return;
                    };
                    tokio::spawn(async move {
                        if let Err(err) = webrtc.announce_to_room().await {
                            tracing::warn!(
                                "NativeEngine: signaling reannounce failed after reconnect: {:?}",
                                err
                            );
                        }
                    });
                }));
            }
            signaler.connect(sig_tx, background).await?;
        }
        Ok(())
    }

    async fn start_transports(
        &self,
        ctx: &SessionCtx,
        adapter: Arc<dyn NetworkEventHandler>,
    ) -> crate::error::Result<()> {
        if let Some(wt) = ctx.link_selector.as_ref() {
            wt.start(adapter.clone()).await?;
        }
        ctx.transport.start(adapter).await?;
        Ok(())
    }

    async fn start_overlay(&self, ctx: &SessionCtx) {
        if let Some(ov) = ctx.overlay.as_ref() {
            let config = Arc::new(self.config.lock().unwrap().clone());
            let runtime = Arc::new(TokioRuntime::new(self.runtime.handle().clone()));
            ov.start(runtime, config, Arc::new(DummyActionHandler))
                .await;
        }
    }

    async fn announce_to_room(&self, ctx: &SessionCtx) -> crate::error::Result<()> {
        if let Some(wt) = ctx.link_selector.as_ref() {
            wt.announce_to_room().await?;
        }
        Ok(())
    }

    pub(super) fn spawn_signaling_loop(
        &self,
        mut sig_rx: mpsc::Receiver<MessageContent>,
        ctx: Arc<SessionCtx>,
    ) {
        let handler = ctx.ws_signaling_handler.clone();
        let cancel = ctx.cancel.clone();

        self.runtime.handle().spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    msg = sig_rx.recv() => {
                        let Some(msg) = msg else { break };
                        if let MessageContent::Data(ref d) = msg {
                            if let Some(selector) = ctx.link_selector.as_ref() {
                                selector.observe_signaling(d);
                            }
                            ctx.ensure_node_registered(&d.sender_id);
                        }
                        if let Err(err) = handler.handle_message(msg).await {
                            tracing::warn!("NativeEngine: ws signaling handler failed: {:?}", err);
                        }
                    }
                }
            }
        });
    }
}
