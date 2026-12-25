use std::collections::HashMap;
use std::sync::Mutex;

use bytes::Bytes;
use mistlib_core::action::OverlayAction;
use mistlib_core::error::{MistError, Result};
use mistlib_core::transport::send::{closed_send, SendFuture, SendReservation};
use mistlib_core::types::{DeliveryMethod, NodeId};
use tokio::sync::{mpsc, oneshot};

use super::webrtc::SendCommit;

pub(super) const SEND_QUEUE: usize = 1024;

pub(super) struct Queued {
    pub(super) data: Bytes,
    pub(super) method: DeliveryMethod,
    pub(super) done: Option<oneshot::Sender<Result<()>>>,
}

pub(super) type RetainedTails = Mutex<HashMap<NodeId, oneshot::Receiver<()>>>;

fn check(size: usize, limit: u32) -> Result<()> {
    if size > limit as usize {
        Err(MistError::MessageTooLarge { size, limit })
    } else {
        Ok(())
    }
}

pub(super) trait SendQueue: Sync {
    fn sender(&self, node: &NodeId) -> Result<(mpsc::Sender<Queued>, u32)>;
    fn retained_tails(&self) -> &RetainedTails;

    async fn reserve_overlay_send(&self, node: &NodeId, _bytes: usize) -> Result<SendReservation> {
        let (tx, limit) = self.sender(node)?;
        let slot = tx.reserve_owned().await.map_err(|_| closed_send())?;
        let node = node.clone();
        Ok(Box::new(move |action| {
            let OverlayAction::SendMessage {
                to, data, method, ..
            } = action
            else {
                return Err(closed_send());
            };
            if to != node {
                return Err(closed_send());
            }
            check(data.len(), limit)?;
            let (done, receipt) = oneshot::channel();
            slot.send(Queued {
                data,
                method,
                done: Some(done),
            });
            Ok(receipt)
        }))
    }

    async fn enqueue(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        let (tx, limit) = self.sender(node)?;
        check(data.len(), limit)?;
        tx.send(Queued {
            data,
            method,
            done: None,
        })
        .await
        .map_err(|_| closed_send())
    }

    /// Like [`Self::enqueue`] but returns a `'static` future, chained after
    /// the previous retained send to the same peer so call order is kept.
    fn retain(
        &self,
        node: &NodeId,
        data: Bytes,
        method: DeliveryMethod,
    ) -> SendFuture<'static, Result<()>> {
        let sender = self.sender(node);
        let (done, next) = oneshot::channel();
        let previous = self
            .retained_tails()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node.clone(), next);
        Box::pin(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let result = async {
                let (tx, limit) = sender?;
                check(data.len(), limit)?;
                tx.send(Queued {
                    data,
                    method,
                    done: None,
                })
                .await
                .map_err(|_| closed_send())
            }
            .await;
            let _ = done.send(());
            result
        })
    }

    fn try_enqueue(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        let (tx, limit) = self.sender(node)?;
        check(data.len(), limit)?;
        tx.try_send(Queued {
            data,
            method,
            done: None,
        })
        .map_err(|_| MistError::Internal(format!("Send queue full or closed for {node}")))
    }

    fn try_enqueue_with(
        &self,
        node: &NodeId,
        build: impl FnOnce(&dyn Fn(usize) -> Result<()>, SendCommit<'_>) -> Result<()>,
    ) -> Result<()> {
        let (tx, limit) = self.sender(node)?;
        let permit = tx
            .try_reserve_owned()
            .map_err(|_| MistError::Internal(format!("Send queue full or closed for {node}")))?;
        build(
            &|size| check(size, limit),
            Box::new(move |data, method| {
                permit.send(Queued {
                    data,
                    method,
                    done: None,
                });
                Ok(())
            }),
        )
    }

    async fn send_wait_with(
        &self,
        node: &NodeId,
        build: impl FnOnce(&dyn Fn(usize) -> Result<()>, SendCommit<'_>) -> Result<()>,
    ) -> Result<()> {
        let (tx, limit) = self.sender(node)?;
        let permit = tx.reserve_owned().await.map_err(|_| closed_send())?;
        let (done, receipt) = oneshot::channel();
        build(
            &|size| check(size, limit),
            Box::new(move |data, method| {
                permit.send(Queued {
                    data,
                    method,
                    done: Some(done),
                });
                Ok(())
            }),
        )?;
        receipt.await.map_err(|_| closed_send())?
    }

    async fn send_wait(&self, node: &NodeId, data: Bytes, method: DeliveryMethod) -> Result<()> {
        let (tx, limit) = self.sender(node)?;
        check(data.len(), limit)?;
        let (done, receipt) = oneshot::channel();
        tx.send(Queued {
            data,
            method,
            done: Some(done),
        })
        .await
        .map_err(|_| closed_send())?;
        receipt.await.map_err(|_| closed_send())?
    }
}
