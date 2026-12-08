fn main() {
    println!("cargo:rerun-if-changed=Cargo.lock");
    let rustc =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg("--version")
            .output()
            .expect("rustc version");
    println!(
        "cargo:rustc-env=BENCH_RUSTC={}",
        String::from_utf8_lossy(&rustc.stdout).trim()
    );
    let lock = std::fs::read_to_string("Cargo.lock").expect("Cargo.lock");
    let versions: Vec<_> = lock
        .split("[[package]]")
        .filter_map(|p| {
            let mut lines = p.lines().filter(|l| !l.is_empty());
            let name = lines
                .next()?
                .strip_prefix("name = \"")?
                .trim_end_matches('"');
            let version = lines
                .next()?
                .strip_prefix("version = \"")?
                .trim_end_matches('"');
            [
                "redis",
                "rustls",
                "tokio-rustls",
                "ring",
                "aws-lc-rs",
                "aws-lc-sys",
            ]
            .contains(&name)
            .then(|| format!("{name}={version}"))
        })
        .collect();
    println!("cargo:rustc-env=BENCH_DEPS={}", versions.join(","));
}
