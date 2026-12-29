//! The encryption of a peer connection (design §1.4): TLS 1.3 with the hybrid
//! `X25519MLKEM768` key exchange and AES-256-GCM, and nothing else to negotiate. A session
//! stays secret as long as either X25519 or ML-KEM-768 holds, so a recording of it does not
//! open to a quantum computer later.
//!
//! It authenticates nobody, by design: a node has no identity, so there is nothing to prove
//! (design §1.2). TLS has the acceptor sign the handshake, which it does with a key
//! made for that one connection and sent as a raw public key (RFC 7250), without a certificate.
//! The dialer checks the signature, and takes any key. So an eavesdropper learns nothing of the
//! messages, and someone who sits between two nodes and ends the connection of each reads and
//! changes everything. The operators of two nodes can tell by comparing the [`SessionValue`] that
//! each end shows.
//!
//! Every connection makes its keys anew: there is no resumption, no ticket and no early data.

use core::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use ::aws_lc_rs::encoding::AsDer;
use ::aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384;
use rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768;
use rustls::crypto::aws_lc_rs::sign::any_eddsa_type;
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::{AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage};
use rustls::sign::CertifiedKey;
use rustls::version::TLS13;
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

/// A peer's connection once its keys are exchanged. It buffers what is written to it, so a
/// writer flushes it after each message ([`crate::framing::write_frame`]).
pub type EncryptedStream = TlsStream<TcpStream>;

/// The label the session value is exported under (RFC 8446, section 7.5).
const SESSION_VALUE_LABEL: &[u8] = b"EXPORTER-starknet-l1-session-value";

/// A number that the two ends of a session share and no other session has. If someone in the
/// middle ended the connection of each side, the two sides show different ones. It opens nothing
/// of the session, so it may be logged. Sixteen bytes are few enough to compare by hand, and too
/// many for someone in the middle to make two sessions agree within a key exchange's timeout.
/// Prints as 32 lowercase hex digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionValue([u8; 16]);

impl SessionValue {
    /// The session value of `stream`.
    pub(crate) fn of(stream: &EncryptedStream) -> io::Result<Self> {
        let session_bytes = [0; 16];
        match stream {
            TlsStream::Client(dialed) => {
                let (_, connection) = dialed.get_ref();
                connection.export_keying_material(session_bytes, SESSION_VALUE_LABEL, None)
            }
            TlsStream::Server(accepted) => {
                let (_, connection) = accepted.get_ref();
                connection.export_keying_material(session_bytes, SESSION_VALUE_LABEL, None)
            }
        }
        .map(Self)
        .map_err(io::Error::other)
    }
}

impl fmt::Display for SessionValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:032x}", u128::from_be_bytes(self.0))
    }
}

/// Exchanges keys on a connection this node dialed to `addr`. The caller bounds the time.
pub async fn encrypt_dialed(stream: TcpStream, addr: SocketAddr) -> io::Result<EncryptedStream> {
    let config = client_config().map_err(io::Error::other)?;
    // TLS asks for a name, and an address is not sent.
    let name = ServerName::from(addr.ip());
    let stream = TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await?;
    Ok(stream.into())
}

/// Exchanges keys on a connection this node accepted. The caller bounds the time. TLS bounds
/// the memory: it refuses a handshake message over 64 KiB, and buffers one as it arrives.
pub(crate) async fn encrypt_accepted(stream: TcpStream) -> io::Result<EncryptedStream> {
    let config = server_config().map_err(io::Error::other)?;
    let stream = TlsAcceptor::from(Arc::new(config)).accept(stream).await?;
    Ok(stream.into())
}

/// The one key exchange and the one cipher suite of the protocol. Both ends run this code, so
/// there is nothing to negotiate, and no weaker choice to be talked down to.
fn crypto_provider() -> CryptoProvider {
    CryptoProvider {
        cipher_suites: vec![TLS13_AES_256_GCM_SHA384],
        kx_groups: vec![X25519MLKEM768],
        ..aws_lc_rs::default_provider()
    }
}

fn client_config() -> Result<ClientConfig, rustls::Error> {
    client_config_with(crypto_provider())
}

fn client_config_with(provider: CryptoProvider) -> Result<ClientConfig, rustls::Error> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyKeyVerifier))
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    Ok(config)
}

fn server_config() -> Result<ServerConfig, rustls::Error> {
    server_config_with(crypto_provider())
}

fn server_config_with(provider: CryptoProvider) -> Result<ServerConfig, rustls::Error> {
    let key = Arc::new(generate_connection_key()?);
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(key)));
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    Ok(config)
}

/// A new Ed25519 key, for one connection. It says nothing about the node, so two connections
/// to one node do not show the same key.
fn generate_connection_key() -> Result<CertifiedKey, rustls::Error> {
    let key_failure = |_| rustls::Error::General("no key for the connection".into());
    let key_pair = Ed25519KeyPair::generate().map_err(key_failure)?;
    let public_key = key_pair.public_key().as_der().map_err(key_failure)?;
    // Wiped when dropped.
    let private_key = key_pair.to_pkcs8v1().map_err(key_failure)?;
    let signing_key = any_eddsa_type(&PrivatePkcs8KeyDer::from(private_key.as_ref()))?;
    // `rustls` carries a raw public key where a certificate would be.
    let raw_public_key = CertificateDer::from(public_key.as_ref().to_vec());
    Ok(CertifiedKey::new(vec![raw_public_key], signing_key))
}

/// Takes any raw public key that signed the handshake: a node has no identity to check
/// (design §1.2).
#[derive(Debug)]
struct AnyKeyVerifier;

impl ServerCertVerifier for AnyKeyVerifier {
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
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not offered".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

#[cfg(test)]
#[path = "encrypted_stream_test.rs"]
mod encrypted_stream_test;
