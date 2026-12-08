//! Handshake-only timings; locks and histograms are outside command execution.
use hdrhistogram::Histogram;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const WINDOW_SECONDS: u64 = 60;

struct Latencies {
    histogram: Histogram<u64>,
    max_us: u64,
}
impl Default for Latencies {
    fn default() -> Self {
        Self {
            histogram: Histogram::new(3).expect("handshake histogram"),
            max_us: 0,
        }
    }
}
impl Latencies {
    fn record(&mut self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        self.max_us = self.max_us.max(us);
        self.histogram.record(us).expect("auto-resizing histogram");
    }
    fn report(&self, pcts: &[f64]) -> Value {
        let n = self.histogram.len();
        let pcts: BTreeMap<_, _> = pcts.iter().map(|p| {
            // Require at least one expected observation in the upper tail.
            let needed = if *p == 0.0 || *p == 100.0 { 1 } else {
                (100.0 / (100.0 - p) - 1e-7).ceil() as u64
            };
            (crate::stats::fmt_pct(*p), json!({
                "value_us": (n >= needed).then(|| self.histogram.value_at_quantile(p / 100.0)),
                "required_samples": needed, "sufficient_samples": n >= needed
            }))
        }).collect();
        json!({"observations": n, "max_us": (n > 0).then_some(self.max_us),
            "mean_us": (n > 0).then(|| self.histogram.mean()), "percentiles": pcts})
    }
}
#[derive(Default)]
struct Outcomes {
    started: u64,
    full: u64,
    resumed: u64,
    unknown: u64,
    failed: u64,
    unfinished: u64,
    repeat_latency: Latencies,
    success: Latencies,
    failures: Latencies,
    full_latency: Latencies,
    resumed_latency: Latencies,
}
impl Outcomes {
    fn report(&self, pcts: &[f64]) -> Value {
        json!({"started": self.started, "full": self.full, "resumed": self.resumed,
            "unknown_kind": self.unknown, "failed": self.failed, "unfinished": self.unfinished,
            "repeat_handshake_latency_us": self.repeat_latency.report(pcts),
            "latency_us": self.success.report(pcts), "failed_latency_us": self.failures.report(pcts),
            "full_latency_us": self.full_latency.report(pcts), "resumed_latency_us": self.resumed_latency.report(pcts)})
    }
    fn finish(
        &mut self,
        elapsed: Duration,
        kind: Option<rustls::HandshakeKind>,
        known_repeat: bool,
    ) {
        if known_repeat {
            self.repeat_latency.record(elapsed);
        }
        match kind {
            Some(rustls::HandshakeKind::Resumed) => {
                self.resumed += 1;
                self.resumed_latency.record(elapsed);
            }
            Some(
                rustls::HandshakeKind::Full | rustls::HandshakeKind::FullWithHelloRetryRequest,
            ) => {
                self.full += 1;
                self.full_latency.record(elapsed);
            }
            _ => self.unknown += 1,
        }
        self.success.record(elapsed);
    }
}
#[derive(Default)]
struct Data {
    total: Outcomes,
    seconds: BTreeMap<u64, Outcomes>,
    omitted_handshakes: u64,
    omitted_worker_reconnects: u64,
    negotiated: BTreeMap<String, (Value, u64)>,
    tcp_failed: u64,
    redis_setup_failed: u64,
    reconnect_attempts: u64,
    reconnect_succeeded: u64,
    reconnect_failed: u64,
    reconnect_latency: Latencies,
    reconnect_seconds: BTreeMap<u64, (u64, u64, Latencies)>,
    server_info: BTreeMap<String, String>,
}
impl Data {
    fn completed_handshake(&mut self, second: u64) -> Option<&mut Outcomes> {
        // Outcomes may reach the lock out of order across workers.
        let latest = self
            .seconds
            .last_key_value()
            .map_or(second, |(key, _)| second.max(*key));
        let first = latest.saturating_sub(WINDOW_SECONDS - 1);
        if second < first {
            self.omitted_handshakes += 1;
            return None;
        }
        while self
            .seconds
            .first_key_value()
            .is_some_and(|(key, _)| *key < first)
        {
            let (_, row) = self.seconds.pop_first().unwrap();
            self.omitted_handshakes += row.started;
        }
        let row = self.seconds.entry(second).or_default();
        row.started += 1;
        Some(row)
    }
}
pub struct TransportStats {
    start: Instant,
    data: Mutex<Data>,
}
impl Default for TransportStats {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            data: Mutex::new(Data::default()),
        }
    }
}
impl TransportStats {
    pub fn begin(&self, known_repeat: bool) -> Handshake<'_> {
        let mut data = self.data.lock().unwrap();
        data.total.started += 1;
        data.total.unfinished += 1;
        Handshake {
            stats: self,
            start: Instant::now(),
            known_repeat,
        }
    }
    pub fn has_tls_failures(&self) -> bool {
        self.data.lock().unwrap().total.failed > 0
    }

    pub fn tcp_failed(&self) {
        self.data.lock().unwrap().tcp_failed += 1;
    }
    pub fn redis_setup_failed(&self) {
        self.data.lock().unwrap().redis_setup_failed += 1;
    }
    pub fn reconnect(&self, elapsed: Duration, ok: bool) {
        let mut d = self.data.lock().unwrap();
        d.reconnect_attempts += 1;
        let second = self.start.elapsed().as_secs();
        let first = second.saturating_sub(WINDOW_SECONDS - 1);
        while d
            .reconnect_seconds
            .first_key_value()
            .is_some_and(|(key, _)| *key < first)
        {
            let (_, (ok, failed, _)) = d.reconnect_seconds.pop_first().unwrap();
            d.omitted_worker_reconnects += ok + failed;
        }
        let bucket = d.reconnect_seconds.entry(second).or_default();
        if ok {
            bucket.0 += 1;
            bucket.2.record(elapsed);
        } else {
            bucket.1 += 1;
        }
        if ok {
            d.reconnect_succeeded += 1;
            d.reconnect_latency.record(elapsed);
        } else {
            d.reconnect_failed += 1;
        }
    }
    pub fn server_info(&self, endpoint: String, info: String) {
        self.data.lock().unwrap().server_info.insert(endpoint, info);
    }
    pub fn snapshot(&self, pcts: &[f64]) -> Value {
        let d = self.data.lock().unwrap();
        let seconds: BTreeMap<_, _> = d
            .seconds
            .iter()
            .map(|(s, o)| (s.to_string(), o.report(pcts)))
            .collect();
        let negotiated: Vec<_> = d
            .negotiated
            .values()
            .map(|(v, n)| json!({"settings": v, "connections": n}))
            .collect();
        let reconnect_seconds: BTreeMap<_, _> = d.reconnect_seconds.iter().map(|(s, (ok, failed, latency))|
            (s.to_string(), json!({"succeeded": ok, "failed": failed, "connect_latency_us": latency.report(pcts)}))).collect();
        json!({"handshakes": d.total.report(pcts), "seconds_by_handshake_completion": seconds, "window_seconds": WINDOW_SECONDS, "omitted_handshake_outcomes": d.omitted_handshakes,
            "negotiated": negotiated, "tcp_failed": d.tcp_failed, "redis_setup_failed": d.redis_setup_failed,
            "worker_reconnects": {"attempts": d.reconnect_attempts, "succeeded": d.reconnect_succeeded,
                "failed": d.reconnect_failed, "connect_latency_us": d.reconnect_latency.report(pcts), "seconds_by_completion": reconnect_seconds, "omitted_outcomes": d.omitted_worker_reconnects},
            "automatic_cluster_reconnects": null,
            "automatic_cluster_reconnects_note": "redis-rs Connect does not distinguish discovery, additional worker connections and reconnects; all physical TLS handshakes are counted",
            "server_info": d.server_info})
    }
}
pub struct Handshake<'a> {
    stats: &'a TransportStats,
    start: Instant,
    known_repeat: bool,
}
impl Handshake<'_> {
    pub fn success(self, connection: &rustls::ClientConnection, endpoint: &str) {
        // Stop timing before metadata parsing and histogram updates.
        let end = Instant::now();
        let elapsed = end - self.start;
        let second = (end - self.stats.start).as_secs();
        let certificate = connection.peer_certificates().and_then(|cs| cs.first()).and_then(|c| {
            use x509_parser::prelude::FromDer;
            x509_parser::certificate::X509Certificate::from_der(c.as_ref()).ok().map(|(_, c)| json!({
                "public_key_algorithm_oid": c.public_key().algorithm.algorithm.to_id_string(),
                "signature_algorithm_oid": c.signature_algorithm.algorithm.to_id_string()
            }))
        });
        let value = json!({"endpoint": endpoint,
            "protocol": connection.protocol_version().map(|v| format!("{v:?}")),
            "cipher_suite": connection.negotiated_cipher_suite().map(|v| format!("{:?}", v.suite()).replace("TLS13_", "TLS_")),
            "group": connection.negotiated_key_exchange_group().map(|v| format!("{:?}", v.name())),
            "handshake_kind": connection.handshake_kind().map(|v| format!("{v:?}")), "certificate": certificate});
        let mut d = self.stats.data.lock().unwrap();
        d.total.unfinished -= 1;
        let kind = connection.handshake_kind();
        d.total.finish(elapsed, kind, self.known_repeat);
        if let Some(row) = d.completed_handshake(second) {
            row.finish(elapsed, kind, self.known_repeat);
        }
        d.negotiated
            .entry(value.to_string())
            .or_insert((value, 0))
            .1 += 1;
    }
    pub fn fail(self) {
        let end = Instant::now();
        let elapsed = end - self.start;
        let mut d = self.stats.data.lock().unwrap();
        d.total.unfinished -= 1;
        d.total.failed += 1;
        d.total.failures.record(elapsed);
        if let Some(row) = d.completed_handshake((end - self.stats.start).as_secs()) {
            row.failed += 1;
            row.failures.record(elapsed);
        }
    }
}
// A dropped measurement leaves its started/unfinished counters intact.

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completion_window_expires_old_sparse_seconds_without_losing_totals() {
        let mut d = Data::default();
        for sec in [0, 0, 59, 60, 120] {
            d.completed_handshake(sec).unwrap().failed += 1;
        }
        assert!(d.completed_handshake(1).is_none());
        assert_eq!(d.omitted_handshakes, 5);
        assert_eq!(d.seconds.keys().copied().collect::<Vec<_>>(), vec![120]);
    }

    #[test]
    fn percentiles_require_enough_observations_and_max_is_exact() {
        let mut h = Latencies::default();
        assert!(h.report(&[99.0])["max_us"].is_null());
        for _ in 0..100 {
            h.record(Duration::from_micros(12345));
        }
        let r = h.report(&[0.0, 50.0, 99.0, 99.9, 99.99, 99.999, 100.0]);
        assert_eq!(r["percentiles"]["p0"]["required_samples"], 1);
        assert_eq!(r["percentiles"]["p100"]["required_samples"], 1);
        assert_eq!(r["max_us"], 12345);
        assert_eq!(r["percentiles"]["p99"]["required_samples"], 100);
        assert_eq!(r["percentiles"]["p99.99"]["required_samples"], 10000);
        assert_eq!(r["percentiles"]["p99.999"]["required_samples"], 100000);
        assert!(r["percentiles"]["p99"]["sufficient_samples"]
            .as_bool()
            .unwrap());
        assert!(r["percentiles"]["p99.9"]["value_us"].is_null());
    }
}
