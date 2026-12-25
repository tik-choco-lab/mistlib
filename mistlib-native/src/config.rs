use std::fmt;
use std::net::Ipv6Addr;

use webrtc::ice::url::{ProtoType, SchemeType, Url};

pub use mistlib_core::config::*;

/// Why a native peer cannot use a configured ICE server URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceUrlProblem {
    /// `turns:` with `transport=udp`.
    TurnOverDtls,
    /// `turn:` over UDP with a literal IPv6 server address.
    TurnOverIpv6,
    /// The URL does not parse. WebRTC rejects the whole server list for it.
    Invalid,
}

impl fmt::Display for IceUrlProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TurnOverDtls => {
                "native peers do not support TURN over DTLS and this URL provides no relay; \
                 use transport=tcp with turns:"
            }
            Self::TurnOverIpv6 => {
                "native peers reach TURN servers over UDP on IPv4 only; this URL provides no relay"
            }
            Self::Invalid => {
                "invalid STUN/TURN URL; WebRTC connections fail while it is configured"
            }
        })
    }
}

/// One entry of [`ice_url_problems`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IceUrlIssue {
    pub url: String,
    pub problem: IceUrlProblem,
}

/// The configured ICE server URLs that this native build cannot use. Browsers
/// have their own TURN support, so this says nothing about Wasm peers.
///
/// This only inspects the URLs. It contacts no server, and an empty result does
/// not mean that a server is reachable.
pub fn ice_url_problems(servers: &[IceServer]) -> Vec<IceUrlIssue> {
    servers
        .iter()
        .flat_map(|server| &server.urls)
        .filter_map(|url| {
            let problem = match Url::parse_url(url) {
                Err(_) => IceUrlProblem::Invalid,
                Ok(parsed) => match (parsed.scheme, parsed.proto) {
                    (SchemeType::Turns, ProtoType::Udp) => IceUrlProblem::TurnOverDtls,
                    (SchemeType::Turn, ProtoType::Udp)
                        if parsed.host.parse::<Ipv6Addr>().is_ok() =>
                    {
                        IceUrlProblem::TurnOverIpv6
                    }
                    _ => return None,
                },
            };
            Some(IceUrlIssue {
                url: url.clone(),
                problem,
            })
        })
        .collect()
}

/// Warns the host about its configuration. Engine logs are off unless
/// `RUST_LOG` is set, so the registered log callback is called directly in
/// that case.
fn warn_host(message: &str) {
    if tracing::enabled!(tracing::Level::WARN) {
        tracing::warn!("{message}");
    } else {
        crate::logging::dispatch_log(crate::logging::LOG_WARN, message);
    }
}

/// Reports `webrtc.qmux` when this build cannot follow it.
pub(crate) fn warn_missing_qmux(wanted: bool) {
    if wanted && !cfg!(feature = "qmux") {
        warn_host("webrtcQmux: this build has no QMux support and connects without it");
    }
}

/// Reports [`ice_url_problems`] when a configuration is accepted.
pub(crate) fn warn_ice_url_problems(servers: &[IceServer]) {
    for IceUrlIssue { url, problem } in ice_url_problems(servers) {
        // A malformed URL may carry `user:password@`.
        let url = url.rsplit('@').next().unwrap_or_default();
        warn_host(&format!("iceServers: {url}: {problem}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_the_urls_native_peers_cannot_use() {
        use IceUrlProblem::*;
        for (url, expected) in [
            ("stun:stun.example.com:3478", None),
            ("turn:turn.example.com:3478", None),
            ("turn:turn.example.com:3478?transport=udp", None),
            ("turn:turn.example.com:3478?transport=tcp", None),
            ("turns:turn.example.com:5349", None),
            ("turns:turn.example.com:5349?transport=tcp", None),
            (
                "turns:turn.example.com:5349?transport=udp",
                Some(TurnOverDtls),
            ),
            ("turn:[2001:db8::1]:3478", Some(TurnOverIpv6)),
            ("turn:[2001:db8::1]:3478?transport=tcp", None),
            ("turn:turn.example.com:3478?transport=tls", Some(Invalid)),
        ] {
            let servers = [IceServer {
                urls: vec!["turn:ok.example.com".into(), url.into()],
                username: Some("user".into()),
                credential: Some("dummy".into()),
            }];
            let expected: Vec<_> = expected
                .map(|problem| IceUrlIssue {
                    url: url.into(),
                    problem,
                })
                .into_iter()
                .collect();
            assert_eq!(ice_url_problems(&servers), expected, "{url}");
        }
    }
}
