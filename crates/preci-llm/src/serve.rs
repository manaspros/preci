//! The proxy on this computer that an eval tool sends its model calls to.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::answers::{Answers, Unanswered, Watch};
use crate::forward::{ForwardError, ForwardReply, ForwardRequest, Upstream, send};
use crate::ledger::{Ledger, Ticket};
use crate::usage::{CallFacts, HideUsage, Provider, Usage, UsageReader, ask_for_usage, classify};

/// The largest request that is forwarded.
pub const MAX_BODY: usize = 32 << 20;
/// Chunks waiting for a slow client.
const CHUNKS: usize = 16;
/// How long `stop` waits for open connections to close.
const STOP_WAIT: Duration = Duration::from_secs(2);
/// How long `stop` waits for calls whose client has gone, to see whether their answer was complete.
const ANSWER_WAIT: Duration = Duration::from_secs(1);

/// A running proxy. Dropping it ends it too, without waiting.
pub struct Meter {
    address: SocketAddr,
    secret: String,
    stop: watch::Sender<bool>,
    server: JoinHandle<()>,
    answers: Answers,
}

impl fmt::Debug for Meter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Meter")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

struct Shared {
    upstream: Upstream,
    ledger: Arc<Ledger>,
    answers: Answers,
    secret: String,
    stop: watch::Receiver<bool>,
}

impl Meter {
    /// Listens on a random port of 127.0.0.1, under a random path so that no other program on this
    /// computer can spend the budget or use the key behind `upstream`.
    pub async fn start(upstream: Upstream, ledger: Arc<Ledger>) -> io::Result<Meter> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let secret = hex::encode(random);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let (stop, stopped) = watch::channel(false);
        let answers = Answers::default();
        let shared = Arc::new(Shared {
            upstream,
            ledger,
            answers: answers.clone(),
            secret: secret.clone(),
            stop: stopped.clone(),
        });
        let app = Router::new().fallback(handle).with_state(shared);
        let server = tokio::spawn(async move {
            let serve = axum::serve(listener, app).with_graceful_shutdown(ended(stopped));
            let _ = serve.await;
        });
        Ok(Meter {
            address,
            secret,
            stop,
            server,
            answers,
        })
    }

    /// The variables that lead a tool here. They hold no key.
    pub fn env(&self) -> BTreeMap<String, String> {
        let base = format!("http://{}/{}", self.address, self.secret);
        BTreeMap::from([
            ("ANTHROPIC_BASE_URL".into(), format!("{base}/anthropic")),
            ("OPENAI_BASE_URL".into(), format!("{base}/openai/v1")),
        ])
    }

    /// Cuts open calls off and closes the port. The ledger counts a cut call as its estimate.
    /// Returns how many calls got no answer. Free ones are left out.
    pub async fn stop(mut self) -> Unanswered {
        let _ = self.stop.send(true);
        if tokio::time::timeout(STOP_WAIT, &mut self.server)
            .await
            .is_err()
        {
            self.server.abort();
        }
        let end = Instant::now() + ANSWER_WAIT;
        while self.answers.running() > 0 && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.answers.unanswered()
    }
}

/// Returns when the meter is stopped or dropped.
async fn ended(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopped| *stopped).await;
}

/// The provider and the path on it, when the address has the secret in it.
fn route(secret: &str, path: &str) -> Option<(Provider, String)> {
    let (given, rest) = path.strip_prefix('/')?.split_once('/')?;
    // Looks at every byte, so the time taken says nothing about the secret.
    let differs = given
        .bytes()
        .zip(secret.bytes())
        .fold(0, |sum, (a, b)| sum | (a ^ b));
    if given.len() != secret.len() || differs != 0 {
        return None;
    }
    let (provider, rest) = rest.split_once('/')?;
    match provider {
        "anthropic" => Some((Provider::Anthropic, format!("/{rest}"))),
        "openai" => Some((Provider::Openai, format!("/{rest}"))),
        _ => None,
    }
}

/// Reads a body without keeping it. Answering before the end would reset the connection, and the
/// client could miss the answer.
async fn discard(body: Body) {
    let mut chunks = body.into_data_stream();
    let mut left = MAX_BODY;
    while let Some(Ok(chunk)) = chunks.next().await {
        match left.checked_sub(chunk.len()) {
            Some(rest) => left = rest,
            None => return,
        }
    }
}

