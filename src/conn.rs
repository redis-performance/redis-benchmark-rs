use crate::{cli::Args, transport_stats::TransportStats};
use anyhow::{Context, Result};
use redis::{
    aio::{ConnectionLike, MultiplexedConnection},
    cluster_async::ClusterConnection,
    AsyncConnectionConfig, ConnectionAddr, ConnectionInfo, IntoConnectionInfo, RedisFuture,
};
use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

pub enum AnyConn {
    Single(TransportConnection),
    Cluster(ClusterConnection<TransportConnection>, Arc<Transport>),
    PlainCluster(ClusterConnection, Arc<Transport>),
    PlainSingle(MultiplexedConnection, Arc<Transport>),
}
impl AnyConn {
    pub async fn run(&mut self, cmd: &redis::Cmd) -> redis::RedisResult<redis::Value> {
        match self {
            Self::Single(c) => cmd.query_async(c).await,
            Self::Cluster(c, _) => cmd.query_async(c).await,
            Self::PlainCluster(c, _) => cmd.query_async(c).await,
            Self::PlainSingle(c, _) => cmd.query_async(c).await,
        }
    }
    pub async fn run_pipe(&mut self, pipe: &redis::Pipeline) -> redis::RedisResult<redis::Value> {
        match self {
            Self::Single(c) => pipe.query_async(c).await,
            Self::Cluster(c, _) => pipe.query_async(c).await,
            Self::PlainCluster(c, _) => pipe.query_async(c).await,
            Self::PlainSingle(c, _) => pipe.query_async(c).await,
        }
    }
    pub fn transport(&self) -> Arc<Transport> {
        match self {
            Self::Single(c) => c.transport.clone(),
            Self::Cluster(_, t) | Self::PlainCluster(_, t) | Self::PlainSingle(_, t) => t.clone(),
        }
    }
}

pub struct Transport {
    pub tls: Option<Arc<rustls::ClientConfig>>,
    pub stats: TransportStats,
    timeout: Duration,
}
impl Transport {
    pub fn new(args: &Args) -> Result<Arc<Self>> {
        args.validate()?;
        Ok(Arc::new(Self {
            tls: crate::tls::config(args)?,
            stats: TransportStats::default(),
            timeout: Duration::from_secs_f64(args.connect_timeout),
        }))
    }
}

// redis-rs' public cluster Connect trait is a static constructor without a context
// parameter. One live cluster transport lease is allowed; never overwrite it.
// The connection wrappers (including redis-rs background task clones) retain it.
static CLUSTER_TRANSPORT: Mutex<Weak<Transport>> = Mutex::new(Weak::new());
fn register_cluster(transport: &Arc<Transport>) -> Result<()> {
    let mut slot = CLUSTER_TRANSPORT.lock().unwrap();
    if let Some(active) = slot.upgrade() {
        anyhow::ensure!(Arc::ptr_eq(&active, transport),
            "another cluster run is active; redis-rs Connect supports one benchmark cluster context per process");
    }
    *slot = Arc::downgrade(transport);
    Ok(())
}

