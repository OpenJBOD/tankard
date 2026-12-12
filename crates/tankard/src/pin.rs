//! SPKI pinning compatible with curl's `--pinnedpubkey sha256//<base64>`. Chain, hostname
//! and dates are ignored; handshake signatures are still verified, so the peer must hold the key.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustls::DigitallySignedStruct;
use rustls::SignatureScheme;
use rustls::StreamOwned;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use std::io::{Read, Write};
use std::sync::Arc;
use ureq::Error;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport,
    TransportAdapter,
};

const PREFIX: &str = "sha256//";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin([u8; 32]);

impl Pin {
    pub fn parse(s: &str) -> Result<Pin, String> {
        let b64 = s.strip_prefix(PREFIX).ok_or("must start with sha256//")?;
        let raw = STANDARD
            .decode(b64)
            .map_err(|e| format!("bad base64: {e}"))?;
        let hash: [u8; 32] = raw
            .try_into()
            .map_err(|r: Vec<u8>| format!("must decode to 32 bytes, got {}", r.len()))?;
        Ok(Pin(hash))
    }

    pub fn of_spki(spki: &[u8]) -> Pin {
        let d = ring::digest::digest(&ring::digest::SHA256, spki);
        let mut h = [0u8; 32];
        h.copy_from_slice(d.as_ref());
        Pin(h)
    }

    pub fn of_cert(cert_der: &[u8]) -> Result<Pin, String> {
        spki(cert_der).map(Pin::of_spki)
    }
}

impl std::fmt::Display for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{PREFIX}{}", STANDARD.encode(self.0))
    }
}

struct Tlv<'a> {
    tag: u8,
    body: &'a [u8],
    whole: &'a [u8],
    rest: &'a [u8],
}

/// The DER element at the start of `buf`.
fn tlv(buf: &[u8]) -> Result<Tlv<'_>, String> {
    let bad = || "malformed certificate DER".to_string();
    let (&tag, rest) = buf.split_first().ok_or_else(bad)?;
    let (&l0, rest) = rest.split_first().ok_or_else(bad)?;
    let (len, hdr) = if l0 < 0x80 {
        (usize::from(l0), 2)
    } else {
        let n = usize::from(l0 & 0x7f);
        if n == 0 || n > 4 || rest.len() < n {
            return Err(bad());
        }
        let len = rest[..n]
            .iter()
            .fold(0usize, |a, &b| (a << 8) | usize::from(b));
        (len, 2 + n)
    };
    if buf.len() < hdr || buf.len() - hdr < len {
        return Err(bad());
    }
    Ok(Tlv {
        tag,
        body: &buf[hdr..hdr + len],
        whole: &buf[..hdr + len],
        rest: &buf[hdr + len..],
    })
}

/// The DER SubjectPublicKeyInfo element of an X.509 certificate.
fn spki(cert: &[u8]) -> Result<&[u8], String> {
    let seq = |buf| match tlv(buf)? {
        t if t.tag == 0x30 => Ok(t),
        _ => Err("malformed certificate DER".to_string()),
    };
    let tbs = seq(seq(cert)?.body)?;
    let first = tlv(tbs.body)?;
    // An explicit version precedes the serial number.
    let mut rest = if first.tag == 0xa0 {
        tlv(first.rest)?.rest
    } else {
        first.rest
    };
    // Past the serial: signature, issuer, validity, subject, then the SPKI.
    for _ in 0..4 {
        rest = tlv(rest)?.rest;
    }
    Ok(seq(rest)?.whole)
}

#[derive(Debug)]
pub struct PinVerifier {
    pin: Pin,
    provider: Arc<CryptoProvider>,
}

