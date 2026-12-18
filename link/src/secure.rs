//! Encryption, and how two computers get to trust each other.
//!
//! A device makes its own certificate on first start. While pairing, both sides prove that they know
//! the one-time code and that they see the same certificate, so nobody in between can pass
//! themselves off as either. From then on the app only talks to that exact certificate.

use anyhow::{Context, Result, ensure};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme, version::TLS13};
use std::path::Path;
use std::sync::Arc;

/// The fingerprint of a device's certificate.
pub type Print = [u8; 32];

fn provider() -> Arc<CryptoProvider> {
    #[expect(deprecated, reason = "ring is the provider the rest of TwinHold uses too")]
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    provider().secure_random.fill(&mut b).expect("the system has random numbers");
    b
}

/// This device's certificate, made on first use.
pub fn server(dir: &Path) -> Result<(Arc<ServerConfig>, Print)> {
    let path = dir.join("identity.json");
    let (cert, key): (String, String) = match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is damaged. Delete it, then pair your computers again", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = rcgen::KeyPair::generate()?;
            let cert = rcgen::CertificateParams::new(vec!["twinhold-link".into()])?.self_signed(&key)?;
            let hex = |b: &[u8]| data_encoding::HEXLOWER.encode(b);
            let made = (hex(cert.der()), hex(&key.serialize_der()));
            crate::files::write_private(&path, &serde_json::to_vec(&made)?)?;
            made
        }
        Err(e) => return Err(e).with_context(|| format!("Can't read {}", path.display())),
    };
    let cert = CertificateDer::from(data_encoding::HEXLOWER.decode(cert.as_bytes())?);
    let key = PrivatePkcs8KeyDer::from(data_encoding::HEXLOWER.decode(key.as_bytes())?);
    let print = *blake3::hash(&cert).as_bytes();
    let config = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())?;
    Ok((Arc::new(config), print))
}

/// Accepts only the certificate with this fingerprint. Without one, any certificate is taken, and
/// the caller has to check it with `proof`.
#[derive(Debug)]
struct Pinned(Option<Print>, Arc<CryptoProvider>);

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.0 {
            Some(p) if p != *blake3::hash(cert).as_bytes() => {
                Err(rustls::Error::General("it isn't the device that was paired. If its settings were reset, pair it again".into()))
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 isn't used".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.1.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}

pub fn client(print: Option<Print>) -> Result<rustls::ClientConnection> {
    let p = provider();
    let config = ClientConfig::builder_with_provider(p.clone())
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(print, p)))
        .with_no_client_auth();
    Ok(rustls::ClientConnection::new(Arc::new(config), ServerName::try_from("twinhold-link")?)?)
}

/// 80 random bits, too many to guess even for someone who recorded a whole pairing attempt.
pub fn new_code() -> String {
    let c = ALPHABET.encode(&random::<10>());
    [&c[..4], &c[4..8], &c[8..12], &c[12..]].join("-")
}

const ALPHABET: data_encoding::Encoding = data_encoding::BASE32_NOPAD;

/// A code as it was typed, without dashes, and with the digits people mix up put right.
pub fn read_code(typed: &str) -> Result<String> {
    let tidy = |c: char| match c.to_ascii_uppercase() {
        '0' => 'O',
        '1' => 'I',
        '8' => 'B',
        c => c,
    };
    let c: String = typed.chars().filter(|c| !c.is_whitespace() && *c != '-').map(tidy).collect();
    ensure!(c.len() == 16 && ALPHABET.decode(c.as_bytes()).is_ok(), "The code has 16 letters and digits, like ABCD-EFGH-2345-MNOP.");
    Ok(c)
}

/// What only someone who knows the code and sees the same certificate can work out.
pub fn proof(code: &str, who: &str, print: &Print, nonce: &[u8; 32]) -> blake3::Hash {
    let key = blake3::derive_key("TwinHold Link 2026-12 pairing code", code.as_bytes());
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(print).update(nonce).update(who.as_bytes());
    h.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_survive_being_typed() {
        let c = new_code();
        assert_eq!(c.len(), 19);
        let plain = c.replace('-', "");
        assert_eq!(read_code(&c).unwrap(), plain);
        assert_eq!(read_code(&format!(" {} ", c.to_lowercase().replace('O', "0"))).unwrap(), plain);
        assert!(read_code("ABCD").is_err());
        assert!(read_code("ABCD-EFGH-9999-MNOP").is_err());
    }

    #[test]
    fn proofs_depend_on_everything() {
        let p = |code, who, print, nonce| proof(code, who, &[print; 32], &[nonce; 32]);
        let a = p("A", "x", 1, 1);
        assert_eq!(a, p("A", "x", 1, 1));
        for b in [p("B", "x", 1, 1), p("A", "y", 1, 1), p("A", "x", 2, 1), p("A", "x", 1, 2)] {
            assert_ne!(a, b);
        }
    }
}
