//! Per-run TLS configuration. No process-global rustls provider is installed.
use crate::cli::Args;
use anyhow::{bail, Context, Result};
use rustls::{ClientConfig, RootCertStore};
use std::{io::BufReader, sync::Arc};

pub fn config(args: &Args) -> Result<Option<Arc<ClientConfig>>> {
    if !args.tls {
        return Ok(None);
    }
    let mut provider = match args.tls_provider.as_str() {
        "ring" => rustls::crypto::ring::default_provider(),
        #[cfg(feature = "aws-lc-rs")]
        "aws-lc-rs" => rustls::crypto::aws_lc_rs::default_provider(),
        other => bail!("TLS provider {other} unavailable; aws-lc-rs requires --features aws-lc-rs"),
    };
    if let Some(groups) = &args.tls_groups {
        provider.kx_groups = groups
            .split(':')
            .map(|name| {
                provider
                    .kx_groups
                    .iter()
                    .copied()
                    .find(|g| format!("{:?}", g.name()) == name)
                    .with_context(|| {
                        format!(
                            "invalid or unsupported --tls-groups name '{name}' for {}",
                            args.tls_provider
                        )
                    })
            })
            .collect::<Result<Vec<_>>>()?;
    }
    let versions = if let Some(protocols) = &args.tls_protocols {
        protocols
            .split(',')
            .map(|p| match p.to_ascii_lowercase().as_str() {
                "tlsv1.2" => Ok(&rustls::version::TLS12),
                "tlsv1.3" => Ok(&rustls::version::TLS13),
                _ => bail!("invalid or unsupported --tls-protocols entry '{p}'"),
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        rustls::DEFAULT_VERSIONS.to_vec()
    };
    if let Some(suites) = &args.tls_ciphersuites {
        anyhow::ensure!(
            versions.len() == 1 && versions[0] == &rustls::version::TLS13,
            "--tls-ciphersuites requires --tls-protocols TLSv1.3"
        );
        provider.cipher_suites = suites
            .split(':')
            .map(|name| {
                provider
                    .cipher_suites
                    .iter()
                    .copied()
                    .find(|s| {
                        (format!("{:?}", s.suite()) == name
                            || format!("{:?}", s.suite()).replace("TLS13_", "TLS_") == name)
                            && s.tls13().is_some()
                    })
                    .with_context(|| {
                        format!("invalid or unsupported --tls-ciphersuites name '{name}'")
                    })
            })
            .collect::<Result<Vec<_>>>()?;
    }
    let provider = Arc::new(provider);
    let mut roots = RootCertStore::empty();
    if let Some(path) = &args.cacert {
        for cert in certs(path)? {
            roots.add(cert).context("invalid CA certificate")?;
        }
    } else if !args.tls_skip_verify {
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            roots.add(cert)?;
        }
        anyhow::ensure!(
            !roots.is_empty(),
            "no native trust roots available; supply --cacert: {:?}",
            native.errors
        );
    }
    let builder =
        ClientConfig::builder_with_provider(provider.clone()).with_protocol_versions(&versions)?;
    let builder = if args.tls_skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SkipVerification(provider)))
    } else {
        builder.with_root_certificates(roots)
    };
    let mut config = if let (Some(cert), Some(key)) = (&args.cert, &args.key) {
        let mut reader = BufReader::new(std::fs::File::open(key).context("opening client key")?);
        let key = rustls_pemfile::private_key(&mut reader)?.context("no private key in --key")?;
        builder.with_client_auth_cert(certs(cert)?, key)?
    } else {
        builder.with_no_client_auth()
    };
    if args.tls_session_reuse == "disabled" {
        config.resumption = rustls::client::Resumption::disabled();
    }
    Ok(Some(Arc::new(config)))
}

fn certs(path: &str) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let mut reader = BufReader::new(
        std::fs::File::open(path).with_context(|| format!("opening certificate {path}"))?,
    );
    let certs = rustls_pemfile::certs(&mut reader).collect::<std::io::Result<Vec<_>>>()?;
    anyhow::ensure!(!certs.is_empty(), "no PEM certificates in {path}");
    Ok(certs)
}

// Even in insecure mode verify handshake signatures with the selected provider.
#[derive(Debug)]
struct SkipVerification(Arc<rustls::crypto::CryptoProvider>);
impl rustls::client::danger::ServerCertVerifier for SkipVerification {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
