//! Who uses the HTTP proxy that the environment names: calls from a laptop do, calls from the org
//! server don't.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use preci_llm::{ForwardRequest, Provider, Upstream, send, send_public};
use ureq::http::{HeaderMap, Method};

const IN_CHILD: &str = "PRECI_TEST_PROXY_CHILD";

/// A listener that turns every connection away and passes on the first line it got.
fn listener() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (lines, seen) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
            let _ = lines.send(line.trim().to_string());
            let _ = stream.write_all(b"HTTP/1.1 403 No\r\ncontent-length: 0\r\n\r\n");
        }
    });
    (address, seen)
}

fn call(
    how: fn(
        &Upstream,
        Provider,
        ForwardRequest,
    ) -> Result<preci_llm::ForwardReply, preci_llm::ForwardError>,
    address: &str,
) {
    let up = Upstream {
        anthropic: address.into(),
        openai: address.into(),
        bearer: Some("key".into()),
    };
    let request = ForwardRequest {
        method: Method::GET,
        path: "/v1/models".into(),
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    let _ = how(&up, Provider::Openai, request);
}

/// The environment can only be set for a new process, so the test starts itself again.
#[test]
fn only_laptop_calls_use_the_proxy_of_the_environment() {
    if let Ok(target) = std::env::var(IN_CHILD) {
        call(send, "https://api.example.invalid");
        call(send_public, &target);
        return;
    }
    let (proxy, proxied) = listener();
    let (target, direct) = listener();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "only_laptop_calls_use_the_proxy_of_the_environment",
        ])
        .env(IN_CHILD, format!("http://{target}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY"] {
        child.env_remove(name).env_remove(name.to_lowercase());
    }
    child.env("HTTPS_PROXY", format!("http://{proxy}"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        child.creation_flags(0x0000_0200 | 0x0800_0000);
    }
    assert!(child.status().unwrap().success());

    let wait = Duration::from_secs(10);
    let line = proxied.recv_timeout(wait).expect("send() uses the proxy");
    assert!(
        line.starts_with("CONNECT api.example.invalid:443"),
        "{line}"
    );
    let line = direct
        .recv_timeout(wait)
        .expect("send_public() goes there directly");
    assert!(line.starts_with("GET /v1/models"), "{line}");
    assert!(proxied.try_recv().is_err(), "only send() uses the proxy");
}
