use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use rcgen::generate_simple_self_signed;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use sha2::{Digest, Sha256};

use crate::storage::write_atomic;

/// SHA-256 of a machine's certificate. Pairing pins it to the machine's peer id.
pub type Fingerprint = [u8; 32];

const CERT_FILE: &str = "identity-cert.der";
const KEY_FILE: &str = "identity-key.der";

/// This machine's long-lived certificate and private key.
pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let certified = generate_simple_self_signed(vec!["localhost".to_string()])?;
        Ok(Self {
            cert: certified.cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()),
        })
    }

    /// Loads the identity stored in `dir`, creating it on first run.
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        let (cert_path, key_path) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            return Ok(Self {
                cert: CertificateDer::from(cert),
                key: PrivatePkcs8KeyDer::from(key),
            });
        }
        let identity = Self::generate()?;
        write_atomic(&cert_path, identity.cert.as_ref())
            .and_then(|_| write_atomic(&key_path, identity.key.secret_pkcs8_der()))
            .with_context(|| format!("Could not store the device identity in {}", dir.display()))?;
        Ok(identity)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Sha256::digest(self.cert.as_ref()).into()
    }

    fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }
}

/// Fingerprint of the certificate the other side of `conn` proved it owns.
pub fn peer_fingerprint(conn: &quinn::Connection) -> Result<Fingerprint> {
    let certs = conn
        .peer_identity()
        .and_then(|id| id.downcast::<Vec<CertificateDer<'static>>>().ok())
        .ok_or_else(|| anyhow!("Peer presented no certificate"))?;
    let cert = certs.first().ok_or_else(|| anyhow!("Peer presented no certificate"))?;
    Ok(Sha256::digest(cert.as_ref()).into())
}

fn transport_config() -> Result<Arc<quinn::TransportConfig>> {
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(std::time::Duration::from_secs(15).try_into()?));
    transport.keep_alive_interval(Some(std::time::Duration::from_secs(3)));
    transport.datagram_receive_buffer_size(Some(65536));
    transport.datagram_send_buffer_size(65536);
    Ok(Arc::new(transport))
}

pub fn make_server_config(identity: &Identity) -> Result<quinn::ServerConfig> {
    let mut tls_config = rustls::ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(ProvesKeyOwnership))
        .with_single_cert(vec![identity.cert.clone()], identity.key())?;
    tls_config.alpn_protocols = vec![b"noborder/1".to_vec()];

    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls_config)?,
    ));
    server_config.transport_config(transport_config()?);
    Ok(server_config)
}

pub fn make_client_config(identity: &Identity) -> Result<quinn::ClientConfig> {
    let mut tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ProvesKeyOwnership))
        .with_client_auth_cert(vec![identity.cert.clone()], identity.key())?;
    tls_config.alpn_protocols = vec![b"noborder/1".to_vec()];

    let mut client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)?,
    ));
    client_config.transport_config(transport_config()?);
    Ok(client_config)
}

/// Accepts any self-signed certificate, but checks the handshake signature, so
/// each side proves it holds the key for the certificate it shows. Whether that
/// certificate is *trusted* is decided afterwards by the pairing handshake,
/// which compares its fingerprint with the one pinned for the peer id.
#[derive(Debug)]
struct ProvesKeyOwnership;

fn verify_tls12(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    rustls::crypto::verify_tls12_signature(
        message,
        cert,
        dss,
        &default_provider().signature_verification_algorithms,
    )
}

fn verify_tls13(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    rustls::crypto::verify_tls13_signature(
        message,
        cert,
        dss,
        &default_provider().signature_verification_algorithms,
    )
}

fn verify_schemes() -> Vec<SignatureScheme> {
    default_provider()
        .signature_verification_algorithms
        .supported_schemes()
}

impl ServerCertVerifier for ProvesKeyOwnership {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        verify_schemes()
    }
}

impl ClientCertVerifier for ProvesKeyOwnership {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    /// Older versions have no certificate. Letting them through TLS lets the
    /// handshake tell them to update; it still refuses them.
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        verify_schemes()
    }
}
