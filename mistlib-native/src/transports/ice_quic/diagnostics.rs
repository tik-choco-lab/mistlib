//! Opt-in, read-only congestion samples for an established ICE+QUIC link.

use std::{future::Future, time::Duration};

use quinn::congestion::{Bbr, Controller, Cubic};
use tokio::time::{Instant, MissedTickBehavior};

use super::bbr3;
use super::conn::{CloseReason, Connection};

const TARGET: &str = "mistlib::ice_quic::congestion";
const SAMPLE_PERIOD: Duration = Duration::from_secs(1);

fn sampling_enabled() -> bool {
    tracing::enabled!(target: TARGET, tracing::Level::DEBUG)
}

/// Reuse the existing close watcher. With debug tracing disabled there is no
/// timer or controller cloning; sampling stops before connection teardown.
pub(super) async fn watch_close(link: &Connection) -> CloseReason {
    let conn = match link {
        Connection::Quic(conn) if sampling_enabled() => conn,
        _ => return link.closed().await,
    };

    sample_while_open(conn.closed(), |elapsed| {
        if sampling_enabled() {
            sample(conn, elapsed);
        }
    })
    .await
    .into()
}

async fn sample_while_open<T>(
    closed: impl Future<Output = T>,
    mut on_tick: impl FnMut(Duration),
) -> T {
    let start = Instant::now();
    let mut tick = tokio::time::interval_at(start + SAMPLE_PERIOD, SAMPLE_PERIOD);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut closed = std::pin::pin!(closed);
    loop {
        tokio::select! {
            biased;
            error = &mut closed => return error,
            _ = tick.tick() => on_tick(start.elapsed()),
        }
    }
}

fn controller_details(controller: Box<dyn Controller>) -> (&'static str, serde_json::Value) {
    let controller = controller.into_any();
    if let Some(bbr) = controller.downcast_ref::<bbr3::Bbr3>() {
        (bbr3::NAME, bbr.stats())
    } else if controller.is::<Cubic>() {
        ("cubic", serde_json::Value::Null)
    } else if controller.is::<Bbr>() {
        ("bbr1", serde_json::Value::Null)
    } else {
        ("unknown", serde_json::Value::Null)
    }
}

fn sample(conn: &quinn::Connection, elapsed: Duration) {
    let stats = conn.stats();
    // Quinn's debugging API returns a cloned controller. Keep the copy and
    // JSON formatting off the normal path, and never mutate the live model.
    let controller = conn.congestion_state();
    let metrics = controller.metrics();
    let (controller, model) = controller_details(controller);
    tracing::debug!(
        target: TARGET,
        connection_id = conn.stable_id(),
        side = ?conn.side(),
        elapsed_ms = elapsed.as_millis() as u64,
        bytes_sent = stats.udp_tx.bytes,
        bytes_received = stats.udp_rx.bytes,
        datagrams_sent = stats.udp_tx.datagrams,
        datagrams_received = stats.udp_rx.datagrams,
        sent_packets = stats.path.sent_packets,
        lost_packets = stats.path.lost_packets,
        lost_bytes = stats.path.lost_bytes,
        congestion_events = stats.path.congestion_events,
        rtt_ms = stats.path.rtt.as_secs_f64() * 1000.0,
        cwnd_bytes = stats.path.cwnd,
        controller,
        pacing_bits_per_s = ?metrics.pacing_rate,
        ssthresh_bytes = ?metrics.ssthresh,
        bbr3 = %model,
        "ICE+QUIC: congestion sample"
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use quinn::congestion::{BbrConfig, ControllerFactory, CubicConfig};
    use tracing_subscriber::{prelude::*, EnvFilter};

    use super::*;

    #[test]
    fn sampling_requires_debug_tracing() {
        for (filter, expected) in [
            ("off", false),
            ("info", false),
            ("mistlib::ice_quic::congestion=debug", true),
        ] {
            let subscriber = tracing_subscriber::registry().with(EnvFilter::new(filter));
            tracing::subscriber::with_default(subscriber, || {
                assert_eq!(sampling_enabled(), expected, "{filter}");
            });
        }
    }

    #[tokio::test]
    async fn sampling_waits_for_first_tick_and_ends_on_close() {
        // An already-closed connection must never produce a sample.
        sample_while_open(std::future::ready(()), |_| panic!("sample after close")).await;

        let (close, closed) = tokio::sync::oneshot::channel();
        let mut close = Some(close);
        let mut samples = 0;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            sample_while_open(closed, |elapsed| {
                assert!(elapsed >= Duration::from_millis(900));
                samples += 1;
                close.take().unwrap().send("closed").unwrap();
            }),
        )
        .await;
        assert_eq!(result.unwrap().unwrap(), "closed");
        assert_eq!(samples, 1);
    }

    #[test]
    fn controller_details_reports_bbr3_model_and_optional_bounds() {
        let controller = Arc::new(bbr3::Factory).build(Instant::now(), 1200);
        let pacing = controller.pacing_rate().unwrap();
        let (name, model) = controller_details(controller);
        assert_eq!(name, bbr3::NAME);
        assert_eq!(model["state"], "Startup");
        assert_eq!(model["pacingRateBytesPerS"], pacing);
        assert_eq!(model["bwBytesPerS"], 0);
        assert_eq!(model["deliveredBytes"], 0);
        for field in [
            "minRttMs",
            "bwLoBytesPerS",
            "inflightHiBytes",
            "inflightLoBytes",
        ] {
            assert!(model.get(field).unwrap().is_null(), "{field}");
        }
    }

    #[test]
    fn controller_details_handles_other_controllers() {
        let now = Instant::now();
        let cubic = Arc::new(CubicConfig::default()).build(now, 1200);
        let bbr = Arc::new(BbrConfig::default()).build(now, 1200);
        for (controller, expected) in [(cubic, "cubic"), (bbr, "bbr1")] {
            let (name, model) = controller_details(controller);
            assert_eq!(name, expected);
            assert!(model.is_null());
        }
    }
}