struct Driver(tokio::task::JoinHandle<()>);
impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}
#[derive(Clone)]
pub struct TransportConnection {
    inner: MultiplexedConnection,
    _driver: Arc<Driver>,
    transport: Arc<Transport>,
}
impl ConnectionLike for TransportConnection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a redis::Cmd) -> RedisFuture<'a, redis::Value> {
        self.inner.req_packed_command(cmd)
    }
    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<redis::Value>> {
        self.inner.req_packed_commands(cmd, offset, count)
    }
    fn get_db(&self) -> i64 {
        self.inner.get_db()
    }
}
impl redis::cluster_async::Connect for TransportConnection {
    fn connect_with_config<'a, T>(info: T, config: AsyncConnectionConfig) -> RedisFuture<'a, Self>
    where
        T: IntoConnectionInfo + Send + 'a,
    {
        Box::pin(async move {
            let transport = CLUSTER_TRANSPORT.lock().unwrap().upgrade().ok_or_else(|| {
                redis::RedisError::from((
                    redis::ErrorKind::InvalidClientConfig,
                    "missing cluster transport context",
                ))
            })?;
            open(info.into_connection_info()?, config, transport, false)
                .await
                .map_err(|e| {
                    redis::RedisError::from((
                        redis::ErrorKind::Io,
                        "transport connection failed",
                        format!("{e:#}"),
                    ))
                })
        })
    }
}
async fn open(
    info: ConnectionInfo,
    config: AsyncConnectionConfig,
    transport: Arc<Transport>,
    known_repeat: bool,
) -> Result<TransportConnection> {
    let (host, port) = match info.addr() {
        ConnectionAddr::TcpTls { host, port, .. } => (host.as_str(), *port),
        _ => anyhow::bail!("TLS benchmark received a non-TLS node address"),
    };
    let tls = transport
        .tls
        .as_ref()
        .context("missing TLS configuration")?;
    let endpoint = format!("{host}:{port}");
    let tcp = match tokio::time::timeout(
        transport.timeout,
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    {
        Ok(Ok(tcp)) => tcp,
        result => {
            transport.stats.tcp_failed();
            anyhow::bail!("TCP connect {endpoint}: {result:?}");
        }
    };
    // Preserve redis-rs TCP_NODELAY default.
    tcp.set_nodelay(info.tcp_settings().nodelay())?;
    let stream = {
        let name =
            rustls::pki_types::ServerName::try_from(host.to_owned()).context("TLS server name")?;
        let connector = tokio_rustls::TlsConnector::from(tls.clone());
        let measurement = transport.stats.begin(known_repeat);
        match tokio::time::timeout(transport.timeout, connector.connect(name, tcp)).await {
            Ok(Ok(stream)) => {
                measurement.success(stream.get_ref().1, &endpoint);
                stream
            }
            Ok(Err(e)) => {
                measurement.fail();
                anyhow::bail!("TLS handshake {endpoint}: {e}");
            }
            Err(e) => {
                measurement.fail();
                anyhow::bail!("TLS handshake timeout {endpoint}: {e}");
            }
        }
    };
    let result = tokio::time::timeout(
        transport.timeout,
        MultiplexedConnection::new_with_config(info.redis_settings(), stream, config),
    )
    .await;
    let (inner, driver) = match result {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            transport.stats.redis_setup_failed();
            return Err(e).context("Redis setup (AUTH/HELLO/SELECT)");
        }
        Err(e) => {
            transport.stats.redis_setup_failed();
            return Err(e).context("Redis setup timeout");
        }
    };
    let mut connection = TransportConnection {
        inner,
        _driver: Arc::new(Driver(tokio::spawn(driver))),
        transport,
    };
    // Metadata is best-effort: ACLs may deny INFO. No extra TLS connection is opened.
    let info: redis::RedisResult<String> = redis::cmd("INFO")
        .arg("server")
        .query_async(&mut connection)
        .await;
    let summary = match info {
        Ok(info) => info
            .lines()
            .filter(|l| {
                l.starts_with("redis_version:")
                    || l.starts_with("redis_build_id:")
                    || l.starts_with("os:")
                    || l.starts_with("arch_bits:")
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Err(_) => "unavailable (INFO server denied or failed)".into(),
    };
    connection.transport.stats.server_info(endpoint, summary);
    Ok(connection)
}

/// Percent-encode the URL-reserved ASCII chars so passwords/usernames survive
/// being placed in the userinfo of a connection URL.
fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '@' | ':' | '/' | '#' | '%' | '?' | '&' => {
                for b in c.to_string().bytes() {
                    o.push_str(&format!("%{b:02X}"));
                }
            }
            _ => o.push(c),
        }
    }
    o
}

