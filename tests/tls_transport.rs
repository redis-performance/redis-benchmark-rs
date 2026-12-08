//! Deterministic transport tests. Real Redis/cluster coverage is in tls_redis.py.
use clap::Parser;
use redis_benchmark_rs::{
    cli::Args,
    conn::{connect_with, Transport},
};
use rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

struct Fixture {
    dir: tempfile::TempDir,
    cert: rustls::pki_types::CertificateDer<'static>,
    key: Vec<u8>,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca = ca_params.self_signed(&ca_key).unwrap();
        std::fs::write(dir.path().join("ca.pem"), ca.pem()).unwrap();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        let key = rcgen::KeyPair::generate().unwrap();
        let params =
            rcgen::CertificateParams::new(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
        let cert = params.signed_by(&key, &issuer).unwrap();
        Self {
            dir,
            cert: cert.der().clone(),
            key: key.serialize_der(),
        }
    }
    fn args(&self, port: u16) -> Args {
        Args::parse_from([
            "test",
            "--tls",
            "--cacert",
            self.dir.path().join("ca.pem").to_str().unwrap(),
            "--tls-protocols",
            "TLSv1.3",
            "--tls-groups",
            "X25519",
            "--tls-ciphersuites",
            "TLS_AES_128_GCM_SHA256",
            "--port",
            &port.to_string(),
            "--threads",
            "1",
            "--connections",
            "1",
            "--test-time",
            "1",
        ])
    }
    async fn server(
        &self,
        group: &str,
        delay: Duration,
        auth_error: bool,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        #[cfg(feature = "aws-lc-rs")]
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        #[cfg(not(feature = "aws-lc-rs"))]
        let mut provider = rustls::crypto::ring::default_provider();
        provider
            .kx_groups
            .retain(|g| format!("{:?}", g.name()) == group);
        assert_eq!(provider.kx_groups.len(), 1);
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![self.cert.clone()],
                PrivatePkcs8KeyDer::from(self.key.clone()).into(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    tokio::time::sleep(delay).await;
                    let mut stream = BufReader::new(tls);
                    loop {
                        let mut line = String::new();
                        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let n: usize = line.trim().strip_prefix('*').unwrap().parse().unwrap();
                        let mut args = Vec::new();
                        for _ in 0..n {
                            line.clear();
                            stream.read_line(&mut line).await.unwrap();
                            let len: usize =
                                line.trim().strip_prefix('$').unwrap().parse().unwrap();
                            let mut bytes = vec![0; len + 2];
                            stream.read_exact(&mut bytes).await.unwrap();
                            args.push(String::from_utf8_lossy(&bytes[..len]).to_string());
                        }
                        let reply = if auth_error {
                            "-WRONGPASS bad credentials\r\n"
                        } else if args[0] == "INFO" {
                            "$23\r\nredis_version:fixture\r\n\r\n"
                        } else {
                            "+OK\r\n"
                        };
                        if stream.get_mut().write_all(reply.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (port, task)
    }
}

#[tokio::test]
async fn verified_classical_metadata_and_resumption() {
    let f = Fixture::new();
    let (port, server) = f.server("X25519", Duration::ZERO, false).await;
    let args = f.args(port);
    let transport = Transport::new(&args).unwrap();
    for _ in 0..3 {
        let mut c = connect_with(&args, transport.clone()).await.unwrap();
        c.run(&redis::cmd("PING")).await.unwrap();
    }
    let report = transport.stats.snapshot(&[50.0, 99.0]);
    assert_eq!(report["handshakes"]["started"], 3);
    assert_eq!(report["handshakes"]["full"], 1);
    assert_eq!(report["handshakes"]["resumed"], 2);
    assert_eq!(report["handshakes"]["failed"], 0);
    assert_eq!(report["handshakes"]["latency_us"]["observations"], 3);
    assert!(report["handshakes"]["latency_us"]["percentiles"]["p99"]["value_us"].is_null());
    for item in report["negotiated"].as_array().unwrap() {
        assert_eq!(item["settings"]["protocol"], "TLSv1_3");
        assert_eq!(item["settings"]["cipher_suite"], "TLS_AES_128_GCM_SHA256");
        assert_eq!(item["settings"]["group"], "X25519");
        assert!(!item["settings"]["certificate"].is_null());
    }
    server.abort();
}

#[tokio::test]
async fn disabled_resumption_and_redis_setup_not_timed_as_tls() {
    let f = Fixture::new();
    let (port, server) = f.server("X25519", Duration::from_millis(250), false).await;
    let mut args = f.args(port);
    args.tls_session_reuse = "disabled".into();
    let t = Transport::new(&args).unwrap();
    for _ in 0..2 {
        connect_with(&args, t.clone()).await.unwrap();
    }
    let r = t.stats.snapshot(&[50.0]);
    assert_eq!(r["handshakes"]["full"], 2);
    assert_eq!(r["handshakes"]["resumed"], 0);
    assert!(r["handshakes"]["latency_us"]["max_us"].as_u64().unwrap() < 200_000);
    server.abort();
}

#[tokio::test]
async fn verification_group_tcp_and_redis_failures_are_distinct() {
    let f = Fixture::new();
    let (port, server) = f.server("X25519", Duration::ZERO, false).await;
    let mut args = f.args(port);
    let other_ca = Fixture::new();
    args.cacert = other_ca.args(port).cacert;
    let t = Transport::new(&args).unwrap();
    assert!(connect_with(&args, t.clone()).await.is_err());
    assert_eq!(t.stats.snapshot(&[])["handshakes"]["failed"], 1);
    assert_eq!(t.stats.snapshot(&[])["tcp_failed"], 0);
    args = f.args(port);
    args.tls_groups = Some("secp256r1".into());
    let t = Transport::new(&args).unwrap();
    assert!(connect_with(&args, t.clone()).await.is_err());
    assert_eq!(t.stats.snapshot(&[])["handshakes"]["failed"], 1);
    server.abort();
    let (port, server) = f.server("X25519", Duration::ZERO, true).await;
    args = f.args(port);
    args.password = Some("bad".into());
    let t = Transport::new(&args).unwrap();
    assert!(connect_with(&args, t.clone()).await.is_err());
    let r = t.stats.snapshot(&[]);
    assert_eq!(r["handshakes"]["full"], 1);
    assert_eq!(r["redis_setup_failed"], 1);
    server.abort();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    args.port = listener.local_addr().unwrap().port();
    drop(listener);
    let t = Transport::new(&args).unwrap();
    assert!(connect_with(&args, t.clone()).await.is_err());
    let r = t.stats.snapshot(&[]);
    assert_eq!(r["tcp_failed"], 1);
    assert_eq!(r["handshakes"]["started"], 0);
    assert!(r["handshakes"]["latency_us"]["max_us"].is_null());
}

#[cfg(feature = "aws-lc-rs")]
#[tokio::test]
async fn hybrid_is_strict_and_provider_explicit() {
    let f = Fixture::new();
    let (port, server) = f.server("X25519MLKEM768", Duration::ZERO, false).await;
    let mut args = f.args(port);
    args.tls_provider = "aws-lc-rs".into();
    args.tls_groups = Some("X25519MLKEM768".into());
    let t = Transport::new(&args).unwrap();
    connect_with(&args, t.clone()).await.unwrap();
    assert_eq!(
        t.stats.snapshot(&[])["negotiated"][0]["settings"]["group"],
        "X25519MLKEM768"
    );
    args.tls_groups = Some("X25519".into());
    assert!(connect_with(&args, Transport::new(&args).unwrap())
        .await
        .is_err());
    server.abort();
    let (port, server) = f.server("X25519", Duration::ZERO, false).await;
    args.port = port;
    args.tls_groups = Some("X25519MLKEM768".into());
    let t = Transport::new(&args).unwrap();
    assert!(connect_with(&args, t.clone()).await.is_err());
    assert_eq!(t.stats.snapshot(&[])["handshakes"]["failed"], 1);
    server.abort();
}

#[test]
fn invalid_settings_fail_before_connect() {
    for flags in [
        vec!["--tls-groups", "X25519"],
        vec!["--tls", "--cert", "missing"],
        vec!["--tls", "--tls-protocols", "TLSv1"],
        vec!["--tls", "--tls-groups", "X25519:garbage"],
        vec!["--tls", "--tls-groups", "X25519MLKEM768"],
        vec!["--tls", "--tls-ciphersuites", "TLS_AES_128_GCM_SHA256"],
        vec![
            "--tls",
            "--tls-protocols",
            "TLSv1.3",
            "--tls-ciphersuites",
            "garbage",
        ],
        vec!["--tls", "--cacert", "missing", "--tls-skip-verify"],
        vec!["--connect-timeout", "NaN"],
        vec!["--connect-timeout", "1e100"],
    ] {
        let mut argv = vec!["test"];
        argv.extend(flags);
        let a = Args::parse_from(argv);
        assert!(Transport::new(&a).is_err(), "{a:?}");
    }
    #[cfg(not(feature = "aws-lc-rs"))]
    assert!(Transport::new(&Args::parse_from([
        "test",
        "--tls",
        "--tls-provider",
        "aws-lc-rs"
    ]))
    .is_err());
}

#[tokio::test]
async fn handshake_timeout_and_cancellation_remain_truthful() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut a = f.args(listener.local_addr().unwrap().port());
    a.connect_timeout = 0.05;
    let t = Transport::new(&a).unwrap();
    assert!(connect_with(&a, t.clone()).await.is_err());
    let r = t.stats.snapshot(&[]);
    assert_eq!(r["handshakes"]["failed"], 1);
    assert_eq!(r["handshakes"]["failed_latency_us"]["observations"], 1);
    {
        let _measurement = t.stats.begin(false);
    }
    assert_eq!(t.stats.snapshot(&[])["handshakes"]["unfinished"], 1);
}
