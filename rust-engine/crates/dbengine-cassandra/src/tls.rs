//! TLS for the CQL connection: rustls on the `ring` provider, nothing else (no OpenSSL, no
//! aws-lc). Which certificates are trusted comes from the URI (`ca_cert`, else the system's);
//! how far they are checked from `tls_verify`:
//!
//! * `full`: the chain and the node's name. The client library connects by **IP address** and
//!   checks the certificate for that address, so the certificate needs an IP SAN: with only DNS
//!   names, use `ca`.
//! * `ca`: the chain, any name.
//! * `none`: no check of the certificate. The handshake signature is still verified.

use crate::config::{Tls, Verify};
use engine_driver_kit::BackendError;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::crypto::{self, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::sync::Arc;

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.tls_config", message)
}

#[derive(Debug)]
struct Verifier {
    /// `None`: nothing is checked.
    roots: Option<Arc<RootCertStore>>,
    check_name: bool,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(roots) = &self.roots else {
            return Ok(ServerCertVerified::assertion());
        };
        let certificate = ParsedCertificate::try_from(end_entity)?;
        verify_server_cert_signed_by_trust_anchor(
            &certificate,
            roots,
            intermediates,
            now,
            self.provider.signature_verification_algorithms.all,
        )?;
        if self.check_name {
            verify_server_name(&certificate, server_name)?;
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn roots(tls: &Tls) -> Result<RootCertStore, BackendError> {
    let mut store = RootCertStore::empty();
    match &tls.ca_cert {
        Some(path) => {
            let certificates = CertificateDer::pem_file_iter(path)
                .map_err(|error| bad(format!("cannot read ca_cert `{}`: {error}", path.display())))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| bad(format!("`{}` is not a PEM file of certificates: {error}", path.display())))?;
            if certificates.is_empty() {
                return Err(bad(format!("`{}` holds no certificate", path.display())));
            }
            let (added, _) = store.add_parsable_certificates(certificates);
            if added == 0 {
                return Err(bad(format!("`{}` holds no usable certificate", path.display())));
            }
        }
        None => {
            let loaded = rustls_native_certs::load_native_certs();
            store.add_parsable_certificates(loaded.certs);
            if store.is_empty() {
                return Err(bad("no system certificates were found: give ca_cert"));
            }
        }
    }
    Ok(store)
}

/// The client configuration for `tls`.
pub(crate) fn client_config(tls: &Tls) -> Result<Arc<ClientConfig>, BackendError> {
    let provider = Arc::new(crypto::ring::default_provider());
    let roots = match tls.verify {
        Verify::None => None,
        Verify::Ca | Verify::Full => Some(Arc::new(roots(tls)?)),
    };
    let verifier = Verifier {
        roots,
        check_name: tls.verify == Verify::Full,
        provider: Arc::clone(&provider),
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| bad(error.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_missing_or_empty_ca_file_is_refused_by_name() {
        let tls = |path: &str| Tls {
            ca_cert: Some(PathBuf::from(path)),
            verify: Verify::Ca,
        };
        let Err(error) = client_config(&tls("/nonexistent/ca.pem")) else { panic!("accepted") };
        assert_eq!(error.code.as_deref(), Some("connect.tls_config"));
        assert!(error.message.contains("/nonexistent/ca.pem"), "{}", error.message);
        let directory = std::env::temp_dir().join(format!("tablex-cassandra-tls-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let empty = directory.join("empty.pem");
        std::fs::write(&empty, "no certificate in here\n").unwrap();
        let Err(error) = client_config(&tls(empty.to_str().unwrap())) else { panic!("accepted") };
        assert!(error.message.contains("no certificate"), "{}", error.message);
        std::fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn no_verification_needs_no_certificates() {
        let tls = Tls {
            ca_cert: None,
            verify: Verify::None,
        };
        assert!(client_config(&tls).is_ok());
    }
}
