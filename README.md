# redis-benchmark-rs

A memtier-style Redis benchmark written in Rust. GET-focused, with the memtier flags
people actually reach for: OSS-cluster **or** single-endpoint, TLS, per-connection
rate-limiting, `--ratio`, `--key-pattern`, and `--key-prefix`/`--key-minimum`/`--key-maximum`.

Built on `tokio` + the `redis` crate (async, cluster-async, rustls). TLS uses **rustls**, with ring by default and an opt-in AWS-LC build for hybrid
X25519MLKEM768 key exchange. The default release feature graph remains ring-only.

## Usage

```
redis-benchmark-rs -h <host> -p <port> [flags]
```

| flag | meaning |
|---|---|
| `-h, --host` / `-p, --port` | server endpoint (or a cluster seed) |
| `--cluster-mode` | use the OSS cluster API (slot routing); omit for a single endpoint |
| `--tls` / `--tls-skip-verify` | enable TLS / skip cert verification |
| `--cacert`/`--cert`/`--key` | PEM CA trust roots / client certificate chain / client private key (mTLS) |
| `--tls-provider` | `ring` (default) or `aws-lc-rs` (requires the Cargo feature) |
| `--tls-groups` | colon-separated rustls group names; `X25519` or `X25519MLKEM768` alone is a strict offer |
| `--tls-protocols` | comma-separated `TLSv1.2,TLSv1.3`; omitted uses rustls defaults |
| `--tls-ciphersuites` | colon-separated TLS 1.3 IANA names, e.g. `TLS_AES_128_GCM_SHA256`; requires `--tls-protocols TLSv1.3`; `--tls-ciphers` is an alias |
| `--tls-session-reuse` | `enabled` (shared per-run session cache) or `disabled` (full handshakes) |
| `--connect-timeout` | timeout in seconds for each TCP, TLS and Redis setup phase (default 1) |
| `--reconnect-interval` | reopen after N commands per worker; 0 disables; pipelines reconnect at the next batch boundary |
| `--user` / `-a, --password` | AUTH username / password |
| `--resp` | RESP protocol version `2` or `3` (default 2) |
| `-t, --threads` / `-c, --connections` | worker threads × connections-per-thread |
| `--ratio` | `set:get` (default `0:1` = pure GET; `1:10` = 1 SET / 10 GET) |
| `--key-pattern` | `R` random · `S` sequential · `G` gaussian |
| `--key-prefix` / `--key-minimum` / `--key-maximum` | key namespace and id range |
| `--data-size` | SET payload size in bytes (write side only) |
| `--expiry-range` | `min-max` seconds — SETs get a random TTL in that range (memtier-style); use with `--ratio 1:0` to preload an expiring keyspace |
| `--pipeline` | in-flight commands per connection (forced to 1 in `--cluster-mode`) |
| `--rate-limiting` | per-connection **commands/sec** (0 = unlimited); aggregate ≈ `rate × threads × connections` |
| `--test-time` | duration (seconds) |
| `--print-percentiles` | e.g. `50,99,99.9,99.99,99.999` |
| `--json-out-file` / `--hide-histogram` / `--realtime-latencies` | output control |

### Examples

Pure GET, single endpoint, TLS, rate-limited:
```
redis-benchmark-rs -h 10.0.0.1 -p 12000 --tls --tls-skip-verify \
  -t 16 -c 26 --ratio 0:1 --key-pattern R \
  --key-prefix 'k:' --key-minimum 1 --key-maximum 1700000 \
  --rate-limiting 700 --test-time 600 \
  --print-percentiles 50,99,99.9,99.99,99.999 --json-out-file out.json
```

Cluster mode:
```
redis-benchmark-rs -h 10.0.0.1 -p 12000 --cluster-mode --tls --tls-skip-verify -t 16 -c 26
```

## Strict classical versus hybrid TLS 1.3

These commands connect to an **already-running server**. They do not start or
reconfigure Redis. Use the same host, port, verified classical certificate, AEAD,
keyspace, workload and topology for all three runs. The endpoint must support
both `X25519` and `X25519MLKEM768`, TLS 1.3 and `TLS_AES_128_GCM_SHA256`.
Every cluster node must meet those requirements, and its advertised hostname/IP
must be covered by its certificate.

Do not infer group support from the Redis version alone: Redis 8.8.0 does not
implement `tls-groups`. Check the actual server build and `CONFIG GET tls-groups`
(with an authorized redis-cli connection). OpenSSL 3.5 or a compatible TLS
library is needed for the hybrid group. The acceptance tests below pin and
verify a Redis revision that implements this setting.

Build both binaries (AWS-LC needs a C compiler and CMake):

