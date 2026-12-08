use crate::cli::Args;
use hdrhistogram::Histogram;
use serde::Serialize;
use std::time::Duration;

/// Per-worker (and, after merge, aggregate) counters + latency histograms.
pub struct WorkerStats {
    pub transport: Option<serde_json::Value>,
    pub connection_errors: u64,
    pub command_io_errors: u64,
    pub command_redis_errors: u64,
    pub gets: u64,
    pub get_hits: u64,
    pub get_miss: u64,
    pub get_err: u64,
    pub sets: u64,
    pub set_err: u64,
    pub get_h: Histogram<u64>, // microseconds
    pub set_h: Histogram<u64>,
}

impl WorkerStats {
    pub fn new() -> Self {
        Self {
            transport: None,
            connection_errors: 0,
            command_io_errors: 0,
            command_redis_errors: 0,
            gets: 0,
            get_hits: 0,
            get_miss: 0,
            get_err: 0,
            sets: 0,
            set_err: 0,
            get_h: Histogram::new(3).expect("hdr get"),
            set_h: Histogram::new(3).expect("hdr set"),
        }
    }

    pub fn record(&mut self, is_set: bool, d: Duration, miss: bool) {
        let us = d.as_micros() as u64;
        if is_set {
            self.sets += 1;
            let _ = self.set_h.record(us);
        } else {
            self.gets += 1;
            if miss {
                self.get_miss += 1;
            } else {
                self.get_hits += 1;
            }
            let _ = self.get_h.record(us);
        }
    }

    pub fn record_err(&mut self, is_set: bool) {
        if is_set {
            self.set_err += 1;
        } else {
            self.get_err += 1;
        }
    }

    pub fn classify_error(&mut self, error: &redis::RedisError, commands: u64) {
        if error.is_io_error() {
            self.command_io_errors += commands;
        } else {
            self.command_redis_errors += commands;
        }
    }

    pub fn merge(&mut self, o: &WorkerStats) {
        self.connection_errors += o.connection_errors;
        self.command_io_errors += o.command_io_errors;
        self.command_redis_errors += o.command_redis_errors;
        self.gets += o.gets;
        self.get_hits += o.get_hits;
        self.get_miss += o.get_miss;
        self.get_err += o.get_err;
        self.sets += o.sets;
        self.set_err += o.set_err;
        let _ = self.get_h.add(&o.get_h);
        let _ = self.set_h.add(&o.set_h);
    }
}

impl Default for WorkerStats {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Serialize)]
struct CmdReport {
    ops: u64,
    ops_per_sec: f64,
    hits_per_sec: f64,
    misses_per_sec: f64,
    hit_ratio_pct: f64,
    miss_ratio_pct: f64,
    avg_latency_ms: f64,
    percentiles_ms: std::collections::BTreeMap<String, f64>,
}

#[derive(Serialize)]
struct Report {
    transport: Option<serde_json::Value>,
    configuration: serde_json::Value,
    runtime_secs: f64,
    total_ops: u64,
    total_ops_per_sec: f64,
    total_errors: u64,
    connection_errors: u64,
    command_io_errors: u64,
    command_redis_errors: u64,
    gets: CmdReport,
    sets: CmdReport,
}

fn cmd_report(
    h: &Histogram<u64>,
    ops: u64,
    hits: u64,
    miss: u64,
    secs: f64,
    pcts: &[f64],
) -> CmdReport {
    let percentiles_ms = pcts
        .iter()
        .map(|p| (fmt_pct(*p), h.value_at_quantile(p / 100.0) as f64 / 1000.0))
        .collect();
    let lookups = hits + miss;
    let (hit_ratio_pct, miss_ratio_pct) = if lookups > 0 {
        (
            100.0 * hits as f64 / lookups as f64,
            100.0 * miss as f64 / lookups as f64,
        )
    } else {
        (0.0, 0.0)
    };
    CmdReport {
        ops,
        ops_per_sec: ops as f64 / secs,
        hits_per_sec: hits as f64 / secs,
        misses_per_sec: miss as f64 / secs,
        hit_ratio_pct,
        miss_ratio_pct,
        avg_latency_ms: h.mean() / 1000.0,
        percentiles_ms,
    }
}

pub fn fmt_pct(p: f64) -> String {
    if (p.fract()).abs() < f64::EPSILON {
        format!("p{}", p as u64)
    } else {
        format!("p{}", p)
    }
}

