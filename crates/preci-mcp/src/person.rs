//! Asking the person at the client: MCP elicitation, form mode.
//! <https://modelcontextprotocol.io/specification/2025-11-25/client/elicitation>
//!
//! Who answers is up to the client. A yes here only says that the client gave one.

use std::io;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{Cancel, Shared};

pub(crate) type Out<'a> = &'a dyn Fn(&Value) -> io::Result<()>;

/// How long a question stays open.
const PATIENCE: Duration = Duration::from_secs(600);

/// What the program at the other end said about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub name: String,
    pub version: String,
    /// It can show a form to a person.
    pub shows_forms: bool,
}

impl Client {
    pub(crate) fn of(params: &Value) -> Client {
        let said = |key: &str| {
            let text = params.pointer(&format!("/clientInfo/{key}"));
            text.and_then(Value::as_str).unwrap_or_default().to_string()
        };
        let forms = params.pointer("/capabilities/elicitation");
        Client {
            name: said("name"),
            version: said("version"),
            // An empty object stands for forms alone.
            shows_forms: forms
                .and_then(Value::as_object)
                .is_some_and(|modes| modes.is_empty() || modes.contains_key("form")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Accepted, and the field says yes.
    Yes,
    No,
    /// Closed without an answer. Also what a client without a person says.
    Closed,
    /// No answer in time, or the connection ended.
    Silence,
}

#[derive(Debug, Clone, Copy)]
pub struct Reply {
    pub answer: Answer,
    pub after: Duration,
}

/// The person at the client.
pub trait Person {
    /// `None` before `initialize`.
    fn client(&self) -> Option<Client>;
    /// Show `message` with a choice called `title`, where no is selected. `note` stands beside it.
    fn ask(&self, message: &str, title: &str, note: Option<&str>) -> Reply;
}

/// Nobody is there.
pub struct Nobody;

impl Person for Nobody {
    fn client(&self) -> Option<Client> {
        None
    }

    fn ask(&self, _message: &str, _title: &str, _note: Option<&str>) -> Reply {
        Reply {
            answer: Answer::Silence,
            after: Duration::ZERO,
        }
    }
}

pub(crate) struct AtTheClient<'a> {
    pub shared: &'a Shared,
    pub cancel: &'a Cancel<'a>,
    pub send: Out<'a>,
}

impl Person for AtTheClient<'_> {
    fn client(&self) -> Option<Client> {
        let client = self.shared.client.lock();
        client.unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn ask(&self, message: &str, title: &str, note: Option<&str>) -> Reply {
        let number = self.shared.questions.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("preci-question-{number}");
        let (sender, answers) = mpsc::channel();
        let waits = |question| {
            *self.shared.asked.lock().unwrap_or_else(|e| e.into_inner()) = question;
        };
        waits(Some((id.clone(), sender)));
        let mut choice = json!({"type":"string","title":title,"enum":["no","yes"],"default":"no"});
        if let Some(note) = note {
            choice["description"] = json!(note);
        }
        let question = json!({"jsonrpc":"2.0","id":id,"method":"elicitation/create","params":{
            "message": message,
            "requestedSchema": {"type":"object","required":["approve"],"properties":{
                "approve": choice,
            }},
        }});
        let started = Instant::now();
        let mut answer = Answer::Silence;
        if (self.send)(&question).is_ok() {
            loop {
                match answers.recv_timeout(Duration::from_millis(50)) {
                    Ok(reply) => {
                        answer = read(&reply);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout)
                        if started.elapsed() < PATIENCE && !self.cancel.is_cancelled() => {}
                    Err(_) => {
                        let _ = (self.send)(&json!({"jsonrpc":"2.0",
                            "method":"notifications/cancelled","params":{"requestId":id}}));
                        break;
                    }
                }
            }
        }
        waits(None);
        Reply {
            answer,
            after: started.elapsed(),
        }
    }
}

fn read(reply: &Value) -> Answer {
    let said = |path: &str| reply.pointer(path).and_then(Value::as_str);
    match (said("/result/action"), said("/result/content/approve")) {
        (Some("accept"), Some("yes")) => Answer::Yes,
        (Some("cancel"), _) => Answer::Closed,
        (Some(_), _) => Answer::No,
        (None, _) => Answer::Silence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accept_with_yes_is_a_yes() {
        let result = |r: Value| read(&json!({"id": "x", "result": r}));
        let yes = json!({"action": "accept", "content": {"approve": "yes"}});
        assert_eq!(result(yes), Answer::Yes);
        for no in [
            json!({"action": "accept"}),
            json!({"action": "accept", "content": {"approve": "no"}}),
            json!({"action": "accept", "content": {"approve": true}}),
            json!({"action": "accept", "content": {"approve": "Yes"}}),
            json!({"action": "decline", "content": {"approve": "yes"}}),
            json!({"action": "yes", "content": {"approve": "yes"}}),
        ] {
            assert_eq!(result(no.clone()), Answer::No, "{no}");
        }
        let cancel = json!({"action": "cancel", "content": {"approve": "yes"}});
        assert_eq!(result(cancel), Answer::Closed);
        let error = json!({"id": "x", "error": {"code": -32601, "message": "no"}});
        assert_eq!(read(&error), Answer::Silence);
    }

    #[test]
    fn a_client_has_to_say_that_it_shows_forms() {
        let shows =
            |capabilities: Value| Client::of(&json!({"capabilities": capabilities})).shows_forms;
        assert!(shows(json!({"elicitation": {}})));
        assert!(shows(json!({"elicitation": {"form": {}, "url": {}}})));
        assert!(!shows(json!({"elicitation": {"url": {}}})));
        assert!(!shows(json!({"elicitation": true})));
        assert!(!shows(json!({})));
    }
}
