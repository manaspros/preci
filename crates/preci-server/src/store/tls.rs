//! Encryption of the Postgres connection, from the address's `sslmode` and `sslrootcert`.
//!
//! The modes mean what they mean to Postgres's own tools, with two stricter rules for a database
//! that isn't on this machine: without `sslmode` the server's certificate is checked as in
//! `verify-full`, and `prefer` never falls back to an unencrypted connection. Only `disable` gives
//! up encryption there.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use postgres::Config;
use postgres::config::{Host, SslMode};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore,
    SignatureScheme,
};
use tokio_postgres_rustls::MakeRustlsConnect;

/// The cryptography behind every TLS connection of the server.
///
/// rustls marks ring's as deprecated because it has no post-quantum key exchange. The alternative,
/// aws-lc, needs a C build on every OS (DECISIONS.md, "TLS uses rustls with ring").
#[allow(deprecated)]
pub fn crypto_provider() -> CryptoProvider {
    ring::default_provider()
}

/// The TLS settings of an address, taken out of it.
pub struct Settings {
    /// The address without them: the Postgres library doesn't know all of them.
    pub address: String,
    mode: Option<String>,
    root_file: Option<String>,
}

impl Settings {
    pub fn take_from(address: &str) -> Self {
        let mut settings = Self {
            address: address.to_string(),
            mode: None,
            root_file: None,
        };
        // Like the library, look for `?` only after the password.
        let after_password = address.find('@').unwrap_or(0);
        let Some(question) = address[after_password..].find('?') else {
            return settings;
        };
        let (base, query) = address.split_at(after_password + question);
        let mut rest = Vec::new();
        for pair in query[1..].split('&') {
            // `+` is a plus here, not a space.
            let escaped = pair.replace('+', "%2B");
            let decoded = url::form_urlencoded::parse(escaped.as_bytes()).next();
            match decoded {
                Some((key, value)) if key == "sslmode" => settings.mode = Some(value.into_owned()),
                Some((key, value)) if key == "sslrootcert" => {
                    settings.root_file = Some(value.into_owned());
                }
                _ => rest.push(pair),
            }
        }
        settings.address = if rest.is_empty() {
            base.to_string()
        } else {
            format!("{base}?{}", rest.join("&"))
        };
        settings
    }

    /// Sets the library's mode on `config` and returns what makes the encrypted connections.
    pub fn apply(&self, config: &mut Config) -> Result<MakeRustlsConnect> {
        let local = is_local(config);
        let (mode, check) = match self.mode.as_deref() {
            Some("disable") => (SslMode::Disable, Check::Nothing),
            Some("allow" | "prefer") if local => (SslMode::Prefer, Check::Nothing),
            None if local => (SslMode::Prefer, Check::Nothing),
            Some("allow" | "prefer" | "require") => (SslMode::Require, Check::Nothing),
            Some("verify-ca") => (SslMode::Require, Check::Authority),
            Some("verify-full") | None => (SslMode::Require, Check::AuthorityAndHost),
            Some(_) => bail!(
                "sslmode in PRECI_DATABASE_URL must be disable, prefer, require, verify-ca or verify-full"
            ),
        };
        // As in Postgres's own tools, naming an authority means it is checked.
        let check = match check {
            Check::Nothing if self.root_file.is_some() => Check::Authority,
            check => check,
        };
        config.ssl_mode(mode);
        // `disable` needs no certificates, so it doesn't fail on a missing file.
        let check = if mode == SslMode::Disable {
            Check::Nothing
        } else {
            check
        };
        Ok(MakeRustlsConnect::new(self.client_config(check)?))
    }

    fn client_config(&self, check: Check) -> Result<ClientConfig> {
        let provider = Arc::new(crypto_provider());
        let authorities = match check {
            Check::Nothing => None,
            Check::Authority | Check::AuthorityAndHost => Some(
                WebPkiServerVerifier::builder_with_provider(
                    Arc::new(self.roots()?),
                    provider.clone(),
                )
                .build()?,
            ),
        };
        let verifier = Verifier {
            authorities,
            check_host: check == Check::AuthorityAndHost,
            provider: provider.clone(),
        };
        Ok(ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth())
    }

    /// The authorities in `sslrootcert`, or else the ones this machine trusts.
    fn roots(&self) -> Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        if let Some(file) = &self.root_file {
            let what = || {
                format!(
                    "could not read certificates from {file} (sslrootcert in PRECI_DATABASE_URL)"
                )
            };
            for certificate in CertificateDer::pem_file_iter(file).with_context(what)? {
                roots
                    .add(certificate.with_context(what)?)
                    .with_context(what)?;
            }
            if roots.is_empty() {
                return Err(anyhow!("the file has none").context(what()));
            }
            return Ok(roots);
        }
        // Some systems list a few broken ones; the others still work.
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        if roots.is_empty() {
            bail!(
                "this machine has no list of trusted certificate authorities. Install one (the ca-certificates package), or add sslrootcert=<file> to PRECI_DATABASE_URL"
            );
        }
        Ok(roots)
    }
}

/// What to do about a connection that failed because of TLS.
pub fn advice(error: &postgres::Error) -> Option<&'static str> {
    let text = error.to_string();
    if !text.contains("TLS") {
        return None;
    }
    let cause = std::error::Error::source(error).map(ToString::to_string);
    let text = format!("{text} {}", cause.unwrap_or_default());
    Some(if text.contains("does not support TLS") {
        "The database offers no encryption. Turn on TLS there, or, only if the network between them is private, add sslmode=disable to PRECI_DATABASE_URL"
    } else {
        "The database's certificate was not accepted. If it comes from your own certificate authority, add sslrootcert=<file> to PRECI_DATABASE_URL"
    })
}

/// True when every host in the address is this machine.
///
/// A name with a separate `hostaddr` must be local in both, because either can be the real target.
fn is_local(config: &Config) -> bool {
    let hosts = config.get_hosts().iter().all(|host| match host {
        Host::Tcp(name) => {
            name.eq_ignore_ascii_case("localhost")
                || name
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        }
        #[cfg(unix)]
        Host::Unix(_) => true,
    });
    hosts
        && config
            .get_hostaddrs()
            .iter()
            .all(std::net::IpAddr::is_loopback)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    /// Encrypt, whoever answers.
    Nothing,
    /// The certificate comes from a trusted authority.
    Authority,
    /// And it is for this host.
    AuthorityAndHost,
}

#[derive(Debug)]
struct Verifier {
    authorities: Option<Arc<WebPkiServerVerifier>>,
    check_host: bool,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        host: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let Some(authorities) = &self.authorities else {
            return Ok(ServerCertVerified::assertion());
        };
        match authorities.verify_server_cert(certificate, intermediates, host, ocsp, now) {
            // rustls checks the authority first, so only the host is wrong here.
            Err(TlsError::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) if !self.check_host => Ok(ServerCertVerified::assertion()),
            result => result,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
