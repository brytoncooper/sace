use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Debug)]
struct PinnedCertificate {
    sha256: [u8; 32],
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _chain: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let presented: [u8; 32] = Sha256::digest(leaf.as_ref()).into();
        if crate::auth::ct_eq(&self.sha256, &presented) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(message, cert, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

pub(crate) fn client_config(sha256: [u8; 32]) -> Result<Arc<rustls::ClientConfig>, Error> {
    let provider = rustls::crypto::ring::default_provider();
    let verifier = PinnedCertificate {
        sha256,
        algorithms: provider.signature_verification_algorithms,
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::{PinnedCertificate, ServerCertVerifier};
    use rustls::pki_types::{ServerName, UnixTime};
    use sha2::{Digest, Sha256};

    #[test]
    fn checks_the_exact_leaf() -> Result<(), Box<dyn std::error::Error>> {
        let first = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        let second = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        let pin = PinnedCertificate {
            sha256: Sha256::digest(first.cert.der().as_ref()).into(),
            algorithms: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        };
        let name = ServerName::try_from("localhost")?;
        assert!(
            pin.verify_server_cert(first.cert.der(), &[], &name, &[], UnixTime::now())
                .is_ok()
        );
        assert!(
            pin.verify_server_cert(second.cert.der(), &[], &name, &[], UnixTime::now())
                .is_err()
        );
        Ok(())
    }
}