```sh
~/.cargo/bin/cargo build --locked --release --target-dir target/ring
~/.cargo/bin/cargo build --locked --release --features aws-lc-rs --target-dir target/aws-lc
```

In Bash, set your existing endpoint and CA file, then run:

```bash
HOST=redis.example.com
PORT=6380
CA=/path/to/test-ca.pem
common=(-h "$HOST" -p "$PORT" --tls --cacert "$CA"
        --tls-protocols TLSv1.3 --tls-ciphersuites TLS_AES_128_GCM_SHA256
        --tls-session-reuse disabled
        -t 4 -c 25 --ratio 0:1 --key-pattern R
        --key-prefix 'k:' --key-minimum 1 --key-maximum 1000000
        --test-time 60 --print-percentiles 50,99,99.9)

target/ring/release/redis-benchmark-rs "${common[@]}" \
  --tls-provider ring --tls-groups X25519 --json-out-file ring-classical.json

target/aws-lc/release/redis-benchmark-rs "${common[@]}" \
  --tls-provider aws-lc-rs --tls-groups X25519 --json-out-file aws-classical.json

target/aws-lc/release/redis-benchmark-rs "${common[@]}" \
  --tls-provider aws-lc-rs --tls-groups X25519MLKEM768 --json-out-file aws-hybrid.json
```

First compare ring/classical with AWS-LC/classical to isolate provider effects.
Then compare AWS-LC/classical with AWS-LC/hybrid to isolate the group. Repeat on
the target architecture (e.g. Graviton4); local test results are correctness
checks, not comparative performance claims. Add `--cluster-mode` to all three
commands for cluster tests. Add `--cert client-chain.pem --key client-key.pem`
when the server requires mTLS. `--cacert` supplies the trust store; omitted, the
client uses native roots. `--tls-skip-verify` remains available for ordinary
insecure TLS but is unsuitable for a verified comparison and conflicts with
`--cacert`.

A single group removes every other group from the provider. A hybrid-only offer
cannot fall back to classical X25519. Unknown groups, unsupported provider/group
combinations, invalid protocol/suite names and TLS flags without `--tls` fail
explicitly before connecting. TLS 1.0/1.1 and OpenSSL cipher-policy expressions
are not supported. Group names are case-sensitive (`X25519`, `X25519MLKEM768`,
`secp256r1`, `secp384r1`, subject to provider support). Lists permit negotiation
among their entries and therefore are not strict single-group comparisons.
Neither building AWS-LC nor enabling `--tls` changes the default provider from ring.

For a handshake-focused run against that same endpoint, use one connection,
a command rate limit, and periodic reconnects; for example add
`-t 1 -c 1 --rate-limiting 100 --reconnect-interval 10` (replace the earlier
thread/connection settings). Compare `--tls-session-reuse disabled` with
`enabled`. Session tickets depend on the server; enabling reuse does not prove
that a connection resumed. Normal benchmarks reuse connections and can have
very few handshake samples despite millions of Redis commands.

### Handshake results and limitations

Every TLS connection is measured, including cluster seed/discovery connections
and automatic cluster reconnects. Collection is always on, independent of
`--realtime-latencies`, `--hide-histogram` and JSON output. All timing, metadata
parsing and histogram locking occur during connection setup, outside the
command hot path. The console prints TLS results even with `--hide-histogram`.

JSON retains the existing command report and adds `configuration` and
`transport`. Requested groups/protocols/suites are separate from
`transport.negotiated`, which is populated from the actual rustls connection.
It records endpoint, negotiated protocol/suite/group, handshake kind and
certificate public-key/signature algorithm OIDs. A missing negotiated value is
`null`, never inferred from the request. Identical observations are aggregated
with a connection count rather than retaining one record per connection.

`transport.handshakes` reports started, full (including HelloRetryRequest),
resumed, failed, unfinished and unknown-kind counts. Successful, full, resumed
and failed durations have separate histograms, observation counts and exact
maxima in microseconds. The timer starts **after TCP connects**, immediately
before the rustls handshake, and stops when the handshake completes or fails.
It excludes DNS, TCP, Redis AUTH/HELLO/SELECT, INFO and command execution; it
includes TLS network round trips and certificate verification, not just crypto
CPU time. Canceled attempts remain unfinished. Failed initial connections still
produce a JSON report before the CLI exits unsuccessfully. Any failed TLS
handshake, including on a discovered node, makes the run exit unsuccessfully
after writing its report.

`--print-percentiles` controls command and handshake percentiles. TLS percentile
values are `null` with `sufficient_samples: false` until there is at least one
expected sample in the upper tail: p99 needs 100 observations, p99.9 needs 1,000.
This is a sample-count guard, not a confidence interval. Empty histograms have
null maxima/means, not zero-duration successes. HDR histograms use three
significant digits; exact maxima are tracked separately.

