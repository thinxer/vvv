//! Ephemeral self-signed P-256 TLS acceptor for RDP listeners.
use anyhow::Result;
use std::sync::Arc;
use tokio_rustls::{TlsAcceptor, rustls};

struct EphemeralP256Key {
    signing: p256::ecdsa::SigningKey,
    public_sec1: Box<[u8]>,
}

impl EphemeralP256Key {
    fn generate() -> Self {
        let signing = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
        let public_sec1 = signing
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .into();
        Self {
            signing,
            public_sec1,
        }
    }
}

impl rcgen::PublicKeyData for EphemeralP256Key {
    fn der_bytes(&self) -> &[u8] {
        &self.public_sec1
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for EphemeralP256Key {
    fn sign(&self, msg: &[u8]) -> std::result::Result<Vec<u8>, rcgen::Error> {
        use p256::ecdsa::signature::Signer as _;
        let sig: p256::ecdsa::DerSignature = self.signing.sign(msg);
        Ok(sig.as_bytes().to_vec())
    }
}

pub(crate) fn generate_self_signed_tls(
) -> Result<(rustls::pki_types::CertificateDer<'static>, TlsAcceptor)> {
    use p256::pkcs8::EncodePrivateKey as _;
    use rand_core::RngCore as _;

    let signing_key = EphemeralP256Key::generate();
    let pkcs8 = signing_key.signing.to_pkcs8_der()?;
    let mut serial = [0u8; 16];
    rand_core::OsRng.fill_bytes(&mut serial);
    serial[0] &= 0x7f;
    if serial[0] == 0 {
        serial[0] = 1;
    }
    let mut params = rcgen::CertificateParams::new(vec!["vvv-streamer".into()])?;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    let cert = params.self_signed(&signing_key)?;
    let cert_der = cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8.as_bytes().to_vec());
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls_rustcrypto::provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert_der.clone()], key.into())?;
    Ok((cert_der, TlsAcceptor::from(Arc::new(tls))))
}

pub(crate) fn build_tls_acceptor() -> Result<TlsAcceptor> {
    generate_self_signed_tls().map(|(_, acceptor)| acceptor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn self_signed_tls_acceptor_uses_rustcrypto() {
        let (cert, acceptor) = generate_self_signed_tls().expect("build self-signed TLS acceptor");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).expect("add self-signed cert");
        let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls_rustcrypto::provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_name = rustls::pki_types::ServerName::try_from("vvv-streamer").unwrap();
        let (server_res, client_res) = tokio::join!(
            async {
                let mut tls = acceptor.accept(server_io).await?;
                tls.write_all(b"ok").await?;
                tls.shutdown().await?;
                anyhow::Ok(())
            },
            async {
                let mut tls = connector.connect(server_name, client_io).await?;
                let mut buf = [0u8; 2];
                tls.read_exact(&mut buf).await?;
                assert_eq!(&buf, b"ok");
                anyhow::Ok(())
            }
        );
        server_res.unwrap();
        client_res.unwrap();
    }
}
