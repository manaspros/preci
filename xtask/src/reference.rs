//! `policy-files.md`, from the policy JSON Schema, and `api.md`, from the server's OpenAPI file.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::{Context, Result, anyhow};
use serde_json::{Map, Value};

use crate::{GENERATED, cell, object, type_of};

const POLICY_HEAD: &str = "# Policy files

Checks for many repos live in one git repo with these files. Each repo names it in its `.preci.yml`,
as `shared: owner/name`, and a change counts once it is merged there. `preci policy init` makes the
files, and `preci policy check` finds mistakes. See [preci for a team](../getting-started/team.md).

An org with a preci server uses the same files as its policy repo. There a release workflow signs
them and sends them to the server. See the
[self-hosting guide](../getting-started/org-self-host.md). Without a server, `stage` is `enforce` when it
is left out, and `model_proxy` does nothing.

| File | Applies to |
|---|---|
| `org.yml` | every repo of the org |
| `teams/<name>.yml` | the repos that the file lists |
| `repos/<name>.yml` | the repo `<org>/<name>` on github.com |
| `repos/<host>/<owner>/<name>.yml` | the repo of that name on another host, such as `repos/gitlab.com/acme/platform/app.yml` |
| `quarantine.yml` | the flaky tests that may fail for a while |

A name without a host is on github.com. Write the host for every other repo, in team lists too. A
file under `repos/github.com/` is an error.

## How they combine

preci applies `org.yml`, then each team file in name order, then the repo's file, then the repo's
`.preci.yml` on the default branch. A lower file can add checks and make settings stricter. It can
change another field of an existing check only if the check lists that field under `overridable`.
A setting that would loosen the policy is left out and noted. `preci policy check` reports that as
a problem in the policy repo. Two team files that give one field of a check different values for the
same repo are also a problem: set the field in the repo's own file.

`eval`, `host` and `when` follow the same rule. Two changes of an `eval` are always allowed,
because they are stricter: a lower or extra cap in `budget`, and `on_inconclusive: fail`. A setting
that a lower file leaves out of an `eval` block counts as its default, so it can be refused too.
Prices in `model_proxy` win over the `prices` of a check.

`disabled` turns checks off by name, each with a reason. A check that is off in a file stays off in
all files below it, also when it is added there later. A file can't turn off a check of a file above.

Only `quarantine.yml` can excuse a test. An entry names one repo, check and test exactly, and ends
by itself after at most 30 days. Add one with `preci quarantine add`.

The same schema is in [`schemas/policy.schema.json`](../../schemas/policy.schema.json).
";

pub fn policy_files_md(schema: &Value) -> Result<String> {
    let defs = object(schema, "$defs")?;
    let mut out = format!("{GENERATED}{POLICY_HEAD}");
    for (title, def) in [
        ("`org.yml`", "RawOrg"),
        ("`teams/<name>.yml`", "RawTeam"),
        ("`repos/<name>.yml`", "RawLayer"),
        ("A check (`checks.<name>`)", "PolicyCheck"),
        ("A hosted job (`hosted`)", "HostedJob"),
        ("A check that is off (`disabled`)", "Disabled"),
        ("`report`", "ReportSpec"),
        ("`eval`", "RawEval"),
        ("`eval.budget`", "RawBudget"),
        ("`model_proxy` (in `org.yml`)", "RawModelProxy"),
        ("A model's price (`prices`)", "RawPrice"),
        ("`host`", "HostReq"),
        ("A quarantined test (`quarantine.yml`)", "RawQuarantined"),
    ] {
        write!(out, "\n## {title}\n\n")?;
        out.push_str(&policy_fields(&defs[def], defs)?);
    }
    Ok(out)
}

fn policy_fields(schema: &Value, defs: &Map<String, Value>) -> Result<String> {
    let properties = object(schema, "properties")?;
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let sorted: BTreeMap<&String, &Value> = properties.iter().collect();
    let mut out = String::from("| Key | Value | Default | What it does |\n|---|---|---|---|\n");
    for (name, p) in sorted {
        let default = match &p["default"] {
            _ if required.contains(&name.as_str()) => "required".to_string(),
            Value::Null => "none".to_string(),
            v => format!("`{v}`"),
        };
        writeln!(
            out,
            "| `{name}` | {} | {default} | {} |",
            link(name).map_or_else(|| policy_type(p, defs), str::to_string),
            cell(p["description"].as_str().unwrap_or(""))
        )?;
    }
    Ok(out)
}

/// Keys whose value has a section of its own.
fn link(name: &str) -> Option<&'static str> {
    Some(match name {
        "eval" => "see [eval](#eval)",
        "budget" => "see [eval.budget](#evalbudget)",
        "host" => "see [host](#host)",
        "model_proxy" => "see [model_proxy](#model_proxy-in-orgyml)",
        "prices" => "map of model to [price](#a-models-price-prices)",
        _ => return None,
    })
}