pub fn report(agg: &WorkerStats, args: &Args, actual_secs: f64) -> anyhow::Result<()> {
    let secs = if actual_secs > 0.0 {
        actual_secs
    } else {
        args.test_time.max(1) as f64
    };
    let pcts = args.percentiles();
    let gets = cmd_report(
        &agg.get_h,
        agg.gets,
        agg.get_hits,
        agg.get_miss,
        secs,
        &pcts,
    );
    let sets = cmd_report(&agg.set_h, agg.sets, 0, 0, secs, &pcts);
    let total_ops = agg.gets + agg.sets;

    let errs = agg.get_err + agg.set_err;
    if !args.hide_histogram {
        println!("\n=== RESULTS ({secs:.1} s) ===");
        print_row("GET", &gets, agg.get_err, true);
        if agg.sets > 0 {
            print_row("SET", &sets, agg.set_err, false);
        }
        println!(
            "TOTAL   {:>10.0} ops/sec   ({} ops, {} get-misses, {} errors)",
            total_ops as f64 / secs,
            total_ops,
            agg.get_miss,
            errs
        );
        if errs > 0 {
            let attempts = (total_ops + errs).max(1);
            println!(
                "WARNING: {errs} command errors ({:.2}% of attempts) — results may be invalid",
                100.0 * errs as f64 / attempts as f64
            );
        }
    }

    if args.tls {
        if let Some(transport) = &agg.transport {
            println!("TLS requested: provider={} protocols={} groups={} suites={} session_reuse={} verify={}",
                args.tls_provider, args.tls_protocols.as_deref().unwrap_or("default"),
                args.tls_groups.as_deref().unwrap_or("default"), args.tls_ciphersuites.as_deref().unwrap_or("default"),
                args.tls_session_reuse, !args.tls_skip_verify);
            let h = &transport["handshakes"];
            println!("TLS handshakes: {} started, {} full, {} resumed, {} failed, {} unfinished, {} unknown kind",
                h["started"], h["full"], h["resumed"], h["failed"], h["unfinished"], h["unknown_kind"]);
            for field in [
                "latency_us",
                "repeat_handshake_latency_us",
                "full_latency_us",
                "resumed_latency_us",
                "failed_latency_us",
            ] {
                print_tls_latency(field, &h[field]);
            }
            println!("TLS negotiated: {}", transport["negotiated"]);
            println!(
                "Connection failures: {} TCP, {} Redis setup, {} worker opens",
                transport["tcp_failed"], transport["redis_setup_failed"], agg.connection_errors
            );
            println!(
                "Worker reconnects (end-to-end connection timing): {}",
                transport["worker_reconnects"]
            );
            if args.cluster_mode {
                println!("Automatic cluster reconnect counts: unavailable; their TLS handshakes are included above");
            }
            println!(
                "TLS per-second buckets (by handshake completion): {}",
                transport["seconds_by_handshake_completion"]
            );
        }
    }
    if let Some(path) = &args.json_out_file {
        let rep = Report {
            transport: agg.transport.clone(),
            configuration: serde_json::json!({
                "client_version": env!("CARGO_PKG_VERSION"), "rustc": env!("BENCH_RUSTC"),
                "lockfile_dependencies": env!("BENCH_DEPS"), "aws_lc_compiled": cfg!(feature = "aws-lc-rs"), "architecture": std::env::consts::ARCH,
                "os": std::env::consts::OS, "tls": args.tls,
                "provider": if args.tls { Some(&args.tls_provider) } else { None },
                "requested_groups": args.tls_groups, "requested_protocols": args.tls_protocols,
                "requested_ciphersuites": args.tls_ciphersuites, "session_reuse": args.tls_session_reuse,
                "certificate_verification": args.tls.then_some(!args.tls_skip_verify), "custom_ca": args.cacert,
                "mtls": args.cert.is_some(), "host": args.host, "port": args.port,
                "cluster_mode": args.cluster_mode, "threads": args.threads, "connections_per_thread": args.connections,
                "ratio": args.ratio, "key_pattern": format!("{:?}", args.key_pattern),
                "key_prefix": args.key_prefix, "key_minimum": args.key_minimum, "key_maximum": args.key_maximum,
                "data_size": args.data_size, "expiry_range": args.expiry_range, "pipeline": args.pipeline,
                "rate_limiting": args.rate_limiting, "test_time": args.test_time, "resp": args.resp,
                "reconnect_interval": args.reconnect_interval, "connect_timeout": args.connect_timeout,
                "server_crypto_library": "unavailable via Redis INFO; record server build independently"
            }),
            runtime_secs: secs,
            total_ops,
            total_ops_per_sec: total_ops as f64 / secs,
            total_errors: errs,
            connection_errors: agg.connection_errors,
            command_io_errors: agg.command_io_errors,
            command_redis_errors: agg.command_redis_errors,
            gets,
            sets,
        };
        std::fs::write(path, serde_json::to_string_pretty(&rep)?)?;
        eprintln!("wrote {path}");
    }
    Ok(())
}

fn print_tls_latency(label: &str, value: &serde_json::Value) {
    print!(
        "TLS {label}: {} observations, max {} us",
        value["observations"], value["max_us"]
    );
    if let Some(pcts) = value["percentiles"].as_object() {
        for (p, v) in pcts {
            if v["sufficient_samples"] == true {
                print!(" {p}={} us", v["value_us"]);
            } else {
                print!(" {p}=unavailable (needs {} samples)", v["required_samples"]);
            }
        }
    }
    println!();
}

fn print_row(name: &str, r: &CmdReport, errs: u64, show_hitmiss: bool) {
    print!(
        "{name:5} {:>10.0} ops/sec  avg {:>7.3} ms  ",
        r.ops_per_sec, r.avg_latency_ms
    );
    if show_hitmiss {
        print!(
            "hit {:>5.1}% miss {:>5.1}%  ",
            r.hit_ratio_pct, r.miss_ratio_pct
        );
    }
    print!("errs {errs:>5} | ");
    for (p, v) in &r.percentiles_ms {
        print!("{p} {:.3}  ", v);
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn counts_hits_misses_and_merges() {
        let mut a = WorkerStats::new();
        a.record(false, Duration::from_micros(100), false); // get hit
        a.record(false, Duration::from_micros(100), true); // get miss
        a.record(true, Duration::from_micros(100), false); // set
        assert_eq!((a.gets, a.get_hits, a.get_miss, a.sets), (2, 1, 1, 1));
        let mut b = WorkerStats::new();
        b.record(false, Duration::from_micros(50), true);
        a.merge(&b);
        assert_eq!((a.gets, a.get_miss), (3, 2));
    }

    #[test]
    fn percentile_labels() {
        assert_eq!(fmt_pct(50.0), "p50");
        assert_eq!(fmt_pct(99.9), "p99.9");
        assert_eq!(fmt_pct(99.999), "p99.999");
    }
}
