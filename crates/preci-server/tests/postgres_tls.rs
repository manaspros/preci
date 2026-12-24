//! When the Postgres connection is encrypted, and when the server refuses to connect.
//!
//! Against a small fake of Postgres's first messages, so it runs on every OS. It never lets a login
//! succeed: what matters is what the client was willing to send, and whether it was encrypted.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use preci_server::settings::DatabaseUrl;
use preci_server::store::open_postgres;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// The code of Postgres's SSLRequest message.
const SSL_REQUEST: u32 = 80_877_103;

/// How far the client went.
#[derive(Debug, PartialEq, Eq)]
enum Sent {
    /// It hung up without saying who it is.
    Nothing,
    /// It started to log in, in the clear.
    Plain,
    /// It started to log in, encrypted.
    Encrypted,
}

struct Fake {
    port: u16,
    thread: JoinHandle<Sent>,
}

/// Accepts one connection. Without `tls` it says that it doesn't support encryption.
fn fake(tls: Option<Arc<ServerConfig>>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let thread = std::thread::spawn(move || {
        let mut stream = accept(&listener);
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let Some(first) = message(&mut stream) else {
            return Sent::Nothing;
        };
        if first != SSL_REQUEST {
            refuse(&mut stream);
            return Sent::Plain;
        }
        let Some(tls) = tls else {
            stream.write_all(b"N").unwrap();
            if message(&mut stream).is_none() {
                return Sent::Nothing;
            }
            refuse(&mut stream);
            return Sent::Plain;
        };
        stream.write_all(b"S").unwrap();
        let mut stream = StreamOwned::new(ServerConnection::new(tls).unwrap(), stream);
        if message(&mut stream).is_none() {
            return Sent::Nothing;
        }
        refuse(&mut stream);
        Sent::Encrypted
    });
    Fake { port, thread }
}

/// Like `listener.accept()`, but a client that never comes fails the test instead of hanging it.
fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(_) if start.elapsed() < Duration::from_secs(20) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("nobody connected: {error}"),
        }
    }
}

/// Reads one message without a type byte and returns the number it starts with.
fn message(stream: &mut impl Read) -> Option<u32> {
    let mut head = [0; 8];
    stream.read_exact(&mut head).ok()?;
    let length = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
    let mut rest = vec![0; length - 8];
    stream.read_exact(&mut rest).ok()?;
    Some(u32::from_be_bytes(head[4..].try_into().unwrap()))
}

/// Answers a login with an error.
fn refuse(stream: &mut impl Write) {
    let fields = b"SFATAL\0VFATAL\0C28000\0Mthis is a fake\0\0";
    let length = (fields.len() as u32 + 4).to_be_bytes();
    stream.write_all(b"E").unwrap();
    stream.write_all(&length).unwrap();
    stream.write_all(fields).unwrap();
    stream.flush().unwrap();
}

/// Connects as `host`, which really is the fake, and returns what the client sent and its error.
fn connect(host: &str, query: &str, tls: Option<Arc<ServerConfig>>) -> (Sent, String) {
    let fake = fake(tls);
    let port = fake.port;
    let url = format!(
        "postgres://preci:hunter2@{host}:{port}/preci?hostaddr=127.0.0.1&connect_timeout=20{query}"
    );
    let error = format!(
        "{:#}",
        open_postgres(&DatabaseUrl::new(&url))
            .err()
            .expect("the fake never lets anyone in")
    );
    assert!(!error.contains("hunter2"), "{error}");
    (fake.thread.join().unwrap(), error)
}

/// A certificate authority in a temporary folder.
struct Authority {
    folder: tempfile::TempDir,
    issuer: Issuer<'static, KeyPair>,
}

