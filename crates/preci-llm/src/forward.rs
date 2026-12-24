//! Sends one call to a provider. Blocking.
//!
//! No text made here contains a header, a request or a whole address: any of them can hold a key.

use std::fmt;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use url::{Host, Url};

use crate::usage::Provider;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a provider may stay silent. A long answer that isn't streamed takes minutes.
const SILENCE: Duration = Duration::from_secs(15 * 60);
/// The part of an error answer that is passed on when it has to be searched for the key.
const MAX_ERROR: u64 = 1 << 20;

/// They belong to one connection, not to the message (RFC 9110, section 7.6.1).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];
/// Dropped when `Upstream::bearer` replaces the caller's account.
const CREDENTIALS: &[&str] = &[
    "authorization",
    "x-api-key",
    "api-key",
    "cookie",
    "openai-organization",
    "openai-project",
];

/// Where calls go.
#[derive(Clone)]
pub struct Upstream {
    /// As in `ANTHROPIC_BASE_URL`. A `/v1` at the end may be there or not, in both addresses.
    pub anthropic: String,
    /// As in `OPENAI_BASE_URL`.
    pub openai: String,
    /// Replaces the caller's credentials.
    pub bearer: Option<String>,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("anthropic", &host_of(&self.anthropic))
            .field("openai", &host_of(&self.openai))
            .field("bearer", &self.bearer.as_ref().map(|_| "[hidden]"))
            .finish()
    }
}

fn host_of(address: &str) -> String {
    Url::parse(address)
        .ok()
        .and_then(|url| shown(&url))
        .unwrap_or_else(|| "not an address".into())
}

/// Host and port.
fn shown(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// A call as the caller made it. Only send what [`crate::classify`] accepted.
pub struct ForwardRequest {
    pub method: Method,
    /// Starts with `/v1/` and may have a query.
    pub path: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl fmt::Debug for ForwardRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.split('?').next();
        f.debug_struct("ForwardRequest")
            .field("method", &self.method)
            .field("path", &path.unwrap_or_default())
            .field("headers", &self.headers.len())
            .field("body", &self.body.len())
            .finish()
    }
}

/// The provider's answer. The body arrives while it is read.
pub struct ForwardReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Box<dyn Read + Send>,
}

impl fmt::Debug for ForwardReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForwardReply")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// The host is the only part of the address that is named.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForwardError {
    #[error(
        "the {0:?} address can't be used. Set one like https://api.example.com, without a user name, `?` or `#`."
    )]
    BadAddress(Provider),
    #[error("a key is only sent over https, and the address of {0} starts with http://")]
    NotHttps(String),
    #[error("the key for {0} has characters that a key can't have")]
    BadKey(String),
    #[error("{0} could not be reached. Check the network and the address.")]
    Unreachable(String),
    #[error("{0} took the call but did not answer")]
    NoAnswer(String),
    #[error("{0} answered with a redirect, which is not followed. Set the final address.")]
    Redirect(String),
    #[error(
        "{0} is or leads to an address inside a private network. Calls go only to public addresses, so an internal model gateway can't be used."
    )]
    Internal(String),
}

impl ForwardError {
    /// Whether the provider may have worked on the call, so that it can't be counted as free.
    pub fn may_have_cost(&self) -> bool {
        matches!(self, Self::NoAnswer(_))
    }
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| config().build().into())
}

/// Connects to public addresses only. Its lookup is the one the connection uses, so a second answer
/// from the DNS can't lead elsewhere. A proxy would do its own lookup, so none is used.
fn public_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let config = config().proxy(None).build();
        ureq::Agent::with_parts(config, DefaultConnector::default(), PublicOnly::default())
    })
}

fn config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    // Deprecated only for its lack of post-quantum key exchange. The other provider needs a C
    // build on every OS (DECISIONS.md: "TLS uses rustls with ring").
    #[allow(deprecated)]
    let crypto = rustls::crypto::ring::default_provider();
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(crypto))
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_per_read(Some(SILENCE))
        .timeout_per_write(Some(SILENCE))
        // The caller's own user agent passes through.
        .user_agent("")
        .accept("")
}

