pub use crate::config::DEFAULT_NOSTR_RELAY_LIST_URL as DEFAULT_RELAY_LIST_URL;
use crate::error::{MistError, Result};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};

const MAX_RELAYS: usize = 64;
/// Relay list URLs whose last good result is kept in [`cached_relay_list`].
const MAX_CACHED_RELAY_LISTS: usize = 8;

type RelayListCache = Mutex<VecDeque<(String, Vec<String>)>>;

fn relay_list_cache() -> &'static RelayListCache {
    static CACHE: OnceLock<RelayListCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Records the relays last fetched successfully from `url` for this process.
/// At most [`MAX_CACHED_RELAY_LISTS`] URLs are kept; the oldest is dropped.
pub fn remember_relay_list(url: &str, relays: &[String]) {
    let Ok(mut cache) = relay_list_cache().lock() else {
        return;
    };
    cache.retain(|(cached, _)| cached != url);
    if cache.len() >= MAX_CACHED_RELAY_LISTS {
        cache.pop_front();
    }
    cache.push_back((url.to_string(), relays.to_vec()));
}

/// The relays last fetched successfully from `url` in this process, if any.
pub fn cached_relay_list(url: &str) -> Option<Vec<String>> {
    let cache = relay_list_cache().lock().ok()?;
    cache
        .iter()
        .find(|(cached, _)| cached == url)
        .map(|(_, relays)| relays.clone())
}

/// What [`resolve_relay_sources`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRelays {
    /// Inline relays followed by the listed ones, not yet normalized.
    pub relays: Vec<String>,
    /// Set when the list could not be fetched or parsed but resolution went on
    /// with the inline relays or the last good list. Meant for a log warning.
    pub warning: Option<String>,
}

/// Why [`resolve_relay_sources`] found no relay to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayListFailure {
    /// The list could not be downloaded. Holds the full diagnostic message.
    Fetch(String),
    /// The list was downloaded but held no usable relay. Holds the message.
    Parse(String),
}

impl std::fmt::Display for RelayListFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fetch(message) | Self::Parse(message) => f.write_str(message),
        }
    }
}

const NO_RELAY_HINT: &str = "no relays are configured and no earlier list from this URL is \
available. Set signaling.nostr.relays to one or more ws:// or wss:// relays, or check access to \
the relay list URL";

/// Combines inline relays with the result of fetching the relay list at `url`.
///
/// `fetched` is the response body, or a description of why the download failed.
/// A good list is remembered (see [`remember_relay_list`]). When the download
/// or parsing fails, the last good list from the same URL is used instead, so a
/// temporary outage of the list host does not stop a reconnect. Resolution
/// fails only when there are no inline relays and no earlier list.
pub fn resolve_relay_sources(
    inline: Vec<String>,
    url: &str,
    fetched: std::result::Result<String, String>,
) -> std::result::Result<ResolvedRelays, RelayListFailure> {
    let failure = match fetched {
        Ok(json) => match parse_relay_list_json(&json) {
            Ok(list) => {
                remember_relay_list(url, &list);
                let mut relays = inline;
                relays.extend(list);
                return Ok(ResolvedRelays {
                    relays,
                    warning: None,
                });
            }
            Err(err) => RelayListFailure::Parse(format!(
                "Nostr relay list from {url} could not be parsed: {err}"
            )),
        },
        Err(err) => {
            RelayListFailure::Fetch(format!("Nostr relay list fetch from {url} failed: {err}"))
        }
    };
    if let Some(list) = cached_relay_list(url) {
        let mut relays = inline;
        relays.extend(list);
        return Ok(ResolvedRelays {
            relays,
            warning: Some(format!(
                "{failure}; using the list last fetched from this URL"
            )),
        });
    }
    if !inline.is_empty() {
        return Ok(ResolvedRelays {
            relays: inline,
            warning: Some(format!("{failure}; using the configured relays only")),
        });
    }
    Err(match failure {
        RelayListFailure::Fetch(message) => {
            RelayListFailure::Fetch(format!("{message}; {NO_RELAY_HINT}"))
        }
        RelayListFailure::Parse(message) => {
            RelayListFailure::Parse(format!("{message}; {NO_RELAY_HINT}"))
        }
    })
}

pub fn parse_relay_list_json(json: &str) -> Result<Vec<String>> {
    let value: Value = serde_json::from_str(json)?;
    let mut relays = Vec::new();
    collect_relays(&value, &mut relays);
    normalize_relays(relays)
}

pub fn normalize_relays(relays: Vec<String>) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for relay in relays {
        let relay = relay.trim().to_string();
        if relay.is_empty() || !is_relay_url(&relay) || !seen.insert(relay.clone()) {
            continue;
        }
        out.push(relay);
        if out.len() >= MAX_RELAYS {
            break;
        }
    }
    if out.is_empty() {
        return Err(MistError::Signaling(
            "Nostr relay list did not contain any ws:// or wss:// relays".to_string(),
        ));
    }
    Ok(out)
}