impl PinVerifier {
    pub fn new(pin: Pin, provider: Arc<CryptoProvider>) -> PinVerifier {
        PinVerifier { pin, provider }
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = Pin::of_cert(end_entity).map_err(rustls::Error::General)?;
        if got != self.pin {
            return Err(rustls::Error::General(format!(
                "pin mismatch: the board presented {got}; update tls.pin_sha256 if the board's key changed on purpose"
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// TLS over the chained TCP transport, trusting only the pinned key.
#[derive(Debug)]
pub struct PinConnector {
    config: Arc<rustls::ClientConfig>,
}

impl PinConnector {
    // drop this allow once aws-lc darwin link passes or rustls 0.24 lands.
    #[allow(deprecated)]
    pub fn new(pin: Pin) -> PinConnector {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier::new(pin, provider)))
            .with_no_client_auth();
        PinConnector {
            config: Arc::new(config),
        }
    }
}

impl<In: Transport> Connector<In> for PinConnector {
    type Out = Either<In, PinTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, Error> {
        let Some(transport) = chained else {
            return Err(Error::Tls("pinned TLS needs a TCP transport"));
        };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(Either::A(transport)));
        }
        let host = details.uri.host().unwrap_or_default();
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let name = ServerName::try_from(host)
            .map_err(|_| Error::Tls("tank.url host is not a valid server name"))?
            .to_owned();
        let mut conn = rustls::ClientConnection::new(self.config.clone(), name)?;
        let mut sock = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        sock.set_timeout(details.timeout);
        conn.complete_io(&mut sock)?;
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        let stream = StreamOwned { conn, sock };
        Ok(Some(Either::B(PinTransport { buffers, stream })))
    }
}

pub struct PinTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<rustls::ClientConnection, TransportAdapter>,
}

impl std::fmt::Debug for PinTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PinTransport")
    }
}

impl Transport for PinTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.stream.get_mut().set_timeout(timeout);
        self.stream.write_all(&self.buffers.output()[..amount])?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.stream.get_mut().set_timeout(timeout);
        let n = self.stream.read(self.buffers.input_append_buf())?;
        self.buffers.input_appended(n);
        Ok(n > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A public test certificate; the pin is the openssl pipeline's output:
    /// `openssl x509 -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64`.
    const CERT_B64: &str = "MIIBXjCCAQOgAwIBAgIUPFd7LL5Te69pPI6sFZ1uydK1apQwCgYIKoZIzj0EAwIwDDEKMAgGA1UEAwwBdDAeFw0yNjExMjcxNTUyMzVaFw0zNjExMjQxNTUyMzVaMAwxCjAIBgNVBAMMAXQwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAQXOHy3/gmjdAJdLJw6OhmFmCQrW09/3lvX4yCVK6zjoxx3CTQa/lLowpV/LKzcsUZ6Dp++0xCnV02Lm2+BkNwOo0MwQTAdBgNVHQ4EFgQUxvSBASww0bzciy676GkJRf7h03YwDwYDVR0TAQH/BAUwAwEB/zAPBgNVHREECDAGhwR/AAABMAoGCCqGSM49BAMCA0kAMEYCIQDZRcOGf0hDs5B52NGkfBg3ZNkt9OuUgBmVXnKEDR3VJgIhAN6hP3uoUTeLQCWets6hpGMpgsUXtcDkqKKmVAYuZDF5";
    const OPENSSL_PIN: &str = "sha256//4Gtt0RyB9hmEAxOCFLpBhIyOCmNLjMhwdb+rXocVJQg=";

    fn cert() -> Vec<u8> {
        STANDARD.decode(CERT_B64).unwrap()
    }

    #[test]
    fn spki_pin_matches_openssl_and_curl() {
        let got = Pin::of_cert(&cert()).unwrap();
        assert_eq!(got.to_string(), OPENSSL_PIN);
        assert_eq!(got, Pin::parse(OPENSSL_PIN).unwrap());
    }

    #[test]
    fn pin_is_not_the_whole_cert_hash() {
        let whole = Pin::of_spki(&cert());
        assert_ne!(whole, Pin::parse(OPENSSL_PIN).unwrap());
    }

    #[test]
    fn truncated_or_junk_der_is_an_error() {
        let c = cert();
        assert!(Pin::of_cert(&c[..c.len() - 1]).is_err());
        assert!(Pin::of_cert(&c[..100]).is_err());
        assert!(Pin::of_cert(&[]).is_err());
        assert!(Pin::of_cert(b"not a certificate").is_err());
    }

    #[test]
    fn parse_rejects_bad_pins() {
        assert!(Pin::parse("4Gtt0RyB9hmEAxOCFLpBhIyOCmNLjMhwdb+rXocVJQg=").is_err());
        assert!(Pin::parse("sha256//!!!").is_err());
        assert!(Pin::parse("sha256//AAAA").is_err());
    }
}
