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
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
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
    let provider = crate::http_client::default_crypto_provider();
    let verifier = PinnedCertificate {
        sha256,
        algorithms: provider.signature_verification_algorithms,
    };
    crate::http_client::tls_config_with_verifier(provider, Arc::new(verifier), true)
}

#[cfg(test)]
mod tests {
    use super::{PinnedCertificate, ServerCertVerifier};
    use rustls::pki_types::{ServerName, UnixTime};
    use sha2::{Digest, Sha256};

    fn ed25519_self_signed() -> Result<rcgen::Certificate, Box<dyn std::error::Error>> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
        let params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
        Ok(params.self_signed(&key)?)
    }

    #[test]
    fn checks_the_exact_leaf() -> Result<(), Box<dyn std::error::Error>> {
        let first = ed25519_self_signed()?;
        let second = ed25519_self_signed()?;
        let pin = PinnedCertificate {
            sha256: Sha256::digest(first.der().as_ref()).into(),
            algorithms: crate::http_client::default_crypto_provider()
                .signature_verification_algorithms,
        };
        let name = ServerName::try_from("localhost")?;
        assert!(
            pin.verify_server_cert(first.der(), &[], &name, &[], UnixTime::now())
                .is_ok()
        );
        assert!(
            pin.verify_server_cert(second.der(), &[], &name, &[], UnixTime::now())
                .is_err()
        );
        Ok(())
    }
}
