//! Link setup: gather → exchange payloads → ICE → QUIC → ordered stream.

use std::net::IpAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

#[cfg(feature = "qmux")]
use bytes::Bytes;
#[cfg(feature = "qmux")]
use futures::stream::{FuturesUnordered, StreamExt};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::sync::{mpsc, oneshot, watch};
use util::Conn;
use webrtc::ice::agent::agent_config::{AgentConfig, IpFilterFn};
use webrtc::ice::agent::Agent;
use webrtc::ice::candidate::candidate_base::unmarshal_candidate;
use webrtc::ice::candidate::Candidate;
#[cfg(feature = "qmux")]
use webrtc::ice::candidate::CandidateType;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice::network_type::NetworkType;
use webrtc::ice::state::ConnectionState as IceConnectionState;

use super::conn::{Connection, RecvStream, SendStream};
use super::link::{Ice, LinkParts, STREAM_ORDERED};
use super::pin::{fingerprint, Pin};
use super::signal::{IceQuicAnswer, IceQuicOffer, IceQuicParams, PROTOCOL_VERSION};
use super::socket::IceSocket;
use super::{
    transport_config, IceQuicConfig, IceQuicError, IceQuicLink, IceQuicState, ALPN,
    CONTROL_STREAM_PRIORITY,
};

/// TLS server name. Not verified (the certificate is pinned); `.invalid`
/// so it can never be mistaken for a real host.
const SERVER_NAME: &str = "mistlib.invalid";

/// Closes the ICE agent unless ownership moved on to a link. Covers setup
/// errors and a dropped (cancelled) setup future.
struct AgentGuard(Option<Arc<Agent>>);

impl AgentGuard {
    fn agent(&self) -> &Arc<Agent> {
        self.0.as_ref().expect("agent present until taken")
    }

    fn take(mut self) -> Arc<Agent> {
        self.0.take().expect("agent present until taken")
    }
}

impl Drop for AgentGuard {
    fn drop(&mut self) {
        let Some(agent) = self.0.take() else { return };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = agent.close().await;
            });
        }
    }
}

/// Gathered local side, shared by both roles.
struct Gathered {
    agent: AgentGuard,
    identity: Identity,
    #[cfg(feature = "qmux")]
    qmux: Option<super::qmux::Registration>,
    local: IceQuicParams,
    config: IceQuicConfig,
    controlling: bool,
    state: watch::Sender<IceQuicState>,
    ice_state: watch::Receiver<IceConnectionState>,
}

/// The offering side: ICE-controlling, QUIC client.
pub(crate) struct IceQuicOfferer(Gathered);

impl IceQuicOfferer {
    /// Create the ICE agent and certificate and gather candidates.
    pub(crate) async fn gather(config: IceQuicConfig) -> Result<Self, IceQuicError> {
        Ok(Self(Gathered::new(config, true, true).await?))
    }

    /// The payload to signal to the answerer.
    pub(crate) fn offer(&self) -> IceQuicOffer {
        IceQuicOffer(self.0.local.clone())
    }

    /// Setup state (`Connecting` until [`Self::connect`] resolves).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn state(&self) -> watch::Receiver<IceQuicState> {
        self.0.state.subscribe()
    }

    /// Apply the answer and connect.
    pub(crate) async fn connect(self, answer: IceQuicAnswer) -> Result<IceQuicLink, IceQuicError> {
        self.0.connect(answer.0).await
    }
}

/// The answering side: ICE-controlled, QUIC server.
pub(crate) struct IceQuicAnswerer {
    gathered: Gathered,
    remote: IceQuicParams,
}

impl IceQuicAnswerer {
    /// Validate the offer, then create the ICE agent and certificate and
    /// gather candidates.
    pub(crate) async fn gather(
        config: IceQuicConfig,
        offer: IceQuicOffer,
    ) -> Result<Self, IceQuicError> {
        offer.0.validate()?;
        Ok(Self {
            gathered: Gathered::new(config, false, offer.0.qmux.is_some()).await?,
            remote: offer.0,
        })
    }

