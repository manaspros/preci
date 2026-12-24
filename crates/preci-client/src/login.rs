//! Enrolling this computer: in a browser (RFC 8252 with PKCE), with a code typed on another
//! device (RFC 8628), or with a one-time token.
//!
//! Every login makes a new key. It replaces the old one only after the server took it, so a
//! login that fails leaves the old one working.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use preci_attest::keys::SecretKey;
use preci_core::proc::{command, spawn_detached};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use crate::http::{
    Client, ClientError, DeviceFile, Http, clock_note, device_file, key_file, plain, server_url,
};
use crate::state::{Saved, read_json, state_dir};

/// How long a browser login may take.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginHow {
    /// Falls back to [`LoginHow::DeviceCode`] when there is no browser to open.
    Browser,
    DeviceCode,
    EnrollToken(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub device_id: String,
    pub expires_at: i64,
    /// Of this computer's key, as the server shows it.
    pub fingerprint: String,
    /// Why the server doesn't count this computer's results, if it doesn't.
    pub suspended: Option<String>,
}

/// How a login talks to the person.
pub struct Screen<'a> {
    pub say: &'a dyn Fn(&str),
    /// Open an address in the browser. `false` when there is none.
    pub open: &'a dyn Fn(&str) -> bool,
    /// How long to wait for the browser. [`LOGIN_TIMEOUT`] outside tests.
    pub wait: Duration,
}

/// Log this computer in to the server at `url`, telling the person on stdout what to do.
pub fn login(url: &str, how: LoginHow) -> Result<Device> {
    let state = state_dir().ok_or_else(|| {
        anyhow!("this account has no config folder, so the login can't be saved. Set HOME (APPDATA on Windows), then run `preci login`.")
    })?;
    let screen = Screen {
        say: &|line| println!("{line}"),
        open: &open_browser,
        wait: LOGIN_TIMEOUT,
    };
    login_in(&state, url, how, &screen)
}

#[derive(Deserialize)]
struct Enrolled {
    device_id: String,
    expires_at: i64,
    /// Older servers don't send it.
    #[serde(default)]
    suspended: Option<String>,
}

/// [`login`], with the files in `state` instead of the user's own folder.
pub fn login_in(state: &Path, url: &str, how: LoginHow, screen: &Screen<'_>) -> Result<Device> {
    let http = Http::new(url)?;
    let key = SecretKey::generate();
    let fingerprint = key.public().fingerprint();
    (screen.say)(&format!(
        "This computer's key: {fingerprint}. The server must show the same one."
    ));
    let enrolled = match how {
        LoginHow::Browser => match browser(&http, &key, screen)? {
            Some(enrolled) => enrolled,
            None => {
                (screen.say)("No browser could be opened here, so use another device.");
                device_code(&http, &key, screen)?
            }
        },
        LoginHow::DeviceCode => device_code(&http, &key, screen)?,
        LoginHow::EnrollToken(token) => http
            .post(
                "/api/v1/login/enroll",
                &json!({
                    "token": token,
                    "device_name": device_name(),
                    "public_key": key.public().to_string(),
                }),
            )?
            .json()?,
    };
    let file = DeviceFile {
        server: http.base.clone(),
        device_id: enrolled.device_id.clone(),
        expires_at: enrolled.expires_at,
    };
    save(state, &http.base, &key, &serde_json::to_vec_pretty(&file)?)?;
    Ok(Device {
        device_id: enrolled.device_id,
        expires_at: enrolled.expires_at,
        fingerprint,
        suspended: enrolled.suspended,
    })
}

/// Replace the saved login. The old device goes first and the new one comes last, so a crash in
/// between means "not logged in", never a device with the key of another.
fn save(state: &Path, server: &str, key: &SecretKey, device: &[u8]) -> Result<()> {
    let (key_path, path) = (key_file(state, server), device_file(state, server));
    let failed = |e: std::io::Error| {
        anyhow!(
            "could not write {}: {e}. Check that the folder is writable, then run `preci login`.",
            path.display()
        )
    };
    let old = SecretKey::load(&key_path)
        .ok()
        .zip(std::fs::read(&path).ok());
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
        _ => {}
    }
    let saved = key
        .save(&key_path)
        .map_err(|e| anyhow!("{e}. Check that the folder is writable, then run `preci login`."))
        .and_then(|()| preci_core::atomic::write(&path, device).map_err(failed));
    if let (Err(_), Some((old_key, old_device))) = (&saved, old)
        && old_key.save(&key_path).is_ok()
    {
        let _ = preci_core::atomic::write(&path, old_device);
    }
    saved
}

