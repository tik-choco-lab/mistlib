use async_trait::async_trait;
use mistlib_core::error::{MistError, Result};
use mistlib_core::node_identity::{self, NodeIdentity, NodeSigner, PUBLIC_KEY_LEN, SIGNATURE_LEN};
use std::sync::Arc;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;

struct JsSigner(js_sys::Function);

#[async_trait(?Send)]
impl NodeSigner for JsSigner {
    async fn sign(&self, message: &[u8]) -> Result<[u8; SIGNATURE_LEN]> {
        let failed =
            |err: JsValue| MistError::Signaling(format!("the node signer failed: {err:?}"));
        let message = js_sys::Uint8Array::from(message);
        let returned = self.0.call1(&JsValue::NULL, &message).map_err(failed)?;
        // `resolve` also accepts a plain value.
        let signature = JsFuture::from(js_sys::Promise::resolve(&returned))
            .await
            .map_err(failed)?;
        js_sys::Uint8Array::new(&signature)
            .to_vec()
            .try_into()
            .map_err(|_| MistError::Signaling("the node signer must return 64 bytes".into()))
    }
}

pub fn node_id_for_public_key(public_key: &[u8]) -> std::result::Result<String, JsValue> {
    let public_key: &[u8; PUBLIC_KEY_LEN] = public_key
        .try_into()
        .map_err(|_| JsValue::from_str("the node public key must be 32 bytes (Ed25519)"))?;
    Ok(node_identity::node_id_for_public_key(public_key).0)
}

pub fn set_node_identity(
    public_key: &[u8],
    sign: &js_sys::Function,
) -> std::result::Result<String, JsValue> {
    let identity = NodeIdentity::new(public_key, Arc::new(JsSigner(sign.clone())))
        .map_err(|err| JsValue::from_str(&err.to_string()))?;
    let node_id = identity.node_id().0;
    super::store_node_identity(Some(Arc::new(identity)));
    Ok(node_id)
}

pub fn clear_node_identity() {
    super::store_node_identity(None);
}