/// Build a connection URL. `rediss://` for TLS; the `#insecure` fragment skips
/// certificate verification (redis-rs convention); userinfo carries AUTH.
fn url(args: &Args) -> String {
    let scheme = if args.tls { "rediss" } else { "redis" };
    let auth = match (&args.user, &args.password) {
        (Some(u), Some(p)) => format!("{}:{}@", enc(u), enc(p)),
        (None, Some(p)) => format!(":{}@", enc(p)),
        (Some(u), None) => format!("{}@", enc(u)),
        (None, None) => String::new(),
    };
    let host = if args.host.contains(':') && !args.host.starts_with('[') {
        format!("[{}]", args.host)
    } else {
        args.host.clone()
    };
    let mut u = format!("{scheme}://{auth}{host}:{}", args.port);
    let frag = if args.tls && args.tls_skip_verify {
        "#insecure"
    } else {
        ""
    };
    if args.resp == 3 {
        u.push_str("/?protocol=resp3");
        u.push_str(frag);
    } else if !frag.is_empty() {
        u.push('/');
        u.push_str(frag);
    }
    u
}

/// Open a standalone connection context (benchmark runs share one via connect_with).
pub async fn connect(args: &Args) -> Result<AnyConn> {
    connect_with(args, Transport::new(args)?).await
}
pub async fn connect_with(args: &Args, transport: Arc<Transport>) -> Result<AnyConn> {
    connect_for_worker(args, transport, false).await
}
pub(crate) async fn connect_for_worker(
    args: &Args,
    transport: Arc<Transport>,
    repeat: bool,
) -> Result<AnyConn> {
    let u = url(args);
    if !args.tls {
        return if args.cluster_mode {
            let client = redis::cluster::ClusterClient::builder(vec![u])
                .build()
                .context("building cluster client")?;
            Ok(AnyConn::PlainCluster(
                client
                    .get_async_connection()
                    .await
                    .context("cluster connect")?,
                transport,
            ))
        } else {
            let client = redis::Client::open(u).context("opening client")?;
            Ok(AnyConn::PlainSingle(
                client
                    .get_multiplexed_async_connection()
                    .await
                    .context("single connect")?,
                transport,
            ))
        };
    }
    if args.cluster_mode {
        register_cluster(&transport)?;
        let client = redis::cluster::ClusterClient::builder(vec![u])
            .connection_timeout(transport.timeout)
            .build()
            .context("building cluster client")?;
        let conn = tokio::time::timeout(
            transport.timeout.saturating_mul(3),
            client.get_async_generic_connection::<TransportConnection>(),
        )
        .await
        .context("TLS cluster discovery timeout (3 x --connect-timeout)")?
        .context("cluster connect")?;
        anyhow::ensure!(
            !transport.stats.has_tls_failures(),
            "TLS cluster discovery encountered failed handshakes; refusing a partial comparison"
        );
        Ok(AnyConn::Cluster(conn, transport))
    } else {
        let info = u.into_connection_info().context("opening client")?;
        let config = AsyncConnectionConfig::new().set_connection_timeout(Some(transport.timeout));
        Ok(AnyConn::Single(
            open(info, config, transport, repeat).await?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn cluster_context_cannot_be_overwritten() {
        let a = Args::parse_from(["test", "--tls", "--tls-skip-verify"]);
        let first = Transport::new(&a).unwrap();
        let second = Transport::new(&a).unwrap();
        register_cluster(&first).unwrap();
        register_cluster(&first).unwrap();
        assert!(register_cluster(&second).is_err());
        drop(first);
        register_cluster(&second).unwrap();
    }

    #[test]
    fn ipv6_seed_url_and_auth_survive() {
        let a = Args::parse_from([
            "test",
            "-h",
            "::1",
            "--tls",
            "--resp",
            "3",
            "--password",
            "a@b:/?#%",
        ]);
        let info = url(&a).into_connection_info().unwrap();
        assert_eq!(info.redis_settings().password(), a.password.as_deref());
        assert_eq!(
            info.redis_settings().protocol(),
            redis::ProtocolVersion::RESP3
        );
        assert!(matches!(info.addr(), ConnectionAddr::TcpTls { .. }));
    }
}