impl Authority {
    fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let certificate = params.self_signed(&key).unwrap();
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("ca.pem"), certificate.pem()).unwrap();
        Self {
            folder,
            issuer: Issuer::new(params, key),
        }
    }

    fn file(&self) -> PathBuf {
        self.folder.path().join("ca.pem")
    }

    /// `&sslrootcert=<file>`, escaped for a URL.
    fn query(&self) -> String {
        let file = self.file().display().to_string();
        let file: String = url::form_urlencoded::byte_serialize(file.as_bytes()).collect();
        format!("&sslrootcert={}", file.replace('+', "%20"))
    }

    /// TLS settings of a server whose certificate names `host`.
    fn server(&self, host: &str) -> Option<Arc<ServerConfig>> {
        let key = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new(vec![host.to_string()])
            .unwrap()
            .signed_by(&key, &self.issuer)
            .unwrap();
        let config = ServerConfig::builder_with_provider(Arc::new(preci_server::crypto_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        Some(Arc::new(config))
    }
}

const REMOTE: &str = "db.example.test";

#[test]
fn plaintext_to_another_host_is_refused() {
    for query in [
        "",
        "&sslmode=allow",
        "&sslmode=prefer",
        "&sslmode=require",
        "&sslmode=verify-ca",
        "&sslmode=verify-full",
        // The last one counts, as in Postgres's own tools.
        "&sslmode=disable&sslmode=prefer",
    ] {
        let (sent, error) = connect(REMOTE, query, None);
        assert_eq!(sent, Sent::Nothing, "{query}");
        assert!(
            error.contains("sslmode=disable"),
            "says what to do: {error}"
        );
    }
}

#[test]
fn one_remote_host_among_local_ones_is_enough_to_require_tls() {
    let fake = fake(None);
    let port = fake.port;
    let url = format!(
        "postgres://preci:hunter2@localhost:{port},{REMOTE}:{port}/preci?hostaddr=127.0.0.1,127.0.0.1"
    );
    assert!(open_postgres(&DatabaseUrl::new(&url)).is_err());
    assert_eq!(fake.thread.join().unwrap(), Sent::Nothing);
}

#[test]
fn a_local_name_for_another_address_is_not_local() {
    // Nothing listens there (TEST-NET-1), so look at the reason only: no plain login was possible.
    let fake = fake(None);
    let port = fake.port;
    let url = format!(
        "postgres://preci:hunter2@localhost:{port},localhost:{port}/preci?hostaddr=127.0.0.1,192.0.2.1&connect_timeout=1"
    );
    assert!(open_postgres(&DatabaseUrl::new(&url)).is_err());
    assert_eq!(fake.thread.join().unwrap(), Sent::Nothing);
}

#[test]
fn sslmode_disable_is_honoured() {
    let authority = Authority::new();
    for (host, tls) in [
        (REMOTE, None),
        (REMOTE, authority.server(REMOTE)),
        ("localhost", None),
    ] {
        let (sent, error) = connect(host, "&sslmode=disable", tls);
        assert_eq!(sent, Sent::Plain);
        assert!(error.contains("this is a fake"), "{error}");
    }
}

#[test]
fn a_loopback_database_needs_no_tls_unless_asked() {
    for host in ["localhost", "127.0.0.1"] {
        assert_eq!(connect(host, "", None).0, Sent::Plain);
        assert_eq!(connect(host, "&sslmode=prefer", None).0, Sent::Plain);
        assert_eq!(connect(host, "&sslmode=require", None).0, Sent::Nothing);
    }
    let authority = Authority::new();
    let (sent, _) = connect("localhost", "", authority.server("localhost"));
    assert_eq!(sent, Sent::Encrypted, "used when offered");
}

#[test]
fn an_unknown_certificate_is_refused_unless_its_authority_is_given() {
    let authority = Authority::new();
    let server = || authority.server(REMOTE);
    for query in ["", "&sslmode=verify-ca", "&sslmode=verify-full"] {
        let (sent, error) = connect(REMOTE, query, server());
        assert_eq!(sent, Sent::Nothing, "{query}");
        assert!(error.contains("sslrootcert"), "says what to do: {error}");

        let (sent, error) = connect(REMOTE, &format!("{query}{}", authority.query()), server());
        assert_eq!(sent, Sent::Encrypted, "{query}: {error}");
    }
    let other = Authority::new();
    for mode in [
        "",
        "&sslmode=require",
        "&sslmode=verify-ca",
        "&sslmode=verify-full",
    ] {
        let query = format!("{mode}{}", other.query());
        assert_eq!(connect(REMOTE, &query, server()).0, Sent::Nothing, "{mode}");
    }
    // As in Postgres's own tools, plain `require` encrypts without checking who answers.
    let (sent, _) = connect(REMOTE, "&sslmode=require", server());
    assert_eq!(sent, Sent::Encrypted);
}

#[test]
fn a_certificate_for_another_host_is_refused_by_verify_full() {
    let authority = Authority::new();
    let server = || authority.server("other.example.test");
    for (mode, expected) in [
        ("", Sent::Nothing),
        ("&sslmode=verify-full", Sent::Nothing),
        ("&sslmode=verify-ca", Sent::Encrypted),
        ("&sslmode=require", Sent::Encrypted),
    ] {
        let query = format!("{mode}{}", authority.query());
        assert_eq!(connect(REMOTE, &query, server()).0, expected, "{mode}");
    }
}

#[test]
fn bad_tls_settings_are_named() {
    let error = |query: &str| {
        let url = format!("postgres://preci:hunter2@127.0.0.1:1/preci?{query}");
        let error = open_postgres(&DatabaseUrl::new(&url)).err().unwrap();
        format!("{error:#}")
    };
    assert!(error("sslmode=sometimes").contains("verify-full"));
    assert!(error("sslmode=verify-ca&sslrootcert=no-such.pem").contains("no-such.pem"));
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("empty.pem");
    std::fs::write(&file, "nothing here").unwrap();
    let query = format!(
        "sslmode=verify-ca&sslrootcert={}",
        file.display().to_string().replace('\\', "/")
    );
    assert!(error(&query).contains("empty.pem"));
}