The `seconds_by_handshake_completion` records aggregate outcomes by completion second.
The sparse window retains the most recent 60 seconds ending at the last outcome
and reports omitted older outcomes. Totals cover the whole run, including outstanding
handshakes. `repeat_handshake_latency_us` contains the TLS-only latency for
known standalone worker reconnects. Explicit worker
reconnects have counts, end-to-end **connect** latency and per-second completion
buckets under `worker_reconnects`; this duration is deliberately separate from
TLS latency. Redis-rs' cluster `Connect` hook cannot distinguish automatic
reconnections from discovery or additional worker connections, so
`automatic_cluster_reconnects` is explicitly unavailable. Their physical TLS
handshakes are still fully measured. Single connections do not automatically
reconnect after transport errors unless a worker reconnect interval is set.

TCP, TLS and Redis setup failures are separate. Command IO errors and other
Redis command errors are also separated; `total_errors` keeps its existing
command-error meaning, while `connection_errors` counts failed worker opens.
Plaintext runs retain redis-rs' native transport and do not have physical
TCP/setup counters. TLS settings are explicitly applied on every TLS node and
cannot downgrade to plaintext. The public `connect`, `run`, command/pipeline
methods and CLI workload flags remain available. Because redis-rs' static
cluster constructor has no context argument, only one independent TLS cluster
run can be active per process; conflicting runs fail rather than mixing
providers, trust or telemetry. A run's workers share its context. TLS cluster
startup discovery has an overall limit of three times `--connect-timeout`,
in addition to the per-phase limits, so incompatible discovered nodes cannot
keep startup retrying indefinitely. Single runs
and plaintext clusters do not have this restriction.

Reports include client/toolchain/architecture, lockfile dependency versions,
compiled AWS-LC availability, selected provider, session policy and workload
parameters (never passwords). `INFO server` is collected best-effort on existing
connections; denied INFO is marked unavailable. Redis INFO does not identify
the server's crypto library, certificate private-key configuration or topology
hardware. Record the server source revision, TLS library/build, certificate
algorithm, CPU model and deployment topology independently alongside each
report. The lockfile version list includes optional packages; it does not imply
every listed provider was compiled or selected. Benchmark elapsed time retains
the existing startup-inclusive behavior.

### Tests

```sh
~/.cargo/bin/cargo test --locked
~/.cargo/bin/cargo test --locked --features aws-lc-rs
~/.cargo/bin/cargo clippy --locked --all-targets --all-features -- -D warnings
```

The Rust transport tests generate a new CA for each fixture and require no
external service. The real Redis harness starts isolated temporary servers,
generates a per-run RSA CA/certificate, verifies `tls-groups`, and exercises
both groups, both mismatch directions, mTLS, bad CA/hostname, AUTH/RESP3,
resumption, plaintext and three-node cluster discovery:

```sh
python3 tests/tls_redis.py --binary target/aws-lc/release/redis-benchmark-rs \
  --redis-server /path/to/redis-with-tls-groups/src/redis-server \
  --openssl /path/to/openssl-3.5/bin/openssl --aws-lc
```

Omit `--aws-lc` for the ring-only binary. CI tests both release feature graphs
against pinned Redis source `58954a2c900ad7456b1e65365e450a059faee9e4` with
OpenSSL 3.5. The harness keeps reports/logs under `target/tls-acceptance`, removes
its temporary keys/data, and stops only the servers it started.

## Install

Download the static binary from the latest [release](../../releases) (works on RHEL 8/9,
Ubuntu 22.04/24.04, …):

```
curl -sfLO https://github.com/redis-performance/redis-benchmark-rs/releases/latest/download/redis-benchmark-rs-x86_64-musl
chmod +x redis-benchmark-rs-x86_64-musl && ./redis-benchmark-rs-x86_64-musl --help
```

Or install the native package: `*.el8.rpm`, `*.el9.rpm`, `*.jammy.deb`, `*.noble.deb`.

## Build

```
cargo build --release
# static (portable) build:
cargo build --release --no-default-features --target x86_64-unknown-linux-musl
```

## Status / roadmap

- [x] single-endpoint + cluster-mode, GET + `--ratio` SET
- [x] `--key-pattern` (R/S/G), key-prefix/min/max, rate-limiting, pipeline
- [x] verified TLS / mTLS, explicit ring/AWS-LC providers, strict TLS groups
- [x] actual TLS handshake telemetry, HDR percentiles + JSON out; multi-distro release
- [ ] hash-tag key templates, multi-key & transaction modes
