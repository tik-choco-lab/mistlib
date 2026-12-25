use super::WasmNostrSignaler;
use futures::future::{select, Either};
use gloo_timers::future::TimeoutFuture;
use mistlib_core::signaling::nostr::{
    normalize_relays, relays_for_placeholder_invite, resolve_relay_sources, split_local_relays,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

const FETCH_TIMEOUT_MS: u32 = 10_000;
const MAX_RELAY_LIST_BYTES: usize = 256 * 1024;

impl WasmNostrSignaler {
    pub(super) fn local_inline_relays(&self) -> Vec<String> {
        split_local_relays(normalize_relays(self.relays.clone()).unwrap_or_default()).0
    }

    pub(super) async fn resolve_relays(&self) -> Result<Vec<String>, JsValue> {
        let mut relays = self.relays.clone();
        if let Some(url) = &self.relay_list_url {
            let fetched = fetch_relay_list(url)
                .await
                .map_err(|err| err.as_string().unwrap_or_else(|| format!("{err:?}")));
            let resolved = resolve_relay_sources(relays, url, fetched)
                .map_err(|err| JsValue::from_str(&format!("WasmNostrSignaler: {err}")))?;
            if let Some(warning) = &resolved.warning {
                web_sys::console::warn_1(&format!("WasmNostrSignaler: {warning}").into());
            }
            relays = resolved.relays;
        }
        normalize_relays(relays)
            .and_then(|relays| {
                if self.local_relays_only {
                    relays_for_placeholder_invite(relays)
                } else {
                    Ok(relays)
                }
            })
            .map_err(|err| JsValue::from_str(&err.to_string()))
    }
}

async fn fetch_relay_list(url: &str) -> Result<String, JsValue> {
    match select(
        Box::pin(fetch_relay_list_inner(url)),
        Box::pin(TimeoutFuture::new(FETCH_TIMEOUT_MS)),
    )
    .await
    {
        Either::Left((result, _)) => result,
        Either::Right((_, _)) => Err(JsValue::from_str(
            "WasmNostrSignaler: relay list fetch timed out",
        )),
    }
}

async fn fetch_relay_list_inner(url: &str) -> Result<String, JsValue> {
    let window = web_sys::window()
        .ok_or_else(|| JsValue::from_str("WasmNostrSignaler: window is unavailable"))?;
    // The relay list host sends Last-Modified without Cache-Control, so the
    // default cache mode lets browsers reuse a stale list for hours via
    // heuristic freshness. no-cache always revalidates (cheap 304 when unchanged).
    let init = web_sys::RequestInit::new();
    init.set_cache(web_sys::RequestCache::NoCache);
    let response = JsFuture::from(window.fetch_with_str_and_init(url, &init)).await?;
    let response: web_sys::Response = response.dyn_into()?;
    if !response.ok() {
        return Err(JsValue::from_str(&format!(
            "WasmNostrSignaler: relay list fetch failed with status {}",
            response.status()
        )));
    }
    let text = JsFuture::from(response.text()?).await?;
    let text = text
        .as_string()
        .ok_or_else(|| JsValue::from_str("WasmNostrSignaler: relay list response is not text"))?;
    if text.len() > MAX_RELAY_LIST_BYTES {
        return Err(JsValue::from_str(
            "WasmNostrSignaler: relay list response is too large",
        ));
    }
    Ok(text)
}