    /// The payload to signal back to the offerer.
    pub(crate) fn answer(&self) -> IceQuicAnswer {
        IceQuicAnswer(self.gathered.local.clone())
    }

    /// Setup state (`Connecting` until [`Self::connect`] resolves).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn state(&self) -> watch::Receiver<IceQuicState> {
        self.gathered.state.subscribe()
    }

    /// Connect to the offerer. Call after sending [`Self::answer`].
    pub(crate) async fn connect(self) -> Result<IceQuicLink, IceQuicError> {
        self.gathered.connect(self.remote).await
    }
}

/// webrtc-ice gathers nothing for an empty list (it does not default it),
/// so always name the networks explicitly.
fn network_types(loopback_only: bool) -> Vec<NetworkType> {
    if loopback_only {
        vec![NetworkType::Udp4]
    } else {
        webrtc::ice::network_type::supported_network_types()
    }
}

impl Gathered {
    /// `qmux`: whether the peer may use QMux, as far as is known.
    async fn new(
        config: IceQuicConfig,
        controlling: bool,
        qmux: bool,
    ) -> Result<Self, IceQuicError> {
        let loopback = config.loopback_only;
        let ip_filter: Option<IpFilterFn> = if loopback {
            Some(Box::new(|ip: IpAddr| ip.is_loopback()))
        } else {
            None
        };
        let agent = Arc::new(
            Agent::new(AgentConfig {
                urls: config.ice_urls(),
                network_types: network_types(loopback),
                // Native peers signal IP candidates; no mDNS socket needed.
                multicast_dns_mode: MulticastDnsMode::Disabled,
                is_controlling: controlling,
                // QUIC PINGs keep the binding and the pair's last-received
                // time fresh; QUIC idle timeout is the primary detector and
                // ICE failure only a backstop (module docs).
                keepalive_interval: Some(Duration::ZERO),
                disconnected_timeout: Some(config.idle_timeout),
                failed_timeout: Some(config.idle_timeout),
                include_loopback: loopback,
                ip_filter: Arc::new(ip_filter),
                ..Default::default()
            })
            .await?,
        );
        let (state, _) = watch::channel(IceQuicState::Connecting);
        let (ice_tx, ice_state) = watch::channel(IceConnectionState::New);
        agent.on_connection_state_change(Box::new(move |ice| {
            tracing::debug!(state = %ice, "ICE+QUIC: ICE state");
            ice_tx.send_replace(ice);
            Box::pin(async {})
        }));
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let done_tx = StdMutex::new(Some(done_tx));
        agent.on_candidate(Box::new(move |candidate| {
            // `None` marks the end of gathering.
            if candidate.is_none() {
                if let Some(done) = done_tx.lock().expect("gather mutex poisoned").take() {
                    let _ = done.send(());
                }
            }
            Box::pin(async {})
        }));
        let agent = AgentGuard(Some(agent));
        agent.agent().gather_candidates()?;
        if tokio::time::timeout(config.gather_timeout, done_rx)
            .await
            .is_err()
        {
            tracing::debug!(
                timeout = ?config.gather_timeout,
                "ICE+QUIC: gathering timed out; signaling the candidates gathered so far"
            );
        }

        let (ice_ufrag, ice_pwd) = agent.agent().get_local_user_credentials().await;
        let gathered = agent.agent().get_local_candidates().await?;
        let candidates: Vec<String> = gathered
            .iter()
            .map(|candidate| candidate.marshal())
            .collect();
        if candidates.is_empty() {
            return Err(IceQuicError::Setup("no local ICE candidates".into()));
        }
        let identity = Identity::generate()?;
        #[cfg(feature = "qmux")]
        let qmux = match config.qmux.as_ref().filter(|_| qmux) {
            Some(endpoint) => {
                let of_type = |wanted: CandidateType| {
                    gathered
                        .iter()
                        .filter(|candidate| candidate.candidate_type() == wanted)
                        .filter_map(|candidate| candidate.address().parse().ok())
                        .collect()
                };
                let hosts = of_type(CandidateType::Host);
                let mapped = of_type(CandidateType::ServerReflexive);
                Some(endpoint.register(&identity, hosts, mapped).await)
            }
            None => None,
        };
        #[cfg(not(feature = "qmux"))]
        let _ = qmux;
        let local = IceQuicParams {
            version: PROTOCOL_VERSION.to_string(),
            media_v2: config.media_v2,
            ice_ufrag,
            ice_pwd,
            candidates,
            cert_sha256: identity.fingerprint(),
            max_message_bytes: config.max_message_bytes,
            #[cfg(feature = "qmux")]
            qmux: qmux.as_ref().map(|qmux| qmux.params.clone()),
            #[cfg(not(feature = "qmux"))]
            qmux: None,
        };
        Ok(Self {
            agent,
            identity,
            #[cfg(feature = "qmux")]
            qmux,
            local,
            config,
            controlling,
            state,
            ice_state,
        })
    }

