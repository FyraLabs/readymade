use std::sync::Arc;
use std::time::Duration;

use reqwest::blocking::{Client, RequestBuilder, Response};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

use crate::Error;

// edge boxes often boot before DHCP or the uplink is really up, so the tail is long.
// it's about four minutes in total before we give up.
const BACKOFF: &[Duration] = &[
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(60),
];

pub fn parse_fingerprint(raw: &str) -> Result<[u8; 32], Error> {
    let bad = || {
        Error::Invalid(format!(
            "`{raw}` isn't a SHA-256 fingerprint, expected `sha256:` and 64 hex digits"
        ))
    };
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed)
        .replace(':', "");
    if hex.len() != 64 || !hex.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(hex.as_bytes().chunks(2)) {
        let pair = std::str::from_utf8(pair).map_err(|_| bad())?;
        *byte = u8::from_str_radix(pair, 16).map_err(|_| bad())?;
    }
    Ok(out)
}

pub fn client(fingerprint: Option<&str>) -> Result<Client, Error> {
    let builder = Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("readymade-auto/", env!("CARGO_PKG_VERSION")));
    let builder = match fingerprint {
        None => builder,
        Some(fingerprint) => {
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let verifier = PinnedCert {
                fingerprint: parse_fingerprint(fingerprint)?,
                algorithms: provider.signature_verification_algorithms,
            };
            let tls = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
                .with_safe_default_protocol_versions()
                .map_err(|e| Error::Http(format!("TLS setup failed: {e}")))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth();
            builder.tls_backend_preconfigured(tls)
        }
    };
    builder
        .build()
        .map_err(|e| Error::Http(format!("couldn't set up the HTTP client: {e}")))
}

pub fn with_auth(request: RequestBuilder, token: Option<&str>) -> RequestBuilder {
    match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

pub fn send_with_retries<F>(what: &str, mut make: F) -> Result<Response, Error>
where
    F: FnMut() -> RequestBuilder,
{
    let mut last = String::new();
    for (attempt, wait) in std::iter::once(None)
        .chain(BACKOFF.iter().copied().map(Some))
        .enumerate()
    {
        if let Some(wait) = wait {
            tracing::warn!(%what, attempt, "retrying in {wait:?}: {last}");
            std::thread::sleep(wait);
        }
        match make().send() {
            Ok(response) if response.status().is_success() => return Ok(response),
            Ok(response) => {
                let status = response.status();
                last = format!("server answered {status}");
                // asking again won't fix a 4xx, except timeouts and rate limits
                let permanent = status.is_client_error()
                    && status != reqwest::StatusCode::REQUEST_TIMEOUT
                    && status != reqwest::StatusCode::TOO_MANY_REQUESTS;
                if permanent {
                    break;
                }
            }
            Err(e) => last = error_chain(&e),
        }
    }
    Err(Error::Http(format!("{what}: {last}")))
}

fn error_chain(error: &dyn std::error::Error) -> String {
    let mut out = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        out.push_str(": ");
        out.push_str(&inner.to_string());
        source = inner.source();
    }
    out
}

// signatures still get checked, so a MITM can't just replay the cert without its key
#[derive(Debug)]
struct PinnedCert {
    fingerprint: [u8; 32],
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let seen: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if seen == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "certificate fingerprint sha256:{} doesn't match the pinned one",
                hex(&seen)
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        _ = write!(out, "{b:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_formats() {
        let plain = "ab".repeat(32);
        let colons = vec!["AB"; 32].join(":");
        assert_eq!(
            parse_fingerprint(&format!("sha256:{plain}")).unwrap(),
            [0xab; 32]
        );
        assert_eq!(parse_fingerprint(&colons).unwrap(), [0xab; 32]);
        parse_fingerprint("sha256:abcd").unwrap_err();
        parse_fingerprint(&"zz".repeat(32)).unwrap_err();
    }
}