/// Whether an address is on the internet, and not on this computer, in a private network or
/// reserved. The cloud's metadata services are link-local (169.254.169.254) or unique local
/// (fd00:ec2::254).
///
/// <https://www.iana.org/assignments/iana-ipv4-special-registry>,
/// <https://www.iana.org/assignments/iana-ipv6-special-registry>
fn is_public(ip: IpAddr) -> bool {
    let v4 = |ip: Ipv4Addr| {
        let [a, b, c, _] = ip.octets();
        !(ip.is_private()
            || ip.is_loopback()
            || ip.is_link_local()
            || ip.is_documentation()
            // Multicast, reserved and broadcast.
            || a >= 224
            || a == 0
            || (a == 100 && (64..128).contains(&b))
            || (a == 192 && b == 0 && c == 0)
            // The old 6to4 relays.
            || (a == 192 && b == 88 && c == 99)
            || (a == 198 && (18..20).contains(&b))
            // Azure's metadata and DNS address, which is public in form only.
            || ip == Ipv4Addr::new(168, 63, 129, 16))
    };
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => {
            let s = ip.segments();
            let inner = |high: u16, low: u16| {
                let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
                v4(Ipv4Addr::new(a, b, c, d))
            };
            match s {
                // An IPv4 address written as IPv6.
                [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
                    inner(high, low)
                }
                // 6to4, with the IPv4 address in front.
                [0x2002, high, low, ..] => inner(high, low),
                // Teredo, benchmarks, ORCHID and documentation.
                [0x2001, second, ..] => second >= 0x200 && second != 0xdb8,
                [0x3fff, second, ..] => second >= 0x1000,
                // Only this block is given out for the internet.
                [first, ..] => first & 0xe000 == 0x2000,
            }
        }
    }
}

/// In a debug build, this computer counts too, for stubs in tests.
fn may_connect(ip: IpAddr) -> bool {
    is_public(ip) || (cfg!(debug_assertions) && ip.is_loopback())
}

/// The error of [`PublicOnly`], inside an [`io::Error`].
#[derive(Debug, thiserror::Error)]
#[error("the address is not public")]
struct NotPublic;

#[derive(Debug, Default)]
struct PublicOnly(DefaultResolver);

impl Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let found = self.0.resolve(uri, config, timeout)?;
        // One bad address spoils the name: a public service has none.
        if found.iter().all(|address| may_connect(address.ip())) {
            Ok(found)
        } else {
            Err(io::Error::other(NotPublic).into())
        }
    }
}