    async fn connect(self, remote: IceQuicParams) -> Result<IceQuicLink, IceQuicError> {
        let state = self.state.clone();
        let timeout = self.config.connect_timeout;
        let result = match tokio::time::timeout(timeout, self.race(remote)).await {
            Ok(result) => result,
            Err(_) => Err(IceQuicError::Timeout(timeout)),
        };
        if result.is_err() {
            state.send_replace(IceQuicState::Failed);
        }
        result
    }

    #[cfg(not(feature = "qmux"))]
    async fn race(self, remote: IceQuicParams) -> Result<IceQuicLink, IceQuicError> {
        self.establish(&remote).await
    }

    /// ICE+QUIC, and QMux beside it when both peers support it. The offerer
    /// opens the ordered stream on one connection only, and the answerer uses
    /// the one it was opened on, so both end up with the same single link.
    #[cfg(feature = "qmux")]
    async fn race(mut self, remote: IceQuicParams) -> Result<IceQuicLink, IceQuicError> {
        remote.validate()?;
        let (registration, params) = match (self.qmux.take(), &remote.qmux) {
            (Some(registration), Some(params)) => (registration, params),
            _ => return self.establish(&remote).await,
        };
        let start = tokio::time::Instant::now();
        let choose_at = start + self.config.qmux_head_start;
        let give_up_at = start + super::QMUX_GIVE_UP;
        let dial_delay = super::QMUX_DIAL_DELAY.min(self.config.qmux_head_start);
        let mut candidates =
            registration.start(&self.identity, &remote.cert_sha256, params, dial_delay)?;
        let state = self.state.clone();
        let controlling = self.controlling;
        let media_v2 = self.local.media_v2 && remote.media_v2;
        let max_message_bytes = self.local.max_message_bytes.min(remote.max_message_bytes);

        let mut quic = std::pin::pin!(self.establish(&remote));
        let mut quic_error = None;
        // Offerer: a usable connection held back while QUIC has its head start.
        let mut ready = None;
        // Answerer: connections the offerer has not chosen yet.
        let mut offered = FuturesUnordered::new();
        let (conn, mut ordered_send, ordered_recv) = loop {
            let choose = quic_error.is_some() || tokio::time::Instant::now() >= choose_at;
            if let Some(connection) = ready.take_if(|_| choose) {
                match open_ordered(connection).await {
                    Ok(chosen) => break chosen,
                    Err(error) => tracing::debug!(%error, "QMux: lost before use"),
                }
            }
            tokio::select! {
                biased;
                link = &mut quic, if quic_error.is_none() => match link {
                    Ok(link) => return Ok(link),
                    Err(error) => quic_error = Some(error),
                },
                Some(chosen) = offered.next(), if !offered.is_empty() => match chosen {
                    Ok(chosen) => break chosen,
                    Err(error) => tracing::debug!(%error, "QMux: not chosen"),
                },
                connection = candidates.next(), if ready.is_none() => {
                    if controlling {
                        ready = Some(connection);
                    } else {
                        offered.push(accept_ordered(connection));
                    }
                }
                () = tokio::time::sleep_until(choose_at), if ready.is_some() => {}
                () = tokio::time::sleep_until(give_up_at), if quic_error.is_some() => {
                    return Err(quic_error.expect("checked by the branch"));
                }
            }
        };
        tracing::debug!(
            controlling,
            elapsed = ?start.elapsed(),
            quic_error = quic_error.map(|error| error.to_string()),
            "QMux: connected"
        );
        ordered_send.set_priority(CONTROL_STREAM_PRIORITY)?;
        Ok(IceQuicLink::start(LinkParts {
            ice: None,
            conn,
            ordered_send,
            ordered_recv,
            media_v2,
            max_message_bytes: max_message_bytes as usize,
            state,
        }))
    }

