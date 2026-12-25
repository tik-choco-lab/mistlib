use crate::error::MistError;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

/// Local link between a browser and a native node on the same machine, for
/// browsers that cannot use WebRTC (`transport::local_link`).
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct LocalLinkConfig {
    /// Browser side: the native node's address, `ws://127.0.0.1:<port>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect: Option<String>,
    /// Native side: the loopback address to listen on, `127.0.0.1:<port>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    /// Native side: web origins that may connect; `*` allows any.
    pub allowed_origins: Vec<String>,
    /// Native side: join the room an allowed page asks for, and leave it
    /// again once no page uses it. Otherwise only joined rooms are served.
    pub join_rooms: bool,
}

impl LocalLinkConfig {
    pub fn validate(&self) -> Result<(), MistError> {
        if self.connect.as_deref().is_some_and(|url| !is_loopback(url)) {
            return Err(MistError::Config(
                "localLink.connect must be a ws:// URL on localhost or a loopback address"
                    .to_string(),
            ));
        }
        if self.listen.is_some() && self.listen_addr().is_none() {
            return Err(MistError::Config(
                "localLink.listen must be a loopback address and port".to_string(),
            ));
        }
        Ok(())
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        let addr: SocketAddr = self.listen.as_deref()?.parse().ok()?;
        addr.ip().is_loopback().then_some(addr)
    }

    pub fn allows_origin(&self, origin: &str) -> bool {
        self.allowed_origins
            .iter()
            .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(origin))
    }
}

fn is_loopback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("ws://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.eq_ignore_ascii_case("localhost") {
            return port.parse::<u16>().is_ok();
        }
    }
    authority
        .parse::<SocketAddr>()
        .map(|addr| addr.ip())
        .or_else(|_| {
            authority
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
        })
        .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn only_loopback_addresses_are_accepted() {
        let connect = |url: &str| LocalLinkConfig {
            connect: Some(url.into()),
            ..Default::default()
        };
        for url in [
            "ws://127.0.0.1:6491",
            "ws://localhost:6491/",
            "ws://[::1]:1",
            "ws://localhost",
        ] {
            assert!(connect(url).validate().is_ok(), "{url}");
        }
        for url in [
            "ws://example.com:6491",
            "wss://127.0.0.1:1",
            "ws://127.0.0.1@example.com:1",
            "ws://localhost.example.com",
            "ws://localhost:1@example.com",
            "ws://203.0.113.2:1",
            "",
        ] {
            assert!(connect(url).validate().is_err(), "{url}");
        }
        for (addr, ok) in [
            ("127.0.0.1:6491", true),
            ("[::1]:0", true),
            ("0.0.0.0:6491", false),
            ("6491", false),
        ] {
            let config = LocalLinkConfig {
                listen: Some(addr.into()),
                ..Default::default()
            };
            assert_eq!(config.validate().is_ok(), ok, "{addr}");
        }
    }

    #[test]
    fn json_round_trips_and_invalid_updates_change_nothing() {
        let mut config = Config::new_default();
        assert_eq!(config.local_link, LocalLinkConfig::default());
        config
            .update_from_json(
                r#"{"localLink":{"listen":"127.0.0.1:1","allowedOrigins":["https://a.example"],"joinRooms":true}}"#,
            )
            .unwrap();
        assert!(config.local_link.join_rooms);
        assert!(config.local_link.allows_origin("https://a.example"));
        assert!(!config.local_link.allows_origin("https://b.example"));
        let before = config.local_link.clone();
        assert!(config
            .update_from_json(r#"{"localLink":{"listen":"0.0.0.0:1"}}"#)
            .is_err());
        assert_eq!(config.local_link, before);
        let full = serde_json::to_string(&config).unwrap();
        let mut reloaded = Config::new_default();
        reloaded.update_from_json(&full).unwrap();
        assert_eq!(reloaded.local_link, before);
    }
}