/// Whether [`send_public`] could use this base address. A name that can't be looked up now passes,
/// because each call looks again.
pub fn check_public(up: &Upstream, provider: Provider) -> Result<(), ForwardError> {
    let (url, host) = base(up, provider)?;
    let found: Vec<IpAddr> = match url.host() {
        Some(Host::Ipv4(ip)) => vec![ip.into()],
        Some(Host::Ipv6(ip)) => vec![ip.into()],
        Some(Host::Domain(name)) => (name, url.port_or_known_default().unwrap_or(443))
            .to_socket_addrs()
            .map(|found| found.map(|address: SocketAddr| address.ip()).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    if found.into_iter().all(may_connect) {
        Ok(())
    } else {
        Err(ForwardError::Internal(host))
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => false,
    }
}

/// The base address without `/v1`, and its host.
fn base(up: &Upstream, provider: Provider) -> Result<(Url, String), ForwardError> {
    let address = match provider {
        Provider::Anthropic => &up.anthropic,
        Provider::Openai => &up.openai,
    };
    let bad = || ForwardError::BadAddress(provider);
    let url = Url::parse(address.trim()).map_err(|_| bad())?;
    let host = shown(&url).ok_or_else(bad)?;
    let extra = url.query().is_some() || url.fragment().is_some();
    let user = !url.username().is_empty() || url.password().is_some();
    if !matches!(url.scheme(), "http" | "https") || extra || user {
        return Err(bad());
    }
    if up.bearer.is_some() && url.scheme() == "http" && !is_loopback(&url) {
        return Err(ForwardError::NotHttps(host));
    }
    Ok((url, host))
}

/// The headers of a message without those that belong to the connection.
fn end_to_end(headers: &HeaderMap) -> HeaderMap {
    let named: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    let mut kept = HeaderMap::new();
    for (name, value) in headers {
        let hop = HOP_BY_HOP.contains(&name.as_str()) || named.iter().any(|n| n == name.as_str());
        // The length is set again by whoever sends the body.
        if !hop && name != header::CONTENT_LENGTH {
            kept.append(name.clone(), value.clone());
        }
    }
    kept
}

fn outgoing(
    headers: &HeaderMap,
    bearer: Option<&str>,
    host: &str,
) -> Result<HeaderMap, ForwardError> {
    let mut headers = end_to_end(headers);
    headers.remove(header::HOST);
    headers.remove(header::EXPECT);
    // Usage can't be read from a compressed answer.
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    if let Some(key) = bearer {
        for name in CREDENTIALS {
            headers.remove(*name);
        }
        // Both providers take keys and access tokens this way:
        // https://platform.claude.com/docs/en/api/overview
        let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| ForwardError::BadKey(host.into()))?;
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
    }
    Ok(headers)
}

/// Sends a call and returns once the answer's headers are there. Redirects are errors: following
/// one could take the key to another host, and passing it on would let the caller go around preci.
pub fn send(
    up: &Upstream,
    provider: Provider,
    request: ForwardRequest,
) -> Result<ForwardReply, ForwardError> {
    forward(up, provider, request, agent())
}

/// [`send`] for the org server, which must not reach into its own network for a caller. It refuses
/// every address that isn't public, and uses no proxy.
pub fn send_public(
    up: &Upstream,
    provider: Provider,
    request: ForwardRequest,
) -> Result<ForwardReply, ForwardError> {
    forward(up, provider, request, public_agent())
}

fn forward(
    up: &Upstream,
    provider: Provider,
    request: ForwardRequest,
    agent: &ureq::Agent,
) -> Result<ForwardReply, ForwardError> {
    let (url, host) = base(up, provider)?;
    let start = url.as_str().trim_end_matches('/');
    let start = start.strip_suffix("/v1").unwrap_or(start);
    let bearer = up.bearer.as_deref();
    let headers = outgoing(&request.headers, bearer, &host)?;

    let mut call = Request::builder()
        .method(&request.method)
        .uri(format!("{start}{}", request.path));
    if let Some(all) = call.headers_mut() {
        *all = headers;
    }
    let bad = |_| ForwardError::BadAddress(provider);
    // No proxy leads to this computer.
    let direct = is_loopback(&url);
    let result = if request.method == Method::GET {
        run(agent, call.body(()).map_err(bad)?, direct)
    } else {
        run(agent, call.body(request.body).map_err(bad)?, direct)
    };
    let reply = result.map_err(|error| sort(&error, host.clone()))?;

    let (parts, body) = reply.into_parts();
    if parts.status.is_redirection() {
        return Err(ForwardError::Redirect(host));
    }
    let mut headers = end_to_end(&parts.headers);
    let mut body: Box<dyn Read + Send> = Box::new(body.into_reader());
    // Some providers quote the key they refuse.
    if let Some(key) = bearer.filter(|key| !key.is_empty() && !parts.status.is_success()) {
        let mut text = Vec::new();
        // An error that breaks off is still that error.
        let _ = body.take(MAX_ERROR).read_to_end(&mut text);
        body = Box::new(io::Cursor::new(without(&text, key.as_bytes())));
        let holds_key: Vec<HeaderName> = headers
            .iter()
            .filter(|(_, value)| find(value.as_bytes(), key.as_bytes()).is_some())
            .map(|(name, _)| name.clone())
            .collect();
        for name in holds_key {
            headers.remove(name);
        }
    }
    Ok(ForwardReply {
        status: parts.status,
        headers,
        body,
    })
}

fn run<B: ureq::AsSendBody>(
    agent: &ureq::Agent,
    call: Request<B>,
    direct: bool,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    if direct {
        let call = agent.configure_request(call).proxy(None).build();
        agent.run(call)
    } else {
        agent.run(call)
    }
}

/// Unless the error shows that nothing was sent, the provider may have done the work.
fn sort(error: &ureq::Error, host: String) -> ForwardError {
    use ureq::{Error, Timeout};
    if let Error::Io(error) = error
        && error.get_ref().is_some_and(|inner| inner.is::<NotPublic>())
    {
        return ForwardError::Internal(host);
    }
    let unsent = match error {
        Error::HostNotFound
        | Error::ConnectionFailed
        | Error::ConnectProxyFailed(_)
        | Error::InvalidProxyUrl
        | Error::Tls(_)
        | Error::Timeout(Timeout::Resolve | Timeout::Connect) => true,
        Error::Rustls(error) => refused_certificate(error),
        Error::Io(error) => {
            let tls = error.get_ref().and_then(|inner| inner.downcast_ref());
            error.kind() == io::ErrorKind::ConnectionRefused || tls.is_some_and(refused_certificate)
        }
        _ => false,
    };
    if unsent {
        ForwardError::Unreachable(host)
    } else {
        ForwardError::NoAnswer(host)
    }
}

/// It ends the handshake, before the call is sent.
fn refused_certificate(error: &rustls::Error) -> bool {
    matches!(error, rustls::Error::InvalidCertificate(_))
}

fn find(text: &[u8], part: &[u8]) -> Option<usize> {
    text.windows(part.len()).position(|window| window == part)
}

fn without(mut text: &[u8], key: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(at) = find(text, key) {
        out.extend_from_slice(&text[..at]);
        out.extend_from_slice(b"[hidden]");
        text = &text[at + key.len()..];
    }
    out.extend_from_slice(text);
    out
}

#[cfg(test)]
mod tests {
    use rustls::{AlertDescription, CertificateError, Error as TlsError};

    use super::*;

    #[test]
    fn only_internet_addresses_are_public() {
        for ip in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "168.63.129.16",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.0.1",
            "198.18.0.1",
            "198.19.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::7f00:1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:db8::1",
            "2002:a00:1::",
            "3fff::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "100.63.0.1",
            "100.128.0.1",
            "172.32.0.1",
            "192.0.1.1",
            "198.20.0.1",
            "223.255.255.255",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
            "2001:4860:4860::8888",
            "2002:101:101::",
            "2606:4700::1111",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    /// The lookup that the connection uses refuses, so nothing is sent anywhere.
    #[test]
    fn private_address_is_refused_when_connecting() {
        let up = Upstream {
            anthropic: "https://10.0.0.1".into(),
            openai: "https://[::ffff:169.254.169.254]".into(),
            bearer: Some("key".into()),
        };
        for provider in [Provider::Anthropic, Provider::Openai] {
            let request = ForwardRequest {
                method: Method::GET,
                path: "/v1/models".into(),
                headers: HeaderMap::new(),
                body: Vec::new(),
            };
            let error = send_public(&up, provider, request).unwrap_err();
            assert!(matches!(error, ForwardError::Internal(_)), "{error}");
            assert!(!error.may_have_cost());
            assert_eq!(check_public(&up, provider), Err(error));
        }
    }

    #[test]
    fn only_a_call_that_was_never_sent_is_free() {
        let tls =
            |error: TlsError| ureq::Error::Io(io::Error::new(io::ErrorKind::InvalidData, error));
        let costs = |error: ureq::Error| sort(&error, "h".into()).may_have_cost();
        let expired = TlsError::InvalidCertificate(CertificateError::Expired);
        assert!(!costs(ureq::Error::HostNotFound));
        assert!(!costs(tls(expired.clone())));
        assert!(!costs(ureq::Error::Rustls(expired)));
        let alert = TlsError::AlertReceived(AlertDescription::InternalError);
        assert!(costs(tls(alert)));
        assert!(costs(ureq::Error::Io(
            io::ErrorKind::ConnectionReset.into()
        )));
        assert!(costs(ureq::Error::Timeout(ureq::Timeout::PerRead)));
    }
}