/// 32 random bytes as text: 43 characters, the least a PKCE verifier may have.
fn random_text() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| {
        anyhow!("the system gave no random numbers ({e}). Try `preci login` again.")
    })?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn browser(http: &Http, key: &SecretKey, screen: &Screen<'_>) -> Result<Option<Enrolled>> {
    let verifier = random_text()?;
    let state = random_text()?;
    let listen = || -> std::io::Result<(TcpListener, u16)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        Ok((listener, port))
    };
    let (listener, port) = listen().map_err(|e| {
        anyhow!(
            "could not wait for the browser on this computer: {e}. Run `preci login --device-code`."
        )
    })?;
    let mut page = Url::parse(&format!("{}/login/cli", http.base))?;
    page.query_pairs_mut()
        .append_pair("redirect_uri", &format!("http://127.0.0.1:{port}/callback"))
        .append_pair(
            "code_challenge",
            &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        )
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("device_name", &device_name())
        .append_pair("public_key", &key.public().to_string());
    if !(screen.open)(page.as_str()) {
        return Ok(None);
    }
    (screen.say)(&format!(
        "Waiting for you to agree in the browser. If it did not open, use this address:\n{page}"
    ));
    let code = wait_for_code(&listener, &state, screen.wait)?;
    let body = json!({"code": code, "code_verifier": verifier});
    Ok(Some(http.post("/api/v1/login/token", &body)?.json()?))
}

fn wait_for_code(listener: &TcpListener, state: &str, wait: Duration) -> Result<String> {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        let Ok((mut stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(25));
            continue;
        };
        let Some(query) = read_callback(&mut stream) else {
            answer(&mut stream, "404 Not Found", "There is nothing here.");
            continue;
        };
        let get = |name: &str| {
            let mut pairs = url::form_urlencoded::parse(query.as_bytes());
            pairs.find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
        };
        if get("state").as_deref() != Some(state) {
            answer(
                &mut stream,
                "400 Bad Request",
                "This login was not started by the preci that is waiting. Nothing was changed.",
            );
            // Any page in the browser can send this, so it must not end the login.
            continue;
        }
        if let Some(code) = get("code") {
            answer(
                &mut stream,
                "200 OK",
                "Done. You can close this page and go back to the terminal.",
            );
            return Ok(code);
        }
        answer(
            &mut stream,
            "200 OK",
            "This computer was not connected. You can close this page.",
        );
        bail!("the login was refused in the browser. To try again, run `preci login`.");
    }
    bail!(
        "nobody agreed in the browser within {} minutes, so this computer is not logged in. Run `preci login`.",
        LOGIN_TIMEOUT.as_secs() / 60
    )
}

/// The query of a `GET /callback?...` request. `None` for any other request.
fn read_callback(stream: &mut TcpStream) -> Option<String> {
    // On some systems an accepted socket is non-blocking when its listener is.
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut request = Vec::new();
    let mut part = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut part).ok()?;
        if n == 0 || request.len() > 16 * 1024 {
            return None;
        }
        request.extend_from_slice(&part[..n]);
    }
    let text = String::from_utf8_lossy(&request);
    let target = text.lines().next()?.strip_prefix("GET ")?;
    let target = target.split(' ').next()?;
    let (path, query) = target.split_once('?')?;
    (path == "/callback").then(|| query.to_string())
}

