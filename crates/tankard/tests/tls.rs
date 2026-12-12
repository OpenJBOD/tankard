//! SPKI pinning against local TLS listeners: the right key connects, anything
//! else is refused before a single request byte is sent.
#![cfg(unix)]

mod common;
use common::Rig;
use rustls::SupportedProtocolVersion;
// drop this allow once aws-lc darwin link passes or rustls 0.24 lands.
#[allow(deprecated)]
use rustls::crypto::ring::{default_provider, sign::any_supported_type};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::sync::Arc;
use tank_mock::Mock;
use tankard::client::{Client, Reader};
use tankard::config::TlsSection;
use tankard::pin::Pin;

struct Ident {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
}

impl Ident {
    fn new() -> Ident {
        let kp = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["board.test".into()])
            .unwrap()
            .self_signed(&kp)
            .unwrap();
        Ident {
            cert: cert.der().clone(),
            key: kp.serialize_der(),
        }
    }

    fn pin(&self) -> String {
        Pin::of_cert(&self.cert).unwrap().to_string()
    }

    #[allow(deprecated)]
    fn signer(&self) -> Arc<dyn rustls::sign::SigningKey> {
        let der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(self.key.clone()));
        any_supported_type(&der).unwrap()
    }
}

/// Presents `cert` but signs with `key`, like a peer that copied the public cert.
#[derive(Debug)]
struct Resolver(Arc<CertifiedKey>);

impl ResolvesServerCert for Resolver {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

#[allow(deprecated)]
fn serve(cert: &Ident, key: &Ident, versions: &[&'static SupportedProtocolVersion]) -> Mock {
    let ck = CertifiedKey::new(vec![cert.cert.clone()], key.signer());
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(versions)
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Resolver(Arc::new(ck))));
    Mock::start_tls("secret", Arc::new(cfg)).unwrap()
}

fn tls(pin: &str) -> TlsSection {
    TlsSection {
        insecure_http: false,
        pin_sha256: Some(pin.to_owned()),
    }
}

fn assert_silent(m: &Mock) {
    m.wait_idle(std::time::Duration::from_secs(2));
    assert_eq!(m.bytes_received(), 0, "request bytes reached the listener");
    assert!(m.log().is_empty());
}

#[test]
fn right_pin_connects_through_client_and_daemon_reader() {
    let id = Ident::new();
    let m = serve(&id, &id, rustls::ALL_VERSIONS);
    assert!(m.url().starts_with("https://"));
    let c = Client::new(&m.url(), "secret", &tls(&id.pin())).unwrap();
    assert_eq!(c.status().unwrap().power.state, "on");
    let r = Reader::new(&m.url(), "secret", &tls(&id.pin())).unwrap();
    assert_eq!(r.status().unwrap().power.state, "on");
    assert!(m.log().iter().all(|l| l.authorized) && m.log().len() == 2);
}

#[test]
fn right_pin_connects_over_tls12() {
    let id = Ident::new();
    let m = serve(&id, &id, &[&rustls::version::TLS12]);
    let c = Client::new(&m.url(), "secret", &tls(&id.pin())).unwrap();
    assert!(c.status().is_ok());
}

#[test]
fn wrong_pin_refuses_before_any_request_bytes() {
    let (board, other) = (Ident::new(), Ident::new());
    let m = serve(&board, &board, rustls::ALL_VERSIONS);
    let c = Client::new(&m.url(), "secret-token-value", &tls(&other.pin())).unwrap();
    let e = c.status().unwrap_err().to_string();
    assert!(e.contains("pin mismatch"), "{e}");
    assert!(e.contains(&board.pin()), "{e}");
    assert!(e.contains("update tls.pin_sha256"), "{e}");
    assert!(!e.contains("secret-token-value"), "{e}");
    assert_silent(&m);
}

#[test]
fn valid_cert_with_a_different_key_refuses() {
    let (pinned, impostor) = (Ident::new(), Ident::new());
    let m = serve(&impostor, &impostor, rustls::ALL_VERSIONS);
    let c = Client::new(&m.url(), "secret", &tls(&pinned.pin())).unwrap();
    assert!(c.status().unwrap_err().to_string().contains("pin mismatch"));
    assert_silent(&m);
}

#[test]
fn pinned_cert_without_its_key_refuses_on_both_tls_versions() {
    let (board, thief) = (Ident::new(), Ident::new());
    for v in [&rustls::version::TLS13, &rustls::version::TLS12] {
        let m = serve(&board, &thief, &[v]);
        let c = Client::new(&m.url(), "secret", &tls(&board.pin())).unwrap();
        let e = c.status().unwrap_err().to_string();
        assert!(!e.contains("pin mismatch"), "{e}");
        assert_silent(&m);
    }
}

#[test]
fn binary_checks_and_uses_an_https_config() {
    let id = Ident::new();
    let m = serve(&id, &id, rustls::ALL_VERSIONS);
    let r = Rig::new("a", "secret");
    let text = std::fs::read_to_string(&r.cfg).unwrap();
    let https = text.replace(&r.mock.url(), &m.url()).replace(
        "insecure_http = true",
        &format!("pin_sha256 = \"{}\"", id.pin()),
    );
    std::fs::write(&r.cfg, https).unwrap();
    assert!(r.run(&["check-config"]).1.contains("config ok"));
    assert!(r.run(&["status"]).1.contains("tank a: power on"));
    assert!(
        r.run(&["check-config", "--dropin"])
            .1
            .contains("IPAddressAllow=127.0.0.1")
    );
    std::fs::write(&r.cfg, text.replace(&r.mock.url(), &m.url())).unwrap();
    assert_ne!(r.run(&["check-config"]).0, 0);
}

#[test]
fn pin_matches_the_openssl_pipeline_when_openssl_is_present() {
    use base64::Engine as _;
    let id = Ident::new();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&id.cert);
    let pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        b64.as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let f = std::env::temp_dir().join(format!("tankard-pin-{}.pem", std::process::id()));
    std::fs::write(&f, pem).unwrap();
    let script = r#"openssl x509 -in "$1" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64"#;
    let out = std::process::Command::new("sh")
        .args(["-c", script, "sh"])
        .arg(&f)
        .output();
    let _ = std::fs::remove_file(&f);
    match out {
        Ok(o) if o.status.success() => {
            let got = format!("sha256//{}", String::from_utf8_lossy(&o.stdout).trim());
            assert_eq!(got, id.pin());
            assert!(Client::new("https://127.0.0.1:1", "t", &tls(&got)).is_ok());
        }
        _ => eprintln!("openssl unavailable; the fixed vector in pin.rs covers byte-compatibility"),
    }
}