    async fn establish(self, remote: &IceQuicParams) -> Result<IceQuicLink, IceQuicError> {
        remote.validate()?;
        let Self {
            agent,
            identity,
            local,
            config,
            controlling,
            state,
            mut ice_state,
            ..
        } = self;

        let mut added = 0;
        for raw in &remote.candidates {
            match unmarshal_candidate(raw) {
                Ok(candidate) => {
                    let candidate: Arc<dyn Candidate + Send + Sync> = Arc::new(candidate);
                    match agent.agent().add_remote_candidate(&candidate) {
                        Ok(()) => added += 1,
                        Err(error) => tracing::debug!(%error, "ICE+QUIC: remote candidate"),
                    }
                }
                Err(error) => tracing::debug!(%error, "ICE+QUIC: unparseable remote candidate"),
            }
        }
        if added == 0 {
            return Err(IceQuicError::Signal("no usable remote candidate".into()));
        }

        // Keep the sender alive: dropping it cancels dial/accept.
        let (_cancel, cancel_rx) = mpsc::channel(1);
        let ufrag = remote.ice_ufrag.clone();
        let pwd = remote.ice_pwd.clone();
        let ice = async {
            let conn: Arc<dyn Conn + Send + Sync> = if controlling {
                agent.agent().dial(cancel_rx, ufrag, pwd).await?
            } else {
                agent.agent().accept(cancel_rx, ufrag, pwd).await?
            };
            Ok::<_, IceQuicError>(conn)
        };
        let ice_failed = async {
            loop {
                if *ice_state.borrow_and_update() == IceConnectionState::Failed {
                    return;
                }
                if ice_state.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        let conn = tokio::select! {
            conn = ice => conn?,
            () = ice_failed => return Err(IceQuicError::IceFailed),
        };
        let peer = conn
            .remote_addr()
            .ok_or_else(|| IceQuicError::Setup("ICE nominated no remote address".into()))?;
        if let Some(pair) = agent.agent().get_selected_candidate_pair() {
            tracing::debug!(pair = %pair, "ICE+QUIC: ICE connected");
        }
        let socket = IceSocket::new(conn, config.drop_outgoing_quic)
            .map_err(|error| IceQuicError::Setup(format!("socket: {error}")))?;
        let heard = socket.heard_from_peer();
        let silence_timeout = config.quic_silence_timeout;

        let transport = transport_config(&config)?;
        let runtime = Arc::new(quinn::TokioRuntime);
        let setup = |error: &dyn std::fmt::Display| IceQuicError::Setup(error.to_string());
        let handshake = |pin: &Pin, error: quinn::ConnectionError| {
            if pin.mismatched() {
                IceQuicError::FingerprintMismatch
            } else {
                IceQuicError::Connection(error.into())
            }
        };

        let quic = async {
            if controlling {
                let (tls, pin) = identity.client_tls(&remote.cert_sha256, ALPN)?;
                let mut client = quinn::ClientConfig::new(Arc::new(
                    QuicClientConfig::try_from(tls).map_err(|e| setup(&e))?,
                ));
                client.transport_config(transport);
                let mut endpoint = quinn::Endpoint::new_with_abstract_socket(
                    quinn::EndpointConfig::default(),
                    None,
                    socket,
                    runtime,
                )
                .map_err(|e| setup(&e))?;
                endpoint.set_default_client_config(client);
                let conn = endpoint
                    .connect(peer, SERVER_NAME)
                    .map_err(|e| setup(&e))?
                    .await
                    .map_err(|error| handshake(&pin, error))?;
                // A QUIC stream exists for the peer only once it carries data:
                // the tag byte opens it.
                let (mut send, recv) = conn.open_bi().await?;
                send.write_all(&[STREAM_ORDERED]).await?;
                Ok::<_, IceQuicError>((endpoint, conn, send, RecvStream::Quic(recv)))
            } else {
                let (tls, pin) = identity.server_tls(&remote.cert_sha256, ALPN)?;
                let mut server = quinn::ServerConfig::with_crypto(Arc::new(
                    QuicServerConfig::try_from(tls).map_err(|e| setup(&e))?,
                ));
                server.transport_config(transport).migration(false);
                let endpoint = quinn::Endpoint::new_with_abstract_socket(
                    quinn::EndpointConfig::default(),
                    Some(server),
                    socket,
                    runtime,
                )
                .map_err(|e| setup(&e))?;
                let incoming = endpoint.accept().await.ok_or(IceQuicError::Closed)?;
                let conn = incoming.await.map_err(|error| handshake(&pin, error))?;
                // One connection per link: refuse anything else.
                endpoint.set_server_config(None);
                let (send, recv) = conn.accept_bi().await?;
                let mut recv = RecvStream::Quic(recv);
                read_ordered_tag(&mut recv).await.inspect_err(|_| {
                    conn.close(super::close_code::PROTOCOL_VIOLATION.into(), b"stream tag");
                })?;
                Ok((endpoint, conn, send, recv))
            }
        };
        // ICE works but the path may drop QUIC: give up early when the peer
        // has not sent a single QUIC datagram (see `quic_silence_timeout`).
        let silent = async {
            tokio::time::sleep(silence_timeout).await;
            if heard.load(std::sync::atomic::Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
        };
        let (endpoint, conn, ordered_send, ordered_recv) = tokio::select! {
            quic = quic => quic?,
            () = silent => return Err(IceQuicError::QuicSilent(silence_timeout)),
        };
        // Ordered control messages must not queue behind the many independent
        // storage streams when same-priority streams are scheduled FIFO.
        ordered_send
            .set_priority(CONTROL_STREAM_PRIORITY)
            .map_err(|_| IceQuicError::Closed)?;
        tracing::debug!(
            controlling,
            rtt = ?conn.rtt(),
            max_datagram = ?conn.max_datagram_size(),
            "ICE+QUIC: connected"
        );

        let max_message_bytes = local.max_message_bytes.min(remote.max_message_bytes) as usize;
        Ok(IceQuicLink::start(LinkParts {
            ice: Some(Ice {
                agent: agent.take(),
                endpoint,
                state: ice_state,
            }),
            conn: Connection::Quic(conn),
            ordered_send: SendStream::Quic(ordered_send),
            ordered_recv,
            media_v2: local.media_v2 && remote.media_v2,
            max_message_bytes,
            state,
        }))
    }
}

/// This side's certificate for one attempt.
pub(super) struct Identity(rcgen::CertifiedKey);

impl Identity {
    fn generate() -> Result<Self, IceQuicError> {
        rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
            .map(Self)
            .map_err(|error| IceQuicError::Setup(format!("certificate: {error}")))
    }

    pub(super) fn fingerprint(&self) -> String {
        fingerprint(self.0.cert.der())
    }

    fn chain_and_key(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        let key = PrivatePkcs8KeyDer::from(self.0.key_pair.serialize_der());
        (vec![self.0.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
    }

    /// TLS 1.3 that accepts only a server with the certificate `expected`.
    pub(super) fn client_tls(
        &self,
        expected: &str,
        alpn: &[u8],
    ) -> Result<(rustls::ClientConfig, Arc<Pin>), IceQuicError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let pin = Pin::new(expected.to_string(), provider.clone());
        let (chain, key) = self.chain_and_key();
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(tls_setup)?
            .dangerous()
            .with_custom_certificate_verifier(pin.clone())
            .with_client_auth_cert(chain, key)
            .map_err(tls_setup)?;
        tls.alpn_protocols = vec![alpn.to_vec()];
        Ok((tls, pin))
    }

    /// TLS 1.3 that requires a client with the certificate `expected`.
    pub(super) fn server_tls(
        &self,
        expected: &str,
        alpn: &[u8],
    ) -> Result<(rustls::ServerConfig, Arc<Pin>), IceQuicError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let pin = Pin::new(expected.to_string(), provider.clone());
        let (chain, key) = self.chain_and_key();
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(tls_setup)?
            .with_client_cert_verifier(pin.clone())
            .with_single_cert(chain, key)
            .map_err(tls_setup)?;
        tls.alpn_protocols = vec![alpn.to_vec()];
        Ok((tls, pin))
    }
}

#[cfg(feature = "qmux")]
type Chosen = (Connection, SendStream, RecvStream);

/// Offerer: choose `connection` for the link.
#[cfg(feature = "qmux")]
async fn open_ordered(connection: super::qmux::QmuxConnection) -> Result<Chosen, IceQuicError> {
    use web_transport_trait::Session as _;
    let streams = connection.session.open_bi().await;
    let (send, recv) = streams.map_err(super::conn::CloseReason::from)?;
    let mut send = SendStream::Qmux(send, connection.io.clone());
    send.write_all([Bytes::from_static(&[STREAM_ORDERED])])
        .await?;
    Ok((
        Connection::Qmux(Arc::new(connection)),
        send,
        RecvStream::Qmux(recv),
    ))
}

/// Answerer: resolves when the offerer chose `connection`.
#[cfg(feature = "qmux")]
async fn accept_ordered(connection: super::qmux::QmuxConnection) -> Result<Chosen, IceQuicError> {
    use web_transport_trait::Session as _;
    let streams = connection.session.accept_bi().await;
    let (send, recv) = streams.map_err(super::conn::CloseReason::from)?;
    let mut recv = RecvStream::Qmux(recv);
    read_ordered_tag(&mut recv).await?;
    let send = SendStream::Qmux(send, connection.io.clone());
    Ok((Connection::Qmux(Arc::new(connection)), send, recv))
}

async fn read_ordered_tag(recv: &mut RecvStream) -> Result<(), IceQuicError> {
    let mut tag = [0];
    recv.read_exact(&mut tag)
        .await
        .map_err(|error| IceQuicError::Setup(format!("ordered stream: {error}")))?;
    if tag[0] != STREAM_ORDERED {
        return Err(IceQuicError::Setup("unexpected ordered stream tag".into()));
    }
    Ok(())
}

fn tls_setup(error: rustls::Error) -> IceQuicError {
    IceQuicError::Setup(format!("TLS: {error}"))
}

#[cfg(test)]
mod network_type_tests {
    use super::*;

    #[test]
    fn non_loopback_gathering_names_udp_networks() {
        assert_eq!(network_types(true), vec![NetworkType::Udp4]);
        let all = network_types(false);
        assert!(all.contains(&NetworkType::Udp4));
        assert!(!all.is_empty());
    }
}