fn answer(stream: &mut TcpStream, status: &str, text: &str) {
    let page = format!(
        "<!doctype html><meta charset=utf-8><title>preci</title><p style=\"font:1.1rem system-ui;margin:3rem\">{text}</p>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

fn device_code(http: &Http, key: &SecretKey, screen: &Screen<'_>) -> Result<Enrolled> {
    #[derive(Deserialize)]
    struct Started {
        device_code: String,
        user_code: String,
        verification_uri: String,
        interval: u64,
        expires_in: u64,
    }
    let started: Started = http
        .post(
            "/api/v1/login/device",
            &json!({"device_name": device_name(), "public_key": key.public().to_string()}),
        )?
        .json()?;
    (screen.say)(&format!(
        "On any device, open {}\nand type this code: {}",
        plain(&started.verification_uri),
        plain(&started.user_code)
    ));
    let ask = json!({"device_code": started.device_code});
    let mut interval = started.interval.clamp(1, 60);
    // The code itself lasts 15 minutes; the cap is for a server that says something odd.
    let deadline = Instant::now() + Duration::from_secs(started.expires_in.min(3600));
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(interval));
        let refused = match http.post("/api/v1/login/device/token", &ask) {
            Ok(answer) => return Ok(answer.json()?),
            // RFC 8628 asks clients to keep trying after a lost connection.
            Err(ClientError::Unreachable) => continue,
            Err(ClientError::Refused(m)) => m,
            Err(e) => return Err(e.into()),
        };
        match refused.error.as_str() {
            "authorization_pending" => {}
            "slow_down" => interval += 5,
            "access_denied" => bail!(
                "the login was refused on the other device. To try again, run `preci login --device-code`."
            ),
            "expired_token" => break,
            _ => return Err(ClientError::Refused(refused).into()),
        }
    }
    bail!("the code was not used in time, so it no longer works. Run `preci login --device-code`.")
}

/// What the consent page and the device list call this computer.
fn device_name() -> String {
    let from_env = std::env::var("COMPUTERNAME").ok();
    let name = from_env.or_else(|| {
        let out = command("hostname").output().ok()?;
        String::from_utf8(out.stdout).ok()
    });
    let name: String = plain(name.unwrap_or_default().trim())
        .chars()
        .take(64)
        .collect();
    if name.is_empty() {
        "unnamed computer".into()
    } else {
        name
    }
}

/// `false` when this session has no browser: over SSH, or on Linux without a display.
fn open_browser(url: &str) -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    // A test must never open a window.
    if cfg!(debug_assertions) && set("PRECI_TEST_ROOT") {
        return false;
    }
    if set("SSH_CONNECTION") || set("SSH_TTY") {
        return false;
    }
    let mut cmd = if cfg!(windows) {
        let mut c = command("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        command("open")
    } else if set("DISPLAY") || set("WAYLAND_DISPLAY") {
        command("xdg-open")
    } else {
        return false;
    };
    cmd.arg(url);
    spawn_detached(&mut cmd).is_ok()
}

/// What `preci doctor` and `preci status` show about a login.
#[derive(Debug, Clone)]
pub struct LoginState {
    /// The server answered.
    pub reached: bool,
    /// Whether the server still takes this computer's key.
    pub session: Result<(), ClientError>,
    /// When the login ends, in Unix seconds, as told at login.
    pub expires_at: Option<i64>,
    /// Set when this computer's clock is off.
    pub clock: Option<String>,
}

/// Ask the server whether this computer's login still works.
pub fn login_state(url: &str) -> LoginState {
    let mut found = LoginState {
        reached: false,
        session: Err(ClientError::NotLoggedIn),
        expires_at: None,
        clock: None,
    };
    if let (Some(state), Ok(server)) = (state_dir(), server_url(url))
        && let Saved::Found(device) = read_json::<DeviceFile>(&device_file(&state, &server))
    {
        found.expires_at = Some(device.expires_at);
    }
    match Client::for_server(url) {
        Ok(client) => {
            found.session = client.check();
            found.reached = !matches!(found.session, Err(ClientError::Unreachable));
            found.clock = client.skew().and_then(clock_note);
        }
        Err(e) => found.session = Err(e),
    }
    found
}

/// Forget every login of this computer. Returns the servers it was logged in to.
pub fn logout() -> Result<Vec<String>> {
    let Some(state) = state_dir() else {
        return Ok(vec![]);
    };
    let Ok(entries) = std::fs::read_dir(state.join("devices")) else {
        return Ok(vec![]);
    };
    let mut servers = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|e| e != "json" && e != "key") {
            continue;
        }
        if let Saved::Found(device) = read_json::<DeviceFile>(&path) {
            servers.push(device.server);
        }
        std::fs::remove_file(&path).map_err(|e| {
            anyhow!(
                "could not delete {}: {e}. Delete that file, then run `preci logout`.",
                path.display()
            )
        })?;
    }
    servers.sort();
    Ok(servers)
}
