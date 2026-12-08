#!/usr/bin/env python3
"""Real Redis TLS/cluster acceptance tests. No third-party Python packages.
Requires Redis with tls-groups and OpenSSL >=3.5 for the hybrid cases.
All servers, certificates, ports and data are isolated and cleaned up.
"""
import argparse
import contextlib
import json
import os
import pathlib
import socket
import subprocess
import tempfile
import time


def command(*args):
    try:
        return subprocess.check_output(args, stderr=subprocess.STDOUT, text=True,
                                       env={**os.environ, "OPENSSL_CONF": os.devnull}).strip()
    except subprocess.CalledProcessError as e:
        raise RuntimeError(e.output) from e


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def redis(port, *args):
    with socket.create_connection(("127.0.0.1", port), timeout=2) as sock:
        wire = f"*{len(args)}\r\n".encode()
        for arg in args:
            data = str(arg).encode()
            wire += f"${len(data)}\r\n".encode() + data + b"\r\n"
        sock.sendall(wire)
        f = sock.makefile("rb")

        def read():
            line = f.readline().decode().rstrip("\r\n")
            if not line:
                raise RuntimeError("closed Redis connection")
            kind, value = line[0], line[1:]
            if kind == "-":
                raise RuntimeError(value)
            if kind == "+":
                return value
            if kind == ":":
                return int(value)
            if kind == "$":
                if int(value) == -1:
                    return None
                data = f.read(int(value)).decode()
                assert f.read(2) == b"\r\n"
                return data
            if kind == "*":
                return [read() for _ in range(int(value))]
            raise AssertionError(line)

        return read()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", required=True)
    p.add_argument("--redis-server", required=True)
    p.add_argument("--openssl", default="openssl")
    p.add_argument("--aws-lc", action="store_true")
    p.add_argument("--artifacts", default="target/tls-acceptance")
    args = p.parse_args()
    binary = str(pathlib.Path(args.binary).resolve())
    server_bin = str(pathlib.Path(args.redis_server).resolve())
    output = pathlib.Path(args.artifacts).resolve()
    output.mkdir(parents=True, exist_ok=True)
    versions = {"server": command(server_bin, "--version"), "openssl": command(args.openssl, "version"),
                "redis_source_ref": os.environ.get("REDIS_SOURCE_REF", "unavailable (set REDIS_SOURCE_REF)")}
    print(versions, flush=True)
    (output / "fixture-versions.json").write_text(json.dumps(versions, indent=2))
    with tempfile.TemporaryDirectory(prefix="rbench-tls-") as temp, contextlib.ExitStack() as stack:
        root = pathlib.Path(temp)
        ca, key, cert = root / "ca.pem", root / "server.key", root / "server.pem"
        command(args.openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                "-addext", "basicConstraints=critical,CA:TRUE", "-subj", "/CN=benchmark-test-ca", "-keyout", str(root / "ca.key"), "-out", str(ca))
        command(args.openssl, "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
                "-keyout", str(key), "-out", str(root / "server.csr"))
        ext = root / "server.ext"
        ext.write_text("subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n")
        command(args.openssl, "x509", "-req", "-in", str(root / "server.csr"), "-CA", str(ca),
                "-CAkey", str(root / "ca.key"), "-CAcreateserial", "-days", "1", "-extfile", str(ext), "-out", str(cert))
        command(args.openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                "-addext", "basicConstraints=critical,CA:TRUE", "-subj", "/CN=wrong-ca", "-keyout", str(root / "wrong.key"), "-out", str(root / "wrong.pem"))
        wrong_cert = root / "wrong-name.pem"
        ext.write_text("subjectAltName=DNS:wrong.invalid\nextendedKeyUsage=serverAuth\n")
        command(args.openssl, "x509", "-req", "-in", str(root / "server.csr"), "-CA", str(ca),
                "-CAkey", str(root / "ca.key"), "-CAcreateserial", "-days", "1", "-extfile", str(ext), "-out", str(wrong_cert))
        servers = []

        def start(name, group="X25519", cluster=False, mtls=False, server_cert=cert):
            plain, tls, bus = free_port(), free_port(), free_port()
            folder = root / name
            folder.mkdir()
            config = folder / "redis.conf"
            config.write_text(f'''bind 127.0.0.1
protected-mode no
port {plain}
tls-port {tls}
save ""
appendonly no
dir {folder}
tls-cert-file {server_cert}
tls-key-file {key}
tls-ca-cert-file {ca}
tls-auth-clients {"yes" if mtls else "no"}
tls-protocols "TLSv1.3"
tls-ciphersuites TLS_AES_128_GCM_SHA256
tls-groups {group}
''' + (f'''cluster-enabled yes
cluster-config-file nodes.conf
cluster-node-timeout 500
cluster-port {bus}
cluster-announce-ip 127.0.0.1
cluster-announce-port {plain}
cluster-announce-tls-port {tls}
cluster-announce-bus-port {bus}
tls-cluster yes
''' if cluster else ""))
            log = stack.enter_context(open(output / f"{name}-server.log", "w"))
            proc = subprocess.Popen([server_bin, str(config)], stdout=log, stderr=subprocess.STDOUT)

            def stop():
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()

            stack.callback(stop)
            for _ in range(100):
                if proc.poll() is not None:
                    raise AssertionError(f"server startup failed: {output / (name + '-server.log')}")
                try:
                    if redis(plain, "PING") == "PONG":
                        break
                except (OSError, RuntimeError):
                    time.sleep(.05)
            else:
                raise AssertionError("server startup timeout")
            assert redis(plain, "CONFIG", "GET", "tls-groups") == ["tls-groups", group]
            servers.append((plain, tls, bus))
            return plain, tls, bus

        def bench(name, port, *flags, ok=True, tls=True, ca_path=ca, interrupt_nodes=None):
            path = output / f"{name}.json"
            path.unlink(missing_ok=True)
            argv = [binary, "-h", "127.0.0.1", "-p", str(port), "-t", "1", "-c", "1",
                    "--test-time", "4" if interrupt_nodes else "1", "--rate-limiting", "50", "--ratio", "1:1",
                    "--key-maximum", "10", "--json-out-file", str(path), "--hide-histogram"]
            if tls:
                argv += ["--tls", "--cacert", str(ca_path)]
            argv += list(flags)
            if interrupt_nodes is None:
                result = subprocess.run(argv, capture_output=True, text=True, timeout=40)
            else:
                proc = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                try:
                    for _ in range(100):
                        clients = "\n".join(redis(n[0], "CLIENT", "LIST") for n in interrupt_nodes)
                        if "cmd=get " in clients or "cmd=set " in clients:
                            break
                        time.sleep(.02)
                    else:
                        raise AssertionError("no active cluster workload to interrupt")
                    for node in interrupt_nodes:
                        redis(node[0], "CLIENT", "KILL", "TYPE", "normal", "SKIPME", "yes")
                    stdout, stderr = proc.communicate(timeout=40)
                    result = subprocess.CompletedProcess(argv, proc.returncode, stdout, stderr)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
            (output / f"{name}.log").write_text(result.stdout + result.stderr)
            assert (result.returncode == 0) == ok, (name, result.returncode, result.stderr)
            report = json.loads(path.read_text()) if path.exists() else None
            if ok:
                assert report["total_ops"] > 0, name
                if interrupt_nodes is None:
                    assert report["total_errors"] == 0, (name, report)
            print(f"PASS {name}", flush=True)
            return report

        strict = ["--tls-protocols", "TLSv1.3", "--tls-ciphersuites", "TLS_AES_128_GCM_SHA256"]
        plain, classic, _ = start("classical")
        r = bench("plaintext", plain, tls=False)
        assert r["transport"]["handshakes"]["started"] == 0
        bench("ordinary-tls", classic)
        bench("insecure-tls", classic, "--tls", "--tls-skip-verify", tls=False)
        r = bench("ring-classical", classic, *strict, "--tls-groups", "X25519")
        settings = r["transport"]["negotiated"][0]["settings"]
        assert settings["group"] == "X25519"
        assert settings["protocol"] == "TLSv1_3"
        assert settings["cipher_suite"] == "TLS_AES_128_GCM_SHA256"
        assert settings["certificate"]["public_key_algorithm_oid"] == "1.2.840.113549.1.1.1"
        assert r["transport"]["handshakes"]["full"] == 1
        bench("resp3-auth", classic, "--resp", "3", "--user", "fixture", "--password", "s@fe:/?#%", ok=False)
        redis(plain, "ACL", "SETUSER", "fixture", "on", ">s@fe:/?#%", "~*", "+@all")
        bench("resp3-auth-success", classic, "--resp", "3", "--user", "fixture", "--password", "s@fe:/?#%")
        for policy in ["enabled", "disabled"]:
            r = bench("reconnect-" + policy, classic, *strict, "--tls-groups", "X25519",
                      "--tls-session-reuse", policy, "--reconnect-interval", "10")
            hs = r["transport"]["handshakes"]
            assert hs["started"] >= 3
            assert hs["full"] + hs["resumed"] == hs["latency_us"]["observations"]
            assert (hs["resumed"] > 0) == (policy == "enabled"), hs
            assert sum(b["started"] for b in r["transport"]["seconds_by_handshake_completion"].values()) == hs["started"]
            assert hs["repeat_handshake_latency_us"]["observations"] == hs["started"] - 1
            assert sum(b["repeat_handshake_latency_us"]["observations"] for b in r["transport"]["seconds_by_handshake_completion"].values()) == hs["started"] - 1
            assert r["transport"]["worker_reconnects"]["succeeded"] == hs["started"] - 1
        r = bench("wrong-ca", classic, ok=False, ca_path=root / "wrong.pem")
        assert r["transport"]["handshakes"]["failed"] == 1
        _, wrong_name_port, _ = start("wrong-name", server_cert=wrong_cert)
        r = bench("wrong-name", wrong_name_port, ok=False)
        assert r["transport"]["handshakes"]["failed"] == 1
        bench("invalid-group", classic, "--tls-groups", "X25519:garbage", ok=False)
        bench("invalid-protocol", classic, "--tls-protocols", "TLSv1", ok=False)
        bench("invalid-suite", classic, *strict[:-1], "garbage", ok=False)
        bench("unsupported-provider-group", classic, "--tls-groups", "X25519MLKEM768", ok=False)
        _, mutual, _ = start("mtls", mtls=True)
        bench("mtls", mutual, "--cert", str(cert), "--key", str(key))
        bench("missing-client-cert", mutual, ok=False)
        if args.aws_lc:
            _, hybrid, _ = start("hybrid", "X25519MLKEM768")
            for name, port, group in [("aws-classical", classic, "X25519"), ("aws-hybrid", hybrid, "X25519MLKEM768")]:
                r = bench(name, port, *strict, "--tls-provider", "aws-lc-rs", "--tls-groups", group)
                assert r["transport"]["negotiated"][0]["settings"]["group"] == group
            for name, port, group in [("hybrid-to-classical", classic, "X25519MLKEM768"), ("classical-to-hybrid", hybrid, "X25519")]:
                r = bench(name, port, *strict, "--tls-provider", "aws-lc-rs", "--tls-groups", group, ok=False)
                assert r["transport"]["handshakes"]["failed"] == 1
                assert r["transport"]["handshakes"]["latency_us"]["observations"] == 0

        nodes = [start(f"cluster-{i}", cluster=True) for i in range(3)]
        for i, (plain, _, bus) in enumerate(nodes):
            redis(plain, "CLUSTER", "ADDSLOTSRANGE", i * 16384 // 3, (i + 1) * 16384 // 3 - 1)
            if i:
                redis(nodes[0][0], "CLUSTER", "MEET", "127.0.0.1", plain, bus)
        for _ in range(200):
            if all("cluster_state:ok" in redis(n[0], "CLUSTER", "INFO") for n in nodes):
                break
            time.sleep(.05)
        else:
            raise AssertionError("cluster formation timeout")
        for group, provider in [("X25519", "ring")] + ([("X25519MLKEM768", "aws-lc-rs")] if args.aws_lc else []):
            for plain, _, _ in nodes:
                redis(plain, "CONFIG", "SET", "tls-groups", group)
            r = bench("cluster-" + group, nodes[0][1], "--cluster-mode", *strict,
                      "--tls-groups", group, "--tls-provider", provider)
            observed = r["transport"]["negotiated"]
            assert len({n["settings"]["endpoint"] for n in observed}) >= 3, observed
            assert all(n["settings"]["group"] == group for n in observed)
            assert r["transport"]["handshakes"]["failed"] == 0
        for plain, _, _ in nodes:
            redis(plain, "CONFIG", "SET", "tls-groups", "X25519")
        r = bench("cluster-recovery", nodes[0][1], "--cluster-mode", *strict, "--tls-groups", "X25519",
                  interrupt_nodes=nodes)
        hs = r["transport"]["handshakes"]
        assert hs["started"] > 4, hs  # seed + three discovered connections, then recovery
        assert hs["latency_us"]["observations"] == hs["full"] + hs["resumed"]
        assert r["transport"]["automatic_cluster_reconnects"] is None
        # Keep the seed compatible; only discovered nodes reject the offer.
        for i, (plain, _, _) in enumerate(nodes):
            redis(plain, "CONFIG", "SET", "tls-groups", "X25519" if i == 0 else "secp256r1")
        r = bench("cluster-discovery-mismatch", nodes[0][1], "--cluster-mode", *strict, "--tls-groups", "X25519", ok=False)
        assert r["transport"]["handshakes"]["failed"] > 0
        assert r["transport"]["handshakes"]["full"] > 0
        assert all(n["settings"]["group"] == "X25519" for n in r["transport"]["negotiated"])
        # All discovery endpoints are subject to the same group restriction.
        for plain, _, _ in nodes:
            redis(plain, "CONFIG", "SET", "tls-groups", "secp256r1")
        r = bench("cluster-mismatch", nodes[0][1], "--cluster-mode", *strict, "--tls-groups", "X25519", ok=False)
        assert r["transport"]["handshakes"]["failed"] > 0
        print(f"All real Redis acceptance checks passed. Reports: {output}")


if __name__ == "__main__":
    main()