async fn handle(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let Some((provider, mut path)) = route(&shared.secret, parts.uri.path()) else {
        discard(body).await;
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(query) = parts.uri.query() {
        path = format!("{path}?{query}");
    }
    let refuse = |status, why: &dyn fmt::Display| refusal(provider, status, why);

    let length = parts.headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    let too_large = || {
        let why = format!("the request is larger than {} MiB", MAX_BODY >> 20);
        refuse(StatusCode::PAYLOAD_TOO_LARGE, &why)
    };
    if length.is_some_and(|length| length > MAX_BODY as u64) {
        return too_large();
    }
    let Ok(body) = to_bytes(body, MAX_BODY).await else {
        return too_large();
    };

    let call = match classify(provider, parts.method.as_str(), &path, &body) {
        Ok(call) => call,
        Err(refused) => return refuse(StatusCode::FORBIDDEN, &refused),
    };
    if *shared.stop.borrow() {
        return refuse(StatusCode::FORBIDDEN, &"the eval has ended");
    }
    let ticket = match shared.ledger.admit(&call) {
        Ok(ticket) => ticket,
        Err(refused) => return refuse(StatusCode::FORBIDDEN, &refused),
    };
    let watch =
        (call.estimate != Usage::default()).then(|| shared.answers.start(provider, &path, &body));
    let asked = ask_for_usage(provider, &path, &body);
    let relay = Relay {
        upstream: shared.upstream.clone(),
        ledger: shared.ledger.clone(),
        provider,
        call,
        ticket: Some(ticket),
        watch,
        hide: asked.is_some().then(HideUsage::default),
    };
    let request = ForwardRequest {
        method: parts.method,
        path,
        headers: parts.headers,
        body: asked.unwrap_or_else(|| body.into()),
    };

    let (head, answered) = oneshot::channel();
    let (chunks, body) = mpsc::channel(CHUNKS);
    // Not `spawn_blocking`: a runtime waits for those threads when it ends, and a provider may
    // stay silent for minutes.
    let thread = std::thread::Builder::new().name("preci-llm".into());
    if let Err(error) = thread.spawn(move || relay.run(request, head, &chunks)) {
        // The ticket went with the closure, so the estimate is counted.
        return refuse(StatusCode::BAD_GATEWAY, &error);
    }
    let answered = tokio::select! {
        answered = answered => answered,
        () = ended(shared.stop.clone()) => {
            return refuse(StatusCode::BAD_GATEWAY, &"the eval has ended");
        }
    };
    match answered {
        Ok(Ok((status, headers))) => {
            let mut response = Response::new(stream(body, shared.stop.clone()));
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            response
        }
        Ok(Err(error)) => refuse(StatusCode::BAD_GATEWAY, &error),
        Err(_) => refuse(StatusCode::BAD_GATEWAY, &"the call failed inside preci"),
    }
}

type Chunk = io::Result<Bytes>;

/// Passes chunks on as they come. A stopped meter breaks the answer off, so that it doesn't look
/// complete.
fn stream(chunks: mpsc::Receiver<Chunk>, stop: watch::Receiver<bool>) -> Body {
    let start = Some((chunks, stop));
    Body::from_stream(futures_util::stream::unfold(start, |state| async {
        let (mut chunks, stop) = state?;
        tokio::select! {
            biased;
            () = ended(stop.clone()) => {
                Some((Err(io::Error::other("the eval has ended")), None))
            }
            chunk = chunks.recv() => Some((chunk?, Some((chunks, stop)))),
        }
    }))
}

type Head = Result<(StatusCode, HeaderMap), ForwardError>;

/// One call, on its own thread.
struct Relay {
    upstream: Upstream,
    ledger: Arc<Ledger>,
    provider: Provider,
    call: CallFacts,
    /// Taken when the call is settled. Whatever goes wrong before that, dropping it counts the
    /// estimate.
    ticket: Option<Ticket>,
    /// `None` for a free call.
    watch: Option<Watch>,
    hide: Option<HideUsage>,
}

impl Relay {
    fn settle(&mut self, usage: Usage) {
        if let Some(ticket) = self.ticket.take() {
            self.ledger.settle(ticket, Some(usage));
        }
    }

    fn answered(&self) {
        if let Some(watch) = &self.watch {
            watch.answered();
        }
    }

    fn failed(&self, status: Option<StatusCode>) {
        if let Some(watch) = &self.watch {
            watch.failed(status.map(|status| status.as_u16()));
        }
    }

    fn run(
        mut self,
        request: ForwardRequest,
        head: oneshot::Sender<Head>,
        chunks: &mpsc::Sender<Chunk>,
    ) {
        let reply = match send(&self.upstream, self.provider, request) {
            Ok(reply) => reply,
            Err(error) => {
                if error.may_have_cost() {
                    self.ticket = None;
                } else {
                    self.settle(Usage::default());
                }
                self.failed(None);
                let _ = head.send(Err(error));
                return;
            }
        };
        let ForwardReply {
            status,
            headers,
            body,
        } = reply;
        let kind = headers.get(header::CONTENT_TYPE);
        let events = match kind.and_then(|kind| kind.to_str().ok()) {
            Some(kind) => kind
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream"),
            None => self.call.stream,
        };
        // Providers don't charge for errors.
        if !status.is_success() || self.call.estimate == Usage::default() {
            self.settle(Usage::default());
        }
        if !events || !status.is_success() {
            self.hide = None;
        }
        if !status.is_success() {
            self.failed(Some(status));
        }
        // On failure the client is gone, and so is the reason to read on.
        if head.send(Ok((status, headers))).is_ok() {
            self.pass_on(
                body,
                UsageReader::new(self.provider, events),
                status.is_success(),
                chunks,
            );
        }
    }

    fn pass_on(
        &mut self,
        mut body: Box<dyn Read + Send>,
        mut usage: UsageReader,
        good: bool,
        chunks: &mpsc::Sender<Chunk>,
    ) {
        let mut buffer = vec![0; 16 << 10];
        let mut last = None;
        let mut over = false;
        loop {
            let chunk = match body.read(&mut buffer) {
                Ok(0) => {
                    over = true;
                    break;
                }
                Ok(count) => &buffer[..count],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    last = Some(Err(io::Error::other("the provider's answer broke off")));
                    break;
                }
            };
            usage.push(chunk);
            // Before the client sees the end, because the next call or the final sum may follow at
            // once.
            let done = usage.done();
            if good && usage.failed() {
                self.failed(None);
            } else if good && done.is_some() {
                self.answered();
            }
            if let Some(used) = done {
                self.settle(used);
            }
            let chunk = match &mut self.hide {
                Some(hide) => hide.push(chunk),
                None => chunk.to_vec(),
            };
            // Failing means the client hung up. Closing the connection stops the provider too.
            if !chunk.is_empty() && chunks.blocking_send(Ok(chunk.into())).is_err() {
                break;
            }
        }
        if good {
            usage.end();
            if usage.failed() || (last.is_some() && usage.done().is_none()) {
                self.failed(None);
            } else if over || last.is_some() {
                self.answered();
            }
        }
        self.settle(usage.counted(&self.call.estimate));
        if last.is_none()
            && let Some(rest) = self.hide.take().map(HideUsage::finish)
            && !rest.is_empty()
        {
            last = Some(Ok(rest.into()));
        }
        if let Some(last) = last {
            let _ = chunks.blocking_send(last);
        }
    }
}

/// An error in the provider's own shape, so that its SDK shows the text.
/// <https://platform.claude.com/docs/en/api/errors>, `Error` in <https://github.com/openai/openai-openapi>
fn refusal(provider: Provider, status: StatusCode, why: &dyn fmt::Display) -> Response {
    let message = format!("preci: {why}");
    let refused = status != StatusCode::BAD_GATEWAY;
    let body = match provider {
        Provider::Anthropic => {
            let kind = match status {
                StatusCode::FORBIDDEN => "permission_error",
                StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
                _ => "api_error",
            };
            json!({"type": "error", "error": {"type": kind, "message": message}})
        }
        Provider::Openai => {
            let kind = if refused {
                "invalid_request_error"
            } else {
                "server_error"
            };
            json!({"error": {"message": message, "type": kind, "param": null, "code": null}})
        }
    };
    let mut response = (status, axum::Json(body)).into_response();
    if refused {
        // Both SDKs obey it. Trying again can't help.
        let headers = response.headers_mut();
        headers.insert("x-should-retry", HeaderValue::from_static("false"));
    }
    response
}