/// Returns whether a WebSocket relay URL has a loopback host.
pub fn is_local_relay(relay: &str) -> bool {
    let relay = relay.trim().to_ascii_lowercase();
    let Some(rest) = relay
        .strip_prefix("ws://")
        .or_else(|| relay.strip_prefix("wss://"))
    else {
        return false;
    };
    host_from_authority(rest.split('/').next().unwrap_or(rest)).is_some_and(|host| {
        host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// Why the relays were restricted by [`relays_for_placeholder_invite`].
pub const PLACEHOLDER_INVITE_HINT: &str = "the built-in placeholder invite is public, so only \
loopback relays are used with it. Set signaling.nostr.inviteSalt and inviteCode to your own values";

/// Keeps only loopback relays, for use with the built-in placeholder invite.
/// Anyone could find and join those rooms on a shared relay.
pub fn relays_for_placeholder_invite(relays: Vec<String>) -> Result<Vec<String>> {
    let (local, _) = split_local_relays(relays);
    if local.is_empty() {
        return Err(MistError::Config(format!(
            "no usable Nostr relay: {PLACEHOLDER_INVITE_HINT}"
        )));
    }
    Ok(local)
}

/// Split already-normalized relay URLs into loopback and other relays.
pub fn split_local_relays(relays: Vec<String>) -> (Vec<String>, Vec<String>) {
    relays.into_iter().partition(|relay| is_local_relay(relay))
}

fn collect_relays(value: &Value, relays: &mut Vec<String>) {
    match value {
        Value::String(url) => relays.push(url.clone()),
        Value::Array(items) => {
            for item in items {
                collect_relays(item, relays);
            }
        }
        Value::Object(map) => {
            for key in ["relays", "servers", "nostrRelays"] {
                if let Some(value) = map.get(key) {
                    collect_relays(value, relays);
                }
            }
            if let Some(Value::Object(nostr)) = map.get("nostr") {
                if let Some(value) = nostr.get("relays") {
                    collect_relays(value, relays);
                }
            }
            if let Some(Value::String(url)) = map.get("url") {
                relays.push(url.clone());
            }
        }
        _ => {}
    }
}

fn is_relay_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("ws://")
        .or_else(|| url.strip_prefix("wss://"))
    else {
        return false;
    };
    host_from_authority(rest.split('/').next().unwrap_or(rest)).is_some()
}

fn host_from_authority(authority: &str) -> Option<&str> {
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::{
        cached_relay_list, is_local_relay, normalize_relays, parse_relay_list_json,
        relays_for_placeholder_invite, remember_relay_list, resolve_relay_sources,
        split_local_relays, RelayListFailure, DEFAULT_RELAY_LIST_URL, MAX_CACHED_RELAY_LISTS,
    };
    use crate::error::MistError;

    // The cache is process-wide, so every test uses its own URLs.

    #[test]
    fn remembers_relay_lists_per_url_with_a_bound() {
        let first = "https://cache-bound.example/0.json";
        assert_eq!(cached_relay_list(first), None);
        remember_relay_list(first, &["wss://a.example".to_string()]);
        assert_eq!(
            cached_relay_list(first),
            Some(vec!["wss://a.example".to_string()])
        );
        remember_relay_list(first, &["wss://b.example".to_string()]);
        assert_eq!(
            cached_relay_list(first),
            Some(vec!["wss://b.example".to_string()])
        );
        for i in 1..=MAX_CACHED_RELAY_LISTS * 2 {
            remember_relay_list(
                &format!("https://cache-bound.example/{i}.json"),
                &["wss://c.example".to_string()],
            );
        }
        assert_eq!(cached_relay_list(first), None);
    }

    #[test]
    fn fetch_failure_falls_back_to_last_good_list() {
        let url = "https://fallback-cached.example/relays.json";
        let ok =
            resolve_relay_sources(vec![], url, Ok(r#"["wss://listed.example"]"#.into())).unwrap();
        assert_eq!(ok.relays, ["wss://listed.example"]);
        assert_eq!(ok.warning, None);

        let fallback =
            resolve_relay_sources(vec![], url, Err("connection refused".into())).unwrap();
        assert_eq!(fallback.relays, ["wss://listed.example"]);
        let warning = fallback.warning.unwrap();
        assert!(warning.contains(url), "{warning}");
        assert!(warning.contains("connection refused"), "{warning}");

        let unparsable = resolve_relay_sources(
            vec!["wss://inline.example".into()],
            url,
            Ok("<html>".into()),
        )
        .unwrap();
        assert_eq!(
            unparsable.relays,
            ["wss://inline.example", "wss://listed.example"]
        );
        assert!(unparsable.warning.unwrap().contains("could not be parsed"));
    }

    #[test]
    fn fetch_failure_uses_inline_relays_without_cache() {
        let url = "https://fallback-inline.example/relays.json";
        let resolved = resolve_relay_sources(
            vec!["wss://inline.example".into()],
            url,
            Err("timed out".into()),
        )
        .unwrap();
        assert_eq!(resolved.relays, ["wss://inline.example"]);
        assert!(resolved.warning.unwrap().contains("configured relays only"));
    }

    #[test]
    fn failure_without_any_relay_names_url_and_setting() {
        let url = "https://fallback-none.example/relays.json";
        let err = resolve_relay_sources(vec![], url, Err("timed out".into())).unwrap_err();
        let RelayListFailure::Fetch(message) = &err else {
            panic!("{err:?}");
        };
        assert!(message.contains(url), "{message}");
        assert!(message.contains("timed out"), "{message}");
        assert!(message.contains("signaling.nostr.relays"), "{message}");

        let err = resolve_relay_sources(vec![], url, Ok("{}".into())).unwrap_err();
        assert!(matches!(err, RelayListFailure::Parse(_)), "{err:?}");
        assert!(err.to_string().contains("signaling.nostr.relays"));
        assert_eq!(cached_relay_list(url), None);
    }

    #[test]
    fn parses_array_relay_list() {
        let relays = parse_relay_list_json(
            r#"["wss://relay-a.example"," ws://127.0.0.1:7777 ","https://bad"]"#,
        )
        .unwrap();

        assert_eq!(
            relays,
            vec![
                "wss://relay-a.example".to_string(),
                "ws://127.0.0.1:7777".to_string()
            ]
        );
    }

    #[test]
    fn parses_object_relay_list_variants() {
        let relays = parse_relay_list_json(
            r#"{
                "relays": [{"url":"wss://relay-a.example"}, "wss://relay-b.example"],
                "nostr": {"relays": ["wss://relay-c.example"]}
            }"#,
        )
        .unwrap();

        assert_eq!(relays.len(), 3);
        assert!(relays.contains(&"wss://relay-a.example".to_string()));
        assert!(relays.contains(&"wss://relay-c.example".to_string()));
    }

    #[test]
    fn relay_list_deduplicates_and_rejects_empty_result() {
        let relays = normalize_relays(vec![
            "wss://relay-a.example".to_string(),
            "wss://relay-a.example".to_string(),
        ])
        .unwrap();
        assert_eq!(relays, vec!["wss://relay-a.example".to_string()]);

        assert!(parse_relay_list_json(r#"{"relays":["https://not-relay"]}"#).is_err());
        assert!(parse_relay_list_json(r#"{"relays":["wss://","ws://:7777"]}"#).is_err());
    }

    #[test]
    fn detects_only_loopback_relay_hosts() {
        for relay in [
            " ws://LOCALHOST:7777 ",
            "wss://127.42.3.4",
            "ws://[::1]:7777/path",
            "WS://user@localhost/",
        ] {
            assert!(is_local_relay(relay), "{relay}");
        }
        for relay in [
            "http://localhost",
            "ws://localhost.example",
            "ws://127.0.0.1.example",
            "ws://[::2]",
            "ws://128.0.0.1",
            "ws://",
        ] {
            assert!(!is_local_relay(relay), "{relay}");
        }
    }

    #[test]
    fn normalized_relays_are_partitioned_for_initial_phase() {
        let relays = normalize_relays(vec![
            " wss://remote.example ".into(),
            "ws://localhost:7777".into(),
            "ws://localhost:7777".into(),
            "https://localhost".into(),
            "ws://127.10.2.3".into(),
        ])
        .unwrap();
        let (local, remote) = split_local_relays(relays);
        assert_eq!(local, ["ws://localhost:7777", "ws://127.10.2.3"]);
        assert_eq!(remote, ["wss://remote.example"]);
    }

    #[test]
    fn placeholder_invite_never_reaches_a_shared_relay() {
        let local = relays_for_placeholder_invite(vec![
            "wss://remote.example".into(),
            "ws://[::1]:7".into(),
        ])
        .unwrap();
        assert_eq!(local, ["ws://[::1]:7"]);
        let err = relays_for_placeholder_invite(vec!["wss://remote.example".into()]).unwrap_err();
        assert!(
            matches!(&err, MistError::Config(m) if m.contains("inviteCode")),
            "{err}"
        );
    }

    #[test]
    fn default_relay_list_url_is_the_tik_choco_endpoint() {
        assert_eq!(
            DEFAULT_RELAY_LIST_URL,
            "https://data.tik-choco.com/server/relays.json"
        );
    }
}