/// [`type_of`], plus the types that only policy files have.
fn policy_type(schema: &Value, defs: &Map<String, Value>) -> String {
    let consts = |list: &Vec<Value>| {
        list.iter()
            .flat_map(|v| match v["enum"].as_array() {
                Some(many) => many.iter().collect(),
                None => vec![&v["const"]],
            })
            .filter_map(Value::as_str)
            .map(|v| format!("`{v}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(name) = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/$defs/"))
    {
        return match name {
            "PolicyCheck" => "check".to_string(),
            "HostedJob" => "hosted job".to_string(),
            "ReportSpec" => "`format` and `path`".to_string(),
            _ => policy_type(&defs[name], defs),
        };
    }
    if let Some(list) = schema["oneOf"].as_array() {
        return consts(list);
    }
    if let Some(any) = schema["anyOf"].as_array() {
        return any
            .iter()
            .filter(|s| s["type"] != "null")
            .map(|s| policy_type(s, defs))
            .collect::<Vec<_>>()
            .join(" or ");
    }
    let kind = match &schema["type"] {
        Value::Array(kinds) => kinds.iter().find(|k| *k != "null").cloned(),
        Value::Null => None,
        other => Some(other.clone()),
    };
    match kind.as_ref().and_then(Value::as_str) {
        Some("array") => format!("list of {}", policy_type(&schema["items"], defs)),
        Some("object") => format!(
            "map of name to {}",
            policy_type(&schema["additionalProperties"], defs)
        ),
        None if schema.get("enum").is_none() => "any value".to_string(),
        _ => type_of(schema, defs),
    }
}

const API_HEAD: &str = "# Server API

The HTTP API of `preci-server`. Every error is JSON with `error`, `message` and `next`, which says
what to run or do next. The same description is in
[`schemas/api.openapi.yaml`](../../schemas/api.openapi.yaml).

The login and session endpoints need no login and have no rate limit of their own. Limit them at
your reverse proxy. See the [self-hosting guide](../getting-started/org-self-host.md).

## Who may call

| Name | Credential |
|---|---|
| device | `Authorization: Bearer` with a CLI token from `/api/v1/session`. It lasts 1 hour. |
| web | The session cookie of a signed-in person. Writes also need a matching `Origin`. |
| admin | The session cookie of an admin. Writes also need a matching `Origin`. |
| setup | `Authorization: Bearer` with the setup token from the server log, until setup ends. |
| anyone | No credential. |
";

pub fn api_md(spec: &Value) -> Result<String> {
    let mut out = format!("{GENERATED}{API_HEAD}");
    let paths: BTreeMap<&String, &Value> = object(spec, "paths")?.iter().collect();
    for (path, methods) in paths {
        let methods = methods
            .as_object()
            .ok_or_else(|| anyhow!("{path} has no methods"))?;
        let methods: BTreeMap<&String, &Value> = methods.iter().collect();
        for (method, operation) in methods {
            operation_md(&mut out, path, &method.to_uppercase(), operation)
                .with_context(|| format!("{method} {path}"))?;
        }
    }
    Ok(out)
}

fn operation_md(out: &mut String, path: &str, method: &str, op: &Value) -> Result<()> {
    write!(out, "\n## `{method} {path}`\n\n")?;
    writeln!(out, "{}\n", op["summary"].as_str().unwrap_or(""))?;
    let who: Vec<&str> = op["security"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(Value::as_object)
                .flat_map(|o| o.keys().map(String::as_str))
                .collect()
        })
        .unwrap_or_default();
    let who = if who.is_empty() {
        "anyone".to_string()
    } else {
        who.join(" or ")
    };
    writeln!(out, "Who may call: {who}.")?;
    if let Some(parameters) = op["parameters"].as_array() {
        let names: Vec<String> = parameters
            .iter()
            .map(|p| {
                format!(
                    "`{}` ({})",
                    p["name"].as_str().unwrap_or(""),
                    p["in"].as_str().unwrap_or("")
                )
            })
            .collect();
        writeln!(out, "\nParameters: {}.", names.join(", "))?;
    }
    if let Some(body) = body_of(&op["requestBody"]) {
        writeln!(out, "\nRequest body: {body}.")?;
    }
    let responses: BTreeMap<&String, &Value> = object(op, "responses")?.iter().collect();
    out.push_str("\n| Status | Answer |\n|---|---|\n");
    for (status, response) in responses {
        let answer = match body_of(response) {
            Some(body) => body,
            None if response.get("$ref").is_some() => "an error".to_string(),
            None => cell(response["description"].as_str().unwrap_or("")),
        };
        writeln!(out, "| {status} | {answer} |")?;
    }
    Ok(())
}

/// A request or response body in one line: its fields, its named type or its media type.
fn body_of(body: &Value) -> Option<String> {
    let (media, content) = body["content"].as_object()?.iter().next()?;
    let schema = &content["schema"];
    if let Some(name) = schema["$ref"].as_str().and_then(|r| r.rsplit('/').next()) {
        return Some(format!("{name} (JSON)"));
    }
    let Some(properties) = schema["properties"].as_object() else {
        return Some(format!("`{media}`"));
    };
    let fields: BTreeMap<&String, &Value> = properties.iter().collect();
    let fields: Vec<String> = fields.keys().map(|k| format!("`{k}`")).collect();
    Some(format!("JSON with {}", fields.join(", ")))
}
